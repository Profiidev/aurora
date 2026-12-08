//! Files sent between paired devices.
//!
//! The sender offers a file by name and size, if known (`files:send`, a
//! resumable stream). The receiver asks its user, or accepts at once with
//! `auto_accept`, and answers. The sender then reads the file once, sending
//! it in [`Part::Data`] frames and its BLAKE3 hash in [`Part::End`], so a
//! source that cannot be read twice (an Android document) works too. The
//! receiver writes a `.part` file, checks size and hash, moves it into place
//! (the platform decides where, see [`FilesPlatform`]) and confirms. Either
//! side can cancel, which resets the stream and deletes the `.part` file.

use std::{
  collections::BTreeMap,
  path::{Path, PathBuf},
  sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicU64, Ordering},
  },
  time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  sync::{oneshot, watch},
  time::sleep,
};
use tracing::{debug, info};

use crate::{
  engine::Engine,
  peer::{Framed, PeerCtx, PeerStream, Registrar, Service},
  types::{Event, FileSource, Transfer, TransferState},
};

/// How long an offer waits for the local user before it is declined
pub const CONSENT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// Bytes per [`Part::Data`], below the 64 KiB frame limit
const CHUNK: usize = 48 * 1024;
/// Ended transfers kept for the transfers list
const KEEP: usize = 50;

#[derive(Debug, Clone, PartialEq)]
pub struct FilesSettings {
  /// Save offered files without asking
  pub auto_accept: bool,
  /// Where received files go (desktop); platforms may ignore it
  pub dir: PathBuf,
}

/// `~/Downloads/Aurora`
pub fn default_dir() -> PathBuf {
  (dirs::download_dir().or_else(dirs::home_dir))
    .unwrap_or_default()
    .join("Aurora")
}

/// What differs between platforms: where files land and how the user is
/// asked while no app window is open
pub trait FilesPlatform: Send + Sync + 'static {
  /// The user picks the folder (desktop); elsewhere the platform does
  fn dir_configurable(&self) -> bool {
    true
  }

  /// Directory for `.part` files while receiving
  fn staging(&self, settings: &FilesSettings) -> PathBuf {
    settings.dir.clone()
  }

  /// Moves the verified `part` to its final place and says where that is.
  /// Runs on a blocking thread.
  fn save(&self, part: &Path, settings: &FilesSettings, name: &str) -> Result<PathBuf> {
    save_unique(part, &settings.dir, name)
  }

  /// Asks the user about an incoming `offer` (a system notification);
  /// called only while no app window is open. The answer goes to
  /// [`Files::decide`].
  fn prompt(&self, engine: &Arc<Engine>, offer: &Transfer) {
    let _ = (engine, offer);
  }

  /// The offer `id` was answered or withdrawn: drop its prompt
  fn unprompt(&self, id: u64) {
    let _ = id;
  }

  /// Opens a [`FileSource::Uri`] for reading. Runs on a blocking thread.
  fn open_uri(&self, uri: &str) -> Result<Opened> {
    bail!("cannot open {uri} on this platform")
  }
}

/// A file to send, open for reading
pub struct Opened {
  pub file: std::fs::File,
  pub name: String,
  /// `None` when the source does not say
  pub size: Option<u64>,
}

/// Saves into the configured folder and never prompts outside the app
pub struct Plain;

impl FilesPlatform for Plain {}

struct Entry {
  info: Transfer,
  /// Incoming offers: the local user's answer
  decide: Option<oneshot::Sender<bool>>,
  cancel: watch::Sender<bool>,
  shown: Instant,
}

pub struct Files {
  platform: Arc<dyn FilesPlatform>,
  settings: RwLock<FilesSettings>,
  transfers: Mutex<BTreeMap<u64, Entry>>,
  next: AtomicU64,
}

impl Files {
  pub fn new(settings: FilesSettings, platform: impl FilesPlatform) -> Self {
    Self {
      platform: Arc::new(platform),
      settings: RwLock::new(settings),
      transfers: Mutex::default(),
      next: AtomicU64::new(1),
    }
  }

  pub fn settings(&self) -> FilesSettings {
    self.settings.read().unwrap().clone()
  }

  /// The user picks the folder here, see [`FilesPlatform::dir_configurable`]
  pub fn dir_configurable(&self) -> bool {
    self.platform.dir_configurable()
  }

  pub fn configure(&self, settings: FilesSettings) {
    *self.settings.write().unwrap() = settings;
  }

  /// Offers the file `source` names to `device`; the transfer runs in the
  /// background and reports through [`Event::Transfer`]
  pub async fn send(engine: &Arc<Engine>, device: &str, source: FileSource) -> Result<Transfer> {
    let me = engine.service::<Self>()?;
    ensure!(
      engine.supports::<Self>(device),
      "the device is not connected or cannot receive files"
    );
    let shown = match &source {
      FileSource::Path(p) => p.display().to_string(),
      FileSource::Uri(u) => u.clone(),
    };
    let opened = {
      let platform = me.platform.clone();
      tokio::task::spawn_blocking(move || open(&*platform, source)).await??
    };
    let name = clean_name(&opened.name)?;
    let (info, cancel) = me.add(engine, device, name, opened.size, Some(shown), None);
    let (engine, device, id) = (engine.clone(), device.to_owned(), info.id);
    tokio::spawn(async move {
      let res = send_file(&engine, &me, id, &device, opened, cancel).await;
      me.end(&engine, id, res);
    });
    Ok(info)
  }

  /// The local user's answer to the incoming offer `id`
  pub fn decide(engine: &Engine, id: u64, accept: bool) -> Result<()> {
    let me = engine.service::<Self>()?;
    let tx = (me.transfers.lock().unwrap().get_mut(&id))
      .and_then(|e| e.decide.take())
      .ok_or_else(|| anyhow!("no open offer {id}"))?;
    tx.send(accept)
      .map_err(|_| anyhow!("the offer was withdrawn"))
  }

  /// Stops transfer `id` on both sides
  pub fn cancel(engine: &Engine, id: u64) -> Result<()> {
    let me = engine.service::<Self>()?;
    let transfers = me.transfers.lock().unwrap();
    let e = transfers
      .get(&id)
      .ok_or_else(|| anyhow!("no transfer {id}"))?;
    ensure!(!e.info.state.is_over(), "transfer {id} already ended");
    e.cancel.send_replace(true);
    Ok(())
  }

  /// Running and recently ended transfers, oldest first
  pub fn list(engine: &Engine) -> Result<Vec<Transfer>> {
    let me = engine.service::<Self>()?;
    let transfers = me.transfers.lock().unwrap();
    Ok(transfers.values().map(|e| e.info.clone()).collect())
  }

  fn add(
    &self,
    engine: &Engine,
    device: &str,
    name: String,
    size: Option<u64>,
    // outgoing: the file sent
    path: Option<String>,
    decide: Option<oneshot::Sender<bool>>,
  ) -> (Transfer, watch::Receiver<bool>) {
    let incoming = decide.is_some();
    let device_name = (engine.devices().into_iter())
      .find(|d| d.device.id == device)
      .map(|d| d.device.name)
      .unwrap_or_default();
    let info = Transfer {
      id: self.next.fetch_add(1, Ordering::Relaxed),
      device: device.into(),
      device_name,
      name,
      size,
      incoming,
      done: 0,
      state: if incoming {
        TransferState::Offered
      } else {
        TransferState::Waiting
      },
      path,
    };
    let (cancel, rx) = watch::channel(false);
    let mut transfers = self.transfers.lock().unwrap();
    transfers.insert(
      info.id,
      Entry {
        info: info.clone(),
        decide,
        cancel,
        shown: Instant::now(),
      },
    );
    // forget the oldest ended ones
    let ended: Vec<u64> = (transfers.iter())
      .filter(|(_, e)| e.info.state.is_over())
      .map(|(id, _)| *id)
      .collect();
    for id in ended.iter().take(ended.len().saturating_sub(KEEP)) {
      transfers.remove(id);
    }
    drop(transfers);
    engine.emit(Event::Transfer(info.clone()));
    (info, rx)
  }

  /// Edits transfer `id` and tells the UI
  fn set(&self, engine: &Engine, id: u64, edit: impl FnOnce(&mut Transfer)) {
    let info = {
      let mut transfers = self.transfers.lock().unwrap();
      let Some(e) = transfers.get_mut(&id) else {
        return;
      };
      edit(&mut e.info);
      e.shown = Instant::now();
      e.info.clone()
    };
    engine.emit(Event::Transfer(info));
  }

  /// Counts moved bytes, telling the UI every [`PROGRESS_EVERY`]
  fn progress(&self, engine: &Engine, id: u64, done: u64) {
    let info = {
      let mut transfers = self.transfers.lock().unwrap();
      let Some(e) = transfers.get_mut(&id) else {
        return;
      };
      e.info.done = done;
      if e.shown.elapsed() < PROGRESS_EVERY {
        return;
      }
      e.shown = Instant::now();
      e.info.clone()
    };
    engine.emit(Event::Transfer(info));
  }

  fn end(&self, engine: &Engine, id: u64, res: Result<TransferState>) {
    let state = res.unwrap_or_else(|e| TransferState::Failed(format!("{e:#}")));
    match &state {
      TransferState::Failed(e) => info!("transfer {id} failed: {e}"),
      state => debug!("transfer {id}: {state:?}"),
    }
    self.set(engine, id, |t| {
      if state == TransferState::Done {
        t.size.get_or_insert(t.done);
      }
      t.state = state;
    });
  }
}

impl Service for Files {
  const NAME: &'static str = "files";

  fn register(r: &mut Registrar<'_, Self>) {
    r.stream::<SendFile>();
  }
}

/// First frame of `files:send`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Offer {
  pub name: String,
  /// `None` when the sender's source does not say
  pub size: Option<u64>,
}

/// The sender's frames after an `Accepted`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Part {
  Data(Vec<u8>),
  /// Everything was sent; BLAKE3 of all the data
  End {
    hash: [u8; 32],
  },
}

/// The receiver's frames
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Answer {
  Accepted,
  Declined,
  /// Everything arrived and was saved
  Saved,
}

/// An offered file: its parts follow an `Accepted`
pub struct SendFile;

impl PeerStream for SendFile {
  type Service = Files;
  const KIND: &'static str = "files:send";
  type Header = Offer;
  type Up = Part;
  type Down = Answer;

  async fn handle(
    files: Arc<Files>,
    offer: Offer,
    ctx: PeerCtx,
    ch: Framed<Answer, Part>,
  ) -> Result<()> {
    let name = clean_name(&offer.name)?;
    let (decide, decided) = oneshot::channel();
    let (info, cancel) = files.add(
      &ctx.engine,
      &ctx.device,
      name,
      offer.size,
      None,
      Some(decide),
    );
    let id = info.id;
    let res = receive(&files, &ctx, info, ch, decided, cancel).await;
    files.platform.unprompt(id);
    files.end(&ctx.engine, id, res);
    Ok(())
  }
}

async fn cancelled(cancel: &mut watch::Receiver<bool>) {
  let _ = cancel.wait_for(|c| *c).await;
}

/// Opens what `source` names, with its name and size
fn open(platform: &dyn FilesPlatform, source: FileSource) -> Result<Opened> {
  match source {
    FileSource::Path(path) => {
      let file = std::fs::File::open(&path).with_context(|| format!("{}", path.display()))?;
      let meta = file.metadata()?;
      ensure!(meta.is_file(), "{} is not a file", path.display());
      Ok(Opened {
        file,
        name: path
          .file_name()
          .unwrap_or_default()
          .to_string_lossy()
          .into(),
        size: Some(meta.len()),
      })
    }
    FileSource::Uri(uri) => platform.open_uri(&uri),
  }
}

async fn send_file(
  engine: &Arc<Engine>,
  files: &Files,
  id: u64,
  device: &str,
  opened: Opened,
  mut cancel: watch::Receiver<bool>,
) -> Result<TransferState> {
  let mut file = tokio::fs::File::from_std(opened.file);
  let offer = Offer {
    name: clean_name(&opened.name)?,
    size: opened.size,
  };
  let mut ch = engine.open_stream::<SendFile>(device, &offer).await?;
  let answer = tokio::select! {
    a = ch.recv() => a?,
    () = cancelled(&mut cancel) => {
      ch.abort("cancelled");
      return Ok(TransferState::Cancelled);
    }
  };
  match answer {
    Some(Answer::Accepted) => {}
    Some(Answer::Declined) => {
      ch.finish();
      return Ok(TransferState::Declined);
    }
    _ => bail!("unexpected answer"),
  }
  files.set(engine, id, |t| t.state = TransferState::Running);
  let mut hasher = blake3::Hasher::new();
  let mut buf = vec![0u8; CHUNK];
  let mut done = 0u64;
  loop {
    let n = file.read(&mut buf).await?;
    if n == 0 {
      break;
    }
    hasher.update(&buf[..n]);
    let part = Part::Data(buf[..n].to_vec());
    tokio::select! {
      r = ch.send(&part) => r?,
      () = cancelled(&mut cancel) => {
        ch.abort("cancelled");
        return Ok(TransferState::Cancelled);
      }
    }
    done += n as u64;
    files.progress(engine, id, done);
  }
  if opened.size.is_some_and(|size| size != done) {
    ch.abort("the file changed while sending");
    bail!("the file changed while sending");
  }
  let hash = *hasher.finalize().as_bytes();
  ch.send(&Part::End { hash }).await?;
  let res = tokio::select! {
    a = ch.recv() => match a? {
      Some(Answer::Saved) => Ok(TransferState::Done),
      _ => Err(anyhow!("the device did not confirm")),
    },
    () = cancelled(&mut cancel) => {
      ch.abort("cancelled");
      return Ok(TransferState::Cancelled);
    }
  };
  ch.finish();
  res
}

async fn receive(
  files: &Files,
  ctx: &PeerCtx,
  info: Transfer,
  mut ch: Framed<Answer, Part>,
  decided: oneshot::Receiver<bool>,
  mut cancel: watch::Receiver<bool>,
) -> Result<TransferState> {
  let settings = files.settings();
  let accept = settings.auto_accept || {
    if !ctx.engine.ui_present() {
      files.platform.prompt(&ctx.engine, &info);
    }
    tokio::select! {
      a = decided => a.unwrap_or(false),
      () = sleep(CONSENT_TIMEOUT) => false,
      () = cancelled(&mut cancel) => false,
      // the sender says nothing until we answer: anything here withdraws
      _ = ch.recv() => return Ok(TransferState::Cancelled),
    }
  };
  // no further answers once decided
  (files.transfers.lock().unwrap().get_mut(&info.id)).map(|e| e.decide.take());
  if !accept {
    ch.send(&Answer::Declined).await?;
    ch.finish();
    let _ = ch.flushed().await;
    return Ok(TransferState::Declined);
  }
  ch.send(&Answer::Accepted).await?;
  files.set(&ctx.engine, info.id, |t| t.state = TransferState::Running);

  let dir = files.platform.staging(&settings);
  tokio::fs::create_dir_all(&dir).await?;
  let part = dir.join(format!(".{}.{}.part", info.name, info.id));
  let res = receive_into(files, ctx, &info, &part, &mut ch, &mut cancel).await;
  match res {
    Ok(true) => {}
    Ok(false) => {
      let _ = tokio::fs::remove_file(&part).await;
      ch.abort("cancelled");
      return Ok(TransferState::Cancelled);
    }
    Err(e) => {
      let _ = tokio::fs::remove_file(&part).await;
      ch.abort(&format!("{e:#}"));
      return Err(e);
    }
  }
  // `save` may copy a large file: keep it off the async threads
  let saved = {
    let (platform, part, name) = (files.platform.clone(), part.clone(), info.name.clone());
    tokio::task::spawn_blocking(move || platform.save(&part, &settings, &name)).await?
  };
  let saved = match saved {
    Ok(saved) => saved,
    Err(e) => {
      let _ = std::fs::remove_file(&part);
      ch.abort(&format!("cannot save: {e:#}"));
      return Err(e);
    }
  };
  info!("saved {}", saved.display());
  files.set(&ctx.engine, info.id, |t| {
    t.path = Some(saved.display().to_string());
  });
  ch.send(&Answer::Saved).await?;
  ch.finish();
  ch.flushed().await?;
  Ok(TransferState::Done)
}

/// Writes the sender's parts to `part` and checks them; `false` when
/// cancelled
async fn receive_into(
  files: &Files,
  ctx: &PeerCtx,
  info: &Transfer,
  part: &Path,
  ch: &mut Framed<Answer, Part>,
  cancel: &mut watch::Receiver<bool>,
) -> Result<bool> {
  let mut file = tokio::fs::File::create(part).await?;
  let mut hasher = blake3::Hasher::new();
  let mut done = 0u64;
  loop {
    let next = tokio::select! {
      p = ch.recv() => p?,
      () = cancelled(cancel) => return Ok(false),
    };
    match next {
      Some(Part::Data(data)) => {
        done += data.len() as u64;
        if info.size.is_some_and(|size| done > size) {
          bail!("more bytes than offered");
        }
        hasher.update(&data);
        file.write_all(&data).await?;
        files.progress(&ctx.engine, info.id, done);
      }
      Some(Part::End { hash }) => {
        if let Some(size) = info.size {
          ensure!(done == size, "got {done} of {size} bytes");
        }
        ensure!(
          hasher.finalize().as_bytes() == &hash,
          "the file arrived damaged"
        );
        file.sync_all().await?;
        files.set(&ctx.engine, info.id, |t| t.size = Some(done));
        return Ok(true);
      }
      None => bail!("the sender stopped early"),
    }
  }
}

/// The file name alone: no directories, control characters or `..`
pub fn clean_name(name: &str) -> Result<String> {
  let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
  let name: String = name.chars().filter(|c| !c.is_control()).collect();
  let name = name.trim();
  ensure!(
    !name.is_empty() && name != "." && name != ".." && name.len() <= 255,
    "bad file name"
  );
  Ok(name.into())
}

/// Moves `part` into `dir` as `name`, or `name (1)`, `name (2)`, ... when
/// that is taken
pub fn save_unique(part: &Path, dir: &Path, name: &str) -> Result<PathBuf> {
  std::fs::create_dir_all(dir)?;
  let (stem, ext) = match name.rfind('.') {
    Some(i) if i > 0 => name.split_at(i),
    _ => (name, ""),
  };
  for i in 0..10_000 {
    let candidate = if i == 0 {
      dir.join(name)
    } else {
      dir.join(format!("{stem} ({i}){ext}"))
    };
    // reserve the name, then move over the empty placeholder
    match std::fs::OpenOptions::new()
      .write(true)
      .create_new(true)
      .open(&candidate)
    {
      Ok(_) => {
        std::fs::rename(part, &candidate)?;
        return Ok(candidate);
      }
      Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
      Err(e) => return Err(e.into()),
    }
  }
  bail!("no free name for {name}")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn names_lose_their_directories() {
    assert_eq!(clean_name("a/b/c.txt").unwrap(), "c.txt");
    assert_eq!(clean_name("..\\..\\evil.exe").unwrap(), "evil.exe");
    assert_eq!(clean_name("x\u{0}y\n").unwrap(), "xy");
    for bad in ["", "..", "a/..", "/", " "] {
      assert!(clean_name(bad).is_err(), "{bad:?}");
    }
  }

  #[test]
  fn saving_never_overwrites() {
    let dir = tempfile::tempdir().unwrap();
    let mut saved = Vec::new();
    for body in ["1", "2", "3"] {
      let part = dir.path().join("p");
      std::fs::write(&part, body).unwrap();
      saved.push(save_unique(&part, &dir.path().join("out"), "a.tar.gz").unwrap());
    }
    let names: Vec<_> = (saved.iter())
      .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
      .collect();
    assert_eq!(names, ["a.tar.gz", "a.tar (1).gz", "a.tar (2).gz"]);
    assert_eq!(std::fs::read_to_string(&saved[2]).unwrap(), "3");
    // dotfiles keep their name as the stem
    let part = dir.path().join("p");
    std::fs::write(&part, "x").unwrap();
    let p = save_unique(&part, &dir.path().join("out"), ".env").unwrap();
    assert!(p.ends_with(".env"));
  }
}

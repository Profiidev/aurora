//! Files sent between paired devices

mod common;

use std::{
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
  time::Duration,
};

use aurora_core::{
  engine::Engine,
  peer::Services,
  services::{
    Files,
    files::{Answer, FilesPlatform, FilesSettings, Offer, Part, SendFile},
  },
  types::{Event, FileSource, Transfer, TransferState},
};
use common::*;
use tokio::sync::broadcast::Receiver;

/// Remembers the prompts it was asked to show
#[derive(Clone, Default)]
struct Prompts(Arc<Mutex<Vec<u64>>>);

impl FilesPlatform for Prompts {
  fn prompt(&self, _engine: &Arc<Engine>, offer: &Transfer) {
    self.0.lock().unwrap().push(offer.id);
  }
}

struct Side {
  dir: tempfile::TempDir,
  prompts: Prompts,
}

impl Side {
  fn new() -> Self {
    Self {
      dir: tempfile::tempdir().unwrap(),
      prompts: Prompts::default(),
    }
  }

  fn inbox(&self) -> PathBuf {
    self.dir.path().join("inbox")
  }

  fn services(&self, auto_accept: bool) -> Services {
    let settings = FilesSettings {
      auto_accept,
      dir: self.inbox(),
    };
    services().with(Files::new(settings, self.prompts.clone()))
  }
}

async fn setup(
  auto_accept: bool,
) -> (Arc<Engine>, Arc<Engine>, Side, Side, [tempfile::TempDir; 2]) {
  let (a, b) = (Side::new(), Side::new());
  let (sa, sb) = (
    Mutex::new(Some(a.services(auto_accept))),
    Mutex::new(Some(b.services(auto_accept))),
  );
  // `paired_with` starts the desktop first
  let (desktop, phone, dirs) = paired_with(|| {
    (sa.lock().unwrap().take())
      .or_else(|| sb.lock().unwrap().take())
      .unwrap()
  })
  .await;
  (desktop, phone, a, b, dirs)
}

fn file(dir: &Path, name: &str, len: usize) -> (PathBuf, Vec<u8>) {
  let data: Vec<u8> = (0..len).map(|i| (i * 7 % 256) as u8).collect();
  let path = dir.join(name);
  std::fs::write(&path, &data).unwrap();
  (path, data)
}

/// The next state of transfer `id` matching `pred`
async fn state(
  rx: &mut Receiver<Event>,
  id: u64,
  pred: impl Fn(&TransferState) -> bool,
) -> Transfer {
  let Event::Transfer(t) = next(
    rx,
    |e| matches!(e, Event::Transfer(t) if t.id == id && pred(&t.state)),
  )
  .await
  else {
    unreachable!()
  };
  t
}

async fn offered(rx: &mut Receiver<Event>) -> Transfer {
  let Event::Transfer(t) = next(
    rx,
    |e| matches!(e, Event::Transfer(t) if t.incoming && t.state == TransferState::Offered),
  )
  .await
  else {
    unreachable!()
  };
  t
}

#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_file_arrives_intact() {
  let (desktop, phone, d, _p, _dirs) = setup(false).await;
  let (mut dev, mut pev) = (desktop.events(), phone.events());
  let (path, data) = file(_p.dir.path(), "photo.jpg", 3 << 20);
  let sent = Files::send(&phone, &id_of(&desktop), FileSource::Path(path.clone()))
    .await
    .unwrap();
  assert_eq!(sent.state, TransferState::Waiting);

  let offer = offered(&mut dev).await;
  assert_eq!(
    (offer.name.as_str(), offer.size),
    ("photo.jpg", Some(3 << 20))
  );
  assert_eq!(offer.device_name, "phone");
  // no window open: the platform prompts
  assert_eq!(*d.prompts.0.lock().unwrap(), [offer.id]);
  Files::decide(&desktop, offer.id, true).unwrap();

  let got = state(&mut dev, offer.id, |s| *s == TransferState::Done).await;
  let saved = PathBuf::from(got.path.unwrap());
  assert_eq!(saved, d.inbox().join("photo.jpg"));
  assert_eq!(std::fs::read(&saved).unwrap(), data);
  state(&mut pev, sent.id, |s| *s == TransferState::Done).await;
  // no `.part` left behind
  assert_eq!(std::fs::read_dir(d.inbox()).unwrap().count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_file_does_not_arrive() {
  let (desktop, phone, d, p, _dirs) = setup(false).await;
  let (mut dev, mut pev) = (desktop.events(), phone.events());
  let (path, _) = file(p.dir.path(), "x.bin", 10);
  let sent = Files::send(&phone, &id_of(&desktop), FileSource::Path(path.clone()))
    .await
    .unwrap();
  let offer = offered(&mut dev).await;
  Files::decide(&desktop, offer.id, false).unwrap();
  state(&mut pev, sent.id, |s| *s == TransferState::Declined).await;
  state(&mut dev, offer.id, |s| *s == TransferState::Declined).await;
  assert!(Files::decide(&desktop, offer.id, true).is_err());
  assert!(!d.inbox().exists() || std::fs::read_dir(d.inbox()).unwrap().count() == 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_accept_saves_without_asking_and_never_overwrites() {
  let (desktop, phone, d, p, _dirs) = setup(true).await;
  let mut pev = phone.events();
  for body in [10, 20] {
    let (path, _) = file(p.dir.path(), "notes.txt", body);
    let sent = Files::send(&phone, &id_of(&desktop), FileSource::Path(path.clone()))
      .await
      .unwrap();
    state(&mut pev, sent.id, |s| *s == TransferState::Done).await;
  }
  let mut names: Vec<_> = (std::fs::read_dir(d.inbox()).unwrap())
    .map(|e| e.unwrap().file_name().into_string().unwrap())
    .collect();
  names.sort();
  assert_eq!(names, ["notes (1).txt", "notes.txt"]);
  assert!(d.prompts.0.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_window_shows_the_offer_instead_of_a_prompt() {
  let (desktop, phone, d, p, _dirs) = setup(false).await;
  let mut dev = desktop.events();
  let _window = desktop.ui_presence();
  let (path, _) = file(p.dir.path(), "a", 1);
  Files::send(&phone, &id_of(&desktop), FileSource::Path(path.clone()))
    .await
    .unwrap();
  let offer = offered(&mut dev).await;
  assert!(d.prompts.0.lock().unwrap().is_empty());
  let listed = Files::list(&desktop).unwrap();
  assert_eq!(listed.iter().map(|t| t.id).collect::<Vec<_>>(), [offer.id]);
}

#[tokio::test(flavor = "multi_thread")]
async fn either_side_can_cancel() {
  let (desktop, phone, d, p, _dirs) = setup(false).await;
  let (mut dev, mut pev) = (desktop.events(), phone.events());
  // the sender withdraws its offer
  let (path, _) = file(p.dir.path(), "a", 1);
  let sent = Files::send(&phone, &id_of(&desktop), FileSource::Path(path.clone()))
    .await
    .unwrap();
  let offer = offered(&mut dev).await;
  Files::cancel(&phone, sent.id).unwrap();
  state(&mut pev, sent.id, |s| *s == TransferState::Cancelled).await;
  state(&mut dev, offer.id, |s| s.is_over()).await;

  // the receiver stops it mid-way
  let (path, _) = file(p.dir.path(), "big", 200 << 20);
  let sent = Files::send(&phone, &id_of(&desktop), FileSource::Path(path.clone()))
    .await
    .unwrap();
  let offer = offered(&mut dev).await;
  Files::decide(&desktop, offer.id, true).unwrap();
  state(&mut dev, offer.id, |s| *s == TransferState::Running).await;
  Files::cancel(&desktop, offer.id).unwrap();
  state(&mut dev, offer.id, |s| *s == TransferState::Cancelled).await;
  let t = state(&mut pev, sent.id, |s| s.is_over()).await;
  assert!(
    matches!(&t.state, TransferState::Failed(e) if e.contains("cancelled")),
    "{t:?}"
  );
  // the partial file is gone
  tokio::time::sleep(Duration::from_millis(200)).await;
  assert_eq!(std::fs::read_dir(d.inbox()).unwrap().count(), 0);
}

/// Offers `sent` as `offered` bytes with `hash`, as a broken or hostile
/// sender would; the receiver's reason for refusing
async fn refused(
  from: &Engine,
  to: &Engine,
  offered: Option<u64>,
  sent: &[u8],
  hash: [u8; 32],
) -> String {
  let offer = Offer {
    name: "../../escape".into(),
    size: offered,
  };
  let mut ch = (from.open_stream::<SendFile>(&id_of(to), &offer).await).unwrap();
  assert_eq!(ch.recv().await.unwrap(), Some(Answer::Accepted));
  let _ = ch.send(&Part::Data(sent.to_vec())).await;
  let _ = ch.send(&Part::End { hash }).await;
  format!("{:#}", ch.recv().await.unwrap_err())
}

#[tokio::test(flavor = "multi_thread")]
async fn damaged_or_oversized_files_are_refused() {
  let (desktop, phone, d, _p, _dirs) = setup(true).await;
  let good = *blake3::hash(b"abcd").as_bytes();
  let err = refused(&phone, &desktop, Some(4), b"abcd", [0; 32]).await;
  assert!(err.contains("damaged"), "{err}");
  let err = refused(&phone, &desktop, Some(2), b"abcd", good).await;
  assert!(err.contains("more bytes"), "{err}");
  let err = refused(&phone, &desktop, Some(9), b"abcd", good).await;
  assert!(err.contains("got 4 of 9"), "{err}");
  tokio::time::sleep(Duration::from_millis(200)).await;
  assert_eq!(std::fs::read_dir(d.inbox()).unwrap().count(), 0);
  assert!(!d.dir.path().join("escape").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn files_of_unknown_size_arrive() {
  let (desktop, phone, d, _p, _dirs) = setup(true).await;
  let mut dev = desktop.events();
  let offer = Offer {
    name: "stream.bin".into(),
    size: None,
  };
  let data: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
  let mut ch = (phone
    .open_stream::<SendFile>(&id_of(&desktop), &offer)
    .await)
    .unwrap();
  assert_eq!(ch.recv().await.unwrap(), Some(Answer::Accepted));
  for chunk in data.chunks(40_000) {
    ch.send(&Part::Data(chunk.to_vec())).await.unwrap();
  }
  let hash = *blake3::hash(&data).as_bytes();
  ch.send(&Part::End { hash }).await.unwrap();
  assert_eq!(ch.recv().await.unwrap(), Some(Answer::Saved));
  let got = next(
    &mut dev,
    |e| matches!(e, Event::Transfer(t) if t.state == TransferState::Done),
  )
  .await;
  let Event::Transfer(t) = got else {
    unreachable!()
  };
  assert_eq!(t.size, Some(200_000));
  assert_eq!(std::fs::read(d.inbox().join("stream.bin")).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread")]
async fn sending_needs_a_connected_device_with_files() {
  let (desktop, _d) = engine("desktop").await;
  let side = Side::new();
  let (path, _) = file(side.dir.path(), "a", 1);
  let dir = tempfile::tempdir().unwrap();
  let alone = Engine::start(settings("x"), dir.path(), side.services(false))
    .await
    .unwrap();
  assert!(
    Files::send(&alone, &id_of(&desktop), FileSource::Path(path.clone()))
      .await
      .is_err()
  );
  // the plain test engine runs no files service at all
  assert!(
    Files::send(&desktop, &id_of(&alone), FileSource::Path(path.clone()))
      .await
      .is_err()
  );
}

//! Resumable streams. A [`Pipe`] is one logical bi byte stream between two
//! paired devices that outlives the QUIC stream it started on: when that
//! connection breaks (cable pulled, Wi-Fi gone) or a better one comes up, the
//! opener carries it on over the best connection with [`Open::Resume`] and
//! both sides replay what the other has not acknowledged.
//!
//! Each direction is a byte sequence cut into [`Seg::Data`], closed by
//! [`Seg::Fin`] (which counts as one byte) and acknowledged by [`Seg::Ack`]
//! with the total received. Unacknowledged bytes stay buffered for the replay,
//! up to [`PIPE_CAP`] per pipe and [`BUDGET`] over all pipes.

use std::{
  collections::{HashMap, VecDeque},
  sync::{Arc, Mutex},
  time::Duration,
};

use anyhow::{Result, anyhow, bail};
use aurora_proto::{MAX_SEG, Open, Reply, Seg, decode, encode, read_frame, write_frame};
use aurora_transport::{Connection, RecvStream, SendStream};
use tokio::{
  sync::{Notify, Semaphore, mpsc, watch},
  time::{Instant, sleep, timeout, timeout_at},
};
use tracing::debug;

use crate::engine::Path;

/// Unacknowledged bytes one pipe buffers before its writer waits
pub const PIPE_CAP: usize = 16 << 20;
/// Unacknowledged bytes all pipes together buffer
pub const BUDGET: usize = 64 << 20;
/// How long a broken pipe waits for a connection to carry it on
pub const PATIENCE: Duration = Duration::from_secs(60);
/// Received bytes a pipe holds for its reader before it stops reading
const INBOX_CAP: usize = 16 << 20;
const ACK_EVERY: u64 = 256 << 10;
const ACK_DELAY: Duration = Duration::from_millis(100);
const RESUME_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct State {
  /// Bytes written but not acknowledged, from data offset `min(acked, written)`
  out: VecDeque<u8>,
  /// What the other side acknowledged, our `Fin` counting as one byte
  acked: u64,
  /// Data bytes the local user wrote
  written: u64,
  /// The local user finished its direction
  fin: bool,
  /// How far the current QUIC stream got, `Fin` counting
  sent: u64,
  /// Received bytes the local user has not read yet
  inbox: VecDeque<u8>,
  /// Bytes received in order, the other side's `Fin` counting
  received: u64,
  rx_fin: bool,
  ack_sent: u64,
  /// The local user dropped the pipe: incoming data is acknowledged and dropped
  rx_closed: bool,
  /// The local user dropped the pipe unfinished; tell the other side
  reset: Option<String>,
  failed: Option<String>,
  /// The driver ended
  over: bool,
}

impl State {
  fn end(&self) -> u64 {
    self.written + u64::from(self.fin)
  }

  /// Both directions closed and our `Fin` acknowledged
  fn complete(&self) -> bool {
    self.fin && self.acked == self.end() && self.rx_fin
  }

  /// The other side has everything before `n`; frees what it acknowledged
  fn ack(&mut self, n: u64, budget: &Semaphore) -> Result<()> {
    if n > self.end() {
      bail!("acknowledged more than was sent");
    }
    if n > self.acked {
      let freed = n.min(self.written) - self.acked.min(self.written);
      self.out.drain(..freed as usize);
      budget.add_permits(freed as usize);
      self.acked = n;
    }
    Ok(())
  }

  /// A new QUIC stream starts where the other side's `have` ends
  fn rewind(&mut self, have: u64, budget: &Semaphore) -> Result<()> {
    self.ack(have, budget)?;
    self.sent = have;
    self.ack_sent = 0;
    Ok(())
  }
}

struct Shared {
  state: Mutex<State>,
  /// Any change, for the user's reads and writes and for the driver
  changed: Notify,
  budget: Arc<Semaphore>,
}

impl Shared {
  /// Waits until `f` returns `Some`, rechecking on every change
  async fn wait<T>(&self, mut f: impl FnMut(&mut State) -> Option<T>) -> T {
    loop {
      let changed = self.changed.notified();
      tokio::pin!(changed);
      changed.as_mut().enable();
      if let Some(t) = f(&mut self.state.lock().unwrap()) {
        return t;
      }
      changed.await;
    }
  }

  fn update<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
    let t = f(&mut self.state.lock().unwrap());
    self.changed.notify_waiters();
    t
  }

  fn fail(&self, why: String) {
    self.update(|st| {
      st.failed.get_or_insert(why);
    });
  }

  /// Ends the driver: frees the replay buffer and wakes the user
  fn finish_driver(&self) {
    self.update(|st| {
      st.over = true;
      if !st.complete() {
        st.failed.get_or_insert_with(|| "stream ended".into());
      }
      let left = st.out.len();
      st.out.clear();
      self.budget.add_permits(left);
    });
  }
}

/// One end of a resumable stream. Dropping it before [`Pipe::finish`] resets
/// the stream; after it, the pipe still delivers what was written.
pub struct Pipe {
  shared: Arc<Shared>,
}

impl Pipe {
  /// Queues `data`, waiting while the replay buffer is full
  pub async fn write_all(&mut self, mut data: &[u8]) -> Result<()> {
    while !data.is_empty() {
      let room = (self.shared)
        .wait(|st| {
          if let Some(e) = &st.failed {
            return Some(Err(anyhow!("{e}")));
          }
          if st.fin {
            return Some(Err(anyhow!("write after finish")));
          }
          let room = PIPE_CAP - st.out.len();
          (room > 0).then_some(Ok(room))
        })
        .await?;
      let n = room.min(data.len()).min(PIPE_CAP / 4);
      let permits = self.shared.budget.acquire_many(n as u32).await?;
      permits.forget();
      self.shared.update(|st| {
        st.out.extend(&data[..n]);
        st.written += n as u64;
      });
      data = &data[n..];
    }
    Ok(())
  }

  /// Ends our direction; the other side reads EOF after the last byte
  pub fn finish(&mut self) {
    self.shared.update(|st| st.fin = true);
  }

  /// Reads what arrived, `0` at the end of the other side's direction
  pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
    (self.shared)
      .wait(|st| {
        if !st.inbox.is_empty() {
          let n = buf.len().min(st.inbox.len());
          for (b, x) in buf.iter_mut().zip(st.inbox.drain(..n)) {
            *b = x;
          }
          return Some(Ok(n));
        }
        if st.rx_fin {
          return Some(Ok(0));
        }
        st.failed.as_ref().map(|e| Err(anyhow!("{e}")))
      })
      .await
      .inspect(|_| self.shared.changed.notify_waiters())
  }

  /// Fills `buf`; `false` when the other side ended before its first byte
  pub async fn read_exact(&mut self, buf: &mut [u8]) -> Result<bool> {
    let mut got = 0;
    while got < buf.len() {
      match self.read(&mut buf[got..]).await? {
        0 if got == 0 => return Ok(false),
        0 => bail!("stream ended mid-frame"),
        n => got += n,
      }
    }
    Ok(true)
  }

  /// Gives up on the stream; the other side's reads and writes fail with `why`
  pub fn abort(self, why: &str) {
    self.shared.update(|st| {
      if !st.complete() && st.failed.is_none() {
        st.reset = Some(why.into());
        st.failed = Some(why.into());
      }
    });
  }

  /// Typed frames from here on
  pub fn framed<Tx: serde::Serialize, Rx: serde::de::DeserializeOwned>(
    self,
  ) -> super::Framed<Tx, Rx> {
    super::Framed::new(self)
  }

  /// Resolves once the other side acknowledged everything we wrote and our
  /// `finish`
  pub async fn flushed(&self) -> Result<()> {
    (self.shared)
      .wait(|st| {
        if st.fin && st.acked == st.end() {
          return Some(Ok(()));
        }
        st.failed.as_ref().map(|e| Err(anyhow!("{e}")))
      })
      .await
  }
}

impl Drop for Pipe {
  fn drop(&mut self) {
    self.shared.update(|st| {
      st.rx_closed = true;
      st.inbox.clear();
      if !st.fin && st.failed.is_none() {
        st.reset = Some("closed".into());
      }
    });
  }
}

/// A QUIC stream carrying a pipe, and the connection it is on
struct Carrier {
  send: SendStream,
  recv: RecvStream,
  conn: Connection,
}

/// A resume for an accepted pipe, with the opener's `have`
pub(crate) struct Resumption {
  carrier: (SendStream, RecvStream, Connection),
  have: u64,
}

type AcceptedPipe = (mpsc::Sender<Resumption>, Arc<Shared>);

/// The pipes this device accepted, so their opener can resume them. Kept a
/// while after they end, to answer a resume that raced their last ack.
#[derive(Default)]
pub(crate) struct Accepted {
  pipes: Mutex<HashMap<(String, u64), AcceptedPipe>>,
}

/// What every pipe of one engine shares
pub(crate) struct Pipes {
  pub(crate) accepted: Arc<Accepted>,
  budget: Arc<Semaphore>,
}

impl Default for Pipes {
  fn default() -> Self {
    Self {
      accepted: Arc::default(),
      budget: Arc::new(Semaphore::new(BUDGET)),
    }
  }
}

impl Pipes {
  fn shared(&self) -> Arc<Shared> {
    Arc::new(Shared {
      state: Mutex::default(),
      changed: Notify::new(),
      budget: self.budget.clone(),
    })
  }

  /// The opener's side, on a stream whose `Open::Stream` was answered.
  /// `best` follows the best connection to the device.
  pub(crate) fn opened(
    &self,
    sid: u64,
    priority: i32,
    (send, recv, conn): (SendStream, RecvStream, Connection),
    best: watch::Receiver<Option<Connection>>,
  ) -> Pipe {
    let shared = self.shared();
    let carrier = Carrier { send, recv, conn };
    let role = Role::Opener { sid, best };
    tokio::spawn(drive(shared.clone(), carrier, priority, role));
    Pipe { shared }
  }

  /// The acceptor's side, after it answered the `Open::Stream`
  pub(crate) fn accepted(
    &self,
    device: &str,
    sid: u64,
    priority: i32,
    (send, recv, conn): (SendStream, RecvStream, Connection),
  ) -> Pipe {
    let shared = self.shared();
    let (tx, rx) = mpsc::channel(1);
    let key = (device.to_owned(), sid);
    let table = self.accepted.clone();
    (table.pipes.lock().unwrap()).insert(key.clone(), (tx.clone(), shared.clone()));
    let carrier = Carrier { send, recv, conn };
    let driver = drive(shared.clone(), carrier, priority, Role::Acceptor(rx));
    tokio::spawn(async move {
      driver.await;
      sleep(PATIENCE).await;
      let mut pipes = table.pipes.lock().unwrap();
      // a new stream may have reused the id meanwhile
      if pipes.get(&key).is_some_and(|(t, _)| t.same_channel(&tx)) {
        pipes.remove(&key);
      }
    });
    Pipe { shared }
  }

  /// Serves an `Open::Resume` from `device`
  pub(crate) async fn resume(
    &self,
    device: &str,
    sid: u64,
    have: u64,
    (mut send, recv, conn): (SendStream, RecvStream, Connection),
  ) -> Result<()> {
    let found = (self.accepted.pipes.lock().unwrap())
      .get(&(device.to_owned(), sid))
      .cloned();
    let Some((tx, shared)) = found else {
      write_frame(&mut send, &Reply::Err("unknown stream".into())).await?;
      send.finish()?;
      return Ok(());
    };
    let over = shared.state.lock().unwrap().over;
    if !over {
      let carrier = (send, recv, conn);
      if let Err(mpsc::error::SendError(r)) = tx.send(Resumption { carrier, have }).await {
        (send, _, _) = r.carrier;
      } else {
        return Ok(());
      }
    }
    // the pipe ended: everything arrived, or it failed
    let reply = {
      let st = shared.state.lock().unwrap();
      match &st.failed {
        Some(e) => Reply::Err(e.clone()),
        None => Reply::Ok(encode(&st.received)?),
      }
    };
    write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(())
  }
}

enum Role {
  /// Carries the pipe on over the best connection to the device
  Opener {
    sid: u64,
    best: watch::Receiver<Option<Connection>>,
  },
  /// Waits for the opener to resume
  Acceptor(mpsc::Receiver<Resumption>),
}

enum Outcome {
  Done,
  Broken,
  Failed(String),
  /// The acceptor got a resume on another stream, answered only once the
  /// old stream stopped: its reader must not count bytes past our `have`
  Moved(Resumption),
}

async fn drive(shared: Arc<Shared>, first: Carrier, priority: i32, mut role: Role) {
  let mut carrier = Some(first);
  loop {
    let mut c = match carrier.take() {
      Some(c) => c,
      None => match reconnect(&shared, &mut role).await {
        Ok(c) => c,
        Err(e) => {
          debug!("stream gave up: {e:#}");
          shared.fail(format!("{e:#}"));
          break;
        }
      },
    };
    let _ = c.send.set_priority(priority);
    let outcome = tokio::select! {
      o = carry(&shared, &mut c.send, &mut c.recv) => o,
      o = interrupt(&c.conn, &mut role) => o,
    };
    match outcome {
      Outcome::Done => {
        let _ = c.send.finish();
        break;
      }
      Outcome::Failed(why) => {
        // finish, not reset: a reset would drop the `Seg::Reset` telling why
        let _ = c.send.finish();
        shared.fail(why);
        break;
      }
      Outcome::Broken if shared.state.lock().unwrap().complete() => {
        let _ = c.send.finish();
        break;
      }
      Outcome::Broken => {
        let _ = c.send.reset(0u32.into());
      }
      Outcome::Moved(r) => {
        let _ = c.send.reset(0u32.into());
        match answer_resume(&shared, r).await {
          Ok(next) => carrier = Some(next),
          // that stream broke too; wait for the next resume
          Err(e) => debug!("resume failed: {e:#}"),
        }
      }
    }
  }
  shared.finish_driver();
}

/// Moves the bytes over one QUIC stream until the pipe is done or the stream
/// breaks
async fn carry(shared: &Shared, send: &mut SendStream, recv: &mut RecvStream) -> Outcome {
  let read = async {
    loop {
      shared
        .wait(|st| (st.inbox.len() < INBOX_CAP).then_some(()))
        .await;
      let Ok(seg) = read_frame::<_, Seg>(recv).await else {
        return Outcome::Broken;
      };
      let res = shared.update(|st| {
        match seg {
          Seg::Data(data) if !st.rx_fin => {
            st.received += data.len() as u64;
            if !st.rx_closed {
              st.inbox.extend(data);
            }
          }
          Seg::Data(_) => return Err("data after the end".into()),
          Seg::Fin if !st.rx_fin => {
            st.rx_fin = true;
            st.received += 1;
          }
          Seg::Fin => {}
          Seg::Ack(n) => st.ack(n, &shared.budget).map_err(|e| e.to_string())?,
          Seg::Reset(why) => return Err(format!("closed by the device: {why}")),
        }
        Ok(())
      });
      if let Err(why) = res {
        return Outcome::Failed(why);
      }
    }
  };
  let write = async {
    loop {
      // idle until there is work; a small ack waits up to ACK_DELAY for
      // company, so quiet pipes cost no wakeups
      let urgent = shared
        .wait(|st| match next_job::<false>(st) {
          Some(job) => Some(Some(job)),
          None => (st.received > st.ack_sent).then_some(None),
        })
        .await;
      let job = match urgent {
        Some(job) => job,
        None => match timeout(ACK_DELAY, shared.wait(next_job::<false>)).await {
          Ok(job) => job,
          Err(_) => match shared.wait(|st| Some(next_job::<true>(st))).await {
            Some(job) => job,
            None => continue,
          },
        },
      };
      let seg = match job {
        Job::Send(seg) => seg,
        Job::Reset(why) => {
          let _ = write_frame(send, &Seg::Reset(why.clone())).await;
          return Outcome::Failed(why);
        }
        Job::Done => return Outcome::Done,
      };
      if write_frame(send, &seg).await.is_err() {
        return Outcome::Broken;
      }
    }
  };
  tokio::select! {
    o = read => o,
    o = write => o,
  }
}

enum Job {
  Send(Seg),
  Reset(String),
  Done,
}

/// What the writer sends next. `LATE`: the ack delay passed, so any unsent
/// ack goes out.
fn next_job<const LATE: bool>(st: &mut State) -> Option<Job> {
  if let Some(why) = st.reset.take() {
    return Some(Job::Reset(why));
  }
  let pending = st.received - st.ack_sent;
  if pending > 0 && (LATE || pending >= ACK_EVERY || st.rx_fin) {
    st.ack_sent = st.received;
    return Some(Job::Send(Seg::Ack(st.received)));
  }
  if st.sent < st.written {
    let from = (st.sent - st.acked.min(st.written)) as usize;
    let n = ((st.written - st.sent) as usize).min(MAX_SEG);
    st.sent += n as u64;
    let data = st.out.range(from..from + n).copied().collect();
    return Some(Job::Send(Seg::Data(data)));
  }
  if st.fin && st.sent == st.written {
    st.sent += 1;
    return Some(Job::Send(Seg::Fin));
  }
  st.complete().then_some(Job::Done)
}

/// Ends the current stream from outside: the opener saw a better
/// connection than `conn` come up, or the acceptor got a resume
async fn interrupt(conn: &Connection, role: &mut Role) -> Outcome {
  match role {
    Role::Opener { best, .. } => loop {
      let better = best
        .borrow_and_update()
        .as_ref()
        .is_some_and(|b| b.stable_id() != conn.stable_id() && Path::of(b) < Path::of(conn));
      if better {
        return Outcome::Broken;
      }
      if best.changed().await.is_err() {
        return std::future::pending().await;
      }
    },
    Role::Acceptor(rx) => match rx.recv().await {
      Some(r) => Outcome::Moved(r),
      None => std::future::pending().await,
    },
  }
}

async fn answer_resume(shared: &Shared, r: Resumption) -> Result<Carrier> {
  let (mut send, recv, conn) = r.carrier;
  let have = shared.update(|st| {
    st.rewind(r.have, &shared.budget)?;
    anyhow::Ok(st.received)
  })?;
  write_frame(&mut send, &Reply::Ok(encode(&have)?)).await?;
  Ok(Carrier { send, recv, conn })
}

/// A new stream for a broken pipe: the opener dials the best connection, the
/// acceptor waits for it to
async fn reconnect(shared: &Shared, role: &mut Role) -> Result<Carrier> {
  let deadline = Instant::now() + PATIENCE;
  let reset = shared.wait(|st| st.reset.clone());
  tokio::pin!(reset);
  match role {
    Role::Acceptor(rx) => tokio::select! {
      r = timeout_at(deadline, rx.recv()) => match r {
        Ok(Some(r)) => answer_resume(shared, r).await,
        _ => bail!("the device did not come back"),
      },
      why = &mut reset => bail!("{why}"),
    },
    Role::Opener { sid, best } => loop {
      let conn = tokio::select! {
        // a closed one lingers when the device was removed without a goodbye
        c = timeout_at(deadline, best.wait_for(|c| c.as_ref().is_some_and(|c| c.close_reason().is_none()))) => match c {
          Ok(Ok(c)) => c.clone().expect("waited for some"),
          Ok(Err(_)) => bail!("the device was removed"),
          Err(_) => bail!("the device did not come back"),
        },
        why = &mut reset => bail!("{why}"),
      };
      let have = shared.state.lock().unwrap().received;
      match resume_on(&conn, *sid, have).await {
        Ok(Ok((send, recv, peer_have))) => {
          shared.update(|st| st.rewind(peer_have, &shared.budget))?;
          return Ok(Carrier { send, recv, conn });
        }
        Ok(Err(e)) => return Err(e),
        // this connection broke too; wait for the next
        Err(e) => {
          debug!("resume failed: {e:#}");
          match timeout_at(deadline, best.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => bail!("the device was removed"),
            Err(_) => bail!("the device did not come back"),
          }
        }
      }
    },
  }
}

type Resumed = Result<(SendStream, RecvStream, u64)>;

/// Outer error: the connection failed, try another. Inner: the device refused.
async fn resume_on(conn: &Connection, sid: u64, have: u64) -> Result<Resumed> {
  timeout(RESUME_TIMEOUT, async {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_frame(&mut send, &Open::Resume { sid, have }).await?;
    Ok(match read_frame::<_, Reply>(&mut recv).await? {
      Reply::Ok(body) => Ok((send, recv, decode(&body)?)),
      Reply::Err(e) => Err(anyhow!("{e}")),
      Reply::Unsupported | Reply::Denied => Err(anyhow!("resume refused")),
    })
  })
  .await
  .map_err(|_| anyhow!("resume timed out"))?
}

#[cfg(test)]
mod tests {
  use super::*;

  fn state() -> (State, Semaphore) {
    (State::default(), Semaphore::new(BUDGET))
  }

  #[test]
  fn acks_free_the_replay_buffer_and_count_fin() {
    let (mut st, budget) = state();
    budget.try_acquire_many(10).unwrap().forget();
    st.out.extend(0..10u8);
    (st.written, st.fin) = (10, true);
    st.ack(4, &budget).unwrap();
    assert_eq!((st.out.len(), st.acked), (6, 4));
    assert!(st.ack(12, &budget).is_err());
    st.ack(11, &budget).unwrap();
    assert!(st.out.is_empty());
    assert_eq!(budget.available_permits(), BUDGET);
    st.rx_fin = true;
    assert!(st.complete());
  }

  #[test]
  fn jobs_replay_from_the_rewind_point() {
    let (mut st, budget) = state();
    budget.try_acquire_many(5).unwrap().forget();
    st.out.extend([1, 2, 3, 4, 5]);
    (st.written, st.fin) = (5, true);
    let Some(Job::Send(Seg::Data(d))) = next_job::<false>(&mut st) else {
      panic!()
    };
    assert_eq!(d, [1, 2, 3, 4, 5]);
    assert!(matches!(
      next_job::<false>(&mut st),
      Some(Job::Send(Seg::Fin))
    ));
    // the stream broke after the other side got two bytes
    st.rewind(2, &budget).unwrap();
    let Some(Job::Send(Seg::Data(d))) = next_job::<false>(&mut st) else {
      panic!()
    };
    assert_eq!(d, [3, 4, 5]);
    assert!(matches!(
      next_job::<false>(&mut st),
      Some(Job::Send(Seg::Fin))
    ));
    assert!(next_job::<false>(&mut st).is_none());
  }

  #[test]
  fn acks_wait_unless_late_or_large() {
    let (mut st, _) = state();
    st.received = 10;
    assert!(next_job::<false>(&mut st).is_none());
    assert!(matches!(
      next_job::<true>(&mut st),
      Some(Job::Send(Seg::Ack(10)))
    ));
    st.received += ACK_EVERY;
    assert!(matches!(
      next_job::<false>(&mut st),
      Some(Job::Send(Seg::Ack(_)))
    ));
  }
}

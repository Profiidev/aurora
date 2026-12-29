//! What paired devices say to each other once connected.
//!
//! A feature is a [`Service`]: a type that owns its state, registers the
//! kinds it receives and hears when a device connects or goes. Each binary
//! picks its services at runtime ([`Services`], passed to `Engine::start`).
//! Its kinds are types implementing one of:
//!
//! - [`PeerMessage`]: one-way, sent with [`Engine::notify`]
//! - [`PeerRequest`]: answered, sent with [`Engine::request`]
//! - [`PeerStream`]: a resumable typed channel that can switch to raw bytes,
//!   opened with [`Engine::open_stream`]; it survives the connection it
//!   started on (see [`pipe`])
//! - [`PeerDatagram`]: unreliable and unordered, for real-time data, sent with
//!   [`Engine::send_datagram`]
//!
//! Messages and requests travel on their own QUIC stream, whose first frame
//! is an [`Open`] naming the `KIND` (`service:verb`); if their connection
//! fails they are retried once on another one. Datagrams carry a fixed
//! `ID` instead. A device that does not know a kind ignores a message or
//! datagram and answers a request or stream with [`Reply::Unsupported`];
//! one the sender may not use answers [`Reply::Denied`]. Peers learn which
//! services the other side runs from its `Hello` ([`PeerCtx::supports`]).

mod framed;
pub(crate) mod pipe;
mod registry;

use std::{future::Future, sync::Arc, time::Duration};

use anyhow::{Result, anyhow, bail};
use aurora_proto::{Open, Reply, decode, encode, read_frame, write_frame};
use aurora_transport::{Connection, RecvStream, SendStream};
use serde::{Serialize, de::DeserializeOwned};
use tokio::time::timeout;
use tracing::debug;

pub use self::{
  framed::Framed,
  pipe::Pipe,
  registry::{Registrar, Services},
};
use crate::engine::Engine;
pub use crate::engine::Path;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// A feature: its state, the kinds it receives and its connection hooks
pub trait Service: Send + Sync + Sized + 'static {
  /// Unique, the prefix of its kinds (`NAME:verb`) and its permission scope
  const NAME: &'static str;

  /// Registers the kinds this service receives
  fn register(r: &mut Registrar<'_, Self>);

  /// A paired device connected (its first connection came up)
  fn connected(self: Arc<Self>, ctx: PeerCtx) -> impl Future<Output = Result<()>> + Send {
    let _ = ctx;
    async { Ok(()) }
  }

  /// A paired device lost its last connection
  fn disconnected(&self, device: &str) {
    let _ = device;
  }
}

/// What a handler knows about where a message came from
#[derive(Clone)]
pub struct PeerCtx {
  pub engine: Arc<Engine>,
  /// Hex id of the paired device that sent it
  pub device: String,
}

impl PeerCtx {
  /// How messages reach the device right now, `None` once it is gone
  pub fn path(&self) -> Option<Path> {
    self.engine.path(&self.device)
  }

  /// The device runs service `S`
  pub fn supports<S: Service>(&self) -> bool {
    self.engine.supports::<S>(&self.device)
  }
}

/// One-way: fire and forget, one QUIC uni stream per message
pub trait PeerMessage: 'static {
  type Service: Service;
  const KIND: &'static str;
  /// QUIC stream priority, higher first
  const PRIORITY: i32 = 0;
  type Body: Serialize + DeserializeOwned + Send + Sync + 'static;

  fn handle(
    service: Arc<Self::Service>,
    body: Self::Body,
    ctx: PeerCtx,
  ) -> impl Future<Output = Result<()>> + Send;
}

/// Request and response on one bi stream
pub trait PeerRequest: 'static {
  type Service: Service;
  const KIND: &'static str;
  const PRIORITY: i32 = 0;
  /// How long the sender waits for the answer
  const TIMEOUT: Duration = REQUEST_TIMEOUT;
  type Req: Serialize + DeserializeOwned + Send + Sync + 'static;
  type Resp: Serialize + DeserializeOwned + Send + 'static;

  fn handle(
    service: Arc<Self::Service>,
    req: Self::Req,
    ctx: PeerCtx,
  ) -> impl Future<Output = Result<Self::Resp>> + Send;
}

/// A long-lived resumable channel: the opener sends a `Header`, then both
/// sides send typed frames, `Up` from the opener and `Down` from the handler,
/// or switch to raw bytes with [`Framed::into_pipe`]. Dropping it before
/// `finish` resets it on both sides.
pub trait PeerStream: 'static {
  type Service: Service;
  const KIND: &'static str;
  const PRIORITY: i32 = 0;
  type Header: Serialize + DeserializeOwned + Send + Sync + 'static;
  type Up: Serialize + DeserializeOwned + Send + 'static;
  type Down: Serialize + DeserializeOwned + Send + 'static;

  fn handle(
    service: Arc<Self::Service>,
    header: Self::Header,
    ctx: PeerCtx,
    channel: Framed<Self::Down, Self::Up>,
  ) -> impl Future<Output = Result<()>> + Send;
}

/// Unreliable, unordered, one QUIC datagram each: for real-time data where a
/// late packet is worthless. Bodies must fit the connection's datagram size
/// (about 1.2 KB).
pub trait PeerDatagram: 'static {
  type Service: Service;
  /// Unique over all services; registering two with one id panics
  const ID: u16;
  type Body: Serialize + DeserializeOwned + Send + Sync + 'static;

  /// Runs on the connection's receive loop: hand work off, do not block
  fn handle(service: &Arc<Self::Service>, body: Self::Body, ctx: &PeerCtx) -> Result<()>;
}

/// Serves an incoming uni stream: a one-way message
pub(crate) async fn dispatch_uni(ctx: PeerCtx, mut recv: RecvStream) {
  let res = async {
    let Open::Message { kind, body } = read_frame(&mut recv).await? else {
      bail!("not a message on a uni stream");
    };
    match ctx.engine.services().notify_handler(&kind) {
      Some((service, f)) if ctx.engine.allowed(&ctx.device, service) => f(body, ctx.clone()).await,
      Some(_) => {
        debug!("denied message {kind}");
        Ok(())
      }
      None => {
        debug!("ignored unknown message {kind}");
        Ok(())
      }
    }
  }
  .await;
  if let Err(e) = res {
    debug!("message from {}: {e:#}", ctx.device);
  }
}

/// Serves an incoming bi stream: a request, a stream or a resume
pub(crate) async fn dispatch_bi(
  ctx: PeerCtx,
  conn: Connection,
  mut send: SendStream,
  mut recv: RecvStream,
) {
  let res = async {
    let services = ctx.engine.services();
    match read_frame(&mut recv).await? {
      Open::Request { kind, body } => {
        let reply = match services.request_handler(&kind) {
          None => Reply::Unsupported,
          Some((service, _)) if !ctx.engine.allowed(&ctx.device, service) => Reply::Denied,
          Some((_, f)) => match f(body, ctx.clone()).await {
            Ok(body) => Reply::Ok(body),
            Err(e) => Reply::Err(format!("{e:#}")),
          },
        };
        write_frame(&mut send, &reply).await?;
        send.finish()?;
        Ok(())
      }
      Open::Stream { kind, sid, header } => {
        let (f, priority) = match services.stream_handler(&kind) {
          Some((service, _, _)) if !ctx.engine.allowed(&ctx.device, service) => {
            return refuse(send, Reply::Denied).await;
          }
          Some((_, f, priority)) => (f, priority),
          None => return refuse(send, Reply::Unsupported).await,
        };
        write_frame(&mut send, &Reply::Ok(Vec::new())).await?;
        let pipe = (ctx.engine.pipes()).accepted(&ctx.device, sid, priority, (send, recv, conn));
        f(header, ctx.clone(), pipe).await
      }
      Open::Resume { sid, have } => {
        (ctx.engine.pipes())
          .resume(&ctx.device, sid, have, (send, recv, conn))
          .await
      }
      Open::Message { .. } => bail!("message on a bi stream"),
    }
  }
  .await;
  if let Err(e) = res {
    debug!("stream from {}: {e:#}", ctx.device);
  }
}

async fn refuse(mut send: SendStream, reply: Reply) -> Result<()> {
  write_frame(&mut send, &reply).await?;
  send.finish()?;
  Ok(())
}

/// Serves an incoming datagram: a two byte id, then the body
pub(crate) fn dispatch_datagram(ctx: &PeerCtx, data: &[u8]) {
  let res = (|| {
    let (id, body) = data
      .split_first_chunk::<2>()
      .ok_or_else(|| anyhow!("short datagram"))?;
    let id = u16::from_be_bytes(*id);
    match ctx.engine.services().datagram_handler(id) {
      Some((service, f)) if ctx.engine.allowed(&ctx.device, service) => f(body, ctx),
      _ => Ok(()),
    }
  })();
  if let Err(e) = res {
    debug!("datagram from {}: {e:#}", ctx.device);
  }
}

fn check(kind: &str, reply: Reply) -> Result<Vec<u8>> {
  match reply {
    Reply::Ok(body) => Ok(body),
    Reply::Err(e) => Err(anyhow!("{kind}: {e}")),
    Reply::Unsupported => Err(anyhow!("{kind} is not supported by the device")),
    Reply::Denied => Err(anyhow!("{kind} is not allowed by the device")),
  }
}

/// Sends a message on `conn`, for when the device is no longer in the live
/// table
pub(crate) async fn notify_on<M: PeerMessage>(conn: &Connection, body: &M::Body) -> Result<()> {
  let open = Open::Message {
    kind: M::KIND.into(),
    body: encode(body)?,
  };
  let mut send = conn.open_uni().await?;
  let _ = send.set_priority(M::PRIORITY);
  write_frame(&mut send, &open).await?;
  send.finish()?;
  Ok(())
}

/// Runs `attempt` on the best connection to `device`, and once more on the
/// next one if the connection failed. `attempt`'s outer error is a broken
/// connection, its inner one the device's answer.
async fn with_retry<T, F>(
  engine: &Engine,
  device: &str,
  attempt: impl Fn(Connection) -> F,
) -> Result<T>
where
  F: Future<Output = Result<Result<T>>>,
{
  let conns = engine.conns(device);
  let mut last = anyhow!("device is not connected");
  for conn in conns.into_iter().take(2) {
    match attempt(conn).await {
      Ok(res) => return res,
      Err(e) => last = e,
    }
  }
  Err(last)
}

impl Engine {
  /// Sends a one-way message to a connected device
  pub async fn notify<M: PeerMessage>(&self, device: &str, body: &M::Body) -> Result<()> {
    with_retry(self, device, |conn| async move {
      notify_on::<M>(&conn, body).await.map(Ok)
    })
    .await
  }

  /// [`Engine::notify`] to every connected device
  pub async fn notify_all<M: PeerMessage>(&self, body: &M::Body) {
    for device in self.connected() {
      if let Err(e) = self.notify::<M>(&device, body).await {
        debug!("{} to {device}: {e:#}", M::KIND);
      }
    }
  }

  /// Asks a connected device and waits for its answer
  pub async fn request<R: PeerRequest>(&self, device: &str, req: &R::Req) -> Result<R::Resp> {
    let open = Open::Request {
      kind: R::KIND.into(),
      body: encode(req)?,
    };
    let open = &open;
    with_retry(self, device, |conn| async move {
      let (mut send, mut recv) = conn.open_bi().await?;
      let _ = send.set_priority(R::PRIORITY);
      write_frame(&mut send, open).await?;
      send.finish()?;
      // a timeout is the device's answer: asking again would wait twice
      let reply = match timeout(R::TIMEOUT, read_frame::<_, Reply>(&mut recv)).await {
        Ok(reply) => reply?,
        Err(_) => return Ok(Err(anyhow!("{} timed out", R::KIND))),
      };
      Ok(check(R::KIND, reply).and_then(|body| decode(&body)))
    })
    .await
  }

  /// Opens a resumable typed channel to a connected device's `S` handler
  pub async fn open_stream<S: PeerStream>(
    &self,
    device: &str,
    header: &S::Header,
  ) -> Result<Framed<S::Up, S::Down>> {
    let sid = self.next_sid();
    let open = Open::Stream {
      kind: S::KIND.into(),
      sid,
      header: encode(header)?,
    };
    let open = &open;
    let carrier = with_retry(self, device, |conn| async move {
      let (mut send, mut recv) = conn.open_bi().await?;
      // once the open may have arrived, another try could start the
      // handler twice
      let opened = async {
        let _ = send.set_priority(S::PRIORITY);
        write_frame(&mut send, open).await?;
        match timeout(REQUEST_TIMEOUT, read_frame::<_, Reply>(&mut recv)).await {
          Ok(reply) => check(S::KIND, reply?),
          Err(_) => Err(anyhow!("{} timed out", S::KIND)),
        }
      };
      Ok(opened.await.map(|_| (send, recv, conn)))
    })
    .await?;
    let pipe = (self.pipes()).opened(sid, S::PRIORITY, carrier, self.best_conn(device));
    Ok(Framed::new(pipe))
  }

  /// Sends a datagram to a connected device on its best connection
  pub fn send_datagram<D: PeerDatagram>(&self, device: &str, body: &D::Body) -> Result<()> {
    let conn =
      (self.conns(device).into_iter().next()).ok_or_else(|| anyhow!("device is not connected"))?;
    let mut buf = D::ID.to_be_bytes().to_vec();
    buf.extend(encode(body)?);
    let max = conn.max_datagram_size().unwrap_or(0);
    if buf.len() > max {
      bail!("datagram of {} bytes over the limit of {max}", buf.len());
    }
    conn.send_datagram(buf.into())?;
    Ok(())
  }
}

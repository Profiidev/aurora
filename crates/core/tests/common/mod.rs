#![allow(dead_code)]

use std::{sync::Arc, time::Duration};

use anyhow::Result;
use aurora_core::{
  engine::{Engine, Settings},
  peer::{Framed, PeerCtx, PeerStream, Registrar, Service, Services},
  services::Battery,
  types::Event,
};
use aurora_transport::LinkKind;
use tokio::{sync::broadcast::Receiver, task::JoinHandle, time::timeout};

pub fn settings(name: &str) -> Settings {
  Settings {
    name: name.into(),
    os: "Linux".into(),
    pairing_timeout: Duration::from_secs(60),
    discovery: false,
    port: None,
    relay: false,
    usb: false,
    bluetooth: false,
    background: None,
  }
}

/// What the engines in tests run unless a test says otherwise
pub fn services() -> Services {
  Services::new().with(Battery::default())
}

pub async fn engine(name: &str) -> (Arc<Engine>, tempfile::TempDir) {
  let dir = tempfile::tempdir().unwrap();
  (
    Engine::start(settings(name), dir.path(), services())
      .await
      .unwrap(),
    dir,
  )
}

pub async fn next(rx: &mut Receiver<Event>, pred: impl Fn(&Event) -> bool) -> Event {
  timeout(Duration::from_secs(15), async {
    loop {
      let event = rx.recv().await.unwrap();
      if pred(&event) {
        return event;
      }
    }
  })
  .await
  .expect("timed out waiting for event")
}

pub async fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
  for _ in 0..150 {
    if f() {
      return;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
  }
  panic!("timed out waiting for {what}");
}

/// Pairs two engines with `target` as the link (QR, nearby entry)
pub async fn pair_via(desktop: &Arc<Engine>, phone: &Arc<Engine>, target: &str) {
  let (mut dev, mut pev) = (desktop.events(), phone.events());
  phone.connect(target).await.unwrap();
  next(&mut dev, |e| matches!(e, Event::CodeReady(_))).await;
  next(&mut pev, |e| matches!(e, Event::CodeReady(_))).await;
  desktop.decide(true).unwrap();
  phone.decide(true).unwrap();
  next(&mut dev, |e| matches!(e, Event::Paired(_))).await;
  next(&mut pev, |e| matches!(e, Event::Paired(_))).await;
}

/// Pairs over the desktop's pairing link and waits until both are connected
pub async fn paired() -> (Arc<Engine>, Arc<Engine>, [tempfile::TempDir; 2]) {
  paired_with(services).await
}

/// [`paired`] with both engines running `services`
pub async fn paired_with(
  services: impl Fn() -> Services,
) -> (Arc<Engine>, Arc<Engine>, [tempfile::TempDir; 2]) {
  let start = |name: &'static str| {
    let services = services();
    async move {
      let dir = tempfile::tempdir().unwrap();
      let e = Engine::start(settings(name), dir.path(), services)
        .await
        .unwrap();
      (e, dir)
    }
  };
  let (desktop, d) = start("desktop").await;
  let (phone, p) = start("phone").await;
  let mut dev = desktop.events();
  let info = desktop.start_pairing().unwrap();
  pair_via(&desktop, &phone, &info.link).await;
  next(&mut dev, |e| matches!(e, Event::DeviceConnected(_))).await;
  wait_for("phone connected", || {
    phone.devices().iter().all(|d| d.connected)
  })
  .await;
  (desktop, phone, [d, p])
}

/// An in-memory USB cable between two engines; abort to unplug
pub fn cable(a: &Engine, b: &Engine) -> JoinHandle<()> {
  link(LinkKind::Usb, a, b)
}

/// An in-memory link of `kind` between two engines; abort to cut it
pub fn link(kind: LinkKind, a: &Engine, b: &Engine) -> JoinHandle<()> {
  let (x, y) = tokio::io::duplex(1 << 16);
  let (xr, xw) = tokio::io::split(x);
  let (yr, yw) = tokio::io::split(y);
  let (la, lb) = (a.links().clone(), b.links().clone());
  tokio::spawn(async move {
    let _ = tokio::join!(la.attach(kind, xr, xw), lb.attach(kind, yr, yw));
  })
}

/// Hex id of an engine, as other engines address it
pub fn id_of(e: &Engine) -> String {
  aurora_core::pairing::hex(&e.id())
}

/// Bulk data for the tests: [`Sink`]
pub struct Bulk;

impl Service for Bulk {
  const NAME: &'static str = "bulk";

  fn register(r: &mut Registrar<'_, Self>) {
    r.stream::<Sink>();
  }
}

/// Reads raw bytes to the end and answers with their BLAKE3 hash
pub struct Sink;

impl PeerStream for Sink {
  type Service = Bulk;
  const KIND: &'static str = "bulk:sink";
  type Header = ();
  type Up = ();
  type Down = ();

  async fn handle(_: Arc<Bulk>, (): (), _ctx: PeerCtx, ch: Framed<(), ()>) -> Result<()> {
    let mut pipe = ch.into_pipe();
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
      let n = pipe.read(&mut buf).await?;
      if n == 0 {
        break;
      }
      hasher.update(&buf[..n]);
    }
    pipe.write_all(hasher.finalize().as_bytes()).await?;
    pipe.finish();
    pipe.flushed().await
  }
}

/// [`services`] with [`Bulk`]
pub fn with_bulk() -> Services {
  services().with(Bulk)
}

/// Sends `len` bytes to the other side's [`Sink`] and checks the hash it
/// answers with
pub async fn sink(from: &Engine, to: &Engine, len: usize) {
  let ch = from.open_stream::<Sink>(&id_of(to), &()).await.unwrap();
  let mut pipe = ch.into_pipe();
  let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
  let transfer = async {
    for chunk in data.chunks(1 << 20) {
      pipe.write_all(chunk).await.unwrap();
    }
    pipe.finish();
    let mut hash = [0u8; 32];
    assert!(pipe.read_exact(&mut hash).await.unwrap());
    hash
  };
  let hash = timeout(Duration::from_secs(90), transfer)
    .await
    .expect("transfer timed out");
  assert_eq!(&hash, blake3::hash(&data).as_bytes());
}

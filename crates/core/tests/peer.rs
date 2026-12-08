//! Services and the kinds paired devices exchange

mod common;

use std::{
  sync::{Arc, Mutex},
  time::Duration,
};

use anyhow::Result;
use aurora_core::{
  peer::{Framed, PeerCtx, PeerDatagram, PeerRequest, PeerStream, Registrar, Service, Services},
  services::{
    Battery,
    battery::{Level, Status},
    core::Ping,
  },
  types::Event,
};
use common::*;
use serde::{Deserialize, Serialize};

/// A service for the tests: echoes, records hooks and beeps
#[derive(Default)]
struct Test {
  connected: Mutex<Vec<String>>,
  gone: Mutex<Vec<String>>,
  beeps: Mutex<Vec<u32>>,
}

impl Service for Test {
  const NAME: &'static str = "test";

  fn register(r: &mut Registrar<'_, Self>) {
    r.request::<WhoAmI>().stream::<Echo>().datagram::<Beep>();
  }

  async fn connected(self: Arc<Self>, ctx: PeerCtx) -> Result<()> {
    self.connected.lock().unwrap().push(ctx.device);
    Ok(())
  }

  fn disconnected(&self, device: &str) {
    self.gone.lock().unwrap().push(device.into());
  }
}

fn with_test() -> Services {
  services().with(Test::default()).with(Bulk)
}

struct WhoAmI;

impl PeerRequest for WhoAmI {
  type Service = Test;
  const KIND: &'static str = "test:whoami";
  type Req = ();
  type Resp = String;

  async fn handle(_: Arc<Test>, (): (), ctx: PeerCtx) -> Result<String> {
    Ok(ctx.device)
  }
}

/// Known to the sender only
struct Unknown;

impl PeerRequest for Unknown {
  type Service = Test;
  const KIND: &'static str = "test:unknown";
  type Req = u32;
  type Resp = u32;

  async fn handle(_: Arc<Test>, req: u32, _ctx: PeerCtx) -> Result<u32> {
    Ok(req)
  }
}

#[derive(Serialize, Deserialize)]
struct Prefix(String);

/// Answers every line with the header's prefix in front
struct Echo;

impl PeerStream for Echo {
  type Service = Test;
  const KIND: &'static str = "test:echo";
  type Header = Prefix;
  type Up = String;
  type Down = String;

  async fn handle(
    _: Arc<Test>,
    header: Prefix,
    _ctx: PeerCtx,
    mut ch: Framed<String, String>,
  ) -> Result<()> {
    while let Some(line) = ch.recv().await? {
      ch.send(&format!("{}{line}", header.0)).await?;
    }
    ch.finish();
    ch.flushed().await
  }
}

struct Beep;

impl PeerDatagram for Beep {
  type Service = Test;
  const ID: u16 = 0x7e57;
  type Body = u32;

  fn handle(test: &Arc<Test>, n: u32, _ctx: &PeerCtx) -> Result<()> {
    test.beeps.lock().unwrap().push(n);
    Ok(())
  }
}

#[tokio::test(flavor = "multi_thread")]
async fn battery_status_reaches_the_other_side() {
  let (desktop, phone, _dirs) = paired().await;
  let mut dev = desktop.events();
  let level = Level {
    battery: Some(42),
    charging: true,
  };
  Battery::set_local(&phone, level).await.unwrap();
  next(
    &mut dev,
    |e| matches!(e, Event::DeviceConnected(s) if s.battery == Some(42) && s.charging),
  )
  .await;
  let d = &desktop.devices()[0];
  assert_eq!((d.battery, d.charging), (Some(42), true));
}

#[tokio::test(flavor = "multi_thread")]
async fn battery_is_sent_on_connect() {
  let (desktop, _d) = engine("desktop").await;
  let (phone, _p) = engine("phone").await;
  let level = Level {
    battery: Some(9),
    charging: false,
  };
  Battery::set_local(&phone, level).await.unwrap();
  let info = desktop.start_pairing().unwrap();
  pair_via(&desktop, &phone, &info.link).await;
  wait_for("battery", || {
    (desktop.devices().first()).is_some_and(|d| d.battery == Some(9))
  })
  .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ping_is_answered() {
  let (desktop, phone, _dirs) = paired().await;
  desktop.request::<Ping>(&id_of(&phone), &()).await.unwrap();
  phone.request::<Ping>(&id_of(&desktop), &()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn hello_announces_services_and_hooks_run() {
  let (desktop, phone, _dirs) = paired_with(with_test).await;
  let pid = id_of(&phone);
  let services = &desktop.devices()[0].services;
  for s in ["core", "battery", "test"] {
    assert!(services.iter().any(|x| x == s), "{s} in {services:?}");
  }
  assert!(desktop.supports::<Test>(&pid));
  let test = desktop.service::<Test>().unwrap();
  wait_for("connected hook", || {
    test.connected.lock().unwrap().contains(&pid)
  })
  .await;
  phone.shutdown().await;
  wait_for("disconnected hook", || {
    test.gone.lock().unwrap().contains(&pid)
  })
  .await;
  assert!(!desktop.supports::<Test>(&pid));
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_kinds_are_unsupported_and_the_connection_survives() {
  let (desktop, phone, _dirs) = paired().await;
  let pid = id_of(&phone);
  assert!(!desktop.supports::<Test>(&pid));
  let err = desktop.request::<Unknown>(&pid, &1).await.unwrap_err();
  assert!(format!("{err:#}").contains("not supported"), "{err:#}");
  let err = (desktop.open_stream::<Echo>(&pid, &Prefix("x".into())).await)
    .err()
    .expect("phone has no Echo handler");
  assert!(format!("{err:#}").contains("not supported"), "{err:#}");
  desktop.send_datagram::<Beep>(&pid, &1).unwrap();
  desktop.request::<Ping>(&pid, &()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn devices_limited_to_some_services_are_denied_the_rest() {
  let (desktop, phone, _dirs) = paired_with(with_test).await;
  let (did, pid) = (id_of(&desktop), id_of(&phone));
  desktop
    .set_allowed_services(&pid, Some(vec!["battery".into()]))
    .unwrap();
  let err = phone.request::<WhoAmI>(&did, &()).await.unwrap_err();
  assert!(format!("{err:#}").contains("not allowed"), "{err:#}");
  let err = (phone.open_stream::<Sink>(&did, &()).await)
    .err()
    .expect("denied");
  assert!(format!("{err:#}").contains("not allowed"), "{err:#}");
  // core is never limited
  phone.request::<Ping>(&did, &()).await.unwrap();
  desktop.set_allowed_services(&pid, None).unwrap();
  assert_eq!(phone.request::<WhoAmI>(&did, &()).await.unwrap(), pid);
}

#[tokio::test(flavor = "multi_thread")]
async fn sending_to_an_unconnected_device_fails() {
  let (desktop, _d) = engine("desktop").await;
  let nobody = "00".repeat(32);
  assert!(desktop.request::<Ping>(&nobody, &()).await.is_err());
  assert!((desktop.notify::<Status>(&nobody, &Level::default()).await).is_err());
  assert!(desktop.send_datagram::<Beep>(&nobody, &1).is_err());
  assert!(desktop.open_stream::<Sink>(&nobody, &()).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_carry_typed_frames_both_ways() {
  let (desktop, phone, _dirs) = paired_with(with_test).await;
  let mut ch = phone
    .open_stream::<Echo>(&id_of(&desktop), &Prefix("> ".into()))
    .await
    .unwrap();
  for line in ["a", "bc", ""] {
    ch.send(&line.to_string()).await.unwrap();
    assert_eq!(ch.recv().await.unwrap().unwrap(), format!("> {line}"));
  }
  ch.finish();
  assert!(ch.recv().await.unwrap().is_none());
  ch.flushed().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn raw_streams_carry_more_than_the_replay_budget() {
  let (desktop, phone, _dirs) = paired_with(with_test).await;
  // larger than one pipe's buffer and the budget of all pipes
  sink(&phone, &desktop, 80 << 20).await;
  // several at once share the budget
  tokio::join!(
    sink(&phone, &desktop, 20 << 20),
    sink(&desktop, &phone, 20 << 20),
    sink(&phone, &desktop, 1),
  );
}

#[tokio::test(flavor = "multi_thread")]
async fn writing_after_finish_fails_locally() {
  let (desktop, phone, _dirs) = paired_with(with_test).await;
  let mut pipe = (phone.open_stream::<Sink>(&id_of(&desktop), &()).await)
    .unwrap()
    .into_pipe();
  pipe.write_all(b"x").await.unwrap();
  pipe.finish();
  assert!(pipe.write_all(b"y").await.is_err());
  let mut hash = [0u8; 32];
  assert!(pipe.read_exact(&mut hash).await.unwrap());
  assert_eq!(&hash, blake3::hash(b"x").as_bytes());
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_an_unfinished_stream_leaves_others_alone() {
  let (desktop, phone, _dirs) = paired_with(with_test).await;
  let did = id_of(&desktop);
  let ch = (phone.open_stream::<Echo>(&did, &Prefix("".into())).await).unwrap();
  let mut other = (phone.open_stream::<Echo>(&did, &Prefix("".into())).await).unwrap();
  drop(ch);
  other.send(&"x".to_string()).await.unwrap();
  assert_eq!(other.recv().await.unwrap().unwrap(), "x");
}

#[tokio::test(flavor = "multi_thread")]
async fn datagrams_arrive() {
  let (desktop, phone, _dirs) = paired_with(with_test).await;
  let test = desktop.service::<Test>().unwrap();
  // unreliable: keep sending until one arrives
  for i in 0..50 {
    phone.send_datagram::<Beep>(&id_of(&desktop), &i).unwrap();
    if !test.beeps.lock().unwrap().is_empty() {
      break;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
  }
  wait_for("beep", || !test.beeps.lock().unwrap().is_empty()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unpair_message_removes_the_device_on_both_sides() {
  let (desktop, phone, _dirs) = paired().await;
  let mut pev = phone.events();
  desktop.unpair(&id_of(&phone)).await.unwrap();
  next(&mut pev, |e| matches!(e, Event::Unpaired(_))).await;
  assert!(desktop.devices().is_empty());
  assert!(phone.devices().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn streams_fail_when_the_device_is_unpaired() {
  let (desktop, phone, _dirs) = paired_with(with_test).await;
  let mut ch = phone
    .open_stream::<Echo>(&id_of(&desktop), &Prefix("".into()))
    .await
    .unwrap();
  phone.unpair(&id_of(&desktop)).await.unwrap();
  let res = tokio::time::timeout(Duration::from_secs(10), ch.recv())
    .await
    .expect("stream must fail quickly");
  assert!(res.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn handlers_see_who_sent() {
  let (desktop, phone, _dirs) = paired_with(with_test).await;
  let seen = phone
    .request::<WhoAmI>(&id_of(&desktop), &())
    .await
    .unwrap();
  assert_eq!(seen, id_of(&phone));
}

#[test]
#[should_panic(expected = "added twice")]
fn adding_a_service_twice_panics() {
  let _ = with_test().with(Test::default());
}

#[test]
#[should_panic(expected = "must start with")]
fn kinds_carry_their_service_name() {
  struct Bad;
  impl Service for Bad {
    const NAME: &'static str = "bad";
    fn register(r: &mut Registrar<'_, Self>) {
      r.request::<Wrong>();
    }
  }
  struct Wrong;
  impl PeerRequest for Wrong {
    type Service = Bad;
    const KIND: &'static str = "badx:wrong";
    type Req = ();
    type Resp = ();
    async fn handle(_: Arc<Bad>, (): (), _ctx: PeerCtx) -> Result<()> {
      Ok(())
    }
  }
  let _ = Services::new().with(Bad);
}

#[test]
#[should_panic(expected = "registered twice")]
fn datagram_ids_are_unique() {
  struct Other;
  impl Service for Other {
    const NAME: &'static str = "other";
    fn register(r: &mut Registrar<'_, Self>) {
      r.datagram::<Clash>();
    }
  }
  struct Clash;
  impl PeerDatagram for Clash {
    type Service = Other;
    const ID: u16 = Beep::ID;
    type Body = ();
    fn handle(_: &Arc<Other>, (): (), _ctx: &PeerCtx) -> Result<()> {
      Ok(())
    }
  }
  let _ = with_test().with(Other);
}

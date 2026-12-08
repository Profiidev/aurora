//! The pairing and session engine, shared by `aurorad` and the mobile app.
//!
//! - [`session`]: the single pairing session and its state machine
//! - [`pair_flow`]: the pairing protocol on the dialing and the waiting side
//! - [`links`]: connections to paired devices, kept alive and reconnected
//! - [`nearby`]: unpaired devices found by mDNS, cable or Bluetooth
//! - [`bluetooth`]: when the Bluetooth fallback runs
//!
//! What paired devices say to each other once connected lives in
//! [`crate::peer`].

mod bluetooth;
mod links;
mod nearby;
mod pair_flow;
mod session;

use std::{
  collections::{HashMap, HashSet},
  sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicU64, AtomicUsize, Ordering},
  },
  time::Duration,
};

use anyhow::{Result, anyhow};
use aurora_proto::Id;
use aurora_transport::{Connection, Links, Node, load_or_create_key, random_bytes};
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};

pub use self::{bluetooth::PresenceGuard, links::Path};
use self::{links::Live, session::Session};
use crate::{
  pairing::hex,
  peer::{Service, Services, pipe::Pipes},
  store::Store,
  types::{Device, DeviceStatus, Event, Nearby, PairState},
};

#[derive(Debug, Clone)]
pub struct Settings {
  pub name: String,
  pub os: String,
  pub pairing_timeout: Duration,
  /// mDNS on the local network: be found, find others, tell them our name
  pub discovery: bool,
  /// Fixed QUIC port, read once when the engine starts
  pub port: Option<u16>,
  /// n0's DNS lookup and relays, read once when the engine starts
  pub relay: bool,
  /// Connect to phones over USB (desktop: probe devices; phone: open the
  /// accessory)
  pub usb: bool,
  /// Bluetooth LE fallback (desktop: advertise; phone: scan and dial)
  pub bluetooth: bool,
  /// Phone only: the engine runs in the background (Android service);
  /// `None` where that does not apply
  pub background: Option<bool>,
}

pub struct Engine {
  node: Node,
  settings: RwLock<Settings>,
  store: Mutex<Store>,
  session: Mutex<Session>,
  live: Mutex<HashMap<String, Live>>,
  /// Devices being dialed, so the reconnect loop does not dial twice
  trying: Mutex<HashSet<String>>,
  nearby: Mutex<HashMap<Id, Nearby>>,
  /// The best connection per paired device, for resumable streams to follow
  best: Mutex<HashMap<String, watch::Sender<Option<Connection>>>>,
  events: broadcast::Sender<Event>,
  services: Services,
  pipes: Pipes,
  next_sid: AtomicU64,
  /// Open app windows (desktop) or a foreground app (phone)
  ui: Arc<AtomicUsize>,
}

impl Engine {
  /// Opens the store and key in `dir`, binds the node and starts the accept,
  /// reconnect and discovery loops. `services` are the features this device
  /// offers its peers.
  pub async fn start(
    settings: Settings,
    dir: &std::path::Path,
    services: Services,
  ) -> Result<Arc<Self>> {
    let key = load_or_create_key(&dir.join("key"))?;
    let node = Node::bind(key, settings.port, settings.relay).await?;
    if let Err(e) = node.set_mdns(settings.discovery) {
      warn!("{e:#}");
    }
    node.set_usb(settings.usb);
    let engine = Arc::new(Self {
      node,
      settings: RwLock::new(settings),
      store: Mutex::new(Store::open(dir)?),
      session: Mutex::new(Session::default()),
      live: Default::default(),
      trying: Default::default(),
      nearby: Default::default(),
      best: Default::default(),
      events: broadcast::channel(64).0,
      services,
      pipes: Pipes::default(),
      next_sid: AtomicU64::new(u64::from_le_bytes(random_bytes())),
      ui: Arc::default(),
    });
    info!(
      "endpoint {} on port {}",
      hex(&engine.node.id()),
      engine.node.port()
    );
    tokio::spawn(engine.clone().accept_loop());
    tokio::spawn(engine.clone().reconnect_loop());
    tokio::spawn(engine.clone().link_loop());
    tokio::spawn(engine.clone().nearby_loop());
    tokio::spawn(engine.clone().bluetooth_loop());
    Ok(engine)
  }

  pub fn events(&self) -> broadcast::Receiver<Event> {
    self.events.subscribe()
  }

  pub(crate) fn emit(&self, event: Event) {
    let _ = self.events.send(event);
  }

  pub fn set_settings(&self, settings: Settings) {
    let old = self.settings();
    if settings.discovery != old.discovery {
      if let Err(e) = self.node.set_mdns(settings.discovery) {
        warn!("{e:#}");
      }
      self.nearby.lock().unwrap().clear();
    }
    if settings.usb != old.usb {
      self.node.set_usb(settings.usb);
    }
    *self.settings.write().unwrap() = settings;
    self.emit(Event::ConfigChanged);
  }

  /// Tells the UI that settings outside [`Settings`] changed
  pub fn config_changed(&self) {
    self.emit(Event::ConfigChanged);
  }

  pub fn settings(&self) -> Settings {
    self.settings.read().unwrap().clone()
  }

  /// The paired devices. Never hold `store` and `live` at once: places that
  /// need both take this copy first, so the two locks cannot deadlock.
  pub(crate) fn paired(&self) -> Vec<Device> {
    self.store.lock().unwrap().devices().to_vec()
  }

  pub fn devices(&self) -> Vec<DeviceStatus> {
    let paired = self.paired();
    let live = self.live.lock().unwrap();
    (paired.iter())
      .map(|d| match live.get(&d.id) {
        Some(l) => DeviceStatus {
          device: d.clone(),
          ..l.snapshot()
        },
        None => DeviceStatus {
          device: d.clone(),
          connected: false,
          battery: None,
          charging: false,
          via: None,
          services: Vec::new(),
        },
      })
      .collect()
  }

  pub fn pair_state(&self) -> PairState {
    self.session.lock().unwrap().state()
  }

  pub(crate) fn services(&self) -> &Services {
    &self.services
  }

  /// The running service `S`, for its own API
  pub fn service<S: Service>(&self) -> Result<Arc<S>> {
    (self.services.get::<S>()).ok_or_else(|| anyhow!("the {} service is not running", S::NAME))
  }

  /// Limits the services paired `device` may use here; `None` allows all
  pub fn set_allowed_services(&self, device: &str, services: Option<Vec<String>>) -> Result<()> {
    if !self.store.lock().unwrap().set_services(device, services)? {
      anyhow::bail!("unknown device");
    }
    Ok(())
  }

  pub(crate) fn pipes(&self) -> &Pipes {
    &self.pipes
  }

  pub(crate) fn next_sid(&self) -> u64 {
    self.next_sid.fetch_add(1, Ordering::Relaxed)
  }

  /// `device` may use `service` here: core always, others unless its
  /// device record limits them
  pub(crate) fn allowed(&self, device: &str, service: &str) -> bool {
    service == crate::services::Core::NAME
      || (self.store.lock().unwrap().get(device)).is_some_and(|d| {
        d.services
          .as_ref()
          .is_none_or(|s| s.iter().any(|s| s == service))
      })
  }

  /// Where the phone app attaches its USB accessory
  pub fn links(&self) -> &Links {
    self.node.links()
  }

  /// Ends the session, tells peers we are going and closes the endpoints so
  /// iroh does not abort on drop
  pub async fn shutdown(&self) {
    self.cancel_pairing();
    // resumable streams fail now instead of waiting for a connection
    self.best.lock().unwrap().clear();
    let conns: Vec<_> = (self.live.lock().unwrap().drain())
      .flat_map(|(_, l)| l.conns())
      .collect();
    for conn in conns {
      conn.close(0u32.into(), b"shutdown");
    }
    self.node.close().await;
  }

  pub fn id(&self) -> Id {
    self.node.id()
  }

  pub fn port(&self) -> u16 {
    self.node.port()
  }
}

#[cfg(test)]
pub(crate) mod tests {
  use super::*;

  pub(crate) fn settings(name: &str, discovery: bool) -> Settings {
    Settings {
      name: name.into(),
      os: "Linux".into(),
      pairing_timeout: Duration::from_secs(60),
      discovery,
      port: None,
      relay: false,
      usb: false,
      bluetooth: false,
      background: None,
    }
  }

  pub(crate) async fn engine(name: &str, discovery: bool) -> (Arc<Engine>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (
      Engine::start(
        settings(name, discovery),
        dir.path(),
        crate::peer::Services::new(),
      )
      .await
      .unwrap(),
      dir,
    )
  }
}

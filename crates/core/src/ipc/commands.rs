//! The commands and event stream `aurorad` serves. Each type is shared by the
//! daemon (`handle`) and its clients (`ipc::send`).

use std::sync::Arc;

use anyhow::Result;
use tokio::sync::{broadcast::error::RecvError, mpsc};

use super::{IpcCommand, IpcRegistry, IpcStream};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{
  engine::Engine,
  services::Files,
  types::{AppSettings, DeviceStatus, Event, FileSource, Nearby, PairInfo, PairState, Transfer},
};

macro_rules! command {
  ($name:ident, $cmd:literal, $payload:ty => $resp:ty, |$p:ident, $e:ident| $body:expr) => {
    pub struct $name;

    impl IpcCommand for $name {
      const COMMAND: &'static str = $cmd;
      type Payload = $payload;
      type Response = $resp;

      async fn handle($p: $payload, $e: Arc<Engine>) -> Result<$resp> {
        $body
      }
    }
  };
}

command!(PairStart, "pair:start", () => PairInfo, |_p, e| e.start_pairing());
command!(PairCancel, "pair:cancel", () => (), |_p, e| {
  e.cancel_pairing();
  Ok(())
});
command!(PairConnect, "pair:connect", String => (), |p, e| e.connect(&p).await);
command!(PairAccept, "pair:accept", () => (), |_p, e| e.decide(true));
command!(PairReject, "pair:reject", () => (), |_p, e| e.decide(false));
command!(PairStatus, "pair:status", () => PairState, |_p, e| Ok(e.pair_state()));
command!(PairNearby, "pair:nearby", () => Vec<Nearby>, |_p, e| e.scan().await);
command!(DevicesList, "devices:list", () => Vec<DeviceStatus>, |_p, e| Ok(e.devices()));
command!(DevicesUnpair, "devices:unpair", String => (), |p, e| e.unpair(&p).await);

/// What the settings screens show, from the running engine
pub fn app_settings(e: &Engine) -> AppSettings {
  let s = e.settings();
  let files = e.service::<Files>().ok();
  AppSettings {
    name: s.name,
    discovery: s.discovery,
    usb: Some(s.usb),
    bluetooth: Some(s.bluetooth),
    background: s.background,
    files_auto_accept: files.as_ref().is_some_and(|f| f.settings().auto_accept),
    files_dir: (files.filter(|f| f.dir_configurable()))
      .map(|f| f.settings().dir.display().to_string()),
  }
}

command!(SettingsGet, "settings:get", () => AppSettings, |_p, e| Ok(app_settings(&e)));
command!(SettingsSetDiscovery, "settings:set_discovery", bool => (), |p, e| {
  crate::config::set_discovery(&crate::config::state_dir(), p)?;
  let mut s = e.settings();
  s.discovery = p;
  e.set_settings(s);
  Ok(())
});

command!(SettingsSetUsb, "settings:set_usb", bool => (), |p, e| {
  crate::config::set_usb(&crate::config::state_dir(), p)?;
  let mut s = e.settings();
  s.usb = p;
  e.set_settings(s);
  Ok(())
});

command!(SettingsSetBluetooth, "settings:set_bluetooth", bool => (), |p, e| {
  crate::config::set_bluetooth(&crate::config::state_dir(), p)?;
  let mut s = e.settings();
  s.bluetooth = p;
  e.set_settings(s);
  Ok(())
});

command!(SettingsSetBackground, "settings:set_background", bool => (), |p, e| {
  anyhow::ensure!(e.settings().background.is_some(), "only the phone runs in the background");
  crate::config::set_background(&crate::config::state_dir(), p)?;
  let mut s = e.settings();
  s.background = Some(p);
  e.set_settings(s);
  Ok(())
});

command!(SettingsSetFilesAutoAccept, "settings:set_files_auto_accept", bool => (), |p, e| {
  let files = e.service::<Files>()?;
  crate::config::set_files_auto_accept(&crate::config::state_dir(), p)?;
  let mut s = files.settings();
  s.auto_accept = p;
  files.configure(s);
  e.config_changed();
  Ok(())
});

command!(SettingsSetFilesDir, "settings:set_files_dir", PathBuf => (), |p, e| {
  let files = e.service::<Files>()?;
  anyhow::ensure!(files.dir_configurable(), "this device picks its own folder");
  anyhow::ensure!(p.is_absolute(), "the folder must be an absolute path");
  crate::config::set_files_dir(&crate::config::state_dir(), &p)?;
  let mut s = files.settings();
  s.dir = p;
  files.configure(s);
  e.config_changed();
  Ok(())
});

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendFile {
  /// Hex id of a connected device
  pub device: String,
  /// An absolute path, or a document URI, read by the engine
  pub source: FileSource,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Decision {
  pub id: u64,
  pub accept: bool,
}

command!(FilesSend, "files:send", SendFile => Transfer, |p, e| {
  if let FileSource::Path(path) = &p.source {
    anyhow::ensure!(path.is_absolute(), "the path must be absolute");
  }
  Files::send(&e, &p.device, p.source).await
});
command!(FilesList, "files:list", () => Vec<Transfer>, |_p, e| Files::list(&e));
command!(FilesDecide, "files:decide", Decision => (), |p, e| Files::decide(&e, p.id, p.accept));
command!(FilesCancel, "files:cancel", u64 => (), |p, e| Files::cancel(&e, p));

/// Held open by the desktop app while its window is open: Bluetooth only
/// runs while someone looks. Sends nothing.
pub struct UiPresent;

impl IpcStream for UiPresent {
  const COMMAND: &'static str = "ui:present";
  type Payload = ();
  type Event = ();

  async fn subscribe(_: (), engine: Arc<Engine>) -> Result<mpsc::Receiver<()>> {
    let presence = engine.ui_presence();
    let (tx, rx) = mpsc::channel(1);
    tokio::spawn(async move {
      // the server drops `rx` once the client goes away
      tx.closed().await;
      drop(presence);
    });
    Ok(rx)
  }
}

/// Every [`Event`] of the engine until the client closes
pub struct Events;

impl IpcStream for Events {
  const COMMAND: &'static str = "events:subscribe";
  type Payload = ();
  type Event = Event;

  async fn subscribe(_: (), engine: Arc<Engine>) -> Result<mpsc::Receiver<Event>> {
    let mut events = engine.events();
    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(async move {
      loop {
        match events.recv().await {
          Ok(event) => {
            if tx.send(event).await.is_err() {
              break;
            }
          }
          Err(RecvError::Lagged(_)) => {}
          Err(RecvError::Closed) => break,
        }
      }
    });
    Ok(rx)
  }
}

pub fn register_all(registry: &mut IpcRegistry) {
  registry
    .register::<PairStart>()
    .register::<PairCancel>()
    .register::<PairConnect>()
    .register::<PairAccept>()
    .register::<PairReject>()
    .register::<PairStatus>()
    .register::<PairNearby>()
    .register::<DevicesList>()
    .register::<DevicesUnpair>()
    .register::<SettingsGet>()
    .register::<SettingsSetDiscovery>()
    .register::<SettingsSetUsb>()
    .register::<SettingsSetBluetooth>()
    .register::<SettingsSetBackground>()
    .register::<SettingsSetFilesAutoAccept>()
    .register::<SettingsSetFilesDir>()
    .register::<FilesSend>()
    .register::<FilesList>()
    .register::<FilesDecide>()
    .register::<FilesCancel>()
    .register_stream::<UiPresent>()
    .register_stream::<Events>();
}

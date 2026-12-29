#![cfg_attr(not(any(target_os = "android", target_os = "ios")), allow(dead_code))]

//! The phone has no daemon: the UI drives a pairing engine in this process.

use std::{path::Path, sync::Arc};

use anyhow::Result;
use aurora_core::{
  config,
  engine::{Engine, Settings},
  ipc::commands::app_settings,
  services::Files,
  types::{AppSettings, DeviceStatus, Event, FileSource, Nearby, PairInfo, PairState, Transfer},
};
use aurora_ui::Backend;
use tokio::{runtime::Runtime, sync::broadcast::error::RecvError};

pub struct EngineBackend {
  pub(crate) rt: Runtime,
  pub(crate) engine: Arc<Engine>,
  dir: std::path::PathBuf,
}

impl EngineBackend {
  /// Keys, paired devices and `settings.toml` live in `dir`
  pub fn start(dir: &Path, name: String, os: &str) -> Result<Self> {
    let rt = tokio::runtime::Builder::new_multi_thread()
      .worker_threads(2)
      .enable_all()
      .build()?;
    let file = dir.join("settings.toml");
    // mDNS is opt-in on the phone: it needs a multicast lock that costs battery
    if !file.exists() {
      config::set_discovery(dir, false)?;
    }
    // no user config dir on the phone, only the file the app writes
    let loaded = config::read_from(&dir.join("config"), &file, std::iter::empty())?;
    let settings = Settings {
      name,
      os: os.into(),
      pairing_timeout: std::time::Duration::from_secs(60),
      discovery: loaded.config.pairing.discovery,
      port: None,
      relay: true,
      usb: USB && loaded.config.transport.usb,
      bluetooth: loaded.config.transport.bluetooth,
      background: BACKGROUND.then_some(loaded.config.mobile.background),
    };
    multicast(settings.discovery);
    let engine = rt.block_on(Engine::start(
      settings,
      dir,
      aurora_core::peer::Services::new()
        .with(aurora_core::services::Battery::default())
        .with(crate::files::service(dir, loaded.config.files.auto_accept)),
    ))?;
    #[cfg(target_os = "android")]
    {
      // the IPC client's settings changes reach the engine, not this backend
      let engine = engine.clone();
      std::thread::spawn(move || {
        let mut on = engine.settings().discovery;
        loop {
          std::thread::sleep(std::time::Duration::from_secs(1));
          let now = engine.settings().discovery;
          if now != on {
            multicast(now);
            on = now;
          }
        }
      });
    }
    #[cfg(target_os = "android")]
    crate::usb::spawn(rt.handle().clone(), engine.clone());
    #[cfg(target_os = "android")]
    crate::bluetooth::spawn(rt.handle().clone(), engine.clone());
    #[cfg(target_os = "android")]
    crate::battery::spawn(rt.handle().clone(), engine.clone());
    Ok(Self {
      rt,
      engine,
      dir: dir.to_path_buf(),
    })
  }
}

/// For the iOS Bluetooth glue, which Swift drives
#[cfg(any(target_os = "ios", test))]
impl EngineBackend {
  pub fn engine(&self) -> Arc<Engine> {
    self.engine.clone()
  }

  pub fn handle(&self) -> tokio::runtime::Handle {
    self.rt.handle().clone()
  }
}

impl Backend for EngineBackend {
  fn devices(&self) -> Result<Vec<DeviceStatus>> {
    Ok(self.engine.devices())
  }
  fn pair_state(&self) -> Result<PairState> {
    Ok(self.engine.pair_state())
  }
  fn start_pairing(&self) -> Result<PairInfo> {
    let _guard = self.rt.enter();
    self.engine.start_pairing()
  }
  fn cancel_pairing(&self) -> Result<()> {
    self.engine.cancel_pairing();
    Ok(())
  }
  fn connect(&self, target: &str) -> Result<()> {
    self.rt.block_on(self.engine.connect(target))
  }
  fn decide(&self, accept: bool) -> Result<()> {
    self.engine.decide(accept)
  }
  fn nearby(&self) -> Result<Vec<Nearby>> {
    self.rt.block_on(self.engine.scan())
  }
  fn unpair(&self, id: &str) -> Result<()> {
    self.rt.block_on(self.engine.unpair(id))
  }
  fn settings(&self) -> Result<AppSettings> {
    let s = app_settings(&self.engine);
    Ok(AppSettings {
      usb: s.usb.filter(|_| USB),
      ..s
    })
  }
  fn transfers(&self) -> Result<Vec<Transfer>> {
    Files::list(&self.engine)
  }
  fn send_file(&self, device: &str, source: FileSource) -> Result<Transfer> {
    self.rt.block_on(Files::send(&self.engine, device, source))
  }
  fn decide_file(&self, id: u64, accept: bool) -> Result<()> {
    Files::decide(&self.engine, id, accept)
  }
  fn cancel_file(&self, id: u64) -> Result<()> {
    Files::cancel(&self.engine, id)
  }
  fn set_files_auto_accept(&self, on: bool) -> Result<()> {
    config::set_files_auto_accept(&self.dir, on)?;
    let files = self.engine.service::<Files>()?;
    let mut s = files.settings();
    s.auto_accept = on;
    files.configure(s);
    self.engine.config_changed();
    Ok(())
  }
  fn set_files_dir(&self, _dir: &Path) -> Result<()> {
    anyhow::bail!("the phone picks its own folder")
  }
  fn set_background(&self, on: bool) -> Result<()> {
    anyhow::ensure!(BACKGROUND, "only Android runs in the background");
    config::set_background(&self.dir, on)?;
    let _guard = self.rt.enter();
    let mut s = self.engine.settings();
    s.background = Some(on);
    self.engine.set_settings(s);
    Ok(())
  }
  fn set_bluetooth(&self, on: bool) -> Result<()> {
    config::set_bluetooth(&self.dir, on)?;
    let _guard = self.rt.enter();
    let mut s = self.engine.settings();
    s.bluetooth = on;
    self.engine.set_settings(s);
    Ok(())
  }
  fn set_usb(&self, on: bool) -> Result<()> {
    anyhow::ensure!(USB, "this phone has no USB connection");
    config::set_usb(&self.dir, on)?;
    let _guard = self.rt.enter();
    let mut s = self.engine.settings();
    s.usb = on;
    self.engine.set_settings(s);
    Ok(())
  }
  fn set_discovery(&self, on: bool) -> Result<()> {
    config::set_discovery(&self.dir, on)?;
    multicast(on);
    let _guard = self.rt.enter();
    let mut s = self.engine.settings();
    s.discovery = on;
    self.engine.set_settings(s);
    Ok(())
  }
  #[cfg(target_os = "android")]
  fn scan_qr(&self) -> Result<Option<String>> {
    crate::scanner::scan().map_err(anyhow::Error::msg)
  }
  #[cfg(target_os = "android")]
  fn cancel_scan(&self) {
    crate::scanner::cancel();
  }
  fn events(&self) -> Box<dyn Iterator<Item = Event> + Send> {
    let mut rx = self.engine.events();
    Box::new(std::iter::from_fn(move || match rx.blocking_recv() {
      Ok(event) => Some(event),
      Err(RecvError::Lagged(_)) => Some(Event::ConfigChanged),
      Err(RecvError::Closed) => None,
    }))
  }
}

/// Only Android keeps the engine running when the app is closed
const BACKGROUND: bool = cfg!(target_os = "android");

/// iOS has no USB accessory mode without Apple's MFi program
const USB: bool = cfg!(not(target_os = "ios"));

/// Android drops incoming multicast, which mDNS needs, unless the app holds a lock
fn multicast(on: bool) {
  #[cfg(target_os = "android")]
  if let Err(e) = crate::multicast::set(on) {
    log::warn!("multicast lock: {e}");
  }
  #[cfg(not(target_os = "android"))]
  let _ = on;
}

/// Model name of this phone, for the name the computer shows
#[cfg(target_os = "android")]
pub fn device_name() -> String {
  std::process::Command::new("getprop")
    .arg("ro.product.model")
    .output()
    .ok()
    .and_then(|o| String::from_utf8(o.stdout).ok())
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| "Android".into())
}

#[cfg(test)]
mod tests {
  use aurora_ui::Backend;

  use super::EngineBackend;

  #[test]
  fn discovery_is_opt_in_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let phone = EngineBackend::start(dir.path(), "phone".into(), "Android").unwrap();
    assert!(!phone.settings().unwrap().discovery);
    phone.set_discovery(true).unwrap();
    drop(phone);

    let phone = EngineBackend::start(dir.path(), "phone".into(), "Android").unwrap();
    assert!(phone.settings().unwrap().discovery);
    let saved = std::fs::read_to_string(dir.path().join("settings.toml")).unwrap();
    assert!(saved.contains("discovery = true"), "{saved}");
  }

  #[test]
  fn usb_is_on_by_default_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let phone = EngineBackend::start(dir.path(), "phone".into(), "Android").unwrap();
    assert_eq!(phone.settings().unwrap().usb, Some(true));
    phone.set_usb(false).unwrap();
    drop(phone);

    let phone = EngineBackend::start(dir.path(), "phone".into(), "Android").unwrap();
    assert_eq!(phone.settings().unwrap().usb, Some(false));
  }
}

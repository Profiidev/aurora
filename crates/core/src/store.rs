use std::{
  io::Write,
  net::SocketAddr,
  path::{Path, PathBuf},
  time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::types::Device;

/// Writes `data` next to `path` and renames it over, mode 0600
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
  let tmp = path.with_extension("tmp");
  let _ = std::fs::remove_file(&tmp);
  let mut opts = std::fs::OpenOptions::new();
  opts.write(true).create_new(true);
  #[cfg(unix)]
  std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
  let mut file = opts.open(&tmp)?;
  file.write_all(data)?;
  file.sync_all()?;
  std::fs::rename(tmp, path)?;
  Ok(())
}

pub fn now() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |d| d.as_secs())
}

#[derive(Default, Serialize, Deserialize)]
struct File {
  #[serde(default)]
  device: Vec<Device>,
}

/// Paired devices, persisted as `devices.toml` in the state dir
pub struct Store {
  path: PathBuf,
  devices: Vec<Device>,
}

impl Store {
  pub fn open(dir: &Path) -> Result<Self> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("devices.toml");
    let devices = match std::fs::read_to_string(&path) {
      Ok(text) => toml::from_str::<File>(&text)?.device,
      Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
      Err(e) => return Err(e.into()),
    };
    Ok(Self { path, devices })
  }

  pub fn devices(&self) -> &[Device] {
    &self.devices
  }

  pub fn get(&self, id: &str) -> Option<&Device> {
    self.devices.iter().find(|d| d.id == id)
  }

  /// Adds the device, replacing an earlier pairing with the same id
  pub fn insert(&mut self, device: Device) -> Result<()> {
    self.devices.retain(|d| d.id != device.id);
    self.devices.push(device);
    self.save()
  }

  /// Remembers where a device was last reached; saves only on change
  pub fn set_hints(
    &mut self,
    id: &str,
    relay: Option<String>,
    addrs: Vec<SocketAddr>,
  ) -> Result<()> {
    let Some(d) = self.devices.iter_mut().find(|d| d.id == id) else {
      return Ok(());
    };
    if (&d.relay, &d.addrs) == (&relay, &addrs) {
      return Ok(());
    }
    (d.relay, d.addrs) = (relay, addrs);
    self.save()
  }

  /// Limits the services `id` may use here; `None` allows all
  pub fn set_services(&mut self, id: &str, services: Option<Vec<String>>) -> Result<bool> {
    let Some(d) = self.devices.iter_mut().find(|d| d.id == id) else {
      return Ok(false);
    };
    d.services = services;
    self.save()?;
    Ok(true)
  }

  pub fn remove(&mut self, id: &str) -> Result<bool> {
    let len = self.devices.len();
    self.devices.retain(|d| d.id != id);
    let removed = self.devices.len() != len;
    if removed {
      self.save()?;
    }
    Ok(removed)
  }

  fn save(&self) -> Result<()> {
    let file = File {
      device: self.devices.clone(),
    };
    write_atomic(&self.path, toml::to_string_pretty(&file)?.as_bytes())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn persists_and_removes() {
    let dir = tempfile::tempdir().unwrap();
    let device = Device {
      id: "ab".into(),
      name: "Pixel".into(),
      os: "Android".into(),
      paired_at: 1,
      relay: None,
      addrs: vec!["10.0.0.2:4000".parse().unwrap()],
      services: None,
    };
    let mut store = Store::open(dir.path()).unwrap();
    store.insert(device.clone()).unwrap();
    assert_eq!(Store::open(dir.path()).unwrap().devices(), [device]);
    assert!(store.remove("ab").unwrap());
    assert!(Store::open(dir.path()).unwrap().devices().is_empty());
  }

  #[test]
  fn loads_devices_saved_before_relay_hints() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
      dir.path().join("devices.toml"),
      "[[device]]\nid = \"ab\"\nname = \"Pixel\"\nos = \"Android\"\npaired_at = 1\n",
    )
    .unwrap();
    let store = Store::open(dir.path()).unwrap();
    let d = store.get("ab").unwrap();
    assert_eq!((d.relay.as_deref(), d.addrs.len()), (None, 0));
  }

  #[test]
  fn hints_update_in_place_and_save_only_on_change() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    for id in ["a", "b"] {
      store
        .insert(Device {
          id: id.into(),
          name: id.into(),
          os: "Linux".into(),
          paired_at: 1,
          relay: None,
          addrs: vec![],
          services: None,
        })
        .unwrap();
    }
    let file = dir.path().join("devices.toml");
    let addr: SocketAddr = "10.0.0.2:4000".parse().unwrap();
    store
      .set_hints("a", Some("https://r/".into()), vec![addr])
      .unwrap();
    let saved = std::fs::read_to_string(&file).unwrap();
    std::fs::remove_file(&file).unwrap();
    store
      .set_hints("a", Some("https://r/".into()), vec![addr])
      .unwrap();
    assert!(!file.exists(), "unchanged hints were saved again");
    assert!(saved.contains("10.0.0.2:4000"));
    assert_eq!(store.devices()[0].id, "a", "order kept");
    store.set_hints("missing", None, vec![]).unwrap();
  }
}

use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

/// A paired device. `id` is the hex endpoint id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Device {
  pub id: String,
  pub name: String,
  pub os: String,
  pub paired_at: u64,
  /// Last known relay and direct addresses, hints for iroh's lookups
  #[serde(default)]
  pub relay: Option<String>,
  #[serde(default)]
  pub addrs: Vec<SocketAddr>,
  /// Services this device may use here; `None` allows all
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub services: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceStatus {
  pub device: Device,
  pub connected: bool,
  pub battery: Option<u8>,
  pub charging: bool,
  /// How messages reach it now: "USB", "Direct" or "Relay"
  #[serde(default)]
  pub via: Option<String>,
  /// Services the device runs, from its `Hello`; empty while offline
  #[serde(default)]
  pub services: Vec<String>,
}

/// What a waiting session shows so the other side can find it
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairInfo {
  /// `aurora://pair?...` link, rendered as the QR code
  pub link: String,
  pub name: String,
  pub addrs: Vec<SocketAddr>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Confirm {
  pub code: String,
  pub peer_name: String,
  pub peer_os: String,
  pub via: String,
  /// First bytes of the peer's endpoint id, grouped for reading aloud
  pub fingerprint: String,
  pub local_accepted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PairState {
  Idle,
  Waiting(PairInfo),
  Dialing,
  Confirm(Confirm),
}

/// An unpaired device found by mDNS or at the other end of a USB cable
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Nearby {
  pub name: String,
  pub os: String,
  pub addr: Option<SocketAddr>,
  /// Pass to `pair:connect`
  pub link: String,
  /// Found over a USB cable
  #[serde(default)]
  pub usb: bool,
  /// Found over Bluetooth
  #[serde(default)]
  pub bluetooth: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
  PairingStarted(PairInfo),
  CodeReady(Confirm),
  PairingExpired,
  PairingCancelled,
  PairingFailed(String),
  Paired(Device),
  DeviceConnected(DeviceStatus),
  DeviceDisconnected(String),
  Unpaired(String),
  ConfigChanged,
  /// A file transfer started, progressed or ended
  Transfer(Transfer),
}

/// A file sent to or received from a paired device
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transfer {
  pub id: u64,
  /// Hex id of the other device
  pub device: String,
  pub device_name: String,
  /// File name, without directories
  pub name: String,
  /// `None` while the sender's source did not say
  pub size: Option<u64>,
  pub incoming: bool,
  /// Bytes moved so far
  pub done: u64,
  pub state: TransferState,
  /// Incoming: where it was saved. Outgoing: what was sent.
  pub path: Option<String>,
}

impl Transfer {
  /// How far it got, when the size is known
  pub fn percent(&self) -> Option<u64> {
    self.size.map(|size| self.done * 100 / size.max(1))
  }
}

/// A file to send: a path, or on Android a document picked by the user
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FileSource {
  Path(std::path::PathBuf),
  /// `content://` URI, opened by the platform
  Uri(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum TransferState {
  /// Incoming: waiting for the local user to accept
  Offered,
  /// Outgoing: waiting for the other side to accept
  Waiting,
  Running,
  Done,
  Declined,
  Cancelled,
  Failed(String),
}

impl TransferState {
  pub fn is_over(&self) -> bool {
    !matches!(self, Self::Offered | Self::Waiting | Self::Running)
  }
}

/// What the settings screens read and change
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppSettings {
  pub name: String,
  pub discovery: bool,
  /// USB connections; `None` where the platform has none (iOS)
  #[serde(default)]
  pub usb: Option<bool>,
  /// Bluetooth fallback; `None` where the platform has none
  #[serde(default)]
  pub bluetooth: Option<bool>,
  /// Phone only: keep running when the app is closed
  #[serde(default)]
  pub background: Option<bool>,
  /// Received files are saved without asking
  #[serde(default)]
  pub files_auto_accept: bool,
  /// Where received files go; `None` where the platform decides (phone)
  #[serde(default)]
  pub files_dir: Option<String>,
}

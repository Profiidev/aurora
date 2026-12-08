//! Desktop side of received files: a notification asks while no window is
//! open

use std::{
  collections::HashMap,
  sync::{Arc, Mutex},
};

use aurora_core::{
  engine::Engine,
  services::{Files, files::FilesPlatform},
  types::Transfer,
};
use notify_rust::{Notification, NotificationResponse, Timeout};
use tokio::sync::oneshot;
use tracing::{debug, warn};

/// Saves into the configured folder; asks through a desktop notification
#[derive(Default)]
pub struct DesktopFiles {
  /// Open prompts, closed once their offer is answered elsewhere
  open: Arc<Mutex<HashMap<u64, oneshot::Sender<()>>>>,
}

impl FilesPlatform for DesktopFiles {
  fn prompt(&self, engine: &Arc<Engine>, offer: &Transfer) {
    let (close, closed) = oneshot::channel();
    self.open.lock().unwrap().insert(offer.id, close);
    let (engine, offer, open) = (engine.clone(), offer.clone(), self.open.clone());
    tokio::spawn(async move {
      let shown = Notification::new()
        .appname("Aurora")
        .summary(&format!("{} wants to send a file", offer.device_name))
        .body(&match offer.size {
          Some(s) => format!("{} ({})", offer.name, size(s)),
          None => offer.name.clone(),
        })
        .icon("folder-download")
        .action("accept", "Accept")
        .action("decline", "Decline")
        .action("default", "Open Aurora")
        .timeout(Timeout::Milliseconds(
          aurora_core::services::files::CONSENT_TIMEOUT.as_millis() as u32,
        ))
        .show_async()
        .await;
      let handle = match shown {
        Ok(handle) => handle,
        Err(e) => return warn!("cannot show the file prompt: {e}"),
      };
      let mut answer = None;
      tokio::select! {
        () = handle.wait_for_action_async(|r| answer = Some(r.clone())) => {}
        _ = closed => handle.close_async().await,
      }
      open.lock().unwrap().remove(&offer.id);
      let res = match answer {
        Some(NotificationResponse::Action(a)) if a == "accept" => {
          Files::decide(&engine, offer.id, true)
        }
        Some(NotificationResponse::Action(a)) if a == "decline" => {
          Files::decide(&engine, offer.id, false)
        }
        Some(NotificationResponse::Default) => open_gui(),
        _ => Ok(()),
      };
      if let Err(e) = res {
        debug!("file prompt: {e:#}");
      }
    });
  }

  fn unprompt(&self, id: u64) {
    if let Some(close) = self.open.lock().unwrap().remove(&id) {
      let _ = close.send(());
    }
  }
}

/// Starts the desktop app, which shows open offers
fn open_gui() -> anyhow::Result<()> {
  // installed next to aurorad; else whatever PATH finds
  let gui = std::env::current_exe()?.with_file_name("aurora-gui");
  let gui = if gui.exists() {
    gui
  } else {
    "aurora-gui".into()
  };
  std::process::Command::new(gui).spawn()?;
  Ok(())
}

fn size(bytes: u64) -> String {
  match bytes {
    b if b >= 1 << 30 => format!("{:.1} GB", b as f64 / (1u64 << 30) as f64),
    b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1u64 << 20) as f64),
    b if b >= 1 << 10 => format!("{:.1} KB", b as f64 / 1024.0),
    b => format!("{b} B"),
  }
}

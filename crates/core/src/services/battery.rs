//! Battery level and charging state, shown for the other device

use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
  engine::Engine,
  peer::{PeerCtx, PeerMessage, Registrar, Service},
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Level {
  pub battery: Option<u8>,
  pub charging: bool,
}

/// Sends this device's battery on connect and on change, and shows the
/// other device's in its `DeviceStatus`
#[derive(Default)]
pub struct Battery {
  local: Mutex<Level>,
}

impl Battery {
  /// This device's battery changed: tell every connected device
  pub async fn set_local(engine: &Engine, level: Level) -> Result<()> {
    let me = engine.service::<Self>()?;
    if std::mem::replace(&mut *me.local.lock().unwrap(), level) != level {
      engine.notify_all::<Status>(&level).await;
    }
    Ok(())
  }
}

impl Service for Battery {
  const NAME: &'static str = "battery";

  fn register(r: &mut Registrar<'_, Self>) {
    r.message::<Status>();
  }

  async fn connected(self: Arc<Self>, ctx: PeerCtx) -> Result<()> {
    let level = *self.local.lock().unwrap();
    if level != Level::default() {
      ctx.engine.notify::<Status>(&ctx.device, &level).await?;
    }
    Ok(())
  }
}

/// The sender's battery changed
pub struct Status;

impl PeerMessage for Status {
  type Service = Battery;
  const KIND: &'static str = "battery:status";
  type Body = Level;

  async fn handle(_: Arc<Battery>, level: Level, ctx: PeerCtx) -> Result<()> {
    ctx.engine.update_status(&ctx.device, |s| {
      (s.battery, s.charging) = (level.battery, level.charging);
    });
    Ok(())
  }
}

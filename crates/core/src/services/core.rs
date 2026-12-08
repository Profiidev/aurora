//! What every engine runs: liveness and unpairing. Never permission-gated.

use std::sync::Arc;

use anyhow::Result;

use crate::peer::{PeerCtx, PeerMessage, PeerRequest, Registrar, Service};

pub struct Core;

impl Service for Core {
  const NAME: &'static str = "core";

  fn register(r: &mut Registrar<'_, Self>) {
    r.message::<Unpair>().request::<Ping>();
  }
}

/// The sender removed the pairing
pub struct Unpair;

impl PeerMessage for Unpair {
  type Service = Core;
  const KIND: &'static str = "core:unpair";
  type Body = ();

  async fn handle(_: Arc<Core>, (): (), ctx: PeerCtx) -> Result<()> {
    ctx.engine.forget(&ctx.device);
    Ok(())
  }
}

/// Liveness check; the round trip time is the caller's to measure
pub struct Ping;

impl PeerRequest for Ping {
  type Service = Core;
  const KIND: &'static str = "core:ping";
  type Req = ();
  type Resp = ();

  async fn handle(_: Arc<Core>, (): (), _ctx: PeerCtx) -> Result<()> {
    Ok(())
  }
}

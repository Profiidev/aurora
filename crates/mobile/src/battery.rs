//! Reports this phone's battery to paired devices (Android engine process)

use std::{sync::Arc, time::Duration};

use aurora_core::{
  engine::Engine,
  services::{Battery, battery::Level},
};

use crate::jvm;

/// Often enough for a percent to show up soon, rare enough to cost nothing
const EVERY: Duration = Duration::from_secs(60);

pub fn spawn(rt: tokio::runtime::Handle, engine: Arc<Engine>) {
  rt.spawn(async move {
    loop {
      if let Some(level) = tokio::task::spawn_blocking(read).await.ok().flatten()
        && let Err(e) = Battery::set_local(&engine, level).await
      {
        log::warn!("battery: {e:#}");
      }
      tokio::time::sleep(EVERY).await;
    }
  });
}

fn read() -> Option<Level> {
  let raw = jvm::with_env(|env| {
    jvm::call_with_context(
      env,
      "dev.gpui.mobile.AuroraBattery",
      jni::jni_str!("read"),
      jni::jni_sig!("(Landroid/content/Context;)I"),
      &[],
    )?
    .i()
    .map_err(|e| jvm::call_err(env, e))
  })
  .inspect_err(|e| log::warn!("battery: {e}"))
  .ok()?;
  decode(raw)
}

/// `AuroraBattery.read`'s packing: percent, plus 1000 while charging
fn decode(raw: i32) -> Option<Level> {
  (raw >= 0).then(|| Level {
    battery: Some((raw % 1000).clamp(0, 100) as u8),
    charging: raw >= 1000,
  })
}

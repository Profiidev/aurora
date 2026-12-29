//! Received files on the phone. Android saves into the public
//! Downloads/Aurora through MediaStore and asks through a notification while
//! the app is not on screen; iOS saves into the app's Documents, which the
//! Files app shows, and asks only in the app (it runs only while open).

use std::path::{Path, PathBuf};

use aurora_core::services::{
  Files,
  files::{FilesPlatform, FilesSettings},
};

/// The files service for the engine whose state lives in `state`
pub fn service(state: &Path, auto_accept: bool) -> Files {
  #[cfg(target_os = "android")]
  let (dir, platform) = (state.join("incoming"), android::AndroidFiles);
  #[cfg(not(target_os = "android"))]
  let (dir, platform) = (documents(state), Documents);
  Files::new(FilesSettings { auto_accept, dir }, platform)
}

/// `$HOME/Documents` on iOS; next to the state elsewhere (tests)
#[cfg(not(target_os = "android"))]
fn documents(state: &Path) -> PathBuf {
  if cfg!(target_os = "ios")
    && let Some(home) = std::env::var_os("HOME")
  {
    return PathBuf::from(home).join("Documents");
  }
  state.join("Documents")
}

/// Saves into the fixed folder, asks only in the app
#[cfg(not(target_os = "android"))]
struct Documents;

#[cfg(not(target_os = "android"))]
impl FilesPlatform for Documents {
  fn dir_configurable(&self) -> bool {
    false
  }
}

#[cfg(target_os = "android")]
mod android {
  use std::{ffi::c_void, sync::Arc};

  use anyhow::{Result, anyhow};
  use aurora_core::{engine::Engine, services::files::Opened, types::Transfer};
  use gpui_mobile::android::jni as h;
  use jni::objects::JValue;

  use super::*;
  use crate::jvm;

  const CLASS: &str = "dev.gpui.mobile.AuroraFiles";

  /// `.part` files in the app's files dir, then MediaStore
  pub struct AndroidFiles;

  impl FilesPlatform for AndroidFiles {
    fn dir_configurable(&self) -> bool {
      false
    }

    fn save(&self, part: &Path, _settings: &FilesSettings, name: &str) -> Result<PathBuf> {
      let saved = jvm::with_env(|env| {
        let path = env
          .new_string(part.to_string_lossy())
          .map_err(|e| jvm::call_err(env, e))?;
        let name = env.new_string(name).map_err(|e| jvm::call_err(env, e))?;
        let saved = jvm::call_with_context(
          env,
          CLASS,
          jni::jni_str!("saveToDownloads"),
          jni::jni_sig!(
            "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;)Ljava/lang/String;"
          ),
          &[JValue::Object(&path), JValue::Object(&name)],
        )?
        .l()
        .map_err(|e| jvm::call_err(env, e))?;
        Ok(h::get_string(env, &saved))
      })
      .map_err(|e| anyhow!("{e}"))?;
      Ok(saved.into())
    }

    fn prompt(&self, _engine: &Arc<Engine>, offer: &Transfer) {
      let res = jvm::with_env(|env| {
        let device = (env.new_string(&offer.device_name)).map_err(|e| jvm::call_err(env, e))?;
        let name = (env.new_string(&offer.name)).map_err(|e| jvm::call_err(env, e))?;
        jvm::call_with_context(
          env,
          CLASS,
          jni::jni_str!("showOffer"),
          jni::jni_sig!("(Landroid/content/Context;JLjava/lang/String;Ljava/lang/String;J)V"),
          &[
            JValue::Long(offer.id as i64),
            JValue::Object(&device),
            JValue::Object(&name),
            // -1: unknown
            JValue::Long(offer.size.map_or(-1, |s| s as i64)),
          ],
        )
        .map(|_| ())
      });
      if let Err(e) = res {
        log::warn!("file prompt: {e}");
      }
    }

    fn open_uri(&self, uri: &str) -> Result<Opened> {
      use std::os::fd::FromRawFd;

      let (name, size, fd) = jvm::with_env(|env| {
        let juri = env.new_string(uri).map_err(|e| jvm::call_err(env, e))?;
        let info = jvm::call_with_context(
          env,
          CLASS,
          jni::jni_str!("describe"),
          jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;)[Ljava/lang/String;"),
          &[JValue::Object(&juri)],
        )?
        .l()
        .map_err(|e| jvm::call_err(env, e))?;
        // SAFETY: `describe` returns a String[]
        let info = unsafe {
          jni::objects::JObjectArray::<jni::objects::JString>::from_raw(env, info.into_raw())
        };
        let mut field = |i| -> Result<String, String> {
          let s = info
            .get_element(env, i)
            .map_err(|e| jvm::call_err(env, e))?;
          Ok(h::get_string(env, &s))
        };
        let (name, size) = (field(0)?, field(1)?);
        let fd = jvm::call_with_context(
          env,
          CLASS,
          jni::jni_str!("openFd"),
          jni::jni_sig!("(Landroid/content/Context;Ljava/lang/String;)I"),
          &[JValue::Object(&juri)],
        )?
        .i()
        .map_err(|e| jvm::call_err(env, e))?;
        Ok((name, size.parse::<u64>().ok(), fd))
      })
      .map_err(|e| anyhow!("{e}"))?;
      anyhow::ensure!(fd >= 0, "cannot open {uri}");
      // SAFETY: `detachFd` hands us sole ownership of a valid descriptor
      let file = unsafe { std::fs::File::from_raw_fd(fd) };
      Ok(Opened { file, name, size })
    }

    fn unprompt(&self, id: u64) {
      let res = jvm::with_env(|env| {
        jvm::call_with_context(
          env,
          CLASS,
          jni::jni_str!("cancelOffer"),
          jni::jni_sig!("(Landroid/content/Context;J)V"),
          &[JValue::Long(id as i64)],
        )
        .map(|_| ())
      });
      if let Err(e) = res {
        log::warn!("file prompt: {e}");
      }
    }
  }

  /// `AuroraFiles.nativeDecide(long, boolean)`: a notification button
  ///
  /// # Safety
  /// Called by the JVM, in the engine process.
  #[unsafe(no_mangle)]
  pub unsafe extern "C" fn Java_dev_gpui_mobile_AuroraFiles_nativeDecide(
    _env: *mut c_void,
    _class: *mut c_void,
    id: i64,
    accept: u8,
  ) {
    let Some(engine) = crate::service::engine() else {
      return;
    };
    if let Err(e) = Files::decide(&engine, id as u64, accept != 0) {
      log::warn!("file decision: {e:#}");
    }
  }
}

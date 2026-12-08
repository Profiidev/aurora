use std::marker::PhantomData;

use anyhow::{Result, bail};
use aurora_proto::{MAX_FRAME, decode, encode};
use serde::{Serialize, de::DeserializeOwned};

use super::Pipe;

/// A typed channel over a resumable [`Pipe`]: sends `Tx`, receives `Rx`, one
/// length-prefixed postcard frame each. [`Framed::into_pipe`] switches to raw
/// bytes, for bulk data after a typed handshake.
pub struct Framed<Tx, Rx> {
  pipe: Pipe,
  _types: PhantomData<fn(Tx) -> Rx>,
}

impl<Tx: Serialize, Rx: DeserializeOwned> Framed<Tx, Rx> {
  pub(crate) fn new(pipe: Pipe) -> Self {
    Self {
      pipe,
      _types: PhantomData,
    }
  }

  pub async fn send(&mut self, item: &Tx) -> Result<()> {
    let buf = encode(item)?;
    if buf.len() > MAX_FRAME as usize {
      bail!("frame too large: {}", buf.len());
    }
    self
      .pipe
      .write_all(&(buf.len() as u32).to_be_bytes())
      .await?;
    self.pipe.write_all(&buf).await
  }

  /// The next item, `None` once the other side finished
  pub async fn recv(&mut self) -> Result<Option<Rx>> {
    let mut len = [0u8; 4];
    if !self.pipe.read_exact(&mut len).await? {
      return Ok(None);
    }
    let len = u32::from_be_bytes(len);
    if len > MAX_FRAME {
      bail!("frame too large: {len}");
    }
    let mut buf = vec![0u8; len as usize];
    if !self.pipe.read_exact(&mut buf).await? {
      bail!("stream ended mid-frame");
    }
    decode(&buf).map(Some)
  }

  /// Ends our direction; the other side's `recv` returns `None`
  pub fn finish(&mut self) {
    self.pipe.finish();
  }

  /// Resolves once the other side received everything up to our `finish`
  pub async fn flushed(&self) -> Result<()> {
    self.pipe.flushed().await
  }

  /// Gives up on the stream; the other side fails with `why`
  pub fn abort(self, why: &str) {
    self.pipe.abort(why);
  }

  /// The raw pipe, carrying on where the frames ended
  pub fn into_pipe(self) -> Pipe {
    self.pipe
  }
}

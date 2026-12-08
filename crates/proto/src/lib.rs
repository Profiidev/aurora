//! Postcard wire messages exchanged between aurorad and the mobile app.

use std::net::SocketAddr;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u32 = 4;
pub const ALPN: &[u8] = b"aurora/4";

pub const MAX_FRAME: u32 = 64 * 1024;

pub type Id = [u8; 32];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
/// Handshakes: pairing, the session `Hello` and the nearby `Who`. Every
/// stream a session opens afterwards starts with an [`Open`].
pub enum Msg {
  /// First message of a pairing stream, sent by the dialer
  PairHello {
    name: String,
    os: String,
    nonce: [u8; 16],
    /// Where the dialer can be reached, so the acceptor can reconnect later
    relay: Option<String>,
    addrs: Vec<SocketAddr>,
  },
  /// Acceptor's answer to [`Msg::PairHello`]
  PairNonce {
    name: String,
    os: String,
    nonce: [u8; 16],
    relay: Option<String>,
    addrs: Vec<SocketAddr>,
  },
  PairDecision {
    accept: bool,
  },
  /// First message of a session stream between paired devices, both ways
  Hello {
    name: String,
    os: String,
    /// Names of the services the sender runs
    services: Vec<String>,
  },
  /// Answer to a [`Msg::Hello`] from a device we no longer know
  Unpair,
  /// Asks a device found on the local network for its name
  Who,
  /// Answer to [`Msg::Who`]
  Info {
    name: String,
    os: String,
  },
}

/// First frame of every stream in a session between paired devices
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Open {
  /// One-way, on a uni stream. `kind` is `service:verb`.
  Message { kind: String, body: Vec<u8> },
  /// Answered with one [`Reply`] on the same bi stream
  Request { kind: String, body: Vec<u8> },
  /// A resumable stream: answered with a [`Reply`], then [`Seg`]s both ways.
  /// `sid` is chosen by the opener, unique among its streams to this device.
  Stream {
    kind: String,
    sid: u64,
    header: Vec<u8>,
  },
  /// Carries stream `sid` on, here, after its connection broke or a better
  /// one came up. `have`: bytes the opener received so far. Answered with
  /// [`Reply::Ok`] holding the acceptor's own `have` as postcard `u64`.
  Resume { sid: u64, have: u64 },
}

/// Answer to a request or stream [`Open`]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Reply {
  Ok(Vec<u8>),
  Err(String),
  /// The receiver has no handler for this kind (an older or newer build)
  Unsupported,
  /// The receiver does not allow this device to use the kind's service
  Denied,
}

/// One piece of a resumable stream, after its [`Open::Stream`] or
/// [`Open::Resume`]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Seg {
  /// The next bytes of the sender's direction
  Data(Vec<u8>),
  /// The sender received this many bytes of the other direction in total
  Ack(u64),
  /// The sender's direction ends after the bytes before this. Counts as
  /// one byte for [`Seg::Ack`], so acking it shows it arrived.
  Fin,
  /// The sender gave up on the stream; no resume follows
  Reset(String),
}

/// Largest [`Seg::Data`] payload, well below [`MAX_FRAME`]
pub const MAX_SEG: usize = 32 * 1024;

pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
  Ok(postcard::to_stdvec(value)?)
}

pub fn decode<T: DeserializeOwned>(buf: &[u8]) -> Result<T> {
  Ok(postcard::from_bytes(buf)?)
}

/// One length-prefixed postcard frame
pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, value: &T) -> Result<()> {
  let buf = encode(value)?;
  w.write_all(&(buf.len() as u32).to_be_bytes()).await?;
  w.write_all(&buf).await?;
  Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> Result<T> {
  let mut len = [0u8; 4];
  r.read_exact(&mut len).await?;
  let len = u32::from_be_bytes(len);
  if len > MAX_FRAME {
    bail!("frame too large: {len}");
  }
  let mut buf = vec![0u8; len as usize];
  r.read_exact(&mut buf).await?;
  decode(&buf)
}

pub async fn write_msg<W: AsyncWrite + Unpin>(w: &mut W, msg: &Msg) -> Result<()> {
  write_frame(w, msg).await
}

pub async fn read_msg<R: AsyncRead + Unpin>(r: &mut R) -> Result<Msg> {
  read_frame(r).await
}

#[cfg(test)]
mod tests {
  use super::*;

  #[tokio::test]
  async fn frames_round_trip() {
    let (mut a, mut b) = tokio::io::duplex(1024);
    let msg = Msg::PairHello {
      name: "x".into(),
      os: "Android".into(),
      nonce: [7; 16],
      relay: None,
      addrs: vec![],
    };
    for msg in [
      msg,
      Msg::Who,
      Msg::Info {
        name: "home".into(),
        os: "Linux".into(),
      },
    ] {
      write_msg(&mut a, &msg).await.unwrap();
      assert_eq!(read_msg(&mut b).await.unwrap(), msg);
    }
  }

  #[tokio::test]
  async fn opens_replies_and_segs_round_trip() {
    let (mut a, mut b) = tokio::io::duplex(1024);
    let open = Open::Message {
      kind: "battery:status".into(),
      body: encode(&(Some(80u8), true)).unwrap(),
    };
    write_frame(&mut a, &open).await.unwrap();
    let got: Open = read_frame(&mut b).await.unwrap();
    assert_eq!(got, open);
    let Open::Message { body, .. } = got else {
      unreachable!()
    };
    assert_eq!(
      decode::<(Option<u8>, bool)>(&body).unwrap(),
      (Some(80), true)
    );
    for open in [
      Open::Stream {
        kind: "files:send".into(),
        sid: 7,
        header: vec![1],
      },
      Open::Resume { sid: 7, have: 99 },
    ] {
      write_frame(&mut a, &open).await.unwrap();
      assert_eq!(read_frame::<_, Open>(&mut b).await.unwrap(), open);
    }
    for seg in [
      Seg::Data(vec![1, 2]),
      Seg::Ack(3),
      Seg::Fin,
      Seg::Reset("x".into()),
    ] {
      write_frame(&mut a, &seg).await.unwrap();
      assert_eq!(read_frame::<_, Seg>(&mut b).await.unwrap(), seg);
    }
    for reply in [
      Reply::Ok(vec![1]),
      Reply::Err("no".into()),
      Reply::Unsupported,
      Reply::Denied,
    ] {
      write_frame(&mut a, &reply).await.unwrap();
      assert_eq!(read_frame::<_, Reply>(&mut b).await.unwrap(), reply);
    }
  }

  #[tokio::test]
  async fn rejects_oversize_frames() {
    let (mut a, mut b) = tokio::io::duplex(16);
    a.write_all(&(MAX_FRAME + 1).to_be_bytes()).await.unwrap();
    assert!(read_frame::<_, Msg>(&mut b).await.is_err());
  }
}

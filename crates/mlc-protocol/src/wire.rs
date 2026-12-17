//! Framing: each frame is a big-endian `u32` byte length followed by that many
//! bytes of UTF-8 JSON. Max frame size is [`MAX_FRAME`].

use serde::{Serialize, de::DeserializeOwned};
use std::io;

pub const MAX_FRAME: usize = 64 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum WireError {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("frame too large: {0} bytes")]
    TooLarge(usize),
}

/// Encode a value as a complete frame (length prefix + JSON).
pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, WireError> {
    let mut buf = vec![0u8; 4];
    serde_json::to_writer(&mut buf, value)?;
    let len = buf.len() - 4;
    if len > MAX_FRAME { return Err(WireError::TooLarge(len)); }
    buf[..4].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(buf)
}

pub fn decode<T: DeserializeOwned>(payload: &[u8]) -> Result<T, WireError> {
    Ok(serde_json::from_slice(payload)?)
}

/// Blocking read of one frame. `Ok(None)` on clean EOF.
pub fn read_frame_blocking<R: io::Read, T: DeserializeOwned>(r: &mut R) -> Result<Option<T>, WireError> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME { return Err(WireError::TooLarge(len)); }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(decode(&buf)?))
}

pub fn write_frame_blocking<W: io::Write, T: Serialize>(w: &mut W, value: &T) -> Result<(), WireError> {
    w.write_all(&encode(value)?)?;
    w.flush()?;
    Ok(())
}

#[cfg(feature = "tokio")]
mod async_io {
    use super::*;
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

    /// Read one frame. `Ok(None)` on clean EOF.
    pub async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> Result<Option<T>, WireError> {
        let mut len = [0u8; 4];
        match r.read_exact(&mut len).await {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let len = u32::from_be_bytes(len) as usize;
        if len > MAX_FRAME { return Err(WireError::TooLarge(len)); }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf).await?;
        Ok(Some(decode(&buf)?))
    }

    pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, value: &T) -> Result<(), WireError> {
        w.write_all(&encode(value)?).await?;
        w.flush().await?;
        Ok(())
    }
}
#[cfg(feature = "tokio")]
pub use async_io::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::*;

    #[test]
    fn frame_roundtrip() {
        let f = ClientFrame { id: 9, request: Request::ListCategories };
        let bytes = encode(&f).unwrap();
        let mut cur = std::io::Cursor::new(bytes);
        let back: ClientFrame = read_frame_blocking(&mut cur).unwrap().unwrap();
        assert_eq!(back, f);
        let none: Option<ClientFrame> = read_frame_blocking(&mut cur).unwrap();
        assert!(none.is_none());
    }
}

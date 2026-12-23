//! The MINICAP stream of `idb_companion`: a header once (its length is its second byte, 24), then for every picture
//! a little-endian `u32` length and that many bytes of JPEG. Chunks cut it anywhere.
use bytes::{Buf, Bytes, BytesMut};

/// A longer picture means the stream is out of step.
const MAX_JPEG: usize = 32 << 20;

#[derive(Default)]
pub(crate) struct Parser {
    buffer: BytesMut,
    header_done: bool,
}

impl Parser {
    /// Takes the next chunk; returns the newest complete picture in what has arrived, older ones are dropped.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Option<Bytes>, String> {
        self.buffer.extend_from_slice(chunk);
        if !self.header_done {
            if self.buffer.len() < 2 {
                return Ok(None);
            }
            let size = self.buffer[1] as usize;
            if self.buffer[0] != 1 || size < 2 {
                return Err("the video stream has an unknown format".into());
            }
            if self.buffer.len() < size {
                return Ok(None);
            }
            self.buffer.advance(size);
            self.header_done = true;
        }
        let mut newest = None;
        while self.buffer.len() >= 4 {
            let size = u32::from_le_bytes([self.buffer[0], self.buffer[1], self.buffer[2], self.buffer[3]]) as usize;
            if size > MAX_JPEG {
                return Err("the video stream is out of step".into());
            }
            if self.buffer.len() < 4 + size {
                break;
            }
            self.buffer.advance(4);
            newest = Some(self.buffer.split_to(size).freeze());
        }
        Ok(newest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_survive_any_chunking() {
        let pictures: Vec<Vec<u8>> = (0..40usize).map(|i| vec![i as u8; 1 + i * 137 % 911]).collect();
        let mut stream = vec![1u8, 24];
        stream.resize(24, 0);
        for p in &pictures {
            stream.extend_from_slice(&(p.len() as u32).to_le_bytes());
            stream.extend_from_slice(p);
        }
        let mut seed = 0x9e37_79b9_u64;
        for round in 0..200 {
            let mut parser = Parser::default();
            let mut seen = Vec::new();
            let mut at = 0;
            while at < stream.len() {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                // Small chunks cut headers and lengths; large ones hold several pictures.
                let max = if round % 2 == 0 { 7 } else { 2000 };
                let n = (1 + seed as usize % max).min(stream.len() - at);
                if let Some(p) = parser.push(&stream[at..at + n]).unwrap() {
                    seen.push(p);
                }
                at += n;
            }
            assert_eq!(seen.last().unwrap().as_ref(), pictures.last().unwrap().as_slice());
            assert!(seen.iter().all(|s| pictures.iter().any(|p| p == s.as_ref())));
        }
    }

    #[test]
    fn a_length_out_of_bounds_is_an_error() {
        let mut stream = vec![1u8, 24];
        stream.resize(24, 0);
        stream.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(Parser::default().push(&stream).is_err());
    }
}

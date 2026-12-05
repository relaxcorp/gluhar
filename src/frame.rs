//! Кадры локального канала Discord: 4 байта opcode, 4 байта длины тела, затем JSON.
//!
//! Порядок байт в официальной доке не назван, но пример рукопожатия там
//! (`00 00 00 00 2D 00 00 00`) читается только как little-endian, и так же
//! пишут discordjs/RPC (`writeInt32LE`) и другие живые клиенты.

use std::fmt;

pub const OP_HANDSHAKE: u32 = 0;
pub const OP_FRAME: u32 = 1;
pub const OP_CLOSE: u32 = 2;
pub const OP_PING: u32 = 3;
pub const OP_PONG: u32 = 4;

/// Больше этого Discord не шлёт; длиннее - значит, поток сбился.
pub const MAX_BODY: usize = 8 * 1024 * 1024;

pub fn encode(op: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&op.to_le_bytes());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

#[derive(Debug, PartialEq)]
pub enum FrameError {
    TooLong(u32),
    BadOpcode(u32),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong(n) => write!(f, "кадр слишком длинный: {n} байт"),
            Self::BadOpcode(op) => write!(f, "неизвестный opcode {op}"),
        }
    }
}

/// Собирает кадры из кусков, как они пришли из канала.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Следующий целый кадр, если он уже пришёл полностью.
    pub fn next_frame(&mut self) -> Result<Option<(u32, Vec<u8>)>, FrameError> {
        if self.buf.len() < 8 {
            return Ok(None);
        }
        let op = u32::from_le_bytes(self.buf[0..4].try_into().unwrap());
        let len = u32::from_le_bytes(self.buf[4..8].try_into().unwrap());
        if op > OP_PONG {
            return Err(FrameError::BadOpcode(op));
        }
        if len as usize > MAX_BODY {
            return Err(FrameError::TooLong(len));
        }
        let end = 8 + len as usize;
        if self.buf.len() < end {
            return Ok(None);
        }
        let body = self.buf[8..end].to_vec();
        self.buf.drain(..end);
        Ok(Some((op, body)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_bytes_match_docs() {
        // пример из доки: opcode 0 и длина 0x2D = 45
        let body = vec![b'x'; 45];
        let f = encode(OP_HANDSHAKE, &body);
        assert_eq!(&f[..8], &[0, 0, 0, 0, 0x2D, 0, 0, 0]);
        assert_eq!(f.len(), 53);
    }

    #[test]
    fn roundtrip_and_split_reads() {
        let a = encode(OP_FRAME, br#"{"cmd":"DISPATCH","evt":"READY"}"#);
        let b = encode(OP_PING, b"{}");
        let mut all = a.clone();
        all.extend_from_slice(&b);
        // кормим по одному байту: кадры должны собраться ровно на своих границах
        let mut d = Decoder::default();
        let mut got = Vec::new();
        for byte in &all {
            d.push(std::slice::from_ref(byte));
            while let Some(fr) = d.next_frame().unwrap() {
                got.push(fr);
            }
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, OP_FRAME);
        assert_eq!(got[0].1, br#"{"cmd":"DISPATCH","evt":"READY"}"#);
        assert_eq!(got[1], (OP_PING, b"{}".to_vec()));
    }

    #[test]
    fn empty_body_and_partial_header() {
        let mut d = Decoder::default();
        d.push(&[1, 0, 0]);
        assert_eq!(d.next_frame(), Ok(None));
        d.push(&[0, 0, 0, 0, 0]);
        assert_eq!(d.next_frame(), Ok(Some((OP_FRAME, Vec::new()))));
        assert_eq!(d.next_frame(), Ok(None));
    }

    #[test]
    fn garbage_is_rejected() {
        let mut d = Decoder::default();
        d.push(&[1, 0, 0, 0, 0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(d.next_frame(), Err(FrameError::TooLong(u32::MAX)));
        let mut d = Decoder::default();
        d.push(&encode(9, b"{}"));
        assert_eq!(d.next_frame(), Err(FrameError::BadOpcode(9)));
    }
}

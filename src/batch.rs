//! Write batch and the on-disk op encoding.
//!
//!   op := type:u8 klen:u32 vlen:u32 key[klen] value[vlen]   (little endian)

use crate::error::{Error, Result};

pub const MAX_KEY_SIZE: usize = 65535;
pub const MAX_VALUE_SIZE: usize = 1 << 30;

pub(crate) const FRAME_MAGIC: u32 = 0x314F_4946; // "FIO1"
pub(crate) const FRAME_HDR: usize = 16;
pub(crate) const OP_HDR: usize = 9;
pub(crate) const OP_PUT: u8 = 1;
pub(crate) const OP_DEL: u8 = 2;

#[inline]
pub(crate) fn get_u32(p: &[u8]) -> u32 {
    u32::from_le_bytes([p[0], p[1], p[2], p[3]])
}

/// Mutations applied atomically (as a single CRC-protected frame): after a
/// crash either all or none are visible.
#[derive(Debug, Default, Clone)]
pub struct Batch {
    pub(crate) buf: Vec<u8>,
    pub(crate) count: u32,
    pub(crate) user_bytes: u64,
}

impl Batch {
    pub fn new() -> Batch {
        Batch::default()
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.add(OP_PUT, key, value)
    }

    pub fn delete(&mut self, key: &[u8]) -> Result<()> {
        self.add(OP_DEL, key, &[])
    }

    pub fn count(&self) -> usize {
        self.count as usize
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.count = 0;
        self.user_bytes = 0;
    }

    fn add(&mut self, ty: u8, key: &[u8], value: &[u8]) -> Result<()> {
        if key.is_empty() || key.len() > MAX_KEY_SIZE || value.len() > MAX_VALUE_SIZE {
            return Err(Error::InvalidArgument);
        }
        let rec = OP_HDR + key.len() + value.len();
        if self.buf.len() + rec > u32::MAX as usize - FRAME_HDR {
            return Err(Error::InvalidArgument);
        }
        self.buf.try_reserve(rec).map_err(|_| Error::NoMem)?;
        self.buf.push(ty);
        self.buf
            .extend_from_slice(&(key.len() as u32).to_le_bytes());
        self.buf
            .extend_from_slice(&(value.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(key);
        self.buf.extend_from_slice(value);
        self.count += 1;
        self.user_bytes += (key.len() + value.len()) as u64;
        Ok(())
    }
}

/// Check that `p` holds exactly `count` well-formed ops.
pub(crate) fn validate_payload(p: &[u8], count: u32) -> bool {
    let mut off = 0usize;
    for _ in 0..count {
        if p.len() - off < OP_HDR {
            return false;
        }
        let ty = p[off];
        let kl = get_u32(&p[off + 1..]) as u64;
        let vl = get_u32(&p[off + 5..]) as u64;
        if (ty != OP_PUT && ty != OP_DEL) || kl == 0 || (ty == OP_DEL && vl != 0) {
            return false;
        }
        if ((p.len() - off - OP_HDR) as u64) < kl + vl {
            return false;
        }
        off += OP_HDR + (kl + vl) as usize;
    }
    off == p.len()
}

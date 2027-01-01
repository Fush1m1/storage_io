//! CRC32C (Castagnoli). ARMv8 CRC instructions on Apple silicon / iOS,
//! table driven (slicing-by-8) otherwise.

const POLY: u32 = 0x82F6_3B78;

static TABLE: [[u32; 256]; 8] = build_table();

const fn build_table() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut i = 0;
    while i < 256 {
        let mut j = 1;
        while j < 8 {
            t[j][i] = (t[j - 1][i] >> 8) ^ t[0][(t[j - 1][i] & 0xFF) as usize];
            j += 1;
        }
        i += 1;
    }
    t
}

/// Extend `crc` (0 for a fresh checksum) with `data`.
pub fn crc32c(crc: u32, data: &[u8]) -> u32 {
    #[cfg(all(target_arch = "aarch64", target_feature = "crc"))]
    {
        hw(crc, data)
    }
    #[cfg(not(all(target_arch = "aarch64", target_feature = "crc")))]
    {
        sw(crc, data)
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "crc"))]
fn hw(crc: u32, data: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32cb, __crc32cd};
    let mut crc = !crc;
    let mut chunks = data.chunks_exact(8);
    // SAFETY: the `crc` target feature is enabled at compile time.
    unsafe {
        for c in &mut chunks {
            crc = __crc32cd(crc, u64::from_le_bytes(c.try_into().unwrap()));
        }
        for &b in chunks.remainder() {
            crc = __crc32cb(crc, b);
        }
    }
    !crc
}

#[cfg_attr(all(target_arch = "aarch64", target_feature = "crc"), allow(dead_code))]
fn sw(crc: u32, data: &[u8]) -> u32 {
    let t = &TABLE;
    let mut crc = !crc;
    let mut chunks = data.chunks_exact(8);
    for p in &mut chunks {
        let lo = crc ^ u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
        crc = t[7][(lo & 0xFF) as usize]
            ^ t[6][((lo >> 8) & 0xFF) as usize]
            ^ t[5][((lo >> 16) & 0xFF) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][p[4] as usize]
            ^ t[2][p[5] as usize]
            ^ t[1][p[6] as usize]
            ^ t[0][p[7] as usize];
    }
    for &b in chunks.remainder() {
        crc = (crc >> 8) ^ t[0][((crc ^ b as u32) & 0xFF) as usize];
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vector_and_incremental() {
        assert_eq!(crc32c(0, b"123456789"), 0xE306_9283);
        assert_eq!(crc32c(crc32c(0, b"1234"), b"56789"), 0xE306_9283);
        assert_eq!(crc32c(0, b""), 0);
    }

    #[test]
    fn software_matches_dispatch() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 31 + 7) as u8).collect();
        for n in [0, 1, 7, 8, 9, 63, 1000] {
            assert_eq!(sw(0, &data[..n]), crc32c(0, &data[..n]));
        }
    }
}

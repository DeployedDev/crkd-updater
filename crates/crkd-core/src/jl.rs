//! Primitive JieLi ciphers and checksums used by the official upgrade DLL.

/// CRC-16/XMODEM (poly 0x1021, init 0, not reflected).
pub fn crc16(data: &[u8]) -> u16 {
    crc16_with(0, data)
}

pub fn crc16_with(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// CRC-8/MAXIM (reflected poly 0x8C, init 0), used on obfuscated CDBs.
pub fn crc8_maxim(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x8c
            } else {
                crc >> 1
            };
        }
    }
    crc
}

/// The JieLi "ENC" LFSR stream cipher (self-inverse).
///
/// If `addr` is non-zero, the key is first mixed with `addr >> 2`.
pub fn enc(buf: &mut [u8], key: u16, addr: u32) {
    let mut k = key;
    if addr != 0 {
        k ^= (addr >> 2) as u16;
    }
    for (i, b) in buf.iter_mut().enumerate() {
        if i != 0 {
            k = if k & 0x8000 != 0 {
                (k << 1) ^ 0x1021
            } else {
                k << 1
            };
        }
        *b ^= k as u8;
    }
}

pub fn enc_copy(buf: &[u8], key: u16, addr: u32) -> Vec<u8> {
    let mut v = buf.to_vec();
    enc(&mut v, key, addr);
    v
}

/// ENC applied in independent 32-byte chunks, re-keyed per chunk with the
/// running address (DLL 0x180003120). Used for encrypted UFW entries.
pub fn enc_blocks(buf: &mut [u8], key: u16, start_addr: u32) {
    for (i, chunk) in buf.chunks_mut(32).enumerate() {
        let addr = start_addr.wrapping_add((i * 32) as u32);
        let k = key ^ (addr >> 2) as u16;
        enc(chunk, k, 0);
    }
}

/// The DLL's string/resource obfuscation: 32-byte blocks keyed by offset.
pub fn str_dec(buf: &mut [u8]) {
    for (i, chunk) in buf.chunks_mut(32).enumerate() {
        let off = (i * 32) as u32;
        let k = (((0x7117 + off) >> 2) ^ 0x7117) as u16;
        enc(chunk, k, 0);
    }
}

pub fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

pub fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Read a NUL/0xFF-terminated ASCII string.
pub fn cstr(b: &[u8]) -> String {
    let end = b
        .iter()
        .position(|&c| c == 0 || c == 0xff)
        .unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc16_xmodem_check() {
        assert_eq!(crc16(b"123456789"), 0x31c3);
    }

    #[test]
    fn crc8_maxim_check() {
        assert_eq!(crc8_maxim(b"123456789"), 0xa1);
    }

    #[test]
    fn enc_roundtrip() {
        let orig = b"hello world, this is a test of enc".to_vec();
        let mut v = orig.clone();
        enc(&mut v, 0x1234, 0x400);
        assert_ne!(v, orig);
        enc(&mut v, 0x1234, 0x400);
        assert_eq!(v, orig);
    }
}

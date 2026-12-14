//! Read-only inspection of a device's flash through the loader's region
//! CRC command (`FC 13`).
//!
//! The CRKD RAM loader has no flash read command: `FD 05`, which other
//! JieLi loaders provide, is refused, and so is the `FC 09` read-out
//! unlock. It does return the CRC-16 of any region, however small, and the
//! CRC-16 of a two-byte region identifies those two bytes. That is enough
//! to compare the flash with an image, and to reconstruct the whole flash.
//!
//! The functions here take the CRC query as a closure, so they can be
//! tested without a device.

use crate::jl::crc16;
use anyhow::{Result, ensure};

/// Flash sector size.
pub const SECTOR: u32 = 0x1000;
/// Flash page size.
pub const PAGE: u32 = 0x100;

/// Returns the device's CRC-16 of `len` bytes of flash at `addr`.
pub type CrcQuery<'a> = dyn FnMut(u32, u32) -> Result<u16> + 'a;

/// Inverse of the CRC-16 on two-byte messages: `table[crc]` is the message.
fn pair_table() -> Result<Vec<[u8; 2]>> {
    let mut table = vec![[0u8; 2]; 0x10000];
    let mut seen = vec![false; 0x10000];
    for a in 0..=255u8 {
        for b in 0..=255u8 {
            let c = crc16(&[a, b]) as usize;
            ensure!(!seen[c], "CRC-16 is not invertible on two bytes");
            seen[c] = true;
            table[c] = [a, b];
        }
    }
    Ok(table)
}

/// True if the device's sector at `addr` holds `want`, judged by 17
/// checksums: the whole sector, then each page.
fn sector_is(addr: u32, sector_crc: u16, want: &[u8], crc: &mut CrcQuery) -> Result<bool> {
    if crc16(want) != sector_crc {
        return Ok(false);
    }
    for (i, page) in want.chunks(PAGE as usize).enumerate() {
        if crc(addr + i as u32 * PAGE, page.len() as u32)? != crc16(page) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Compare the device's flash with `image`. Returns the address ranges
/// (start, end) that differ, merged; empty means identical. Reads only.
pub fn compare(
    image: &[u8],
    crc: &mut CrcQuery,
    progress: &mut dyn FnMut(u32, u32),
) -> Result<Vec<(u32, u32)>> {
    let total = image.len() as u32;
    let mut bad: Vec<(u32, u32)> = Vec::new();
    let mut addr = 0u32;
    for chunk in image.chunks(SECTOR as usize) {
        let end = addr + chunk.len() as u32;
        if crc(addr, chunk.len() as u32)? != crc16(chunk) {
            match bad.last_mut() {
                Some(last) if last.1 == addr => last.1 = end,
                _ => bad.push((addr, end)),
            }
        }
        addr = end;
        progress(addr, total);
    }
    Ok(bad)
}

/// How each sector of a reconstructed flash was obtained.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BackupSummary {
    /// Sectors identical to the supplied image.
    pub image: u32,
    /// Blank (all 0xFF) sectors.
    pub blank: u32,
    /// Addresses of the sectors read two bytes at a time.
    pub read: Vec<u32>,
}

/// Reconstruct `size` bytes of flash. Reads only.
///
/// A sector that is blank, or identical to the same sector of `image`
/// (what the flash is expected to hold; may be empty), is confirmed with 17
/// checksums and taken from that data. Any other sector, or every sector
/// with `exact`, is read two bytes at a time. Each reconstructed sector is
/// checked against the device's CRC of the whole sector.
pub fn reconstruct(
    size: u32,
    image: &[u8],
    exact: bool,
    crc: &mut CrcQuery,
    progress: &mut dyn FnMut(u32, u32),
) -> Result<(Vec<u8>, BackupSummary)> {
    ensure!(
        size.is_multiple_of(SECTOR),
        "flash size {size:#x} is not a whole number of sectors"
    );
    let pairs = pair_table()?;
    let blank = vec![0xffu8; SECTOR as usize];
    let mut out = Vec::with_capacity(size as usize);
    let mut summary = BackupSummary::default();
    for addr in (0..size).step_by(SECTOR as usize) {
        let sector_crc = crc(addr, SECTOR)?;
        let known = image
            .get(addr as usize..(addr + SECTOR) as usize)
            .filter(|_| !exact);
        if let Some(k) = known
            && sector_is(addr, sector_crc, k, crc)?
        {
            out.extend_from_slice(k);
            summary.image += 1;
        } else if !exact && sector_is(addr, sector_crc, &blank, crc)? {
            out.extend_from_slice(&blank);
            summary.blank += 1;
        } else {
            let start = out.len();
            for off in (0..SECTOR).step_by(2) {
                out.extend_from_slice(&pairs[crc(addr + off, 2)? as usize]);
            }
            ensure!(
                crc16(&out[start..]) == sector_crc,
                "sector {addr:#x}: the reconstructed data does not match the device's CRC"
            );
            summary.read.push(addr);
        }
        progress(addr + SECTOR, size);
    }
    Ok((out, summary))
}

/// The highest blank sector at or above `from` (rounded up to a sector),
/// leaving the last sector of the flash alone. Judged by 17 checksums.
pub fn find_blank_sector(from: u32, size: u32, crc: &mut CrcQuery) -> Result<Option<u32>> {
    let blank = vec![0xffu8; SECTOR as usize];
    let first = from.div_ceil(SECTOR) * SECTOR;
    let mut addr = size.saturating_sub(2 * SECTOR);
    while addr >= first && addr + SECTOR < size {
        let c = crc(addr, SECTOR)?;
        if sector_is(addr, c, &blank, crc)? {
            return Ok(Some(addr));
        }
        if addr < SECTOR {
            break;
        }
        addr -= SECTOR;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A flash image, and a CRC query over it that counts its calls.
    struct Fake {
        flash: Vec<u8>,
        calls: u32,
    }

    impl Fake {
        fn query(&mut self) -> impl FnMut(u32, u32) -> Result<u16> + '_ {
            |addr, len| {
                self.calls += 1;
                Ok(crc16(&self.flash[addr as usize..(addr + len) as usize]))
            }
        }
    }

    fn pattern(n: usize, seed: u32) -> Vec<u8> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (s >> 16) as u8
            })
            .collect()
    }

    /// 256 KiB: a 32 KiB image, one changed image byte, and data in two
    /// sectors above it.
    fn device() -> (Fake, Vec<u8>) {
        let image = pattern(0x8000, 1);
        let mut flash = vec![0xffu8; 0x40000];
        flash[..image.len()].copy_from_slice(&image);
        flash[0x2345] ^= 1;
        flash[0x3e000..0x3e010].copy_from_slice(&pattern(16, 2));
        flash[0x3fffe] = 0x12;
        flash[0x3ffff] = 0x34;
        (Fake { flash, calls: 0 }, image)
    }

    #[test]
    fn two_byte_crc_is_invertible() {
        let t = pair_table().unwrap();
        assert_eq!(t[crc16(&[0xab, 0xcd]) as usize], [0xab, 0xcd]);
        assert_eq!(t[crc16(&[0xff, 0xff]) as usize], [0xff, 0xff]);
    }

    #[test]
    fn reconstruct_is_byte_exact() {
        let (mut dev, image) = device();
        let want = dev.flash.clone();
        let (got, sum) =
            reconstruct(0x40000, &image, false, &mut dev.query(), &mut |_, _| {}).unwrap();
        assert_eq!(got, want);
        assert_eq!(sum.image, 7);
        assert_eq!(sum.read, vec![0x2000, 0x3e000, 0x3f000]);
        assert_eq!(sum.blank, 64 - 7 - 3);
        // Known sectors cost 17 or 18 queries, the others about 2050.
        assert!(dev.calls < 3 * 2100 + 61 * 20);
    }

    #[test]
    fn reconstruct_exact_reads_every_pair() {
        let (mut dev, image) = device();
        let want = dev.flash.clone();
        let (got, sum) =
            reconstruct(0x40000, &image, true, &mut dev.query(), &mut |_, _| {}).unwrap();
        assert_eq!(got, want);
        assert_eq!(sum.read.len(), 64);
        assert_eq!(dev.calls, 64 * 2049);
    }

    #[test]
    fn reconstruct_without_an_image() {
        let (mut dev, _) = device();
        let want = dev.flash.clone();
        let (got, sum) =
            reconstruct(0x40000, &[], false, &mut dev.query(), &mut |_, _| {}).unwrap();
        assert_eq!(got, want);
        assert_eq!(sum.image, 0);
        assert_eq!(sum.read.len(), 10);
    }

    #[test]
    fn reconstruct_rejects_an_inconsistent_device() {
        // A device whose two-byte CRCs disagree with its sector CRC.
        let flash = pattern(0x1000, 3);
        let mut crc = |addr: u32, len: u32| -> Result<u16> {
            let d = &flash[addr as usize..(addr + len) as usize];
            Ok(if len == 2 && addr == 0x10 {
                0
            } else {
                crc16(d)
            })
        };
        assert!(reconstruct(0x1000, &[], false, &mut crc, &mut |_, _| {}).is_err());
    }

    #[test]
    fn compare_reports_merged_ranges() {
        let (mut dev, image) = device();
        let bad = compare(&image, &mut dev.query(), &mut |_, _| {}).unwrap();
        assert_eq!(bad, vec![(0x2000, 0x3000)]);
        dev.flash[0x3001] ^= 1;
        dev.flash[0x7fff] ^= 1;
        let bad = compare(&image, &mut dev.query(), &mut |_, _| {}).unwrap();
        assert_eq!(bad, vec![(0x2000, 0x4000), (0x7000, 0x8000)]);
        let same = dev.flash[..0x8000].to_vec();
        assert!(
            compare(&same, &mut dev.query(), &mut |_, _| {})
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn blank_sector_search() {
        let (mut dev, image) = device();
        // 0x3f000 is the last sector (never used); 0x3e000 holds data.
        let s = find_blank_sector(image.len() as u32, 0x40000, &mut dev.query()).unwrap();
        assert_eq!(s, Some(0x3d000));
        dev.flash[0x8000..].fill(0x55);
        let s = find_blank_sector(image.len() as u32, 0x40000, &mut dev.query()).unwrap();
        assert_eq!(s, None);
    }
}

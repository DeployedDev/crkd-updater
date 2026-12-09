//! Firmware for the CRKD PlayStation and Xbox guitars and their receivers,
//! as shipped in CRKD's console updaters (`crkd-guitar-ps-updater-*.exe`,
//! `crkd-guitar-xbox-updater-*.exe`).
//!
//! These updaters drive a vendor library ("HJZApp.dll") that talks to the
//! device over USB HID. Each device variant has one to three chips ("ICs"),
//! and each chip gets its own firmware image. Everything here was worked out
//! by reading the updaters; none of it has been tested on hardware.
//!
//! Image layout (little-endian):
//!
//! | off  | field                                                   |
//! |------|---------------------------------------------------------|
//! | 0x00 | u32 chip id (answered by the device's ID query)         |
//! | 0x04 | u32 revision                                            |
//! | 0x08 | u32 payload length (multiple of the chunk size)         |
//! | 0x0c | u32 chunk size (0x400)                                  |
//! | 0x10 | u32 flash address of the payload                        |
//! | 0x14 | u32 offset of the chunk written last                    |
//! | 0x18 | u32 sum of the checksum table                           |
//! | 0x40 | u32 checksum per chunk                                  |
//! | ...  | payload, directly after the table (encrypted)           |
//! | ...  | zero padding to a multiple of 16                        |
//! | end  | MD5 of everything before it                             |

use crate::firmware::Pe;
use crate::jl::u32le;
use anyhow::{Context, Result, bail, ensure};
use md5::{Digest, Md5};
use std::fmt;

/// Marker of the vendor library inside a console updater.
pub const LIBRARY_MARKER: &[u8] = b"HJZAppDLL";

/// One chip firmware image.
#[derive(Clone)]
pub struct Image {
    /// The whole blob, header to MD5 trailer.
    pub raw: Vec<u8>,
    /// Where it was found in the updater.
    pub file_offset: usize,
}

impl fmt::Debug for Image {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Image(id {:#x}, rev {:#x}, {} bytes)",
            self.id(),
            self.revision(),
            self.raw.len()
        )
    }
}

impl Image {
    /// Parse and fully validate an image starting at `data[0]`.
    /// Returns `None` if this is not an image.
    pub fn parse(data: &[u8], file_offset: usize) -> Option<Image> {
        if data.len() < 0x40 + 16 {
            return None;
        }
        let total = u32le(data, 0x08) as usize;
        let chunk = u32le(data, 0x0c) as usize;
        if chunk != 0x400 || total == 0 || !total.is_multiple_of(chunk) || total > 2 << 20 {
            return None;
        }
        if u32le(data, 0x10) != 0 || u32le(data, 0x30) > 1 {
            return None;
        }
        let n = total / chunk;
        let table_end = 0x40 + 4 * n;
        if table_end > data.len() {
            return None;
        }
        let mut sum = 0u32;
        for i in 0..n {
            let v = u32le(data, 0x40 + 4 * i);
            if v as usize > 255 * chunk {
                return None;
            }
            sum = sum.wrapping_add(v);
        }
        if sum != u32le(data, 0x18) {
            return None;
        }
        let len = (table_end + total).next_multiple_of(16) + 16;
        if len > data.len() {
            return None;
        }
        let img = Image {
            raw: data[..len].to_vec(),
            file_offset,
        };
        img.md5_ok().then_some(img)
    }

    fn field(&self, off: usize) -> u32 {
        u32le(&self.raw, off)
    }

    pub fn id(&self) -> u32 {
        self.field(0x00)
    }
    pub fn revision(&self) -> u32 {
        self.field(0x04)
    }
    /// Payload length in bytes.
    pub fn total(&self) -> u32 {
        self.field(0x08)
    }
    pub fn chunk_size(&self) -> u32 {
        self.field(0x0c)
    }
    /// Flash address of payload byte 0.
    pub fn base(&self) -> u32 {
        self.field(0x10)
    }
    pub fn chunk_count(&self) -> u32 {
        self.total() / self.chunk_size()
    }
    /// The chunk that is written last (it holds the vector table).
    pub fn deferred_chunk(&self) -> u32 {
        self.field(0x14) / self.chunk_size()
    }
    /// Checksum the device must report for chunk `i`.
    pub fn checksum(&self, i: u32) -> u32 {
        self.field(0x40 + 4 * i as usize)
    }
    /// Flash address of chunk `i`.
    pub fn address(&self, i: u32) -> u32 {
        self.base() + self.chunk_size() * i
    }
    /// Payload bytes of chunk `i`.
    pub fn chunk(&self, i: u32) -> &[u8] {
        let data = 0x40 + 4 * self.chunk_count() as usize;
        let c = self.chunk_size() as usize;
        let s = data + c * i as usize;
        &self.raw[s..s + c]
    }

    /// The MD5 trailer matches, as the vendor library checks.
    pub fn md5_ok(&self) -> bool {
        let (body, trailer) = self.raw.split_at(self.raw.len() - 16);
        Md5::digest(body).as_slice() == trailer
    }
}

/// Find every firmware image in an updater.
pub fn find_images(data: &[u8]) -> Vec<Image> {
    let mut out = Vec::new();
    let mut o = 0;
    while o + 0x50 <= data.len() {
        if let Some(img) = Image::parse(&data[o..], o) {
            o += img.raw.len();
            out.push(img);
        } else {
            o += 4;
        }
    }
    out
}

/// One chip of a variant: the USB IDs it shows in update mode and the id
/// it answers the ID query with (equal to its image's id).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chip {
    pub vid: u16,
    pub pid: u16,
    pub id: u16,
}

/// A device variant (colour/edition), as listed in the updater.
#[derive(Clone, Debug)]
pub struct Variant {
    /// e.g. "xbox_black".
    pub name: String,
    /// "xbox", "xbox_dongle", "ps" or "ps_dongle".
    pub family: String,
    /// e.g. "Xbox Controller Black".
    pub display: String,
    /// Chips in update order.
    pub chips: Vec<Chip>,
}

impl Variant {
    pub fn is_dongle(&self) -> bool {
        self.family.ends_with("_dongle")
    }
}

/// Everything recovered from a console updater.
pub struct HjzPackage {
    pub variants: Vec<Variant>,
    pub images: Vec<Image>,
}

impl HjzPackage {
    /// Does this look like a console updater?
    pub fn is_hjz(data: &[u8]) -> bool {
        data.windows(LIBRARY_MARKER.len())
            .any(|w| w == LIBRARY_MARKER)
    }

    pub fn from_exe(data: &[u8]) -> Result<HjzPackage> {
        let images = find_images(data);
        ensure!(
            !images.is_empty(),
            "no firmware images found in the updater"
        );
        let variants = parse_variants(data)?;
        let pkg = HjzPackage { variants, images };
        for v in &pkg.variants {
            for c in &v.chips {
                pkg.image(c.id).with_context(|| {
                    format!("no firmware image for chip {:#x} of {}", c.id, v.name)
                })?;
            }
        }
        Ok(pkg)
    }

    pub fn image(&self, id: u16) -> Option<&Image> {
        self.images.iter().find(|i| i.id() == id as u32)
    }

    pub fn variant(&self, name: &str) -> Option<&Variant> {
        self.variants.iter().find(|v| v.name == name)
    }

    /// Images for a variant, in update order.
    pub fn images_for(&self, v: &Variant) -> Vec<&Image> {
        v.chips.iter().filter_map(|c| self.image(c.id)).collect()
    }
}

/// The app keeps its variants in eight parallel arrays of eight u32s:
/// name length, name pointer, family length, family pointer, chip count,
/// chip-list pointer, display-name pointer, display-name length. The chip
/// list holds `{u16 vid, u16 pid, u16 id}` entries. The table is found
/// through the pointer to the concatenated variant names.
fn parse_variants(data: &[u8]) -> Result<Vec<Variant>> {
    const COUNT: usize = 8;
    let (pe, _) = Pe::parse(data).context("updater is not a PE executable")?;
    let names = find(data, b"xbox_blackxbox_blue").context("variant names not found")?;
    let names_va = pe
        .offset_to_va(names)
        .context("variant names outside any section")?;
    let ptr = find(data, &names_va.to_le_bytes()).context("variant table not found")?;
    let table = ptr
        .checked_sub(4 * COUNT)
        .context("variant table out of range")?;
    let col = |c: usize, i: usize| u32le(data, table + 4 * (COUNT * c + i));
    let string = |va: u32, len: u32| -> Result<String> {
        let o = pe
            .va_to_offset(va)
            .context("bad string pointer in variant table")?;
        let b = data
            .get(o..o + len as usize)
            .context("string out of range")?;
        ensure!(len > 0 && len < 64, "implausible string length {len}");
        Ok(String::from_utf8_lossy(b).into_owned())
    };
    let mut out = Vec::new();
    for i in 0..COUNT {
        let name = string(col(1, i), col(0, i))?;
        let family = string(col(3, i), col(2, i))?;
        let display = string(col(6, i), col(7, i))?;
        let n = col(4, i) as usize;
        ensure!(
            (1..=8).contains(&n),
            "implausible chip count {n} for {name}"
        );
        let list = pe
            .va_to_offset(col(5, i))
            .context("bad chip list pointer")?;
        let chips = (0..n)
            .map(|k| {
                let e = list + 6 * k;
                let w = |j: usize| u16::from_le_bytes([data[e + 2 * j], data[e + 2 * j + 1]]);
                Chip {
                    vid: w(0),
                    pid: w(1),
                    id: w(2),
                }
            })
            .collect();
        out.push(Variant {
            name,
            family,
            display,
            chips,
        });
    }
    if !out.iter().any(|v| v.name == "xbox_black") {
        bail!("variant table did not parse as expected");
    }
    Ok(out)
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Build a valid image from made-up data, for tests that must not depend
/// on CRKD's updaters. `chunks` chunks of 0x400 bytes; chunk `deferred` is
/// written last.
#[cfg(test)]
pub(crate) fn synthetic_image(id: u32, chunks: u32, deferred: u32) -> Image {
    let chunk = 0x400u32;
    let payload: Vec<u8> = (0..chunks * chunk)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let table: Vec<u32> = payload
        .chunks(chunk as usize)
        .map(|c| c.iter().map(|&b| b as u32).sum())
        .collect();
    let mut raw = vec![0u8; 0x40];
    for (off, v) in [
        (0x00, id),
        (0x04, 0x123),
        (0x08, chunks * chunk),
        (0x0c, chunk),
        (0x10, 0),
        (0x14, deferred * chunk + 0x10),
        (0x18, table.iter().sum()),
    ] {
        raw[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    for t in &table {
        raw.extend_from_slice(&t.to_le_bytes());
    }
    raw.extend_from_slice(&payload);
    raw.resize(raw.len().next_multiple_of(16), 0);
    let md5 = Md5::digest(&raw);
    raw.extend_from_slice(&md5);
    Image::parse(&raw, 0).expect("synthetic image must be valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(name: &str) -> Option<Vec<u8>> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(name),
        )
        .ok()
    }

    // Tests named exe_* need CRKD's updaters next to the workspace and skip
    // themselves without them; CI filters them out by name.

    #[test]
    fn exe_parses_console_updaters() {
        for (exe, ps_chips) in [
            ("crkd-guitar-ps-updater-v2.4.0.exe", 3),
            ("crkd-guitar-xbox-updater-v3.2.exe", 2),
        ] {
            let Some(data) = load(exe) else {
                eprintln!("skipping: {exe} not present");
                continue;
            };
            assert!(HjzPackage::is_hjz(&data));
            let pkg = HjzPackage::from_exe(&data).unwrap();
            assert_eq!(pkg.images.len(), 11, "{exe}");
            assert_eq!(pkg.variants.len(), 8);
            let xb = pkg.variant("xbox_black").unwrap();
            assert_eq!(
                xb.chips,
                [
                    Chip {
                        vid: 0x2f24,
                        pid: 1,
                        id: 0x3b0
                    },
                    Chip {
                        vid: 0x0351,
                        pid: 1,
                        id: 0x377
                    },
                    Chip {
                        vid: 0x0351,
                        pid: 1,
                        id: 0x064
                    },
                ]
            );
            assert_eq!(pkg.variant("ps_black").unwrap().chips.len(), ps_chips);
            assert!(pkg.variant("ps_dongle_black").unwrap().is_dongle());
            let blue = pkg.image(0x376).unwrap();
            assert_eq!(
                (blue.total(), blue.chunk_count(), blue.deferred_chunk()),
                (0x1b000, 108, 3)
            );
            // An image with padding before its MD5.
            let psb = pkg.image(0x378).unwrap();
            assert_eq!(psb.chunk(0).len(), 0x400);
            assert_ne!(psb.chunk(0), &[0u8; 0x400][..]);
        }
    }

    #[test]
    fn synthetic_image_layout() {
        // 9 chunks: the table ends off a 16-byte boundary, so there is
        // padding before the MD5, as in most real images.
        let img = synthetic_image(0x378, 9, 3);
        assert_eq!((img.chunk_count(), img.deferred_chunk()), (9, 3));
        assert_eq!(
            img.raw.len(),
            (0x40 + 4 * 9 + 9 * 0x400usize).next_multiple_of(16) + 16
        );
        assert_eq!(img.chunk(0)[0], img.raw[0x40 + 4 * 9]);
        let sum: u32 = img.chunk(5).iter().map(|&b| b as u32).sum();
        assert_eq!(img.checksum(5), sum);
    }

    #[test]
    fn finds_images_among_other_data() {
        let a = synthetic_image(0x3b0, 9, 3);
        let b = synthetic_image(0x377, 4, 0);
        let mut data = vec![0x55u8; 1000];
        data.extend_from_slice(&a.raw);
        data.extend_from_slice(&[0xaa; 12]);
        data.extend_from_slice(&b.raw);
        data.extend_from_slice(&[0x11; 300]);
        let found = find_images(&data);
        assert_eq!(
            found.iter().map(|i| i.id()).collect::<Vec<_>>(),
            [0x3b0, 0x377]
        );
        assert_eq!(found[0].file_offset, 1000);
    }

    #[test]
    fn rejects_corrupt_image() {
        let mut raw = synthetic_image(0x376, 9, 3).raw;
        let last = raw.len() - 17;
        raw[last] ^= 1;
        assert!(Image::parse(&raw, 0).is_none());
    }
}

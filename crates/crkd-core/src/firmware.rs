//! Extraction of firmware (UFW containers) and the JieLi RAM loader from an
//! official CRKD guitar updater executable, plus preparation of the flash image
//! exactly as the vendor upgrade DLL does it.

use crate::jl::{self, crc16, cstr, enc, enc_copy, u16le, u32le};
use anyhow::{Context, Result, bail, ensure};

// ---------------------------------------------------------------------------
// UFW container
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct UfwEntry {
    pub kind: u8,
    pub name: String,
    pub crc: u16,
    pub offset: u32,
    /// Decrypted entry payload.
    pub data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Ufw {
    /// Offset of the container inside the source file.
    pub file_offset: usize,
    pub chip: String,
    pub raw: Vec<u8>,
    pub entries: Vec<UfwEntry>,
}

/// Values recovered from `blimit.bin`, patched into the image trailer.
#[derive(Clone, Copy, Debug, Default)]
pub struct Blimit {
    pub cfbc: u32,
    pub cfb4: u16,
}

impl Ufw {
    pub fn parse(raw: &[u8], file_offset: usize) -> Result<Ufw> {
        ensure!(raw.len() >= 64, "UFW too short");
        let h = enc_copy(&raw[..64], 0xffff, 0);
        ensure!(crc16(&h[2..64]) == u16le(&h, 0), "UFW header CRC mismatch");
        let total = u32le(&h, 4) as usize;
        let count = u16le(&h, 8) as usize;
        ensure!(total <= raw.len(), "UFW truncated");
        let table_end = 64 + count * 80;
        ensure!(table_end <= raw.len(), "UFW entry table truncated");
        ensure!(
            crc16(&raw[64..table_end]) == u16le(&h, 2),
            "UFW entry table CRC mismatch"
        );
        let chip = cstr(&h[0x10..0x20]);

        // Raw (still encrypted) entry headers.
        let mut hdrs = Vec::new();
        for i in 0..count {
            let e = enc_copy(&raw[64 + i * 80..64 + i * 80 + 80], 0xffff, 0);
            hdrs.push(e);
        }
        let tail_key = hdrs.iter().find(|e| e[0] == 0xff).map(|e| {
            let off = u32le(e, 8) as usize;
            tail_key(&raw[off..off + 32])
        });

        let mut entries = Vec::new();
        for e in &hdrs {
            let kind = e[0];
            let crc = u16le(e, 4);
            let off = u32le(e, 8);
            let size = u32le(e, 0xc) as usize;
            let enc_start = u32le(e, 0x14) as usize;
            let enc_len = u32le(e, 0x18) as usize;
            let name = cstr(&e[0x40..0x50]);
            let o = off as usize;
            ensure!(o + size <= raw.len(), "UFW entry {name} out of range");
            let mut data = raw[o..o + size].to_vec();
            if enc_len != 0 {
                let key = tail_key.context("encrypted UFW entry but no tail.bin")?;
                // The range covers the padded size; clamp to the real payload.
                ensure!(enc_start <= data.len(), "bad encryption range in {name}");
                let end = (enc_start + enc_len).min(data.len());
                jl::enc_blocks(&mut data[enc_start..end], key, off);
            }
            ensure!(crc16(&data) == crc, "CRC mismatch in UFW entry {name}");
            entries.push(UfwEntry {
                kind,
                name,
                crc,
                offset: off,
                data,
            });
        }
        Ok(Ufw {
            file_offset,
            chip,
            raw: raw[..total].to_vec(),
            entries,
        })
    }

    pub fn entry(&self, kind: u8) -> Option<&UfwEntry> {
        self.entries.iter().find(|e| e.kind == kind)
    }

    /// Chip family code the DLL compares against the device (br23 = 2).
    pub fn chip_type(&self) -> Option<u8> {
        self.flash_images().first().map(|i| i.header[0xc])
    }

    pub fn tail(&self) -> Result<&[u8]> {
        let t = self.entry(0xff).context("UFW has no tail.bin")?;
        ensure!(t.data.len() >= 0x28, "tail.bin too short");
        ensure!(
            t.data[0x22..0x28] == [0x13, 0x92, 0x65, 0x36, 0x73, 0x42],
            "tail.bin magic mismatch"
        );
        ensure!(
            crc16(&t.data[..32]) == u16le(&t.data, 0x20),
            "tail.bin CRC mismatch"
        );
        Ok(&t.data[..32])
    }

    /// Auth blob sent with command FC85: the CRC16 (LE) of the first 32
    /// tail bytes, followed by those bytes. The CRC comes first (confirmed
    /// against a USB capture of the official updater).
    pub fn auth_blob(&self) -> Result<Vec<u8>> {
        let t = self.tail()?;
        let mut v = crc16(t).to_le_bytes().to_vec();
        v.extend_from_slice(t);
        Ok(v)
    }

    pub fn blimit(&self) -> Result<Option<Blimit>> {
        let Some(e) = self.entry(0xa1) else {
            return Ok(None);
        };
        ensure!(e.data.len() == 0x90, "blimit.bin has unexpected size");
        let key = u16le(&e.data, 0xe);
        let mut d = e.data.clone();
        enc(&mut d, key, 0);
        d[0xe..0x10].copy_from_slice(&e.data[0xe..0x10]);
        ensure!(&d[..8] == b"JLDGAUTH", "blimit.bin magic mismatch");
        ensure!(
            crc16(&d[0xc..0x90]) == u16le(&d, 0xa),
            "blimit.bin CRC mismatch"
        );
        if d[0x1e] & 4 == 0 {
            return Ok(None);
        }
        Ok(Some(Blimit {
            cfbc: u32le(&d, 0x18),
            cfb4: u16le(&d, 0x1c),
        }))
    }

    /// All flash images (flash.bin, flash2..4.bin).
    pub fn flash_images(&self) -> Vec<FlashImage> {
        self.entries
            .iter()
            .filter(|e| matches!(e.kind, 0x00 | 0x20 | 0x21 | 0x22))
            .filter_map(|e| FlashImage::parse(&e.name, &e.data).ok())
            .collect()
    }

    /// Product ID string the firmware is built for (e.g. "P26_14F5_001H").
    pub fn product_id(&self) -> String {
        self.flash_images()
            .first()
            .map(|i| i.pid.clone())
            .unwrap_or_default()
    }

    pub fn version_string(&self) -> Option<String> {
        self.entry(0xfb).map(|e| cstr(&e.data))
    }
}

/// Key used for encrypted UFW entries, derived from tail.bin (DLL 0x180003030).
pub fn tail_key(t: &[u8]) -> u16 {
    let s = t[..16].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    let th = if s <= 0x10 {
        0x55
    } else if s >= 0xe0 {
        0xaa
    } else {
        s
    };
    (0..16)
        .filter(|&i| (t[15 - i] ^ t[16 + i]) < th)
        .fold(0u16, |k, i| k | (1 << i))
}

/// Find all UFW containers in a blob (e.g. the updater .exe).
pub fn find_ufws(data: &[u8]) -> Vec<Ufw> {
    let mut ks = [0u8; 64];
    enc(&mut ks, 0xffff, 0);
    let mut out = Vec::new();
    let mut off = 0;
    while off + 64 <= data.len() {
        let h = |i: usize| data[off + i] ^ ks[i];
        let count = h(8) as usize | (h(9) as usize) << 8;
        let ver = h(0xa) as u16 | (h(0xb) as u16) << 8;
        let total = u32::from_le_bytes([h(4), h(5), h(6), h(7)]) as usize;
        if (1..=64).contains(&count)
            && ver <= 4
            && total >= 64 + count * 80
            && off + total <= data.len()
        {
            let hdr: [u8; 64] = std::array::from_fn(h);
            if crc16(&hdr[2..]) == u16le(&hdr, 0)
                && let Ok(u) = Ufw::parse(&data[off..off + total], off)
            {
                off += total;
                out.push(u);
                continue;
            }
        }
        off += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Flash image (the "flash.bin" written to SPI flash)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FlashImage {
    pub name: String,
    pub data: Vec<u8>,
    /// Decrypted 32-byte header.
    pub header: Vec<u8>,
    pub pid: String,
    pub vid: String,
}

impl FlashImage {
    pub fn parse(name: &str, data: &[u8]) -> Result<FlashImage> {
        ensure!(data.len() >= 0x200, "flash image too small");
        let header = enc_copy(&data[..32], 0xffff, 0);
        ensure!(
            crc16(&header[2..32]) == u16le(&header, 0),
            "flash header CRC mismatch"
        );
        Ok(FlashImage {
            name: name.to_string(),
            data: data.to_vec(),
            pid: cstr(&data[0x10..0x20]),
            vid: cstr(&data[0x4..0x8]),
            header,
        })
    }

    /// 0x10 = normal image, 0x01 = alternate layout (dongle flash2..4).
    pub fn mode(&self) -> u8 {
        self.header[0xd]
    }

    /// Flash space the image declares it needs.
    pub fn declared_size(&self) -> u32 {
        u32le(&self.header, 8)
    }

    /// The 32-byte file entries following the header.
    fn file_entries(&self) -> Vec<(String, u32, u32)> {
        let mut v = Vec::new();
        let mut off = 0x20;
        while off + 32 <= self.data.len() && v.len() < 32 {
            let e = enc_copy(&self.data[off..off + 32], 0xffff, 0);
            if crc16(&e[2..32]) != u16le(&e, 0) {
                break;
            }
            v.push((cstr(&e[0x10..0x20]), u32le(&e, 4), u32le(&e, 8)));
            off += 32;
        }
        v
    }

    /// Raw isd_config region, appended to the RAM loader before upload.
    pub fn isd_config_raw(&self) -> Result<Vec<u8>> {
        let (_, off, size) = self
            .file_entries()
            .into_iter()
            .find(|(n, _, _)| n == "isd_config.ini")
            .context("flash image has no isd_config.ini")?;
        let (o, s) = (off as usize, size as usize);
        ensure!(o + s <= self.data.len(), "isd_config.ini out of range");
        Ok(self.data[o..o + s].to_vec())
    }

    /// Build the byte stream that is written to flash, as the DLL does:
    /// patch the 16-byte trailer, then duplicate the application into the
    /// second app slot (dual-bank layout).
    pub fn prepare(&self, blimit: Option<Blimit>) -> Result<Vec<u8>> {
        let mut img = self.data.clone();
        ensure!(img.len() >= 16, "image too small");
        if self.header[2] >= 0x10 {
            let b = blimit.unwrap_or_default();
            let mut t = [0xffu8; 16];
            t[..4].copy_from_slice(b"dll\0");
            t[4..6].copy_from_slice(b"15");
            t[6] = 0; // second JL_upgradeDevice argument (always 0 in the CRKD app)
            t[8..12].copy_from_slice(&b.cfbc.to_le_bytes());
            t[12..14].copy_from_slice(&b.cfb4.to_le_bytes());
            let n = img.len();
            img[n - 16..].copy_from_slice(&t);
        }
        // Dual-app transform (DLL 0x180011730).
        let ents = self.file_entries();
        let head1 = ents
            .iter()
            .find(|e| e.0 == "app_dir_head")
            .map(|e| e.1.wrapping_sub(0x20));
        let head2 = ents
            .iter()
            .find(|e| e.0 == "app_dir_head2")
            .map(|e| e.1.wrapping_sub(0x20));
        if let (Some(h1), Some(h2)) = (head1, head2) {
            let (h1, h2) = (h1 as usize, h2 as usize);
            if h1 != 0 && h1 < img.len() && img.len() <= h2 {
                let app = img[h1..].to_vec();
                img.resize(h2, 0xff);
                img.extend_from_slice(&app);
            }
        }
        ensure!(
            img.len().is_multiple_of(256),
            "prepared image is not a multiple of 256 bytes"
        );
        Ok(img)
    }
}

// ---------------------------------------------------------------------------
// Embedded upgrade DLL and RAM loaders
// ---------------------------------------------------------------------------

pub(crate) struct Pe<'a> {
    data: &'a [u8],
    /// Preferred load address (ImageBase).
    pub(crate) image_base: u64,
    /// (virtual address, virtual size, raw pointer, raw size)
    sections: Vec<(u32, u32, u32, u32)>,
    res_rva: u32,
}

impl<'a> Pe<'a> {
    pub(crate) fn parse(data: &'a [u8]) -> Option<(Pe<'a>, usize)> {
        if data.len() < 0x40 || &data[..2] != b"MZ" {
            return None;
        }
        let pe = u32le(data, 0x3c) as usize;
        if pe + 24 > data.len() || &data[pe..pe + 4] != b"PE\0\0" {
            return None;
        }
        let nsec = u16le(data, pe + 6) as usize;
        let opt_size = u16le(data, pe + 20) as usize;
        let opt = pe + 24;
        if opt + opt_size > data.len() || opt_size < 2 {
            return None;
        }
        let (dd, image_base) = match u16le(data, opt) {
            0x20b => (
                opt + 112,
                u32le(data, opt + 24) as u64 | (u32le(data, opt + 28) as u64) << 32,
            ),
            0x10b => (opt + 96, u32le(data, opt + 28) as u64),
            _ => return None,
        };
        let res_rva = u32le(data, dd + 2 * 8);
        let sec = opt + opt_size;
        let mut sections = Vec::new();
        let mut end = 0usize;
        for i in 0..nsec {
            let s = sec + i * 40;
            if s + 40 > data.len() {
                return None;
            }
            let (vsz, va, rsz, rptr) = (
                u32le(data, s + 8),
                u32le(data, s + 12),
                u32le(data, s + 16),
                u32le(data, s + 20),
            );
            end = end.max((rptr + rsz) as usize);
            sections.push((va, vsz, rptr, rsz));
        }
        if end > data.len() {
            return None;
        }
        Some((
            Pe {
                data: &data[..end],
                image_base,
                sections,
                res_rva,
            },
            end,
        ))
    }

    /// File offset of a virtual address (ImageBase + RVA), for 32-bit images.
    pub(crate) fn va_to_offset(&self, va: u32) -> Option<usize> {
        self.rva(va.checked_sub(self.image_base as u32)?)
    }

    /// Virtual address of a file offset, for 32-bit images.
    pub(crate) fn offset_to_va(&self, off: usize) -> Option<u32> {
        let off = u32::try_from(off).ok()?;
        self.sections.iter().find_map(|&(va, _, rp, rs)| {
            (off >= rp && off < rp + rs).then(|| self.image_base as u32 + va + (off - rp))
        })
    }

    fn rva(&self, rva: u32) -> Option<usize> {
        self.sections.iter().find_map(|&(va, vsz, rp, rs)| {
            (rva >= va && rva < va + vsz.max(rs)).then(|| (rva - va + rp) as usize)
        })
    }

    fn res_name(&self, base: usize, name: u32) -> Option<String> {
        if name & 0x8000_0000 == 0 {
            return None;
        }
        let o = base + (name & 0x7fff_ffff) as usize;
        let n = u16le(self.data, o) as usize;
        let w: Vec<u16> = (0..n).map(|i| u16le(self.data, o + 2 + 2 * i)).collect();
        Some(String::from_utf16_lossy(&w))
    }

    fn res_entries(&self, dir: usize) -> Vec<(u32, u32)> {
        if dir + 16 > self.data.len() {
            return Vec::new();
        }
        let n = u16le(self.data, dir + 12) as usize + u16le(self.data, dir + 14) as usize;
        (0..n)
            .take_while(|i| dir + 24 + 8 * i <= self.data.len())
            .map(|i| {
                (
                    u32le(self.data, dir + 16 + 8 * i),
                    u32le(self.data, dir + 20 + 8 * i),
                )
            })
            .collect()
    }

    /// All resources of a named type: (id, bytes).
    fn resources(&self, type_name: &str) -> Vec<(u32, Vec<u8>)> {
        let mut out = Vec::new();
        let Some(base) = self.rva(self.res_rva) else {
            return out;
        };
        for (name, off) in self.res_entries(base) {
            if self.res_name(base, name).as_deref() != Some(type_name) || off & 0x8000_0000 == 0 {
                continue;
            }
            let d1 = base + (off & 0x7fff_ffff) as usize;
            for (id, off2) in self.res_entries(d1) {
                let mut leaf = off2;
                // Descend through the language level.
                while leaf & 0x8000_0000 != 0 {
                    let d = base + (leaf & 0x7fff_ffff) as usize;
                    match self.res_entries(d).first() {
                        Some(&(_, o)) => leaf = o,
                        None => break,
                    }
                }
                let de = base + leaf as usize;
                let (rva, size) = (u32le(self.data, de), u32le(self.data, de + 4) as usize);
                if let Some(o) = self.rva(rva)
                    && o + size <= self.data.len()
                {
                    out.push((id & 0x7fff_ffff, self.data[o..o + size].to_vec()));
                }
            }
        }
        out
    }
}

/// A decoded JieLi RAM loader (uploaded via FB06, started via FB08).
#[derive(Clone, Debug)]
pub struct Loader {
    pub resource_id: u32,
    pub data: Vec<u8>,
}

/// Decode a "LOADER" resource: de-obfuscate, then unpack the JLFV container.
fn decode_loader(id: u32, res: &[u8]) -> Option<Loader> {
    let mut d = res.to_vec();
    jl::str_dec(&mut d);
    if d.len() < 32 {
        return None;
    }
    let h = enc_copy(&d[..32], 0xffff, 0);
    if crc16(&h[6..32]) != u16le(&h, 4) || !(&h[..4] == b"JLFV" || h[..4] == [0; 4]) {
        return None;
    }
    let count = u32le(&h, 0xc) as usize;
    for i in 0..count.min(16) {
        let o = 32 + i * 32;
        if o + 32 > d.len() {
            break;
        }
        let e = enc_copy(&d[o..o + 32], 0xffff, 0);
        let (off, size) = (u32le(&e, 4) as usize, u32le(&e, 8) as usize);
        if e[0] == 1 && off + size <= d.len() && crc16(&d[off..off + size]) == u16le(&e, 2) {
            return Some(Loader {
                resource_id: id,
                data: d[off..off + size].to_vec(),
            });
        }
    }
    None
}

/// Loader resource and load address per chip, as used by the DLL.
pub fn loader_for_chip(chip: &str) -> Option<(u32, u32)> {
    match chip {
        "br23" => Some((104, 0x12000)),
        _ => None,
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Everything recovered from an updater executable.
pub struct Package {
    pub ufws: Vec<Ufw>,
    pub loaders: Vec<Loader>,
    /// Lists of device product IDs found in the updater: for each product,
    /// the IDs the official app accepts its firmware for.
    pub pid_lists: Vec<Vec<String>>,
}

/// Length of a product ID such as `P26_14F5_001H` or `JTA_5DL09_001D` at
/// the start of `b`, if there is one.
fn product_id_len(b: &[u8]) -> Option<usize> {
    let up = |c: &u8| c.is_ascii_uppercase();
    let alnum = |c: &u8| c.is_ascii_uppercase() || c.is_ascii_digit();
    if !(b.len() >= 13 && up(&b[0]) && alnum(&b[1]) && alnum(&b[2]) && b[3] == b'_') {
        return None;
    }
    let mid = b[4..].iter().take(6).take_while(|c| alnum(c)).count();
    if !(4..=5).contains(&mid) {
        return None;
    }
    let t = &b[4 + mid..];
    (t.len() >= 5 && t[0] == b'_' && t[1..4].iter().all(u8::is_ascii_digit) && up(&t[4]))
        .then_some(4 + mid + 5)
}

/// Find the lists of accepted product IDs in an updater executable. The app
/// stores each list as IDs packed back to back; a run of two or more is
/// taken as one list.
pub fn find_pid_lists(data: &[u8]) -> Vec<Vec<String>> {
    let mut lists = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let mut run = Vec::new();
        let mut j = i;
        while let Some(n) = product_id_len(&data[j..]) {
            run.push(String::from_utf8_lossy(&data[j..j + n]).into_owned());
            j += n;
        }
        if run.len() >= 2 {
            lists.push(run);
        }
        i = j.max(i + 1);
    }
    lists
}

impl Package {
    pub fn from_exe(data: &[u8]) -> Result<Package> {
        let ufws = find_ufws(data);
        if ufws.is_empty() {
            if contains(data, b"HJZAppDLL") {
                bail!(
                    "this is a CRKD guitar updater for the PlayStation or Xbox model. These use a \
                     different, HID-based update method, which only the command-line tool supports, \
                     experimentally and untested (see crkd-updater --help)"
                );
            }
            bail!("no JieLi UFW firmware found in the file; is it a CRKD Multi-platform updater?");
        }
        // Locate embedded PE images carrying LOADER resources (the vendor DLL).
        let mut loaders = Vec::new();
        let mut pos = 1; // skip the outer exe itself
        while let Some(p) = find(&data[pos..], b"MZ") {
            let start = pos + p;
            if let Some((pe, _len)) = Pe::parse(&data[start..]) {
                for (id, res) in pe.resources("LOADER") {
                    if let Some(l) = decode_loader(id, &res) {
                        loaders.push(l);
                    }
                }
                if !loaders.is_empty() {
                    break;
                }
            }
            pos = start + 2;
        }
        if loaders.is_empty() {
            bail!("could not find the embedded JieLi upgrade DLL / loaders");
        }
        Ok(Package {
            ufws,
            loaders,
            pid_lists: find_pid_lists(data),
        })
    }

    pub fn loader(&self, id: u32) -> Option<&Loader> {
        self.loaders.iter().find(|l| l.resource_id == id)
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The FC85 payload the official updater sent in a USB capture.
    #[test]
    fn exe_auth_blob_matches_official_updater() {
        let exe = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crkd-guitar-multi-updater-v3.3.exe");
        let Ok(data) = std::fs::read(&exe) else {
            eprintln!("skipping: {} not present", exe.display());
            return;
        };
        let pkg = Package::from_exe(&data).unwrap();
        let guitar = pkg
            .ufws
            .iter()
            .find(|u| u.product_id() == "P26_14F5_001H")
            .unwrap();
        let expected = "5f27203413d65997fa2e6f41768928f01eb81c4bb54a24a58a865af9945757a32e98";
        let got: String = guitar
            .auth_blob()
            .unwrap()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        assert_eq!(got, expected);
    }
}

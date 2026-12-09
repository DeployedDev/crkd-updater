//! HID update protocol of the CRKD PlayStation and Xbox guitars, as
//! implemented by the vendor library in CRKD's console updaters.
//!
//! **Untested on hardware.** This follows a reading of the vendor library's
//! code (HJZApp.dll); nobody has run it against a real device.
//!
//! Every message is a 64-byte report. Commands start with
//! `a5 cc 5a ~cc`; after each command the host waits 1 ms and reads one
//! reply. A chip is written chunk by chunk (0x400 bytes, as 16 raw data
//! reports) with the device checking each chunk against the image's
//! checksum table. One chunk (the one holding the vector table) is written
//! last. A device with several chips re-enumerates between them.

use crate::hidraw::{self, HidDevice, HidInfo, REPORT_LEN};
use crate::hjz::{Chip, HjzPackage, Image, Variant};
use anyhow::{Context, Result, bail, ensure};
use std::time::{Duration, Instant};

pub type Report = [u8; REPORT_LEN];

/// Something that exchanges 64-byte reports with a device.
pub trait Link {
    fn send(&mut self, r: &Report) -> Result<()>;
    fn recv(&mut self) -> Result<Report>;
}

impl Link for HidDevice {
    fn send(&mut self, r: &Report) -> Result<()> {
        self.write(r)
    }
    fn recv(&mut self) -> Result<Report> {
        self.read()
    }
}

const QUERY_ID: u8 = 0xe1;
const BEGIN_CHUNK: u8 = 0xe2;
const CHUNK_ADDR: u8 = 0xe3;
const COMMIT: u8 = 0xe4;
const VERIFY: u8 = 0xe5;
const FINISH: u8 = 0xe6;

fn cmd(c: u8) -> Report {
    let mut r = [0u8; REPORT_LEN];
    r[..4].copy_from_slice(&[0xa5, c, 0x5a, !c]);
    r
}

fn put32(r: &mut Report, at: usize, v: u32) {
    r[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn get32(r: &Report, at: usize) -> u32 {
    u32::from_le_bytes(r[at..at + 4].try_into().unwrap())
}

fn pause() {
    std::thread::sleep(Duration::from_millis(1));
}

/// Send a command, wait 1 ms, read the reply.
fn xfer(link: &mut dyn Link, r: &Report) -> Result<Report> {
    link.send(r)?;
    pause();
    link.recv()
}

/// Download protocol, chosen from the version the device reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    V1_0,
    V1_1,
    V2_0,
}

impl Protocol {
    pub fn from_version(v: u16) -> Protocol {
        match v {
            0x0235 => Protocol::V2_0,
            0x0101 => Protocol::V1_1,
            _ => Protocol::V1_0,
        }
    }
}

/// The device's answer to the ID query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceId {
    /// Chip id; matches the id of the image the chip takes.
    pub id: u16,
    /// Three further words of unknown meaning (probably versions).
    pub extra: [u16; 3],
    pub version: u16,
}

impl DeviceId {
    pub fn protocol(&self) -> Protocol {
        Protocol::from_version(self.version)
    }
}

/// Ask a device which chip it is. Read-only.
pub fn query_id(link: &mut dyn Link) -> Result<DeviceId> {
    let r = xfer(link, &cmd(QUERY_ID)).context("ID query failed")?;
    let be = |i: usize| u16::from_be_bytes([r[i], r[i + 1]]);
    Ok(DeviceId {
        id: be(4),
        extra: [be(6), be(8), be(10)],
        version: be(12),
    })
}

/// Write one chip's image. `progress` gets (chunks done, chunk count).
pub fn download(
    link: &mut dyn Link,
    img: &Image,
    is_last: bool,
    progress: &mut dyn FnMut(u32, u32),
) -> Result<()> {
    let dev = query_id(link)?;
    ensure!(
        dev.id as u32 == img.id(),
        "device reports chip {:#x}, but the image is for chip {:#x}",
        dev.id,
        img.id()
    );
    let proto = dev.protocol();
    let n = img.chunk_count();
    let m = img.deferred_chunk();
    ensure!(m < n, "image's deferred chunk {m} is out of range");
    progress(0, n);

    let send_data = |link: &mut dyn Link, idx: u32| -> Result<()> {
        for part in img.chunk(idx).chunks(REPORT_LEN) {
            let mut r = [0u8; REPORT_LEN];
            r.copy_from_slice(part);
            link.send(&r)
                .with_context(|| format!("writing data of chunk {idx}"))?;
        }
        Ok(())
    };
    let addr_cmd = |idx: u32| {
        let mut r = cmd(CHUNK_ADDR);
        put32(&mut r, 4, img.address(idx));
        match proto {
            Protocol::V2_0 => put32(&mut r, 8, img.checksum(idx)),
            Protocol::V1_1 => {
                r[8] = idx as u8;
                r[9..11].copy_from_slice(&(img.chunk_size() as u16).to_le_bytes());
            }
            Protocol::V1_0 => put32(&mut r, 8, idx),
        }
        r
    };

    // Protocol 1.x first stages the deferred chunk without committing it.
    if proto != Protocol::V2_0 {
        xfer(link, &addr_cmd(m)).context("staging the last chunk")?;
        send_data(link, m)?;
    }

    let mut done = 0;
    for i in 0..=n {
        if i == m {
            continue;
        }
        let idx = if i == n { m } else { i };
        if proto == Protocol::V2_0 {
            let mut r = cmd(BEGIN_CHUNK);
            r[4] = 0xab;
            xfer(link, &r).with_context(|| format!("starting chunk {idx}"))?;
            send_data(link, idx)?;
            xfer(link, &addr_cmd(idx)).with_context(|| format!("addressing chunk {idx}"))?;
        } else {
            xfer(link, &addr_cmd(idx)).with_context(|| format!("addressing chunk {idx}"))?;
            send_data(link, idx)?;
        }
        xfer(link, &cmd(COMMIT)).with_context(|| format!("committing chunk {idx}"))?;
        let mut v = cmd(VERIFY);
        put32(&mut v, 4, img.address(idx));
        if proto == Protocol::V1_1 {
            put32(&mut v, 8, img.chunk_size());
        } else {
            v[8] = 1;
        }
        let reply = xfer(link, &v).with_context(|| format!("verifying chunk {idx}"))?;
        let got = get32(&reply, 4);
        ensure!(
            got == img.checksum(idx),
            "checksum mismatch on chunk {idx}: device {got:#x}, expected {:#x}",
            img.checksum(idx)
        );
        if i < n {
            done += 1;
            progress(done, n);
        }
    }
    progress(n, n);
    finish(link, proto, is_last);
    Ok(())
}

/// Tell the chip it is done. The vendor library treats every outcome here
/// as success (the device may already be restarting), and so do we.
fn finish(link: &mut dyn Link, proto: Protocol, is_last: bool) {
    if query_id(link).is_err() {
        return;
    }
    let mut r = cmd(FINISH);
    r[4] = match proto {
        Protocol::V2_0 => 0x12,
        _ if is_last => 0x12,
        _ => 0x11,
    };
    let Ok(reply) = xfer(link, &r) else { return };
    if proto == Protocol::V2_0
        && !is_last
        && get32(&reply, 4) != 0xfae1_051e
        && &reply[8..20] == b"ALLUpdateOK."
    {
        let _ = xfer(link, &r);
    }
}

// ---------------------------------------------------------------------------
// Finding devices and running a whole update
// ---------------------------------------------------------------------------

/// A device in update mode that answered the ID query.
#[derive(Debug, Clone)]
pub struct Found {
    pub info: HidInfo,
    pub id: DeviceId,
}

/// All (vid, pid) pairs any chip of the package uses in update mode.
fn usb_ids(pkg: &HjzPackage) -> Vec<(u16, u16)> {
    let mut v: Vec<_> = pkg
        .variants
        .iter()
        .flat_map(|v| &v.chips)
        .map(|c| (c.vid, c.pid))
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Look for devices in update mode and ask each which chip it is. Only
/// devices with a USB ID from the updater's chip table and a 64-byte
/// output report are queried. Errors from individual devices are returned
/// alongside.
pub fn scan(pkg: &HjzPackage) -> (Vec<Found>, Vec<(HidInfo, anyhow::Error)>) {
    let ids = usb_ids(pkg);
    let mut found = Vec::new();
    let mut errors = Vec::new();
    for info in hidraw::list() {
        if !ids.contains(&(info.vid, info.pid)) {
            continue;
        }
        let r = HidDevice::open(&info).and_then(|mut d| {
            d.timeout = Duration::from_secs(1);
            query_id(&mut d)
        });
        match r {
            Ok(id) if pkg.image(id.id).is_some() => found.push(Found { info, id }),
            Ok(id) => errors.push((
                info,
                anyhow::anyhow!("answered with unknown chip id {:#x}", id.id),
            )),
            Err(e) => errors.push((info, e)),
        }
    }
    (found, errors)
}

/// What a found device is and where its update starts.
#[derive(Debug, Clone)]
pub struct Plan {
    /// The variant the device belongs to. If the device is part-way
    /// through an update and several variants share the remaining chips,
    /// this is the first of them; the remaining steps are identical.
    pub variant: Variant,
    /// All variants consistent with the device.
    pub candidates: Vec<String>,
    /// Index of the device's chip in `variant.chips`.
    pub start: usize,
}

impl Plan {
    pub fn chips(&self) -> &[Chip] {
        &self.variant.chips[self.start..]
    }
    /// True if the device answered with the variant's first chip, i.e. it
    /// is at the start of an update (not resuming one).
    pub fn is_fresh(&self) -> bool {
        self.start == 0
    }
}

/// Work out which variant a found device belongs to.
pub fn plan(pkg: &HjzPackage, f: &Found) -> Result<Plan> {
    let mut cands: Vec<(&Variant, usize)> = pkg
        .variants
        .iter()
        .filter_map(|v| {
            v.chips
                .iter()
                .position(|c| c.id == f.id.id && (c.vid, c.pid) == (f.info.vid, f.info.pid))
                .map(|i| (v, i))
        })
        .collect();
    let Some(&(first, start)) = cands.first() else {
        bail!(
            "chip {:#x} at {:04x}:{:04x} is not in any variant of this updater",
            f.id.id,
            f.info.vid,
            f.info.pid
        );
    };
    let rest = &first.chips[start..];
    ensure!(
        cands.iter().all(|(v, s)| &v.chips[*s..] == rest),
        "chip {:#x} belongs to several variants ({}) with different remaining steps; \
         cannot tell which device this is",
        f.id.id,
        cands
            .iter()
            .map(|(v, _)| v.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let candidates = cands.drain(..).map(|(v, _)| v.name.clone()).collect();
    Ok(Plan {
        variant: first.clone(),
        candidates,
        start,
    })
}

/// Wait for the device of `chip` to appear (after the previous chip made
/// it re-enumerate) and answer with the right id.
fn wait_for_chip(chip: &Chip, timeout: Duration) -> Result<HidDevice> {
    let t0 = Instant::now();
    loop {
        for info in hidraw::list() {
            if (info.vid, info.pid) != (chip.vid, chip.pid) {
                continue;
            }
            if let Ok(mut d) = HidDevice::open(&info) {
                d.timeout = Duration::from_secs(1);
                if query_id(&mut d).is_ok_and(|id| id.id == chip.id) {
                    d.timeout = Duration::from_secs(5);
                    return Ok(d);
                }
            }
        }
        if t0.elapsed() > timeout {
            bail!(
                "chip {:#x} ({:04x}:{:04x}) did not appear within {:?}",
                chip.id,
                chip.vid,
                chip.pid,
                timeout
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Update every remaining chip of a planned device. `progress` gets
/// (chunks done, total chunks) over all chips; `log` gets status lines.
pub fn update(
    pkg: &HjzPackage,
    plan: &Plan,
    first: &Found,
    progress: &mut dyn FnMut(u32, u32),
    log: &mut dyn FnMut(&str),
) -> Result<()> {
    let chips = plan.chips();
    let images: Vec<&Image> = chips
        .iter()
        .map(|c| pkg.image(c.id).context("missing image"))
        .collect::<Result<_>>()?;
    for img in &images {
        ensure!(img.md5_ok(), "image {:#x} fails its MD5 check", img.id());
    }
    let total: u32 = images.iter().map(|i| i.chunk_count()).sum();
    let mut before = 0;
    let mut dev = Some(HidDevice::open(&first.info)?);
    for (k, (chip, img)) in chips.iter().zip(&images).enumerate() {
        let mut d = match dev.take() {
            Some(d) => d,
            None => {
                log(&format!(
                    "Waiting for chip {:#x} ({:04x}:{:04x})...",
                    chip.id, chip.vid, chip.pid
                ));
                wait_for_chip(chip, Duration::from_secs(30))?
            }
        };
        log(&format!(
            "Updating chip {} of {} (id {:#x}, {} chunks) on {}",
            plan.start + k + 1,
            plan.variant.chips.len(),
            chip.id,
            img.chunk_count(),
            d.info.dev.display()
        ));
        let is_last = k == chips.len() - 1;
        download(&mut d, img, is_last, &mut |done, _| {
            progress(before + done, total)
        })
        .with_context(|| format!("updating chip {:#x}", chip.id))?;
        before += img.chunk_count();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A fake device: records every report and answers like the protocol
    /// expects, with correct checksums.
    struct Fake {
        img: Image,
        version: u16,
        sent: Vec<Report>,
        replies: VecDeque<Report>,
        last_addr: u32,
    }

    impl Link for Fake {
        fn send(&mut self, r: &Report) -> Result<()> {
            self.sent.push(*r);
            if r[0] == 0xa5 && r[2] == 0x5a && r[3] == !r[1] {
                let mut a = [0u8; REPORT_LEN];
                a[..4].copy_from_slice(&r[..4]);
                match r[1] {
                    QUERY_ID => {
                        a[4..6].copy_from_slice(&(self.img.id() as u16).to_be_bytes());
                        a[12..14].copy_from_slice(&self.version.to_be_bytes());
                    }
                    VERIFY => {
                        self.last_addr = get32(r, 4);
                        let idx = (self.last_addr - self.img.base()) / self.img.chunk_size();
                        put32(&mut a, 4, self.img.checksum(idx));
                    }
                    _ => {}
                }
                self.replies.push_back(a);
            }
            Ok(())
        }
        fn recv(&mut self) -> Result<Report> {
            self.replies
                .pop_front()
                .context("read with no reply pending")
        }
    }

    fn image() -> Option<Image> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crkd-guitar-ps-updater-v2.4.0.exe");
        let data = std::fs::read(p).ok()?;
        let pkg = HjzPackage::from_exe(&data).ok()?;
        pkg.image(0x376).cloned()
    }

    fn commands(sent: &[Report]) -> Vec<(u8, u32)> {
        sent.iter()
            .filter(|r| r[0] == 0xa5 && r[2] == 0x5a && r[3] == !r[1])
            .map(|r| (r[1], get32(r, 4)))
            .collect()
    }

    #[test]
    fn v2_sequence() {
        let Some(img) = image() else { return };
        let (n, m) = (img.chunk_count(), img.deferred_chunk());
        let mut f = Fake {
            img: img.clone(),
            version: 0x0235,
            sent: vec![],
            replies: VecDeque::new(),
            last_addr: 0,
        };
        let mut calls = 0;
        download(&mut f, &img, true, &mut |_, _| calls += 1).unwrap();
        assert!(f.replies.is_empty(), "every reply was read");
        let c = commands(&f.sent);
        // ID query, then E2/E3/E4/E5 per chunk, then ID query + finish.
        assert_eq!(c[0].0, QUERY_ID);
        assert_eq!(c.len(), 1 + 4 * n as usize + 2);
        let verified: Vec<u32> = c
            .iter()
            .filter(|x| x.0 == VERIFY)
            .map(|x| (x.1 - img.base()) / 0x400)
            .collect();
        let mut expect: Vec<u32> = (0..n).filter(|&i| i != m).collect();
        expect.push(m);
        assert_eq!(verified, expect, "deferred chunk last");
        // 16 data reports per chunk, raw payload.
        assert_eq!(f.sent.len(), c.len() + 16 * n as usize);
        assert_eq!(&f.sent[2][..], &img.chunk(0)[..64]);
        let fin = f.sent.last().unwrap();
        assert_eq!((fin[1], fin[4]), (FINISH, 0x12));
        assert!(calls as u32 >= n);
    }

    #[test]
    fn v1_sequences() {
        let Some(img) = image() else { return };
        let n = img.chunk_count() as usize;
        for (version, last, fin) in [(0x0101, false, 0x11), (0x0100, true, 0x12)] {
            let mut f = Fake {
                img: img.clone(),
                version,
                sent: vec![],
                replies: VecDeque::new(),
                last_addr: 0,
            };
            download(&mut f, &img, last, &mut |_, _| {}).unwrap();
            let c = commands(&f.sent);
            // ID, staged E3 for the deferred chunk, then E3/E4/E5 per chunk,
            // then ID + finish.
            assert_eq!(c.len(), 1 + 1 + 3 * n + 2);
            assert_eq!(c[1], (CHUNK_ADDR, img.address(img.deferred_chunk())));
            assert_eq!(f.sent.len(), c.len() + 16 * (n + 1));
            assert_eq!(f.sent.last().unwrap()[4], fin);
            let e3 = f.sent.iter().find(|r| r[1] == CHUNK_ADDR).unwrap();
            if version == 0x0101 {
                assert_eq!(e3[8] as u32, img.deferred_chunk());
                assert_eq!(u16::from_le_bytes([e3[9], e3[10]]), 0x400);
            } else {
                assert_eq!(get32(e3, 8), img.deferred_chunk());
            }
        }
    }

    #[test]
    fn wrong_chip_is_refused() {
        let Some(img) = image() else { return };
        let mut other = img.raw.clone();
        other[0] ^= 1;
        let fake_img = Image {
            raw: other,
            file_offset: 0,
        };
        let mut f = Fake {
            img: fake_img,
            version: 0x0235,
            sent: vec![],
            replies: VecDeque::new(),
            last_addr: 0,
        };
        let e = download(&mut f, &img, true, &mut |_, _| {}).unwrap_err();
        assert!(format!("{e}").contains("image is for chip"));
        assert_eq!(f.sent.len(), 1, "nothing but the ID query was sent");
    }
}

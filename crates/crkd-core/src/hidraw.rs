//! Minimal Linux hidraw transport: discovery through sysfs, 64-byte
//! reports through read()/write() on /dev/hidrawN.

use anyhow::{Context, Result, bail, ensure};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Payload size of the reports the console updaters use.
pub const REPORT_LEN: usize = 64;

/// A hidraw node and the USB IDs of its device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HidInfo {
    pub dev: PathBuf,
    pub vid: u16,
    pub pid: u16,
}

/// All hidraw devices, with their vendor and product IDs.
pub fn list() -> Vec<HidInfo> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/sys/class/hidraw") else {
        return out;
    };
    for e in rd.flatten() {
        let Ok(uevent) = std::fs::read_to_string(e.path().join("device/uevent")) else {
            continue;
        };
        if let Some((vid, pid)) = parse_hid_id(&uevent) {
            out.push(HidInfo {
                dev: Path::new("/dev").join(e.file_name()),
                vid,
                pid,
            });
        }
    }
    out.sort_by(|a, b| a.dev.cmp(&b.dev));
    out
}

/// `HID_ID=0003:00003651:00000001` -> (0x3651, 0x0001).
fn parse_hid_id(uevent: &str) -> Option<(u16, u16)> {
    let id = uevent.lines().find_map(|l| l.strip_prefix("HID_ID="))?;
    let mut it = id.split(':').skip(1);
    let vid = u32::from_str_radix(it.next()?, 16).ok()?;
    let pid = u32::from_str_radix(it.next()?, 16).ok()?;
    Some((vid as u16, pid as u16))
}

/// Output and input report sizes (in bytes) per report ID, from a report
/// descriptor. Report ID 0 means the device does not number its reports.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReportLayout {
    /// (report id, bytes), in descriptor order.
    pub outputs: Vec<(u8, usize)>,
    pub inputs: Vec<(u8, usize)>,
}

impl ReportLayout {
    pub fn parse(desc: &[u8]) -> ReportLayout {
        #[derive(Clone, Copy, Default)]
        struct Globals {
            id: u8,
            size: u32,
            count: u32,
        }
        let mut g = Globals::default();
        let mut stack = Vec::new();
        let mut bits: Vec<(bool, u8, u32)> = Vec::new(); // (is_output, id, bits)
        let mut i = 0;
        while i < desc.len() {
            let prefix = desc[i];
            if prefix == 0xfe {
                // Long item: size in the next byte.
                let n = *desc.get(i + 1).unwrap_or(&0) as usize;
                i += 3 + n;
                continue;
            }
            let n = [0, 1, 2, 4][(prefix & 3) as usize];
            let mut v = 0u32;
            for k in 0..n {
                v |= (*desc.get(i + 1 + k).unwrap_or(&0) as u32) << (8 * k);
            }
            match prefix & 0xfc {
                0x84 => g.id = v as u8,
                0x74 => g.size = v,
                0x94 => g.count = v,
                0xa4 => stack.push(g),
                0xb4 => g = stack.pop().unwrap_or_default(),
                0x80 | 0x90 => {
                    let out = prefix & 0xfc == 0x90;
                    let add = g.size * g.count;
                    match bits.iter_mut().find(|(o, id, _)| *o == out && *id == g.id) {
                        Some(e) => e.2 += add,
                        None => bits.push((out, g.id, add)),
                    }
                }
                _ => {}
            }
            i += 1 + n;
        }
        let pick = |out: bool| {
            bits.iter()
                .filter(|(o, ..)| *o == out)
                .map(|&(_, id, b)| (id, b.div_ceil(8) as usize))
                .collect()
        };
        ReportLayout {
            outputs: pick(true),
            inputs: pick(false),
        }
    }
}

/// An open hidraw device exchanging 64-byte reports.
pub struct HidDevice {
    file: File,
    pub info: HidInfo,
    /// Report ID used for output reports (0 if reports are unnumbered).
    pub report_id: u8,
    numbered: bool,
    pub timeout: Duration,
}

impl HidDevice {
    /// Open a device and check that it has a 64-byte output report, as the
    /// console update protocol requires.
    pub fn open(info: &HidInfo) -> Result<HidDevice> {
        let sys = Path::new("/sys/class/hidraw")
            .join(info.dev.file_name().context("bad hidraw path")?)
            .join("device/report_descriptor");
        let desc = std::fs::read(&sys).with_context(|| format!("reading {}", sys.display()))?;
        let layout = ReportLayout::parse(&desc);
        let &(report_id, len) = layout
            .outputs
            .first()
            .context("device has no output report")?;
        ensure!(
            len == REPORT_LEN,
            "device's output report is {len} bytes, not {REPORT_LEN}; not an update-mode device"
        );
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&info.dev)
            .with_context(|| format!("opening {}", info.dev.display()))?;
        let mut d = HidDevice {
            file,
            info: info.clone(),
            report_id,
            numbered: layout
                .outputs
                .iter()
                .chain(&layout.inputs)
                .any(|r| r.0 != 0),
            timeout: Duration::from_secs(5),
        };
        d.drain();
        Ok(d)
    }

    /// Discard any input reports already queued.
    pub fn drain(&mut self) {
        let mut buf = [0u8; REPORT_LEN + 1];
        while self.poll(Duration::ZERO) {
            if self.file.read(&mut buf).is_err() {
                break;
            }
        }
    }

    fn poll(&self, timeout: Duration) -> bool {
        let mut p = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: one valid pollfd for the duration of the call.
        unsafe { libc::poll(&mut p, 1, ms) > 0 }
    }

    /// Send one 64-byte report.
    pub fn write(&mut self, payload: &[u8; REPORT_LEN]) -> Result<()> {
        let mut buf = [0u8; REPORT_LEN + 1];
        buf[0] = self.report_id;
        buf[1..].copy_from_slice(payload);
        let n = self.file.write(&buf).context("writing HID report")?;
        ensure!(n == buf.len(), "short HID write ({n} bytes)");
        Ok(())
    }

    /// Receive one 64-byte report.
    pub fn read(&mut self) -> Result<[u8; REPORT_LEN]> {
        if !self.poll(self.timeout) {
            bail!("no reply from the device within {:?}", self.timeout);
        }
        let mut buf = [0u8; REPORT_LEN + 1];
        let n = self.file.read(&mut buf).context("reading HID report")?;
        let body = if self.numbered && n > 0 {
            &buf[1..n]
        } else {
            &buf[..n]
        };
        let mut out = [0u8; REPORT_LEN];
        let k = body.len().min(REPORT_LEN);
        out[..k].copy_from_slice(&body[..k]);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_id() {
        assert_eq!(
            parse_hid_id("DRIVER=hid-generic\nHID_ID=0003:00003651:00000001\nHID_NAME=x\n"),
            Some((0x3651, 1))
        );
    }

    #[test]
    fn vendor_64_byte_layout() {
        // Usage page 0xff00, usage 1, collection, 64-byte input and output,
        // no report IDs: the usual shape of a vendor update interface.
        let desc = [
            0x06, 0x00, 0xff, 0x09, 0x01, 0xa1, 0x01, 0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08,
            0x95, 0x40, 0x09, 0x01, 0x81, 0x02, 0x95, 0x40, 0x09, 0x01, 0x91, 0x02, 0xc0,
        ];
        let l = ReportLayout::parse(&desc);
        assert_eq!(l.outputs, [(0, 64)]);
        assert_eq!(l.inputs, [(0, 64)]);
    }

    #[test]
    fn numbered_reports() {
        let desc = [
            0x85, 0x02, 0x75, 0x08, 0x95, 0x10, 0x81, 0x02, 0x85, 0x05, 0x95, 0x40, 0x91, 0x02,
        ];
        let l = ReportLayout::parse(&desc);
        assert_eq!(l.outputs, [(5, 64)]);
        assert_eq!(l.inputs, [(2, 16)]);
    }
}

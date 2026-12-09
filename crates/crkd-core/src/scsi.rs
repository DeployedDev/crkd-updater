//! Minimal Linux SCSI generic (SG_IO) transport and device discovery.

use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const SG_IO: libc::c_ulong = 0x2285;
const SG_DXFER_NONE: i32 = -1;
const SG_DXFER_TO_DEV: i32 = -2;
const SG_DXFER_FROM_DEV: i32 = -3;

#[repr(C)]
struct SgIoHdr {
    interface_id: i32,
    dxfer_direction: i32,
    cmd_len: u8,
    mx_sb_len: u8,
    iovec_count: u16,
    dxfer_len: u32,
    dxferp: *mut libc::c_void,
    cmdp: *const u8,
    sbp: *mut u8,
    timeout: u32,
    flags: u32,
    pack_id: i32,
    usr_ptr: *mut libc::c_void,
    status: u8,
    masked_status: u8,
    msg_status: u8,
    sb_len_wr: u8,
    host_status: u16,
    driver_status: u16,
    resid: i32,
    duration: u32,
    info: u32,
}

pub enum Data<'a> {
    #[allow(dead_code)]
    None,
    In(&'a mut [u8]),
    Out(&'a [u8]),
}

/// A SCSI command that reached the kernel but did not complete successfully.
#[derive(Debug)]
pub struct ScsiError {
    pub status: u8,
    /// Non-zero when the USB host side failed (e.g. the device went away).
    pub host_status: u16,
    pub driver_status: u16,
    pub sense: Vec<u8>,
}

impl std::fmt::Display for ScsiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SCSI status={:#x} host={:#x} driver={:#x} sense={:02x?}",
            self.status, self.host_status, self.driver_status, self.sense
        )
    }
}

impl std::error::Error for ScsiError {}

pub struct ScsiDevice {
    file: File,

    pub timeout_ms: u32,
}

impl ScsiDevice {
    pub fn open(path: &Path) -> Result<ScsiDevice> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .with_context(|| {
                format!(
                    "opening {} (you may need root or membership of the 'disk' group)",
                    path.display()
                )
            })?;
        Ok(ScsiDevice {
            file,
            timeout_ms: 30_000,
        })
    }

    pub fn exec(&self, cdb: &[u8], data: Data) -> Result<()> {
        let mut sense = [0u8; 32];
        let (dir, ptr, len) = match data {
            Data::None => (SG_DXFER_NONE, std::ptr::null_mut(), 0),
            Data::In(b) => (
                SG_DXFER_FROM_DEV,
                b.as_mut_ptr() as *mut libc::c_void,
                b.len(),
            ),
            Data::Out(b) => (SG_DXFER_TO_DEV, b.as_ptr() as *mut libc::c_void, b.len()),
        };
        let mut hdr = SgIoHdr {
            interface_id: 'S' as i32,
            dxfer_direction: dir,
            cmd_len: cdb.len() as u8,
            mx_sb_len: sense.len() as u8,
            iovec_count: 0,
            dxfer_len: len as u32,
            dxferp: ptr,
            cmdp: cdb.as_ptr(),
            sbp: sense.as_mut_ptr(),
            timeout: self.timeout_ms,
            flags: 0,
            pack_id: 0,
            usr_ptr: std::ptr::null_mut(),
            status: 0,
            masked_status: 0,
            msg_status: 0,
            sb_len_wr: 0,
            host_status: 0,
            driver_status: 0,
            resid: 0,
            duration: 0,
            info: 0,
        };
        // SAFETY: hdr points at valid buffers that outlive the ioctl.
        let r = unsafe { libc::ioctl(self.file.as_raw_fd(), SG_IO as _, &mut hdr as *mut SgIoHdr) };
        if r < 0 {
            return Err(std::io::Error::last_os_error()).context("SG_IO ioctl failed");
        }
        if hdr.status != 0 || hdr.host_status != 0 || (hdr.driver_status & !0x08) != 0 {
            return Err(ScsiError {
                status: hdr.status,
                host_status: hdr.host_status,
                driver_status: hdr.driver_status,
                sense: sense[..hdr.sb_len_wr as usize].to_vec(),
            }
            .into());
        }
        Ok(())
    }

    /// Standard INQUIRY: returns (vendor, product).
    pub fn inquiry(&self) -> Result<(String, String)> {
        let mut buf = [0u8; 36];
        self.exec(&[0x12, 0, 0, 0, 36, 0], Data::In(&mut buf))?;
        let s = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
        Ok((s(&buf[8..16]), s(&buf[16..32])))
    }
}

/// A candidate device found in sysfs.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub dev: PathBuf,
    pub vendor: String,
    pub model: String,
}

fn read_trim(p: &Path) -> String {
    fs::read_to_string(p)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Find SCSI devices that look like a JieLi device in USB-boot (UBOOT) mode.
pub fn find_uboot_devices() -> Vec<Candidate> {
    let mut out = Vec::new();
    // Prefer the generic sg nodes, fall back to block devices.
    for (class, dev_dir) in [("/sys/class/scsi_generic", "/dev"), ("/sys/block", "/dev")] {
        let Ok(rd) = fs::read_dir(class) else {
            continue;
        };
        let mut names: Vec<_> = rd.flatten().map(|e| e.file_name()).collect();
        names.sort();
        for name in names {
            let base = Path::new(class).join(&name).join("device");
            let model = read_trim(&base.join("model"));
            if model.eq_ignore_ascii_case("uboot1.00") {
                out.push(Candidate {
                    dev: Path::new(dev_dir).join(&name),
                    vendor: read_trim(&base.join("vendor")),
                    model,
                });
            }
        }
        if !out.is_empty() {
            break;
        }
    }
    out
}

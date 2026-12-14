//! JieLi USB-boot ("UBOOT1.00") upgrade protocol, as implemented by the
//! vendor DLL shipped inside the CRKD guitar updater.

use crate::jl::{crc8_maxim, crc16, cstr, enc, u16le, u32le};
use crate::scsi::{Data, ScsiDevice};
use aes::Aes128;
use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use anyhow::{Context, Result, bail, ensure};
use std::thread::sleep;
use std::time::Duration;

const OP_READ: u8 = 0xfd;
const OP_WRITE: u8 = 0xfb;
const OP_CMD: u8 = 0xfc;

const AES_KEY: &[u8; 16] = b"jielikeji2010ipo";
const CTX_MAGIC: u32 = 0x2020_1124;
/// Attempts per command. The vendor DLL uses 20.
const RETRIES: usize = 20;
/// Attempts at an erase whose blank check fails.
const ERASE_TRIES: usize = 3;

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS random source unavailable");
    b
}

struct Session {
    aes: Aes128,
    crc: u16,
}

impl Session {
    fn new(nonce: &[u8; 16]) -> Session {
        let crc = crc16(nonce);
        let mut k = Array::from(*nonce);
        Aes128::new(&Array::from(*AES_KEY)).encrypt_block(&mut k);
        enc(&mut k, 0x1124, 0x2020);
        Session {
            aes: Aes128::new(&k),
            crc,
        }
    }

    fn iv(s: u32) -> [u8; 16] {
        let mut iv = [0u8; 16];
        let mut s = s;
        for i in 0..4 {
            let c = crc16(&s.to_le_bytes()) as u32;
            let w = ((c << 16) | c) ^ CTX_MAGIC;
            iv[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            s = w;
        }
        iv
    }

    fn decrypt(&self, buf: &mut [u8]) {
        for (i, blk) in buf.as_chunks_mut::<16>().0.iter_mut().enumerate() {
            let off = (i * 16) as u32;
            let iv = Self::iv(off);
            let mut b = Array::from(*blk);
            self.aes.decrypt_block(&mut b);
            for (x, (y, v)) in blk.iter_mut().zip(b.iter().zip(iv)) {
                *x = y ^ v;
            }
            enc(blk, self.crc, off);
        }
    }

    fn encrypt(&self, buf: &mut [u8], base: u32) {
        for (i, blk) in buf.as_chunks_mut::<16>().0.iter_mut().enumerate() {
            let off = base.wrapping_add((i * 16) as u32);
            enc(blk, self.crc, off);
            let iv = Self::iv(off);
            for (x, v) in blk.iter_mut().zip(iv) {
                *x ^= v;
            }
            let mut b = Array::from(*blk);
            self.aes.encrypt_block(&mut b);
            blk.copy_from_slice(&b);
        }
    }
}

/// Information returned by the online-device query (FC0A).
#[derive(Debug, Clone, Copy)]
pub struct FlashInfo {
    pub flash_type: u8,
    pub flash_id: u32,
    pub flash_size: u32,
}

/// Status block (FC86): identifies the firmware currently on the device.
#[derive(Debug, Clone)]
pub struct DeviceStatus {
    pub pid: Option<String>,
    pub vid: Option<String>,
    /// 0x10 or 0x01: which image layout the device expects.
    pub mode: u8,
}

pub struct Device {
    pub scsi: ScsiDevice,
    session: Option<Session>,
    counter: u32,
    pub verbose: bool,
    /// Raw (still encrypted) bytes of the last data-in transfer, for diagnostics.
    last_raw: Vec<u8>,
}

impl Device {
    pub fn new(scsi: ScsiDevice) -> Device {
        Device {
            scsi,
            session: None,
            counter: random::<1>()[0] as u32,
            verbose: false,
            last_raw: Vec::new(),
        }
    }

    /// CDB obfuscation used once the encrypted session is up (DLL 0x180005e90).
    fn obfuscate(&mut self, cdb: &mut [u8; 16]) {
        if cdb[11..15] == [0; 4] {
            self.counter = self.counter.wrapping_add(1);
            cdb[11..15].copy_from_slice(&self.counter.to_be_bytes());
        } else if cdb[14] == 0 {
            cdb[14] = random::<1>()[0];
        }
        let c = crc8_maxim(&cdb[..15]);
        cdb[15] = c;
        enc(&mut cdb[1..15], ((c as u16) << 8) | (!c as u16 & 0xff), 0);
    }

    fn send(&mut self, cdb: [u8; 16], data: Data, out_base: u32) -> Result<()> {
        let (op, sub) = (cdb[0], cdb[1]);
        self.send_raw(cdb, data, out_base)
            .with_context(|| format!("command {op:02x} {sub:02x} failed"))
    }

    fn send_raw(&mut self, mut cdb: [u8; 16], data: Data, out_base: u32) -> Result<()> {
        if self.verbose {
            eprintln!("  cmd {:02x?}", cdb);
        }
        if self.session.is_some() {
            self.obfuscate(&mut cdb);
        } else if cdb[15] == 0 {
            cdb[15] = random::<1>()[0];
        }
        if self.verbose && self.session.is_some() {
            eprintln!("  obfuscated {:02x?}", cdb);
        }
        match data {
            Data::Out(buf) if self.session.is_some() => {
                let mut b = buf.to_vec();
                self.session.as_ref().unwrap().encrypt(&mut b, out_base);
                self.scsi.exec(&cdb, Data::Out(&b))
            }
            Data::In(buf) => {
                self.scsi.exec(&cdb, Data::In(buf))?;
                self.last_raw = buf.to_vec();
                if let Some(s) = &self.session {
                    s.decrypt(buf);
                }
                Ok(())
            }
            other => self.scsi.exec(&cdb, other),
        }
    }

    fn send_retry(&mut self, cdb: [u8; 16], mut data: Data, out_base: u32) -> Result<()> {
        let mut last = None;
        for _ in 0..RETRIES {
            let d = match &mut data {
                Data::None => Data::None,
                Data::In(b) => Data::In(b),
                Data::Out(b) => Data::Out(b),
            };
            match self.send(cdb, d, out_base) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last = Some(e);
                    sleep(Duration::from_millis(50));
                }
            }
        }
        Err(last.unwrap())
    }

    /// Command with a 16-byte reply that echoes the opcode pair.
    fn cmd16(&mut self, cdb: [u8; 16]) -> Result<[u8; 16]> {
        let mut r = [0u8; 16];
        self.send_retry(cdb, Data::In(&mut r), 0)?;
        ensure!(
            r[0] == cdb[0] && r[1] == cdb[1],
            "unexpected reply to {:02x} {:02x}: {:02x?}",
            cdb[0],
            cdb[1],
            r
        );
        Ok(r)
    }

    fn cdb(op: u8, sub: u8, addr: u32, len: u16) -> [u8; 16] {
        let mut c = [0u8; 16];
        c[0] = op;
        c[1] = sub;
        c[2..6].copy_from_slice(&addr.to_be_bytes());
        c[6..8].copy_from_slice(&len.to_be_bytes());
        c
    }

    // --- ROM (pre-loader) memory commands ---------------------------------

    fn mem_write(&mut self, addr: u32, data: &[u8]) -> Result<()> {
        let mut c = Self::cdb(OP_WRITE, 0x06, addr, data.len() as u16);
        c[9..11].copy_from_slice(&crc16(data).to_le_bytes());
        self.send_retry(c, Data::Out(data), 0)
    }

    fn mem_read(&mut self, addr: u32, len: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        self.send_retry(
            Self::cdb(OP_READ, 0x07, addr, len as u16),
            Data::In(&mut buf),
            0,
        )?;
        Ok(buf)
    }

    fn mem_jump(&mut self, addr: u32, arg: u16) -> Result<()> {
        self.cmd16(Self::cdb(OP_WRITE, 0x08, addr, arg)).map(|_| ())
    }

    /// Upload the RAM loader (with isd_config appended) and start it.
    pub fn run_loader(&mut self, loader: &[u8], isd_config: &[u8], addr: u32) -> Result<()> {
        let mut blob = loader.to_vec();
        blob.extend_from_slice(isd_config);
        blob.resize(blob.len().div_ceil(512) * 512, 0);
        for (i, chunk) in blob.chunks(512).enumerate() {
            let a = addr + (i * 512) as u32;
            let mut ok = false;
            for _ in 0..2 {
                self.mem_write(a, chunk)?;
                if self.mem_read(a, chunk.len())? == chunk {
                    ok = true;
                    break;
                }
            }
            ensure!(ok, "loader upload verification failed at {a:#x}");
        }
        self.mem_jump(addr, 1).context("starting loader")
    }

    // --- Session ------------------------------------------------------------

    pub fn handshake(&mut self) -> Result<()> {
        self.session = None;
        let host: [u8; 8] = random();
        let mut c = [0u8; 16];
        c[0] = 0xf5;
        c[1] = 0x01;
        c[2..10].copy_from_slice(&host);
        self.obfuscate(&mut c);
        let mut r = [0u8; 256];
        self.scsi
            .exec(&c, Data::In(&mut r))
            .context("session handshake (F5 01)")?;
        let b = r[255];
        enc(&mut r[..255], ((b as u16) << 8) | (!b as u16 & 0xff), 0);
        ensure!(
            r[0] == 0xf5 && r[1] == 0x01,
            "bad handshake reply: {:02x?}",
            &r[..16]
        );
        let mut nonce = [0u8; 16];
        nonce[..8].copy_from_slice(&host);
        nonce[8..].copy_from_slice(&r[0x80..0x88]);
        self.session = Some(Session::new(&nonce));
        Ok(())
    }

    // --- Loader commands ----------------------------------------------------

    pub fn online_info(&mut self) -> Result<FlashInfo> {
        let r = self.cmd16(Self::cdb(OP_CMD, 0x0a, 0, 0))?;
        let flash_type = r[2];
        let flash_id = u32le(&r, 4);
        ensure!(
            flash_type != 0 && flash_id != 0,
            "device reports no flash: {:02x?}",
            r
        );
        let code = r[4];
        ensure!(code >= 0x10, "unknown flash size code {code:#x}");
        let flash_size = 0x10000u32.checked_shl((code - 0x10) as u32).unwrap_or(0);
        Ok(FlashInfo {
            flash_type,
            flash_id,
            flash_size,
        })
    }

    pub fn usb_buffer_size(&mut self) -> Result<u32> {
        let r = self.cmd16(Self::cdb(OP_CMD, 0x14, 0, 0))?;
        Ok(u32::from_be_bytes([r[2], r[3], r[4], r[5]]))
    }

    pub fn authenticate(&mut self, blob: &[u8]) -> Result<()> {
        let mut d = blob.to_vec();
        d.resize(256, 0);
        let mut c = [0u8; 16];
        c[0] = OP_CMD;
        c[1] = 0x85;
        self.send_retry(c, Data::Out(&d), 0)
            .context("authentication (FC 85)")
    }

    pub fn status(&mut self) -> Result<DeviceStatus> {
        let mut buf = vec![0u8; 512];
        let mut c = [0u8; 16];
        c[0] = OP_CMD;
        c[1] = 0x86;
        self.send_retry(c, Data::In(&mut buf), 0)?;
        let s = &buf[..0xc4];
        let problem = if crc16(&s[2..]) != u16le(s, 0) {
            Some(format!(
                "status block CRC mismatch (stored {:04x}, computed {:04x})",
                u16le(s, 0),
                crc16(&s[2..])
            ))
        } else if u16le(s, 2) != 0 {
            Some(format!(
                "device rejected the firmware's authentication data (status {:#06x}). \
                 The chip is most likely keyed for a different firmware: check that this \
                 updater is the one CRKD provides for your exact controller model",
                u16le(s, 2)
            ))
        } else {
            None
        };
        if let Some(p) = problem {
            eprintln!("raw status reply:\n{}", hexdump(&self.last_raw));
            eprintln!("decrypted status reply:\n{}", hexdump(&buf));
            bail!("{p}");
        }
        let mut st = DeviceStatus {
            pid: None,
            vid: None,
            mode: 0x10,
        };
        for off in [4usize, 0x44, 0x84] {
            let raw = &s[off..off + 32];
            let mut rec = raw.to_vec();
            enc(&mut rec, 0xffff, 0);
            if crc16(&rec[2..32]) == u16le(&rec, 0) {
                st.mode = rec[0xd];
                st.pid = Some(cstr(&raw[0x10..0x20]));
                st.vid = Some(cstr(&raw[0x4..0x8]));
                break;
            }
        }
        Ok(st)
    }

    // --- Flash commands -----------------------------------------------------

    /// CRC-16 the device computes over `len` bytes of flash at `addr`
    /// (FC 13). Reads only.
    pub fn flash_crc(&mut self, addr: u32, len: u32) -> Result<u16> {
        let r = self.cmd16(Self::cdb(OP_CMD, 0x13, addr, len as u16))?;
        Ok(u16::from_be_bytes([r[2], r[3]]))
    }

    fn erase(&mut self, addr: u32, size: u32) -> Result<()> {
        let sub = match size {
            0x1000 => 0x01,
            0x100 => 0x42,
            _ => bail!("unsupported erase size {size:#x}"),
        };
        let blank = crc16(&vec![0xffu8; size as usize]);
        for _ in 0..ERASE_TRIES {
            self.cmd16(Self::cdb(OP_WRITE, sub, addr, 0))?;
            if self.flash_crc(addr, size)? == blank {
                return Ok(());
            }
        }
        bail!("erase verify failed at {addr:#x}")
    }

    /// Exercise erase, write and CRC read-back on one sector, which must be
    /// blank and outside the firmware: erase it, write 0x40 bytes and
    /// verify, erase, write a full sector and verify, then erase it again.
    /// `log` receives one line per step. The sector is left blank on
    /// success; on failure an erase is still attempted.
    pub fn exercise_sector(
        &mut self,
        addr: u32,
        info: &FlashInfo,
        log: &mut dyn FnMut(&str),
    ) -> Result<()> {
        ensure!(
            addr.is_multiple_of(0x1000) && addr + 0x1000 <= info.flash_size,
            "bad test sector {addr:#x}"
        );
        let twice = info.flash_id == 0x0085_4012;
        let data: Vec<u8> = (0..0x1000u32)
            .map(|i| (i.wrapping_mul(0x9e37) >> 5) as u8)
            .collect();
        let r = (|| -> Result<()> {
            for n in [0x40usize, 0x1000] {
                self.erase(addr, 0x1000)?;
                self.flash_write(addr, &data[..n], twice)?;
                ensure!(
                    self.flash_crc(addr, n as u32)? == crc16(&data[..n]),
                    "{n:#x}-byte write did not read back correctly"
                );
                log(&format!("erase, {n:#x}-byte write, CRC verify: ok"));
            }
            Ok(())
        })();
        let cleanup = self.erase(addr, 0x1000);
        r?;
        cleanup.context("erasing the test sector again")?;
        log("test sector erased again");
        Ok(())
    }

    fn flash_write(&mut self, addr: u32, data: &[u8], twice: bool) -> Result<()> {
        let mut c = Self::cdb(OP_WRITE, 0x04, addr, data.len() as u16);
        c[9..11].copy_from_slice(&crc16(data).to_be_bytes());
        for _ in 0..(1 + twice as usize) {
            self.send_retry(c, Data::Out(data), addr)?;
        }
        Ok(())
    }

    /// Tell the loader to restart the device into its firmware after
    /// `delay_ms`. Sent once: the device often restarts before the reply
    /// arrives, and then drops off the bus. Returns `Ok(false)` in that case.
    pub fn reset(&mut self, delay_ms: u32) -> Result<bool> {
        let mut r = [0u8; 16];
        match self.send(Self::cdb(OP_CMD, 0x0c, delay_ms, 0), Data::In(&mut r), 0) {
            Ok(()) => Ok(true),
            Err(e) if is_disconnect(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Write `img` to flash using the DLL's ordering: the header sector is
    /// backed up to 0x1000, sector 0 is erased first and written last, so an
    /// interrupted update leaves the chip in boot mode rather than half-booting.
    pub fn write_image(
        &mut self,
        img: &[u8],
        info: &FlashInfo,
        progress: &mut dyn FnMut(u32, u32),
    ) -> Result<()> {
        let len = img.len() as u32;
        ensure!(
            len.is_multiple_of(256) && len >= 0x2000,
            "image size must be a multiple of 256 and at least 8 KiB"
        );
        ensure!(
            len <= info.flash_size,
            "image ({len:#x}) larger than flash ({:#x})",
            info.flash_size
        );
        let twice = info.flash_id == 0x0085_4012;
        let total = 3 * len;
        let mut attempt = 0;
        'retry: loop {
            attempt += 1;
            ensure!(attempt <= 6, "flash verification kept failing");
            let mut done = 0u32;
            let step = |d: &mut u32, n: u32, p: &mut dyn FnMut(u32, u32)| {
                *d = (*d + n).min(total);
                p(*d, total);
            };

            // Header backup to 0x1000, then erase sector 0.
            self.erase(0x1000, 0x1000)?;
            step(&mut done, 0x1000, progress);
            self.flash_write(0x1000, &img[..0x40], twice)?;
            if self.flash_crc(0x1000, 0x40)? != crc16(&img[..0x40]) {
                eprintln!("header backup verify failed, retrying");
                continue 'retry;
            }
            self.erase(0, 0x1000)?;

            // Erase the rest.
            let mut a = 0x2000;
            while a < len {
                let n = if len - a >= 0x1000 { 0x1000 } else { 0x100 };
                self.erase(a, n)?;
                a += n;
                step(&mut done, n, progress);
            }

            // Write from the end down to 0x2000.
            let mut a = (len - 1) & !0xfff;
            while a >= 0x2000 {
                let end = (a + 0x1000).min(len);
                self.flash_write(a, &img[a as usize..end as usize], twice)?;
                step(&mut done, end - a, progress);
                a -= 0x1000;
            }

            // Finally sectors 0 and 1.
            self.erase(0, 0x1000)?;
            self.flash_write(0, &img[..0x1000], twice)?;
            step(&mut done, 0x1000, progress);
            self.erase(0x1000, 0x1000)?;
            self.flash_write(0x1000, &img[0x1000..0x2000], twice)?;
            step(&mut done, 0x1000, progress);

            // Verify.
            let mut a = 0;
            while a < len {
                let end = (a + 0x1000).min(len);
                let chunk = &img[a as usize..end as usize];
                if self.flash_crc(a, end - a)? != crc16(chunk) {
                    eprintln!("verify failed at {a:#x}, retrying the whole write");
                    continue 'retry;
                }
                step(&mut done, end - a, progress);
                a = end;
            }
            progress(total, total);
            break;
        }
        Ok(())
    }
}

/// True if the error means the device went away mid-command: the node
/// vanished (ENODEV) or the USB host side failed the transfer.
fn is_disconnect(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .and_then(|io| io.raw_os_error())
            == Some(libc::ENODEV)
            || c.downcast_ref::<crate::scsi::ScsiError>()
                .is_some_and(|s| s.host_status != 0)
    })
}

fn hexdump(b: &[u8]) -> String {
    b.chunks(16)
        .enumerate()
        .map(|(i, l)| {
            let h: Vec<String> = l.iter().map(|x| format!("{x:02x}")).collect();
            format!("{:04x}: {}", i * 16, h.join(" "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scsi_err(status: u8, host_status: u16) -> anyhow::Error {
        anyhow::Error::from(crate::scsi::ScsiError {
            status,
            host_status,
            driver_status: 0,
            sense: vec![],
        })
        .context("command fc 0c failed")
    }

    #[test]
    fn disconnect_detection() {
        // What the receiver produced after its reset command (DID_ERROR).
        assert!(is_disconnect(&scsi_err(0, 0x7)));
        // What the guitar produced: the device node had already gone.
        let enodev = anyhow::Error::from(std::io::Error::from_raw_os_error(libc::ENODEV))
            .context("SG_IO ioctl failed");
        assert!(is_disconnect(&enodev));
        // A device-reported failure (CHECK CONDITION) is a real error.
        assert!(!is_disconnect(&scsi_err(0x2, 0)));
    }

    /// Fixed vectors produced by the code that flashed real devices (before
    /// the aes 0.9 migration), so a change to the cipher plumbing that
    /// still round-trips is caught.
    #[test]
    fn session_known_answer() {
        let nonce: [u8; 16] = core::array::from_fn(|i| (i as u8).wrapping_mul(37).wrapping_add(5));
        let s = Session::new(&nonce);
        let plain: Vec<u8> = (0..64u32).map(|i| (i * 11 + 3) as u8).collect();
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let mut c = plain.clone();
        s.encrypt(&mut c, 0x2000);
        assert_eq!(
            hex(&c),
            "8f335100744fabb8deb163a5c0a3741a2284e58fdacfc1750373d544cba49ce0\
             24bf58e2ebd7bfe65e650b3eb54ef8cbb4ae342ac37f97b50a03ebc9f20bf889"
        );
        let mut d = plain;
        s.decrypt(&mut d);
        assert_eq!(
            hex(&d),
            "6ae7abef5d0cd0492ca46d81f06ca4844bfd3c14e4a976377a675caac612b822\
             b26b0cdbe68584174b02b35e193869a96df75c65b118da401f5bc9efabe4476b"
        );
    }

    #[test]
    fn session_roundtrip() {
        let s = Session::new(&[7u8; 16]);
        let orig: Vec<u8> = (0..64u8).collect();
        let mut b = orig.clone();
        s.encrypt(&mut b, 0);
        assert_ne!(b, orig);
        s.decrypt(&mut b);
        assert_eq!(b, orig);
    }
}

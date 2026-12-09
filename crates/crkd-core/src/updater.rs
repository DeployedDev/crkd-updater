//! High-level update flow shared by the CLI and the GUI.

use crate::firmware::{Package, Ufw, loader_for_chip};
use crate::proto::{Device, DeviceStatus, FlashInfo};
use crate::scsi::ScsiDevice;
use anyhow::{Context, Result, bail, ensure};
use std::fmt;
use std::path::Path;
use std::time::Duration;

/// Product IDs the official updater accepts for the guitar firmware.
pub const GUITAR_PIDS: &[&str] = &[
    "P20_4A05_001H",
    "P26_0DF0_001H",
    "P26_T010_001H",
    "P26_13F4_001H",
    "P26_14F5_001H",
];
/// Product IDs the official updater accepts for the receiver firmware.
pub const DONGLE_PIDS: &[&str] = &["JTA_5DL09_001D"];

/// Which device to update.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Target {
    /// The guitar controller itself.
    Guitar,
    /// The wireless USB receiver.
    Dongle,
}

impl Target {
    pub const ALL: [Target; 2] = [Target::Guitar, Target::Dongle];

    /// Short lowercase name, used for file names and the CLI.
    pub fn name(self) -> &'static str {
        match self {
            Target::Guitar => "guitar",
            Target::Dongle => "dongle",
        }
    }

    /// The target whose firmware the official updater accepts for a device
    /// reporting this product ID.
    pub fn from_pid(pid: &str) -> Option<Target> {
        Target::ALL
            .into_iter()
            .find(|t| t.allowed_pids().contains(&pid))
    }

    /// Product IDs the official updater accepts for this target.
    pub fn allowed_pids(self) -> &'static [&'static str] {
        match self {
            Target::Guitar => GUITAR_PIDS,
            Target::Dongle => DONGLE_PIDS,
        }
    }

    /// How to put the device into update (USB-boot) mode, one step per line.
    pub fn instructions(self) -> &'static [&'static str] {
        match self {
            Target::Guitar => &[
                "Power the guitar off: hold the CRKD Home button for 10 seconds.",
                "Plug the USB-A end of the cable into this computer.",
                "Hold the Menu button and plug the USB-C end into the guitar.",
                "Release Menu once the device is detected.",
            ],
            Target::Dongle => &[
                "Hold the Sync button on the wireless receiver.",
                "Plug the receiver into this computer.",
                "Release Sync once the device is detected.",
            ],
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Target::Guitar => "Guitar",
            Target::Dongle => "Wireless receiver",
        })
    }
}

/// Heading for [`NECK_UPDATE_STEPS`].
pub const NECK_UPDATE_TITLE: &str = "Next: update the fret neck";

/// What to do after updating a guitar (not a receiver). The guitar body
/// carries the new fret neck firmware and installs it into the neck itself.
/// Same steps for every edition, per CRKD's v3 update guide
/// (crkd.gg/blogs/news/v3-guitar-controller-firmware-update-multi-platform-xbox-editions).
pub const NECK_UPDATE_STEPS: &[&str] = &[
    "Let the guitar start up normally on its new firmware, so the body can detect which neck (OG or SOLO) is attached.",
    "Power the guitar off, then unplug the USB-C cable and the wireless receiver.",
    "With the guitar off, hold the Green, Yellow and Orange frets and power it on with the CRKD Home button.",
    "The LEDs flash blue, then green, when the neck update is complete.",
    "If you use more than one neck, repeat these steps with each of them attached.",
];

/// Shown after the neck steps.
pub const NECK_UPDATE_NOTE: &str =
    "CRKD also recommends recalibrating the guitar in your games afterwards.";

/// Which target a firmware container is for, judged by its product ID.
pub fn target_of(ufw: &Ufw) -> Option<Target> {
    let pid = ufw.product_id();
    Target::ALL
        .into_iter()
        .find(|t| t.allowed_pids().contains(&pid.as_str()))
}

/// Read an official updater executable and extract its firmware.
pub fn load_exe(path: &Path) -> Result<Package> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Package::from_exe(&data)
}

impl Package {
    /// The firmware container for a target.
    pub fn firmware_for(&self, t: Target) -> Result<&Ufw> {
        self.ufws
            .iter()
            .find(|u| target_of(u) == Some(t))
            .with_context(|| format!("this updater contains no {} firmware", t.name()))
    }

    /// Write the containers, their decrypted entries, the prepared flash
    /// images and the RAM loaders into `out`.
    pub fn extract_to(&self, out: &Path) -> Result<()> {
        std::fs::create_dir_all(out)?;
        for (i, u) in self.ufws.iter().enumerate() {
            let name = target_of(u)
                .map(|t| t.name().to_string())
                .unwrap_or(format!("fw{i}"));
            let dir = out.join(&name);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(out.join(format!("{name}.ufw")), &u.raw)?;
            for e in &u.entries {
                std::fs::write(dir.join(&e.name), &e.data)?;
            }
            for img in u.flash_images() {
                let p = img.prepare(u.blimit()?)?;
                std::fs::write(dir.join(format!("{}.prepared", img.name)), p)?;
            }
        }
        for l in &self.loaders {
            std::fs::write(out.join(format!("loader_{}.bin", l.resource_id)), &l.data)?;
        }
        Ok(())
    }
}

/// An open, authenticated connection to a device running the RAM loader.
pub struct Connection<'a> {
    dev: Device,
    pub target: Target,
    pub ufw: &'a Ufw,
    pub status: DeviceStatus,
    pub flash: FlashInfo,
}

/// What [`Connection::write`] will put on the device.
pub struct Plan {
    pub image_name: String,
    pub pid: String,
    pub data: Vec<u8>,
}

/// Open the device at `path`, start the RAM loader, set up the encrypted
/// session, authenticate and read the device status. Writes nothing to
/// flash. Progress messages go to `log`.
pub fn connect<'a>(
    pkg: &'a Package,
    target: Target,
    path: &Path,
    verbose: bool,
    log: &mut dyn FnMut(&str),
) -> Result<Connection<'a>> {
    let ufw = pkg.firmware_for(target)?;
    let (dev, status, flash) = open_session(pkg, ufw, path, verbose, log)?;
    Ok(Connection {
        dev,
        target,
        ufw,
        status,
        flash,
    })
}

/// Connect to a device of unknown type and work out from its product ID
/// whether it is a guitar or a receiver. Writes nothing to flash.
///
/// The RAM loader needs a configuration block and an auth blob before the
/// device can say what it is, so this uses the guitar firmware's. In the
/// v3.3 updater the two firmwares' auth data is identical and their loader
/// configuration differs only in the VDDIO brown-out threshold (2.6 V vs
/// 2.3 V), which is irrelevant on USB power.
pub fn identify<'a>(
    pkg: &'a Package,
    path: &Path,
    log: &mut dyn FnMut(&str),
) -> Result<Connection<'a>> {
    let probe_ufw = pkg.firmware_for(Target::Guitar).or_else(|_| {
        pkg.ufws
            .first()
            .context("this updater contains no firmware")
    })?;
    let (dev, status, flash) = open_session(pkg, probe_ufw, path, false, log)?;
    let pid = status
        .pid
        .clone()
        .context("the device reports no product ID (blank flash?), so its type is unknown")?;
    let target = Target::from_pid(&pid)
        .with_context(|| format!("product ID {pid} is not a device this updater supports"))?;
    let ufw = pkg.firmware_for(target)?;
    Ok(Connection {
        dev,
        target,
        ufw,
        status,
        flash,
    })
}

fn open_session(
    pkg: &Package,
    ufw: &Ufw,
    path: &Path,
    verbose: bool,
    log: &mut dyn FnMut(&str),
) -> Result<(Device, DeviceStatus, FlashInfo)> {
    let mut dev = Device::new(ScsiDevice::open(path)?);
    dev.verbose = verbose;

    let (vendor, product) = dev.scsi.inquiry()?;
    log(&format!(
        "INQUIRY: vendor \"{vendor}\", product \"{product}\""
    ));
    ensure!(
        product.eq_ignore_ascii_case("uboot1.00"),
        "device is not in USB boot mode (product \"{product}\")"
    );
    let chip = vendor.chars().take(4).collect::<String>().to_lowercase();
    let (res_id, load_addr) =
        loader_for_chip(&chip).with_context(|| format!("unsupported chip \"{chip}\""))?;
    ensure!(
        ufw.chip_type() == Some(2),
        "firmware chip type {:?} does not match device chip {chip}",
        ufw.chip_type()
    );
    let loader = pkg
        .loader(res_id)
        .context("loader for this chip not found in the DLL")?;
    let image0 = ufw
        .flash_images()
        .into_iter()
        .next()
        .context("no flash image in firmware")?;

    log(&format!(
        "Uploading RAM loader ({} bytes) to {load_addr:#x}...",
        loader.data.len()
    ));
    dev.run_loader(&loader.data, &image0.isd_config_raw()?, load_addr)?;

    let mut tries = 0;
    loop {
        tries += 1;
        match dev.handshake() {
            Ok(()) => break,
            Err(e) if tries < 10 => {
                if verbose {
                    log(&format!("handshake failed ({e:#}), retrying"));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(e),
        }
    }
    log("Encrypted session established.");

    let flash = dev.online_info()?;
    let buf = dev.usb_buffer_size().unwrap_or(0x200);
    log(&format!(
        "Flash: type {:#x}, id {:#010x}, size {} KiB; USB buffer {buf} bytes",
        flash.flash_type,
        flash.flash_id,
        flash.flash_size / 1024
    ));
    dev.authenticate(&ufw.auth_blob()?)?;
    let status = dev.status()?;
    log(&format!(
        "Device firmware: product ID {}, vendor ID {}, layout {:#04x}",
        status.pid.as_deref().unwrap_or("(none/blank)"),
        status.vid.as_deref().unwrap_or("?"),
        status.mode
    ));
    Ok((dev, status, flash))
}

impl Connection<'_> {
    /// Check the device's product ID against the IDs the official updater
    /// accepts for this firmware. With `force`, a mismatch is returned as a
    /// warning instead of an error.
    pub fn check_product(&self, force: bool) -> Result<Option<String>> {
        let allowed = self.target.allowed_pids();
        match self.status.pid.as_deref() {
            Some(p) if allowed.contains(&p) => Ok(None),
            other if force => Ok(Some(format!(
                "device product ID {other:?} is not in {allowed:?}; continuing anyway"
            ))),
            other => bail!(
                "device product ID {other:?} is not one this firmware is meant for ({allowed:?}); \
                 check the selected device type"
            ),
        }
    }

    /// Choose the image for the device's layout and prepare the bytes to write.
    pub fn plan(&self) -> Result<Plan> {
        let want_mode = if self.status.mode == 0x01 { 0x01 } else { 0x10 };
        let images = self.ufw.flash_images();
        let img = images
            .iter()
            .find(|i| i.mode() == want_mode)
            .with_context(|| format!("firmware has no image for device layout {want_mode:#x}"))?;
        ensure!(
            img.declared_size() <= self.flash.flash_size,
            "image needs {:#x} bytes but flash is only {:#x}",
            img.declared_size(),
            self.flash.flash_size
        );
        Ok(Plan {
            image_name: img.name.clone(),
            pid: img.pid.clone(),
            data: img.prepare(self.ufw.blimit()?)?,
        })
    }

    /// Erase, write and verify. `progress` receives (done, total).
    pub fn write(&mut self, plan: &Plan, progress: &mut dyn FnMut(u32, u32)) -> Result<()> {
        self.dev.write_image(&plan.data, &self.flash, progress)
    }

    /// Restart the device into its firmware. `Ok(false)` means the device
    /// left the bus before replying, which is the usual way it restarts.
    pub fn restart(&mut self) -> Result<bool> {
        self.dev.reset(2000)
    }
}

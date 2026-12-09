//! Linux firmware updater for CRKD guitar controllers (JieLi AC695x based),
//! using an official CRKD updater .exe as the source of the firmware.

mod firmware;
mod jl;
mod proto;
mod scsi;

use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand, ValueEnum};
use firmware::{Package, Ufw, loader_for_chip};
use proto::Device;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Product IDs the official updater accepts for each firmware.
const GUITAR_PIDS: &[&str] = &[
    "P20_4A05_001H",
    "P26_0DF0_001H",
    "P26_T010_001H",
    "P26_13F4_001H",
    "P26_14F5_001H",
];
const DONGLE_PIDS: &[&str] = &["JTA_5DL09_001D"];

#[derive(Parser)]
#[command(
    version,
    about = "Update CRKD guitar controller firmware from an official updater .exe"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum, Debug)]
enum Target {
    /// The guitar controller itself (hold Menu while plugging in USB-C).
    Guitar,
    /// The wireless USB receiver (hold Sync while plugging in).
    Dongle,
}

#[derive(clap::Args)]
struct DeviceArgs {
    /// Official updater executable to take the firmware from.
    exe: PathBuf,
    /// Which device to update.
    #[arg(long, value_enum, default_value = "guitar")]
    target: Target,
    /// SCSI device node (e.g. /dev/sg2 or /dev/sdc). Auto-detected if omitted.
    #[arg(long)]
    device: Option<PathBuf>,
    /// Seconds to wait for the device to appear.
    #[arg(long, default_value_t = 120)]
    wait: u64,
    /// Print every command sent.
    #[arg(long, short)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the firmware contained in an updater .exe.
    Info { exe: PathBuf },
    /// Extract the firmware containers, decrypted entries, prepared flash
    /// images and the RAM loader into a directory.
    Extract {
        exe: PathBuf,
        #[arg(short, long, default_value = "extracted")]
        out: PathBuf,
    },
    /// Connect to a device in update mode and print what it reports.
    /// Read-only: nothing is erased or written to flash.
    Probe(DeviceArgs),
    /// Flash the firmware to a device in update mode.
    Flash {
        #[command(flatten)]
        dev: DeviceArgs,
        /// Don't ask for confirmation.
        #[arg(long, short)]
        yes: bool,
        /// Flash even if the device's product ID is not one the official
        /// updater accepts for this firmware.
        #[arg(long)]
        force: bool,
    },
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.cmd {
        Cmd::Info { exe } => info(&load(&exe)?),
        Cmd::Extract { exe, out } => extract(&load(&exe)?, &out),
        Cmd::Probe(a) => {
            let pkg = load(&a.exe)?;
            let (_dev, _ufw, _status, _flash) = connect(&pkg, &a)?;
            println!(
                "\nProbe finished; nothing was written. The device is now running the RAM loader:"
            );
            println!("unplug it (and power it off) to return to normal operation.");
            Ok(())
        }
        Cmd::Flash { dev: a, yes, force } => flash(&load(&a.exe)?, &a, yes, force),
    }
}

fn load(exe: &Path) -> Result<Package> {
    let data = std::fs::read(exe).with_context(|| format!("reading {}", exe.display()))?;
    Package::from_exe(&data)
}

fn target_of(ufw: &Ufw) -> Option<Target> {
    let pid = ufw.product_id();
    if GUITAR_PIDS.contains(&pid.as_str()) {
        Some(Target::Guitar)
    } else if DONGLE_PIDS.contains(&pid.as_str()) {
        Some(Target::Dongle)
    } else {
        None
    }
}

fn allowed_pids(t: Target) -> &'static [&'static str] {
    match t {
        Target::Guitar => GUITAR_PIDS,
        Target::Dongle => DONGLE_PIDS,
    }
}

fn info(pkg: &Package) -> Result<()> {
    for (i, u) in pkg.ufws.iter().enumerate() {
        let t = target_of(u)
            .map(|t| format!("{t:?}").to_lowercase())
            .unwrap_or("unknown".into());
        println!(
            "Firmware #{i} ({t}): chip {}, {} bytes at file offset {:#x}, built for {}",
            u.chip,
            u.raw.len(),
            u.file_offset,
            u.product_id()
        );
        if let Some(v) = u.version_string() {
            println!("  script.ver: {v}");
        }
        for e in &u.entries {
            println!(
                "  {:<16} type {:#04x}  {:>7} bytes at {:#08x}  crc {:04x}",
                e.name,
                e.kind,
                e.data.len(),
                e.offset,
                e.crc
            );
        }
        for img in u.flash_images() {
            let prepared = img.prepare(u.blimit()?)?;
            println!(
                "  image {}: mode {:#04x}, pid {}, vid {}, needs {:#x} bytes of flash, writes {:#x} bytes",
                img.name,
                img.mode(),
                img.pid,
                img.vid,
                img.declared_size(),
                prepared.len()
            );
        }
    }
    for l in &pkg.loaders {
        if Some(l.resource_id) == loader_for_chip("br23").map(|x| x.0) {
            println!(
                "RAM loader for br23: resource {}, {} bytes, crc {:04x}",
                l.resource_id,
                l.data.len(),
                jl::crc16(&l.data)
            );
        }
    }
    println!(
        "({} loaders found in the embedded upgrade DLL)",
        pkg.loaders.len()
    );
    Ok(())
}

fn extract(pkg: &Package, out: &Path) -> Result<()> {
    std::fs::create_dir_all(out)?;
    for (i, u) in pkg.ufws.iter().enumerate() {
        let name = target_of(u)
            .map(|t| format!("{t:?}").to_lowercase())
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
    for l in &pkg.loaders {
        std::fs::write(out.join(format!("loader_{}.bin", l.resource_id)), &l.data)?;
    }
    println!("Wrote files to {}", out.display());
    Ok(())
}

fn pick_ufw(pkg: &Package, t: Target) -> Result<&Ufw> {
    pkg.ufws
        .iter()
        .find(|u| target_of(u) == Some(t))
        .with_context(|| format!("this updater contains no {t:?} firmware"))
}

fn wait_for_device(a: &DeviceArgs) -> Result<PathBuf> {
    if let Some(d) = &a.device {
        return Ok(d.clone());
    }
    let start = Instant::now();
    let mut told = false;
    loop {
        let c = scsi::find_uboot_devices();
        match c.len() {
            1 => {
                println!(
                    "Found {} ({} {})",
                    c[0].dev.display(),
                    c[0].vendor,
                    c[0].model
                );
                return Ok(c[0].dev.clone());
            }
            n if n > 1 => {
                bail!("several devices in update mode found ({c:?}); pick one with --device")
            }
            _ => {}
        }
        if !told {
            match a.target {
                Target::Guitar => println!(
                    "Waiting for the guitar in update mode:\n  1. Power it off (hold the CRKD Home button for 10 s).\n  2. Hold the Menu button and plug the USB-C cable into the guitar.\n  3. Release Menu once it is detected."
                ),
                Target::Dongle => println!(
                    "Waiting for the receiver in update mode: hold its Sync button and plug it into the PC."
                ),
            }
            told = true;
        }
        if start.elapsed() > Duration::from_secs(a.wait) {
            bail!("no device in update mode (SCSI model \"UBOOT1.00\") appeared");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Open the device, start the RAM loader, set up the session and read its status.
fn connect<'a>(
    pkg: &'a Package,
    a: &DeviceArgs,
) -> Result<(Device, &'a Ufw, proto::DeviceStatus, proto::FlashInfo)> {
    let ufw = pick_ufw(pkg, a.target)?;
    let path = wait_for_device(a)?;
    let mut dev = Device::new(scsi::ScsiDevice::open(&path)?);
    dev.verbose = a.verbose;

    let (vendor, product) = dev.scsi.inquiry()?;
    println!("INQUIRY: vendor \"{vendor}\", product \"{product}\"");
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
    println!(
        "Uploading RAM loader ({} bytes) to {load_addr:#x}...",
        loader.data.len()
    );
    dev.run_loader(&loader.data, &image0.isd_config_raw()?, load_addr)?;

    let mut tries = 0;
    loop {
        tries += 1;
        match dev.handshake() {
            Ok(()) => break,
            Err(e) if tries < 10 => {
                if a.verbose {
                    eprintln!("handshake failed ({e:#}), retrying");
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => return Err(e),
        }
    }
    println!("Encrypted session established.");

    let flash = dev.online_info()?;
    let buf = dev.usb_buffer_size().unwrap_or(0x200);
    println!(
        "Flash: type {:#x}, id {:#010x}, size {} KiB; USB buffer {buf} bytes",
        flash.flash_type,
        flash.flash_id,
        flash.flash_size / 1024
    );
    dev.authenticate(&ufw.auth_blob()?)?;
    let status = dev.status()?;
    println!(
        "Device firmware: product ID {}, vendor ID {}, layout {:#04x}",
        status.pid.as_deref().unwrap_or("(none/blank)"),
        status.vid.as_deref().unwrap_or("?"),
        status.mode
    );
    Ok((dev, ufw, status, flash))
}

fn flash(pkg: &Package, a: &DeviceArgs, yes: bool, force: bool) -> Result<()> {
    let (mut dev, ufw, status, flash) = connect(pkg, a)?;

    // Device product-ID check, as the official app does.
    let allowed = allowed_pids(a.target);
    match status.pid.as_deref() {
        Some(p) if allowed.contains(&p) => {}
        other if force => println!(
            "WARNING: device product ID {other:?} not in {allowed:?}; continuing (--force)"
        ),
        other => bail!(
            "device product ID {other:?} is not one this firmware is meant for ({allowed:?}); \
             check --target, or use --force if you are sure"
        ),
    }

    let images = ufw.flash_images();
    let want_mode = if status.mode == 0x01 { 0x01 } else { 0x10 };
    let img = images
        .iter()
        .find(|i| i.mode() == want_mode)
        .with_context(|| format!("firmware has no image for device layout {want_mode:#x}"))?;
    ensure!(
        img.declared_size() <= flash.flash_size,
        "image needs {:#x} bytes but flash is only {:#x}",
        img.declared_size(),
        flash.flash_size
    );
    let data = img.prepare(ufw.blimit()?)?;
    println!(
        "Ready to write {} ({} bytes, for {}) to the device.",
        img.name,
        data.len(),
        img.pid
    );

    if !yes {
        print!("Erase and reflash the device now? Do not unplug it during the update. [y/N] ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        if !line.trim().eq_ignore_ascii_case("y") {
            bail!("aborted; nothing was written");
        }
    }

    let mut last = u32::MAX;
    dev.write_image(&data, &flash, &mut |done, total| {
        let pct = (done as u64 * 100 / total as u64) as u32;
        if pct != last {
            last = pct;
            print!("\rUpdating... {pct:3}%");
            let _ = std::io::stdout().flush();
        }
    })?;
    println!();
    match dev.reset(2000) {
        Ok(_) => println!("Update complete. The device is restarting into the new firmware."),
        Err(e) => println!(
            "Update complete, but the restart command failed ({e:#}).\n\
             Unplug the device and power it on normally."
        ),
    }
    Ok(())
}

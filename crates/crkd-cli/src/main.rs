//! Command-line firmware updater for CRKD guitar controllers, using an
//! official CRKD guitar updater .exe as the source of the firmware.
//!
//! The Multi-platform guitar (JieLi AC695x, USB mass-storage boot mode) is
//! tested; the PlayStation and Xbox guitars (HID) are experimental.

mod console;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use crkd_core::firmware::loader_for_chip;
use crkd_core::hjz::HjzPackage;
use crkd_core::updater::{self, Connection, Target};
use crkd_core::{Package, jl, scsi};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Shown in --help and before talking to a device.
const NOTICE: &str =
    "Unofficial third-party tool, not affiliated with or endorsed by CRKD. Use at your own risk.";

#[derive(Parser)]
#[command(
    name = "crkd-updater",
    version,
    about = "Update CRKD guitar controller firmware from an official updater .exe",
    after_help = NOTICE
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum, Debug)]
enum TargetArg {
    /// The guitar controller itself (hold Menu while plugging in USB-C).
    Guitar,
    /// The wireless USB receiver (hold Sync while plugging in).
    Dongle,
}

impl From<TargetArg> for Target {
    fn from(t: TargetArg) -> Target {
        match t {
            TargetArg::Guitar => Target::Guitar,
            TargetArg::Dongle => Target::Dongle,
        }
    }
}

#[derive(clap::Args)]
struct DeviceArgs {
    /// Official updater executable to take the firmware from.
    exe: PathBuf,
    /// Which device to update.
    #[arg(long, value_enum, default_value = "guitar")]
    target: TargetArg,
    /// Device node: SCSI (e.g. /dev/sg2) for the Multi-platform guitar,
    /// hidraw (e.g. /dev/hidraw3) for PlayStation/Xbox guitars.
    /// Auto-detected if omitted.
    #[arg(long)]
    device: Option<PathBuf>,
    /// Seconds to wait for the device to appear.
    #[arg(long, default_value_t = 120)]
    wait: u64,
    /// Print every command sent.
    #[arg(long, short)]
    verbose: bool,
    /// Accept that support for the PlayStation and Xbox guitars is
    /// untested. Required with those updaters.
    #[arg(long)]
    untested: bool,
}

/// A loaded updater of either kind.
enum Loaded {
    /// Multi-platform guitar (JieLi).
    Multi(Package),
    /// PlayStation / Xbox guitars (HID).
    Console(HjzPackage),
}

fn load(exe: &std::path::Path) -> Result<Loaded> {
    let data = std::fs::read(exe).map_err(|e| anyhow::anyhow!("reading {}: {e}", exe.display()))?;
    if HjzPackage::is_hjz(&data) {
        Ok(Loaded::Console(HjzPackage::from_exe(&data)?))
    } else {
        Ok(Loaded::Multi(Package::from_exe(&data)?))
    }
}

/// Load a Multi-platform updater, for a command the console guitars lack.
fn multi(exe: &std::path::Path, command: &str) -> Result<Package> {
    match load(exe)? {
        Loaded::Multi(pkg) => Ok(pkg),
        Loaded::Console(_) => {
            bail!("`{command}` is only available for the Multi-platform guitar and its receiver")
        }
    }
}

/// Print the fret neck update steps (after a guitar update).
fn print_neck_steps() {
    println!("\n{}:", updater::NECK_UPDATE_TITLE);
    for (i, s) in updater::NECK_UPDATE_STEPS.iter().enumerate() {
        println!("  {}. {s}", i + 1);
    }
    println!("{}", updater::NECK_UPDATE_NOTE);
}

/// Ask a yes/no question on the terminal; true for "y".
fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().eq_ignore_ascii_case("y"))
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
    /// Compare the firmware on a device with the one in the updater.
    /// Read-only: nothing is erased or written to flash.
    Verify(DeviceArgs),
    /// Save the device's whole flash, including the settings stored outside
    /// the firmware, to a file. Read-only: nothing is erased or written.
    Backup {
        #[command(flatten)]
        dev: DeviceArgs,
        /// File to write. Must not exist yet.
        #[arg(short, long)]
        out: PathBuf,
        /// Read every sector two bytes at a time, instead of confirming
        /// blank sectors and sectors identical to the updater's firmware by
        /// checksum. Much slower.
        #[arg(long)]
        exact: bool,
    },
    /// Check that erasing, writing and verifying work on this device, using
    /// one blank sector outside the firmware, which is left blank again.
    Selftest {
        #[command(flatten)]
        dev: DeviceArgs,
        /// Don't ask for confirmation.
        #[arg(long, short)]
        yes: bool,
    },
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
    if !matches!(cli.cmd, Cmd::Info { .. } | Cmd::Extract { .. }) {
        eprintln!("Note: {NOTICE}\n");
    }
    match cli.cmd {
        Cmd::Info { exe } => match load(&exe)? {
            Loaded::Multi(pkg) => info(&pkg),
            Loaded::Console(pkg) => console::info(&pkg),
        },
        Cmd::Extract { exe, out } => match load(&exe)? {
            Loaded::Multi(pkg) => {
                pkg.extract_to(&out)?;
                println!("Wrote files to {}", out.display());
                Ok(())
            }
            Loaded::Console(pkg) => console::extract(&pkg, &out),
        },
        Cmd::Probe(a) => {
            let pkg = match load(&a.exe)? {
                Loaded::Multi(pkg) => pkg,
                Loaded::Console(pkg) => return console::probe(&pkg, &a),
            };
            connect(&pkg, &a)?;
            println!(
                "\nProbe finished; nothing was written. The device is now running the RAM loader:"
            );
            println!("unplug it (and power it off) to return to normal operation.");
            Ok(())
        }
        Cmd::Verify(a) => verify(&multi(&a.exe, "verify")?, &a),
        Cmd::Backup { dev: a, out, exact } => backup(&multi(&a.exe, "backup")?, &a, &out, exact),
        Cmd::Selftest { dev: a, yes } => selftest(&multi(&a.exe, "selftest")?, &a, yes),
        Cmd::Flash { dev: a, yes, force } => match load(&a.exe)? {
            Loaded::Multi(pkg) => flash(&pkg, &a, yes, force),
            Loaded::Console(pkg) => console::flash(&pkg, &a, yes),
        },
    }
}

fn info(pkg: &Package) -> Result<()> {
    for (i, u) in pkg.ufws.iter().enumerate() {
        let t = pkg.target_of(u).map(|t| t.name()).unwrap_or("unknown");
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
            let t = Target::from(a.target);
            println!(
                "Waiting for the {} in update mode:",
                t.to_string().to_lowercase()
            );
            for (i, step) in t.instructions().iter().enumerate() {
                println!("  {}. {step}", i + 1);
            }
            told = true;
        }
        if start.elapsed() > Duration::from_secs(a.wait) {
            bail!("no device in update mode (SCSI model \"UBOOT1.00\") appeared");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn connect<'a>(pkg: &'a Package, a: &DeviceArgs) -> Result<Connection<'a>> {
    let path = wait_for_device(a)?;
    updater::connect(pkg, a.target.into(), &path, a.verbose, &mut |m| {
        println!("{m}")
    })
}

fn flash(pkg: &Package, a: &DeviceArgs, yes: bool, force: bool) -> Result<()> {
    let mut conn = connect(pkg, a)?;
    if let Some(w) = conn.check_product(force)? {
        println!("WARNING: {w} (--force)");
    }
    let plan = conn.plan()?;
    println!(
        "Ready to write {} ({} bytes, for {}) to the device.",
        plan.image_name,
        plan.data.len(),
        plan.pid
    );

    if !yes
        && !confirm("Erase and reflash the device now? Do not unplug it during the update. [y/N] ")?
    {
        bail!("aborted; nothing was written");
    }

    let mut last = u32::MAX;
    conn.write(&plan, &mut |done, total| {
        let pct = (done as u64 * 100 / total as u64) as u32;
        if pct != last {
            last = pct;
            print!("\rUpdating... {pct:3}%");
            let _ = std::io::stdout().flush();
        }
    })?;
    println!();
    match conn.restart() {
        Ok(_) => println!("Update complete. The device is restarting into the new firmware."),
        Err(e) => println!(
            "Update complete, but the restart command failed ({e:#}).\n\
             Unplug the device and power it on normally."
        ),
    }
    if conn.target == Target::Guitar {
        print_neck_steps();
    }
    Ok(())
}

const LOADER_NOTE: &str = "The device is now running the RAM loader: unplug it (and power it off) \
                           to return to normal operation.";

/// A progress callback that prints `label` and a percentage.
fn percent(label: &'static str) -> impl FnMut(u32, u32) {
    let mut last = u32::MAX;
    move |done, total| {
        let pct = (done as u64 * 100 / total.max(1) as u64) as u32;
        if pct != last {
            last = pct;
            print!("\r{label}... {pct:3}%");
            let _ = std::io::stdout().flush();
        }
    }
}

fn verify(pkg: &Package, a: &DeviceArgs) -> Result<()> {
    let mut conn = connect(pkg, a)?;
    if let Some(w) = conn.check_product(true)? {
        println!("WARNING: {w}");
    }
    let plan = conn.plan()?;
    let bad = conn.verify(&plan, &mut percent("Comparing"))?;
    println!();
    if bad.is_empty() {
        println!(
            "MATCH: the device holds exactly {} ({} bytes, {}).",
            plan.image_name,
            plan.data.len(),
            plan.pid
        );
    } else {
        let bytes: u32 = bad.iter().map(|(s, e)| e - s).sum();
        println!(
            "DIFFERENT: {bytes} of {} bytes, in {} range(s), differ from {} ({}):",
            plan.data.len(),
            bad.len(),
            plan.image_name,
            plan.pid
        );
        for (s, e) in &bad {
            println!("  {s:#08x}..{e:#08x}");
        }
        println!("This is expected if the device runs another firmware version.");
    }
    println!("\nNothing was written. {LOADER_NOTE}");
    Ok(())
}

fn backup(pkg: &Package, a: &DeviceArgs, out: &std::path::Path, exact: bool) -> Result<()> {
    if out.exists() {
        bail!("{} already exists; not overwriting it", out.display());
    }
    let mut conn = connect(pkg, a)?;
    // The firmware the device is expected to hold only speeds things up;
    // every sector is checked against the device either way.
    let expected = conn.plan().map(|p| p.data).unwrap_or_default();
    let (data, sum) = conn.backup(&expected, exact, &mut percent("Reading"))?;
    println!();
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(out)
        .map_err(|e| anyhow::anyhow!("creating {}: {e}", out.display()))?;
    f.write_all(&data)?;
    f.sync_all()?;
    give_to_sudo_user(&f);
    println!(
        "Sectors: {} identical to the updater's firmware, {} blank, {} read two bytes at a time.",
        sum.image,
        sum.blank,
        sum.read.len()
    );
    if !exact && !sum.read.is_empty() {
        let list: Vec<String> = sum.read.iter().map(|a| format!("{a:#x}")).collect();
        println!(
            "Data that is not part of the firmware (settings, or another firmware version) \
             is at: {}",
            list.join(", ")
        );
    }
    println!(
        "Backup complete: {} bytes written to {}.",
        data.len(),
        out.display()
    );
    println!("\nNothing was written to the device. {LOADER_NOTE}");
    Ok(())
}

/// Under sudo, hand a file we created to the user who ran sudo, so the
/// owner-only backup is not left readable by root alone. Best effort.
fn give_to_sudo_user(f: &std::fs::File) {
    let id = |name| std::env::var(name).ok()?.parse::<u32>().ok();
    if let (Some(uid), Some(gid)) = (id("SUDO_UID"), id("SUDO_GID")) {
        let _ = std::os::unix::fs::fchown(f, Some(uid), Some(gid));
    }
}

fn selftest(pkg: &Package, a: &DeviceArgs, yes: bool) -> Result<()> {
    let mut conn = connect(pkg, a)?;
    if let Some(w) = conn.check_product(true)? {
        println!("WARNING: {w}");
    }
    let plan = conn.plan()?;
    println!(
        "This erases and writes one blank 4 KiB sector outside the firmware, then erases it \
         again. The firmware and the device's settings are not touched."
    );
    if !yes && !confirm("Run the test now? [y/N] ")? {
        bail!("aborted; nothing was written");
    }
    conn.selftest(&plan, &mut |m| println!("{m}"))?;
    println!("Self-test passed: erase, write and verify work on this device.");
    println!("\n{LOADER_NOTE}");
    Ok(())
}

//! Command-line firmware updater for CRKD guitar controllers (JieLi AC695x
//! based), using an official CRKD guitar updater .exe as the source of the firmware.

use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use crkd_core::firmware::loader_for_chip;
use crkd_core::updater::{self, Connection, Target, load_exe, target_of};
use crkd_core::{Package, jl, scsi};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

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
        Cmd::Info { exe } => info(&load_exe(&exe)?),
        Cmd::Extract { exe, out } => {
            load_exe(&exe)?.extract_to(&out)?;
            println!("Wrote files to {}", out.display());
            Ok(())
        }
        Cmd::Probe(a) => {
            let pkg = load_exe(&a.exe)?;
            connect(&pkg, &a)?;
            println!(
                "\nProbe finished; nothing was written. The device is now running the RAM loader:"
            );
            println!("unplug it (and power it off) to return to normal operation.");
            Ok(())
        }
        Cmd::Flash { dev: a, yes, force } => flash(&load_exe(&a.exe)?, &a, yes, force),
    }
}

fn info(pkg: &Package) -> Result<()> {
    for (i, u) in pkg.ufws.iter().enumerate() {
        let t = target_of(u).map(|t| t.name()).unwrap_or("unknown");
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
    Ok(())
}

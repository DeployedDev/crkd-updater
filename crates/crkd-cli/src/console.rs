//! Experimental support for the CRKD PlayStation and Xbox guitars and
//! their receivers (the HID-based "console" updaters).

use crate::{DeviceArgs, TargetArg, confirm};
use anyhow::{Result, bail};
use crkd_core::hjz::HjzPackage;
use crkd_core::hjz_proto::{self, Found, Plan};
use std::cell::Cell;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

pub const DISCLAIMER: &str = "\
Support for the CRKD PlayStation and Xbox guitars and their receivers is
EXPERIMENTAL and UNTESTED: it was written from a reading of CRKD's Windows
updater and has never been run against a real device. It may fail part-way
and leave the device needing CRKD's official updater (on Windows) to
recover. Use it at your own risk.";

fn require_ack(a: &DeviceArgs) -> Result<()> {
    if !a.untested {
        bail!("{DISCLAIMER}\n\nTo go ahead anyway, add --untested.");
    }
    eprintln!("WARNING: {DISCLAIMER}\n");
    Ok(())
}

pub fn info(pkg: &HjzPackage) -> Result<()> {
    println!("CRKD console guitar updater (experimental, untested support)");
    for v in &pkg.variants {
        println!("{} [{}] ({}):", v.display, v.name, v.family);
        for (i, c) in v.chips.iter().enumerate() {
            match pkg.image(c.id) {
                Some(img) => println!(
                    "  chip {}: id {:#05x}, update-mode USB ID {:04x}:{:04x}, image rev {:#x}, {} chunks of {:#x} at {:#x}",
                    i + 1,
                    c.id,
                    c.vid,
                    c.pid,
                    img.revision(),
                    img.chunk_count(),
                    img.chunk_size(),
                    img.base()
                ),
                None => println!("  chip {}: id {:#05x}: no image!", i + 1, c.id),
            }
        }
    }
    println!("({} firmware images in the updater)", pkg.images.len());
    Ok(())
}

pub fn extract(pkg: &HjzPackage, out: &Path) -> Result<()> {
    let images = out.join("images");
    std::fs::create_dir_all(&images)?;
    for img in &pkg.images {
        std::fs::write(images.join(format!("{:04x}.bin", img.id())), &img.raw)?;
    }
    for v in &pkg.variants {
        let dir = out.join(&v.name);
        std::fs::create_dir_all(&dir)?;
        for (i, c) in v.chips.iter().enumerate() {
            if let Some(img) = pkg.image(c.id) {
                std::fs::write(
                    dir.join(format!("chip{}_{:04x}.bin", i + 1, c.id)),
                    &img.raw,
                )?;
            }
        }
    }
    println!("Wrote files to {}", out.display());
    Ok(())
}

fn wanted(a: &DeviceArgs, plan: &Plan) -> bool {
    plan.variant.is_dongle() == (a.target == TargetArg::Dongle)
}

/// Wait for exactly one device of the requested kind in update mode.
fn wait_for_device(pkg: &HjzPackage, a: &DeviceArgs) -> Result<(Found, Plan)> {
    let start = Instant::now();
    let mut told = false;
    loop {
        let (found, errors) = hjz_proto::scan(pkg);
        if a.verbose {
            for (info, e) in &errors {
                eprintln!("  {}: {e:#}", info.dev.display());
            }
        }
        let mut matches = Vec::new();
        for f in found {
            if a.device.as_ref().is_some_and(|d| *d != f.info.dev) {
                continue;
            }
            let plan = hjz_proto::plan(pkg, &f)?;
            if wanted(a, &plan) {
                matches.push((f, plan));
            } else {
                println!(
                    "Ignoring {} ({}): not a {}; use --target {}",
                    f.info.dev.display(),
                    plan.variant.display,
                    if a.target == TargetArg::Dongle {
                        "receiver"
                    } else {
                        "guitar"
                    },
                    if plan.variant.is_dongle() {
                        "dongle"
                    } else {
                        "guitar"
                    },
                );
            }
        }
        match matches.len() {
            1 => return Ok(matches.remove(0)),
            0 => {}
            n => bail!("{n} matching devices are in update mode; connect only one"),
        }
        if !told {
            match a.target {
                TargetArg::Guitar => println!(
                    "Waiting for the guitar in update mode:\n  \
                     1. Power it off (hold the CRKD Home button).\n  \
                     2. Hold the Menu button and plug the USB-C cable into the guitar.\n  \
                     3. Release Menu once it is detected."
                ),
                TargetArg::Dongle => println!(
                    "Waiting for the receiver in update mode: hold its Sync button and plug it in."
                ),
            }
            told = true;
        }
        if start.elapsed() > Duration::from_secs(a.wait) {
            bail!("no device in update mode appeared");
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn describe(f: &Found, plan: &Plan) {
    println!(
        "Found {} ({:04x}:{:04x}): {} [{}], chip {:#05x}, protocol version {:#06x} ({:?}), extra {:04x?}",
        f.info.dev.display(),
        f.info.vid,
        f.info.pid,
        plan.variant.display,
        plan.variant.name,
        f.id.id,
        f.id.version,
        f.id.protocol(),
        f.id.extra
    );
    if !plan.is_fresh() {
        println!(
            "The device is at chip {} of {}, so an earlier update stopped part-way. \
             Could be any of: {}.",
            plan.start + 1,
            plan.variant.chips.len(),
            plan.candidates.join(", ")
        );
    }
}

pub fn probe(pkg: &HjzPackage, a: &DeviceArgs) -> Result<()> {
    require_ack(a)?;
    let (f, plan) = wait_for_device(pkg, a)?;
    describe(&f, &plan);
    println!(
        "\nProbe finished; only the ID query was sent. Unplug the device to leave update mode."
    );
    Ok(())
}

pub fn flash(pkg: &HjzPackage, a: &DeviceArgs, yes: bool) -> Result<()> {
    require_ack(a)?;
    let (f, plan) = wait_for_device(pkg, a)?;
    describe(&f, &plan);
    println!("Will update:");
    for c in plan.chips() {
        let img = pkg.image(c.id).expect("checked when loading");
        println!(
            "  chip {:#05x}: image rev {:#x}, {} bytes",
            c.id,
            img.revision(),
            img.total()
        );
    }
    if !yes
        && !confirm(
            "Erase and reflash the device now, with untested code? Do not unplug it during the update. [y/N] ",
        )?
    {
        bail!("aborted; nothing was written");
    }
    let last = Cell::new(u32::MAX);
    let r = hjz_proto::update(
        pkg,
        &plan,
        &f,
        &mut |done, total| {
            let pct = done * 100 / total.max(1);
            if pct != last.get() {
                last.set(pct);
                print!("\rUpdating... {pct:3}%");
                let _ = std::io::stdout().flush();
            }
        },
        &mut |m| {
            if last.get() != u32::MAX {
                println!();
            }
            println!("{m}");
            last.set(u32::MAX);
        },
    );
    println!();
    r?;
    println!("Update complete. The device should restart into the new firmware.");
    if !plan.variant.is_dongle() {
        println!(
            "\nThe guitar body now carries the fret neck firmware. To update the neck:\n  \
             1. Power off the guitar, unplug the USB cable and the receiver.\n  \
             2. Hold Green, Yellow and Orange and power the guitar on with the CRKD Home button.\n  \
             3. Wait for the LEDs to show the update has finished."
        );
    }
    Ok(())
}

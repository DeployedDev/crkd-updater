# CRKD Guitar Firmware Updater for Linux

> This is a fork of [anpage/crkd-updater](https://github.com/anpage/crkd-updater). It adds read-only `verify` and `backup` commands, a `selftest`, product-ID lists read from the updater, and more retries. `verify` and `backup` have been run on a real guitar; `selftest` and the retry changes have not. See [Reading the flash back](#reading-the-flash-back-cratescrkd-coresrcreadbackrs).

Updates the firmware of the CRKD Multi-platform guitar controller and its wireless receiver from Linux, with a graphical or a command-line tool. It doesn't include any firmware, but extracts it from the official Windows installers.

The PlayStation and Xbox guitars have experimental, untested support in the command-line tool only; see [PlayStation and Xbox guitars](#playstation-and-xbox-guitars-experimental-untested).

It has been tested with the v3.3 firmware on a Multi-platform guitar and its wireless receiver. A failed flash should leave the device in USB boot mode where you can retry, but there is no guarantee.

> [!WARNING]
> **This is an unofficial, third-party tool.** It is not made, endorsed or supported by CRKD, and is not affiliated with CRKD in any way; it was written independently by studying CRKD's public Windows updaters. Use it at your own risk. If something goes wrong, CRKD's official updater on Windows is the supported way to recover. CRKD, PlayStation and Xbox are trademarks of their respective owners.

## Usage

Download the x86_64 Linux archive from the latest [GitHub release](../../releases) and unpack it. To build from source instead, run

```sh
cargo build --release
```

and take the tools from `target/release/`.

### Device access

Both tools need read/write access to the device node. Either run the CLI as root (not recommended) or install the udev rule:

```sh
sudo cp 70-crkd-updater.rules /etc/udev/rules.d/
sudo udevadm control --reload
```

If a device is already plugged in, replug it.

### Putting a device into update mode

- **Guitar:**
  1. Power the guitar off by holding the CRKD Home button for 10 s.
  2. Plug the USB-A end of the cable into the PC.
  3. Hold **Menu**/**Start** and plug the USB-C end into the guitar.
  4. Release the button once it is detected.
- **Receiver:** hold **Sync** while you plug it in.

In update mode the device shows up as a USB mass-storage device (`/dev/sgN` or `/dev/sdX`).

### Graphical updater

<p>
  <img src="docs/screenshots/devices.png" width="32%" alt="Guitar and receiver detected in update mode, guitar selected">
  <img src="docs/screenshots/updating.png" width="32%" alt="Update in progress">
  <img src="docs/screenshots/neck-update.png" width="32%" alt="Fret neck update steps shown after a guitar update">
</p>

```sh
./crkd-updater-gui [crkd-guitar-multi-updater-v3.3.exe]
```

Choose the official updater .exe file, then put the guitar, the receiver, or both into update mode and plug them in.

The GUI identifies each device it detects and offers to update the one you select.

### Command line

```sh
# list firmware in the .exe
./crkd-updater info    crkd-guitar-multi-updater-v3.3.exe
# extract firmware files
./crkd-updater extract crkd-guitar-multi-updater-v3.3.exe -o out
# connect and read status
./crkd-updater probe   crkd-guitar-multi-updater-v3.3.exe
# compare the device's firmware with the updater's; writes nothing
./crkd-updater verify  crkd-guitar-multi-updater-v3.3.exe
# save the whole flash, settings included, to a file; writes nothing
./crkd-updater backup  crkd-guitar-multi-updater-v3.3.exe -o guitar-flash.bin
# try erase/write/verify on one blank sector outside the firmware
./crkd-updater selftest crkd-guitar-multi-updater-v3.3.exe
# update the guitar
./crkd-updater flash   crkd-guitar-multi-updater-v3.3.exe
# update the wireless receiver
./crkd-updater flash   crkd-guitar-multi-updater-v3.3.exe --target dongle
```

`verify`, `backup` and `selftest` take `--target dongle` like `flash`, and are for the Multi-platform guitar and its receiver only.

Options (`--force` applies to `flash` only, `--yes` to `flash` and `selftest`):

- `--device`: specify a device (e.g. `/dev/sg2`)
- `--wait <s>`: how long to wait for the device to appear (default 120 s).
- `-v`: print every command sent.
- `--yes`: skip the confirmation prompt.
- `--force`: skip the product-ID check.
- `--exact` (`backup` only): read every sector two bytes at a time; see [Reading the flash back](#reading-the-flash-back-cratescrkd-coresrcreadbackrs).

### After updating a guitar

The guitar body carries the new fret neck firmware and installs it into the neck itself. After a guitar update, follow the steps from [CRKD's v3 update guide](https://crkd.gg/blogs/news/v3-guitar-controller-firmware-update-multi-platform-xbox-editions):

1. Let the guitar start up normally on its new firmware, so the body can detect which neck (OG or SOLO) is attached.
2. Power the guitar off, then unplug the USB-C cable and the wireless receiver.
3. With the guitar off, hold the Green, Yellow and Orange frets and power it on with the CRKD Home button.
4. The LEDs flash blue, then green, when the neck update is complete.
5. If you use more than one neck, repeat these steps with each of them attached.

CRKD also recommends recalibrating the guitar in your games afterwards.

## PlayStation and Xbox guitars (experimental, untested)

> This support has never been run against a real device. It was written from a reading of CRKD's Windows updaters, with no USB capture to check it against. It may fail part-way, or leave the device needing CRKD's official updater on Windows to recover. Use it at your own risk. Reports from anyone who tries it, successful or not, are very welcome.

CRKD's console updaters (`crkd-guitar-ps-updater-*.exe`, `crkd-guitar-xbox-updater-*.exe`) work differently from the Multi-platform one. They update the device over USB HID through a vendor library (`HJZApp.dll`). Both updaters carry firmware for all eight variants: the Xbox guitar in black, blue and green, the PlayStation guitar in black and red, and the three receivers (Xbox black, Xbox green, PlayStation). The Xbox updater has older PlayStation guitar firmware.

Only the command-line tool supports them, and `probe` and `flash` refuse to run without `--untested`:

```sh
# variants, chips and images
./crkd-updater info  crkd-guitar-xbox-updater-v3.2.exe
 # ID query only; writes nothing
./crkd-updater probe crkd-guitar-xbox-updater-v3.2.exe --untested
# guitar
./crkd-updater flash crkd-guitar-xbox-updater-v3.2.exe --untested
# receiver
./crkd-updater flash crkd-guitar-xbox-updater-v3.2.exe --untested --target dongle
```

Put the device into update mode the same way as the Multi-platform guitar; see [Putting a device into update mode](#putting-a-device-into-update-mode).

## How it works

### Firmware extraction (`crates/crkd-core/src/firmware.rs`)

The official Windows updater is a Tauri app. It embeds two JieLi UFW containers (guitar and receiver) and a JieLi upgrade DLL. The tool finds the containers by scanning for a valid UFW header.

In the UFW containers:

- The header and entry table use the JieLi "ENC" LFSR cipher (key `0xffff`), with CRC16/XMODEM checksums.
- `isd_config.ini`, `script.ver` and `blimit.bin` are additionally encrypted. Their key comes from the first 32 bytes of `tail.bin`.
- `blimit.bin` holds a `JLDGAUTH` record. Its values are patched into the image trailer.

The tool also finds the embedded DLL by scanning, and reads its `LOADER` PE resources:

- Each loader is obfuscated and wrapped in a `JLFV` container.
- The br23 (AC695x) RAM loader is resource 104. It runs at `0x12000`.

To prepare the flash image, the tool does what the DLL does:

1. Write a 16-byte trailer (`"dll\0" "15" …`) into the image.
2. Copy the application into the second app slot (`app_dir_head2`).

For the v3.3 updater, `info` reports:

|               | Guitar          | Receiver                                                    |
| ------------- | --------------- | ----------------------------------------------------------- |
| Firmware      | `P26_14F5_001H` | `JTA_5DL09_001D`                                            |
| Image written | 0xC6000 bytes   | 0x34000 bytes (`flash.bin`) or 0x33000 bytes (`flash2.bin`) |

The receiver image is chosen from the layout the device reports.

### Protocol (`crates/crkd-core/src/proto.rs`, `scsi.rs`)

The tool talks to the device with vendor SCSI commands over SG_IO, as the DLL does:

1. **INQUIRY.** The product must be `UBOOT1.00`. The vendor gives the chip, e.g. `BR23`.
2. **Upload the RAM loader.** The loader, with the image's raw `isd_config` appended, is written to RAM with `FB 06` in 512-byte chunks. Each chunk is read back with `FD 07` and checked. `FB 08` then starts the loader.
3. **Session handshake (`F5 01`)**
   - Both sides exchange 8 random bytes.
   - Session key = AES-128-ECB(nonce, `"jielikeji2010ipo"`), then put through ENC.
   - From then on, every CDB is obfuscated: a sequence counter, a CRC-8/MAXIM byte, then ENC.
   - Data is encrypted per 16-byte block: AES-CBC with an IV derived from the block offset, plus ENC keyed by the nonce CRC.
4. **Device queries**
   - `FC 0A`: flash ID and size.
   - `FC 14`: USB buffer size.
   - `FC 85`: authenticate with the CRC16 of `tail.bin` bytes 0–31, followed by those bytes.
   - `FC 86`: status block, which holds the product ID and image layout currently on the device.
5. **Write**
   1. Back up the header to `0x1000`.
   2. Erase sector 0 first.
   3. Erase the rest with `FB 01` (4 KiB) or `FB 42` (256 B). Each erase is checked by CRC with `FC 13`, and repeated up to three times if the check fails.
   4. Write with `FB 04` from the end of the image down to `0x2000`.
   5. Write sectors 0 and 1 last.
   6. Verify every 4 KiB with `FC 13`. On a mismatch, repeat the whole write (up to 5 retries).
   7. Reset with `FC 0C`.

As a safety check, the device's product ID must be one the official app accepts for that firmware:

- Guitar: `P20_4A05_001H`, `P26_0DF0_001H`, `P26_T010_001H`, `P26_13F4_001H`, `P26_14F5_001H`
- Receiver: `JTA_5DL09_001D`

Product IDs change between firmware releases. Besides this built-in list, the tool reads the lists stored in the updater `.exe` itself (IDs packed back to back), and adds any list that shares an ID with a built-in one. A newer updater whose firmware has a new ID should therefore work without a code change, as long as it stores its list the same way.

### Reading the flash back (`crates/crkd-core/src/readback.rs`)

The RAM loader has no flash read command: `FD 05`, which other JieLi loaders provide, is refused with "invalid field in CDB", and so is the `FC 09` read-out unlock. But `FC 13` returns the CRC-16 of any region, however small, and the CRC-16 of a two-byte region identifies those two bytes. The read-only commands are built on that:

- `verify` compares each 4 KiB of the prepared image with the device's CRC and lists the ranges that differ.
- `backup` reconstructs the whole flash. A sector that is blank, or identical to the updater's firmware, is confirmed with 17 checksums (the sector and each of its 256-byte pages) and taken from that data. Any other sector is read two bytes at a time, 2048 queries. Every sector is then checked against the device's CRC of the whole sector. `--exact` reads every sector pair by pair, about 525,000 queries for a 1 MiB flash.
- `selftest` picks the highest blank sector above the firmware (never the last sector of the flash), erases it, writes 0x40 bytes and verifies, erases, writes a full sector and verifies, and erases it again.

On a Multi-platform guitar with the v3.3 firmware, the flash holds data outside the firmware image in three sectors, `0xe2000`, `0xe3000` and `0xfa000`; presumably settings, pairing or calibration. `flash` does not touch them, and they are not in any updater, so a backup is the only copy.

There is no `restore` command yet.

`verify` and `backup` have been run on a real Multi-platform guitar with the v3.3 firmware: `verify` reported a match, and the backup was byte-identical to one made independently with a separate tool using the same method. `selftest` has not yet been run on hardware in this tool; the same steps were, with that separate tool.

### Identifying devices in the GUI

The GUI has to start the RAM loader before it knows whether a device is a guitar or a receiver, so it uses the guitar firmware's loader settings for both. In the v3.3 updater these differ from the receiver's only in the brown-out voltage threshold (2.6 V vs 2.3 V), which doesn't matter on USB power. The receiver has been identified this way on real hardware.

### PlayStation and Xbox guitars (HID)

As far as the updater shows, it works like this:

- A device has two or three chips, each with its own firmware image. In update mode each chip appears as a HID device with the USB ID `2f24:0001`, `0351:0001` or `3651:0001`, and answers an ID query with its chip ID. The tool works out the variant from the first chip's ID.
- Each image is a header, a per-chunk checksum table, an encrypted payload and an MD5. The tool sends each 1 KiB chunk as 16 raw 64-byte reports and checks the device's checksum for it. The chunk holding the vector table is written last. There are three protocol versions, chosen by the version the device reports.
- After one chip is done, the device re-enumerates as the next chip; the tool waits up to 30 s for it.

The code is in `crates/crkd-core/src/hjz.rs` (firmware), `hjz_proto.rs` (protocol) and `hidraw.rs` (transport). The protocol code is tested against a simulated device, which checks the packet layouts and their order but not whether a real device behaves this way.

## Limitations

Only the JieLi br23 (AC695x) RAM loader is wired up, which is the chip both Multi-platform images target.

## Development

The project is a Cargo workspace with three crates:

- `crates/crkd-core`: the library. Firmware extraction, ciphers, the SCSI transport, the protocol, flash read-back, and a high-level `updater` module (`connect` → `check_product` → `plan` → `write` → `restart`, plus `verify`, `backup` and `selftest`) that both front ends use.
- `crates/crkd-cli`: the command-line tool, `crkd-updater`.
- `crates/crkd-gui`: a graphical updater built with iced, `crkd-updater-gui`.

Run the tests with:

```sh
cargo test --workspace
```

Tests named `exe_*` check against CRKD's official updaters. To run them, place `crkd-guitar-multi-updater-v3.3.exe`, `crkd-guitar-ps-updater-v2.4.0.exe` and `crkd-guitar-xbox-updater-v3.2.exe` in the workspace root; they skip themselves when the files are missing. The files are git-ignored, since they contain vendor firmware. CI (`.github/workflows/ci.yml`) runs `cargo fmt --check`, clippy with warnings as errors, and the tests other than `exe_*`. It then builds release binaries and uploads them as a workflow artifact (a tarball, kept for 30 days), so every push has a build to try.

To make a release, set the version in the workspace `Cargo.toml`, then push a matching tag: `git tag -m "crkd-updater 0.1.0" v0.1.0 && git push origin v0.1.0`. `.github/workflows/release.yml` builds the binaries on Ubuntu 22.04, so they run on most current distributions, and attaches them with a `SHA256SUMS` file to a draft release. Review the draft on GitHub, then publish it.

## AI Disclaimer

LLMs were used to study the official updater and packet dumps, as well as write the unit tests, some of the code, and this README.

## License

Copyright (C) 2026 the crkd-updater contributors.

This program is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. See [LICENSE](LICENSE) for the full text.

This license covers this project's code only. The firmware and RAM loaders it extracts from the official CRKD guitar updater belong to their owners and are not covered by it.

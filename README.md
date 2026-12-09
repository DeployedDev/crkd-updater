# crkd-updater

A Linux firmware updater for the CRKD Multi-platform guitar controller and its wireless receiver. These devices use a JieLi AC695x chip. The tool does not ship any firmware. It takes it from an official CRKD Multi-platform guitar updater, e.g. `crkd-guitar-multi-updater-v3.3.exe`.

**The PlayStation and Xbox guitars are not supported.** Their updaters (e.g. `crkd-guitar-ps-updater-v2.4.0.exe`, `crkd-guitar-xbox-updater-v3.2.exe`) contain no JieLi firmware. They update the guitar over USB HID through a different vendor library (`HJZAppDLL`), probably for a different chip. Both tools recognise these updaters and say they are unsupported.

> **Status:** tested with the v3.3 updater on a CRKD Multi-platform guitar (product ID `P26_14F5_001H`) and its wireless receiver (`JTA_5DL09_001D`). Both flashed successfully and restarted into working firmware. The guitar protocol also matches a USB capture of the official updater byte for byte. A failed flash should leave the device in USB boot mode, where you can retry, but there is no guarantee.

## Layout

The project is a Cargo workspace with three crates:

- `crates/crkd-core`: the library. Firmware extraction, ciphers, the SCSI transport, the protocol, and a high-level `updater` module (`connect` → `check_product` → `plan` → `write` → `restart`) that both front ends use.
- `crates/crkd-cli`: the command-line tool, `crkd-updater`.
- `crates/crkd-gui`: a graphical updater built with iced, `crkd-updater-gui`.

## Usage

```sh
cargo build --release
```

### Graphical updater

```sh
./target/release/crkd-updater-gui [crkd-guitar-multi-updater-v3.3.exe]
```

Choose the official updater .exe (it is picked up automatically if one is in the current directory, or given as an argument), then put the guitar, the receiver, or both into update mode and plug them in.

The GUI identifies every device it detects: it starts the RAM loader, authenticates and reads the product ID, but writes nothing. It lists only the devices it found, labelled guitar or receiver, and offers to update the selected one. It refuses to do anything while a device is still being identified, while a device could not be identified or opened, or when two guitars or two receivers are connected. There is no product-ID override. A device that has been identified stays in RAM-loader mode, so replug it if you decide not to update it.

To identify a device, the GUI has to start the loader before it knows the device type. It uses the guitar firmware's loader settings for this. In the v3.3 updater they differ from the receiver's only in the brown-out voltage threshold (2.6 V vs 2.3 V), which doesn't matter on USB power. The receiver has been identified this way on real hardware.

### Command line

```sh
B=./target/release/crkd-updater

$B info    crkd-guitar-multi-updater-v3.3.exe           # list firmware in the .exe
$B extract crkd-guitar-multi-updater-v3.3.exe -o out    # dump decrypted parts
$B probe   crkd-guitar-multi-updater-v3.3.exe           # connect, read status; writes nothing
$B flash   crkd-guitar-multi-updater-v3.3.exe           # update the guitar
$B flash   crkd-guitar-multi-updater-v3.3.exe --target dongle
```

### Device access

Both tools need read/write access to the device node. Either run them as root (`sudo`; awkward for the GUI on Wayland), or install the udev rule once, which gives the logged-in user access while a device is in update mode:

```sh
sudo cp contrib/70-crkd-updater.rules /etc/udev/rules.d/
sudo udevadm control --reload
```

Then replug the device.

**Putting the device into update mode** (instructions from the official app):

- **Guitar:**
  1. Power the guitar off by holding the CRKD Home button for 10 s.
  2. Plug the USB-A end of the cable into the PC.
  3. Hold **Menu** and plug the USB-C end into the guitar.
  4. Release Menu once it is detected.
- **Receiver:** hold **Sync** while you plug it in.

In update mode the device shows up as a USB mass-storage device. Its SCSI model is `UBOOT1.00`, and it appears as `/dev/sgN` / `/dev/sdX`. The tool finds it through sysfs; pass `--device` to choose one yourself.

**Command-line options:**

- `--device`: choose the device node yourself.
- `--wait <s>`: how long to wait for the device to appear.
- `-v`: print every command sent.
- `--yes`: skip the confirmation prompt.
- `--force`: skip the product-ID check.

## How it works

### Firmware extraction (`crates/crkd-core/src/firmware.rs`)

The official Windows updater is a Tauri app. It embeds two JieLi **UFW** containers (guitar and receiver) and a JieLi upgrade DLL. The tool finds the containers by scanning for a valid UFW header.

**UFW containers**

- The header and entry table use the JieLi "ENC" LFSR cipher (key `0xffff`), with CRC16/XMODEM checksums.
- `isd_config.ini`, `script.ver` and `blimit.bin` are additionally encrypted. Their key comes from the first 32 bytes of `tail.bin`.
- `blimit.bin` holds a `JLDGAUTH` record. Its values are patched into the image trailer.

**The embedded DLL**

- The tool also finds the embedded DLL by scanning, and reads its `LOADER` PE resources.
- Each loader is obfuscated and wrapped in a `JLFV` container.
- The br23 (AC695x) RAM loader is resource 104. It runs at `0x12000`.

**Preparing the flash image.** The tool reproduces what the DLL does:

1. Write a 16-byte trailer (`"dll\0" "15" …`) into the image.
2. Copy the application into the second app slot (`app_dir_head2`).

**What `info` reports for v3.3**

|               | Guitar          | Receiver                                                    |
| ------------- | --------------- | ----------------------------------------------------------- |
| Firmware      | `P26_14F5_001H` | `JTA_5DL09_001D`                                            |
| Image written | 0xC6000 bytes   | 0x34000 bytes (`flash.bin`) or 0x33000 bytes (`flash2.bin`) |

The receiver image is chosen from the layout the device reports.

### Protocol (`crates/crkd-core/src/proto.rs`, `scsi.rs`)

It uses vendor SCSI commands over SG_IO, as the DLL does:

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
   3. Erase the rest with `FB 01` (4 KiB) or `FB 42` (256 B). Each erase is checked by CRC with `FC 13`.
   4. Write with `FB 04` from the end of the image down to `0x2000`.
   5. Write sectors 0 and 1 last.
   6. Verify every 4 KiB with `FC 13`. On a mismatch, repeat the whole write (up to 5 retries).
   7. Reset with `FC 0C`.

As a safety check, the device's product ID must be one the official app accepts for that firmware:

- Guitar: `P20_4A05_001H`, `P26_0DF0_001H`, `P26_T010_001H`, `P26_13F4_001H`, `P26_14F5_001H`
- Receiver: `JTA_5DL09_001D`

## Limitations

- Only the br23 / AC695x loader is wired up, which is the chip both images target.
- Only Multi-platform updaters are supported; the PlayStation and Xbox updaters use an unrelated HID-based update method (see above). Supporting them would mean reverse-engineering that protocol, ideally from a USB capture of the official updater.

## License

Copyright (C) 2026 the crkd-updater contributors.

This program is free software: you can redistribute it and/or modify it under the terms of the GNU General Public License as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. See [LICENSE](LICENSE) for the full text.

This license covers this project's code only. The firmware and RAM loaders it extracts from the official CRKD guitar updater belong to their owners and are not covered by it.

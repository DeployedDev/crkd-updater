# crkd-updater

A Linux firmware updater for CRKD guitar controllers and their wireless receivers. These devices use a JieLi AC695x chip. The tool does not ship any firmware. It takes it from an official CRKD updater, e.g. `crkd-guitar-multi-updater-v3.3.exe`.

> **Status:** the firmware extraction is verified. The USB protocol was reconstructed from the vendor DLL but **has not yet been tested on real hardware**. Run `probe` before `flash`. A failed flash should leave the device in USB boot mode, where you can retry, but there is no guarantee.

## Usage

```sh
cargo build --release
B=./target/release/crkd-updater

$B info    crkd-guitar-multi-updater-v3.3.exe           # list firmware in the .exe
$B extract crkd-guitar-multi-updater-v3.3.exe -o out    # dump decrypted parts
sudo $B probe crkd-guitar-multi-updater-v3.3.exe        # connect, read status; writes nothing
sudo $B flash crkd-guitar-multi-updater-v3.3.exe        # update the guitar
sudo $B flash crkd-guitar-multi-updater-v3.3.exe --target dongle
```

**Putting the device into update mode** (instructions from the official app):

- **Guitar:**
  1. Power the guitar off by holding the CRKD Home button for 10 s.
  2. Plug the USB-A end of the cable into the PC.
  3. Hold **Menu** and plug the USB-C end into the guitar.
  4. Release Menu once it is detected.
- **Receiver:** hold **Sync** while you plug it in.

In update mode the device shows up as a USB mass-storage device. Its SCSI model is `UBOOT1.00`, and it appears as `/dev/sgN` / `/dev/sdX`. The tool finds it through sysfs; pass `--device` to choose one yourself. It needs root, or read/write access to that node.

**Options:**

- `--device`: choose the device node yourself.
- `--wait <s>`: how long to wait for the device to appear.
- `-v`: print every command sent.
- `--yes`: skip the confirmation prompt.
- `--force`: skip the product-ID check.

## How it works

### Firmware extraction (`src/firmware.rs`)

The updater is a Tauri app. It embeds two JieLi **UFW** containers (guitar and receiver) and a JieLi upgrade DLL. The tool finds the containers by scanning for a valid UFW header.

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

| | Guitar | Receiver |
|---|---|---|
| Firmware | `P26_14F5_001H` | `JTA_5DL09_001D` |
| Image written | 0xC6000 bytes | 0x34000 bytes (`flash.bin`) or 0x33000 bytes (`flash2.bin`) |

The receiver image is chosen from the layout the device reports.

### Protocol (`src/proto.rs`, `src/scsi.rs`)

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
   - `FC 85`: authenticate with the `tail.bin` blob.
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
- Not exercised against hardware yet. The parts most likely to need adjustment are:
  - the handshake reply decoding;
  - the exact SCSI transfer lengths;
  - Linux usb-storage quirks. If the kernel itself chokes on the device, an sg node usually still works.

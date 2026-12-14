//! Core of the CRKD guitar firmware updater: extracts firmware from an
//! official CRKD guitar updater executable and flashes it to a JieLi AC695x device in
//! USB-boot mode over Linux SCSI generic (SG_IO).
//!
//! Most users only need [`updater`]; the other modules expose the lower
//! layers (ciphers, container formats, transport and protocol).

pub mod firmware;
pub mod hidraw;
pub mod hjz;
pub mod hjz_proto;
pub mod jl;
pub mod proto;
pub mod readback;
pub mod scsi;
pub mod updater;

pub use firmware::Package;
pub use updater::{Connection, Plan, Target};

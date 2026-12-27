#![no_std]
//! BIOS — hardware drivers for the bare-metal 64-bit CP/M OS.
//!
//! Library crate, `no_std` + `alloc`. It compiles for the host (so
//! `cargo test` can exercise the pure logic) and for
//! `x86_64-unknown-none` (nightly).
//!
//! Modules:
//! * [`serial`] — COM1 UART (16550) console.
//! * [`framebuffer`] — pixel-framebuffer text console + pure [`framebuffer::TextGrid`].
//! * [`keyboard`] — PS/2 keyboard, set-1 scancodes, polling.
//! * [`ata`] — ATA PIO disk, LBA28, primary channel (IDE/legacy mode).
//! * [`usb`] — xHCI host controller (polling), HID boot keyboard,
//!   bulk-only mass storage; [`usb_pure`] is its host-tested
//!   protocol logic (descriptors, HID reports, BOT/SCSI, TRBs).
//! * [`ahci`] — AHCI SATA disk (polling, DMA EXT LBA48): internal
//!   HDD/SSD in AHCI mode.
//! * [`nvme`] — NVMe SSD (polling, admin + one I/O queue pair).
//! * [`storage_pure`] — host-tested AHCI/NVMe command structures,
//!   IDENTIFY parsing, and GPT parse/build for the installer.
//! * [`pci`] — PCI config-space access and controller discovery.
//! * [`rawdisk`] — 512-byte-sector raw disk interface the internal
//!   drivers implement and the installer copies through.
//!
//! The hardware modules only *compile* on the host; actually
//! running them requires real x86 hardware (or QEMU) and ring 0 /
//! port-I/O permission. The pure logic — [`framebuffer::TextGrid`],
//! [`keyboard::KeyboardState::translate`], [`usb_pure`],
//! [`storage_pure`] — is fully host-testable (see the unit tests
//! in each module).

extern crate alloc;

#[cfg(test)]
extern crate std;

pub mod acpi;
pub mod ahci;
pub mod ata;
pub mod dma;
pub mod framebuffer;
pub mod keyboard;
pub mod nvme;
pub mod pci;
pub mod rawdisk;
pub mod serial;
pub mod storage_pure;
pub mod timing;
pub mod usb;
pub mod usb_pure;

pub use ata::{AtaDisk, AtaError};
pub use dma::DmaPool;
pub use framebuffer::{
    Cell, CursorStyle, FramebufferConsole, PixelFormat, TextGrid, DEFAULT_BG, DEFAULT_FG,
};
pub use keyboard::{KeyEvent, KeyboardState, Ps2Keyboard};
pub use serial::Serial;

//! USB support: xHCI host controller, HID boot keyboard, and
//! bulk-only mass storage (see [`xhci`]).
//!
//! Modern laptops are xHCI-only (no UHCI/EHCI companions, often no
//! PS/2), so xHCI is the one host-controller driver here. Everything
//! is polled — this kernel has no IDT/interrupts — which is fine for
//! a keyboard and for sector-at-a-time CP/M disk I/O.
//!
//! The pure protocol logic (descriptor parsing, HID report
//! translation, BOT/SCSI packets, TRB encoding) lives in
//! [`crate::usb_pure`] and is host-tested. This module is the
//! hardware side: PCI discovery, MMIO registers, DMA rings.

pub use crate::pci;
pub mod xhci;

pub use crate::dma::DmaPool;
pub use xhci::{
    probe_caps, ProgressFn, StorageDevice, UsbController, UsbDeviceInfo, UsbDeviceKind, UsbError,
    XhciCaps,
};

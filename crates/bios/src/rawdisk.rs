//! Raw block-device interface in 512-byte sectors, implemented by
//! the internal-disk drivers (AHCI, NVMe) and adapted over USB
//! mass storage in the kernel. The CP/M filesystem layer windows
//! these devices into 8 MiB drive letters; the installer copies
//! whole partition ranges through this interface.
//!
//! Devices with larger logical blocks (4K-native SATA/NVMe) do
//! read-modify-write inside their driver so this interface is
//! always 512-byte sectors.

use alloc::string::String;

/// Errors from raw disk I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawDiskError {
    /// Device/controller reported an error (status in payload
    /// where the driver has one).
    Io(u32),
    /// Command did not complete in time.
    Timeout,
    /// LBA range outside the device.
    OutOfRange,
    /// Device not present / not usable.
    NoDevice,
}

/// A raw disk addressed in 512-byte sectors.
pub trait RawDisk {
    /// Total capacity in 512-byte sectors.
    fn sector_count(&self) -> u64;
    /// Human-readable identity (model, port/namespace) for boot
    /// messages and the installer's target list.
    fn describe(&self) -> String;
    /// Read `buf.len() / 512` sectors starting at `lba` into `buf`
    /// (length must be a multiple of 512).
    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), RawDiskError>;
    /// Write `buf.len() / 512` sectors starting at `lba` from `buf`
    /// (length must be a multiple of 512). Writes are flushed to
    /// the medium before returning success (FUA / FLUSH CACHE).
    fn write_sectors(&mut self, lba: u64, buf: &[u8]) -> Result<(), RawDiskError>;
}

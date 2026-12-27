//! Kernel internal-storage glue: find the AHCI and NVMe
//! controllers, map their BARs, hand them DMA pools, probe disks,
//! and expose them to the disk layer (drive letters) and the
//! installer (raw sector copy).
//!
//! Controllers live in global mutexes, like USB. All I/O is
//! polled and single-threaded.

use crate::memory::BootFrameAllocator;
use crate::mmio::{map_bar, AHCI_MMIO_BASE, NVME_MMIO_BASE};
use alloc::string::String;
use alloc::vec::Vec;
use bios::ahci::{AhciController, AhciDiskInfo};
use bios::nvme::{NvmeController, NvmeNamespaceInfo};
use bios::pci::PciAddress;
use bios::rawdisk::RawDiskError;
use bios::DmaPool;
use cpmfs::{Disk, DiskError};
use spin::Mutex;
use x86_64::structures::paging::OffsetPageTable;

/// DMA pool for both internal controllers (split in half).
const DMA_POOL_PAGES: usize = 128; // 512 KiB

pub static AHCI: Mutex<Option<AhciController>> = Mutex::new(None);
pub static NVME: Mutex<Option<NvmeController>> = Mutex::new(None);
/// Internal disks found at boot (for the installer target list).
static INTERNAL_DISKS: Mutex<Vec<InternalDisk>> = Mutex::new(Vec::new());

/// Identity of a raw disk the installer can read/write. ATA PIO
/// drives are not included (install to those from the host script,
/// or boot the stick and use AHCI/NVMe/USB targets).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawId {
    Ahci(usize),
    Nvme(u32),
    Usb { slot: u8, lun: u8 },
}

/// One internal disk (AHCI port or NVMe namespace).
#[derive(Clone, Debug)]
pub enum InternalDisk {
    Ahci(AhciDiskInfo),
    Nvme(NvmeNamespaceInfo),
}

impl InternalDisk {
    pub fn raw_id(&self) -> RawId {
        match self {
            InternalDisk::Ahci(info) => RawId::Ahci(info.port),
            InternalDisk::Nvme(info) => RawId::Nvme(info.nsid),
        }
    }
    pub fn describe(&self) -> String {
        match self {
            InternalDisk::Ahci(info) => info.describe(),
            InternalDisk::Nvme(info) => info.describe(),
        }
    }
    pub fn sectors512(&self) -> u64 {
        match self {
            InternalDisk::Ahci(info) => info.sectors512,
            InternalDisk::Nvme(info) => info.sectors512,
        }
    }
    pub fn kind(&self) -> bdos::DriveKind {
        match self {
            InternalDisk::Ahci(_) => bdos::DriveKind::Ahci,
            InternalDisk::Nvme(_) => bdos::DriveKind::Nvme,
        }
    }
}

/// Initialise AHCI + NVMe. Returns (log lines, internal disks).
/// Never fails hard: a machine with neither controller simply
/// gets no internal disks, as before.
pub fn init(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    phys_mem_offset: u64,
    ahci: Option<PciAddress>,
    nvme: Option<PciAddress>,
) -> (Vec<String>, Vec<InternalDisk>) {
    let mut log = Vec::new();
    let mut disks = Vec::new();

    let dma_phys = match frame_allocator.allocate_contiguous(DMA_POOL_PAGES) {
        Some(p) => p.as_u64(),
        None => {
            log.push(String::from("Storage: no memory for DMA pool"));
            return (log, disks);
        }
    };
    let half = DMA_POOL_PAGES * 4096 / 2;
    let mut ahci_pool = DmaPool::new(dma_phys, (phys_mem_offset + dma_phys) as usize, half);
    let mut nvme_pool = DmaPool::new(
        dma_phys + half as u64,
        (phys_mem_offset + dma_phys + half as u64) as usize,
        half,
    );
    // Pools are bump allocators over the same contiguous block;
    // hand each controller its half by value. (The locals are
    // replaced with empty pools after the move.)
    let take_pool = |pool: &mut DmaPool| core::mem::replace(pool, DmaPool::new(0, 0, 0));

    // ---- AHCI ----
    match ahci {
        None => log.push(String::from("AHCI: no controller found")),
        Some(pci) => match pci.bar_mmio(5) {
            None => log.push(String::from("AHCI: ABAR (BAR5) is not MMIO")),
            Some((bar_phys, bar_size)) => {
                pci.enable_mmio_and_bus_master();
                if map_bar(mapper, frame_allocator, AHCI_MMIO_BASE, bar_phys, bar_size) {
                    match AhciController::new(pci, AHCI_MMIO_BASE as usize, take_pool(&mut ahci_pool))
                    {
                        Ok((controller, lines)) => {
                            log.extend(lines);
                            for info in controller.disks() {
                                disks.push(InternalDisk::Ahci(info));
                            }
                            *AHCI.lock() = Some(controller);
                        }
                        Err(e) => log.push(alloc::format!("AHCI: init failed ({:?})", e)),
                    }
                } else {
                    log.push(String::from("AHCI: could not map ABAR"));
                }
            }
        },
    }

    // ---- NVMe ----
    match nvme {
        None => log.push(String::from("NVMe: no controller found")),
        Some(pci) => match pci.bar0_mmio() {
            None => log.push(String::from("NVMe: BAR0 is not MMIO")),
            Some((bar_phys, bar_size)) => {
                pci.enable_mmio_and_bus_master();
                if map_bar(mapper, frame_allocator, NVME_MMIO_BASE, bar_phys, bar_size) {
                    match NvmeController::new(pci, NVME_MMIO_BASE as usize, take_pool(&mut nvme_pool))
                    {
                        Ok((controller, lines)) => {
                            log.extend(lines);
                            for info in controller.namespaces() {
                                disks.push(InternalDisk::Nvme(info));
                            }
                            *NVME.lock() = Some(controller);
                        }
                        Err(e) => log.push(alloc::format!("NVMe: init failed ({:?})", e)),
                    }
                } else {
                    log.push(String::from("NVMe: could not map BAR0"));
                }
            }
        },
    }

    *INTERNAL_DISKS.lock() = disks.clone();
    (log, disks)
}

/// Internal disks found at boot.
pub fn internal_disks() -> Vec<InternalDisk> {
    INTERNAL_DISKS.lock().clone()
}

/// Raw read of 512-byte sectors from any raw disk (installer).
pub fn raw_read(id: RawId, lba: u64, buf: &mut [u8]) -> Result<(), RawDiskError> {
    match id {
        RawId::Ahci(port) => AHCI
            .lock()
            .as_mut()
            .ok_or(RawDiskError::NoDevice)?
            .read_sectors(port, lba, buf),
        RawId::Nvme(nsid) => NVME
            .lock()
            .as_mut()
            .ok_or(RawDiskError::NoDevice)?
            .read_sectors(nsid, lba, buf),
        RawId::Usb { slot, lun } => crate::usb::raw_read_sectors(slot, lun, lba, buf),
    }
}

/// Raw write of 512-byte sectors to any raw disk (installer).
pub fn raw_write(id: RawId, lba: u64, buf: &[u8]) -> Result<(), RawDiskError> {
    match id {
        RawId::Ahci(port) => AHCI
            .lock()
            .as_mut()
            .ok_or(RawDiskError::NoDevice)?
            .write_sectors(port, lba, buf),
        RawId::Nvme(nsid) => NVME
            .lock()
            .as_mut()
            .ok_or(RawDiskError::NoDevice)?
            .write_sectors(nsid, lba, buf),
        RawId::Usb { slot, lun } => crate::usb::raw_write_sectors(slot, lun, lba, buf),
    }
}

/// Flush a raw disk's write cache. Every write path already
/// reaches the medium before reporting success (AHCI FLUSH,
/// NVMe/USB FUA, ATA FLUSH), so this is shutdown belt-and-braces.
pub fn raw_flush(id: RawId) {
    match id {
        RawId::Ahci(port) => {
            if let Some(controller) = AHCI.lock().as_mut() {
                let _ = controller.flush(port);
            }
        }
        RawId::Nvme(nsid) => {
            if let Some(controller) = NVME.lock().as_mut() {
                let _ = controller.flush(nsid);
            }
        }
        RawId::Usb { slot, lun } => crate::usb::sync_storage(slot, lun),
    }
}

/// Sync every known disk (internal + USB) for shutdown.
pub fn flush_all() {
    for disk in internal_disks() {
        raw_flush(disk.raw_id());
    }
    crate::usb::sync_all_storage();
}

/// Adapter: a window of an internal disk as a `cpmfs::Disk`
/// (512-byte sectors from `base_lba512`, `sectors` long) — the
/// same shape as the USB adapter.
pub struct InternalDiskAdapter {
    pub id: RawId,
    pub base_lba512: u64,
    pub sectors: u64,
}

impl Disk for InternalDiskAdapter {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        if lba >= self.sectors {
            return Err(DiskError::OutOfRange);
        }
        raw_read(self.id, self.base_lba512 + lba, buf).map_err(|_| DiskError::Io)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        if lba >= self.sectors {
            return Err(DiskError::OutOfRange);
        }
        raw_write(self.id, self.base_lba512 + lba, buf).map_err(|_| DiskError::Io)
    }

    fn num_sectors(&self) -> u64 {
        self.sectors
    }
}

//! AHCI SATA driver (polling): the internal HDD/SSD path on
//! laptops whose firmware runs SATA in AHCI mode (most of them —
//! IDE/legacy mode, which the ATA PIO driver needs, is often not
//! offered any more).
//!
//! Scope: first AHCI controller (PCI 01/06/01), every implemented
//! port with an ATA disk, IDENTIFY, READ/WRITE DMA EXT (LBA48)
//! with FLUSH CACHE EXT after writes, polled completion on command
//! slot 0. No NCQ, no ATAPI, no port multipliers, no hot-plug.
//! RAID/VMD-mode controllers report a different PCI class and are
//! not found here — firmware must be in AHCI mode.
//!
//! Pure command-structure logic lives in [`crate::storage_pure`]
//! and is host-tested. DMA structures come from the kernel's pool.

use crate::dma::DmaPool;
use crate::pci::PciAddress;
use crate::rawdisk::RawDiskError;
use crate::storage_pure::{
    ata_cmd, command_header, h2d_fis, parse_identify, prdt_entry, AtaIdentify,
};
use crate::timing::{delay_ms, elapsed_ms, rdtsc};
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};

// HBA registers (offsets from ABAR).
const HBA_CAP: usize = 0x00;
const HBA_GHC: usize = 0x04;
const HBA_IS: usize = 0x08;
const HBA_PI: usize = 0x0C;
const HBA_CAP2: usize = 0x24;
const HBA_BOHC: usize = 0x28;
const GHC_HR: u32 = 1 << 0;
const GHC_AE: u32 = 1 << 31;
const CAP2_BOH: u32 = 1 << 0;
const BOHC_BOS: u32 = 1 << 0;
const BOHC_OOS: u32 = 1 << 1;

// Port registers (offsets from port base 0x100 + port * 0x80).
const PORT_CLB: usize = 0x00;
const PORT_CLBU: usize = 0x04;
const PORT_FB: usize = 0x08;
const PORT_FBU: usize = 0x0C;
const PORT_IS: usize = 0x10;
const PORT_IE: usize = 0x14;
const PORT_CMD: usize = 0x18;
const PORT_TFD: usize = 0x20;
const PORT_SIG: usize = 0x24;
const PORT_SSTS: usize = 0x28;
const PORT_SCTL: usize = 0x2C;
const PORT_SERR: usize = 0x30;
const PORT_CI: usize = 0x38;
const CMD_ST: u32 = 1 << 0;
const CMD_SUD: u32 = 1 << 1;
const CMD_POD: u32 = 1 << 2;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
const TFD_BSY: u32 = 0x80;
const TFD_DRQ: u32 = 0x08;
const TFD_ERR: u32 = 0x01;
const TFD_DF: u32 = 0x20;
const SIG_ATA: u32 = 0x0000_0101;

/// Bounce buffer size for DMA data (128 sectors per command).
const BOUNCE_BYTES: usize = 64 * 1024;

struct Mmio {
    base: usize,
}

impl Mmio {
    fn read32(&self, offset: usize) -> u32 {
        unsafe { read_volatile((self.base + offset) as *const u32) }
    }
    fn write32(&self, offset: usize, value: u32) {
        unsafe { write_volatile((self.base + offset) as *mut u32, value) }
    }
    fn port_base(port: usize) -> usize {
        0x100 + port * 0x80
    }
    fn port_read(&self, port: usize, offset: usize) -> u32 {
        self.read32(Self::port_base(port) + offset)
    }
    fn port_write(&self, port: usize, offset: usize, value: u32) {
        self.write32(Self::port_base(port) + offset, value)
    }
}

/// One probed AHCI disk (what the kernel needs to mount it).
#[derive(Clone, Debug)]
pub struct AhciDiskInfo {
    pub port: usize,
    pub model: String,
    /// Capacity in 512-byte sectors.
    pub sectors512: u64,
    /// Logical sector size on the wire (512 or 4096).
    pub logical_sector_bytes: u32,
}

impl AhciDiskInfo {
    pub fn describe(&self) -> String {
        alloc::format!(
            "AHCI port {} {} ({} MiB)",
            self.port,
            self.model,
            self.sectors512 / 2048
        )
    }
}

struct AhciPort {
    index: usize,
    info: AhciDiskInfo,
    identify: AtaIdentify,
    cmd_list_phys: u64,
    cmd_list_virt: *mut u8,
    fis_virt: *mut u8,
    table_phys: u64,
    table_virt: *mut u8,
}

pub struct AhciController {
    mmio: Mmio,
    ports: Vec<AhciPort>,
    bounce_phys: u64,
    bounce_virt: *mut u8,
    // Kept alive: the pool memory backs every DMA structure above.
    _pool: DmaPool,
}

impl AhciController {
    /// Initialise the controller at `mmio_virt` (the kernel has
    /// mapped ABAR/BAR5 there), probe every implemented port, and
    /// IDENTIFY each ATA disk. Returns the controller plus log
    /// lines. Ports with no disk, ATAPI devices, and disks without
    /// LBA48 are logged and skipped.
    pub fn new(
        _pci: PciAddress,
        mmio_virt: usize,
        mut pool: DmaPool,
    ) -> Result<(Self, Vec<String>), RawDiskError> {
        let mmio = Mmio { base: mmio_virt };
        let mut log = Vec::new();

        // AHCI enable, then BIOS/OS handoff if firmware owns it.
        mmio.write32(HBA_GHC, mmio.read32(HBA_GHC) | GHC_AE);
        if mmio.read32(HBA_CAP2) & CAP2_BOH != 0 && mmio.read32(HBA_BOHC) & BOHC_BOS != 0 {
            mmio.write32(HBA_BOHC, mmio.read32(HBA_BOHC) | BOHC_OOS);
            let start = rdtsc();
            while mmio.read32(HBA_BOHC) & BOHC_BOS != 0 {
                if elapsed_ms(start, 2000) {
                    log.push(String::from("AHCI: BIOS handoff timed out, continuing"));
                    break;
                }
                core::hint::spin_loop();
            }
        }
        // HBA reset (clears GHC.AE; re-enable after).
        mmio.write32(HBA_GHC, mmio.read32(HBA_GHC) | GHC_HR);
        let start = rdtsc();
        while mmio.read32(HBA_GHC) & GHC_HR != 0 {
            if elapsed_ms(start, 1000) {
                return Err(RawDiskError::Timeout);
            }
            core::hint::spin_loop();
        }
        mmio.write32(HBA_GHC, mmio.read32(HBA_GHC) | GHC_AE);
        mmio.write32(HBA_IS, 0xFFFF_FFFF);

        let cap = mmio.read32(HBA_CAP);
        let num_ports = ((cap & 0x1F) + 1) as usize;
        let pi = mmio.read32(HBA_PI);
        log.push(alloc::format!(
            "AHCI: controller, {} ports (implemented {:#x})",
            num_ports,
            pi
        ));

        let (bounce_phys, bounce_virt) = pool
            .alloc(BOUNCE_BYTES, 4096)
            .ok_or(RawDiskError::Io(0))?;
        let mut controller = AhciController {
            mmio,
            ports: Vec::new(),
            bounce_phys,
            bounce_virt,
            _pool: pool,
        };

        for port in 0..num_ports.min(32) {
            if pi & (1u32 << port) == 0 {
                continue;
            }
            match controller.probe_port(port) {
                Ok(Some(info)) => {
                    log.push(alloc::format!("AHCI: {}", info.describe()));
                }
                Ok(None) => {}
                Err(e) => {
                    log.push(alloc::format!("AHCI: port {} probe failed ({:?})", port, e));
                }
            }
        }
        Ok((controller, log))
    }

    /// Disks found at probe time.
    pub fn disks(&self) -> Vec<AhciDiskInfo> {
        self.ports.iter().map(|p| p.info.clone()).collect()
    }

    fn stop_port(&self, port: usize) {
        let cmd = self.mmio.port_read(port, PORT_CMD);
        self.mmio.port_write(port, PORT_CMD, cmd & !CMD_ST);
        let start = rdtsc();
        while self.mmio.port_read(port, PORT_CMD) & CMD_CR != 0 {
            if elapsed_ms(start, 500) {
                break;
            }
            core::hint::spin_loop();
        }
        let cmd = self.mmio.port_read(port, PORT_CMD);
        self.mmio.port_write(port, PORT_CMD, cmd & !CMD_FRE);
        let start = rdtsc();
        while self.mmio.port_read(port, PORT_CMD) & CMD_FR != 0 {
            if elapsed_ms(start, 500) {
                break;
            }
            core::hint::spin_loop();
        }
    }

    /// Start a port; returns true if a device is present (DET=3).
    fn start_port(&self, port: usize) -> bool {
        // Clear errors/interrupts, spin up + power on + FIS receive.
        self.mmio.port_write(port, PORT_SERR, 0xFFFF_FFFF);
        self.mmio.port_write(port, PORT_IS, 0xFFFF_FFFF);
        self.mmio.port_write(port, PORT_IE, 0);
        let cmd = self.mmio.port_read(port, PORT_CMD);
        self.mmio
            .port_write(port, PORT_CMD, cmd | CMD_SUD | CMD_POD | CMD_FRE);
        // COMRESET if no device presence yet.
        if self.mmio.port_read(port, PORT_SSTS) & 0xF != 3 {
            let sctl = self.mmio.port_read(port, PORT_SCTL);
            self.mmio.port_write(port, PORT_SCTL, (sctl & !0xF) | 1);
            delay_ms(10);
            self.mmio.port_write(port, PORT_SCTL, sctl & !0xF);
            let start = rdtsc();
            while self.mmio.port_read(port, PORT_SSTS) & 0xF != 3 {
                if elapsed_ms(start, 1000) {
                    break;
                }
                core::hint::spin_loop();
            }
        }
        if self.mmio.port_read(port, PORT_SSTS) & 0xF != 3 {
            return false; // nothing plugged in; do not wait on TFD
        }
        // Wait for the device to clear BSY/DRQ, then start.
        let start = rdtsc();
        while self.mmio.port_read(port, PORT_TFD) & (TFD_BSY | TFD_DRQ) != 0 {
            if elapsed_ms(start, 5000) {
                break;
            }
            core::hint::spin_loop();
        }
        self.mmio.port_write(port, PORT_SERR, 0xFFFF_FFFF);
        let cmd = self.mmio.port_read(port, PORT_CMD);
        self.mmio.port_write(port, PORT_CMD, cmd | CMD_ST);
        true
    }

    fn probe_port(&mut self, port: usize) -> Result<Option<AhciDiskInfo>, RawDiskError> {
        self.stop_port(port);
        let (cmd_list_phys, cmd_list_virt) =
            self._pool.alloc(1024, 1024).ok_or(RawDiskError::Io(0))?;
        let (fis_phys, fis_virt) = self._pool.alloc(256, 256).ok_or(RawDiskError::Io(0))?;
        let (table_phys, table_virt) =
            self._pool.alloc(256, 128).ok_or(RawDiskError::Io(0))?;
        self.mmio.port_write(port, PORT_CLB, cmd_list_phys as u32);
        self.mmio
            .port_write(port, PORT_CLBU, (cmd_list_phys >> 32) as u32);
        self.mmio.port_write(port, PORT_FB, fis_phys as u32);
        self.mmio.port_write(port, PORT_FBU, (fis_phys >> 32) as u32);
        if !self.start_port(port) {
            return Ok(None); // nothing plugged in
        }
        let sig = self.mmio.port_read(port, PORT_SIG);
        if sig != SIG_ATA {
            // ATAPI (0xEB140101) and anything else: not a disk we drive.
            return Ok(None);
        }
        // IDENTIFY into the bounce buffer.
        let mut ahci_port = AhciPort {
            index: port,
            info: AhciDiskInfo {
                port,
                model: String::new(),
                sectors512: 0,
                logical_sector_bytes: 512,
            },
            identify: AtaIdentify {
                model: String::new(),
                logical_sectors: 0,
                logical_sector_bytes: 512,
                lba48: false,
            },
            cmd_list_phys,
            cmd_list_virt,
            fis_virt,
            table_phys,
            table_virt,
        };
        self.issue(&ahci_port, ata_cmd::IDENTIFY_DEVICE, 0, 1, false, 512)?;
        let mut data = [0u8; 512];
        unsafe {
            core::ptr::copy_nonoverlapping(self.bounce_virt, data.as_mut_ptr(), 512);
        }
        let identify = parse_identify(&data);
        if !identify.lba48 || identify.logical_sectors == 0 {
            return Ok(None);
        }
        if identify.logical_sector_bytes != 512 && identify.logical_sector_bytes != 4096 {
            return Ok(None);
        }
        let sectors512 =
            identify.logical_sectors * (identify.logical_sector_bytes as u64 / 512);
        ahci_port.info = AhciDiskInfo {
            port,
            model: identify.model.clone(),
            sectors512,
            logical_sector_bytes: identify.logical_sector_bytes,
        };
        ahci_port.identify = identify;
        let info = ahci_port.info.clone();
        self.ports.push(ahci_port);
        Ok(Some(info))
    }

    /// Issue one ATA command on slot 0, DMA to/from the bounce
    /// buffer. `count` is in logical sectors; `byte_len` is the
    /// PRDT byte count (0 for no-data commands like FLUSH).
    fn issue(
        &self,
        port: &AhciPort,
        command: u8,
        lba: u64,
        count: u16,
        write: bool,
        byte_len: u32,
    ) -> Result<(), RawDiskError> {
        let idx = port.index;
        // Wait for the device to be ready for a command.
        let start = rdtsc();
        while self.mmio.port_read(idx, PORT_TFD) & (TFD_BSY | TFD_DRQ) != 0 {
            if elapsed_ms(start, 5000) {
                return Err(RawDiskError::Timeout);
            }
            core::hint::spin_loop();
        }
        self.mmio.port_write(idx, PORT_SERR, 0xFFFF_FFFF);
        self.mmio.port_write(idx, PORT_IS, 0xFFFF_FFFF);

        // Command table: CFIS at 0, PRDT at 0x80.
        unsafe {
            core::ptr::write_bytes(port.table_virt, 0, 256);
            let fis = h2d_fis(command, lba, count);
            core::ptr::copy_nonoverlapping(fis.as_ptr(), port.table_virt, fis.len());
            if byte_len > 0 {
                let entry = prdt_entry(self.bounce_phys, byte_len);
                core::ptr::copy_nonoverlapping(entry.as_ptr(), port.table_virt.add(0x80), 16);
            }
            // Command header slot 0.
            core::ptr::write_bytes(port.cmd_list_virt, 0, 32);
            let hdr = command_header(5, write, if byte_len > 0 { 1 } else { 0 }, port.table_phys);
            core::ptr::copy_nonoverlapping(hdr.as_ptr(), port.cmd_list_virt, 32);
            let _ = port.cmd_list_phys;
            let _ = port.fis_virt;
        }
        // Memory fence so the device sees the structures.
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        self.mmio.port_write(idx, PORT_CI, 1);

        let start = rdtsc();
        loop {
            let ci = self.mmio.port_read(idx, PORT_CI);
            let tfd = self.mmio.port_read(idx, PORT_TFD);
            if tfd & (TFD_ERR | TFD_DF) != 0 {
                self.recover_port(idx);
                return Err(RawDiskError::Io(tfd));
            }
            if ci & 1 == 0 {
                break;
            }
            if elapsed_ms(start, 10_000) {
                self.recover_port(idx);
                return Err(RawDiskError::Timeout);
            }
            core::hint::spin_loop();
        }
        let tfd = self.mmio.port_read(idx, PORT_TFD);
        if tfd & (TFD_ERR | TFD_DF) != 0 {
            self.recover_port(idx);
            return Err(RawDiskError::Io(tfd));
        }
        self.mmio.port_write(idx, PORT_IS, 0xFFFF_FFFF);
        Ok(())
    }

    fn recover_port(&self, port: usize) {
        self.stop_port(port);
        let _ = self.start_port(port);
    }

    fn port(&self, index: usize) -> Option<&AhciPort> {
        self.ports.iter().find(|p| p.index == index)
    }

    /// Read 512-byte sectors from the disk on `port`.
    pub fn read_sectors(
        &mut self,
        port_index: usize,
        lba: u64,
        buf: &mut [u8],
    ) -> Result<(), RawDiskError> {
        let (sectors512, logical_bytes) = {
            let p = self.port(port_index).ok_or(RawDiskError::NoDevice)?;
            (p.info.sectors512, p.info.logical_sector_bytes)
        };
        if buf.len() % 512 != 0 || lba + (buf.len() as u64 / 512) > sectors512 {
            return Err(RawDiskError::OutOfRange);
        }
        if logical_bytes == 512 {
            let mut done = 0usize;
            while done < buf.len() {
                let chunk = (buf.len() - done).min(BOUNCE_BYTES);
                let count = (chunk / 512) as u16;
                self.issue_by_index(port_index, ata_cmd::READ_DMA_EXT, lba + (done as u64 / 512), count, false, chunk as u32)?;
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        self.bounce_virt,
                        buf[done..].as_mut_ptr(),
                        chunk,
                    );
                }
                done += chunk;
            }
            return Ok(());
        }
        // 4096-byte logical sectors: read-modify-slice per block.
        self.rmw(port_index, lba, buf, false)
    }

    /// Write 512-byte sectors to the disk on `port`, then FLUSH.
    pub fn write_sectors(
        &mut self,
        port_index: usize,
        lba: u64,
        buf: &[u8],
    ) -> Result<(), RawDiskError> {
        let (sectors512, logical_bytes) = {
            let p = self.port(port_index).ok_or(RawDiskError::NoDevice)?;
            (p.info.sectors512, p.info.logical_sector_bytes)
        };
        if buf.len() % 512 != 0 || lba + (buf.len() as u64 / 512) > sectors512 {
            return Err(RawDiskError::OutOfRange);
        }
        if logical_bytes == 512 {
            let mut done = 0usize;
            while done < buf.len() {
                let chunk = (buf.len() - done).min(BOUNCE_BYTES);
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        buf[done..].as_ptr(),
                        self.bounce_virt,
                        chunk,
                    );
                }
                self.issue_by_index(
                    port_index,
                    ata_cmd::WRITE_DMA_EXT,
                    lba + (done as u64 / 512),
                    (chunk / 512) as u16,
                    true,
                    chunk as u32,
                )?;
                done += chunk;
            }
        } else {
            let mut tmp = alloc::vec![0u8; buf.len()];
            tmp.copy_from_slice(buf);
            self.rmw(port_index, lba, &mut tmp, true)?;
        }
        self.issue_by_index(port_index, ata_cmd::FLUSH_CACHE_EXT, 0, 0, false, 0)
    }

    /// Flush the write cache on the disk at `port_index`
    /// (shutdown sync; writes already FLUSH after each batch).
    pub fn flush(&mut self, port_index: usize) -> Result<(), RawDiskError> {
        self.issue_by_index(port_index, ata_cmd::FLUSH_CACHE_EXT, 0, 0, false, 0)
    }

    fn issue_by_index(
        &self,
        port_index: usize,
        command: u8,
        lba: u64,
        count: u16,
        write: bool,
        byte_len: u32,
    ) -> Result<(), RawDiskError> {
        let p = self.port(port_index).ok_or(RawDiskError::NoDevice)?;
        self.issue(p, command, lba, count, write, byte_len)
    }

    /// 4K-logical-sector path: operate one 4096-byte block at a
    /// time through the bounce buffer.
    fn rmw(
        &mut self,
        port_index: usize,
        lba512: u64,
        buf: &mut [u8],
        write: bool,
    ) -> Result<(), RawDiskError> {
        let mut done = 0usize;
        while done < buf.len() {
            let cur512 = lba512 + (done as u64 / 512);
            let block = cur512 / 8;
            let offset = ((cur512 % 8) * 512) as usize;
            let n = (4096 - offset).min(buf.len() - done);
            if write {
                if n < 4096 {
                    // Partial block: read first.
                    self.issue_by_index(port_index, ata_cmd::READ_DMA_EXT, block, 1, false, 4096)?;
                } else {
                    unsafe { core::ptr::write_bytes(self.bounce_virt, 0, 4096) };
                }
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        buf[done..].as_ptr(),
                        self.bounce_virt.add(offset),
                        n,
                    );
                }
                self.issue_by_index(port_index, ata_cmd::WRITE_DMA_EXT, block, 1, true, 4096)?;
            } else {
                self.issue_by_index(port_index, ata_cmd::READ_DMA_EXT, block, 1, false, 4096)?;
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        self.bounce_virt.add(offset),
                        buf[done..].as_mut_ptr(),
                        n,
                    );
                }
            }
            done += n;
        }
        Ok(())
    }
}

/// RawDisk view of one AHCI disk. The kernel owns the controller
/// behind a mutex; this handle is just the port identity plus
/// cached capacity, and the kernel adapter routes calls. (Kept
/// here so `describe`/capacity logic lives with the driver.)
#[derive(Clone, Debug)]
pub struct AhciDisk {
    pub info: AhciDiskInfo,
}

impl AhciDisk {
    pub fn describe(&self) -> String {
        self.info.describe()
    }
    pub fn sector_count(&self) -> u64 {
        self.info.sectors512
    }
}

// The controller holds raw MMIO/DMA pointers. It is only ever
// accessed under the kernel's storage mutex, single-threaded.
unsafe impl Send for AhciController {}

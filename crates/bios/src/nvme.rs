//! NVMe driver (polling): the internal SSD path on current
//! laptops. First NVMe controller (PCI 01/08/02), admin queue +
//! one I/O queue pair, Identify Controller/Namespace, Read/Write
//! with FUA on writes, polled completion (phase-bit CQ polling,
//! interrupts never enabled).
//!
//! 512-byte LBA namespaces are primary; 4096-byte namespaces work
//! through read-modify-write so the interface stays 512-byte
//! sectors. Other LBA sizes are skipped. No TRIM (Dataset
//! Management is never sent), no multiple controllers, one
//! outstanding command at a time — plenty for CP/M.
//!
//! Pure command-structure logic lives in [`crate::storage_pure`]
//! and is host-tested. DMA structures come from the kernel's pool.

use crate::dma::DmaPool;
use crate::pci::PciAddress;
use crate::rawdisk::RawDiskError;
use crate::storage_pure::{
    nvme_admin, nvme_command, nvme_cqe_status, nvme_io, nvme_rw_command,
    parse_identify_controller, parse_identify_namespace, prp_entries,
};
use crate::timing::{elapsed_ms, rdtsc};
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};

// Controller registers (offsets from BAR0).
const REG_CAP: usize = 0x00; // 64-bit
const REG_CC: usize = 0x14;
const REG_CSTS: usize = 0x1C;
const REG_AQA: usize = 0x24;
const REG_ASQ: usize = 0x28; // 64-bit
const REG_ACQ: usize = 0x30; // 64-bit
const DOORBELL_BASE: usize = 0x1000;
const CC_EN: u32 = 1 << 0;
const CSTS_RDY: u32 = 1 << 0;
const CSTS_CFS: u32 = 1 << 1;

/// Queue depth (entries) for admin and the single I/O queue pair.
const QUEUE_SIZE: usize = 16;
/// Bounce buffer size for DMA data.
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
    fn read64(&self, offset: usize) -> u64 {
        (self.read32(offset) as u64) | ((self.read32(offset + 4) as u64) << 32)
    }
    fn write64(&self, offset: usize, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }
}

/// One queue pair (submission + completion ring in DMA memory).
#[allow(dead_code)] // sq_phys/cq_phys kept for debugging
struct Queue {
    qid: u16,
    size: usize,
    sq_phys: u64,
    sq_virt: *mut u8,
    cq_phys: u64,
    cq_virt: *mut u8,
    sq_tail: usize,
    cq_head: usize,
    phase: bool,
    next_cid: u16,
}

/// One probed namespace (what the kernel needs to mount it).
#[derive(Clone, Debug)]
pub struct NvmeNamespaceInfo {
    pub nsid: u32,
    pub model: String,
    /// Capacity in 512-byte sectors.
    pub sectors512: u64,
    /// Logical block size on the wire (512 or 4096).
    pub lba_bytes: u32,
}

impl NvmeNamespaceInfo {
    pub fn describe(&self) -> String {
        alloc::format!(
            "NVMe ns{} {} ({} MiB)",
            self.nsid,
            self.model,
            self.sectors512 / 2048
        )
    }
}

pub struct NvmeController {
    mmio: Mmio,
    doorbell_stride: usize,
    admin: Queue,
    io: Option<Queue>,
    namespaces: Vec<NvmeNamespaceInfo>,
    bounce_phys: u64,
    bounce_virt: *mut u8,
    prp_list_phys: u64,
    prp_list_virt: *mut u8,
    /// Largest single Read/Write transfer (MDTS-clamped bounce).
    max_transfer: usize,
    _pool: DmaPool,
}

impl NvmeController {
    /// Initialise the controller at `mmio_virt` (the kernel has
    /// mapped BAR0 there): reset, admin queue, Identify, one I/O
    /// queue pair, namespace probe. Returns controller + log lines.
    pub fn new(
        _pci: PciAddress,
        mmio_virt: usize,
        mut pool: DmaPool,
    ) -> Result<(Self, Vec<String>), RawDiskError> {
        let mmio = Mmio { base: mmio_virt };
        let mut log = Vec::new();
        let cap = mmio.read64(REG_CAP);
        let mqes = ((cap & 0xFFFF) as usize) + 1;
        let timeout_ms = (((cap >> 24) & 0xFF) as u64) * 500;
        let dstrd = ((cap >> 32) & 0xF) as usize;
        let mpsmin = ((cap >> 48) & 0xF) as u32;
        let doorbell_stride = 4usize << dstrd;
        let queue_size = QUEUE_SIZE.min(mqes);

        // Disable and wait for not-ready.
        let cc = mmio.read32(REG_CC);
        mmio.write32(REG_CC, cc & !CC_EN);
        let start = rdtsc();
        while mmio.read32(REG_CSTS) & CSTS_RDY != 0 {
            if elapsed_ms(start, timeout_ms.max(5000)) {
                return Err(RawDiskError::Timeout);
            }
            core::hint::spin_loop();
        }

        // Admin queue pair.
        let (asq_phys, asq_virt) = pool
            .alloc(queue_size * 64, 4096)
            .ok_or(RawDiskError::Io(0))?;
        let (acq_phys, acq_virt) = pool
            .alloc(queue_size * 16, 4096)
            .ok_or(RawDiskError::Io(0))?;
        let (bounce_phys, bounce_virt) = pool
            .alloc(BOUNCE_BYTES, 4096)
            .ok_or(RawDiskError::Io(0))?;
        let (prp_list_phys, prp_list_virt) =
            pool.alloc(4096, 4096).ok_or(RawDiskError::Io(0))?;

        mmio.write32(
            REG_AQA,
            ((queue_size as u32 - 1) << 16) | (queue_size as u32 - 1),
        );
        mmio.write64(REG_ASQ, asq_phys);
        mmio.write64(REG_ACQ, acq_phys);
        // CC: EN, IOSQES=6 (64B), IOCQES=4 (16B), MPS=0 (4 KiB),
        // CSS=0 (NVM command set).
        mmio.write32(REG_CC, CC_EN | (6 << 16) | (4 << 20));
        let start = rdtsc();
        loop {
            let csts = mmio.read32(REG_CSTS);
            if csts & CSTS_CFS != 0 {
                return Err(RawDiskError::Io(csts));
            }
            if csts & CSTS_RDY != 0 {
                break;
            }
            if elapsed_ms(start, timeout_ms.max(5000)) {
                return Err(RawDiskError::Timeout);
            }
            core::hint::spin_loop();
        }

        let mut controller = NvmeController {
            mmio,
            doorbell_stride,
            admin: Queue {
                qid: 0,
                size: queue_size,
                sq_phys: asq_phys,
                sq_virt: asq_virt,
                cq_phys: acq_phys,
                cq_virt: acq_virt,
                sq_tail: 0,
                cq_head: 0,
                phase: true,
                next_cid: 1,
            },
            io: None,
            namespaces: Vec::new(),
            bounce_phys,
            bounce_virt,
            prp_list_phys,
            prp_list_virt,
            max_transfer: BOUNCE_BYTES,
            _pool: pool,
        };

        // Identify Controller.
        let idc = {
            let cmd = nvme_command(
                nvme_admin::IDENTIFY,
                0, // CID filled by submit
                0,
                controller.bounce_phys,
                0,
                1, // CNS=1: controller
                0,
                0,
                0,
            );
            controller.admin_command(cmd)?;
            let mut data = [0u8; 4096];
            unsafe {
                core::ptr::copy_nonoverlapping(controller.bounce_virt, data.as_mut_ptr(), 4096);
            }
            parse_identify_controller(&data)
        };
        if idc.mdts > 0 {
            let mdts_bytes = (4096usize << mpsmin) << idc.mdts;
            controller.max_transfer = BOUNCE_BYTES.min(mdts_bytes).max(4096);
        }
        log.push(alloc::format!(
            "NVMe: {} (serial {}), {} namespace(s)",
            idc.model,
            idc.serial,
            idc.num_namespaces
        ));

        // One I/O queue pair: Set Features (Number of Queues),
        // then Create IO CQ, then Create IO SQ.
        let cmd = nvme_command(
            nvme_admin::SET_FEATURES,
            0,
            0,
            0,
            0,
            0x07, // FID: Number of Queues
            0,    // NCQR=0, NCQS=0 -> one pair
            0,
            0,
        );
        controller.admin_command(cmd)?;

        let (io_cq_phys, io_cq_virt) = controller
            ._pool
            .alloc(queue_size * 16, 4096)
            .ok_or(RawDiskError::Io(0))?;
        let (io_sq_phys, io_sq_virt) = controller
            ._pool
            .alloc(queue_size * 64, 4096)
            .ok_or(RawDiskError::Io(0))?;
        let cmd = nvme_command(
            nvme_admin::CREATE_IO_CQ,
            0,
            0,
            io_cq_phys,
            0,
            1 | ((queue_size as u32 - 1) << 16), // QID=1, QSIZE
            1,                                    // PC=1, IEN=0
            0,
            0,
        );
        controller.admin_command(cmd)?;
        let cmd = nvme_command(
            nvme_admin::CREATE_IO_SQ,
            0,
            0,
            io_sq_phys,
            0,
            1 | ((queue_size as u32 - 1) << 16), // QID=1, QSIZE
            1 | (1 << 16),                        // PC=1, CQID=1
            0,
            0,
        );
        controller.admin_command(cmd)?;
        controller.io = Some(Queue {
            qid: 1,
            size: queue_size,
            sq_phys: io_sq_phys,
            sq_virt: io_sq_virt,
            cq_phys: io_cq_phys,
            cq_virt: io_cq_virt,
            sq_tail: 0,
            cq_head: 0,
            phase: true,
            next_cid: 1,
        });

        // Probe namespaces. Ask for the active namespace list
        // (Identify CNS=2) first: NN can be large (QEMU reports
        // 256) with only one active namespace. Fall back to
        // probing 1..=min(NN,16) if the list is unavailable.
        let mut nsids: Vec<u32> = Vec::new();
        {
            let cmd = nvme_command(
                nvme_admin::IDENTIFY,
                0,
                0,
                controller.bounce_phys,
                0,
                2, // CNS=2: active namespace ID list
                0,
                0,
                0,
            );
            if controller.admin_command(cmd).is_ok() {
                for i in 0..1024 {
                    let nsid = unsafe {
                        read_volatile(controller.bounce_virt.add(i * 4) as *const u32)
                    };
                    if nsid == 0 {
                        break;
                    }
                    nsids.push(nsid);
                    if nsids.len() >= 16 {
                        break;
                    }
                }
            }
        }
        if nsids.is_empty() {
            nsids = (1..=idc.num_namespaces.min(16)).collect();
        }
        for nsid in nsids {
            let cmd = nvme_command(
                nvme_admin::IDENTIFY,
                0,
                nsid,
                controller.bounce_phys,
                0,
                0, // CNS=0: namespace
                0,
                0,
                0,
            );
            if controller.admin_command(cmd).is_err() {
                continue;
            }
            let mut data = [0u8; 4096];
            unsafe {
                core::ptr::copy_nonoverlapping(controller.bounce_virt, data.as_mut_ptr(), 4096);
            }
            let Some(idn) = parse_identify_namespace(&data) else {
                continue;
            };
            if idn.lba_bytes != 512 && idn.lba_bytes != 4096 {
                log.push(alloc::format!(
                    "NVMe: ns{} skipped ({}-byte LBA unsupported)",
                    nsid,
                    idn.lba_bytes
                ));
                continue;
            }
            let info = NvmeNamespaceInfo {
                nsid,
                model: idc.model.clone(),
                sectors512: idn.nsze * (idn.lba_bytes as u64 / 512),
                lba_bytes: idn.lba_bytes,
            };
            log.push(alloc::format!("NVMe: {}", info.describe()));
            controller.namespaces.push(info);
        }
        Ok((controller, log))
    }

    /// Namespaces found at probe time.
    pub fn namespaces(&self) -> Vec<NvmeNamespaceInfo> {
        self.namespaces.clone()
    }

    fn admin_command(&mut self, cmd: [u8; 64]) -> Result<u32, RawDiskError> {
        // Split borrow: submit needs &self (MMIO) + &mut queue.
        let mmio_base = self.mmio.base;
        let stride = self.doorbell_stride;
        let view = NvmeControllerView {
            base: mmio_base,
            stride,
        };
        view.submit(&mut self.admin, cmd)
    }

    fn io_command(&mut self, cmd: [u8; 64]) -> Result<u32, RawDiskError> {
        let view = NvmeControllerView {
            base: self.mmio.base,
            stride: self.doorbell_stride,
        };
        let io = self.io.as_mut().ok_or(RawDiskError::NoDevice)?;
        view.submit(io, cmd)
    }

    fn namespace(&self, nsid: u32) -> Option<&NvmeNamespaceInfo> {
        self.namespaces.iter().find(|n| n.nsid == nsid)
    }

    /// Set up PRP1/PRP2 for a bounce-buffer transfer of `bytes`.
    fn prps(&mut self, bytes: usize) -> (u64, u64) {
        let (prp1, is_list, list) = prp_entries(self.bounce_phys, bytes);
        if is_list {
            unsafe {
                for (i, entry) in list.iter().enumerate() {
                    write_volatile(
                        self.prp_list_virt.add(i * 8) as *mut u64,
                        *entry,
                    );
                }
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            (prp1, self.prp_list_phys)
        } else if let Some(second) = list.first() {
            (prp1, *second)
        } else {
            (prp1, 0)
        }
    }

    /// One Read/Write of `bytes` (multiple of the LBA size) at
    /// logical block `slba`, through the bounce buffer.
    fn rw_blocks(
        &mut self,
        nsid: u32,
        write: bool,
        slba: u64,
        bytes: usize,
    ) -> Result<(), RawDiskError> {
        let lba_bytes = self.namespace(nsid).ok_or(RawDiskError::NoDevice)?.lba_bytes;
        let nlb = (bytes as u32) / lba_bytes;
        let (prp1, prp2) = self.prps(bytes);
        let cmd = nvme_rw_command(write, 0, nsid, slba, nlb, prp1, prp2);
        self.io_command(cmd)?;
        Ok(())
    }

    /// Read 512-byte sectors from namespace `nsid`.
    pub fn read_sectors(
        &mut self,
        nsid: u32,
        lba: u64,
        buf: &mut [u8],
    ) -> Result<(), RawDiskError> {
        let (sectors512, lba_bytes) = {
            let n = self.namespace(nsid).ok_or(RawDiskError::NoDevice)?;
            (n.sectors512, n.lba_bytes)
        };
        if buf.len() % 512 != 0 || lba + (buf.len() as u64 / 512) > sectors512 {
            return Err(RawDiskError::OutOfRange);
        }
        if lba_bytes == 512 {
            let mut done = 0usize;
            while done < buf.len() {
                let chunk = (buf.len() - done).min(self.max_transfer);
                self.rw_blocks(nsid, false, lba + (done as u64 / 512), chunk)?;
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
        self.rmw(nsid, lba, buf, false)
    }

    /// Write 512-byte sectors to namespace `nsid` (FUA writes).
    pub fn write_sectors(
        &mut self,
        nsid: u32,
        lba: u64,
        buf: &[u8],
    ) -> Result<(), RawDiskError> {
        let (sectors512, lba_bytes) = {
            let n = self.namespace(nsid).ok_or(RawDiskError::NoDevice)?;
            (n.sectors512, n.lba_bytes)
        };
        if buf.len() % 512 != 0 || lba + (buf.len() as u64 / 512) > sectors512 {
            return Err(RawDiskError::OutOfRange);
        }
        if lba_bytes == 512 {
            let mut done = 0usize;
            while done < buf.len() {
                let chunk = (buf.len() - done).min(self.max_transfer);
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        buf[done..].as_ptr(),
                        self.bounce_virt,
                        chunk,
                    );
                }
                self.rw_blocks(nsid, true, lba + (done as u64 / 512), chunk)?;
                done += chunk;
            }
            return Ok(());
        }
        let mut tmp = alloc::vec![0u8; buf.len()];
        tmp.copy_from_slice(buf);
        self.rmw(nsid, lba, &mut tmp, true)
    }

    /// Flush the namespace write cache (writes already use FUA;
    /// this is belt-and-braces for the installer).
    pub fn flush(&mut self, nsid: u32) -> Result<(), RawDiskError> {
        let cmd = nvme_command(nvme_io::FLUSH, 0, nsid, 0, 0, 0, 0, 0, 0);
        self.io_command(cmd)?;
        Ok(())
    }

    /// 4K-LBA path: one 4096-byte block at a time.
    fn rmw(
        &mut self,
        nsid: u32,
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
                    self.rw_blocks(nsid, false, block, 4096)?;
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
                self.rw_blocks(nsid, true, block, 4096)?;
            } else {
                self.rw_blocks(nsid, false, block, 4096)?;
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

/// Borrow-split helper: MMIO access without owning the queues.
struct NvmeControllerView {
    base: usize,
    stride: usize,
}

impl NvmeControllerView {
    fn submit(&self, queue: &mut Queue, cmd: [u8; 64]) -> Result<u32, RawDiskError> {
        // Reuse the controller implementation through a temporary
        // view of the same registers.
        let mmio = Mmio { base: self.base };
        let cid = queue.next_cid;
        queue.next_cid = queue.next_cid.wrapping_add(1).max(1);
        let mut cmd = cmd;
        cmd[2..4].copy_from_slice(&cid.to_le_bytes());
        unsafe {
            core::ptr::copy_nonoverlapping(
                cmd.as_ptr(),
                queue.sq_virt.add(queue.sq_tail * 64),
                64,
            );
        }
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        queue.sq_tail = (queue.sq_tail + 1) % queue.size;
        let sq_doorbell = DOORBELL_BASE + (2 * queue.qid as usize) * self.stride;
        mmio.write32(sq_doorbell, queue.sq_tail as u32);

        let start = rdtsc();
        loop {
            let cqe = unsafe { queue.cq_virt.add(queue.cq_head * 16) };
            let dw3 = unsafe { read_volatile(cqe.add(12) as *const u32) };
            let (phase, status) = nvme_cqe_status(dw3);
            if phase == queue.phase {
                let dw0 = unsafe { read_volatile(cqe as *const u32) };
                let cqe_cid = unsafe { read_volatile(cqe.add(12) as *const u16) };
                queue.cq_head += 1;
                if queue.cq_head == queue.size {
                    queue.cq_head = 0;
                    queue.phase = !queue.phase;
                }
                let cq_doorbell =
                    DOORBELL_BASE + (2 * queue.qid as usize + 1) * self.stride;
                mmio.write32(cq_doorbell, queue.cq_head as u32);
                if cqe_cid != cid {
                    return Err(RawDiskError::Io(0xFFFF));
                }
                if status != 0 {
                    return Err(RawDiskError::Io(status));
                }
                return Ok(dw0);
            }
            if mmio.read32(REG_CSTS) & CSTS_CFS != 0 {
                return Err(RawDiskError::Io(CSTS_CFS));
            }
            if elapsed_ms(start, 10_000) {
                return Err(RawDiskError::Timeout);
            }
            core::hint::spin_loop();
        }
    }
}

// The controller holds raw MMIO/DMA pointers. It is only ever
// accessed under the kernel's storage mutex, single-threaded.
unsafe impl Send for NvmeController {}

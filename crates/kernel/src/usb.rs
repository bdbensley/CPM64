//! Kernel USB glue: find the xHCI controller, map its MMIO BAR,
//! hand it a DMA pool, enumerate devices, and expose the result to
//! the console (HID keyboard), the disk layer (mass storage), and
//! the CCP (`USB` rescan command).
//!
//! The controller lives in a global mutex. All USB traffic is
//! polled and single-threaded: keyboard polling happens from the
//! console read path, storage I/O from BDOS disk calls, and the two
//! never nest (a BDOS call that reads the console does not touch
//! disks, and vice versa).

use crate::memory::BootFrameAllocator;
use crate::mmio::{map_bar, XHCI_MMIO_BASE};
use alloc::string::String;
use alloc::vec::Vec;
use bios::pci::PciAddress;
use bios::rawdisk::RawDiskError;
use bios::timing::{ms_since, rdtsc};
use bios::usb::{probe_caps, DmaPool, StorageDevice, UsbController};
use cpmfs::{Disk, DiskError};
use spin::Mutex;
use x86_64::structures::paging::OffsetPageTable;

const MMIO_VIRT_BASE: u64 = XHCI_MMIO_BASE;
/// DMA pool: sized from controller capabilities (real xHCI parts
/// can demand up to 1023 scratchpad pages = 4 MiB; QEMU asks for
/// almost none). Floor covers rings/contexts/buffers for a handful
/// of devices incl. rescans; cap keeps a pathological controller
/// from eating the machine. Bump-allocated, never freed.
const DMA_POOL_MIN_PAGES: usize = 64; // 256 KiB
const DMA_POOL_MAX_PAGES: usize = 4096; // 16 MiB
const DMA_POOL_DEVICE_PAGES: usize = 256; // 1 MiB for devices

pub static USB: Mutex<Option<UsbController>> = Mutex::new(None);
/// Storage LUNs known to the drive table, for rescan diffing.
static KNOWN_STORAGE: Mutex<Vec<StorageDevice>> = Mutex::new(Vec::new());

/// Boot progress sink: main lends us its console for the duration
/// of `init` (single-threaded, cleared before return) so the xHCI
/// driver can turn a classic `- \\ | /` spinner with the current
/// stage on the "Boot: scanning USB (xHCI)" line instead of
/// sitting silent for seconds on real hardware.
static mut PROGRESS_CONSOLE: Option<*mut crate::console::DualConsole> = None;
static mut PROGRESS_SUFFIX_LEN: usize = 0;
static mut PROGRESS_FRAME: usize = 0;

fn progress_render(label: Option<&str>) {
    unsafe {
        let Some(ptr) = PROGRESS_CONSOLE else { return };
        let console = &mut *ptr;
        if let Some(label) = label {
            // Erase previous " [stage] X" suffix, write the new one.
            for _ in 0..PROGRESS_SUFFIX_LEN {
                console.write_str("\u{8}");
            }
            for _ in 0..PROGRESS_SUFFIX_LEN {
                console.write_str(" ");
            }
            for _ in 0..PROGRESS_SUFFIX_LEN {
                console.write_str("\u{8}");
            }
            let suffix = alloc::format!(" [{}] -", label);
            PROGRESS_SUFFIX_LEN = suffix.chars().count();
            PROGRESS_FRAME = 0;
            console.write_str(&suffix);
        } else if PROGRESS_SUFFIX_LEN > 0 {
            PROGRESS_FRAME = (PROGRESS_FRAME + 1) % 4;
            let frame = ["-", "\\", "|", "/"][PROGRESS_FRAME];
            console.write_str("\u{8}");
            console.write_str(frame);
        }
    }
}

fn progress_clear(console: &mut crate::console::DualConsole) {
    unsafe {
        for _ in 0..PROGRESS_SUFFIX_LEN {
            console.write_str("\u{8}");
        }
        for _ in 0..PROGRESS_SUFFIX_LEN {
            console.write_str(" ");
        }
        for _ in 0..PROGRESS_SUFFIX_LEN {
            console.write_str("\u{8}");
        }
        PROGRESS_SUFFIX_LEN = 0;
        PROGRESS_CONSOLE = None;
    }
}

/// Initialise USB: find xHCI, map BAR0, create the controller,
/// enumerate ports (recursing into hubs), probe storage LUNs.
/// Returns (log lines, storage devices). Never fails hard: a
/// machine with no xHCI simply gets no USB, as before.
pub fn init(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    phys_mem_offset: u64,
    xhci: Option<PciAddress>,
    console: &mut crate::console::DualConsole,
) -> (Vec<String>, Vec<StorageDevice>) {
    unsafe {
        PROGRESS_CONSOLE = Some(console as *mut _);
        PROGRESS_SUFFIX_LEN = 0;
        PROGRESS_FRAME = 0;
    }
    let result = init_inner(mapper, frame_allocator, phys_mem_offset, xhci);
    progress_clear(console);
    result
}

fn init_inner(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    phys_mem_offset: u64,
    xhci: Option<PciAddress>,
) -> (Vec<String>, Vec<StorageDevice>) {
    let mut log = Vec::new();
    let pci = match xhci {
        Some(p) => p,
        None => {
            log.push(String::from("USB: no xHCI controller found"));
            return (log, Vec::new());
        }
    };
    let (bar_phys, bar_size) = match pci.bar0_mmio() {
        Some(v) => v,
        None => {
            log.push(String::from("USB: xHCI BAR0 is not MMIO"));
            return (log, Vec::new());
        }
    };
    pci.enable_mmio_and_bus_master();

    // Map the BAR (uncached) at MMIO_VIRT_BASE.
    if !map_bar(mapper, frame_allocator, MMIO_VIRT_BASE, bar_phys, bar_size) {
        log.push(String::from("USB: could not map xHCI MMIO"));
        return (log, Vec::new());
    }

    // Size the DMA pool from the controller's own demands, and log
    // them: a boot photo then pinpoints any future failure.
    let caps = match probe_caps(MMIO_VIRT_BASE as usize) {
        Some(c) => c,
        None => {
            log.push(String::from("USB: xHCI caps unreadable"));
            return (log, Vec::new());
        }
    };
    let need_pages = caps.init_pool_bytes().div_ceil(4096) + DMA_POOL_DEVICE_PAGES;
    let pool_pages = need_pages
        .max(DMA_POOL_MIN_PAGES)
        .min(DMA_POOL_MAX_PAGES);
    log.push(alloc::format!(
        "USB: xHCI {} slots ({} enabled), {} ports, ctx {}, {} scratchpads, DMA pool {} KiB",
        caps.max_slots,
        caps.enabled_slots(),
        caps.max_ports,
        caps.ctx_size,
        caps.max_scratchpads,
        pool_pages * 4
    ));
    if need_pages > DMA_POOL_MAX_PAGES {
        log.push(alloc::format!(
            "USB: xHCI needs {} KiB DMA, over {} KiB cap; not starting",
            need_pages * 4,
            DMA_POOL_MAX_PAGES * 4
        ));
        return (log, Vec::new());
    }
    // DMA pool from physically contiguous frames, accessed through
    // the physical-memory offset mapping.
    let dma_phys = match frame_allocator.allocate_contiguous(pool_pages) {
        Some(p) => p.as_u64(),
        None => {
            log.push(alloc::format!(
                "USB: no contiguous memory for {} KiB DMA pool",
                pool_pages * 4
            ));
            return (log, Vec::new());
        }
    };
    let pool = DmaPool::new(
        dma_phys,
        (phys_mem_offset + dma_phys) as usize,
        pool_pages * 4096,
    );

    let mut controller = match UsbController::new_with_progress(
        pci,
        MMIO_VIRT_BASE as usize,
        pool,
        Some(progress_render),
    ) {
        Ok(c) => c,
        Err(e) => {
            log.push(alloc::format!("USB: xHCI init failed ({:?})", e));
            return (log, Vec::new());
        }
    };
    log.push(alloc::format!(
        "USB: xHCI controller at PCI {:02x}:{:02x}.{} ({} ports, DMA {}/{} KiB used)",
        pci.bus,
        pci.device,
        pci.function,
        controller.max_ports(),
        controller.pool_used() / 1024,
        controller.pool_size() / 1024
    ));
    log.push(alloc::format!(
        "USB: xHCI timing handoff {} ms, reset/run {} ms, port power {} ms",
        controller.init_handoff_ms, controller.init_reset_ms, controller.init_power_ms
    ));
    let t_enum = rdtsc();
    log.extend(controller.enumerate_all());
    let enum_ms = ms_since(t_enum);
    let t_storage = rdtsc();
    let storage = controller.storage_devices();
    log.push(alloc::format!(
        "USB: timing enumerate {} ms, storage probe {} ms",
        enum_ms,
        ms_since(t_storage)
    ));
    // Spinner is a boot-line affair; later rescans/IMPORT report
    // through their own log lines and spinner.
    controller.set_progress(None);
    for dev in &storage {
        log.push(alloc::format!(
            "USB: storage slot {} LUN {} ({} blocks x {} bytes)",
            dev.slot_id,
            dev.lun,
            dev.num_blocks,
            dev.block_size
        ));
    }
    *KNOWN_STORAGE.lock() = storage.clone();
    *USB.lock() = Some(controller);
    (log, storage)
}

/// Poll the USB keyboard; one console byte if a key was pressed.
pub fn poll_keyboard() -> Option<u8> {
    USB.lock().as_mut().and_then(|c| c.poll_keyboard())
}

pub fn keyboard_ready() -> bool {
    USB.lock()
        .as_mut()
        .map(|c| c.keyboard_ready())
        .unwrap_or(false)
}

pub fn has_keyboard() -> bool {
    USB.lock()
        .as_ref()
        .map(|c| c.has_keyboard())
        .unwrap_or(false)
}

/// Rescan for hot-plugged/removed devices. Returns (log lines,
/// newly appeared storage LUNs the caller should mount).
pub fn rescan() -> (Vec<String>, Vec<StorageDevice>) {
    let mut guard = USB.lock();
    let controller = match guard.as_mut() {
        Some(c) => c,
        None => return (alloc::vec![String::from("USB: no xHCI controller")], Vec::new()),
    };
    let mut log = controller.rescan();
    let current = controller.storage_devices();
    let mut known = KNOWN_STORAGE.lock();
    let new_devices: Vec<StorageDevice> = current
        .iter()
        .filter(|d| {
            !known
                .iter()
                .any(|k| k.slot_id == d.slot_id && k.lun == d.lun)
        })
        .cloned()
        .collect();
    for dev in &new_devices {
        log.push(alloc::format!(
            "USB: storage slot {} LUN {} ({} blocks x {} bytes)",
            dev.slot_id,
            dev.lun,
            dev.num_blocks,
            dev.block_size
        ));
    }
    *known = current;
    (log, new_devices)
}

/// Device list lines for the CCP `USB` command.
pub fn device_lines() -> Vec<String> {
    let guard = USB.lock();
    match guard.as_ref() {
        None => alloc::vec![String::from("USB: no xHCI controller")],
        Some(controller) => {
            let devices = controller.devices();
            if devices.is_empty() {
                return alloc::vec![String::from("USB: no devices")];
            }
            devices
                .iter()
                .map(|d| {
                    alloc::format!(
                        "USB slot {} port {} {:04x}:{:04x} {}",
                        d.slot_id,
                        d.root_port,
                        d.vendor_id,
                        d.product_id,
                        match d.kind {
                            bios::usb::UsbDeviceKind::Keyboard => "keyboard",
                            bios::usb::UsbDeviceKind::Storage => "storage",
                            bios::usb::UsbDeviceKind::Hub => "hub",
                            bios::usb::UsbDeviceKind::Other => "device",
                        }
                    )
                })
                .collect()
        }
    }
}

/// Adapter: one USB storage LUN as a `cpmfs::Disk` of 512-byte
/// sectors, starting at `base_lba512` on the device (0 for a data
/// stick, INSTALL_CPM_LBA for the boot/install stick). The window
/// is the 8 MiB CP/M disk; sectors outside it fail.
pub struct UsbDiskAdapter {
    pub device: StorageDevice,
    pub base_lba512: u64,
    pub sectors: u64,
}

impl Disk for UsbDiskAdapter {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        if lba >= self.sectors {
            return Err(DiskError::OutOfRange);
        }
        let mut guard = USB.lock();
        let controller = guard.as_mut().ok_or(DiskError::Io)?;
        controller
            .storage_read_sector(&self.device, self.base_lba512 + lba, buf)
            .map_err(|_| DiskError::Io)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        if lba >= self.sectors {
            return Err(DiskError::OutOfRange);
        }
        let mut guard = USB.lock();
        let controller = guard.as_mut().ok_or(DiskError::Io)?;
        controller
            .storage_write_sector(&self.device, self.base_lba512 + lba, buf)
            .map_err(|_| DiskError::Io)
    }

    fn num_sectors(&self) -> u64 {
        self.sectors
    }
}

/// Latest USB enumeration failures (IMPORT /DIAG).
pub fn enum_failures() -> Vec<String> {
    USB.lock()
        .as_ref()
        .map(|c| c.enum_failures())
        .unwrap_or_default()
}

/// Storage LUNs currently known (installer source/target list).
pub fn known_storage() -> Vec<StorageDevice> {
    KNOWN_STORAGE.lock().clone()
}

fn find_storage(slot: u8, lun: u8) -> Option<StorageDevice> {
    KNOWN_STORAGE
        .lock()
        .iter()
        .find(|d| d.slot_id == slot && d.lun == lun)
        .copied()
}

/// Raw read of 512-byte sectors from a USB storage LUN
/// (installer copy path).
pub fn raw_read_sectors(
    slot: u8,
    lun: u8,
    lba: u64,
    buf: &mut [u8],
) -> Result<(), RawDiskError> {
    let device = find_storage(slot, lun).ok_or(RawDiskError::NoDevice)?;
    let total512 = device.num_blocks * (device.block_size as u64) / 512;
    if lba + (buf.len() as u64 / 512) > total512 {
        return Err(RawDiskError::OutOfRange);
    }
    USB.lock()
        .as_mut()
        .ok_or(RawDiskError::NoDevice)?
        .storage_read_sectors(&device, lba, buf)
        .map_err(|_| RawDiskError::Io(0))
}

/// Raw write of 512-byte sectors to a USB storage LUN
/// (installer copy path).
pub fn raw_write_sectors(
    slot: u8,
    lun: u8,
    lba: u64,
    buf: &[u8],
) -> Result<(), RawDiskError> {
    let device = find_storage(slot, lun).ok_or(RawDiskError::NoDevice)?;
    let total512 = device.num_blocks * (device.block_size as u64) / 512;
    if lba + (buf.len() as u64 / 512) > total512 {
        return Err(RawDiskError::OutOfRange);
    }
    USB.lock()
        .as_mut()
        .ok_or(RawDiskError::NoDevice)?
        .storage_write_sectors(&device, lba, buf)
        .map_err(|_| RawDiskError::Io(0))
}

/// Flush one USB storage LUN's write cache (shutdown sync).
pub fn sync_storage(slot: u8, lun: u8) {
    if let Some(device) = find_storage(slot, lun) {
        if let Some(controller) = USB.lock().as_mut() {
            let _ = controller.storage_sync(&device);
        }
    }
}

/// Flush every known USB storage LUN (shutdown sync).
pub fn sync_all_storage() {
    for device in known_storage() {
        sync_storage(device.slot_id, device.lun);
    }
}

//! xHCI host-controller driver (polling), USB enumeration, HID boot
//! keyboard, and bulk-only-transport (BOT) mass storage.
//!
//! Design notes:
//! * **Polling only.** The kernel has no IDT, so the event ring is
//!   polled and transfers complete by spinning with a TSC timeout.
//!   Interrupts are never enabled on the controller.
//! * **DMA from a fixed pool.** The kernel hands us a physically
//!   contiguous pool (physical + virtual base); all rings, contexts
//!   and transfer buffers are bump-allocated from it, so later
//!   rescans need no allocator plumbing. Nothing is freed (device
//!   removal leaks its slot/ring memory until reboot — documented
//!   limitation, fine for a CP/M machine).
//! * **Enumeration** walks every root-hub port, resets connected
//!   ports, and recurses into external hubs (route strings + TT
//!   fields for FS/LS devices behind a HS hub).
//! * **Keyboard**: HID boot protocol, one interrupt-IN TRB kept
//!   queued — but only queued after SET_CONFIGURATION and
//!   SET_PROTOCOL, since an IN token to an unconfigured endpoint
//!   STALLs on real hardware and halts the endpoint in the xHC
//!   (v0.3.4 Dell: enumerated, never typed). Error completions
//!   recover via Reset Endpoint + Set TR Dequeue + clear-halt.
//!   Reports are diffed into console bytes
//!   ([`crate::usb_pure::HidKeyboardState`]).
//! * **Storage**: BOT + SCSI READ(10)/WRITE(10) with FUA on writes,
//!   512-byte CP/M sectors mapped onto the device block size
//!   (read-modify-write when the device block is larger). Every
//!   LUN is a separate [`StorageDevice`].
//!
//! The driver is single-threaded: the kernel serialises all calls
//! behind one mutex, and a transfer in progress is never re-entered
//! (keyboard polling happens only from the console read path, disk
//! I/O only from BDOS calls, never nested).

use crate::dma::DmaPool;
use crate::pci::PciAddress;
use crate::timing::{delay_ms, ms_since, rdtsc};
use crate::usb_pure::{
    build_cbw, parse_config_descriptor, parse_csw, parse_device_descriptor, scsi_inquiry,
    scsi_read10, scsi_read_capacity10, scsi_request_sense, scsi_sync_cache10, scsi_test_unit_ready,
    scsi_write10,
    setup_packet, ConfigDescriptor, HidKeyboardState, Trb,
};
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::ptr::{read_volatile, write_volatile};

// ------------------------------------------------------------------
// Errors, timing, DMA pool
// ------------------------------------------------------------------

/// Boot/rescan progress sink. The kernel renders a classic
/// `- \\ | /` spinner plus the current stage; `None` label means
/// just advance the spinner. Called from polling waits, throttled
/// by the driver to roughly every 100 ms.
pub type ProgressFn = fn(Option<&str>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbError {
    /// No xHCI controller found / BAR unusable.
    NoController,
    /// Controller did not come up (reset/run timeout).
    ControllerInit,
    /// DMA pool exhausted.
    OutOfMemory,
    /// A command/transfer did not complete in time.
    Timeout,
    /// xHCI completion code (non-success).
    Completion(u32),
    /// Device answered but not as expected (bad descriptor, CSW...).
    Protocol,
    /// SCSI command failed (sense key in the payload).
    Scsi(u8),
    /// No such device/slot (removed, or never enumerated).
    NoDevice,
}


// ------------------------------------------------------------------

// Register access helpers
// ------------------------------------------------------------------

struct Mmio {
    base: usize, // virtual address of BAR0
}

impl Mmio {
    fn read32(&self, offset: usize) -> u32 {
        unsafe { read_volatile((self.base + offset) as *const u32) }
    }
    fn write32(&self, offset: usize, value: u32) {
        unsafe { write_volatile((self.base + offset) as *mut u32, value) }
    }
    #[allow(dead_code)]
    fn read64(&self, offset: usize) -> u64 {
        let lo = self.read32(offset) as u64;
        let hi = self.read32(offset + 4) as u64;
        (hi << 32) | lo
    }
    fn write64(&self, offset: usize, value: u64) {
        self.write32(offset, value as u32);
        self.write32(offset + 4, (value >> 32) as u32);
    }
}

// Capability registers (offsets from BAR base).
const CAP_CAPLENGTH: usize = 0x00;
const CAP_HCSPARAMS1: usize = 0x04;
const CAP_HCSPARAMS2: usize = 0x08;
const CAP_HCCPARAMS1: usize = 0x10;
const CAP_DBOFF: usize = 0x14;
const CAP_RTSOFF: usize = 0x18;

// Operational registers (offsets from op base = BAR + CAPLENGTH).
const OP_USBCMD: usize = 0x00;
const OP_USBSTS: usize = 0x04;
const OP_PAGESIZE: usize = 0x08;
const OP_DNCTRL: usize = 0x14;
const OP_CRCR: usize = 0x18;
const OP_DCBAAP: usize = 0x30;
const OP_CONFIG: usize = 0x38;
const OP_PORTSC: usize = 0x400; // + 0x10 per port

const USBCMD_RS: u32 = 1 << 0;
const USBCMD_HCRST: u32 = 1 << 1;
const USBSTS_HCH: u32 = 1 << 0;
const USBSTS_CNR: u32 = 1 << 11;

// PORTSC bits.
const PORTSC_CCS: u32 = 1 << 0;
const PORTSC_PED: u32 = 1 << 1;
const PORTSC_PR: u32 = 1 << 4;
const PORTSC_PP: u32 = 1 << 9;
const PORTSC_CHANGE_MASK: u32 = 0x00FE_0000; // CSC..CEC (bits 17-23)
const PORTSC_PRESERVE_MASK: u32 = (1 << 9) /* PP */ | (0x3 << 14) /* PIC */
    | (0x7 << 25) /* WCE/WDE/WOE */;

fn port_speed(portsc: u32) -> u8 {
    ((portsc >> 10) & 0xF) as u8
}

/// USB speed codes as used in slot contexts / PORTSC.
pub mod speed {
    pub const FULL: u8 = 1;
    pub const LOW: u8 = 2;
    pub const HIGH: u8 = 3;
    pub const SUPER: u8 = 4;
    pub const SUPER_PLUS: u8 = 5;
}

// TRB types.
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_ENDPOINT: u32 = 12;
const TRB_EVALUATE_CONTEXT: u32 = 13;
const TRB_RESET_ENDPOINT: u32 = 14;
const TRB_SET_TR_DEQUEUE: u32 = 16;
const TRB_TRANSFER_EVENT: u32 = 32;
const TRB_COMMAND_COMPLETION: u32 = 33;
const TRB_PORT_STATUS_EVENT: u32 = 34;

const CC_SUCCESS: u32 = 1;
const CC_SHORT_PACKET: u32 = 13;
const CC_STALL: u32 = 6;

const RING_TRBS: usize = 64;

// ------------------------------------------------------------------
// Transfer / command ring
// ------------------------------------------------------------------

struct Ring {
    phys: u64,
    virt: *mut u8,
    /// Next TRB index to write (last slot is the Link TRB).
    index: usize,
    cycle: bool,
}

impl Ring {
    fn new(pool: &mut DmaPool) -> Result<Ring, UsbError> {
        let (phys, virt) = pool
            .alloc(RING_TRBS * 16, 64)
            .ok_or(UsbError::OutOfMemory)?;
        let mut ring = Ring {
            phys,
            virt,
            index: 0,
            cycle: true,
        };
        ring.write_link(true);
        Ok(ring)
    }

    fn write_trb_at(&self, index: usize, trb: &Trb) {
        let bytes = trb.to_bytes();
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.virt.add(index * 16), 16);
        }
    }

    fn write_link(&mut self, cycle: bool) {
        let mut link = crate::usb_pure::link_trb(self.phys, true);
        if cycle {
            link.control |= 1;
        }
        self.write_trb_at(RING_TRBS - 1, &link);
    }

    /// Enqueue a TRB, stamping the current cycle bit. Returns the
    /// physical address of the TRB (for matching its event).
    fn enqueue(&mut self, mut trb: Trb) -> u64 {
        if self.index == RING_TRBS - 1 {
            // Wrap: the Link TRB carries the cycle bit the hardware
            // is currently expecting, then toggles producer cycle.
            self.write_link(self.cycle);
            self.cycle = !self.cycle;
            self.index = 0;
        }
        if self.cycle {
            trb.control |= 1;
        } else {
            trb.control &= !1;
        }
        let addr = self.phys + (self.index as u64) * 16;
        self.write_trb_at(self.index, &trb);
        self.index += 1;
        addr
    }

    /// Physical address + cycle bit of the next enqueue position,
    /// for Set TR Dequeue Pointer after a stall.
    fn dequeue_state(&self) -> (u64, bool) {
        if self.index == RING_TRBS - 1 {
            (self.phys, !self.cycle)
        } else {
            (self.phys + (self.index as u64) * 16, self.cycle)
        }
    }
}

// ------------------------------------------------------------------
// Devices
// ------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbDeviceKind {
    Keyboard,
    Storage,
    Hub,
    Other,
}

/// What the kernel/CCP needs to know about an enumerated device.
#[derive(Clone, Debug)]
pub struct UsbDeviceInfo {
    pub slot_id: u8,
    pub root_port: u8,
    pub speed: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub kind: UsbDeviceKind,
    /// For hubs: number of downstream ports. Else 0.
    pub hub_ports: u8,
}

/// One mass-storage LUN, ready to back a CP/M drive letter.
#[derive(Clone, Copy, Debug)]
pub struct StorageDevice {
    pub slot_id: u8,
    pub lun: u8,
    /// Device block size in bytes (512 on almost every stick).
    pub block_size: u32,
    /// Number of device blocks.
    pub num_blocks: u64,
}

#[allow(dead_code)]
struct Endpoint {
    dci: u8,
    address: u8,
    max_packet: u16,
    b_interval: u8,
    interval_ctx: u32,
    ring: Ring,
}

#[allow(dead_code)]
struct Device {
    info: UsbDeviceInfo,
    route_string: u32,
    parent_hub_slot: u8,
    parent_port: u8,
    ep0_ring: Ring,
    endpoints: Vec<Endpoint>,
    // Keyboard state.
    hid: HidKeyboardState,
    hid_ep_dci: u8,
    hid_report_phys: u64,
    hid_report_virt: *mut u8,
    hid_queued: bool,
    /// True only after SET_CONFIGURATION + SET_PROTOCOL: queueing
    /// an interrupt TRB before that lets a real device STALL the
    /// unconfigured endpoint, which halts it in the xHC until a
    /// Reset Endpoint command — the v0.3.4 Dell keyboard bug
    /// (enumerated, "ready", never typed; QEMU NAKs instead).
    hid_ready: bool,
    hid_ep_addr: u8,
    hid_b_interval: u8,
    hid_interval_ctx: u32,
    hid_max_packet: u16,
    hid_protocol_ok: bool,
    hid_idle_ok: bool,
    hid_errors: u32,
    hid_last_cc: u32,
    key_bytes: VecDeque<u8>,
    // Storage endpoints (0 = none).
    bulk_in_dci: u8,
    bulk_out_dci: u8,
    bulk_in_addr: u8,
    bulk_out_addr: u8,
    msc_interface: u8,
    /// Hub downstream ports already enumerated (1-based port numbers).
    hub_done_ports: Vec<u8>,
    /// Set when the device vanished (port disconnect seen on rescan).
    gone: bool,
}

// ------------------------------------------------------------------
// Controller
// ------------------------------------------------------------------

#[allow(dead_code)]
pub struct UsbController {
    mmio: Mmio,
    op_base: usize,
    db_base: usize,
    rt_base: usize,
    max_slots: u8,
    max_ports: u8,
    ctx_size: usize,
    pool: DmaPool,
    cmd_ring: Ring,
    event_ring_phys: u64,
    event_ring_virt: *mut u8,
    event_index: usize,
    event_cycle: bool,
    devices: Vec<Device>,
    /// Transfer/command events collected while waiting for another.
    pending_events: Vec<Trb>,
    /// Scratch DMA buffer for control/bulk data stages (8 KiB).
    scratch_phys: u64,
    scratch_virt: *mut u8,
    cbw_tag: u32,
    dcbaa_phys: u64,
    dcbaa_virt: *mut u8,
    /// USB major version per root port (index port-1; 0 unknown),
    /// from Supported Protocol capabilities.
    port_proto: Vec<u8>,
    /// BIOS legacy handoff outcome, for boot diagnostics.
    handoff: &'static str,
    /// Enumeration stage in progress, for failure diagnostics.
    last_stage: &'static str,
    /// Latest enumeration failure per root port, for IMPORT /DIAG:
    /// a stick that never enumerates must not be reported as
    /// "no FAT partition".
    enum_failures: Vec<(u8, alloc::string::String)>,
    /// Enumeration attempt (0-based) for the device in progress;
    /// later attempts use longer recovery/timeouts.
    enum_attempt: u8,
    diag_printed: bool,
    /// Reentrancy guard: keyboard stall recovery issues commands,
    /// whose wait_event would otherwise re-enter keyboard service.
    kbd_recovering: bool,
    progress: Option<ProgressFn>,
    progress_last: u64,
    /// Init phase timings (approx ms) for the boot log.
    pub init_handoff_ms: u64,
    pub init_reset_ms: u64,
    pub init_power_ms: u64,
}

const SCRATCH_SIZE: usize = 8192;
/// Slots we enable in CONFIG regardless of controller maximum:
/// plenty for keyboard + sticks + hubs, bounds DCBAA/context memory.
pub const MAX_ENABLED_SLOTS: u8 = 32;

/// Controller capabilities that drive DMA sizing, read before any
/// allocation so the kernel can size the pool to the hardware.
/// Real controllers may demand up to 1023 scratchpad pages (4 MiB);
/// QEMU demands almost none, which hid this on the bench.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XhciCaps {
    pub max_slots: u8,
    pub max_ports: u8,
    pub ctx_size: usize,
    pub max_scratchpads: u32,
}

impl XhciCaps {
    pub fn enabled_slots(&self) -> u8 { self.max_slots.min(MAX_ENABLED_SLOTS) }
    /// Bytes the pool must hold for controller init alone:
    /// DCBAA + scratchpad array + scratchpad pages + rings + ERST
    /// + data scratch, with alignment slack.
    pub fn init_pool_bytes(&self) -> usize {
        let dcbaa = 4096;
        let array = if self.max_scratchpads > 0 {
            ((self.max_scratchpads as usize * 8) + 4095) / 4096 * 4096
        } else { 0 };
        let pages = self.max_scratchpads as usize * 4096;
        dcbaa + array + pages + RING_TRBS * 16 * 2 + 64 + SCRATCH_SIZE + 8192
    }
}

/// Read capability registers at BAR0 virtual base (no side effects).
pub fn probe_caps(mmio_virt: usize) -> Option<XhciCaps> {
    let mmio = Mmio { base: mmio_virt };
    let cap_length = (mmio.read32(CAP_CAPLENGTH) & 0xFF) as usize;
    let hcs1 = mmio.read32(CAP_HCSPARAMS1);
    let hcs2 = mmio.read32(CAP_HCSPARAMS2);
    let hcc1 = mmio.read32(CAP_HCCPARAMS1);
    let max_slots = (hcs1 & 0xFF) as u8;
    let max_ports = (hcs1 >> 24) as u8;
    if max_slots == 0 || max_ports == 0 || cap_length == 0 { return None; }
    Some(XhciCaps {
        max_slots,
        max_ports,
        ctx_size: if hcc1 & (1 << 2) != 0 { 64 } else { 32 },
        max_scratchpads: (((hcs2 >> 27) & 0x1F) << 5) | ((hcs2 >> 21) & 0x1F),
    })
}

impl UsbController {
    /// Initialise the controller at `mmio_virt` (the kernel has
    /// mapped BAR0 there). `pci` is used for the BIOS legacy-support
    /// handoff. Does not enumerate ports yet — call
    /// [`Self::enumerate_all`].
    pub fn new(pci: PciAddress, mmio_virt: usize, pool: DmaPool) -> Result<Self, UsbError> {
        Self::new_with_progress(pci, mmio_virt, pool, None)
    }

    pub fn new_with_progress(
        pci: PciAddress,
        mmio_virt: usize,
        pool: DmaPool,
        progress: Option<ProgressFn>,
    ) -> Result<Self, UsbError> {
        let mmio = Mmio { base: mmio_virt };
        let cap_length = (mmio.read32(CAP_CAPLENGTH) & 0xFF) as usize;
        let hcs1 = mmio.read32(CAP_HCSPARAMS1);
        let hcs2 = mmio.read32(CAP_HCSPARAMS2);
        let hcc1 = mmio.read32(CAP_HCCPARAMS1);
        let caps = probe_caps(mmio_virt).ok_or(UsbError::NoController)?;
        let max_slots = caps.enabled_slots();
        let max_ports = caps.max_ports;
        let ctx_size = caps.ctx_size;
        let _ = hcs1;
        let db_base = (mmio.read32(CAP_DBOFF) & !0x3) as usize;
        let rt_base = (mmio.read32(CAP_RTSOFF) & !0x1F) as usize;
        let op_base = cap_length;
        if cap_length == 0 {
            return Err(UsbError::NoController);
        }

        // BIOS -> OS handoff (USB legacy support extended capability),
        // so firmware SMI keyboard emulation stops fighting us.
        if let Some(f) = progress { f(Some("BIOS handoff")); }
        let t_handoff = rdtsc();
        let handoff = Self::legacy_handoff(&mmio, hcc1, progress);
        let init_handoff_ms = ms_since(t_handoff);

        // Wait for controller-not-ready to clear, halt, reset.
        let mut ctrl = UsbController {
            mmio,
            op_base,
            db_base,
            rt_base,
            max_slots,
            max_ports,
            ctx_size,
            pool: DmaPool::new(0, 0, 0), // replaced below
            cmd_ring: Ring {
                phys: 0,
                virt: core::ptr::null_mut(),
                index: 0,
                cycle: true,
            },
            event_ring_phys: 0,
            event_ring_virt: core::ptr::null_mut(),
            event_index: 0,
            event_cycle: true,
            devices: Vec::new(),
            pending_events: Vec::new(),
            scratch_phys: 0,
            scratch_virt: core::ptr::null_mut(),
            cbw_tag: 1,
            dcbaa_phys: 0,
            dcbaa_virt: core::ptr::null_mut(),
            port_proto: alloc::vec![0u8; max_ports as usize],
            handoff: "not run",
            last_stage: "init",
            enum_failures: Vec::new(),
            enum_attempt: 0,
            diag_printed: false,
            kbd_recovering: false,
            progress,
            progress_last: rdtsc(),
            init_handoff_ms,
            init_reset_ms: 0,
            init_power_ms: 0,
        };
        ctrl.pool = pool;
        ctrl.handoff = handoff;
        ctrl.read_protocol_caps(hcc1);

        ctrl.progress_stage("controller reset");
        let t_reset = rdtsc();
        if !ctrl.wait_until(500, |c| c.op_read(OP_USBSTS) & USBSTS_CNR == 0) {
            return Err(UsbError::ControllerInit);
        }
        // Halt if running.
        if ctrl.op_read(OP_USBSTS) & USBSTS_HCH == 0 {
            ctrl.op_write(OP_USBCMD, ctrl.op_read(OP_USBCMD) & !USBCMD_RS);
            if !ctrl.wait_until(500, |c| c.op_read(OP_USBSTS) & USBSTS_HCH != 0) {
                return Err(UsbError::ControllerInit);
            }
        }
        // Reset.
        ctrl.op_write(OP_USBCMD, USBCMD_HCRST);
        if !ctrl.wait_until(500, |c| {
            c.op_read(OP_USBCMD) & USBCMD_HCRST == 0 && c.op_read(OP_USBSTS) & USBSTS_CNR == 0
        }) {
            return Err(UsbError::ControllerInit);
        }

        // Page size: we use 4 KiB pages for scratchpad buffers.
        let _pagesize = ctrl.op_read(OP_PAGESIZE);

        // CONFIG: enable all slots.
        ctrl.op_write(OP_CONFIG, max_slots as u32);

        // DCBAA + scratchpad buffers.
        let max_scratch = caps.max_scratchpads;
        let _ = hcs2;
        let (dcbaa_phys, dcbaa_virt) = ctrl
            .pool
            .alloc(4096, 64)
            .ok_or(UsbError::OutOfMemory)?;
        if max_scratch > 0 {
            // Array holds one u64 per scratchpad: up to 1023
            // entries = 8 KiB, not a fixed page.
            let array_bytes = ((max_scratch as usize * 8) + 4095) / 4096 * 4096;
            let (array_phys, array_virt) = ctrl
                .pool
                .alloc(array_bytes, 64)
                .ok_or(UsbError::OutOfMemory)?;
            for i in 0..max_scratch as usize {
                let (page_phys, _) = ctrl.pool.alloc_page().ok_or(UsbError::OutOfMemory)?;
                unsafe {
                    core::ptr::write_volatile((array_virt as *mut u64).add(i), page_phys);
                }
            }
            unsafe {
                core::ptr::write_volatile(dcbaa_virt as *mut u64, array_phys);
            }
        }
        ctrl.op_write64(OP_DCBAAP, dcbaa_phys);
        ctrl.dcbaa_phys = dcbaa_phys;
        ctrl.dcbaa_virt = dcbaa_virt;

        // Command ring.
        ctrl.cmd_ring = Ring::new(&mut ctrl.pool)?;
        ctrl.op_write64(OP_CRCR, ctrl.cmd_ring.phys | 1); // RCS = 1

        // Event ring (one segment) + ERST.
        let (er_phys, er_virt) = ctrl
            .pool
            .alloc(RING_TRBS * 16, 64)
            .ok_or(UsbError::OutOfMemory)?;
        ctrl.event_ring_phys = er_phys;
        ctrl.event_ring_virt = er_virt;
        let (erst_phys, erst_virt) = ctrl.pool.alloc(64, 64).ok_or(UsbError::OutOfMemory)?;
        unsafe {
            core::ptr::write_volatile(erst_virt as *mut u64, er_phys);
            core::ptr::write_volatile(erst_virt.add(8) as *mut u32, RING_TRBS as u32);
            core::ptr::write_volatile(erst_virt.add(12) as *mut u32, 0);
        }
        // Interrupter 0 registers at runtime + 0x20.
        let ir0 = ctrl.rt_base + 0x20;
        ctrl.mmio.write32(ir0 + 0x00, 0); // IMAN: interrupts off (polling)
        ctrl.mmio.write32(ir0 + 0x08, 1); // ERSTSZ
        ctrl.mmio.write64(ir0 + 0x18, er_phys); // ERDP
        ctrl.mmio.write64(ir0 + 0x10, erst_phys); // ERSTBA

        // Device notification control: enable device notifications.
        ctrl.op_write(OP_DNCTRL, 0xFFFF);

        // Scratch buffer for data stages.
        let (scratch_phys, scratch_virt) = ctrl
            .pool
            .alloc(SCRATCH_SIZE, 64)
            .ok_or(UsbError::OutOfMemory)?;
        ctrl.scratch_phys = scratch_phys;
        ctrl.scratch_virt = scratch_virt;

        // Run.
        ctrl.op_write(OP_USBCMD, USBCMD_RS);
        if !ctrl.wait_until(500, |c| c.op_read(OP_USBSTS) & USBSTS_HCH == 0) {
            return Err(UsbError::ControllerInit);
        }
        // Power every root port and let devices attach. After
        // HCRST, Intel PCH ports come up unpowered (PP=0) when port
        // power control is implemented, so CCS reads 0 on every
        // port until PP is set and the attach debounce expires.
        // QEMU ports are always powered, which hid this on the
        // bench: v0.3.2 on a real Dell enumerated nothing.
        ctrl.init_reset_ms = ms_since(t_reset);
        ctrl.progress_stage("port power");
        let t_power = rdtsc();
        ctrl.power_all_ports();
        ctrl.delay_ms(100);
        ctrl.init_power_ms = ms_since(t_power);
        let _ = pci;
        Ok(ctrl)
    }

    fn legacy_handoff(mmio: &Mmio, hcc1: u32, progress: Option<ProgressFn>) -> &'static str {
        let mut xecp = ((hcc1 >> 16) & 0xFFFF) as usize * 4;
        let mut guard = 0;
        while xecp != 0 && guard < 64 {
            guard += 1;
            let cap = mmio.read32(xecp);
            let cap_id = cap & 0xFF;
            let next = ((cap >> 8) & 0xFF) as usize * 4;
            if cap_id == 1 {
                // USB legacy support: claim OS ownership, wait for
                // BIOS to release (bit 16), then mask SMIs.
                mmio.write32(xecp, cap | (1 << 24));
                let start = rdtsc();
                let mut released = true;
                let mut last_tick = start;
                while mmio.read32(xecp) & (1 << 16) != 0 {
                    if rdtsc().wrapping_sub(last_tick) > 300_000_000 {
                        last_tick = rdtsc();
                        if let Some(f) = progress { f(None); }
                    }
                    if rdtsc().wrapping_sub(start) > 750_000_000 {
                        released = false; // ~250 ms; proceed anyway
                        break;
                    }
                    core::hint::spin_loop();
                }
                let ctl = mmio.read32(xecp + 4);
                // Clear SMI enables (bits 0,4,13,14,15), clear SMI
                // status bits (29,30,31) by writing 1s there.
                let masked = (ctl & !((1 << 0) | (1 << 4) | (0x7 << 13))) | (0x7 << 29);
                mmio.write32(xecp + 4, masked);
                return if released {
                    "bios released"
                } else {
                    "bios still owns (proceeding)"
                };
            }
            if next == 0 {
                break;
            }
            xecp += next;
        }
        "no legacy cap"
    }

    /// Fill `port_proto` from Supported Protocol extended caps.
    fn read_protocol_caps(&mut self, hcc1: u32) {
        let mut xecp = ((hcc1 >> 16) & 0xFFFF) as usize * 4;
        let mut guard = 0;
        while xecp != 0 && guard < 64 {
            guard += 1;
            let dw = [
                self.mmio.read32(xecp),
                self.mmio.read32(xecp + 4),
                self.mmio.read32(xecp + 8),
            ];
            if let Some((major, offset, count)) =
                crate::usb_pure::parse_supported_protocol(dw)
            {
                for p in offset..offset.saturating_add(count) {
                    if p >= 1 && (p as usize) <= self.port_proto.len() {
                        self.port_proto[p as usize - 1] = major;
                    }
                }
            }
            let next = ((dw[0] >> 8) & 0xFF) as usize * 4;
            if next == 0 {
                break;
            }
            xecp += next;
        }
    }

    fn power_all_ports(&self) -> bool {
        let mut newly = false;
        for port in 1..=self.max_ports {
            let sc = self.portsc(port);
            if sc & PORTSC_PP == 0 {
                self.write_portsc(port, (sc & PORTSC_PRESERVE_MASK) | PORTSC_PP);
                newly = true;
            }
        }
        newly
    }

    fn op_read(&self, offset: usize) -> u32 {
        self.mmio.read32(self.op_base + offset)
    }
    fn op_write(&self, offset: usize, value: u32) {
        self.mmio.write32(self.op_base + offset, value);
    }
    fn op_write64(&self, offset: usize, value: u64) {
        self.mmio.write64(self.op_base + offset, value);
    }

    pub fn set_progress(&mut self, progress: Option<ProgressFn>) {
        self.progress = progress;
        self.progress_last = rdtsc();
    }

    fn progress_stage(&mut self, label: &str) {
        self.progress_last = rdtsc();
        if let Some(f) = self.progress { f(Some(label)); }
    }

    fn progress_tick(&mut self) {
        if self.progress.is_some()
            && rdtsc().wrapping_sub(self.progress_last) > 300_000_000
        {
            self.progress_last = rdtsc();
            if let Some(f) = self.progress { f(None); }
        }
    }

    /// delay_ms in 10 ms slices so the boot spinner keeps turning
    /// through fixed settle waits.
    fn delay_ms(&mut self, ms: u64) {
        let mut left = ms;
        while left > 0 {
            let step = left.min(10);
            delay_ms(step);
            left -= step;
            self.progress_tick();
        }
    }

    fn wait_until<F: Fn(&Self) -> bool>(&mut self, timeout_ms: u64, pred: F) -> bool {
        let start = rdtsc();
        let ticks = timeout_ms.saturating_mul(3_000_000);
        loop {
            if pred(self) {
                return true;
            }
            if rdtsc().wrapping_sub(start) > ticks {
                return pred(self);
            }
            self.progress_tick();
            core::hint::spin_loop();
        }
    }

    fn doorbell(&self, slot_id: u8, target: u32) {
        self.mmio
            .write32(self.db_base + (slot_id as usize) * 4, target);
    }

    // --------------------------------------------------------------
    // Event ring
    // --------------------------------------------------------------

    /// Drain any completed events into `pending_events`.
    fn poll_events(&mut self) {
        loop {
            let trb = unsafe {
                let mut bytes = [0u8; 16];
                core::ptr::copy_nonoverlapping(
                    self.event_ring_virt.add(self.event_index * 16),
                    bytes.as_mut_ptr(),
                    16,
                );
                Trb::from_bytes(&bytes)
            };
            if trb.cycle() != self.event_cycle {
                break;
            }
            self.event_index += 1;
            if self.event_index >= RING_TRBS {
                self.event_index = 0;
                self.event_cycle = !self.event_cycle;
            }
            // Update ERDP (dequeue pointer), clearing EHB (bit 3).
            let erdp = self.event_ring_phys + (self.event_index as u64) * 16;
            self.mmio.write64(self.rt_base + 0x20 + 0x18, erdp);
            // Port-status-change events need no action here (rescan
            // reads PORTSC directly); everything else is queued.
            if trb.trb_type() != TRB_PORT_STATUS_EVENT {
                self.pending_events.push(trb);
            }
        }
    }

    /// Wait for an event matching `pred`, consuming it. Other events
    /// stay queued. Keyboard reports arriving meanwhile are folded
    /// into the device's key byte queue.
    fn wait_event<F: Fn(&Trb) -> bool>(
        &mut self,
        timeout_ms: u64,
        pred: F,
    ) -> Result<Trb, UsbError> {
        let start = rdtsc();
        let ticks = timeout_ms.saturating_mul(3_000_000);
        loop {
            self.poll_events();
            self.service_keyboard_events();
            if let Some(pos) = self.pending_events.iter().position(|e| pred(e)) {
                return Ok(self.pending_events.remove(pos));
            }
            if rdtsc().wrapping_sub(start) > ticks {
                return Err(UsbError::Timeout);
            }
            self.progress_tick();
            core::hint::spin_loop();
        }
    }

    /// Fold any pending keyboard interrupt-IN completions into key
    /// bytes and re-queue the report TRB. Error completions (STALL
    /// etc.) halt the endpoint in the xHC: recover with Reset
    /// Endpoint + Set TR Dequeue + CLEAR_FEATURE(ENDPOINT_HALT)
    /// before re-queueing, or the keyboard stays dead forever —
    /// doorbells to a halted endpoint are ignored.
    fn service_keyboard_events(&mut self) {
        if self.kbd_recovering {
            return;
        }
        let mut recover: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < self.pending_events.len() {
            let ev = self.pending_events[i];
            let is_kbd = ev.trb_type() == TRB_TRANSFER_EVENT
                && self.devices.iter().any(|d| {
                    d.info.slot_id == ev.slot_id()
                        && d.hid_ep_dci != 0
                        && d.hid_ep_dci == ev.endpoint_id()
                });
            if !is_kbd {
                i += 1;
                continue;
            }
            self.pending_events.remove(i);
            let slot = ev.slot_id();
            let cc = ev.completion_code();
            let mut failed = false;
            if let Some(dev) = self.devices.iter_mut().find(|d| d.info.slot_id == slot) {
                dev.hid_queued = false;
                if cc == CC_SUCCESS || cc == CC_SHORT_PACKET {
                    // Transfer-event status low 24 bits = residual
                    // (bytes NOT transferred).
                    let residual = ev.residual_length() as usize;
                    let got = 8usize.saturating_sub(residual);
                    if got >= 3 {
                        let mut report = [0u8; 8];
                        unsafe {
                            core::ptr::copy_nonoverlapping(
                                dev.hid_report_virt,
                                report.as_mut_ptr(),
                                got.min(8),
                            );
                        }
                        let mut bytes = Vec::new();
                        dev.hid.feed_report(&report, &mut bytes);
                        dev.key_bytes.extend(bytes);
                    }
                } else {
                    dev.hid_errors += 1;
                    dev.hid_last_cc = cc;
                    failed = dev.hid_errors <= 8;
                    if dev.hid_errors > 8 {
                        // Give up rather than spin recovering a
                        // permanently stalling endpoint.
                        dev.hid_ready = false;
                    }
                }
            }
            if failed {
                recover.push(slot);
            } else {
                self.queue_keyboard_report(slot);
            }
        }
        for slot in recover {
            self.recover_keyboard_endpoint(slot);
            self.queue_keyboard_report(slot);
        }
    }

    /// Unhalt a keyboard interrupt endpoint after an error
    /// completion: Reset Endpoint, Set TR Dequeue Pointer to the
    /// ring's next enqueue position, and clear the device-side
    /// halt. Best-effort; failures leave hid_errors counting.
    fn recover_keyboard_endpoint(&mut self, slot_id: u8) {
        let (dci, ep_addr, dequeue) = match self
            .devices
            .iter()
            .find(|d| d.info.slot_id == slot_id)
        {
            Some(dev) => {
                let dq = dev
                    .endpoints
                    .iter()
                    .find(|e| e.dci == dev.hid_ep_dci)
                    .map(|e| e.ring.dequeue_state());
                (dev.hid_ep_dci, dev.hid_ep_addr, dq)
            }
            None => return,
        };
        if dci == 0 {
            return;
        }
        self.kbd_recovering = true;
        let mut reset = crate::usb_pure::command_trb(0, TRB_RESET_ENDPOINT, slot_id);
        reset.control |= (dci as u32) << 16;
        let _ = self.command(reset);
        if let Some((addr, cycle)) = dequeue {
            let mut setdq = crate::usb_pure::command_trb(
                addr | cycle as u64,
                TRB_SET_TR_DEQUEUE,
                slot_id,
            );
            setdq.control |= (dci as u32) << 16;
            let _ = self.command(setdq);
        }
        // CLEAR_FEATURE(ENDPOINT_HALT=0) on the interrupt endpoint.
        let _ = self.control_out(slot_id, setup_packet(0x02, 1, 0, ep_addr as u16, 0), &[]);
        self.kbd_recovering = false;
    }

    /// One-line keyboard diagnostics for the boot log: endpoint,
    /// interval encoding, max packet, SET_PROTOCOL/SET_IDLE
    /// outcome. A photo of this separates "never queued" from
    /// "queued but no reports".
    pub fn keyboard_diag(&self, slot_id: u8) -> Option<String> {
        self.devices
            .iter()
            .find(|d| d.info.slot_id == slot_id && d.info.kind == UsbDeviceKind::Keyboard)
            .map(|d| {
                alloc::format!(
                    "USB: keyboard slot {} ep {:02x} dci {} bInterval {} ctx-interval {} maxpkt {} boot-protocol {} set-idle {}",
                    d.info.slot_id,
                    d.hid_ep_addr,
                    d.hid_ep_dci,
                    d.hid_b_interval,
                    d.hid_interval_ctx,
                    d.hid_max_packet,
                    if d.hid_protocol_ok { "ok" } else { "FAILED" },
                    if d.hid_idle_ok { "ok" } else { "failed" },
                )
            })
    }

    fn queue_keyboard_report(&mut self, slot_id: u8) {
        let (dci, phys) = match self.devices.iter_mut().find(|d| d.info.slot_id == slot_id) {
            Some(dev) if dev.hid_ep_dci != 0 && dev.hid_ready && !dev.hid_queued && !dev.gone => {
                dev.hid_queued = true;
                (dev.hid_ep_dci, dev.hid_report_phys)
            }
            _ => return,
        };
        if let Some(dev) = self.devices.iter_mut().find(|d| d.info.slot_id == slot_id) {
            if let Some(ep) = dev.endpoints.iter_mut().find(|e| e.dci == dci) {
                ep.ring
                    .enqueue(crate::usb_pure::normal_trb(phys, 8, true));
            }
        }
        self.doorbell(slot_id, dci as u32);
    }

    // --------------------------------------------------------------
    // Commands
    // --------------------------------------------------------------

    fn command(&mut self, trb: Trb) -> Result<Trb, UsbError> {
        let addr = self.cmd_ring.enqueue(trb);
        self.doorbell(0, 0);
        let ev = self.wait_event(500, |e| {
            e.trb_type() == TRB_COMMAND_COMPLETION && e.param == addr
        })?;
        if ev.completion_code() != CC_SUCCESS {
            return Err(UsbError::Completion(ev.completion_code()));
        }
        Ok(ev)
    }

    fn enable_slot(&mut self) -> Result<u8, UsbError> {
        let ev = self.command(crate::usb_pure::command_trb(0, TRB_ENABLE_SLOT, 0))?;
        Ok(ev.slot_id())
    }

    fn disable_slot(&mut self, slot_id: u8) {
        let _ = self.command(crate::usb_pure::command_trb(
            0,
            TRB_DISABLE_SLOT,
            slot_id,
        ));
    }

    // Context helpers. Contexts are ctx_size bytes each; input
    // context = input-control + slot + 31 endpoint contexts.
    fn alloc_input_context(&mut self) -> Result<(u64, *mut u8), UsbError> {
        self.pool
            .alloc(self.ctx_size * 33, 64)
            .ok_or(UsbError::OutOfMemory)
    }

    fn ctx_write32(&self, base: *mut u8, ctx_index: usize, dword: usize, value: u32) {
        unsafe {
            core::ptr::write_volatile(
                base.add(ctx_index * self.ctx_size + dword * 4) as *mut u32,
                value,
            );
        }
    }
    #[allow(dead_code)]
    fn ctx_write64(&self, base: *mut u8, ctx_index: usize, dword: usize, value: u64) {
        self.ctx_write32(base, ctx_index, dword, value as u32);
        self.ctx_write32(base, ctx_index, dword + 1, (value >> 32) as u32);
    }
}

// ------------------------------------------------------------------
// Enumeration and transfers
// ------------------------------------------------------------------

/// Where a device sits in the tree (for slot-context construction).
#[derive(Clone, Copy)]
struct TreePos {
    root_port: u8,
    route_string: u32,
    parent_hub_slot: u8,
    parent_port: u8,
    speed: u8,
}

impl UsbController {
    pub fn pool_used(&self) -> usize { self.pool.used() }
    pub fn pool_size(&self) -> usize { self.pool.size() }
    pub fn max_ports(&self) -> u8 {
        self.max_ports
    }

    pub fn devices(&self) -> Vec<UsbDeviceInfo> {
        self.devices
            .iter()
            .filter(|d| !d.gone)
            .map(|d| d.info.clone())
            .collect()
    }

    /// Latest enumeration failure per root port (human lines).
    pub fn enum_failures(&self) -> Vec<alloc::string::String> {
        self.enum_failures.iter().map(|(_, m)| m.clone()).collect()
    }

    fn record_enum_failure(&mut self, port: u8, msg: alloc::string::String) {
        self.enum_failures.retain(|(p, _)| *p != port);
        self.enum_failures.push((port, msg));
    }

    pub fn has_keyboard(&self) -> bool {
        self.devices
            .iter()
            .any(|d| !d.gone && d.info.kind == UsbDeviceKind::Keyboard)
    }

    fn portsc(&self, port: u8) -> u32 {
        self.op_read(OP_PORTSC + ((port as usize - 1) * 0x10))
    }

    fn write_portsc(&self, port: u8, value: u32) {
        self.op_write(OP_PORTSC + ((port as usize - 1) * 0x10), value);
    }

    /// Clear PORTSC change bits, preserving power/pic/wake bits.
    /// (PED and PR are write-1-to-act bits and must be written 0.)
    fn clear_port_changes(&self, port: u8) {
        let cur = self.portsc(port);
        self.write_portsc(port, (cur & PORTSC_PRESERVE_MASK) | PORTSC_CHANGE_MASK);
    }

    /// Power and reset a root-hub port. Returns the negotiated
    /// speed code, or None if nothing is connected/enabled.
    fn reset_root_port(&mut self, port: u8) -> Option<u8> {
        // Attach debounce (TATTDB is 100 ms) before the first
        // reset, and one full retry: real devices behind PCH
        // ports occasionally miss the first reset after power-up.
        // Ports were already powered + settled by enumerate_all;
        // a short guard is enough before the first reset. The
        // retry below keeps the full 100 ms debounce.
        self.delay_ms(10);
        if let Some(spd) = self.reset_root_port_once(port) {
            return Some(spd);
        }
        if self.portsc(port) & PORTSC_CCS != 0 {
            self.delay_ms(100);
            return self.reset_root_port_once(port);
        }
        None
    }

    fn reset_root_port_once(&mut self, port: u8) -> Option<u8> {
        let mut sc = self.portsc(port);
        if sc & PORTSC_PP == 0 {
            self.write_portsc(port, (sc & PORTSC_PRESERVE_MASK) | PORTSC_PP);
            self.delay_ms(100);
            sc = self.portsc(port);
        }
        if sc & PORTSC_CCS == 0 {
            self.clear_port_changes(port);
            return None;
        }
        // Already enabled (firmware left it running, or rescan):
        // still reset so enumeration starts from a known state,
        // unless a live device of ours is on this port.
        self.write_portsc(
            port,
            (sc & PORTSC_PRESERVE_MASK) | PORTSC_PP | PORTSC_PR,
        );
        // Wait for reset to finish (PR clears, PED sets). SuperSpeed
        // ports may need a warm reset if the link is in SS.Inactive;
        // try that if the plain reset does not enable the port.
        let ok = self.wait_until(250, |c| {
            let v = c.portsc(port);
            v & PORTSC_PR == 0 && v & PORTSC_PED != 0
        });
        if !ok {
            // Warm port reset (WPR, bit 31).
            let cur = self.portsc(port);
            self.write_portsc(
                port,
                (cur & PORTSC_PRESERVE_MASK) | PORTSC_PP | (1 << 31),
            );
            let ok2 = self.wait_until(500, |c| {
                let v = c.portsc(port);
                v & PORTSC_PED != 0
            });
            if !ok2 {
                self.clear_port_changes(port);
                return None;
            }
        }
        self.delay_ms(10); // USB reset recovery (>=10 ms)
        let sc = self.portsc(port);
        self.clear_port_changes(port);
        if sc & PORTSC_CCS == 0 || sc & PORTSC_PED == 0 {
            return None;
        }
        Some(port_speed(sc))
    }

    /// Enumerate every root-hub port (and hubs below them).
    /// Returns human-readable log lines.
    pub fn enumerate_all(&mut self) -> Vec<String> {
        let mut log = Vec::new();
        if !self.diag_printed {
            self.diag_printed = true;
            // Port map: which root ports are USB2 vs USB3, plus
            // handoff outcome. One photo then separates "no device
            // seen" from "device seen, enumeration failed".
            let mut map = String::new();
            for (i, proto) in self.port_proto.iter().enumerate() {
                if i > 0 {
                    map.push(' ');
                }
                map.push_str(&alloc::format!("{}:{}", i + 1, proto));
            }
            log.push(alloc::format!(
                "USB: legacy handoff {}, port protocols {}",
                self.handoff,
                map
            ));
        }
        // Power first, then wait for attach: scanning CCS before
        // PP+debounce is how v0.3.2 saw an empty machine.
        if self.power_all_ports() {
            self.delay_ms(100);
        }
        // Settle: give links up to ~300 ms to report connection,
        // checking often so a ready stick does not wait a full
        // 100 ms tick.
        self.progress_stage("waiting for devices");
        for _ in 0..60 {
            let any = (1..=self.max_ports).any(|port| {
                self.portsc(port) & PORTSC_CCS != 0
                    && !self.devices.iter().any(|d| {
                        !d.gone && d.info.root_port == port && d.route_string == 0
                    })
            });
            if any {
                break;
            }
            self.delay_ms(5);
        }
        let mut ccs_map: u32 = 0;
        let mut pp_map: u32 = 0;
        for port in 1..=self.max_ports {
            let sc = self.portsc(port);
            if sc & PORTSC_CCS != 0 {
                ccs_map |= 1 << (port - 1);
            }
            if sc & PORTSC_PP != 0 {
                pp_map |= 1 << (port - 1);
            }
        }
        log.push(alloc::format!(
            "USB: port map CCS={:x} PP={:x} (bit0=port1)",
            ccs_map,
            pp_map
        ));
        for port in 1..=self.max_ports {
            if self
                .devices
                .iter()
                .any(|d| !d.gone && d.info.root_port == port && d.route_string == 0)
            {
                continue;
            }
            let sc = self.portsc(port);
            if sc & PORTSC_CCS == 0 {
                self.clear_port_changes(port);
                continue;
            }
            log.push(alloc::format!(
                "USB: port {} (USB{}) connected speed {} PORTSC {:08x}",
                port,
                self.port_proto[port as usize - 1],
                port_speed(sc),
                sc
            ));
            // Retry ladder: slow/flaky sticks (the Dell FAT stick
            // timed out at device-desc at full speed) often come
            // up on a fresh port reset with longer recovery.
            // Each attempt re-resets the port and uses a fresh
            // slot; later attempts lengthen descriptor timeouts
            // and SET_ADDRESS recovery (see enum_attempt).
            let port_t0 = rdtsc();
            let mut done = false;
            let mut last_err: Option<(UsbError, &'static str, u8)> = None;
            for attempt in 0..3u8 {
                if attempt > 0 {
                    self.delay_ms(150 * attempt as u64);
                    if self.portsc(port) & PORTSC_CCS == 0 {
                        break;
                    }
                }
                self.enum_attempt = attempt;
                self.progress_stage(&alloc::format!(
                    "port {} attempt {}", port, attempt + 1
                ));
                let Some(spd) = self.reset_root_port(port) else {
                    last_err = Some((UsbError::Protocol, "port-reset", 0));
                    continue;
                };
                let pos = TreePos {
                    root_port: port,
                    route_string: 0,
                    parent_hub_slot: 0,
                    parent_port: 0,
                    speed: spd,
                };
                self.last_stage = "enable-slot";
                match self.enumerate_device(pos, 0) {
                    Ok(info) => {
                        // Baseline for swap detection: clear change
                        // bits so a later CSC means a real swap.
                        self.clear_port_changes(port);
                        self.enum_failures.retain(|(p, _)| *p != port);
                        log.push(alloc::format!(
                            "USB: port {} {} {:04x}:{:04x} slot {} speed {}{} ({} ms)",
                            port,
                            kind_name(info.kind),
                            info.vendor_id,
                            info.product_id,
                            info.slot_id,
                            spd,
                            if attempt > 0 { " (after retry)" } else { "" },
                            ms_since(port_t0)
                        ));
                        if let Some(diag) = self.keyboard_diag(info.slot_id) {
                            log.push(diag);
                        }
                        done = true;
                        break;
                    }
                    Err(e) => {
                        last_err = Some((e, self.last_stage, spd));
                        if e == UsbError::OutOfMemory {
                            break;
                        }
                    }
                }
            }
            self.enum_attempt = 0;
            if !done {
                if let Some((e, stage, spd)) = last_err {
                    let msg = alloc::format!(
                        "USB: port {} enumeration failed at {} ({:?}) speed {} after retries PORTSC {:08x} ({} ms)",
                        port, stage, e, spd, self.portsc(port), ms_since(port_t0)
                    );
                    self.record_enum_failure(port, msg.clone());
                    log.push(msg);
                }
            }
        }
        log
    }

    /// Rescan for hot-plugged devices: enumerate newly connected
    /// root ports and hub ports, mark vanished root devices gone.
    /// Returns log lines. New storage devices are reported by the
    /// caller via [`Self::storage_devices`] diffing.
    pub fn rescan(&mut self) -> Vec<String> {
        let mut log = Vec::new();
        // Mark root devices whose port lost connection as gone.
        let mut gone_slots = Vec::new();
        for dev in self.devices.iter() {
            // Gone if disconnected, or (storage only) the connect
            // status changed: a stick swapped in the same port
            // between rescans still shows CCS=1, and enumerating
            // the new stick must not be skipped as "already there".
            let sc = self.portsc(dev.info.root_port);
            if !dev.gone
                && dev.route_string == 0
                && (sc & PORTSC_CCS == 0
                    || (dev.info.kind == UsbDeviceKind::Storage
                        && sc & (1 << 17) != 0
                        && sc & PORTSC_CCS != 0))
            {
                gone_slots.push(dev.info.slot_id);
            }
        }
        for slot in gone_slots {
            if let Some(dev) = self.devices.iter_mut().find(|d| d.info.slot_id == slot) {
                dev.gone = true;
                dev.hid_queued = false;
                log.push(alloc::format!(
                    "USB: {} on port {} removed",
                    kind_name(dev.info.kind),
                    dev.info.root_port
                ));
            }
            self.disable_slot(slot);
        }
        log.extend(self.enumerate_all());
        // Hub downstream ports not yet enumerated.
        let hubs: Vec<(u8, u8, u8, u32)> = self
            .devices
            .iter()
            .filter(|d| !d.gone && d.info.kind == UsbDeviceKind::Hub)
            .map(|d| {
                (
                    d.info.slot_id,
                    d.info.root_port,
                    d.info.hub_ports,
                    d.route_string,
                )
            })
            .collect();
        for (hub_slot, root_port, ports, route) in hubs {
            for p in 1..=ports {
                let done = self
                    .devices
                    .iter()
                    .any(|d| d.info.slot_id == hub_slot && d.hub_done_ports.contains(&p));
                if done {
                    continue;
                }
                match self.hub_port_status(hub_slot, p) {
                    Ok(status) if status & 0x0001 != 0 => {
                        if let Some(spd) = self.reset_hub_port(hub_slot, p) {
                            let depth = route_depth(route);
                            let child_route = route | ((p.min(15) as u32) << (4 * depth));
                            let pos = TreePos {
                                root_port,
                                route_string: child_route,
                                parent_hub_slot: hub_slot,
                                parent_port: p,
                                speed: spd,
                            };
                            match self.enumerate_device(pos, depth + 1) {
                                Ok(info) => log.push(alloc::format!(
                                    "USB: hub slot {} port {} {} {:04x}:{:04x}",
                                    hub_slot,
                                    p,
                                    kind_name(info.kind),
                                    info.vendor_id,
                                    info.product_id
                                )),
                                Err(e) => log.push(alloc::format!(
                                    "USB: hub slot {} port {} enumeration failed ({:?})",
                                    hub_slot,
                                    p,
                                    e
                                )),
                            }
                            if let Some(hub) =
                                self.devices.iter_mut().find(|d| d.info.slot_id == hub_slot)
                            {
                                hub.hub_done_ports.push(p);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        log
    }

    fn slot_context_dwords(&self, pos: &TreePos, context_entries: u32, hub: bool, num_ports: u8) -> [u32; 4] {
        let mut d0 = (pos.route_string & 0xF_FFFF)
            | ((pos.speed as u32) << 20)
            | (context_entries << 27);
        if hub {
            d0 |= 1 << 26;
        }
        let d1 = ((pos.root_port as u32) << 16) | ((num_ports as u32) << 24);
        // TT fields only matter for FS/LS behind a HS hub.
        let d2 = if pos.parent_hub_slot != 0
            && (pos.speed == speed::FULL || pos.speed == speed::LOW)
        {
            (pos.parent_hub_slot as u32) | ((pos.parent_port as u32) << 8)
        } else {
            0
        };
        [d0, d1, d2, 0]
    }


    /// Address + identify one device at `pos`, configure its
    /// endpoints, and register it. Hubs recurse.
    fn enumerate_device(&mut self, pos: TreePos, depth: u32) -> Result<UsbDeviceInfo, UsbError> {
        let slot_id = self.enable_slot()?;
        let result = self.enumerate_device_inner(slot_id, pos, depth);
        if result.is_err() {
            self.disable_slot(slot_id);
        }
        result
    }

    fn enumerate_device_inner(
        &mut self,
        slot_id: u8,
        pos: TreePos,
        depth: u32,
    ) -> Result<UsbDeviceInfo, UsbError> {
        // Device context + EP0 ring.
        let (dev_ctx_phys, _dev_ctx_virt) = self
            .pool
            .alloc(self.ctx_size * 32, 64)
            .ok_or(UsbError::OutOfMemory)?;
        unsafe {
            core::ptr::write_volatile(
                (self.dcbaa_virt as *mut u64).add(slot_id as usize),
                dev_ctx_phys,
            );
        }
        let ep0_ring = Ring::new(&mut self.pool)?;
        let initial_mps: u16 = match pos.speed {
            speed::SUPER | speed::SUPER_PLUS => 512,
            speed::HIGH => 64,
            _ => 8,
        };

        // Input context: add slot (bit0) + EP0 (bit1).
        let (input_phys, input_virt) = self.alloc_input_context()?;
        self.ctx_write32(input_virt, 0, 0, 0); // drop flags
        self.ctx_write32(input_virt, 0, 1, 0b11); // add flags
        let slot_dw = self.slot_context_dwords(&pos, 1, false, 0);
        for (i, v) in slot_dw.iter().enumerate() {
            self.ctx_write32(input_virt, 1, i, *v);
        }
        let ep0_dw = ep_context_dwords(4, initial_mps, 0, ep0_ring.phys);
        for (i, v) in ep0_dw.iter().enumerate() {
            self.ctx_write32(input_virt, 2, i, *v);
        }

        // Address Device with BSR=1 (no SET_ADDRESS yet), read the
        // first 8 descriptor bytes to learn bMaxPacketSize0.
        self.last_stage = "address-bsr";
            self.progress_stage("address-bsr");
        let mut addr_trb = crate::usb_pure::command_trb(input_phys, TRB_ADDRESS_DEVICE, slot_id);
        addr_trb.control |= 1 << 9; // BSR
        self.command(addr_trb)?;

        // Temporary device record so control transfers can find EP0.
        self.devices.push(Device {
            info: UsbDeviceInfo {
                slot_id,
                root_port: pos.root_port,
                speed: pos.speed,
                vendor_id: 0,
                product_id: 0,
                kind: UsbDeviceKind::Other,
                hub_ports: 0,
            },
            route_string: pos.route_string,
            parent_hub_slot: pos.parent_hub_slot,
            parent_port: pos.parent_port,
            ep0_ring,
            endpoints: Vec::new(),
            hid: HidKeyboardState::new(),
            hid_ep_dci: 0,
            hid_report_phys: 0,
            hid_report_virt: core::ptr::null_mut(),
            hid_queued: false,
            hid_ready: false,
            hid_ep_addr: 0,
            hid_b_interval: 0,
            hid_interval_ctx: 0,
            hid_max_packet: 0,
            hid_protocol_ok: false,
            hid_idle_ok: false,
            hid_errors: 0,
            hid_last_cc: 0,
            key_bytes: VecDeque::new(),
            bulk_in_dci: 0,
            bulk_out_dci: 0,
            bulk_in_addr: 0,
            bulk_out_addr: 0,
            msc_interface: 0,
            hub_done_ports: Vec::new(),
            gone: false,
        });
        let dev_index = self.devices.len() - 1;

        let outcome = (|| -> Result<UsbDeviceInfo, UsbError> {
            let mut buf = [0u8; 256];
            self.last_stage = "desc8";
            self.progress_stage("desc8");
            let n = self.descriptor_in(
                slot_id,
                setup_packet(0x80, 6, 0x0100, 0, 8),
                &mut buf[..8],
            )?;
            if n < 8 {
                return Err(UsbError::Protocol);
            }
            let mps0 = if pos.speed >= speed::SUPER {
                512u16
            } else if matches!(buf[7], 8 | 16 | 32 | 64) {
                buf[7] as u16
            } else {
                // Implausible bMaxPacketSize0: keep the safe
                // initial value rather than programming garbage
                // into the EP0 context.
                initial_mps
            };
            if mps0 != initial_mps && mps0 != 0 {
                // Evaluate Context: update EP0 max packet size.
                let (eval_phys, eval_virt) = self.alloc_input_context()?;
                self.ctx_write32(eval_virt, 0, 1, 0b10); // add EP0 only
                let ep0_phys = self.devices[dev_index].ep0_ring.phys;
                let dw = ep_context_dwords(4, mps0, 0, ep0_phys);
                for (i, v) in dw.iter().enumerate() {
                    self.ctx_write32(eval_virt, 2, i, *v);
                }
                self.command(crate::usb_pure::command_trb(
                    eval_phys,
                    TRB_EVALUATE_CONTEXT,
                    slot_id,
                ))?;
            }

            self.last_stage = "address";
            self.progress_stage("address");
            // Now really address the device (BSR=0).
            self.command(crate::usb_pure::command_trb(
                input_phys,
                TRB_ADDRESS_DEVICE,
                slot_id,
            ))?;
            // SET_ADDRESS recovery: spec says 2 ms, slow full-
            // speed sticks want more; later attempts wait longer.
            self.delay_ms(match (pos.speed, self.enum_attempt) {
                (_, 0) if pos.speed == speed::HIGH || pos.speed >= speed::SUPER => 2,
                (_, 0) => 20,
                (_, 1) => 150,
                _ => 300,
            });

            self.last_stage = "device-desc";
            self.progress_stage("device-desc");
            // Full device descriptor. Retry attempts ask for 64
            // bytes: some firmware mishandles an exact-18 request
            // right after addressing.
            let want: u16 = if self.enum_attempt == 0 { 18 } else { 64 };
            let n = self.descriptor_in(
                slot_id,
                setup_packet(0x80, 6, 0x0100, 0, want),
                &mut buf[..want as usize],
            )?;
            let dev_desc = parse_device_descriptor(&buf[..n]).ok_or(UsbError::Protocol)?;

            self.last_stage = "config-desc";
            self.progress_stage("config-desc");
            // Configuration descriptor (header, then whole thing).
            let n = self.descriptor_in(
                slot_id,
                setup_packet(0x80, 6, 0x0200, 0, 9),
                &mut buf[..9],
            )?;
            if n < 9 {
                return Err(UsbError::Protocol);
            }
            let total = u16::from_le_bytes([buf[2], buf[3]]) as usize;
            let total = total.min(SCRATCH_SIZE);
            let mut cfg_buf = alloc::vec![0u8; total];
            let n = self.descriptor_in(
                slot_id,
                setup_packet(0x80, 6, 0x0200, 0, total as u16),
                &mut cfg_buf,
            )?;
            let config = parse_config_descriptor(&cfg_buf[..n]).ok_or(UsbError::Protocol)?;

            // Classify + pick interface/endpoints.
            let (kind, iface) = classify(&dev_desc, &config);
            let mut hub_ports = 0u8;
            if kind == UsbDeviceKind::Hub {
                // Hub descriptor (type 0x29; SuperSpeed hub 0x2A).
                let dtype: u16 = if pos.speed >= speed::SUPER {
                    0x2A00
                } else {
                    0x2900
                };
                let mut hbuf = [0u8; 16];
                let hn = self.control_in(
                    slot_id,
                    setup_packet(0xA0, 6, dtype, 0, 16),
                    &mut hbuf,
                )?;
                if hn >= 3 {
                    hub_ports = hbuf[2];
                }
            }

            self.last_stage = "configure-endpoints";
            self.progress_stage("configure-endpoints");
            // Configure endpoints for the chosen interface.
            if let Some(iface) = iface {
                self.configure_endpoints(slot_id, &pos, kind, hub_ports, Some(iface))?;
            } else if kind == UsbDeviceKind::Hub {
                // Hub with no usable interface record still needs its
                // slot context updated (hub bit + port count).
                self.configure_endpoints(slot_id, &pos, kind, hub_ports, None)?;
            }

            self.last_stage = "set-configuration";
            self.progress_stage("set-configuration");
            // SET_CONFIGURATION.
            self.control_out(
                slot_id,
                setup_packet(0x00, 9, config.config_value as u16, 0, 0),
                &[],
            )?;
            self.delay_ms(10);

            if kind == UsbDeviceKind::Keyboard {
                if let Some(iface) = iface {
                    // SET_PROTOCOL boot (0), SET_IDLE 0 (report on
                    // change). Results recorded for boot diagnostics:
                    // a keyboard that STALLs SET_PROTOCOL may only
                    // speak report protocol.
                    let proto_ok = self
                        .control_out(
                            slot_id,
                            setup_packet(0x21, 0x0B, 0, iface.number as u16, 0),
                            &[],
                        )
                        .is_ok();
                    let idle_ok = self
                        .control_out(
                            slot_id,
                            setup_packet(0x21, 0x0A, 0, iface.number as u16, 0),
                            &[],
                        )
                        .is_ok();
                    if let Some(dev) =
                        self.devices.iter_mut().find(|d| d.info.slot_id == slot_id)
                    {
                        dev.hid_protocol_ok = proto_ok;
                        dev.hid_idle_ok = idle_ok;
                        dev.hid_ready = true;
                    }
                    // Only now — configured, boot protocol set —
                    // queue the first interrupt-IN report TRB.
                    self.queue_keyboard_report(slot_id);
                }
            }

            let info = UsbDeviceInfo {
                slot_id,
                root_port: pos.root_port,
                speed: pos.speed,
                vendor_id: dev_desc.vendor_id,
                product_id: dev_desc.product_id,
                kind,
                hub_ports,
            };
            if let Some(dev) = self.devices.iter_mut().find(|d| d.info.slot_id == slot_id) {
                dev.info = info.clone();
            }

            // Hubs: power downstream ports and recurse.
            if kind == UsbDeviceKind::Hub && depth < 5 {
                for p in 1..=hub_ports {
                    // SET_FEATURE PORT_POWER (8) on hub port p.
                    let _ = self.control_out(
                        slot_id,
                        setup_packet(0x23, 3, 8, p as u16, 0),
                        &[],
                    );
                }
                self.delay_ms(100);
                for p in 1..=hub_ports {
                    if let Ok(status) = self.hub_port_status(slot_id, p) {
                        if status & 0x0001 == 0 {
                            continue; // nothing connected
                        }
                        if let Some(spd) = self.reset_hub_port(slot_id, p) {
                            let child_route =
                                pos.route_string | ((p.min(15) as u32) << (4 * depth));
                            let child = TreePos {
                                root_port: pos.root_port,
                                route_string: child_route,
                                parent_hub_slot: slot_id,
                                parent_port: p,
                                speed: spd,
                            };
                            let _ = self.enumerate_device(child, depth + 1);
                        }
                        if let Some(hub) =
                            self.devices.iter_mut().find(|d| d.info.slot_id == slot_id)
                        {
                            hub.hub_done_ports.push(p);
                        }
                    }
                }
            }
            Ok(info)
        })();

        if outcome.is_err() {
            self.devices.retain(|d| d.info.slot_id != slot_id);
        }
        outcome
    }

    fn configure_endpoints(
        &mut self,
        slot_id: u8,
        pos: &TreePos,
        kind: UsbDeviceKind,
        hub_ports: u8,
        iface: Option<&crate::usb_pure::InterfaceDescriptor>,
    ) -> Result<(), UsbError> {
        let (input_phys, input_virt) = self.alloc_input_context()?;
        let mut add_flags: u32 = 0b01; // slot context
        let mut max_dci: u32 = 1;
        let mut new_endpoints: Vec<Endpoint> = Vec::new();

        if let Some(iface) = iface {
            for ep in &iface.endpoints {
                let dci = ep.number() * 2 + if ep.is_in() { 1 } else { 0 };
                if dci < 2 || dci > 31 {
                    continue;
                }
                let ep_type = match (ep.transfer_type(), ep.is_in()) {
                    (2, false) => 2, // bulk out
                    (2, true) => 6,  // bulk in
                    (3, false) => 3, // interrupt out
                    (3, true) => 7,  // interrupt in
                    _ => continue,
                };
                let ring = Ring::new(&mut self.pool)?;
                let interval = ep_interval(pos.speed, ep.interval);
                let dw = ep_context_dwords(
                    ep_type,
                    ep.max_packet_size & 0x7FF,
                    interval,
                    ring.phys,
                );
                for (i, v) in dw.iter().enumerate() {
                    self.ctx_write32(input_virt, 1 + dci as usize, i, *v);
                }
                add_flags |= 1 << dci;
                max_dci = max_dci.max(dci as u32);
                new_endpoints.push(Endpoint {
                    dci,
                    address: ep.address,
                    max_packet: ep.max_packet_size & 0x7FF,
                    b_interval: ep.interval,
                    interval_ctx: interval,
                    ring,
                });
            }
        }

        let slot_dw = self.slot_context_dwords(
            pos,
            max_dci,
            kind == UsbDeviceKind::Hub,
            hub_ports,
        );
        for (i, v) in slot_dw.iter().enumerate() {
            self.ctx_write32(input_virt, 1, i, *v);
        }
        self.ctx_write32(input_virt, 0, 0, 0);
        self.ctx_write32(input_virt, 0, 1, add_flags);
        self.command(crate::usb_pure::command_trb(
            input_phys,
            TRB_CONFIGURE_ENDPOINT,
            slot_id,
        ))?;

        // Attach endpoints + record roles on the device.
        let (report_phys, report_virt) = if kind == UsbDeviceKind::Keyboard {
            self.pool.alloc(64, 64).ok_or(UsbError::OutOfMemory)?
        } else {
            (0, core::ptr::null_mut())
        };
        if let Some(dev) = self.devices.iter_mut().find(|d| d.info.slot_id == slot_id) {
            if let Some(iface) = iface {
                dev.msc_interface = iface.number;
            }
            for ep in &new_endpoints {
                match kind {
                    UsbDeviceKind::Keyboard => {
                        if ep.address & 0x80 != 0 {
                            dev.hid_ep_dci = ep.dci;
                            dev.hid_ep_addr = ep.address;
                            dev.hid_b_interval = ep.b_interval;
                            dev.hid_interval_ctx = ep.interval_ctx;
                            dev.hid_max_packet = ep.max_packet;
                            dev.hid_report_phys = report_phys;
                            dev.hid_report_virt = report_virt;
                        }
                    }
                    UsbDeviceKind::Storage => {
                        if ep.address & 0x80 != 0 {
                            dev.bulk_in_dci = ep.dci;
                            dev.bulk_in_addr = ep.address;
                        } else {
                            dev.bulk_out_dci = ep.dci;
                            dev.bulk_out_addr = ep.address;
                        }
                    }
                    _ => {}
                }
            }
            dev.endpoints = new_endpoints;
        }
        // NOTE: no keyboard TRB queued here. The device is not
        // configured yet (SET_CONFIGURATION/SET_PROTOCOL happen
        // in the caller); an IN token to an unconfigured endpoint
        // STALLs on real hardware and halts the endpoint in the
        // xHC. Queueing starts in enumerate_device_inner.
        Ok(())
    }

    fn hub_port_status(&mut self, hub_slot: u8, port: u8) -> Result<u32, UsbError> {
        let mut buf = [0u8; 4];
        let n = self.control_in(
            hub_slot,
            setup_packet(0xA3, 0, 0, port as u16, 4),
            &mut buf,
        )?;
        if n < 4 {
            return Err(UsbError::Protocol);
        }
        Ok(u32::from_le_bytes(buf))
    }

    /// Reset a hub downstream port; return negotiated speed code.
    fn reset_hub_port(&mut self, hub_slot: u8, port: u8) -> Option<u8> {
        // SET_FEATURE PORT_RESET (4).
        self.control_out(hub_slot, setup_packet(0x23, 3, 4, port as u16, 0), &[])
            .ok()?;
        // Wait for reset complete: PORT_ENABLE set, reset change bit.
        let start = rdtsc();
        loop {
            if let Ok(status) = self.hub_port_status(hub_slot, port) {
                let port_status = status & 0xFFFF;
                let change = status >> 16;
                if port_status & 0x0002 != 0 && change & 0x0010 != 0 {
                    // Clear C_PORT_RESET (20) and C_PORT_CONNECTION (16).
                    let _ = self.control_out(
                        hub_slot,
                        setup_packet(0x23, 1, 20, port as u16, 0),
                        &[],
                    );
                    let _ = self.control_out(
                        hub_slot,
                        setup_packet(0x23, 1, 16, port as u16, 0),
                        &[],
                    );
                    self.delay_ms(20);
                    // Speed bits 9-10: 0=FS 1=LS 2=HS 3=SS.
                    return Some(match (port_status >> 9) & 0x3 {
                        0 => speed::FULL,
                        1 => speed::LOW,
                        2 => speed::HIGH,
                        _ => speed::SUPER,
                    });
                }
                if port_status & 0x0001 == 0 {
                    return None;
                }
            }
            if rdtsc().wrapping_sub(start) > 500 * 3_000_000 {
                return None;
            }
            self.delay_ms(5);
        }
    }

    // --------------------------------------------------------------
    // Transfers
    // --------------------------------------------------------------

    fn control_transfer(
        &mut self,
        slot_id: u8,
        setup: [u8; 8],
        data: Option<(&mut [u8], bool)>, // (buffer, data_in)
    ) -> Result<usize, UsbError> {
        self.control_transfer_timeout(slot_id, setup, data, 1000)
    }

    fn control_transfer_timeout(
        &mut self,
        slot_id: u8,
        setup: [u8; 8],
        data: Option<(&mut [u8], bool)>,
        timeout_ms: u64,
    ) -> Result<usize, UsbError> {
        let (data_len, data_in) = match &data {
            Some((buf, dir)) => (buf.len(), *dir),
            None => (0, true),
        };
        if data_len > SCRATCH_SIZE {
            return Err(UsbError::Protocol);
        }
        if let Some((buf, false)) = &data {
            unsafe {
                core::ptr::copy_nonoverlapping(buf.as_ptr(), self.scratch_virt, data_len);
            }
        }
        let trt = if data_len == 0 {
            0
        } else if data_in {
            3
        } else {
            2
        };
        let dev = self
            .devices
            .iter_mut()
            .find(|d| d.info.slot_id == slot_id)
            .ok_or(UsbError::NoDevice)?;
        dev.ep0_ring
            .enqueue(crate::usb_pure::setup_trb(setup, trt));
        if data_len > 0 {
            dev.ep0_ring.enqueue(crate::usb_pure::data_trb(
                self.scratch_phys,
                data_len as u32,
                data_in,
            ));
        }
        let status_addr = dev
            .ep0_ring
            .enqueue(crate::usb_pure::status_trb(data_in && data_len > 0, true));
        self.doorbell(slot_id, 1);
        let ev = self.wait_event(timeout_ms, |e| {
            e.trb_type() == TRB_TRANSFER_EVENT
                && e.slot_id() == slot_id
                && e.endpoint_id() == 1
                && e.param == status_addr
        })?;
        match ev.completion_code() {
            CC_SUCCESS | CC_SHORT_PACKET => {}
            code => {
                // EP0 stall: reset endpoint so the next transfer works.
                if code == CC_STALL {
                    self.reset_endpoint(slot_id, 1);
                }
                return Err(UsbError::Completion(code));
            }
        }
        // Transferred length: data-stage residual is reported on the
        // data TRB event if short; we did not request IOC there, so
        // infer from a possible short-packet event already queued.
        // Simpler and safe for our uses: control-IN callers validate
        // descriptor fields; return requested length unless a queued
        // short event says otherwise.
        let mut transferred = data_len;
        if data_in && data_len > 0 {
            self.poll_events();
            let mut i = 0;
            while i < self.pending_events.len() {
                let e = self.pending_events[i];
                if e.trb_type() == TRB_TRANSFER_EVENT
                    && e.slot_id() == slot_id
                    && e.endpoint_id() == 1
                {
                    self.pending_events.remove(i);
                    if e.completion_code() == CC_SHORT_PACKET {
                        transferred =
                            data_len.saturating_sub(e.residual_length() as usize);
                    }
                } else {
                    i += 1;
                }
            }
            if let Some((buf, _)) = data {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        self.scratch_virt,
                        buf.as_mut_ptr(),
                        transferred.min(buf.len()),
                    );
                }
            }
        }
        Ok(transferred)
    }

    fn control_in(
        &mut self,
        slot_id: u8,
        setup: [u8; 8],
        buf: &mut [u8],
    ) -> Result<usize, UsbError> {
        self.control_transfer(slot_id, setup, Some((buf, true)))
    }

    /// Descriptor read with recovery: slow sticks can NAK/time
    /// out the first GET_DESCRIPTOR after SET_ADDRESS. On
    /// timeout, reset EP0 (skipping the pending TRBs), wait,
    /// and retry once with a longer timeout.
    fn descriptor_in(
        &mut self,
        slot_id: u8,
        setup: [u8; 8],
        buf: &mut [u8],
    ) -> Result<usize, UsbError> {
        let first_timeout = if self.enum_attempt == 0 { 500 } else { 2000 };
        match self.control_transfer_timeout(slot_id, setup, Some((buf, true)), first_timeout) {
            Ok(n) => Ok(n),
            Err(UsbError::Timeout) => {
                self.reset_endpoint(slot_id, 1);
                self.delay_ms(100);
                self.control_transfer_timeout(slot_id, setup, Some((buf, true)), 3000)
            }
            Err(e) => Err(e),
        }
    }

    fn control_out(
        &mut self,
        slot_id: u8,
        setup: [u8; 8],
        data: &[u8],
    ) -> Result<usize, UsbError> {
        let mut tmp = alloc::vec![0u8; data.len()];
        tmp.copy_from_slice(data);
        self.control_transfer(slot_id, setup, Some((&mut tmp, false)))
    }

    fn reset_endpoint(&mut self, slot_id: u8, dci: u8) {
        let _ = self.command(crate::usb_pure::command_trb(
            0,
            TRB_RESET_ENDPOINT,
            slot_id,
        ));
        // Point the dequeue at the next enqueue position.
        let state = self
            .devices
            .iter()
            .find(|d| d.info.slot_id == slot_id)
            .and_then(|d| {
                if dci == 1 {
                    Some(d.ep0_ring.dequeue_state())
                } else {
                    d.endpoints
                        .iter()
                        .find(|e| e.dci == dci)
                        .map(|e| e.ring.dequeue_state())
                }
            });
        if let Some((phys, cycle)) = state {
            let mut trb = crate::usb_pure::command_trb(
                phys | if cycle { 1 } else { 0 },
                TRB_SET_TR_DEQUEUE,
                slot_id,
            );
            trb.control |= (dci as u32) << 16;
            let _ = self.command(trb);
        }
    }

    /// One bulk transfer on a storage endpoint. Data moves through
    /// the scratch buffer; `buf` is filled (IN) or sent (OUT).
    fn bulk_transfer(
        &mut self,
        slot_id: u8,
        dci: u8,
        data_in: bool,
        buf: &mut [u8],
    ) -> Result<usize, UsbError> {
        if buf.len() > SCRATCH_SIZE {
            return Err(UsbError::Protocol);
        }
        if !data_in {
            unsafe {
                core::ptr::copy_nonoverlapping(buf.as_ptr(), self.scratch_virt, buf.len());
            }
        }
        let trb_addr = {
            let dev = self
                .devices
                .iter_mut()
                .find(|d| d.info.slot_id == slot_id)
                .ok_or(UsbError::NoDevice)?;
            let ep = dev
                .endpoints
                .iter_mut()
                .find(|e| e.dci == dci)
                .ok_or(UsbError::NoDevice)?;
            ep.ring.enqueue(crate::usb_pure::normal_trb(
                self.scratch_phys,
                buf.len() as u32,
                true,
            ))
        };
        self.doorbell(slot_id, dci as u32);
        let ev = self.wait_event(5000, |e| {
            e.trb_type() == TRB_TRANSFER_EVENT
                && e.slot_id() == slot_id
                && e.endpoint_id() == dci
                && e.param == trb_addr
        })?;
        match ev.completion_code() {
            CC_SUCCESS => {
                if data_in {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            self.scratch_virt,
                            buf.as_mut_ptr(),
                            buf.len(),
                        );
                    }
                }
                Ok(buf.len())
            }
            CC_SHORT_PACKET => {
                let transferred = buf.len().saturating_sub(ev.residual_length() as usize);
                if data_in {
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            self.scratch_virt,
                            buf.as_mut_ptr(),
                            transferred,
                        );
                    }
                }
                Ok(transferred)
            }
            CC_STALL => {
                self.reset_endpoint(slot_id, dci);
                Err(UsbError::Completion(CC_STALL))
            }
            code => Err(UsbError::Completion(code)),
        }
    }

    // --------------------------------------------------------------
    // Keyboard polling API (console)
    // --------------------------------------------------------------

    /// Poll the keyboard(s); returns one console byte if available.
    pub fn poll_keyboard(&mut self) -> Option<u8> {
        self.poll_events();
        self.service_keyboard_events();
        for dev in self.devices.iter_mut() {
            if let Some(b) = dev.key_bytes.pop_front() {
                return Some(b);
            }
        }
        None
    }

    pub fn keyboard_ready(&mut self) -> bool {
        self.poll_events();
        self.service_keyboard_events();
        self.devices.iter().any(|d| !d.key_bytes.is_empty())
    }

    // --------------------------------------------------------------
    // Mass storage (BOT + SCSI)
    // --------------------------------------------------------------

    /// All storage LUNs on enumerated devices, probing each with
    /// INQUIRY / TEST UNIT READY / READ CAPACITY. LUNs that do not
    /// answer are skipped. Call once after enumeration; the kernel
    /// caches the result (rescans call it again and diff).
    pub fn storage_devices(&mut self) -> Vec<StorageDevice> {
        let slots: Vec<u8> = self
            .devices
            .iter()
            .filter(|d| !d.gone && d.info.kind == UsbDeviceKind::Storage)
            .map(|d| d.info.slot_id)
            .collect();
        let mut out = Vec::new();
        for slot in slots {
            self.progress_stage(&alloc::format!("storage slot {}", slot));
            let max_lun = self.get_max_lun(slot).unwrap_or(0);
            for lun in 0..=max_lun.min(15) {
                if let Ok(dev) = self.probe_lun(slot, lun) {
                    out.push(dev);
                }
            }
        }
        out
    }

    fn get_max_lun(&mut self, slot_id: u8) -> Result<u8, UsbError> {
        let iface = self
            .devices
            .iter()
            .find(|d| d.info.slot_id == slot_id)
            .map(|d| d.msc_interface)
            .ok_or(UsbError::NoDevice)?;
        let mut buf = [0u8; 1];
        // GET_MAX_LUN: class, interface recipient, request 0xFE.
        // Devices with one LUN may STALL; caller treats as 0.
        let n = self.control_in(
            slot_id,
            setup_packet(0xA1, 0xFE, 0, iface as u16, 1),
            &mut buf,
        )?;
        if n < 1 {
            return Err(UsbError::Protocol);
        }
        Ok(buf[0])
    }

    fn probe_lun(&mut self, slot_id: u8, lun: u8) -> Result<StorageDevice, UsbError> {
        // INQUIRY (also clears unit-attention on many sticks).
        let (cdb, len) = scsi_inquiry(36);
        let mut data = [0u8; 36];
        self.bot_command(slot_id, lun, &cdb[..len], Some((&mut data, true)))?;
        // TEST UNIT READY, retrying through unit attention.
        for _ in 0..5 {
            let (cdb, len) = scsi_test_unit_ready();
            match self.bot_command(slot_id, lun, &cdb[..len], None) {
                Ok(_) => break,
                Err(_) => {
                    let _ = self.request_sense(slot_id, lun);
                    self.delay_ms(50);
                }
            }
        }
        let (cdb, len) = scsi_read_capacity10();
        let mut cap = [0u8; 8];
        self.bot_command(slot_id, lun, &cdb[..len], Some((&mut cap, true)))?;
        let last_lba = u32::from_be_bytes([cap[0], cap[1], cap[2], cap[3]]) as u64;
        let block_size = u32::from_be_bytes([cap[4], cap[5], cap[6], cap[7]]);
        if block_size == 0 || block_size > 4096 || !block_size.is_power_of_two() {
            return Err(UsbError::Protocol);
        }
        Ok(StorageDevice {
            slot_id,
            lun,
            block_size,
            num_blocks: last_lba + 1,
        })
    }

    fn request_sense(&mut self, slot_id: u8, lun: u8) -> Result<u8, UsbError> {
        let (cdb, len) = scsi_request_sense(18);
        let mut data = [0u8; 18];
        self.bot_command(slot_id, lun, &cdb[..len], Some((&mut data, true)))?;
        Ok(data[2] & 0x0F)
    }

    /// One BOT transaction: CBW out, optional data stage, CSW in.
    /// Returns bytes transferred in the data stage.
    fn bot_command(
        &mut self,
        slot_id: u8,
        lun: u8,
        cdb: &[u8],
        data: Option<(&mut [u8], bool)>,
    ) -> Result<usize, UsbError> {
        let (bulk_in, bulk_out) = {
            let dev = self
                .devices
                .iter()
                .find(|d| d.info.slot_id == slot_id)
                .ok_or(UsbError::NoDevice)?;
            (dev.bulk_in_dci, dev.bulk_out_dci)
        };
        if bulk_in == 0 || bulk_out == 0 {
            return Err(UsbError::NoDevice);
        }
        let (data_len, data_in) = match &data {
            Some((buf, dir)) => (buf.len(), *dir),
            None => (0, true),
        };
        self.cbw_tag = self.cbw_tag.wrapping_add(1);
        let tag = self.cbw_tag;
        let cbw = build_cbw(tag, data_len as u32, data_in, lun, cdb);
        let mut cbw_buf = cbw;
        self.bulk_transfer(slot_id, bulk_out, false, &mut cbw_buf)?;

        let mut transferred = 0usize;
        if let Some((buf, dir)) = data {
            match self.bulk_transfer(slot_id, if dir { bulk_in } else { bulk_out }, dir, buf) {
                Ok(n) => transferred = n,
                Err(UsbError::Completion(CC_STALL)) => {
                    // Stall in data stage: clear halt (bulk_transfer
                    // already reset the endpoint) and read the CSW.
                    transferred = 0;
                }
                Err(e) => return Err(e),
            }
        }
        let mut csw_buf = [0u8; 13];
        match self.bulk_transfer(slot_id, bulk_in, true, &mut csw_buf) {
            Ok(_) => {}
            Err(UsbError::Completion(CC_STALL)) => {
                // CSW stall: retry once after halt clear.
                self.bulk_transfer(slot_id, bulk_in, true, &mut csw_buf)?;
            }
            Err(e) => return Err(e),
        }
        let csw = parse_csw(&csw_buf).ok_or(UsbError::Protocol)?;
        if csw.tag != tag {
            return Err(UsbError::Protocol);
        }
        match csw.status {
            0 => Ok(transferred),
            1 => {
                let sense = self.request_sense(slot_id, lun).unwrap_or(0);
                Err(UsbError::Scsi(sense))
            }
            _ => {
                // Phase error: BOT reset recovery.
                self.bot_reset(slot_id);
                Err(UsbError::Protocol)
            }
        }
    }

    fn bot_reset(&mut self, slot_id: u8) {
        let iface = self
            .devices
            .iter()
            .find(|d| d.info.slot_id == slot_id)
            .map(|d| d.msc_interface)
            .unwrap_or(0);
        // Mass Storage Reset (class request 0xFF), then clear halts.
        let _ = self.control_out(slot_id, setup_packet(0x21, 0xFF, 0, iface as u16, 0), &[]);
        let (in_addr, out_addr, in_dci, out_dci) = match self
            .devices
            .iter()
            .find(|d| d.info.slot_id == slot_id)
        {
            Some(d) => (d.bulk_in_addr, d.bulk_out_addr, d.bulk_in_dci, d.bulk_out_dci),
            None => return,
        };
        for (addr, dci) in [(in_addr, in_dci), (out_addr, out_dci)] {
            let _ = self.control_out(
                slot_id,
                setup_packet(0x02, 1, 0, addr as u16, 0), // CLEAR_FEATURE ENDPOINT_HALT
                &[],
            );
            self.reset_endpoint(slot_id, dci);
        }
    }

    /// Flush a storage LUN's write cache (SYNCHRONIZE CACHE).
    /// Writes already use FUA; this is the shutdown belt-and-braces.
    pub fn storage_sync(&mut self, dev: &StorageDevice) -> Result<(), UsbError> {
        let (cdb, len) = scsi_sync_cache10();
        self.bot_command(dev.slot_id, dev.lun, &cdb[..len], None)?;
        Ok(())
    }

    /// Read one 512-byte CP/M sector from a storage LUN.
    pub fn storage_read_sector(
        &mut self,
        dev: &StorageDevice,
        lba512: u64,
        buf: &mut [u8; 512],
    ) -> Result<(), UsbError> {
        let bs = dev.block_size as u64;
        if bs == 512 {
            let (cdb, len) = scsi_read10(lba512 as u32, 1);
            let n = self.bot_command(dev.slot_id, dev.lun, &cdb[..len], Some((buf, true)))?;
            if n < 512 {
                return Err(UsbError::Protocol);
            }
            return Ok(());
        }
        // Larger device blocks: read the whole block, slice out ours.
        let block_lba = lba512 * 512 / bs;
        let offset = (lba512 * 512 % bs) as usize;
        let mut block = alloc::vec![0u8; bs as usize];
        let (cdb, len) = scsi_read10(block_lba as u32, 1);
        self.bot_command(dev.slot_id, dev.lun, &cdb[..len], Some((&mut block, true)))?;
        buf.copy_from_slice(&block[offset..offset + 512]);
        Ok(())
    }

    /// Read multiple 512-byte sectors (installer copy path).
    /// Chunks to the 8 KiB DMA scratch per BOT transaction.
    pub fn storage_read_sectors(
        &mut self,
        dev: &StorageDevice,
        lba512: u64,
        buf: &mut [u8],
    ) -> Result<(), UsbError> {
        if dev.block_size != 512 {
            for (i, chunk) in buf.chunks_mut(512).enumerate() {
                let mut sector = [0u8; 512];
                self.storage_read_sector(dev, lba512 + i as u64, &mut sector)?;
                chunk.copy_from_slice(&sector[..chunk.len()]);
            }
            return Ok(());
        }
        let mut done = 0usize;
        while done < buf.len() {
            let chunk = (buf.len() - done).min(SCRATCH_SIZE);
            let count = (chunk / 512) as u16;
            let (cdb, len) = scsi_read10((lba512 + (done as u64 / 512)) as u32, count);
            let n = self.bot_command(
                dev.slot_id,
                dev.lun,
                &cdb[..len],
                Some((&mut buf[done..done + chunk], true)),
            )?;
            if n < chunk {
                return Err(UsbError::Protocol);
            }
            done += chunk;
        }
        Ok(())
    }

    /// Write multiple 512-byte sectors (FUA; installer copy path).
    pub fn storage_write_sectors(
        &mut self,
        dev: &StorageDevice,
        lba512: u64,
        buf: &[u8],
    ) -> Result<(), UsbError> {
        if dev.block_size != 512 {
            for (i, chunk) in buf.chunks(512).enumerate() {
                let mut sector = [0u8; 512];
                sector[..chunk.len()].copy_from_slice(chunk);
                self.storage_write_sector(dev, lba512 + i as u64, &sector)?;
            }
            return Ok(());
        }
        let mut done = 0usize;
        while done < buf.len() {
            let chunk = (buf.len() - done).min(SCRATCH_SIZE);
            let count = (chunk / 512) as u16;
            let (cdb, len) =
                scsi_write10((lba512 + (done as u64 / 512)) as u32, count, true);
            let mut tmp = alloc::vec![0u8; chunk];
            tmp.copy_from_slice(&buf[done..done + chunk]);
            self.bot_command(dev.slot_id, dev.lun, &cdb[..len], Some((&mut tmp, false)))?;
            done += chunk;
        }
        Ok(())
    }

    /// Write one 512-byte CP/M sector (FUA: forced unit access, so
    /// the data reaches the stick before we report success).
    pub fn storage_write_sector(
        &mut self,
        dev: &StorageDevice,
        lba512: u64,
        buf: &[u8; 512],
    ) -> Result<(), UsbError> {
        let bs = dev.block_size as u64;
        if bs == 512 {
            let (cdb, len) = scsi_write10(lba512 as u32, 1, true);
            let mut tmp = *buf;
            self.bot_command(dev.slot_id, dev.lun, &cdb[..len], Some((&mut tmp, false)))?;
            return Ok(());
        }
        let block_lba = lba512 * 512 / bs;
        let offset = (lba512 * 512 % bs) as usize;
        let mut block = alloc::vec![0u8; bs as usize];
        let (cdb, len) = scsi_read10(block_lba as u32, 1);
        self.bot_command(dev.slot_id, dev.lun, &cdb[..len], Some((&mut block, true)))?;
        block[offset..offset + 512].copy_from_slice(buf);
        let (cdb, len) = scsi_write10(block_lba as u32, 1, true);
        self.bot_command(dev.slot_id, dev.lun, &cdb[..len], Some((&mut block, false)))?;
        Ok(())
    }
}

fn kind_name(kind: UsbDeviceKind) -> &'static str {
    match kind {
        UsbDeviceKind::Keyboard => "keyboard",
        UsbDeviceKind::Storage => "storage",
        UsbDeviceKind::Hub => "hub",
        UsbDeviceKind::Other => "device",
    }
}

fn route_depth(route: u32) -> u32 {
    let mut depth = 0;
    let mut r = route;
    while r & 0xF != 0 {
        depth += 1;
        r >>= 4;
    }
    depth
}

/// Endpoint-context dwords 0..4 for Configure Endpoint / Address
/// Device. Periodic (interrupt) endpoints must carry a nonzero
/// Max ESIT Payload (dword 4 high half): Intel schedulers may
/// never service a periodic endpoint whose ESIT payload is 0,
/// while QEMU ignores the field entirely. CErr is only defined
/// for control/bulk; interrupt endpoints get 0.
fn ep_context_dwords(
    ep_type: u32,
    max_packet: u16,
    interval: u32,
    ring_phys: u64,
) -> [u32; 5] {
    let periodic = ep_type == 3 || ep_type == 7;
    let d0 = (interval & 0xFF) << 16;
    let cerr = if periodic { 0 } else { 3 };
    let d1 = (cerr << 1) | (ep_type << 3) | ((max_packet as u32) << 16);
    let d2 = (ring_phys as u32) | 1; // DCS = 1 (producer cycle starts set)
    let d3 = (ring_phys >> 32) as u32;
    // Average TRB length (low) + Max ESIT Payload (high, periodic).
    let d4 = (max_packet as u32) | if periodic { (max_packet as u32) << 16 } else { 0 };
    [d0, d1, d2, d3, d4]
}

/// xHCI endpoint-context interval (log2 of 125 µs units) from the
/// descriptor bInterval, per speed.
fn ep_interval(speed_code: u8, b_interval: u8) -> u32 {
    match speed_code {
        speed::HIGH | speed::SUPER | speed::SUPER_PLUS => {
            // bInterval is already a 2^(n-1) * 125 µs exponent.
            (b_interval.saturating_sub(1) as u32).min(15)
        }
        _ => {
            // FS/LS: bInterval is milliseconds. interval =
            // floor(log2(bInterval * 8)) (125 µs units per ms = 8).
            let units = (b_interval.max(1) as u32) * 8;
            (31 - units.leading_zeros()).min(15)
        }
    }
}

/// Pick the interface we can drive: HID boot keyboard, BOT/SCSI
/// storage, or hub. Returns (kind, interface if any).
fn classify<'a>(
    dev: &crate::usb_pure::DeviceDescriptor,
    config: &'a ConfigDescriptor,
) -> (UsbDeviceKind, Option<&'a crate::usb_pure::InterfaceDescriptor>) {
    if dev.device_class == 9 {
        let iface = config.interfaces.iter().find(|i| i.class == 9);
        return (UsbDeviceKind::Hub, iface);
    }
    for iface in &config.interfaces {
        // HID boot keyboard: class 3, subclass 1 (boot), protocol 1.
        if iface.class == 3 && iface.subclass == 1 && iface.protocol == 1 {
            return (UsbDeviceKind::Keyboard, Some(iface));
        }
    }
    for iface in &config.interfaces {
        // Mass storage: class 8, subclass 6 (SCSI transparent) or
        // 5 (SFF-8070i, treat as SCSI), protocol 0x50 (BOT).
        if iface.class == 8 && (iface.subclass == 6 || iface.subclass == 5) && iface.protocol == 0x50
        {
            return (UsbDeviceKind::Storage, Some(iface));
        }
    }
    for iface in &config.interfaces {
        if iface.class == 9 {
            return (UsbDeviceKind::Hub, Some(iface));
        }
    }
    (UsbDeviceKind::Other, None)
}

// The controller holds raw MMIO/DMA pointers. It is only ever
// accessed under the kernel's USB mutex, single-threaded, so moving
// it between contexts is safe.
unsafe impl Send for UsbController {}

#[cfg(test)]
mod caps_tests {
    use super::*;
    fn caps(slots: u8, scratch: u32) -> XhciCaps {
        XhciCaps { max_slots: slots, max_ports: 16, ctx_size: 64, max_scratchpads: scratch }
    }
    #[test]
    fn qemu_like_caps_fit_old_pool() {
        // QEMU: few/no scratchpads — init well under 256 KiB.
        assert!(caps(64, 0).init_pool_bytes() < 64 * 1024);
    }
    #[test]
    fn real_controller_scratchpads_sized() {
        // 1023 scratchpads = 4 MiB pages + 8 KiB array: the old
        // fixed 256 KiB pool could never hold this (real-laptop
        // OutOfMemory, 2026-12-26).
        let need = caps(64, 1023).init_pool_bytes();
        assert!(need > 1023 * 4096);
        assert!(need < 1023 * 4096 + 64 * 1024);
        assert!(caps(32, 16).init_pool_bytes() > 16 * 4096);
    }
    #[test]
    fn interrupt_ep_context_has_esit_and_no_cerr() {
        // Dell 413c:2005 low-speed keyboard: interval ctx 6,
        // maxpkt 8. Periodic endpoints need Max ESIT Payload set
        // or Intel schedulers may never service them.
        let dw = ep_context_dwords(7, 8, 6, 0x1_0000);
        assert_eq!(dw[0], 6 << 16);
        assert_eq!((dw[1] >> 1) & 0x3, 0); // CErr = 0 for interrupt
        assert_eq!((dw[1] >> 3) & 0x1F, 7); // interrupt IN
        assert_eq!(dw[1] >> 16, 8); // max packet
        assert_eq!(dw[4] & 0xFFFF, 8); // average TRB length
        assert_eq!(dw[4] >> 16, 8); // Max ESIT Payload
        // Bulk keeps CErr=3 and no ESIT.
        let dw = ep_context_dwords(6, 512, 0, 0x2_0000);
        assert_eq!((dw[1] >> 1) & 0x3, 3);
        assert_eq!(dw[4] >> 16, 0);
    }
    #[test]
    fn ls_keyboard_interval_encoding() {
        // Low/full speed bInterval is milliseconds: 10 ms ->
        // floor(log2(80)) = 6 (8 ms in 125 us units).
        assert_eq!(ep_interval(speed::LOW, 10), 6);
        assert_eq!(ep_interval(speed::FULL, 1), 3);
        assert_eq!(ep_interval(speed::HIGH, 7), 6);
    }
    #[test]
    fn enabled_slots_capped() {
        assert_eq!(caps(255, 0).enabled_slots(), MAX_ENABLED_SLOTS);
        assert_eq!(caps(8, 0).enabled_slots(), 8);
    }
}

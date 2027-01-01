//! Native 64-bit CP/M kernel.
//!
//! Boot: the `bootloader` crate (UEFI) loads this kernel in long mode
//! with paging and a framebuffer set up. `kernel_main` then:
//! * sets up the frame allocator and heap,
//! * initialises USB (xHCI: HID keyboard + mass storage) and
//!   internal storage (AHCI + NVMe),
//! * fills the BDOS drive table (A:-Z:; ATA, internal, and USB
//!   storage in priority order, RAM-disk fallbacks for A:/B:),
//! * creates the BDOS (global, behind a spin Mutex) and the dual
//!   console (framebuffer + serial out, keyboard + serial in),
//! * runs the CCP command loop.
//!
//! Programs are native 64-bit flat binaries. The kernel maps them at
//! 0x400100 (zero page at 0x400000), gives them a fresh stack, puts
//! the BDOS entry address in RBX, and jumps to them. BDOS function 0
//! (or a bare `ret`) returns to the kernel via `exit_stub`.

#![no_std]
#![no_main]

extern crate alloc;

mod console;
mod disk;
mod install;
mod mmio;
mod storage;
mod usb;
mod memory;
mod program;
mod rawdev;
mod system;

use alloc::boxed::Box;
use bdos::{Bdos, BdosAction, Console, MemoryInfo};
use core::sync::atomic::{AtomicU64, Ordering};
use bios::timing::{ms_since, rdtsc};
use bios::{FramebufferConsole, PixelFormat as BiosPixelFormat, Serial};
use bootloader_api::info::{MemoryRegionKind, PixelFormat as BootPixelFormat};
use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::{entry_point, BootInfo};
use console::DualConsole;
use cpmfs::{CpmFs, Disk};
use memory::BootFrameAllocator;
use spin::Mutex;
use system::KernelSystem;
use x86_64::structures::paging::{OffsetPageTable, PageTable};
use x86_64::{registers::control::Cr3, VirtAddr};

/// Bootloader config: the default, plus a mapping of all physical
/// memory (needed for the frame allocator, the heap, and program
/// loading, which all work through the physical-memory offset).
const BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::new_default());
    config
};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

/// The global BDOS. Set up once in `kernel_main`; locked briefly by
/// the CCP's System methods and by the BDOS entry (program calls).
/// Never held across a program run (a program's BDOS calls would
/// deadlock otherwise).
pub static BDOS: Mutex<Option<Bdos<'static, dyn Disk + Send, dyn Console + Send>>> =
    Mutex::new(None);

/// Run a closure with the BDOS locked.
pub fn bdos_lock<F, R>(f: F) -> R
where
    F: FnOnce(&mut Bdos<'static, dyn Disk + Send, dyn Console + Send>) -> R,
{
    let mut guard = BDOS.lock();
    let bdos = guard.as_mut().expect("BDOS not initialized");
    f(bdos)
}

/// Machine memory figures for BDOS function 100, published from
/// the frame allocator (which the CCP's System owns mutably, so
/// the BDOS entry cannot reach it directly). Refreshed at boot
/// and after anything that allocates frames (program runs, USB
/// rescans); heap figures are read live at dispatch time.
static MEM_TOTAL_USABLE: AtomicU64 = AtomicU64::new(0);
/// ACPI RSDP physical address from the bootloader (0 = none),
/// kept for BYE/SHUTDOWN power-off.
pub static RSDP_PHYS: AtomicU64 = AtomicU64::new(0);
/// Physical-memory offset, kept for ACPI table access at shutdown.
pub static PHYS_OFFSET: AtomicU64 = AtomicU64::new(0);
static MEM_ALLOCATOR_RAM: AtomicU64 = AtomicU64::new(0);
static MEM_FREE_ESTIMATE: AtomicU64 = AtomicU64::new(0);

/// Publish the frame allocator's current figures for function 100.
pub fn publish_memory_stats(frame_allocator: &BootFrameAllocator) {
    MEM_TOTAL_USABLE.store(frame_allocator.total_usable(), Ordering::Relaxed);
    MEM_ALLOCATOR_RAM.store(frame_allocator.allocator_total(), Ordering::Relaxed);
    MEM_FREE_ESTIMATE.store(frame_allocator.free_estimate(), Ordering::Relaxed);
}

/// Assemble the MemoryInfo block function 100 serves right now.
fn current_memory_info() -> MemoryInfo {
    let mut info = MemoryInfo::program_layout();
    info.total_usable_ram = MEM_TOTAL_USABLE.load(Ordering::Relaxed);
    info.allocator_ram = MEM_ALLOCATOR_RAM.load(Ordering::Relaxed);
    info.free_ram_estimate = MEM_FREE_ESTIMATE.load(Ordering::Relaxed);
    info.kernel_heap_size = memory::heap_size();
    info.kernel_heap_free = memory::heap_free();
    info.flags = bdos::MEMINFO_FLAG_HEAP_FREE_VALID | bdos::MEMINFO_FLAG_FREE_RAM_VALID;
    info
}

/// Address of the BDOS entry function (passed to programs in RBX).
pub fn bdos_entry_addr() -> u64 {
    bdos_entry as *const () as u64
}

/// The BDOS entry for native programs. Called with
/// (func, arg1, arg2) in (RDI, RSI, RDX); returns the packed result
/// (A in bits 0-7, HL in bits 8-39) in RAX. HL is 32 bits wide so
/// the A:-Z: login/read-only vectors fit; the low 16 bits keep
/// their CP/M 2.2 meaning.
/// Function 0 (warm boot) returns to the kernel via `exit_stub`.
pub extern "C" fn bdos_entry(func: u64, arg1: u64, _arg2: u64) -> u64 {
    let result = bdos_lock(|bdos| {
        if func == bdos::FUNC_GET_MEMORY_INFO as u64 {
            // Refresh the live figures (heap free especially)
            // before serving the block.
            bdos.set_memory_info(current_memory_info());
        }
        bdos.dispatch(func as u8, arg1)
    });
    if result.action == BdosAction::WarmBoot {
        unsafe {
            core::arch::asm!("jmp {}", sym program::exit_stub, options(noreturn));
        }
    }
    ((result.hl as u64) << 8) | (result.a as u64)
}

/// Get the active level-4 page table (via the physical-memory offset).
unsafe fn active_level_4_table(physical_memory_offset: VirtAddr) -> &'static mut PageTable {
    let (level_4_table_frame, _) = Cr3::read();
    let phys = level_4_table_frame.start_address();
    let virt = physical_memory_offset + phys.as_u64();
    let page_table_ptr: *mut PageTable = virt.as_mut_ptr();
    unsafe { &mut *page_table_ptr }
}

/// Map a bootloader pixel format to the bios crate's.
fn map_pixel_format(f: BootPixelFormat) -> BiosPixelFormat {
    match f {
        BootPixelFormat::Rgb => BiosPixelFormat::Rgb,
        BootPixelFormat::Bgr => BiosPixelFormat::Bgr,
        BootPixelFormat::U8 => BiosPixelFormat::U8,
        _ => BiosPixelFormat::Unknown,
    }
}

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    // ---- Memory first: the heap must exist before ANY allocation.
    // (The framebuffer console allocates its text grid on the heap.)
    let phys_mem_offset = boot_info
        .physical_memory_offset
        .into_option()
        .expect("bootloader did not map physical memory");
    RSDP_PHYS.store(boot_info.rsdp_addr.into_option().unwrap_or(0), Ordering::Relaxed);
    PHYS_OFFSET.store(phys_mem_offset, Ordering::Relaxed);
    let mut frame_allocator = BootFrameAllocator::new(&boot_info.memory_regions);
    unsafe {
        // 32 MiB heap. The CP/M disks on ATA are not heap, but each
        // RAM drive copies an 8 MiB image into a heap Vec and the
        // drive table can hold two of them (A: + B: on a machine
        // with no ATA filesystem), so the heap must fit 16 MiB of
        // RAM disks plus the framebuffer console grid and CCP/BDOS
        // allocations.
        memory::init_heap(&mut frame_allocator, phys_mem_offset, 32 * 1024 * 1024);
    }

    // ---- Framebuffer console (early, for boot messages) ----
    let mut fb_console = {
        let mut fb_opt = boot_info.framebuffer.as_mut();
        match fb_opt.as_mut() {
            Some(fb) => {
                let info = fb.info();
                let addr = fb.buffer_mut().as_mut_ptr() as usize;
                FramebufferConsole::new(
                    addr,
                    info.width,
                    info.height,
                    info.stride,
                    info.bytes_per_pixel,
                    map_pixel_format(info.pixel_format),
                )
            }
            None => {
                // No framebuffer: null console (serial only). The
                // bios console tolerates a null address.
                FramebufferConsole::new(0, 0, 0, 0, 0, BiosPixelFormat::Unknown)
            }
        }
    };
    let _ = &mut fb_console;
    let mut console = DualConsole::new(fb_console);
    console.write_str(&alloc::format!(
        "CPM64 v{} -- native 64-bit CP/M\r\nIn tribute to Gary Kildall (1942-1994), creator of CP/M.\r\nBooting...\r\n",
        bdos::OS_VERSION
    ));
    console.write_str(&console.ps2_diag());
    console.write_str("\r\n");

    // ---- Page-table mapper (for program loading) ----
    let mut mapper = unsafe {
        let l4 = active_level_4_table(VirtAddr::new(phys_mem_offset));
        OffsetPageTable::new(l4, VirtAddr::new(phys_mem_offset))
    };

    // ---- One PCI scan for all controllers we drive ----
    // Progress + timing lines: the PS/2 line used to be followed
    // by a long silent stretch (PCI + USB + storage), which read
    // as a hang on real hardware. Each phase now announces
    // itself first and reports its approximate time after.
    console.write_str("Boot: scanning PCI controllers...\r\n");
    let t0 = rdtsc();
    let controllers = bios::pci::scan_controllers();
    let pci_ms = ms_since(t0);

    // ---- USB: xHCI keyboard + mass storage (laptop path) ----
    console.write_str("Boot: scanning USB (xHCI)...");
    let t0 = rdtsc();
    let (usb_log, usb_storage) = usb::init(
        &mut mapper,
        &mut frame_allocator,
        phys_mem_offset,
        controllers.xhci,
        &mut console,
    );
    console.write_str(" done\r\n");
    for line in &usb_log {
        console.write_str(line);
        console.write_str("\r\n");
    }
    if usb::has_keyboard() {
        console.write_str("USB keyboard ready\r\n");
    }
    let usb_ms = ms_since(t0);

    // ---- Internal storage: AHCI + NVMe ----
    console.write_str("Boot: scanning internal storage (AHCI/NVMe)...\r\n");
    let t0 = rdtsc();
    let (storage_log, internal_disks) = storage::init(
        &mut mapper,
        &mut frame_allocator,
        phys_mem_offset,
        controllers.ahci,
        controllers.nvme,
    );
    for line in &storage_log {
        console.write_str(line);
        console.write_str("\r\n");
    }
    console.write_str(&alloc::format!(
        "Boot timing: PCI {} ms, USB {} ms, storage {} ms (approx)\r\n",
        pci_ms,
        usb_ms,
        ms_since(t0)
    ));

    // ---- Drives: fill the BDOS drive table (A:-Z:) ----
    let boot_drives = disk::select_drives(&usb_storage, &internal_disks);
    let mut drives = bdos::empty_drive_table();
    for (letter, bd) in boot_drives {
        if letter == 0 {
            console.write_str(&bd.source.message());
            console.write_str("\r\n");
        } else {
            console.write_str(&alloc::format!(
                "Drive {}: {} ({}){}\r\n",
                (b'A' + letter) as char,
                bd.label,
                bd.source.kind().label(),
                if bd.source.kind() == bdos::DriveKind::Ram {
                    ", changes lost on reboot"
                } else {
                    ""
                }
            ));
        }
        let disk: &'static mut (dyn Disk + Send) = Box::leak(bd.disk);
        let fs = CpmFs::new(disk);
        // Labels are built at runtime (USB slot numbers); leak them
        // for the drive table's &'static str.
        let cpm_mounted = !matches!(
            bd.source,
            disk::DiskSource::UsbUnformatted { .. }
                | disk::DiskSource::InternalUnformatted { .. }
                | disk::DiskSource::RamEmbedded
                | disk::DiskSource::RamBlank
        );
        install::register_letter(letter, bd.raw, cpm_mounted);
        let label: &'static str = Box::leak(bd.label.into_boxed_str());
        drives[letter as usize] =
            Some(bdos::Drive::new(fs, bd.source.kind(), label));
    }
    let _ = MemoryRegionKind::Usable; // (kept for clarity; regions used above)

    // ---- BDOS (global). Construction logs A: in. ----
    let console_box: Box<dyn Console + Send> = Box::new(console);
    let console_static: &'static mut (dyn Console + Send) = Box::leak(console_box);
    let bdos = Bdos::with_drives(drives, console_static, 0);
    *BDOS.lock() = Some(bdos);
    bdos_lock(|bdos| {
        bdos.set_raw_device_access(Box::new(rawdev::KernelRawDevices));
    });
    publish_memory_stats(&frame_allocator);
    bdos_lock(|bdos| bdos.set_memory_info(current_memory_info()));
    bdos_lock(|bdos| {
        assert!(
            bdos.get_login_vector() & 1 == 1,
            "drive A: failed to log in at boot"
        );
    });

    // ---- DEVICE.CFG: apply saved console colours/font/cursor ----
    // Plain-text config on A: (see DEVICE). Forgiving parse:
    // unknown lines are ignored; colours apply before the banner.
    bdos_lock(|bdos| {
        let mut buf = [0u8; 2048];
        let read = match bdos.drives[0].as_mut() {
            Some(drive) => drive.fs.read("DEVICE.CFG", 0, &mut buf).ok(),
            None => None,
        };
        if let Some(n) = read {
            if n > 0 {
                let text = alloc::string::String::from_utf8_lossy(&buf[..n]);
                let cfg = cpm64_util::parse_device_cfg(&text);
                bdos.console.set_console_colors(cfg.fg, cfg.bg);
                bdos.console.set_font_scale(cfg.font_scale);
                bdos.console.set_cursor_style(cfg.cursor.code());
            }
        }
    });

    // ---- Banner (via the BDOS) ----
    let banner = alloc::format!(
        "\r\nCPM64 v{} -- native 64-bit CP/M\r\nIn tribute to Gary Kildall (1942-1994), creator of CP/M.\r\n(C) 2026 Bensley Computers. Type DIR to list files, DRIVES to list drives, USB to rescan USB, INSTALL to install on an internal disk, BYE to shut down. Transients: PIP STAT DUMP ED DEVICE BASIC IMPORT EXPORT HELLO MEMINFO.\r\n",
        bdos::OS_VERSION
    );
    bdos_lock(|bdos| {
        for b in banner.bytes() {
            bdos.console_output(b);
        }
    });

    // ---- CCP loop (never returns; BYE/SHUTDOWN powers off) ----
    let system = KernelSystem::new(&mut mapper, &mut frame_allocator, phys_mem_offset);
    let mut ccp = ccp::Ccp::new(system);
    ccp.run();
}

/// Panic handler: print to the serial port (direct UART access, no
/// locks — the BDOS/console may be locked when a panic happens) and halt.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    use core::fmt::Write;
    struct SerialWriter(Serial);
    impl Write for SerialWriter {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            self.0.write_str(s);
            Ok(())
        }
    }
    let mut w = SerialWriter(Serial::new());
    let _ = write!(w, "\r\nKERNEL PANIC: {}\r\n", info.message());
    if let Some(loc) = info.location() {
        let _ = write!(w, "at {}:{}:{}\r\n", loc.file(), loc.line(), loc.column());
    }
    loop {
        x86_64::instructions::hlt();
    }
}

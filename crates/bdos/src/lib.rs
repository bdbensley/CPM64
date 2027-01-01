//! CP/M 2.2 BDOS (Basic Disk Operating System), native 64-bit Rust.
//!
//! The BDOS implements CP/M 2.2 functions 0-37, plus CPM64
//! extension functions 100 (memory information), 101 (drive
//! information, for STAT), 102 (console colours/font/cursor, for
//! DEVICE) and 103 (raw removable-device sectors, for
//! IMPORT/EXPORT).
//! It works against a
//! [`cpmfs::CpmFs`] filesystem (backed by any [`cpmfs::Disk`]) and a
//! [`Console`] trait (implemented by the kernel's dual console).
//!
//! # 64-bit ABI notes (deliberate deviations from 8-bit CP/M)
//! * Addresses are 64-bit. The BDOS holds a `mem_base` (added to every
//!   address it dereferences): in the kernel `mem_base` is 0, so addresses
//!   are absolute virtual addresses (the program's memory is mapped at
//!   0x400000, the kernel's own memory is mapped where the bootloader put
//!   it). In host tests `mem_base` points at a test buffer and addresses
//!   are offsets into it.
//! * The DMA address is a 64-bit address, set with function 26. The
//!   default DMA for a program is load_address + 0x80 (0x400080).
//! * The BDOS owns a 26-entry drive table (A:-Z:). Each populated
//!   slot holds its own mounted [`cpmfs::CpmFs`]; empty slots are
//!   simply absent drives. The FCB drive byte is honored everywhere:
//!   0 = current drive, 1 = A:, ..., 26 = Z:. Selecting or first
//!   accessing a drive logs it in (mounts it and rebuilds its
//!   allocation bitmap); the login vector (function 24) is a native
//!   32-bit extension whose low 16 bits keep the CP/M 2.2 A:-P:
//!   meaning. Function 37 (reset drives) logs the masked drives back
//!   out so the next access re-reads the disk.
//! * The disk map in directory entries is filled from the real block
//!   list (cpmfs tracks it), but the BDOS does not use it for I/O —
//!   file offsets are computed from extent/record numbers.

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use cpmfs::{parse_name, CpmFs, DirEntry, Disk, FsError};

/// Console abstraction. The kernel implements this with the dual console
/// (PS/2 keyboard + serial in, framebuffer + serial out).
pub trait Console {
    /// Blocking read of one byte (no echo — the BDOS echoes when needed).
    fn read_char(&mut self) -> u8;
    /// Write one byte.
    fn write_char(&mut self, ch: u8);
    /// Write a run of bytes. Consoles with a framebuffer override
    /// this to batch scrolling (one pixel move per string, not per
    /// line); the default is byte-at-a-time.
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_char(b);
        }
    }
    /// True if a byte is available without blocking.
    fn char_ready(&mut self) -> bool;
    /// Non-blocking read: one byte if a key is waiting, else None.
    /// Must not block on input that produces no byte (a bare
    /// modifier press/release on a PS/2 keyboard is data-ready at
    /// the hardware level but is not a character). The default
    /// trusts `char_ready`; consoles whose readiness can over-report
    /// override this to drain and translate for real.
    fn poll_char(&mut self) -> Option<u8> {
        if self.char_ready() {
            Some(self.read_char())
        } else {
            None
        }
    }
    /// Printer (list device) output.
    fn list_out(&mut self, ch: u8);
    /// Set console foreground/background colours (0xRRGGBB).
    /// Returns false if this console cannot do colours.
    fn set_console_colors(&mut self, _fg: u32, _bg: u32) -> bool {
        false
    }
    /// Current console colours (fg, bg) as 0xRRGGBB.
    fn console_colors(&mut self) -> (u32, u32) {
        (0xFFFFFF, 0x000000)
    }
    /// Clear the screen, filling with the background colour.
    fn clear_screen(&mut self) {}
    /// Set glyph scale (1..=4). False if unsupported.
    fn set_font_scale(&mut self, _scale: u32) -> bool { false }
    /// Current glyph scale.
    fn font_scale(&mut self) -> u32 { 1 }
    /// Set cursor style code (0 block, 1 underline, 2 off).
    fn set_cursor_style(&mut self, _code: u32) -> bool { false }
    /// Current cursor style code.
    fn cursor_style(&mut self) -> u32 { 0 }
    /// Show cursor solid (entering input wait; blink restarts).
    fn show_cursor(&mut self) {}
    /// Toggle cursor blink phase (input poll loop timer).
    fn tick_cursor(&mut self) {}
}

/// What the BDOS asks the caller to do after a dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BdosAction {
    /// Normal return to the caller.
    Continue,
    /// Function 0 (system reset): return to the CCP / exit the program.
    WarmBoot,
}

/// Number of drive slots in the BDOS drive table: A: through Z:.
pub const MAX_DRIVES: usize = 26;

/// CP/M64-native OS version (the BDOS crate version). BDOS function
/// 12 still reports the CP/M compatibility level (0x0022 = CP/M 2.2);
/// this is the native OS release version.
pub const OS_VERSION: &str = env!("CARGO_PKG_VERSION");

/// BDOS function number of the CPM64 memory-information extension.
/// Deliberately far above the CP/M 2.2 range (0-37) and the CP/M
/// Plus additions (38-40, ...), so it cannot collide with a classic
/// function if more of those are ever implemented.
pub const FUNC_GET_MEMORY_INFO: u8 = 100;

/// Version of the [`MemoryInfo`] parameter-block layout.
pub const MEMORY_INFO_VERSION: u32 = 1;
/// Size in bytes of the version-1 [`MemoryInfo`] parameter block.
pub const MEMORY_INFO_SIZE: u32 = 128;

/// `MemoryInfo.flags` bit: `kernel_heap_free` is a live figure
/// (not merely the heap size repeated).
pub const MEMINFO_FLAG_HEAP_FREE_VALID: u64 = 1 << 0;
/// `MemoryInfo.flags` bit: `free_ram_estimate` is a live figure
/// from the frame allocator (not merely the allocator total).
pub const MEMINFO_FLAG_FREE_RAM_VALID: u64 = 1 << 1;

/// BDOS function 101 (CPM64 extension): drive information for STAT.
/// Caller passes a parameter block: u32 capacity, u8 drive
/// (0=A..25=Z, 0xFF=current), then fields are filled in. Layout
/// (little-endian, fixed offsets, versioned like function 100):
/// 0 u32 size, 4 u32 version, 8 u8 drive, 9 u8 kind code,
/// 10 u8 logged_in, 11 u8 read_only, 12 u32 block_size,
/// 16 u64 capacity_bytes, 24 u64 free_bytes, 32 u64 used_bytes,
/// 40 u32 dir_entries_total, 44 u32 dir_entries_used,
/// 48 u32 user, 52 u32 reserved. Size 64. A=0/HL=version on
/// success; A=0xFF/HL=required size on bad capacity, A=0xFE if
/// the drive is absent.
pub const FUNC_GET_DRIVE_INFO: u8 = 101;
pub const DRIVE_INFO_VERSION: u32 = 1;
pub const DRIVE_INFO_SIZE: u32 = 64;

/// BDOS function 102 (CPM64 extension): console colours/font/cursor
/// for DEVICE. Parameter block: 0 u32 size, 4 u32 version, 8 u8 op
/// (0=get, 1=set colours, 2=reset white-on-black+normal font+block
/// cursor, 3=clear screen, 4=set font scale from offset 20,
/// 5=set cursor style from offset 24: 0 block, 1 underline, 2 off),
/// 12 u32 fg (0xRRGGBB), 16 u32 bg, 20 u32 font scale (1..4),
/// 24 u32 cursor style. On return fg/bg/scale/cursor hold values
/// now in effect. Size 32. A=0/HL=version on success,
/// A=0xFF/HL=required size on bad capacity, A=0xFE if the console
/// cannot do colours.
pub const FUNC_CONSOLE_COLORS: u8 = 102;
pub const CONSOLE_COLORS_VERSION: u32 = 3;
pub const CONSOLE_COLORS_SIZE: u32 = 32;
pub const CONSOLE_OP_GET: u8 = 0;
pub const CONSOLE_OP_SET: u8 = 1;
pub const CONSOLE_OP_RESET: u8 = 2;
pub const CONSOLE_OP_CLEAR: u8 = 3;
pub const CONSOLE_OP_SET_FONT: u8 = 4;
pub const CONSOLE_OP_SET_CURSOR: u8 = 5;

/// BDOS function 103 (CPM64 extension): raw sector access to
/// removable USB storage that is NOT a mounted CP/M volume, for
/// IMPORT/EXPORT (FAT sticks from Linux/Windows/Mac). The kernel
/// supplies the device list and enforces the exclusion: the
/// system/boot volume and every mounted CP/M filesystem are
/// never offered, and internal disks are never offered at all.
///
/// Parameter block (little-endian, versioned like function 100):
/// 0 u32 size, 4 u32 version, 8 u8 op (0=list, 1=read, 2=write,
/// 3=flush), 9 u8 reserved, 10 u16 reserved, 12 u32 index
/// (list: which device; read/write/flush: ignored),
/// 16 u32 device_id (out on list; in on read/write/flush, must
/// match a listed device), 20 u32 count (list: out, number of
/// devices; read/write: sectors, max 128), 24 u64 lba,
/// 32 u64 buffer address (inside the program region or stack),
/// 40 u64 sectors (out on list: device capacity in 512-byte
/// sectors), 48 u32 flags (out: bit0 removable, bit1 writable),
/// 52 u32 block_size (out on list: logical block bytes, 512 or
/// 4096), 56 char label[64] (out on list/diag, NUL-padded).
/// Op 4 (diag): index in, count=total lines out, label=line:
/// USB enumeration failures and the like, so IMPORT can say
/// "a stick failed enumeration" instead of "no FAT partition".
/// Size 128. Returns A=0/HL=version on success; A=0xFF bad
/// capacity, 0xFE no such device, 0xFD bad op, 0xFC I/O error,
/// 0xFB out of range / bad buffer, 0xFA no raw-device support.
pub const FUNC_RAW_DEVICE: u8 = 103;
pub const RAW_DEVICE_VERSION: u32 = 1;
pub const RAW_DEVICE_SIZE: u32 = 128;
pub const RAW_OP_LIST: u8 = 0;
pub const RAW_OP_READ: u8 = 1;
pub const RAW_OP_WRITE: u8 = 2;
pub const RAW_OP_FLUSH: u8 = 3;
pub const RAW_OP_DIAG: u8 = 4;
pub const RAW_FLAG_REMOVABLE: u32 = 1 << 0;
pub const RAW_FLAG_WRITABLE: u32 = 1 << 1;
/// Largest sector count one function-103 call moves (64 KiB).
pub const RAW_MAX_SECTORS: u32 = 128;

/// One raw removable device offered by function 103.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawDeviceInfo {
    pub device_id: u32,
    pub sectors: u64,
    pub flags: u32,
    pub block_size: u32,
    pub label: String,
}

/// Kernel-supplied raw removable-device access for function 103.
/// Implementations must never offer the system/boot volume or a
/// mounted CP/M filesystem. Errors are BDOS A-register codes
/// (0xFE no device, 0xFC I/O, 0xFB out of range).
pub trait RawDeviceAccess {
    fn list(&mut self, index: u32) -> Option<(u32, RawDeviceInfo)>;
    fn read(&mut self, device_id: u32, lba: u64, buf: &mut [u8]) -> Result<(), u8>;
    fn write(&mut self, device_id: u32, lba: u64, buf: &[u8]) -> Result<(), u8>;
    fn flush(&mut self, device_id: u32) -> Result<(), u8>;
    /// Diagnostic line `index` (enumeration failures etc.).
    fn diag(&mut self, _index: u32) -> Option<(u32, String)> {
        None
    }
}

/// Memory information returned by BDOS function 100
/// ([`FUNC_GET_MEMORY_INFO`], a CPM64 extension).
///
/// The caller passes the address of a parameter block in DE (arg1).
/// On entry the block's first `u32` (`size`) holds the caller's
/// buffer capacity in bytes; it must be at least
/// [`MEMORY_INFO_SIZE`]. On success the BDOS fills the block, sets
/// `size` to the layout size it wrote and `version` to the layout
/// version, and returns A=0, HL=version. If the address is 0 or the
/// capacity is too small, nothing is written except (when capacity
/// is at least 4) the required size in `size`, and the call returns
/// A=0xFF, HL=required size. All fields are little-endian; the
/// layout is fixed by offset, never by Rust struct layout:
///
/// | Offset | Type | Field |
/// |---|---|---|
/// | 0 | u32 | `size` (in: capacity, out: bytes written) |
/// | 4 | u32 | `version` |
/// | 8 | u64 | `total_usable_ram` |
/// | 16 | u64 | `allocator_ram` |
/// | 24 | u64 | `free_ram_estimate` |
/// | 32 | u64 | `kernel_heap_size` |
/// | 40 | u64 | `kernel_heap_free` |
/// | 48 | u64 | `program_base` |
/// | 56 | u64 | `program_entry` |
/// | 64 | u64 | `program_max_image_size` |
/// | 72 | u64 | `program_region_size` |
/// | 80 | u64 | `stack_base` |
/// | 88 | u64 | `stack_size` |
/// | 96 | u64 | `stack_top` |
/// | 104 | u64 | `page_size` |
/// | 112 | u64 | `default_dma` |
/// | 120 | u64 | `flags` |
///
/// Future versions may append fields and bump `version`; version-1
/// offsets will not move. Fields the kernel cannot supply are 0,
/// with the matching `flags` bit clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryInfo {
    /// All usable RAM the UEFI memory map reported, in bytes.
    pub total_usable_ram: u64,
    /// Usable RAM at/above the frame allocator's floor (16 MiB):
    /// the pool the kernel actually allocates frames from.
    pub allocator_ram: u64,
    /// Estimate of allocator RAM not yet handed out. The allocator
    /// is a bump allocator (frames are not reclaimed), so this only
    /// ever decreases until reboot.
    pub free_ram_estimate: u64,
    /// Kernel heap size in bytes.
    pub kernel_heap_size: u64,
    /// Kernel heap bytes currently free.
    pub kernel_heap_free: u64,
    /// Base of the program address space (zero page).
    pub program_base: u64,
    /// Program entry / load address.
    pub program_entry: u64,
    /// Largest flat-binary image the loader accepts, in bytes.
    pub program_max_image_size: u64,
    /// Bytes mapped for the program region (zero page + image).
    pub program_region_size: u64,
    /// Base of the program stack.
    pub stack_base: u64,
    /// Program stack size in bytes.
    pub stack_size: u64,
    /// Initial stack pointer (top of the program stack).
    pub stack_top: u64,
    /// Hardware page size in bytes.
    pub page_size: u64,
    /// Default DMA address for a program.
    pub default_dma: u64,
    /// Validity flags (`MEMINFO_FLAG_*`).
    pub flags: u64,
}

impl MemoryInfo {
    /// The program-layout fields as the kernel maps them, with the
    /// machine-dependent figures zeroed. The kernel overwrites the
    /// machine figures (via [`Bdos::set_memory_info`]) at boot and
    /// refreshes the live ones before each function-100 dispatch.
    pub const fn program_layout() -> Self {
        Self {
            total_usable_ram: 0,
            allocator_ram: 0,
            free_ram_estimate: 0,
            kernel_heap_size: 0,
            kernel_heap_free: 0,
            program_base: PROGRAM_BASE,
            program_entry: PROGRAM_ENTRY,
            program_max_image_size: PROGRAM_MAX_IMAGE_SIZE,
            program_region_size: PROGRAM_REGION_SIZE,
            stack_base: PROGRAM_STACK_BASE,
            stack_size: PROGRAM_STACK_SIZE,
            stack_top: PROGRAM_STACK_BASE + PROGRAM_STACK_SIZE,
            page_size: PAGE_SIZE,
            default_dma: DEFAULT_DMA,
            flags: 0,
        }
    }

    /// Serialize to the version-1 parameter-block layout.
    pub fn to_bytes(&self) -> [u8; MEMORY_INFO_SIZE as usize] {
        let mut b = [0u8; MEMORY_INFO_SIZE as usize];
        b[0..4].copy_from_slice(&MEMORY_INFO_SIZE.to_le_bytes());
        b[4..8].copy_from_slice(&MEMORY_INFO_VERSION.to_le_bytes());
        let fields = [
            self.total_usable_ram,
            self.allocator_ram,
            self.free_ram_estimate,
            self.kernel_heap_size,
            self.kernel_heap_free,
            self.program_base,
            self.program_entry,
            self.program_max_image_size,
            self.program_region_size,
            self.stack_base,
            self.stack_size,
            self.stack_top,
            self.page_size,
            self.default_dma,
            self.flags,
        ];
        for (i, v) in fields.iter().enumerate() {
            let off = 8 + i * 8;
            b[off..off + 8].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
}

/// What backs a drive slot. The BDOS only needs the label for
/// reporting (e.g. the CCP's DRIVES command); all kinds behave the
/// same through the [`cpmfs::Disk`] trait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveKind {
    /// A disk on the ATA (IDE) bus, CP/M filesystem at sector 0.
    Ata,
    /// A CP/M filesystem at a fixed offset/partition on a larger disk.
    Partition,
    /// A RAM disk (volatile; contents lost on reboot).
    Ram,
    /// A USB mass-storage disk.
    Usb,
    /// An internal SATA disk on an AHCI controller.
    Ahci,
    /// An internal NVMe namespace.
    Nvme,
    /// Backing store not described (host tests, legacy single disk).
    Unknown,
}

impl DriveKind {
    /// Stable numeric code for BDOS function 101.
    pub fn code(self) -> u8 {
        match self {
            DriveKind::Unknown => 0,
            DriveKind::Ata => 1,
            DriveKind::Partition => 2,
            DriveKind::Ram => 3,
            DriveKind::Usb => 4,
            DriveKind::Ahci => 5,
            DriveKind::Nvme => 6,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DriveKind::Ata => "ATA disk",
            DriveKind::Partition => "ATA partition",
            DriveKind::Ram => "RAM disk",
            DriveKind::Usb => "USB disk",
            DriveKind::Ahci => "AHCI disk",
            DriveKind::Nvme => "NVMe disk",
            DriveKind::Unknown => "disk",
        }
    }
}

/// One populated slot of the drive table: a mounted filesystem plus
/// its login / read-only state.
pub struct Drive<'a, D: Disk + ?Sized> {
    pub fs: CpmFs<'a, D>,
    pub kind: DriveKind,
    pub label: &'static str,
    logged_in: bool,
    read_only: bool,
}

impl<'a, D: Disk + ?Sized> Drive<'a, D> {
    pub fn new(fs: CpmFs<'a, D>, kind: DriveKind, label: &'static str) -> Self {
        Self { fs, kind, label, logged_in: false, read_only: false }
    }

    pub fn is_logged_in(&self) -> bool {
        self.logged_in
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Log the drive in: (re)mount it so the allocation bitmap is
    /// rebuilt from the directory on the disk. Idempotent.
    pub fn login(&mut self) -> Result<(), FsError> {
        if !self.logged_in {
            self.fs.mount()?;
            self.logged_in = true;
        }
        Ok(())
    }

    /// Log the drive out (BDOS reset-drive semantics): the next
    /// access re-mounts it, and any read-only status is cleared.
    pub fn reset(&mut self) {
        let _ = self.fs.flush();
        self.logged_in = false;
        self.read_only = false;
    }
}

/// Snapshot of one drive slot, for reporting (CCP DRIVES command).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriveInfo {
    pub kind: DriveKind,
    pub label: &'static str,
    pub logged_in: bool,
    pub read_only: bool,
}

/// The BDOS drive table: 26 slots, A: (index 0) through Z: (25).
pub type DriveTable<'a, D> = [Option<Drive<'a, D>>; MAX_DRIVES];

/// An empty drive table (all slots absent).
pub fn empty_drive_table<'a, D: Disk + ?Sized>() -> DriveTable<'a, D> {
    core::array::from_fn(|_| None)
}

/// Result of a BDOS dispatch: A register, HL register, and action.
/// HL is 32 bits wide in this native ABI (the login / read-only
/// vectors need 26 bits); the low 16 bits keep their CP/M 2.2
/// meaning, so existing programs reading a 16-bit HL are unaffected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BdosResult {
    pub a: u8,
    pub hl: u32,
    pub action: BdosAction,
}

impl BdosResult {
    fn ok(a: u8) -> Self {
        Self { a, hl: 0, action: BdosAction::Continue }
    }
    fn ok_hl(a: u8, hl: u32) -> Self {
        Self { a, hl, action: BdosAction::Continue }
    }
    fn warm_boot() -> Self {
        Self { a: 0, hl: 0, action: BdosAction::WarmBoot }
    }
}

/// A parsed 36-byte CP/M File Control Block.
///
/// Layout: [0]=drive (0=current,1=A..), [1..9]=name, [9..12]=ext,
/// [12]=extent, [13]=s1, [14]=s2, [15]=record count,
/// [16..32]=disk map, [32]=current record, [33..36]=random record (24-bit LE).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fcb {
    pub drive: u8,
    pub name: [u8; 8],
    pub ext: [u8; 3],
    pub extent: u8,
    pub s1: u8,
    pub s2: u8,
    pub record_count: u8,
    pub disk_map: [u8; 16],
    pub current_record: u8,
    pub random_record: u32, // 24-bit
}

impl Fcb {
    pub fn from_bytes(b: &[u8; 36]) -> Self {
        let mut name = [0u8; 8];
        let mut ext = [0u8; 3];
        let mut disk_map = [0u8; 16];
        name.copy_from_slice(&b[1..9]);
        ext.copy_from_slice(&b[9..12]);
        disk_map.copy_from_slice(&b[16..32]);
        Self {
            drive: b[0],
            name,
            ext,
            extent: b[12],
            s1: b[13],
            s2: b[14],
            record_count: b[15],
            disk_map,
            current_record: b[32],
            random_record: (b[33] as u32) | ((b[34] as u32) << 8) | ((b[35] as u32) << 16),
        }
    }

    pub fn to_bytes(&self) -> [u8; 36] {
        let mut b = [0u8; 36];
        b[0] = self.drive;
        b[1..9].copy_from_slice(&self.name);
        b[9..12].copy_from_slice(&self.ext);
        b[12] = self.extent;
        b[13] = self.s1;
        b[14] = self.s2;
        b[15] = self.record_count;
        b[16..32].copy_from_slice(&self.disk_map);
        b[32] = self.current_record;
        b[33] = (self.random_record & 0xFF) as u8;
        b[34] = ((self.random_record >> 8) & 0xFF) as u8;
        b[35] = ((self.random_record >> 16) & 0xFF) as u8;
        b
    }

    /// "HELLO.TXT" or "HELLO" (no trailing spaces, no dot if ext blank).
    pub fn filename(&self) -> String {
        let name: String = String::from_utf8_lossy(&self.name).trim_end().into();
        let ext: String = String::from_utf8_lossy(&self.ext).trim_end().into();
        if ext.is_empty() {
            name
        } else {
            alloc::format!("{}.{}", name, ext)
        }
    }

    pub fn set_filename(&mut self, name: &str) -> Result<(), FsError> {
        let (n, e) = parse_name(name)?;
        self.name = n;
        self.ext = e;
        Ok(())
    }

    /// Set the FCB name/ext from a search pattern, allowing `?` wildcards
    /// (e.g. "????????.TXT"). Used for SEARCH; not for file creation.
    pub fn set_pattern(&mut self, pattern: &str) -> Result<(), FsError> {
        let (name_part, ext_part) = match pattern.split_once('.') {
            Some((n, e)) => (n, e),
            None => (pattern, ""),
        };
        if name_part.len() > 8 || ext_part.len() > 3 {
            return Err(FsError::InvalidName);
        }
        for ch in name_part.chars().chain(ext_part.chars()) {
            if !(ch.is_ascii_alphanumeric() || ch == '?' || ch == '_' || ch == '-') {
                return Err(FsError::InvalidName);
            }
        }
        let mut name = [b' '; 8];
        let mut ext = [b' '; 3];
        for (i, b) in name_part.bytes().enumerate() {
            name[i] = b.to_ascii_uppercase();
        }
        for (i, b) in ext_part.bytes().enumerate() {
            ext[i] = b.to_ascii_uppercase();
        }
        self.name = name;
        self.ext = ext;
        Ok(())
    }

    /// True if this FCB's name/ext pattern (with `?` wildcards) matches
    /// the given directory entry.
    pub fn matches(&self, entry: &DirEntry) -> bool {
        for i in 0..8 {
            if self.name[i] != b'?' && self.name[i] != entry.name[i] {
                return false;
            }
        }
        for i in 0..3 {
            if self.ext[i] != b'?' && self.ext[i] != entry.ext[i] {
                return false;
            }
        }
        true
    }
}

/// The BDOS. Generic over the disk type and console type so host tests
/// can use RAM disks and a fake console. All populated drives share
/// the disk type `D` (in the kernel, `dyn Disk + Send`, so ATA and
/// RAM disks sit in the same table).
pub struct Bdos<'a, D: Disk + ?Sized, C: Console + ?Sized> {
    /// The drive table: A: (0) through Z: (25). Empty slots are
    /// absent drives; selecting or accessing one is an error.
    pub drives: DriveTable<'a, D>,
    pub console: &'a mut C,
    /// Base added to every address the BDOS dereferences. 0 in the kernel
    /// (absolute virtual addresses); a test buffer's address in tests.
    pub mem_base: u64,
    pub dma: u64,
    pub current_disk: u8, // 0 = A, ..., 25 = Z
    pub user: u8,
    /// SEARCH FIRST/NEXT state: full match list (one DirEntry per extent),
    /// the drive the search ran on, the index of the next entry to
    /// return, and the start index of the batch currently in the DMA
    /// buffer (4 entries per batch).
    search_results: Vec<DirEntry>,
    search_drive: u8,
    search_pos: usize,
    search_batch_start: usize,
    /// Memory figures served by function 100. Starts as the bare
    /// program layout; the kernel supplies the machine figures.
    memory_info: MemoryInfo,
    /// Raw removable-device access for function 103, supplied by
    /// the kernel (None in host tests without one).
    raw_access: Option<alloc::boxed::Box<dyn RawDeviceAccess + Send>>,
}

/// Base of a program's address space (the "zero page", like CP/M's
/// page 0: the command tail lives at BASE+0x80, the default DMA).
/// The program's code is linked at [`PROGRAM_ENTRY`], after the zero page.
pub const PROGRAM_BASE: u64 = 0x400000;
/// Address the kernel jumps to: the program's entry point (the flat
/// binary is linked here).
pub const PROGRAM_ENTRY: u64 = 0x400100;
/// Default DMA for a program (BASE + 0x80, like CP/M).
pub const DEFAULT_DMA: u64 = PROGRAM_BASE + 0x80;
/// Hardware page size.
pub const PAGE_SIZE: u64 = 4096;
/// Bytes mapped for the program region (zero page + image): 1 MiB
/// (raised from 64 KiB in v0.4.0 so ED and friends have room;
/// RAM is plentiful and function 100 reports the layout).
/// The kernel loader maps exactly this much at [`PROGRAM_BASE`].
pub const PROGRAM_REGION_SIZE: u64 = 1024 * 1024;
/// Largest flat-binary image the loader accepts: the region minus
/// the first page (the entry point sits 0x100 into it, and the
/// loader keeps a page of headroom).
pub const PROGRAM_MAX_IMAGE_SIZE: u64 = PROGRAM_REGION_SIZE - PAGE_SIZE;
/// Base of the program stack (moved up in v0.4.0, clear of the
/// 1 MiB program region at 0x400000..0x500000).
pub const PROGRAM_STACK_BASE: u64 = 0x600000;
/// Program stack size: 64 KiB.
pub const PROGRAM_STACK_SIZE: u64 = 64 * 1024;
/// Program heap (bump allocator in cpm64-sys): top 512 KiB of the
/// program region, mapped zeroed by the loader on every run.
/// Programs must keep their image clear of it (images are far
/// smaller in practice; the loader rejects overlap).
pub const PROGRAM_HEAP_BASE: u64 = PROGRAM_BASE + PROGRAM_REGION_SIZE - 512 * 1024;
pub const PROGRAM_HEAP_SIZE: u64 = 512 * 1024;

impl<'a, D: Disk + ?Sized, C: Console + ?Sized> Bdos<'a, D, C> {
    /// Single-disk constructor (legacy): the filesystem becomes A:.
    pub fn new(fs: CpmFs<'a, D>, console: &'a mut C, mem_base: u64) -> Self {
        let mut drives = empty_drive_table();
        drives[0] = Some(Drive::new(fs, DriveKind::Unknown, "drive A"));
        Self::with_drives(drives, console, mem_base)
    }

    /// Drive-table constructor. The current drive starts at A: (or
    /// the first populated slot if A: is absent) and is logged in.
    pub fn with_drives(drives: DriveTable<'a, D>, console: &'a mut C, mem_base: u64) -> Self {
        let mut bdos = Self {
            drives,
            console,
            mem_base,
            dma: DEFAULT_DMA,
            current_disk: 0,
            user: 0,
            search_results: Vec::new(),
            search_drive: 0,
            search_pos: 0,
            search_batch_start: 0,
            memory_info: MemoryInfo::program_layout(),
            raw_access: None,
        };
        bdos.current_disk = bdos.default_drive();
        let current = bdos.current_disk;
        let _ = bdos.login_drive(current);
        bdos
    }

    /// A: if populated, else the first populated slot, else 0.
    fn default_drive(&self) -> u8 {
        if self.drive_present(0) {
            return 0;
        }
        for i in 0..MAX_DRIVES {
            if self.drives[i].is_some() {
                return i as u8;
            }
        }
        0
    }

    /// Install (or replace) the filesystem in a drive slot. The slot
    /// starts logged out; it logs in on first select/access (or
    /// immediately, if it is the current drive). Returns false for a
    /// drive number outside A:-Z:.
    pub fn mount_drive(
        &mut self,
        drive: u8,
        fs: CpmFs<'a, D>,
        kind: DriveKind,
        label: &'static str,
    ) -> bool {
        if (drive as usize) >= MAX_DRIVES {
            return false;
        }
        self.drives[drive as usize] = Some(Drive::new(fs, kind, label));
        if drive == self.current_disk {
            let _ = self.login_drive(drive);
        }
        true
    }

    pub fn drive_present(&self, drive: u8) -> bool {
        (drive as usize) < MAX_DRIVES && self.drives[drive as usize].is_some()
    }

    /// Bit vector of populated drives (bit 0 = A:, ..., bit 25 = Z:).
    pub fn present_vector(&self) -> u32 {
        let mut v = 0u32;
        for i in 0..MAX_DRIVES {
            if self.drives[i].is_some() {
                v |= 1u32 << i;
            }
        }
        v
    }

    pub fn drive_info(&self, drive: u8) -> Option<DriveInfo> {
        if (drive as usize) >= MAX_DRIVES {
            return None;
        }
        self.drives[drive as usize].as_ref().map(|d| DriveInfo {
            kind: d.kind,
            label: d.label,
            logged_in: d.logged_in,
            read_only: d.read_only,
        })
    }

    /// Log a drive in (mount it). False if absent or unmountable.
    fn login_drive(&mut self, drive: u8) -> bool {
        if (drive as usize) >= MAX_DRIVES {
            return false;
        }
        match self.drives[drive as usize].as_mut() {
            Some(d) => d.login().is_ok(),
            None => false,
        }
    }

    /// Resolve an FCB drive byte to a 0-based drive number:
    /// 0 (and '?', the search-all-users marker) = current drive,
    /// 1 = A:, ..., 26 = Z:. Anything else is invalid.
    fn resolve_drive(&self, fcb_drive: u8) -> Option<u8> {
        match fcb_drive {
            0 | b'?' => Some(self.current_disk),
            1..=26 => Some(fcb_drive - 1),
            _ => None,
        }
    }

    /// The drive an FCB refers to, logged in and ready. None if the
    /// drive byte is invalid, the slot is empty, or login fails.
    fn drive_for_fcb(&mut self, fcb: &Fcb) -> Option<(u8, &mut Drive<'a, D>)> {
        let drive = self.resolve_drive(fcb.drive)?;
        if !self.login_drive(drive) {
            return None;
        }
        let slot = self.drives[drive as usize].as_mut()?;
        Some((drive, slot))
    }

    fn clear_search(&mut self) {
        self.search_results.clear();
        self.search_pos = 0;
        self.search_batch_start = 0;
    }

    // ----- memory helpers -----

    fn ptr(&self, addr: u64) -> *mut u8 {
        (self.mem_base.wrapping_add(addr)) as *mut u8
    }

    fn read_fcb(&self, addr: u64) -> Fcb {
        let mut b = [0u8; 36];
        unsafe {
            let src = self.ptr(addr);
            core::ptr::copy_nonoverlapping(src, b.as_mut_ptr(), 36);
        }
        Fcb::from_bytes(&b)
    }

    fn write_fcb(&self, addr: u64, fcb: &Fcb) {
        let b = fcb.to_bytes();
        unsafe {
            let dst = self.ptr(addr);
            core::ptr::copy_nonoverlapping(b.as_ptr(), dst, 36);
        }
    }

    fn read_dma(&self, buf: &mut [u8; 128]) {
        unsafe {
            core::ptr::copy_nonoverlapping(self.ptr(self.dma), buf.as_mut_ptr(), 128);
        }
    }

    fn write_dma(&self, buf: &[u8; 128]) {
        unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr(), self.ptr(self.dma), 128);
        }
    }

    // ----- console functions -----

    pub fn console_input(&mut self) -> u8 {
        let ch = self.console.read_char();
        // BDOS echoes console input (except control chars are echoed as-is).
        self.console.write_char(ch);
        ch
    }

    /// Blocking read of one key WITHOUT echo (the CCP's TYPE
    /// --More-- prompt and break key). Control bytes (Ctrl-C,
    /// Escape) pass through as themselves.
    pub fn console_input_no_echo(&mut self) -> u8 {
        self.console.read_char()
    }

    pub fn console_output(&mut self, ch: u8) {
        self.console.write_char(ch);
    }

    /// Batched console output (scrolls move pixels once).
    pub fn console_output_bytes(&mut self, bytes: &[u8]) {
        self.console.write_bytes(bytes);
    }

    /// Function 9: print a `$`-terminated string at `addr`.
    pub fn print_string(&mut self, addr: u64) {
        let mut p = self.ptr(addr);
        let mut buf = alloc::vec::Vec::new();
        loop {
            let ch = unsafe { *p };
            if ch == b'$' {
                break;
            }
            buf.push(ch);
            p = unsafe { p.add(1) };
        }
        self.console.write_bytes(&buf);
    }

    /// Function 10: read a console line into the buffer at `addr`.
    /// Buffer layout: [0]=max length, [1]=length read, [2..]=chars.
    /// Handles backspace (echoes backspace-space-backspace) and ends on CR or LF.
    pub fn read_console_buffer(&mut self, addr: u64) {
        let base = self.ptr(addr);
        let max = unsafe { *base };
        let mut len: u8 = 0;
        loop {
            let ch = self.console.read_char();
            match ch {
                b'\r' | b'\n' => {
                    self.console.write_char(b'\r');
                    self.console.write_char(b'\n');
                    break;
                }
                0x08 | 0x7F => {
                    // Backspace: erase one char if any.
                    if len > 0 {
                        len -= 1;
                        self.console.write_char(0x08);
                        self.console.write_char(b' ');
                        self.console.write_char(0x08);
                    }
                }
                0x03 => {
                    // Ctrl-C: abort the line (warm boot in a real CCP; here
                    // just return an empty line and let the caller decide).
                    break;
                }
                _ => {
                    if len < max {
                        unsafe { *base.add(2 + len as usize) = ch };
                        len += 1;
                        self.console.write_char(ch);
                    }
                }
            }
        }
        unsafe { *base.add(1) = len };
    }

    pub fn console_status(&mut self) -> u8 {
        if self.console.char_ready() {
            0xFF
        } else {
            0x00
        }
    }

    /// Function 6: direct console I/O. ch == 0xFF means input (returns
    /// 0 if no char ready); otherwise outputs the char and returns 0.
    /// Input goes through `poll_char`, so it never blocks waiting
    /// for a byte when only a modifier key event is pending.
    pub fn direct_console_io(&mut self, ch: u8) -> u8 {
        if ch == 0xFF {
            self.console.poll_char().unwrap_or(0)
        } else {
            self.console.write_char(ch);
            0
        }
    }

    // ----- disk system -----

    /// Function 13: reset the disk system. Every drive is logged
    /// out and its read-only status cleared; the current drive goes
    /// back to A: (or the first populated slot) and is logged in.
    pub fn reset_disk_system(&mut self) {
        self.user = 0;
        self.dma = DEFAULT_DMA;
        self.clear_search();
        for slot in self.drives.iter_mut() {
            if let Some(d) = slot.as_mut() {
                d.reset();
            }
        }
        self.current_disk = self.default_drive();
        let current = self.current_disk;
        let _ = self.login_drive(current);
    }

    /// Function 14: select (and log in) a drive. 0 = A:, ..., 25 = Z:.
    /// Returns 0 on success, 0xFF if the drive is absent or cannot
    /// be logged in (the current drive is left unchanged then).
    pub fn select_disk(&mut self, disk: u8) -> u8 {
        if !self.login_drive(disk) {
            return 0xFF;
        }
        if disk != self.current_disk {
            self.clear_search();
        }
        self.current_disk = disk;
        0
    }

    pub fn get_current_disk(&self) -> u8 {
        self.current_disk
    }

    /// Function 24: the login vector — bit i set means drive i
    /// (A: = 0) is populated and logged in. 32 bits natively; the
    /// low 16 bits are the classic CP/M 2.2 A:-P: vector.
    pub fn get_login_vector(&self) -> u32 {
        let mut v = 0u32;
        for i in 0..MAX_DRIVES {
            if let Some(d) = self.drives[i].as_ref() {
                if d.logged_in {
                    v |= 1u32 << i;
                }
            }
        }
        v
    }

    pub fn get_alloc_vector(&self) -> u32 {
        0 // no allocation-vector address exposed (native ABI)
    }

    /// Function 29: the read-only vector — bit i set means drive i
    /// is write-protected (function 28).
    pub fn get_readonly_vector(&self) -> u32 {
        let mut v = 0u32;
        for i in 0..MAX_DRIVES {
            if let Some(d) = self.drives[i].as_ref() {
                if d.read_only {
                    v |= 1u32 << i;
                }
            }
        }
        v
    }

    /// Function 28: write-protect the current drive until it is reset.
    pub fn write_protect_current_disk(&mut self) {
        if let Some(d) = self.drives[self.current_disk as usize].as_mut() {
            d.read_only = true;
        }
    }

    pub fn get_disk_params(&self) -> u32 {
        0 // no DPB address exposed (native ABI); see drive_info()
    }

    /// Function 32: E == 0xFF means get, otherwise set. Returns the (new)
    /// user number in A.
    pub fn get_set_user(&mut self, arg: u8) -> u8 {
        if arg == 0xFF {
            self.user
        } else {
            self.user = arg & 0x0F;
            self.user
        }
    }

    pub fn set_dma(&mut self, addr: u64) {
        self.dma = addr;
    }

    /// Function 37: reset the drives named in the 32-bit mask
    /// (bit 0 = A:, ..., bit 25 = Z:). A reset drive is logged out
    /// and its read-only status cleared, so the next select or file
    /// access re-mounts it and re-reads its directory — the way to
    /// pick up a changed disk. A search in progress on a reset
    /// drive is abandoned. The current drive stays selected; it
    /// simply logs in again on next use.
    pub fn reset_drives(&mut self, drives: u32) {
        for i in 0..MAX_DRIVES {
            if drives & (1u32 << i) != 0 {
                if let Some(d) = self.drives[i].as_mut() {
                    d.reset();
                }
                if self.search_drive == i as u8 {
                    self.clear_search();
                }
            }
        }
    }

    // ----- file operations (FCB-based) -----

    /// Fill an FCB's record_count from the directory entry for its extent.
    fn fill_fcb_from_entry(&self, fcb: &mut Fcb, entry: &DirEntry) {
        fcb.record_count = entry.records;
        // Fill the disk map from the entry's block list (2 bytes per block).
        for i in 0..8 {
            let blk = entry.blocks[i];
            fcb.disk_map[i * 2] = (blk & 0xFF) as u8;
            fcb.disk_map[i * 2 + 1] = ((blk >> 8) & 0xFF) as u8;
        }
    }

    /// Function 15: open file on the FCB's drive. Returns 0xFF if
    /// not found (or the drive is absent), else 0. Honors the extent
    /// in the FCB (opens that extent's entry) and stamps the FCB's
    /// drive byte with the resolved drive, so later sequential
    /// operations stay on this drive even if the current drive changes.
    pub fn open_file(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let (drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        let entries = match slot.fs.list_dir() {
            Ok(e) => e,
            Err(_) => return 0xFF,
        };
        // Find the entry for this name with the requested extent.
        let wanted_extent = fcb.extent as u16;
        for entry in &entries {
            if fcb.matches(entry) && entry.extent == wanted_extent {
                self.fill_fcb_from_entry(&mut fcb, entry);
                fcb.drive = drive + 1;
                fcb.current_record = 0;
                self.write_fcb(fcb_addr, &fcb);
                return 0;
            }
        }
        0xFF
    }

    /// Function 16: close file. Flushes the filesystem's
    /// write-back directory/data caches to disk.
    pub fn close_file(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        match self.drive_for_fcb(&fcb) {
            Some((_, slot)) => {
                if slot.fs.flush().is_ok() { 0 } else { 0xFF }
            }
            None => 0xFF,
        }
    }

    /// Build the 32-byte CP/M directory record for a DirEntry.
    fn dir_record(entry: &DirEntry) -> [u8; 32] {
        let mut r = [0u8; 32];
        r[0] = entry.user;
        r[1..9].copy_from_slice(&entry.name);
        r[9..12].copy_from_slice(&entry.ext);
        r[12] = (entry.extent & 0xFF) as u8;
        r[13] = 0;
        r[14] = ((entry.extent >> 8) & 0xFF) as u8;
        r[15] = entry.records;
        for i in 0..8 {
            let blk = entry.blocks[i];
            r[16 + i * 2] = (blk & 0xFF) as u8;
            r[16 + i * 2 + 1] = ((blk >> 8) & 0xFF) as u8;
        }
        r
    }

    /// Write up to 4 directory records from `entries[start..]` into the
    /// DMA buffer. Returns the number written.
    fn write_dir_batch(&self, entries: &[DirEntry], start: usize) -> usize {
        let mut dma = [0u8; 128];
        let mut n = 0;
        for i in 0..4 {
            if start + i >= entries.len() {
                break;
            }
            let rec = Self::dir_record(&entries[start + i]);
            dma[i * 32..(i + 1) * 32].copy_from_slice(&rec);
            n += 1;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(dma.as_ptr(), self.ptr(self.dma), 128);
        }
        n
    }

    /// Function 17: search for first. Returns the DMA slot (0-3) of the
    /// first match, or 0xFF if none. Writes the first batch of up to 4
    /// matching directory entries into the DMA buffer.
    pub fn search_first(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let (drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        let entries = match slot.fs.list_dir() {
            Ok(e) => e,
            Err(_) => return 0xFF,
        };
        let matches: Vec<DirEntry> = entries
            .into_iter()
            .filter(|e| fcb.matches(e))
            .collect();
        if matches.is_empty() {
            self.clear_search();
            self.search_drive = drive;
            return 0xFF;
        }
        self.search_results = matches;
        self.search_drive = drive;
        self.search_batch_start = 0;
        self.write_dir_batch(&self.search_results.clone(), 0);
        self.search_pos = 1; // next entry to return
        0 // first match is at DMA slot 0
    }

    /// Function 18: search for next. Returns the DMA slot (0-3) of the
    /// next match, or 0xFF if there are no more. If the current DMA
    /// batch is exhausted, loads the next batch of 4 first.
    pub fn search_next(&mut self) -> u8 {
        if self.search_pos >= self.search_results.len() {
            return 0xFF;
        }
        if self.search_pos >= self.search_batch_start + 4 {
            // Current DMA batch exhausted: load the next batch.
            self.search_batch_start = self.search_pos;
            self.write_dir_batch(&self.search_results.clone(), self.search_batch_start);
        }
        let slot = (self.search_pos - self.search_batch_start) as u8;
        self.search_pos += 1;
        slot
    }

    /// Function 19: delete file (all extents) on the FCB's drive.
    /// 0xFF if not found, the drive is absent, or it is read-only.
    pub fn delete_file(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        if slot.read_only {
            return 0xFF;
        }
        match slot.fs.delete(&name) {
            Ok(()) => 0,
            Err(_) => 0xFF,
        }
    }

    /// Byte offset of the FCB's current sequential position.
    fn seq_offset(fcb: &Fcb) -> u64 {
        (fcb.extent as u64) * 16384 + (fcb.current_record as u64) * 128
    }

    /// Advance the FCB's sequential position by one record, rolling
    /// over to the next extent at 128 records.
    fn advance_seq(fcb: &mut Fcb) {
        fcb.current_record += 1;
        if fcb.current_record >= 128 {
            fcb.current_record = 0;
            fcb.extent = fcb.extent.wrapping_add(1);
        }
    }

    /// Function 20: read sequential from the FCB's drive. 0 = ok, 1 = EOF.
    pub fn read_seq(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = Self::seq_offset(&fcb);
        let mut buf = [0u8; 128];
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 1,
        };
        match slot.fs.read(&name, offset, &mut buf) {
            Ok(0) => 1, // EOF
            Ok(_) => {
                self.write_dma(&buf);
                Self::advance_seq(&mut fcb);
                self.write_fcb(fcb_addr, &fcb);
                0
            }
            Err(_) => 1,
        }
    }

    /// Function 21: write sequential to the FCB's drive. 0 = ok.
    pub fn write_seq(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = Self::seq_offset(&fcb);
        let mut buf = [0u8; 128];
        self.read_dma(&mut buf);
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        if slot.read_only {
            return 0xFF;
        }
        match slot.fs.write(&name, offset, &buf) {
            Ok(()) => {
                // Update the FCB record count for this extent.
                let recs = (fcb.current_record as u16 + 1).min(128) as u8;
                if recs > fcb.record_count {
                    fcb.record_count = recs;
                }
                Self::advance_seq(&mut fcb);
                self.write_fcb(fcb_addr, &fcb);
                0
            }
            Err(_) => 0xFF,
        }
    }

    /// Function 22: make file on the FCB's drive. 0xFF if it
    /// already exists, the drive is absent, or it is read-only.
    /// Stamps the FCB's drive byte with the resolved drive.
    pub fn make_file(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let (drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        if slot.read_only {
            return 0xFF;
        }
        match slot.fs.create(&name) {
            Ok(()) => {
                fcb.drive = drive + 1;
                fcb.extent = 0;
                fcb.current_record = 0;
                fcb.record_count = 0;
                fcb.random_record = 0;
                self.write_fcb(fcb_addr, &fcb);
                0
            }
            Err(_) => 0xFF,
        }
    }

    /// Function 23: rename file. The new name is in a second FCB-like
    /// 16-byte block at fcb_addr + 16 (drive + name + ext).
    pub fn rename_file(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let old = fcb.filename();
        // Read the new name from fcb_addr + 16.
        let mut raw = [0u8; 16];
        unsafe {
            core::ptr::copy_nonoverlapping(self.ptr(fcb_addr + 16), raw.as_mut_ptr(), 16);
        }
        let mut new_fcb = Fcb {
            drive: raw[0],
            name: [0u8; 8],
            ext: [0u8; 3],
            extent: 0,
            s1: 0,
            s2: 0,
            record_count: 0,
            disk_map: [0u8; 16],
            current_record: 0,
            random_record: 0,
        };
        new_fcb.name.copy_from_slice(&raw[1..9]);
        new_fcb.ext.copy_from_slice(&raw[9..12]);
        let new = new_fcb.filename();
        // Rename stays on one drive: the old FCB's drive. A new-name
        // drive byte naming a different drive is an error.
        let drive = match self.resolve_drive(fcb.drive) {
            Some(d) => d,
            None => return 0xFF,
        };
        if new_fcb.drive != 0 {
            match self.resolve_drive(new_fcb.drive) {
                Some(d) if d == drive => {}
                _ => return 0xFF,
            }
        }
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        if slot.read_only {
            return 0xFF;
        }
        match slot.fs.rename(&old, &new) {
            Ok(()) => 0,
            Err(_) => 0xFF,
        }
    }

    /// Function 33: read random from the FCB's drive. 0 = ok, 1 = EOF.
    pub fn read_random(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = (fcb.random_record as u64) * 128;
        let mut buf = [0u8; 128];
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 1,
        };
        match slot.fs.read(&name, offset, &mut buf) {
            Ok(0) => 1,
            Ok(_) => {
                self.write_dma(&buf);
                0
            }
            Err(_) => 1,
        }
    }

    /// Function 34: write random to the FCB's drive. 0 = ok.
    pub fn write_random(&mut self, fcb_addr: u64) -> u8 {
        let fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let offset = (fcb.random_record as u64) * 128;
        let mut buf = [0u8; 128];
        self.read_dma(&mut buf);
        let (_drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        if slot.read_only {
            return 0xFF;
        }
        match slot.fs.write(&name, offset, &buf) {
            Ok(()) => 0,
            Err(_) => 0xFF,
        }
    }

    /// Function 35: compute file size on the FCB's drive. Sets the
    /// FCB's random record field to the number of 128-byte records
    /// in the file, and stamps the drive byte with the resolved drive.
    pub fn compute_file_size(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        let name = fcb.filename();
        let (drive, slot) = match self.drive_for_fcb(&fcb) {
            Some(x) => x,
            None => return 0xFF,
        };
        match slot.fs.file_size(&name) {
            Ok(size) => {
                let records = ((size + 127) / 128) as u32;
                fcb.drive = drive + 1;
                fcb.random_record = records;
                self.write_fcb(fcb_addr, &fcb);
                0
            }
            Err(_) => 0xFF,
        }
    }

    /// Function 36: set random record from extent + current record.
    pub fn set_random_record(&mut self, fcb_addr: u64) -> u8 {
        let mut fcb = self.read_fcb(fcb_addr);
        fcb.random_record = (fcb.extent as u32) * 128 + (fcb.current_record as u32);
        self.write_fcb(fcb_addr, &fcb);
        0
    }

    /// Supply the memory figures function 100 reports. The kernel
    /// calls this at boot and refreshes the live figures (heap
    /// free, free-RAM estimate) before each dispatch.
    pub fn set_memory_info(&mut self, info: MemoryInfo) {
        self.memory_info = info;
    }

    /// The memory figures function 100 would report right now.
    pub fn memory_info(&self) -> MemoryInfo {
        self.memory_info
    }

    /// Function 100 (CPM64 extension): write the [`MemoryInfo`]
    /// parameter block at `addr`. See [`MemoryInfo`] for the
    /// layout and the size/version handshake. Returns
    /// (A, HL): (0, version) on success, (0xFF, required size)
    /// if `addr` is 0 or the caller's capacity is too small.
    pub fn get_memory_info(&mut self, addr: u64) -> (u8, u32) {
        if addr == 0 {
            return (0xFF, MEMORY_INFO_SIZE);
        }
        let mut cap = [0u8; 4];
        unsafe {
            core::ptr::copy_nonoverlapping(self.ptr(addr), cap.as_mut_ptr(), 4);
        }
        let capacity = u32::from_le_bytes(cap);
        if capacity < MEMORY_INFO_SIZE {
            if capacity >= 4 {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        MEMORY_INFO_SIZE.to_le_bytes().as_ptr(),
                        self.ptr(addr),
                        4,
                    );
                }
            }
            return (0xFF, MEMORY_INFO_SIZE);
        }
        let bytes = self.memory_info.to_bytes();
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                self.ptr(addr),
                MEMORY_INFO_SIZE as usize,
            );
        }
        (0, MEMORY_INFO_VERSION)
    }


    fn read_block_u32(&self, addr: u64, off: u64) -> u32 {
        let mut b = [0u8; 4];
        unsafe {
            core::ptr::copy_nonoverlapping(self.ptr(addr + off), b.as_mut_ptr(), 4);
        }
        u32::from_le_bytes(b)
    }

    fn write_block(&self, addr: u64, bytes: &[u8]) {
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr(addr), bytes.len());
        }
    }

    /// Function 101: drive information (see FUNC_GET_DRIVE_INFO).
    pub fn get_drive_info(&mut self, addr: u64) -> (u8, u32) {
        if addr == 0 {
            return (0xFF, DRIVE_INFO_SIZE);
        }
        let capacity = self.read_block_u32(addr, 0);
        if capacity < DRIVE_INFO_SIZE {
            if capacity >= 4 {
                self.write_block(addr, &DRIVE_INFO_SIZE.to_le_bytes());
            }
            return (0xFF, DRIVE_INFO_SIZE);
        }
        let drive_byte = unsafe { *self.ptr(addr + 8) };
        let drive = if drive_byte == 0xFF {
            self.current_disk
        } else {
            drive_byte
        };
        if !self.drive_present(drive) {
            return (0xFE, DRIVE_INFO_VERSION);
        }
        let _ = self.login_drive(drive);
        let slot = self.drives[drive as usize].as_mut().unwrap();
        let block_size = cpmfs::BLOCK_SIZE as u64;
        let capacity_bytes = slot.fs.usable_blocks() * block_size;
        let free_bytes = slot.fs.free_blocks() * block_size;
        let dir_used = slot.fs.list_dir().map(|e| e.len() as u32).unwrap_or(0);
        let mut b = [0u8; DRIVE_INFO_SIZE as usize];
        b[0..4].copy_from_slice(&DRIVE_INFO_SIZE.to_le_bytes());
        b[4..8].copy_from_slice(&DRIVE_INFO_VERSION.to_le_bytes());
        b[8] = drive;
        b[9] = slot.kind.code();
        b[10] = slot.is_logged_in() as u8;
        b[11] = slot.is_read_only() as u8;
        b[12..16].copy_from_slice(&(block_size as u32).to_le_bytes());
        b[16..24].copy_from_slice(&capacity_bytes.to_le_bytes());
        b[24..32].copy_from_slice(&free_bytes.to_le_bytes());
        b[32..40].copy_from_slice(&(capacity_bytes - free_bytes).to_le_bytes());
        b[40..44].copy_from_slice(&(slot.fs.dir_entries() as u32).to_le_bytes());
        b[44..48].copy_from_slice(&dir_used.to_le_bytes());
        b[48..52].copy_from_slice(&(self.user as u32).to_le_bytes());
        self.write_block(addr, &b);
        (0, DRIVE_INFO_VERSION)
    }

    /// Function 102: console colours (see FUNC_CONSOLE_COLORS).
    pub fn console_colors(&mut self, addr: u64) -> (u8, u32) {
        if addr == 0 {
            return (0xFF, CONSOLE_COLORS_SIZE);
        }
        let capacity = self.read_block_u32(addr, 0);
        if capacity < CONSOLE_COLORS_SIZE {
            if capacity >= 4 {
                self.write_block(addr, &CONSOLE_COLORS_SIZE.to_le_bytes());
            }
            return (0xFF, CONSOLE_COLORS_SIZE);
        }
        let op = unsafe { *self.ptr(addr + 8) };
        let mut ok = true;
        match op {
            CONSOLE_OP_GET => {}
            CONSOLE_OP_SET => {
                let fg = self.read_block_u32(addr, 12) & 0xFF_FFFF;
                let bg = self.read_block_u32(addr, 16) & 0xFF_FFFF;
                ok = self.console.set_console_colors(fg, bg);
            }
            CONSOLE_OP_RESET => {
                ok = self.console.set_console_colors(0xFFFFFF, 0x000000);
                ok = (self.console.font_scale() == 1 || self.console.set_font_scale(1)) && ok;
                ok = (self.console.cursor_style() == 0 || self.console.set_cursor_style(0)) && ok;
            }
            CONSOLE_OP_SET_FONT => {
                let scale = self.read_block_u32(addr, 20);
                ok = (1..=4).contains(&scale) && self.console.set_font_scale(scale);
            }
            CONSOLE_OP_SET_CURSOR => {
                let code = self.read_block_u32(addr, 24);
                ok = code <= 2 && self.console.set_cursor_style(code);
            }
            CONSOLE_OP_CLEAR => {
                self.console.clear_screen();
            }
            _ => return (0xFD, CONSOLE_COLORS_VERSION),
        }
        let (fg, bg) = self.console.console_colors();
        let mut b = [0u8; CONSOLE_COLORS_SIZE as usize];
        b[0..4].copy_from_slice(&CONSOLE_COLORS_SIZE.to_le_bytes());
        b[4..8].copy_from_slice(&CONSOLE_COLORS_VERSION.to_le_bytes());
        b[8] = op;
        b[12..16].copy_from_slice(&fg.to_le_bytes());
        b[16..20].copy_from_slice(&bg.to_le_bytes());
        b[20..24].copy_from_slice(&self.console.font_scale().to_le_bytes());
        b[24..28].copy_from_slice(&self.console.cursor_style().to_le_bytes());
        self.write_block(addr, &b);
        if ok {
            (0, CONSOLE_COLORS_VERSION)
        } else {
            (0xFE, CONSOLE_COLORS_VERSION)
        }
    }


    /// Supply raw removable-device access for function 103
    /// (kernel only; see [`RawDeviceAccess`]).
    pub fn set_raw_device_access(
        &mut self,
        access: alloc::boxed::Box<dyn RawDeviceAccess + Send>,
    ) {
        self.raw_access = Some(access);
    }

    /// Function 103: raw removable-device sectors (see
    /// FUNC_RAW_DEVICE for the parameter-block layout).
    pub fn raw_device(&mut self, addr: u64) -> (u8, u32) {
        if addr == 0 {
            return (0xFF, RAW_DEVICE_SIZE);
        }
        let capacity = self.read_block_u32(addr, 0);
        if capacity < RAW_DEVICE_SIZE {
            if capacity >= 4 {
                self.write_block(addr, &RAW_DEVICE_SIZE.to_le_bytes());
            }
            return (0xFF, RAW_DEVICE_SIZE);
        }
        let op = unsafe { *self.ptr(addr + 8) };
        let index = self.read_block_u32(addr, 12);
        let device_id = self.read_block_u32(addr, 16);
        let count = self.read_block_u32(addr, 20);
        let mut lba_b = [0u8; 8];
        let mut buf_b = [0u8; 8];
        unsafe {
            core::ptr::copy_nonoverlapping(self.ptr(addr + 24), lba_b.as_mut_ptr(), 8);
            core::ptr::copy_nonoverlapping(self.ptr(addr + 32), buf_b.as_mut_ptr(), 8);
        }
        let lba = u64::from_le_bytes(lba_b);
        let buffer = u64::from_le_bytes(buf_b);
        let buffer_ptr = self.mem_base.wrapping_add(buffer) as *mut u8;
        let Some(access) = self.raw_access.as_mut() else {
            return (0xFA, RAW_DEVICE_VERSION);
        };
        match op {
            RAW_OP_LIST => match access.list(index) {
                Some((total, info)) => {
                    let mut b = [0u8; RAW_DEVICE_SIZE as usize];
                    b[0..4].copy_from_slice(&RAW_DEVICE_SIZE.to_le_bytes());
                    b[4..8].copy_from_slice(&RAW_DEVICE_VERSION.to_le_bytes());
                    b[8] = op;
                    b[12..16].copy_from_slice(&index.to_le_bytes());
                    b[16..20].copy_from_slice(&info.device_id.to_le_bytes());
                    b[20..24].copy_from_slice(&total.to_le_bytes());
                    b[40..48].copy_from_slice(&info.sectors.to_le_bytes());
                    b[48..52].copy_from_slice(&info.flags.to_le_bytes());
                    b[52..56].copy_from_slice(&info.block_size.to_le_bytes());
                    let label = info.label.as_bytes();
                    let n = label.len().min(63);
                    b[56..56 + n].copy_from_slice(&label[..n]);
                    self.write_block(addr, &b);
                    (0, RAW_DEVICE_VERSION)
                }
                None => (0xFE, RAW_DEVICE_VERSION),
            },
            RAW_OP_READ | RAW_OP_WRITE => {
                if count == 0 || count > RAW_MAX_SECTORS {
                    return (0xFB, RAW_DEVICE_VERSION);
                }
                let bytes = (count as u64) * 512;
                // Buffer must lie inside the program region (kernel:
                // absolute addresses; host tests: offsets). This
                // keeps a program from raw-reading over kernel
                // memory through function 103.
                let in_range = if self.mem_base == 0 {
                    // Program region (image + heap) or program stack.
                    let in_region = buffer >= PROGRAM_BASE
                        && buffer.checked_add(bytes).map(|end| {
                            end <= PROGRAM_BASE + PROGRAM_REGION_SIZE
                        }) == Some(true);
                    let in_stack = buffer >= PROGRAM_STACK_BASE
                        && buffer.checked_add(bytes).map(|end| {
                            end <= PROGRAM_STACK_BASE + PROGRAM_STACK_SIZE
                        }) == Some(true);
                    in_region || in_stack
                } else {
                    buffer.checked_add(bytes).map(|end| end <= PROGRAM_REGION_SIZE)
                        == Some(true)
                };
                if !in_range {
                    return (0xFB, RAW_DEVICE_VERSION);
                }
                let slice = unsafe {
                    core::slice::from_raw_parts_mut(buffer_ptr, bytes as usize)
                };
                let result = if op == RAW_OP_READ {
                    access.read(device_id, lba, slice)
                } else {
                    access.write(device_id, lba, slice)
                };
                match result {
                    Ok(()) => (0, RAW_DEVICE_VERSION),
                    Err(code) => (code, RAW_DEVICE_VERSION),
                }
            }
            RAW_OP_DIAG => match access.diag(index) {
                Some((total, line)) => {
                    let mut b = [0u8; RAW_DEVICE_SIZE as usize];
                    b[0..4].copy_from_slice(&RAW_DEVICE_SIZE.to_le_bytes());
                    b[4..8].copy_from_slice(&RAW_DEVICE_VERSION.to_le_bytes());
                    b[8] = op;
                    b[12..16].copy_from_slice(&index.to_le_bytes());
                    b[20..24].copy_from_slice(&total.to_le_bytes());
                    let bytes = line.as_bytes();
                    let n = bytes.len().min(63);
                    b[56..56 + n].copy_from_slice(&bytes[..n]);
                    self.write_block(addr, &b);
                    (0, RAW_DEVICE_VERSION)
                }
                None => (0xFE, RAW_DEVICE_VERSION),
            },
            RAW_OP_FLUSH => match access.flush(device_id) {
                Ok(()) => (0, RAW_DEVICE_VERSION),
                Err(code) => (code, RAW_DEVICE_VERSION),
            },
            _ => (0xFD, RAW_DEVICE_VERSION),
        }
    }

    // ----- dispatch -----

    /// Dispatch a BDOS call. `func` is the CP/M function number (C
    /// register in 8080 terms), `arg` is DE (the main argument).
    pub fn dispatch(&mut self, func: u8, arg: u64) -> BdosResult {
        match func {
            0 => {
                for slot in self.drives.iter_mut().flatten() {
                    let _ = slot.fs.flush();
                }
                BdosResult::warm_boot()
            }
            1 => BdosResult::ok(self.console_input()),
            2 => {
                self.console_output(arg as u8);
                BdosResult::ok(0)
            }
            3 => BdosResult::ok(0x1A), // reader: EOF
            4 => BdosResult::ok(0),    // punch: ignore
            5 => {
                self.console.list_out(arg as u8);
                BdosResult::ok(0)
            }
            6 => BdosResult::ok(self.direct_console_io(arg as u8)),
            7 => BdosResult::ok(0), // I/O byte
            8 => BdosResult::ok(0), // set I/O byte: ignore
            9 => {
                self.print_string(arg);
                BdosResult::ok(0)
            }
            10 => {
                self.read_console_buffer(arg);
                BdosResult::ok(0)
            }
            11 => BdosResult::ok(self.console_status()),
            12 => BdosResult::ok_hl(0, 0x0022), // CP/M 2.2
            13 => {
                self.reset_disk_system();
                BdosResult::ok(0)
            }
            14 => BdosResult::ok(self.select_disk(arg as u8)),
            15 => BdosResult::ok(self.open_file(arg)),
            16 => BdosResult::ok(self.close_file(arg)),
            17 => BdosResult::ok(self.search_first(arg)),
            18 => BdosResult::ok(self.search_next()),
            19 => BdosResult::ok(self.delete_file(arg)),
            20 => BdosResult::ok(self.read_seq(arg)),
            21 => BdosResult::ok(self.write_seq(arg)),
            22 => BdosResult::ok(self.make_file(arg)),
            23 => BdosResult::ok(self.rename_file(arg)),
            24 => BdosResult::ok_hl(0, self.get_login_vector()),
            25 => BdosResult::ok(self.get_current_disk()),
            26 => {
                self.set_dma(arg);
                BdosResult::ok(0)
            }
            27 => BdosResult::ok_hl(0, self.get_alloc_vector()),
            28 => {
                self.write_protect_current_disk();
                BdosResult::ok(0)
            }
            29 => BdosResult::ok_hl(0, self.get_readonly_vector()),
            30 => BdosResult::ok(0), // set file attributes: no-op
            31 => BdosResult::ok_hl(0, self.get_disk_params()),
            32 => BdosResult::ok(self.get_set_user(arg as u8)),
            33 => BdosResult::ok(self.read_random(arg)),
            34 => BdosResult::ok(self.write_random(arg)),
            35 => BdosResult::ok(self.compute_file_size(arg)),
            36 => BdosResult::ok(self.set_random_record(arg)),
            37 => {
                self.reset_drives(arg as u32);
                BdosResult::ok(0)
            }
            FUNC_GET_MEMORY_INFO => {
                let (a, hl) = self.get_memory_info(arg);
                BdosResult::ok_hl(a, hl)
            }
            FUNC_GET_DRIVE_INFO => {
                let (a, hl) = self.get_drive_info(arg);
                BdosResult::ok_hl(a, hl)
            }
            FUNC_CONSOLE_COLORS => {
                let (a, hl) = self.console_colors(arg);
                BdosResult::ok_hl(a, hl)
            }
            FUNC_RAW_DEVICE => {
                let (a, hl) = self.raw_device(arg);
                BdosResult::ok_hl(a, hl)
            }
            _ => BdosResult::ok(0), // functions 38/40 unimplemented
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;
    use cpmfs::{CpmFs, RamDisk, DISK_SIZE};

    pub struct TestConsole {
        pub input: VecDeque<u8>,
        pub output: Vec<u8>,
        pub list: Vec<u8>,
    }

    impl TestConsole {
        pub fn new() -> Self {
            Self { input: VecDeque::new(), output: Vec::new(), list: Vec::new() }
        }
        pub fn feed(&mut self, s: &str) {
            for b in s.bytes() {
                self.input.push_back(b);
            }
        }
    }

    impl Console for TestConsole {
        fn read_char(&mut self) -> u8 {
            self.input.pop_front().unwrap_or(0)
        }
        fn write_char(&mut self, ch: u8) {
            self.output.push(ch);
        }
        fn char_ready(&mut self) -> bool {
            !self.input.is_empty()
        }
        fn list_out(&mut self, ch: u8) {
            self.list.push(ch);
        }
    }

    fn make_bdos() -> (RamDisk, TestConsole, [u8; 65536]) {
        let disk = RamDisk::new(DISK_SIZE as usize);
        let console = TestConsole::new();
        let mem = [0u8; 65536];
        (disk, console, mem)
    }

    fn setup(disk: &mut RamDisk) -> CpmFs<'_, RamDisk> {
        let mut fs = CpmFs::new(disk);
        fs.format().unwrap();
        fs.mount().unwrap();
        fs
    }

    /// Write a 36-byte FCB into mem at addr for `name` (e.g. "TEST.TXT").
    fn write_fcb_at(mem: &mut [u8; 65536], addr: usize, name: &str) {
        let mut fcb = Fcb {
            drive: 0,
            name: [b' '; 8],
            ext: [b' '; 3],
            extent: 0,
            s1: 0,
            s2: 0,
            record_count: 0,
            disk_map: [0; 16],
            current_record: 0,
            random_record: 0,
        };
        fcb.set_filename(name).unwrap();
        let b = fcb.to_bytes();
        mem[addr..addr + 36].copy_from_slice(&b);
    }

    /// Write a 36-byte FCB with a wildcard pattern into mem at addr.
    fn write_pattern_at(mem: &mut [u8; 65536], addr: usize, pattern: &str) {
        let mut fcb = Fcb {
            drive: 0,
            name: [b' '; 8],
            ext: [b' '; 3],
            extent: 0,
            s1: 0,
            s2: 0,
            record_count: 0,
            disk_map: [0; 16],
            current_record: 0,
            random_record: 0,
        };
        fcb.set_pattern(pattern).unwrap();
        let b = fcb.to_bytes();
        mem[addr..addr + 36].copy_from_slice(&b);
    }

    fn fcb_name(mem: &[u8; 65536], addr: usize) -> String {
        let mut b = [0u8; 36];
        b.copy_from_slice(&mem[addr..addr + 36]);
        Fcb::from_bytes(&b).filename()
    }

    #[test]
    fn version_is_cpm_22() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        let r = bdos.dispatch(12, 0);
        assert_eq!(r.a, 0);
        assert_eq!(r.hl, 0x0022);
        let _ = &mut mem;
    }

    #[test]
    fn memory_info_layout_is_fixed_offsets() {
        let info = MemoryInfo {
            total_usable_ram: 0x1_0000_0000,
            allocator_ram: 0xF000_0000,
            free_ram_estimate: 0xE000_0000,
            kernel_heap_size: 32 * 1024 * 1024,
            kernel_heap_free: 20 * 1024 * 1024,
            flags: MEMINFO_FLAG_HEAP_FREE_VALID | MEMINFO_FLAG_FREE_RAM_VALID,
            ..MemoryInfo::program_layout()
        };
        let b = info.to_bytes();
        let u32_at = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
        assert_eq!(u32_at(0), MEMORY_INFO_SIZE);
        assert_eq!(u32_at(4), MEMORY_INFO_VERSION);
        assert_eq!(u64_at(8), 0x1_0000_0000);
        assert_eq!(u64_at(16), 0xF000_0000);
        assert_eq!(u64_at(24), 0xE000_0000);
        assert_eq!(u64_at(32), 32 * 1024 * 1024);
        assert_eq!(u64_at(40), 20 * 1024 * 1024);
        assert_eq!(u64_at(48), 0x400000);
        assert_eq!(u64_at(56), 0x400100);
        assert_eq!(u64_at(64), PROGRAM_MAX_IMAGE_SIZE);
        assert_eq!(u64_at(72), 1024 * 1024);
        assert_eq!(u64_at(80), 0x600000);
        assert_eq!(u64_at(88), 64 * 1024);
        assert_eq!(u64_at(96), 0x610000);
        assert_eq!(u64_at(104), 4096);
        assert_eq!(u64_at(112), 0x400080);
        assert_eq!(u64_at(120), 0b11);
    }

    #[test]
    fn memory_info_dispatch_writes_block() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        let mut info = MemoryInfo::program_layout();
        info.total_usable_ram = 8 * 1024 * 1024 * 1024;
        info.kernel_heap_size = 32 * 1024 * 1024;
        bdos.set_memory_info(info);
        // Caller buffer at offset 0x1000, capacity in first u32.
        mem[0x1000..0x1004].copy_from_slice(&MEMORY_INFO_SIZE.to_le_bytes());
        let r = bdos.dispatch(FUNC_GET_MEMORY_INFO, 0x1000);
        assert_eq!(r.a, 0);
        assert_eq!(r.hl, MEMORY_INFO_VERSION);
        let u64_at =
            |o: usize| u64::from_le_bytes(mem[0x1000 + o..0x1000 + o + 8].try_into().unwrap());
        assert_eq!(u64_at(8), 8 * 1024 * 1024 * 1024);
        assert_eq!(u64_at(32), 32 * 1024 * 1024);
        assert_eq!(u64_at(56), PROGRAM_ENTRY);
        let _ = &mut mem;
    }

    #[test]
    fn memory_info_rejects_small_or_null_buffer() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        // Null address.
        let r = bdos.dispatch(FUNC_GET_MEMORY_INFO, 0);
        assert_eq!(r.a, 0xFF);
        assert_eq!(r.hl, MEMORY_INFO_SIZE);
        // Capacity too small: required size is written back.
        mem[0x1000..0x1004].copy_from_slice(&64u32.to_le_bytes());
        let r = bdos.dispatch(FUNC_GET_MEMORY_INFO, 0x1000);
        assert_eq!(r.a, 0xFF);
        assert_eq!(r.hl, MEMORY_INFO_SIZE);
        assert_eq!(
            u32::from_le_bytes(mem[0x1000..0x1004].try_into().unwrap()),
            MEMORY_INFO_SIZE
        );
        let _ = &mut mem;
    }

    #[test]
    fn print_string_stops_at_dollar() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        mem[0x200..0x200 + 13].copy_from_slice(b"Hello, CP/M!$");
        let mut bdos = Bdos::new(fs, &mut console, base);
        bdos.dispatch(9, 0x200);
        assert_eq!(bdos.console.output, b"Hello, CP/M!");
    }

    #[test]
    fn console_input_echoes() {
        let (mut disk, mut console, mem) = make_bdos();
        console.feed("X");
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        let r = bdos.dispatch(1, 0);
        assert_eq!(r.a, b'X');
        assert_eq!(bdos.console.output, b"X");
    }

    #[test]
    fn console_status_reflects_input() {
        let (mut disk, mut console, mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        assert_eq!(bdos.dispatch(11, 0).a, 0x00);
        bdos.console.feed("a");
        assert_eq!(bdos.dispatch(11, 0).a, 0xFF);
    }

    #[test]
    fn direct_console_io() {
        let (mut disk, mut console, mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        assert_eq!(bdos.dispatch(6, 0xFF).a, 0); // no input ready
        bdos.console.feed("Z");
        assert_eq!(bdos.dispatch(6, 0xFF).a, b'Z');
        bdos.dispatch(6, b'Q' as u64);
        assert_eq!(bdos.console.output, b"Q");
    }

    #[test]
    fn direct_console_io_passes_ctrl_c_and_no_echo_read() {
        let (mut disk, mut console, mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        // Ctrl-C polls through as 0x03 (TYPE break key), no echo.
        bdos.console.input.push_back(0x03);
        assert_eq!(bdos.direct_console_io(0xFF), 0x03);
        assert!(bdos.console.output.is_empty());
        // Blocking no-echo read likewise returns the byte only.
        bdos.console.input.push_back(0x1B);
        assert_eq!(bdos.console_input_no_echo(), 0x1B);
        assert!(bdos.console.output.is_empty());
    }

    #[test]
    fn read_console_buffer_line() {
        let (mut disk, mut console, mut mem) = make_bdos();
        console.feed("DIR\r");
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        mem[0x300] = 32; // max length
        let mut bdos = Bdos::new(fs, &mut console, base);
        bdos.dispatch(10, 0x300);
        assert_eq!(mem[0x301], 3); // length
        assert_eq!(&mem[0x302..0x305], b"DIR");
    }

    #[test]
    fn make_write_read_file() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        bdos.set_dma(0x400);
        // Make TEST.TXT
        write_fcb_at(&mut mem, 0x100, "TEST.TXT");
        assert_eq!(bdos.dispatch(22, 0x100).a, 0);
        // Write two records: first all 'A', second all 'B'.
        for (i, fill) in [b'A', b'B'].iter().enumerate() {
            for j in 0..128 {
                mem[0x400 + j] = *fill;
            }
            assert_eq!(bdos.dispatch(21, 0x100).a, 0, "write record {}", i);
        }
        assert_eq!(bdos.dispatch(16, 0x100).a, 0); // close
        // Reopen and read back.
        write_fcb_at(&mut mem, 0x100, "TEST.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0);
        assert_eq!(bdos.dispatch(20, 0x100).a, 0);
        assert!(mem[0x400..0x480].iter().all(|&b| b == b'A'));
        assert_eq!(bdos.dispatch(20, 0x100).a, 0);
        assert!(mem[0x400..0x480].iter().all(|&b| b == b'B'));
        assert_eq!(bdos.dispatch(20, 0x100).a, 1); // EOF
    }

    #[test]
    fn search_first_and_next() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        for name in ["A.TXT", "B.TXT", "C.COM"] {
            write_fcb_at(&mut mem, 0x100, name);
            assert_eq!(bdos.dispatch(22, 0x100).a, 0, "make {}", name);
        }
        // Search *.TXT
        write_pattern_at(&mut mem, 0x100, "????????.TXT");
        bdos.set_dma(0x400);
        assert_eq!(bdos.dispatch(17, 0x100).a, 0);
        // First DMA entry should be A.TXT (slot 0).
        assert_eq!(&mem[0x401..0x409], b"A       ");
        assert_eq!(&mem[0x409..0x40C], b"TXT");
        // Search next returns the next slot in the same batch (B.TXT, slot 1).
        assert_eq!(bdos.dispatch(18, 0).a, 1);
        assert_eq!(&mem[0x421..0x429], b"B       ");
        // Then no more.
        assert_eq!(bdos.dispatch(18, 0).a, 0xFF);
        // Search for *.COM finds C.COM.
        write_pattern_at(&mut mem, 0x100, "????????.COM");
        assert_eq!(bdos.dispatch(17, 0x100).a, 0);
        assert_eq!(&mem[0x401..0x409], b"C       ");
        // Search for a missing pattern.
        write_fcb_at(&mut mem, 0x100, "ZZZ.TXT");
        assert_eq!(bdos.dispatch(17, 0x100).a, 0xFF);
    }

    #[test]
    fn delete_and_rename() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        write_fcb_at(&mut mem, 0x100, "OLD.TXT");
        assert_eq!(bdos.dispatch(22, 0x100).a, 0);
        // Rename OLD.TXT -> NEW.TXT (new name at FCB+16).
        write_fcb_at(&mut mem, 0x100, "OLD.TXT");
        write_fcb_at(&mut mem, 0x110, "NEW.TXT");
        assert_eq!(bdos.dispatch(23, 0x100).a, 0);
        assert_eq!(fcb_name(&mem, 0x100), "OLD.TXT"); // fcb itself unchanged
        // OLD.TXT no longer opens; NEW.TXT does.
        write_fcb_at(&mut mem, 0x100, "OLD.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0xFF);
        write_fcb_at(&mut mem, 0x100, "NEW.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0);
        // Delete it.
        assert_eq!(bdos.dispatch(19, 0x100).a, 0);
        assert_eq!(bdos.dispatch(15, 0x100).a, 0xFF);
        // Delete again -> not found.
        assert_eq!(bdos.dispatch(19, 0x100).a, 0xFF);
    }

    #[test]
    fn random_access_and_file_size() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        bdos.set_dma(0x400);
        write_fcb_at(&mut mem, 0x100, "RAND.BIN");
        assert_eq!(bdos.dispatch(22, 0x100).a, 0);
        // Write record 5 (random) filled with 0x55.
        for j in 0..128 {
            mem[0x400 + j] = 0x55;
        }
        // Set random record = 5 via set_random_record after positioning.
        // Easiest: write the random record field directly in the FCB.
        let mut fcb_bytes = [0u8; 36];
        fcb_bytes.copy_from_slice(&mem[0x100..0x124]);
        let mut fcb = Fcb::from_bytes(&fcb_bytes);
        fcb.random_record = 5;
        let b = fcb.to_bytes();
        mem[0x100..0x124].copy_from_slice(&b);
        assert_eq!(bdos.dispatch(34, 0x100).a, 0); // write random
        // File size should be 6 records (hole records 0-4 + record 5).
        assert_eq!(bdos.dispatch(35, 0x100).a, 0);
        let fcb_bytes2 = {
            let mut x = [0u8; 36];
            x.copy_from_slice(&mem[0x100..0x124]);
            x
        };
        let fcb2 = Fcb::from_bytes(&fcb_bytes2);
        assert_eq!(fcb2.random_record, 6);
        // Read record 5 back.
        let mut fcb3 = fcb2.clone();
        fcb3.random_record = 5;
        let b3 = fcb3.to_bytes();
        mem[0x100..0x124].copy_from_slice(&b3);
        for j in 0..128 {
            mem[0x400 + j] = 0;
        }
        assert_eq!(bdos.dispatch(33, 0x100).a, 0);
        assert!(mem[0x400..0x480].iter().all(|&b| b == 0x55));
        // Read record 0 (hole) -> zeros.
        let mut fcb4 = fcb3.clone();
        fcb4.random_record = 0;
        let b4 = fcb4.to_bytes();
        mem[0x100..0x124].copy_from_slice(&b4);
        assert_eq!(bdos.dispatch(33, 0x100).a, 0);
        assert!(mem[0x400..0x480].iter().all(|&b| b == 0));
        // Read past EOF -> 1.
        let mut fcb5 = fcb4.clone();
        fcb5.random_record = 100;
        let b5 = fcb5.to_bytes();
        mem[0x100..0x124].copy_from_slice(&b5);
        assert_eq!(bdos.dispatch(33, 0x100).a, 1);
        // set_random_record: extent 1, current record 3 -> random 131.
        let mut fcb6 = fcb5.clone();
        fcb6.extent = 1;
        fcb6.current_record = 3;
        let b6 = fcb6.to_bytes();
        mem[0x100..0x124].copy_from_slice(&b6);
        assert_eq!(bdos.dispatch(36, 0x100).a, 0);
        let fcb7 = {
            let mut x = [0u8; 36];
            x.copy_from_slice(&mem[0x100..0x124]);
            Fcb::from_bytes(&x)
        };
        assert_eq!(fcb7.random_record, 131);
    }

    #[test]
    fn disk_and_user_numbers() {
        let (mut disk, mut console, mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        assert_eq!(bdos.dispatch(25, 0).a, 0); // current disk A
        // Single-disk BDOS: B: is absent, select fails, current stays A.
        assert_eq!(bdos.dispatch(14, 1).a, 0xFF);
        assert_eq!(bdos.dispatch(25, 0).a, 0);
        // Z: is a valid letter but also absent here.
        assert_eq!(bdos.dispatch(14, 25).a, 0xFF);
        assert_eq!(bdos.dispatch(25, 0).a, 0);
        bdos.dispatch(13, 0); // reset disk system -> A logged in
        assert_eq!(bdos.dispatch(25, 0).a, 0);
        assert_eq!(bdos.dispatch(32, 0xFF).a, 0); // get user
        assert_eq!(bdos.dispatch(32, 3).a, 3); // set user 3
        assert_eq!(bdos.dispatch(32, 0xFF).a, 3);
        assert_eq!(bdos.dispatch(24, 0).hl, 0x0001); // login vector: A only
        assert_eq!(bdos.present_vector(), 0x0001);
    }

    /// Write an FCB for `name` on drive `drive` (0 = A) into mem.
    fn write_fcb_drive_at(mem: &mut [u8; 65536], addr: usize, drive: u8, name: &str) {
        write_fcb_at(mem, addr, name);
        mem[addr] = drive + 1; // FCB drive byte: 1 = A
    }

    fn write_pattern_drive_at(mem: &mut [u8; 65536], addr: usize, drive: u8, pattern: &str) {
        write_pattern_at(mem, addr, pattern);
        mem[addr] = drive + 1;
    }

    /// Create `name` on `drive` with one record filled with `fill`.
    fn make_file_on(
        bdos: &mut Bdos<'_, RamDisk, TestConsole>,
        mem: &mut [u8; 65536],
        drive: u8,
        name: &str,
        fill: u8,
    ) {
        write_fcb_drive_at(mem, 0x100, drive, name);
        assert_eq!(bdos.dispatch(22, 0x100).a, 0, "make {} on drive {}", name, drive);
        for j in 0..128 {
            mem[0x400 + j] = fill;
        }
        assert_eq!(bdos.dispatch(21, 0x100).a, 0, "write {} on drive {}", name, drive);
        assert_eq!(bdos.dispatch(16, 0x100).a, 0);
    }

    #[test]
    fn drive_table_routes_files_per_drive() {
        let mut disk_a = RamDisk::new(DISK_SIZE as usize);
        let mut disk_b = RamDisk::new(DISK_SIZE as usize);
        let fs_a = setup(&mut disk_a);
        let fs_b = setup(&mut disk_b);
        let mut console = TestConsole::new();
        let mut mem = [0u8; 65536];
        let base = mem.as_ptr() as u64;
        let mut drives = empty_drive_table();
        drives[0] = Some(Drive::new(fs_a, DriveKind::Ram, "A RAM"));
        drives[1] = Some(Drive::new(fs_b, DriveKind::Ram, "B RAM"));
        let mut bdos = Bdos::with_drives(drives, &mut console, base);
        bdos.set_dma(0x400);

        // A is current and logged in; B is present but not yet logged in.
        assert_eq!(bdos.get_current_disk(), 0);
        assert_eq!(bdos.get_login_vector(), 0b01);
        assert_eq!(bdos.present_vector(), 0b11);

        // Same filename, different contents per drive.
        make_file_on(&mut bdos, &mut mem, 0, "SAME.TXT", b'A');
        make_file_on(&mut bdos, &mut mem, 1, "SAME.TXT", b'B');
        // Writing B via its FCB drive byte logged B in.
        assert_eq!(bdos.get_login_vector(), 0b11);

        // Read each drive's copy back through its FCB drive byte,
        // while A stays the current drive.
        for (drive, fill) in [(0u8, b'A'), (1u8, b'B')] {
            write_fcb_drive_at(&mut mem, 0x100, drive, "SAME.TXT");
            assert_eq!(bdos.dispatch(15, 0x100).a, 0);
            assert_eq!(bdos.dispatch(20, 0x100).a, 0);
            assert!(mem[0x400..0x480].iter().all(|&b| b == fill), "drive {}", drive);
        }
        assert_eq!(bdos.get_current_disk(), 0);

        // Search honors the FCB drive too: B-only file is invisible from A.
        make_file_on(&mut bdos, &mut mem, 1, "BONLY.TXT", b'X');
        write_pattern_drive_at(&mut mem, 0x100, 0, "????????.???");
        assert_eq!(bdos.dispatch(17, 0x100).a, 0);
        assert_eq!(&mem[0x401..0x409], b"SAME    ");
        assert_eq!(bdos.dispatch(18, 0).a, 0xFF); // nothing else on A
        write_pattern_drive_at(&mut mem, 0x100, 1, "BONLY.TXT");
        assert_eq!(bdos.dispatch(17, 0x100).a, 0);
        assert_eq!(&mem[0x401..0x409], b"BONLY   ");

        // Select B: works, current changes; Z: (absent) fails cleanly.
        assert_eq!(bdos.dispatch(14, 1).a, 0);
        assert_eq!(bdos.dispatch(25, 0).a, 1);
        assert_eq!(bdos.dispatch(14, 25).a, 0xFF);
        assert_eq!(bdos.dispatch(25, 0).a, 1);
        // Out-of-range drive numbers fail too.
        assert_eq!(bdos.dispatch(14, 26).a, 0xFF);
    }

    #[test]
    fn reset_drives_logs_out_and_relogin_works() {
        let mut disk_a = RamDisk::new(DISK_SIZE as usize);
        let mut disk_b = RamDisk::new(DISK_SIZE as usize);
        let fs_a = setup(&mut disk_a);
        let fs_b = setup(&mut disk_b);
        let mut console = TestConsole::new();
        let mut mem = [0u8; 65536];
        let base = mem.as_ptr() as u64;
        let mut drives = empty_drive_table();
        drives[0] = Some(Drive::new(fs_a, DriveKind::Ram, "A RAM"));
        drives[1] = Some(Drive::new(fs_b, DriveKind::Ram, "B RAM"));
        let mut bdos = Bdos::with_drives(drives, &mut console, base);
        bdos.set_dma(0x400);
        make_file_on(&mut bdos, &mut mem, 1, "BFILE.TXT", b'B');
        assert_eq!(bdos.get_login_vector(), 0b11);

        // Start a search on B, then reset B: login bit clears and the
        // in-progress search is abandoned.
        write_pattern_drive_at(&mut mem, 0x100, 1, "????????.???");
        assert_eq!(bdos.dispatch(17, 0x100).a, 0);
        bdos.dispatch(37, 0b10); // reset drive B
        assert_eq!(bdos.get_login_vector(), 0b01);
        assert_eq!(bdos.dispatch(18, 0).a, 0xFF);

        // Selecting B logs it in again; the file is still there.
        assert_eq!(bdos.dispatch(14, 1).a, 0);
        assert_eq!(bdos.get_login_vector(), 0b11);
        write_fcb_drive_at(&mut mem, 0x100, 1, "BFILE.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0);

        // Resetting the current drive keeps it selected but logged
        // out; the next file access logs it back in.
        bdos.dispatch(37, 0b10);
        assert_eq!(bdos.get_current_disk(), 1);
        assert_eq!(bdos.get_login_vector(), 0b01);
        write_fcb_drive_at(&mut mem, 0x100, 1, "BFILE.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0);
        assert_eq!(bdos.get_login_vector(), 0b11);

        // Reset disk system: back to A, only A logged in.
        bdos.dispatch(13, 0);
        assert_eq!(bdos.get_current_disk(), 0);
        assert_eq!(bdos.get_login_vector(), 0b01);
    }

    #[test]
    fn write_protect_blocks_writes_until_reset() {
        let mut disk_a = RamDisk::new(DISK_SIZE as usize);
        let mut disk_b = RamDisk::new(DISK_SIZE as usize);
        let fs_a = setup(&mut disk_a);
        let fs_b = setup(&mut disk_b);
        let mut console = TestConsole::new();
        let mut mem = [0u8; 65536];
        let base = mem.as_ptr() as u64;
        let mut drives = empty_drive_table();
        drives[0] = Some(Drive::new(fs_a, DriveKind::Ram, "A RAM"));
        drives[1] = Some(Drive::new(fs_b, DriveKind::Ram, "B RAM"));
        let mut bdos = Bdos::with_drives(drives, &mut console, base);
        bdos.set_dma(0x400);

        assert_eq!(bdos.dispatch(14, 1).a, 0); // select B
        bdos.dispatch(28, 0); // write-protect current drive (B)
        assert_eq!(bdos.get_readonly_vector(), 0b10);
        assert_eq!(bdos.dispatch(29, 0).hl, 0b10);
        // Writes to B fail; reads/searches still work; A is unaffected.
        write_fcb_drive_at(&mut mem, 0x100, 1, "NEW.TXT");
        assert_eq!(bdos.dispatch(22, 0x100).a, 0xFF);
        make_file_on(&mut bdos, &mut mem, 0, "AFILE.TXT", b'A');
        // Resetting B clears the protection.
        bdos.dispatch(37, 0b10);
        assert_eq!(bdos.get_readonly_vector(), 0);
        write_fcb_drive_at(&mut mem, 0x100, 1, "NEW.TXT");
        assert_eq!(bdos.dispatch(22, 0x100).a, 0);
    }

    #[test]
    fn warm_boot_on_function_zero() {
        let (mut disk, mut console, mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        let r = bdos.dispatch(0, 0);
        assert_eq!(r.action, BdosAction::WarmBoot);
    }

    #[test]
    fn open_missing_file_returns_ff() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        write_fcb_at(&mut mem, 0x100, "NOPE.TXT");
        assert_eq!(bdos.dispatch(15, 0x100).a, 0xFF);
        // Make twice -> second fails.
        assert_eq!(bdos.dispatch(22, 0x100).a, 0);
        assert_eq!(bdos.dispatch(22, 0x100).a, 0xFF);
    }

    #[test]
    fn drive_info_fn101() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        mem[0x2000..0x2004].copy_from_slice(&DRIVE_INFO_SIZE.to_le_bytes());
        mem[0x2008] = 0xFF; // current drive
        let r = bdos.dispatch(FUNC_GET_DRIVE_INFO, 0x2000);
        assert_eq!(r.a, 0);
        let u64_at = |o: usize| u64::from_le_bytes(mem[0x2000 + o..0x2000 + o + 8].try_into().unwrap());
        assert_eq!(mem[0x2008], 0); // drive A
        assert!(u64_at(16) > 7 * 1024 * 1024); // capacity ~8MiB
        assert_eq!(u64_at(24) + u64_at(32), u64_at(16)); // free+used
        // Absent drive Z:
        mem[0x2000..0x2004].copy_from_slice(&DRIVE_INFO_SIZE.to_le_bytes());
        mem[0x2008] = 25;
        assert_eq!(bdos.dispatch(FUNC_GET_DRIVE_INFO, 0x2000).a, 0xFE);
        // Too-small buffer reports required size.
        mem[0x2000..0x2004].copy_from_slice(&8u32.to_le_bytes());
        let r = bdos.dispatch(FUNC_GET_DRIVE_INFO, 0x2000);
        assert_eq!(r.a, 0xFF);
        assert_eq!(r.hl, DRIVE_INFO_SIZE);
    }

    #[test]
    fn console_colors_fn102() {
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        // TestConsole uses trait defaults: set fails (0xFE), get works.
        mem[0x2000..0x2004].copy_from_slice(&CONSOLE_COLORS_SIZE.to_le_bytes());
        mem[0x2008] = CONSOLE_OP_GET;
        let r = bdos.dispatch(FUNC_CONSOLE_COLORS, 0x2000);
        assert_eq!(r.a, 0);
        let fg = u32::from_le_bytes(mem[0x200C..0x2010].try_into().unwrap());
        assert_eq!(fg, 0xFFFFFF);
        mem[0x2000..0x2004].copy_from_slice(&CONSOLE_COLORS_SIZE.to_le_bytes());
        mem[0x2008] = CONSOLE_OP_SET;
        mem[0x200C..0x2010].copy_from_slice(&0x00AA00u32.to_le_bytes());
        assert_eq!(bdos.dispatch(FUNC_CONSOLE_COLORS, 0x2000).a, 0xFE);
        // Cursor: get reports block (0) by default; set fails here.
        mem[0x2000..0x2004].copy_from_slice(&CONSOLE_COLORS_SIZE.to_le_bytes());
        mem[0x2008] = CONSOLE_OP_GET;
        assert_eq!(bdos.dispatch(FUNC_CONSOLE_COLORS, 0x2000).a, 0);
        assert_eq!(u32::from_le_bytes(mem[0x2018..0x201C].try_into().unwrap()), 0);
        mem[0x2000..0x2004].copy_from_slice(&CONSOLE_COLORS_SIZE.to_le_bytes());
        mem[0x2008] = CONSOLE_OP_SET_CURSOR;
        mem[0x2018..0x201C].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(bdos.dispatch(FUNC_CONSOLE_COLORS, 0x2000).a, 0xFE);
        mem[0x2018..0x201C].copy_from_slice(&9u32.to_le_bytes());
        assert_eq!(bdos.dispatch(FUNC_CONSOLE_COLORS, 0x2000).a, 0xFE);
    }

    #[test]
    fn raw_device_fn103() {
        struct FakeRaw {
            data: alloc::vec::Vec<u8>,
        }
        impl RawDeviceAccess for FakeRaw {
            fn list(&mut self, index: u32) -> Option<(u32, RawDeviceInfo)> {
                if index == 0 {
                    Some((1, RawDeviceInfo {
                        device_id: 0x0700,
                        sectors: 2048,
                        flags: RAW_FLAG_REMOVABLE | RAW_FLAG_WRITABLE,
                        block_size: 512,
                        label: "USB storage slot 7 LUN 0 (1 MiB)".into(),
                    }))
                } else {
                    None
                }
            }
            fn read(&mut self, id: u32, lba: u64, buf: &mut [u8]) -> Result<(), u8> {
                if id != 0x0700 { return Err(0xFE); }
                let off = lba as usize * 512;
                if off + buf.len() > self.data.len() { return Err(0xFB); }
                buf.copy_from_slice(&self.data[off..off + buf.len()]);
                Ok(())
            }
            fn write(&mut self, id: u32, lba: u64, buf: &[u8]) -> Result<(), u8> {
                if id != 0x0700 { return Err(0xFE); }
                let off = lba as usize * 512;
                if off + buf.len() > self.data.len() { return Err(0xFB); }
                self.data[off..off + buf.len()].copy_from_slice(buf);
                Ok(())
            }
            fn flush(&mut self, id: u32) -> Result<(), u8> {
                if id == 0x0700 { Ok(()) } else { Err(0xFE) }
            }
        }
        let (mut disk, mut console, mut mem) = make_bdos();
        let fs = setup(&mut disk);
        let base = mem.as_ptr() as u64;
        let mut bdos = Bdos::new(fs, &mut console, base);
        let block = |mem: &mut [u8; 65536], op: u8| {
            for b in &mut mem[0x2000..0x2080] { *b = 0; }
            mem[0x2000..0x2004].copy_from_slice(&RAW_DEVICE_SIZE.to_le_bytes());
            mem[0x2008] = op;
        };
        // No handler yet: 0xFA.
        block(&mut mem, RAW_OP_LIST);
        assert_eq!(bdos.dispatch(FUNC_RAW_DEVICE, 0x2000).a, 0xFA);
        let mut fake = FakeRaw { data: alloc::vec![0u8; 2048 * 512] };
        fake.data[512..517].copy_from_slice(b"HELLO");
        bdos.set_raw_device_access(alloc::boxed::Box::new(fake));
        // List.
        block(&mut mem, RAW_OP_LIST);
        let r = bdos.dispatch(FUNC_RAW_DEVICE, 0x2000);
        assert_eq!(r.a, 0);
        assert_eq!(u32::from_le_bytes(mem[0x2010..0x2014].try_into().unwrap()), 0x0700);
        assert_eq!(u32::from_le_bytes(mem[0x2014..0x2018].try_into().unwrap()), 1);
        assert_eq!(&mem[0x2038..0x2038 + 11], b"USB storage");
        block(&mut mem, RAW_OP_LIST);
        mem[0x200C..0x2010].copy_from_slice(&1u32.to_le_bytes());
        assert_eq!(bdos.dispatch(FUNC_RAW_DEVICE, 0x2000).a, 0xFE);
        // Read sector 1 into 0x3000.
        block(&mut mem, RAW_OP_READ);
        mem[0x2010..0x2014].copy_from_slice(&0x0700u32.to_le_bytes());
        mem[0x2014..0x2018].copy_from_slice(&1u32.to_le_bytes());
        mem[0x2018..0x2020].copy_from_slice(&1u64.to_le_bytes());
        mem[0x2020..0x2028].copy_from_slice(&0x3000u64.to_le_bytes());
        assert_eq!(bdos.dispatch(FUNC_RAW_DEVICE, 0x2000).a, 0);
        assert_eq!(&mem[0x3000..0x3005], b"HELLO");
        // Buffer outside the program region is refused.
        mem[0x2020..0x2028].copy_from_slice(&0x200000u64.to_le_bytes());
        assert_eq!(bdos.dispatch(FUNC_RAW_DEVICE, 0x2000).a, 0xFB);
        // Write + flush + bad op.
        block(&mut mem, RAW_OP_WRITE);
        mem[0x2010..0x2014].copy_from_slice(&0x0700u32.to_le_bytes());
        mem[0x2014..0x2018].copy_from_slice(&1u32.to_le_bytes());
        mem[0x2018..0x2020].copy_from_slice(&2u64.to_le_bytes());
        mem[0x2020..0x2028].copy_from_slice(&0x3000u64.to_le_bytes());
        assert_eq!(bdos.dispatch(FUNC_RAW_DEVICE, 0x2000).a, 0);
        block(&mut mem, RAW_OP_FLUSH);
        mem[0x2010..0x2014].copy_from_slice(&0x0700u32.to_le_bytes());
        assert_eq!(bdos.dispatch(FUNC_RAW_DEVICE, 0x2000).a, 0);
        block(&mut mem, 9);
        assert_eq!(bdos.dispatch(FUNC_RAW_DEVICE, 0x2000).a, 0xFD);
    }
}

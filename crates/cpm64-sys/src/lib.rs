//! cpm64-sys — user library for native 64-bit CP/M programs.
//!
//! Programs are `no_std` Rust binaries. The kernel jumps to `_start`
//! with:
//! * RBX = address of the kernel's BDOS entry
//!   (`extern "C" fn bdos_entry(func: u64, arg1: u64, arg2: u64) -> u64`)
//! * RSP = top of a fresh program stack
//!
//! `_start` (here) captures RBX, calls the program's `main`, then exits
//! via BDOS function 0. Every BDOS call goes through the entry in RBX.
//!
//! A program crate looks like:
//! ```ignore
//! #![no_std]

//! #![no_main]
//! use cpm64_sys::*;
//!
//! #[no_mangle]
//! pub extern "C" fn main() -> i32 {
//!     print_str("Hello from native CP/M!\r\n");
//!     0
//! }
//! ```
//!
//! The program's `main` is declared `extern "C"` here so `_start` can
//! call it; the linker resolves it from the program crate.

#![no_std]

extern crate alloc;

use core::arch::asm;

/// The CP/M64-native OS version this library targets (e.g. "0.3.4").
/// BDOS function 12 reports the CP/M compatibility level (0x0022);
/// this constant is the native OS release version.
pub const CPM64_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Number of drives in the BDOS drive table: A: through Z:.
pub const MAX_DRIVES: u8 = 26;

/// The BDOS entry address, captured from RBX by `_start`.
static mut BDOS_ENTRY: u64 = 0;

extern "C" {
    /// The program's entry point, defined by the program crate.
    fn main() -> i32;
}

/// Program entry point. The kernel jumps here (the linker script sets
/// ENTRY(_start)). RBX holds the BDOS entry address.
/// Placed in its own section so the linker script can put it first
/// (at exactly 0x400000, the program load address).
#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start() -> ! {
    let entry: u64;
    unsafe {
        asm!("mov {}, rbx", out(reg) entry, options(nostack));
        BDOS_ENTRY = entry;
    }
    let code = unsafe { main() };
    exit(code);
}

/// Call the BDOS. `func` is the CP/M function number, `arg1`/`arg2`
/// are the arguments (DE / HL in 8080 terms, here 64-bit). Returns the
/// packed result: low byte = A, bits 8-39 = HL (32 bits wide so the
/// A:-Z: drive vectors fit; the low 16 bits keep their CP/M 2.2
/// meaning).
pub fn bdos(func: u64, arg1: u64, arg2: u64) -> u64 {
    let entry = unsafe { BDOS_ENTRY };
    let ret: u64;
    unsafe {
        asm!(
            "call {entry}",
            entry = in(reg) entry,
            in("rdi") func,
            in("rsi") arg1,
            in("rdx") arg2,
            lateout("rax") ret,
            clobber_abi("C"),
        );
    }
    ret
}

/// The A register of a BDOS result (low byte).
pub fn result_a(result: u64) -> u8 {
    (result & 0xFF) as u8
}

/// The HL register of a BDOS result, low 16 bits (bits 8-23).
pub fn result_hl(result: u64) -> u16 {
    ((result >> 8) & 0xFFFF) as u16
}

/// The full 32-bit HL of a BDOS result (bits 8-39). The drive
/// vectors (functions 24 and 29) use all 32 bits: bit 0 = A:,
/// ..., bit 25 = Z:.
pub fn result_hl32(result: u64) -> u32 {
    ((result >> 8) & 0xFFFF_FFFF) as u32
}

/// Exit the program (BDOS function 0). Returns to the CCP.
pub fn exit(_code: i32) -> ! {
    bdos(0, 0, 0);
    // Function 0 should never return; loop forever if it does.
    loop {
        unsafe { asm!("hlt", options(nomem, nostack)) };
    }
}

/// Print one character (BDOS function 2).
pub fn print_char(ch: u8) {
    bdos(2, ch as u64, 0);
}

/// Print a string exactly as given, any length. BDOS function 9
/// takes a `$`-terminated string, so a `$` inside the text would
/// end the print early (BASIC LIST of `20 F$="R.TXT"` merged into
/// the next line that way). Print each `$`-free segment with
/// function 9 and each `$` itself with function 2.
pub fn print_str(s: &str) {
    print_bytes(s.as_bytes());
}

/// Print raw bytes exactly as given; see [`print_str`] for why
/// `$` bytes get their own BDOS function 2 call.
pub fn print_bytes(bytes: &[u8]) {
    let mut rest = bytes;
    loop {
        match rest.iter().position(|b| *b == b'$') {
            Some(at) => {
                print_segment(&rest[..at]);
                print_char(b'$');
                rest = &rest[at + 1..];
            }
            None => {
                print_segment(rest);
                return;
            }
        }
    }
}

/// One `$`-free segment via BDOS function 9, chunked to the
/// 254-char stack buffer.
fn print_segment(bytes: &[u8]) {
    for chunk in bytes.chunks(254) {
        let mut buf = [0u8; 256];
        buf[..chunk.len()].copy_from_slice(chunk);
        buf[chunk.len()] = b'$';
        bdos(9, buf.as_ptr() as u64, 0);
    }
}

/// Read one console character, echoed (BDOS function 1).
pub fn read_char() -> u8 {
    result_a(bdos(1, 0, 0))
}

/// Read a console line into `buf` (BDOS function 10). Returns the
/// number of bytes read (without the trailing CR).
pub fn read_line(buf: &mut [u8]) -> usize {
    let mut cpm_buf = [0u8; 256];
    cpm_buf[0] = 255; // max length
    bdos(10, cpm_buf.as_mut_ptr() as u64, 0);
    let len = cpm_buf[1] as usize;
    let n = len.min(buf.len());
    buf[..n].copy_from_slice(&cpm_buf[2..2 + n]);
    n
}

/// Get the CP/M compatibility version (BDOS function 12). Returns
/// HL (0x0022 = CP/M 2.2). For the native OS release version, see
/// [`CPM64_VERSION`].
pub fn get_version() -> u16 {
    result_hl(bdos(12, 0, 0))
}

/// Set the DMA address (BDOS function 26).
pub fn set_dma(addr: u64) {
    bdos(26, addr, 0);
}

/// Get the current disk (BDOS function 25). 0 = A, ..., 25 = Z.
pub fn get_current_disk() -> u8 {
    result_a(bdos(25, 0, 0))
}

/// Select a disk (BDOS function 14): 0 = A, ..., 25 = Z. Logs the
/// drive in. Returns false if the drive is not installed or cannot
/// be logged in (the current disk is unchanged then).
pub fn select_disk(disk: u8) -> bool {
    result_a(bdos(14, disk as u64, 0)) == 0
}

/// Reset the disk system (BDOS function 13): log every drive out,
/// clear read-only status, and reselect A: (logged in).
pub fn reset_disk_system() {
    bdos(13, 0, 0);
}

/// The login vector (BDOS function 24): bit i set means drive i
/// (A: = 0) is installed and logged in.
pub fn get_login_vector() -> u32 {
    result_hl32(bdos(24, 0, 0))
}

/// The read-only vector (BDOS function 29): bit i set means drive
/// i is write-protected.
pub fn get_readonly_vector() -> u32 {
    result_hl32(bdos(29, 0, 0))
}

/// Write-protect the current disk (BDOS function 28) until it is reset.
pub fn write_protect_current_disk() {
    bdos(28, 0, 0);
}

/// Reset drives (BDOS function 37): log out the drives named in
/// `mask` (bit 0 = A:, ..., bit 25 = Z:) and clear their read-only
/// status, so the next access re-mounts them and re-reads their
/// directories.
pub fn reset_drives(mask: u32) {
    bdos(37, mask as u64, 0);
}

/// BDOS function number of the CPM64 memory-information extension.
pub const FUNC_GET_MEMORY_INFO: u64 = 100;
/// Layout version of [`MemoryInfo`] this library understands.
pub const MEMORY_INFO_VERSION: u32 = 1;
/// Size in bytes of the version-1 memory-info parameter block.
pub const MEMORY_INFO_SIZE: u32 = 128;
/// `MemoryInfo.flags` bit: `kernel_heap_free` is a live figure.
pub const MEMINFO_FLAG_HEAP_FREE_VALID: u64 = 1 << 0;
/// `MemoryInfo.flags` bit: `free_ram_estimate` is a live figure.
pub const MEMINFO_FLAG_FREE_RAM_VALID: u64 = 1 << 1;

/// Memory information from BDOS function 100 (CPM64 extension).
/// See [`get_memory_info`]. All sizes are in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryInfo {
    /// Layout version the OS wrote (1).
    pub version: u32,
    /// All usable RAM the UEFI memory map reported.
    pub total_usable_ram: u64,
    /// Usable RAM in the kernel frame allocator's pool (>= 16 MiB).
    pub allocator_ram: u64,
    /// Estimate of pool RAM not yet handed out (only decreases
    /// until reboot; frames are not reclaimed).
    pub free_ram_estimate: u64,
    /// Kernel heap size.
    pub kernel_heap_size: u64,
    /// Kernel heap bytes currently free.
    pub kernel_heap_free: u64,
    /// Base of the program address space (zero page, 0x400000).
    pub program_base: u64,
    /// Program entry / load address (0x400100).
    pub program_entry: u64,
    /// Largest flat-binary image the loader accepts.
    pub program_max_image_size: u64,
    /// Bytes mapped for the program region (zero page + image).
    pub program_region_size: u64,
    /// Base of the program stack.
    pub stack_base: u64,
    /// Program stack size.
    pub stack_size: u64,
    /// Initial stack pointer (top of the program stack).
    pub stack_top: u64,
    /// Hardware page size.
    pub page_size: u64,
    /// Default DMA address for a program.
    pub default_dma: u64,
    /// Validity flags (`MEMINFO_FLAG_*`).
    pub flags: u64,
}

/// Get memory information (BDOS function 100, CPM64 extension):
/// total/allocator/free RAM, kernel heap size/free, and the
/// program layout (base, entry, max image size, stack). Returns
/// None on an OS without the extension or if the call fails.
pub fn get_memory_info() -> Option<MemoryInfo> {
    // Parameter block: u32 capacity in, layout out (see the bdos
    // crate's MemoryInfo for the fixed offsets).
    let mut block = [0u8; MEMORY_INFO_SIZE as usize];
    block[0..4].copy_from_slice(&MEMORY_INFO_SIZE.to_le_bytes());
    let result = bdos(FUNC_GET_MEMORY_INFO, block.as_mut_ptr() as u64, 0);
    if result_a(result) != 0 {
        return None;
    }
    let u32_at = |off: usize| u32::from_le_bytes(block[off..off + 4].try_into().unwrap());
    let u64_at = |off: usize| u64::from_le_bytes(block[off..off + 8].try_into().unwrap());
    if u32_at(0) < MEMORY_INFO_SIZE {
        return None;
    }
    Some(MemoryInfo {
        version: u32_at(4),
        total_usable_ram: u64_at(8),
        allocator_ram: u64_at(16),
        free_ram_estimate: u64_at(24),
        kernel_heap_size: u64_at(32),
        kernel_heap_free: u64_at(40),
        program_base: u64_at(48),
        program_entry: u64_at(56),
        program_max_image_size: u64_at(64),
        program_region_size: u64_at(72),
        stack_base: u64_at(80),
        stack_size: u64_at(88),
        stack_top: u64_at(96),
        page_size: u64_at(104),
        default_dma: u64_at(112),
        flags: u64_at(120),
    })
}

/// A 36-byte CP/M File Control Block.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Fcb {
    pub bytes: [u8; 36],
}

impl Fcb {
    /// Build an FCB for `name` (e.g. "HELLO.TXT" or "HELLO") on the
    /// current disk. Returns None if the name is invalid.
    pub fn new(name: &str) -> Option<Fcb> {
        Self::build(0, name)
    }

    /// Build an FCB for `name` on `drive` (0 = A, ..., 25 = Z).
    /// Returns None if the name is invalid or the drive is outside
    /// A:-Z:. All file operations on this FCB go to that drive.
    pub fn new_on_drive(drive: u8, name: &str) -> Option<Fcb> {
        if drive >= MAX_DRIVES {
            return None;
        }
        Self::build(drive + 1, name)
    }

    fn build(drive_byte: u8, name: &str) -> Option<Fcb> {
        let (name_part, ext_part) = match name.split_once('.') {
            Some((n, e)) => (n, e),
            None => (name, ""),
        };
        if name_part.is_empty() || name_part.len() > 8 || ext_part.len() > 3 {
            return None;
        }
        let mut bytes = [0u8; 36];
        // Drive byte: 0 = current disk, 1 = A, ..., 26 = Z.
        // Name/ext are space-padded and uppercased.
        bytes[0] = drive_byte;
        for i in 0..8 {
            bytes[1 + i] = b' ';
        }
        for i in 0..3 {
            bytes[9 + i] = b' ';
        }
        for (i, b) in name_part.bytes().enumerate() {
            bytes[1 + i] = b.to_ascii_uppercase();
        }
        for (i, b) in ext_part.bytes().enumerate() {
            bytes[9 + i] = b.to_ascii_uppercase();
        }
        Some(Fcb { bytes })
    }

    /// Point this FCB at `drive` (0 = A, ..., 25 = Z), or at the
    /// current disk with None. Returns false (and changes nothing)
    /// for a drive outside A:-Z:.
    pub fn set_drive(&mut self, drive: Option<u8>) -> bool {
        match drive {
            None => {
                self.bytes[0] = 0;
                true
            }
            Some(d) if d < MAX_DRIVES => {
                self.bytes[0] = d + 1;
                true
            }
            Some(_) => false,
        }
    }

    /// The drive this FCB names: Some(0 = A, ..., 25 = Z), or None
    /// for "current disk" (drive byte 0). Note the BDOS stamps the
    /// resolved drive into the FCB on open/make, so after those
    /// calls this returns the drive the file actually lives on.
    pub fn drive(&self) -> Option<u8> {
        match self.bytes[0] {
            0 => None,
            d @ 1..=26 => Some(d - 1),
            _ => None,
        }
    }

    fn addr(&self) -> u64 {
        self as *const Fcb as u64
    }

    /// Open the file (BDOS function 15). True on success.
    pub fn open(&mut self) -> bool {
        result_a(bdos(15, self.addr(), 0)) == 0
    }

    /// Close the file (BDOS function 16). True on success.
    pub fn close(&mut self) -> bool {
        result_a(bdos(16, self.addr(), 0)) == 0
    }

    /// Make (create) the file (BDOS function 22). True on success.
    pub fn make(&mut self) -> bool {
        result_a(bdos(22, self.addr(), 0)) == 0
    }

    /// Delete the file (BDOS function 19). True on success.
    pub fn delete(&mut self) -> bool {
        result_a(bdos(19, self.addr(), 0)) == 0
    }

    /// Read the next sequential 128-byte record into the DMA buffer
    /// (BDOS function 20). 0 = ok, 1 = EOF.
    pub fn read_seq(&mut self) -> u8 {
        result_a(bdos(20, self.addr(), 0))
    }

    /// Write the next sequential 128-byte record from the DMA buffer
    /// (BDOS function 21). 0 = ok.
    pub fn write_seq(&mut self) -> u8 {
        result_a(bdos(21, self.addr(), 0))
    }

    /// Read a random 128-byte record into the DMA buffer
    /// (BDOS function 33). 0 = ok, 1 = EOF.
    pub fn read_random(&mut self) -> u8 {
        result_a(bdos(33, self.addr(), 0))
    }

    /// Write a random 128-byte record from the DMA buffer
    /// (BDOS function 34). 0 = ok.
    pub fn write_random(&mut self) -> u8 {
        result_a(bdos(34, self.addr(), 0))
    }

    /// Set the random record number (BDOS function 36).
    pub fn set_random_record(&mut self, record: u32) {
        let b = &mut self.bytes;
        b[33] = (record & 0xFF) as u8;
        b[34] = ((record >> 8) & 0xFF) as u8;
        b[35] = ((record >> 16) & 0xFF) as u8;
    }
}

// ---------------------------------------------------------------------
// Phase 0 (v0.4.0): command tail, wrappers, drive/console extensions
// ---------------------------------------------------------------------

/// Command tail address (zero page + 0x80, the default DMA).
pub const COMMAND_TAIL_ADDR: u64 = 0x400080;

/// The command tail the CCP passed (everything after the program
/// name), copied into `buf`. Returns the byte count. Classic CP/M
/// put this at 0x80; CPM64 keeps it at 0x400080.
pub fn args(buf: &mut [u8]) -> usize {
    let len = unsafe { core::ptr::read(COMMAND_TAIL_ADDR as *const u8) } as usize;
    let n = len.min(127).min(buf.len());
    unsafe {
        core::ptr::copy_nonoverlapping(
            (COMMAND_TAIL_ADDR + 1) as *const u8,
            buf.as_mut_ptr(),
            n,
        );
    }
    n
}

/// Print a banner: `NAME vX.Y.Z - description`, tribute, authors.
/// Every transient calls this from its help (and DEVICE/ED at start).
pub fn print_banner(name: &str, description: &str) {
    print_str(name);
    print_str(" v");
    print_str(CPM64_VERSION);
    print_str(" - ");
    print_str(description);
    print_str("\r\n");
    print_str(cpm64_util::TRIBUTE);
    print_str("\r\n");
    print_str(cpm64_util::AUTHORS);
    print_str("\r\n");
}

/// Print an unsigned integer in decimal.
pub fn print_u64(mut v: u64) {
    if v == 0 {
        print_char(b'0');
        return;
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    for &b in &buf[i..] {
        print_char(b);
    }
}

/// Console status (BDOS 11): true if a character is ready.
pub fn console_ready() -> bool {
    result_a(bdos(11, 0, 0)) != 0
}

/// Direct console I/O (BDOS 6): 0xFF = read if ready (0 if none),
/// otherwise output the byte.
pub fn direct_console_io(v: u8) -> u8 {
    result_a(bdos(6, v as u64, 0))
}

/// List (printer) output (BDOS 5).
pub fn list_out(ch: u8) {
    bdos(5, ch as u64, 0);
}

/// Get user number (BDOS 32 with 0xFF).
pub fn get_user() -> u8 {
    result_a(bdos(32, 0xFF, 0))
}

/// Set user number 0-15 (BDOS 32).
pub fn set_user(user: u8) {
    bdos(32, (user & 0x0F) as u64, 0);
}

/// One directory entry from SEARCH FIRST/NEXT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub user: u8,
    pub name: [u8; 8],
    pub ext: [u8; 3],
    pub extent: u16,
    pub records: u8,
}

impl DirEntryInfo {
    /// "NAME.EXT" into `buf`; returns length.
    pub fn filename(&self, buf: &mut [u8]) -> usize {
        let mut n = 0;
        for &b in self.name.iter() {
            if b != b' ' && n < buf.len() {
                buf[n] = b;
                n += 1;
            }
        }
        let has_ext = self.ext.iter().any(|&b| b != b' ');
        if has_ext {
            if n < buf.len() {
                buf[n] = b'.';
                n += 1;
            }
            for &b in self.ext.iter() {
                if b != b' ' && n < buf.len() {
                    buf[n] = b;
                    n += 1;
                }
            }
        }
        n
    }
}

static mut SEARCH_DMA: [u8; 128] = [0; 128];

fn dir_entry_from_dma(slot: u8) -> DirEntryInfo {
    let base = (slot as usize) * 32;
    let dma = unsafe { &*core::ptr::addr_of!(SEARCH_DMA) };
    let mut name = [b' '; 8];
    let mut ext = [b' '; 3];
    name.copy_from_slice(&dma[base + 1..base + 9]);
    ext.copy_from_slice(&dma[base + 9..base + 12]);
    DirEntryInfo {
        user: dma[base],
        name,
        ext,
        extent: dma[base + 12] as u16 | ((dma[base + 14] as u16) << 8),
        records: dma[base + 15],
    }
}

/// Search first (BDOS 17) with a wildcard FCB pattern. The DMA is
/// temporarily pointed at an internal buffer and restored after.
/// Note: results are one per extent; callers wanting unique files
/// should skip extent > 0 duplicates (PIP/STAT do).
pub fn search_first(pattern: &mut Fcb) -> Option<DirEntryInfo> {
    set_dma(core::ptr::addr_of_mut!(SEARCH_DMA) as u64);
    let r = result_a(bdos(17, pattern.addr(), 0));
    if r == 0xFF {
        None
    } else {
        Some(dir_entry_from_dma(r))
    }
}

/// Search next (BDOS 18). Must follow search_first/search_next
/// with no other search in between.
pub fn search_next() -> Option<DirEntryInfo> {
    let r = result_a(bdos(18, 0, 0));
    if r == 0xFF {
        None
    } else {
        Some(dir_entry_from_dma(r))
    }
}

impl Fcb {
    /// Build a wildcard pattern FCB from a parsed filespec.
    pub fn from_filespec(spec: &cpm64_util::Filespec) -> Fcb {
        let (name, ext) = spec.fcb_pattern();
        let mut bytes = [0u8; 36];
        bytes[0] = spec.drive.map(|d| d + 1).unwrap_or(0);
        bytes[1..9].copy_from_slice(&name);
        bytes[9..12].copy_from_slice(&ext);
        Fcb { bytes }
    }

    /// Rename this file to `new_name` (BDOS 23; new name at FCB+16
    /// in classic layout). Same drive only.
    pub fn rename(&mut self, new_name: &str) -> bool {
        let Some(new_fcb) = Fcb::new(new_name) else {
            return false;
        };
        // Classic rename FCB: old name at 0, new name at +16.
        let mut raw = [0u8; 36];
        raw[..16].copy_from_slice(&self.bytes[..16]);
        raw[16..32].copy_from_slice(&new_fcb.bytes[..16]);
        result_a(bdos(23, raw.as_ptr() as u64, 0)) == 0
    }

    /// Compute file size in 128-byte records (BDOS 35).
    pub fn compute_size_records(&mut self) -> Option<u32> {
        if result_a(bdos(35, self.addr(), 0)) != 0 {
            return None;
        }
        Some(
            self.bytes[33] as u32
                | ((self.bytes[34] as u32) << 8)
                | ((self.bytes[35] as u32) << 16),
        )
    }

    /// Random record number field.
    pub fn random_record(&self) -> u32 {
        self.bytes[33] as u32
            | ((self.bytes[34] as u32) << 8)
            | ((self.bytes[35] as u32) << 16)
    }
}

/// Read a whole file (up to `buf` capacity) via sequential records.
/// Returns bytes read (record-rounded: CP/M files are 128-byte
/// records; text callers trim at ^Z). None if not found.
pub fn read_file(spec: &cpm64_util::Filespec, buf: &mut [u8]) -> Option<usize> {
    let mut fcb = Fcb::from_filespec(spec);
    if !fcb.open() {
        return None;
    }
    let mut total = 0usize;
    let mut dma = [0u8; 128];
    set_dma(dma.as_mut_ptr() as u64);
    loop {
        if fcb.read_seq() != 0 {
            break;
        }
        let n = (buf.len() - total).min(128);
        buf[total..total + n].copy_from_slice(&dma[..n]);
        total += n;
        if n < 128 {
            break;
        }
    }
    fcb.close();
    Some(total)
}

/// Streaming file reader: sequential records through a 128-byte
/// DMA buffer, no whole-file allocation. Transients must use this
/// (or FileWriter) instead of allocating file-sized buffers — the
/// program heap is finite and an oversized alloc panics.
pub struct FileReader {
    fcb: Fcb,
    dma: [u8; 128],
    pos: usize,
    len: usize,
    eof: bool,
}

impl FileReader {
    pub fn open(spec: &cpm64_util::Filespec) -> Option<FileReader> {
        let mut fcb = Fcb::from_filespec(spec);
        if !fcb.open() {
            return None;
        }
        Some(FileReader { fcb, dma: [0; 128], pos: 0, len: 0, eof: false })
    }
    /// Next chunk into `buf`; 0 at EOF.
    pub fn read(&mut self, buf: &mut [u8]) -> usize {
        let mut total = 0;
        while total < buf.len() {
            if self.pos >= self.len {
                if self.eof {
                    break;
                }
                set_dma(self.dma.as_mut_ptr() as u64);
                if self.fcb.read_seq() != 0 {
                    self.eof = true;
                    break;
                }
                self.pos = 0;
                self.len = 128;
            }
            let n = (buf.len() - total).min(self.len - self.pos);
            buf[total..total + n].copy_from_slice(&self.dma[self.pos..self.pos + n]);
            self.pos += n;
            total += n;
        }
        total
    }
    pub fn close(&mut self) {
        self.fcb.close();
    }
}

/// Streaming file writer (replaces any existing file). Buffers to
/// 128-byte records; `finish` pads the last record with ^Z and
/// closes. Write errors are sticky and reported, never panic.
pub struct FileWriter {
    fcb: Fcb,
    dma: [u8; 128],
    fill: usize,
    failed: bool,
}

impl FileWriter {
    pub fn create(spec: &cpm64_util::Filespec) -> Option<FileWriter> {
        let mut fcb = Fcb::from_filespec(spec);
        let _ = fcb.delete();
        let mut fcb = Fcb::from_filespec(spec);
        if !fcb.make() {
            return None;
        }
        Some(FileWriter { fcb, dma: [0x1A; 128], fill: 0, failed: false })
    }
    pub fn write(&mut self, mut data: &[u8]) -> bool {
        while !data.is_empty() && !self.failed {
            let n = (128 - self.fill).min(data.len());
            self.dma[self.fill..self.fill + n].copy_from_slice(&data[..n]);
            self.fill += n;
            data = &data[n..];
            if self.fill == 128 {
                set_dma(self.dma.as_mut_ptr() as u64);
                if self.fcb.write_seq() != 0 {
                    self.failed = true;
                }
                self.dma = [0x1A; 128];
                self.fill = 0;
            }
        }
        !self.failed
    }
    pub fn finish(&mut self) -> bool {
        if !self.failed && self.fill > 0 {
            set_dma(self.dma.as_mut_ptr() as u64);
            if self.fcb.write_seq() != 0 {
                self.failed = true;
            }
            self.fill = 0;
        }
        self.fcb.close() && !self.failed
    }
}

/// File size in bytes (record-rounded), None if not found.
pub fn file_size(spec: &cpm64_util::Filespec) -> Option<u64> {
    let mut fcb = Fcb::from_filespec(spec);
    fcb.compute_size_records().map(|r| r as u64 * 128)
}

/// Delete a file. True if it existed and was deleted.
pub fn delete_file(spec: &cpm64_util::Filespec) -> bool {
    Fcb::from_filespec(spec).delete()
}

/// Write a whole file, replacing any existing one. Data is padded
/// to a 128-byte record with ^Z (text) — callers wanting binary
/// padding pass pre-padded data. Returns false on error.
pub fn write_file(spec: &cpm64_util::Filespec, data: &[u8]) -> bool {
    let mut fcb = Fcb::from_filespec(spec);
    let _ = fcb.delete();
    let mut fcb = Fcb::from_filespec(spec);
    if !fcb.make() {
        return false;
    }
    let mut dma = [0x1Au8; 128];
    set_dma(dma.as_mut_ptr() as u64);
    let mut off = 0usize;
    loop {
        dma = [0x1Au8; 128];
        let n = (data.len() - off).min(128);
        dma[..n].copy_from_slice(&data[off..off + n]);
        if fcb.write_seq() != 0 {
            return false;
        }
        off += n;
        if off >= data.len() {
            break;
        }
    }
    fcb.close()
}

/// BDOS function 101: drive information (STAT).
pub const FUNC_GET_DRIVE_INFO: u64 = 101;
pub const DRIVE_INFO_SIZE: u32 = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DriveInfo {
    pub drive: u8,
    /// 0 unknown, 1 ATA, 2 partition, 3 RAM, 4 USB, 5 AHCI, 6 NVMe.
    pub kind_code: u8,
    pub logged_in: bool,
    pub read_only: bool,
    pub block_size: u32,
    pub capacity_bytes: u64,
    pub free_bytes: u64,
    pub used_bytes: u64,
    pub dir_entries_total: u32,
    pub dir_entries_used: u32,
    pub user: u32,
}

impl DriveInfo {
    pub fn kind_label(&self) -> &'static str {
        match self.kind_code {
            1 => "ATA disk",
            2 => "ATA partition",
            3 => "RAM disk",
            4 => "USB disk",
            5 => "AHCI disk",
            6 => "NVMe disk",
            _ => "disk",
        }
    }
}

/// Drive info for `drive` (0=A..25=Z; None = current). None if absent.
pub fn get_drive_info(drive: Option<u8>) -> Option<DriveInfo> {
    let mut block = [0u8; DRIVE_INFO_SIZE as usize];
    block[0..4].copy_from_slice(&DRIVE_INFO_SIZE.to_le_bytes());
    block[8] = drive.unwrap_or(0xFF);
    if result_a(bdos(FUNC_GET_DRIVE_INFO, block.as_mut_ptr() as u64, 0)) != 0 {
        return None;
    }
    let u32_at = |o: usize| u32::from_le_bytes(block[o..o + 4].try_into().unwrap());
    let u64_at = |o: usize| u64::from_le_bytes(block[o..o + 8].try_into().unwrap());
    Some(DriveInfo {
        drive: block[8],
        kind_code: block[9],
        logged_in: block[10] != 0,
        read_only: block[11] != 0,
        block_size: u32_at(12),
        capacity_bytes: u64_at(16),
        free_bytes: u64_at(24),
        used_bytes: u64_at(32),
        dir_entries_total: u32_at(40),
        dir_entries_used: u32_at(44),
        user: u32_at(48),
    })
}

/// BDOS function 102: console colours (DEVICE).
pub const FUNC_CONSOLE_COLORS: u64 = 102;
pub const CONSOLE_COLORS_SIZE: u32 = 32;

fn console_colors_op(op: u8, fg: u32, bg: u32) -> Option<(u32, u32)> {
    console_op(op, fg, bg, 0, 0).map(|(fg, bg, _, _)| (fg, bg))
}

/// Returns (fg, bg, font scale, cursor style code) now in effect.
fn console_op(op: u8, fg: u32, bg: u32, font_scale: u32, cursor: u32)
    -> Option<(u32, u32, u32, u32)> {
    let mut block = [0u8; CONSOLE_COLORS_SIZE as usize];
    block[0..4].copy_from_slice(&CONSOLE_COLORS_SIZE.to_le_bytes());
    block[8] = op;
    block[12..16].copy_from_slice(&fg.to_le_bytes());
    block[16..20].copy_from_slice(&bg.to_le_bytes());
    block[20..24].copy_from_slice(&font_scale.to_le_bytes());
    block[24..28].copy_from_slice(&cursor.to_le_bytes());
    if result_a(bdos(FUNC_CONSOLE_COLORS, block.as_mut_ptr() as u64, 0)) != 0 {
        return None;
    }
    let u32_at = |o: usize| u32::from_le_bytes(block[o..o + 4].try_into().unwrap());
    Some((u32_at(12), u32_at(16), u32_at(20), u32_at(24)))
}

/// Current font scale (1..=4).
pub fn get_font_scale() -> Option<u32> {
    console_op(0, 0, 0, 0, 0).map(|(_, _, s, _)| s.clamp(1, 4))
}

/// Set font scale (1..=4); returns scale in effect.
pub fn set_font_scale(scale: u32) -> Option<u32> {
    console_op(4, 0, 0, scale, 0).map(|(_, _, s, _)| s)
}

/// Current console colours (fg, bg) 0xRRGGBB.
pub fn get_console_colors() -> Option<(u32, u32)> {
    console_colors_op(0, 0, 0)
}

/// Set console colours; returns colours now in effect.
pub fn set_console_colors(fg: u32, bg: u32) -> Option<(u32, u32)> {
    console_colors_op(1, fg, bg)
}

/// Cursor style codes (BDOS 102 op 5).
pub const CURSOR_BLOCK: u32 = 0;
pub const CURSOR_UNDERLINE: u32 = 1;
pub const CURSOR_OFF: u32 = 2;

/// Current cursor style code (0 block, 1 underline, 2 off).
pub fn get_cursor_style() -> Option<u32> {
    console_op(0, 0, 0, 0, 0).map(|(_, _, _, c)| c.min(2))
}

/// Set cursor style code; returns code in effect.
pub fn set_cursor_style(code: u32) -> Option<u32> {
    console_op(5, 0, 0, 0, code).map(|(_, _, _, c)| c)
}

/// Reset console colours to white on black, font normal, cursor block.
pub fn reset_console_colors() -> Option<(u32, u32)> {
    console_colors_op(2, 0, 0)
}

/// Clear the screen with the current background colour.
pub fn clear_screen() {
    let _ = console_colors_op(3, 0, 0);
}


/// BDOS function 103: raw removable-device sectors (IMPORT/EXPORT).
/// Only USB storage that is not a mounted CP/M volume is offered;
/// the system/boot disk can never be reached this way.
pub const FUNC_RAW_DEVICE: u64 = 103;
pub const RAW_DEVICE_SIZE: u32 = 128;

/// One raw removable device from BDOS function 103.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawDevice {
    pub device_id: u32,
    /// Capacity in 512-byte sectors.
    pub sectors: u64,
    pub flags: u32,
    pub block_size: u32,
    pub label: [u8; 64],
    pub label_len: usize,
}

impl RawDevice {
    pub fn label_str(&self) -> &str {
        core::str::from_utf8(&self.label[..self.label_len]).unwrap_or("USB storage")
    }
}

fn raw_device_op(op: u8, index: u32, device_id: u32, count: u32, lba: u64, buffer: u64)
    -> Option<(u32, RawDevice)>
{
    let mut block = [0u8; RAW_DEVICE_SIZE as usize];
    block[0..4].copy_from_slice(&RAW_DEVICE_SIZE.to_le_bytes());
    block[8] = op;
    block[12..16].copy_from_slice(&index.to_le_bytes());
    block[16..20].copy_from_slice(&device_id.to_le_bytes());
    block[20..24].copy_from_slice(&count.to_le_bytes());
    block[24..32].copy_from_slice(&lba.to_le_bytes());
    block[32..40].copy_from_slice(&buffer.to_le_bytes());
    if result_a(bdos(FUNC_RAW_DEVICE, block.as_mut_ptr() as u64, 0)) != 0 {
        return None;
    }
    let u32_at = |o: usize| u32::from_le_bytes(block[o..o + 4].try_into().unwrap());
    let u64_at = |o: usize| u64::from_le_bytes(block[o..o + 8].try_into().unwrap());
    let mut label = [0u8; 64];
    label.copy_from_slice(&block[56..120]);
    let label_len = label.iter().position(|&b| b == 0).unwrap_or(64);
    Some((u32_at(20), RawDevice {
        device_id: u32_at(16),
        sectors: u64_at(40),
        flags: u32_at(48),
        block_size: u32_at(52),
        label,
        label_len,
    }))
}

/// List raw removable device `index` (0-based). Returns
/// (total devices, device), or None if there is no such device.
/// Listing rescans USB, so a stick plugged in after boot is found.
pub fn raw_device_list(index: u32) -> Option<(u32, RawDevice)> {
    raw_device_op(0, index, 0, 0, 0, 0)
}

/// Diagnostic line `index` from the kernel (USB enumeration
/// failures): (total lines, line), or None if there are none.
pub fn raw_diag_list(index: u32) -> Option<(u32, alloc::string::String)> {
    let (total, device) = raw_device_op(4, index, 0, 0, 0, 0)?;
    Some((total, device.label_str().into()))
}

/// Read 512-byte sectors from a listed raw device into `buf`
/// (length must be a multiple of 512, at most 64 KiB per call).
pub fn raw_device_read(device_id: u32, lba: u64, buf: &mut [u8]) -> bool {
    if buf.is_empty() || buf.len() % 512 != 0 || buf.len() > 128 * 512 {
        return false;
    }
    raw_device_op(1, 0, device_id, (buf.len() / 512) as u32, lba, buf.as_mut_ptr() as u64)
        .is_some()
}

/// Write 512-byte sectors to a listed raw device from `buf`.
pub fn raw_device_write(device_id: u32, lba: u64, buf: &[u8]) -> bool {
    if buf.is_empty() || buf.len() % 512 != 0 || buf.len() > 128 * 512 {
        return false;
    }
    raw_device_op(2, 0, device_id, (buf.len() / 512) as u32, lba, buf.as_ptr() as u64)
        .is_some()
}

/// Flush a listed raw device's write cache.
pub fn raw_device_flush(device_id: u32) -> bool {
    raw_device_op(3, 0, device_id, 0, 0, 0).is_some()
}

/// Bump allocator over the program heap (top 512 KiB of the
/// program region, mapped zeroed by the loader). Deallocation is
/// a no-op; the heap resets on every program run. This lets
/// transients use alloc (String/Vec via cpm64-util).
pub const PROGRAM_HEAP_BASE: usize = 0x480000;
pub const PROGRAM_HEAP_SIZE: usize = 512 * 1024;

struct BumpAlloc {
    next: core::sync::atomic::AtomicUsize,
}

unsafe impl core::alloc::GlobalAlloc for BumpAlloc {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        use core::sync::atomic::Ordering;
        let align = layout.align().max(8);
        let mut cur = self.next.load(Ordering::Relaxed);
        loop {
            let aligned = (cur + align - 1) & !(align - 1);
            let end = aligned.saturating_add(layout.size());
            if end > PROGRAM_HEAP_BASE + PROGRAM_HEAP_SIZE {
                return core::ptr::null_mut();
            }
            match self.next.compare_exchange_weak(
                cur,
                end,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return aligned as *mut u8,
                Err(actual) => cur = actual,
            }
        }
    }
    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: core::alloc::Layout) {}
}

#[global_allocator]
static ALLOCATOR: BumpAlloc = BumpAlloc {
    next: core::sync::atomic::AtomicUsize::new(PROGRAM_HEAP_BASE),
};

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    print_str("\r\nProgram error (internal fault; please report the command)\r\n");
    exit(1);
}

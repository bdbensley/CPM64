#![no_std]
#![no_main]

use core::fmt::Write as _;
use cpm64_sys::*;

/// Fixed-buffer writer so the demo can use core::fmt without alloc.
struct Buf {
    bytes: [u8; 1024],
    len: usize,
}

impl core::fmt::Write for Buf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.bytes.len() - self.len);
        self.bytes[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

fn mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

/// Demo: call BDOS function 100 (get memory information) through
/// cpm64-sys and print what the OS reports.
#[no_mangle]
pub extern "C" fn main() -> i32 {
    let Some(info) = get_memory_info() else {
        print_str("MEMINFO: BDOS function 100 not available\r\n");
        return 1;
    };
    let mut out = Buf { bytes: [0; 1024], len: 0 };
    let _ = write!(
        out,
        "CPM64 memory information (BDOS function 100, layout v{})\r\n\
         Total usable RAM:    {} MiB ({} bytes)\r\n\
         Allocator pool:      {} MiB\r\n\
         Free RAM (estimate): {} MiB\r\n\
         Kernel heap:         {} MiB, {} MiB free\r\n\
         Program base/entry:  {:#x} / {:#x}\r\n\
         Max program image:   {} bytes (region {} bytes)\r\n\
         Stack:               {:#x}..{:#x} ({} bytes)\r\n\
         Page size:           {} bytes\r\n",
        info.version,
        mib(info.total_usable_ram),
        info.total_usable_ram,
        mib(info.allocator_ram),
        mib(info.free_ram_estimate),
        mib(info.kernel_heap_size),
        mib(info.kernel_heap_free),
        info.program_base,
        info.program_entry,
        info.program_max_image_size,
        info.program_region_size,
        info.stack_base,
        info.stack_top,
        info.stack_size,
        info.page_size,
    );
    // print_str takes &str and $-terminates a copy (max 254 chars),
    // so print line by line.
    let text = core::str::from_utf8(&out.bytes[..out.len]).unwrap_or("");
    for line in text.split_inclusive('\n') {
        print_str(line);
    }
    0
}

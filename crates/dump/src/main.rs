//! DUMP — hex dump a file.
//! In tribute to Gary Kildall (1942-1994), creator of CP/M.
//! By Brett Bensley and Mark Bensley.
#![no_std]
#![no_main]
extern crate alloc;
use alloc::string::String;
use cpm64_sys::*;
use cpm64_util::*;

#[no_mangle]
pub extern "C" fn main() -> i32 {
    let mut arg_buf = [0u8; 128];
    let n = args(&mut arg_buf);
    let arg_str = String::from_utf8_lossy(&arg_buf[..n]).into_owned();
    let arg_str = arg_str.trim();
    if arg_str.is_empty() || arg_str == "?" || arg_str.eq_ignore_ascii_case("HELP") {
        print_banner("DUMP", "hex dump a file");
        print_str("Usage: DUMP [d:]file\r\n");
        print_str(SUPPORT);
        print_str("\r\n");
        return 0;
    }
    let Some(spec) = parse_filespec(arg_str) else {
        print_str("DUMP: cannot parse filespec\r\n");
        return 1;
    };
    let mut buf = alloc::vec![0u8; 512 * 1024];
    let Some(total) = read_file(&spec, &mut buf) else {
        print_str("DUMP: file not found: ");
        print_str(&spec.display());
        print_str("\r\n");
        return 1;
    };
    print_str(&spec.display());
    print_str(" (");
    print_u64(total as u64);
    print_str(" bytes, record-rounded)\r\n");
    let mut off = 0;
    while off < total {
        let end = (off + 16).min(total);
        print_str(&dump_line(off, &buf[off..end]));
        print_str("\r\n");
        off = end;
    }
    0
}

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
    // Streaming: no whole-file buffer (512 KiB alloc panicked in v0.4.1).
    let Some(total) = file_size(&spec) else {
        print_str("DUMP: file not found: ");
        print_str(&spec.display());
        print_str("\r\n");
        return 1;
    };
    print_str(&spec.display());
    print_str(" (");
    print_u64(total);
    print_str(" bytes, record-rounded)\r\n");
    let Some(mut reader) = FileReader::open(&spec) else {
        print_str("DUMP: cannot open file\r\n");
        return 1;
    };
    let mut buf = [0u8; 128];
    let mut off = 0usize;
    loop {
        let n = reader.read(&mut buf);
        if n == 0 {
            break;
        }
        let mut i = 0;
        while i < n {
            let end = (i + 16).min(n);
            print_str(&dump_line(off + i, &buf[i..end]));
            print_str("\r\n");
            i = end;
        }
        off += n;
    }
    reader.close();
    0
}

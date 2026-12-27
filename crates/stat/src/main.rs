//! STAT — drive and file status for CPM64.
//! In tribute to Gary Kildall (1942-1994), creator of CP/M.
//! By Brett Bensley and Mark Bensley.
#![no_std]
#![no_main]
extern crate alloc;
use alloc::string::String;
use cpm64_sys::*;
use cpm64_util::*;

fn help() {
    print_banner("STAT", "drive and file status");
    print_str("Usage:\r\n");
    print_str("  STAT            all drives: free/used space\r\n");
    print_str("  STAT B:         one drive in detail\r\n");
    print_str("  STAT *.TXT      file sizes (records and bytes)\r\n");
    print_str("  STAT B:*.TXT    files on drive B:\r\n");
    print_str(SUPPORT);
    print_str("\r\n");
}

fn show_drive(drive: u8) -> bool {
    let Some(info) = get_drive_info(Some(drive)) else {
        return false;
    };
    print_char(b'A' + drive);
    print_str(": ");
    print_str(info.kind_label());
    if info.read_only {
        print_str(" (read-only)");
    }
    print_str("\r\n   Capacity ");
    print_str(&human_size(info.capacity_bytes));
    print_str(", used ");
    print_str(&human_size(info.used_bytes));
    print_str(", free ");
    print_str(&human_size(info.free_bytes));
    print_str(" (");
    print_u64(info.free_bytes / 1024);
    print_str("K free)\r\n   Directory ");
    print_u64(info.dir_entries_used as u64);
    print_str(" of ");
    print_u64(info.dir_entries_total as u64);
    print_str(" entries, block ");
    print_u64(info.block_size as u64);
    print_str(" bytes, user ");
    print_u64(info.user as u64);
    print_str("\r\n");
    true
}

fn show_files(spec: &Filespec) -> i32 {
    let mut pattern = Fcb::from_filespec(spec);
    let mut entry = search_first(&mut pattern);
    let mut count = 0u64;
    let mut total_records = 0u64;
    print_str("  Records   Bytes  Name\r\n");
    while let Some(e) = entry {
        if e.extent == 0 {
            let mut buf = [0u8; 16];
            let n = e.filename(&mut buf);
            let name = String::from_utf8_lossy(&buf[..n]).into_owned();
            let Some(mut f) = parse_filespec(&name) else {
                entry = search_next();
                continue;
            };
            f.drive = spec.drive;
            let mut fcb = Fcb::from_filespec(&f);
            let records = fcb.compute_size_records().unwrap_or(0) as u64;
            print_str("  ");
            print_u64(records);
            print_str("   ");
            print_u64(records * 128);
            print_str("  ");
            print_str(&f.display());
            print_str("\r\n");
            count += 1;
            total_records += records;
        }
        entry = search_next();
    }
    if count == 0 {
        print_str("STAT: no files match\r\n");
        return 1;
    }
    print_u64(count);
    print_str(" file(s), ");
    print_u64(total_records);
    print_str(" records (");
    print_str(&human_size(total_records * 128));
    print_str(")\r\n");
    0
}

#[no_mangle]
pub extern "C" fn main() -> i32 {
    let mut arg_buf = [0u8; 128];
    let n = args(&mut arg_buf);
    let arg_str = String::from_utf8_lossy(&arg_buf[..n]).into_owned();
    let arg_str = arg_str.trim();
    if arg_str == "?" || arg_str.eq_ignore_ascii_case("HELP") {
        help();
        return 0;
    }
    if arg_str.is_empty() {
        print_banner("STAT", "drive and file status");
        let mut any = false;
        for drive in 0..26u8 {
            if get_drive_info(Some(drive)).is_some() {
                show_drive(drive);
                any = true;
            }
        }
        if !any {
            print_str("STAT: no drives\r\n");
            return 1;
        }
        return 0;
    }
    // Bare drive "B:" -> drive detail; otherwise filespec sizes.
    let bytes = arg_str.as_bytes();
    if bytes.len() == 2 && bytes[1] == b':' {
        let d = bytes[0].to_ascii_uppercase();
        if d.is_ascii_uppercase() && show_drive(d - b'A') {
            return 0;
        }
        print_str("STAT: drive not present\r\n");
        return 1;
    }
    match parse_filespec(arg_str) {
        Some(spec) => show_files(&spec),
        None => {
            print_str("STAT: cannot parse. Try STAT HELP\r\n");
            1
        }
    }
}

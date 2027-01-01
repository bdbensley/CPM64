//! CPM64 Host implementation for BASIC, shared by the BASIC
//! transient and the BASICRT compiled-program runtime.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use cpm64_basic::Host;
use cpm64_sys::*;
use cpm64_util::*;

pub struct CpmHost;

pub fn print_long(s: &str) {
    // print_str prints any length, `$` included (it works around
    // BDOS 9's `$` terminator), so no chunking is needed here.
    print_str(s);
}

fn spec_for(name: &str) -> Option<Filespec> {
    parse_filespec(name.trim())
}

impl Host for CpmHost {
    fn print(&mut self, s: &str) {
        print_long(s);
    }
    fn read_line(&mut self) -> String {
        let mut buf = [0u8; 255];
        let n = read_line(&mut buf);
        print_str("\r\n");
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
    fn read_file(&mut self, name: &str) -> Option<Vec<u8>> {
        let spec = spec_for(name)?;
        let mut reader = FileReader::open(&spec)?;
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = reader.read(&mut chunk);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
            if out.len() > 256 * 1024 {
                break;
            }
        }
        reader.close();
        Some(out)
    }
    fn write_file(&mut self, name: &str, data: &[u8]) -> bool {
        let Some(spec) = spec_for(name) else { return false };
        let mut writer = match FileWriter::create(&spec) {
            Some(w) => w,
            None => return false,
        };
        writer.write(data) && writer.finish()
    }
    fn delete_file(&mut self, name: &str) -> bool {
        let Some(spec) = spec_for(name) else { return false };
        delete_file(&spec)
    }
    fn bdos(&mut self, func: i64, arg: i64) -> i64 {
        if !(0..=255).contains(&func) {
            return -1;
        }
        let r = bdos(func as u64, arg as u64, 0);
        // Functions whose answer lives in HL return HL; the rest
        // return the A register, as classic BASIC BDOS calls did.
        match func {
            12 | 24 | 29 => result_hl32(r) as i64,
            _ => result_a(r) as i64,
        }
    }
    fn color(&mut self, fg: &str, bg: Option<&str>) -> bool {
        let Some(fg) = color_by_name(fg) else { return false };
        let bg_rgb = match bg {
            Some(name) => match color_by_name(name) {
                Some(c) => c.rgb,
                None => return false,
            },
            None => get_console_colors().map(|(_, b)| b).unwrap_or(DEFAULT_BG),
        };
        set_console_colors(fg.rgb, bg_rgb).is_some()
    }
    fn font(&mut self, n: i64) -> bool {
        (1..=4).contains(&n) && set_font_scale(n as u32).is_some()
    }
    fn cls(&mut self) {
        clear_screen();
    }
}

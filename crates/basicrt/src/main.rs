//! BASICRT — runtime stub for compiled CPM64 BASIC programs.
//!
//! In the tradition of BASIC-E by Gordon Eubanks, its original
//! author. CPM64 implementation by Brett Bensley and Mark Bensley;
//! independent work, not affiliated with or endorsed by Gordon
//! Eubanks.
//!
//! COMPILE (in BASIC) writes this stub padded to RUNTIME_PAD with
//! the program's bytecode appended; running the result executes
//! the bytecode standalone, no BASIC needed. Seeded on the disk
//! as BASICRT; not meant to be run by itself.
#![no_std]
#![no_main]
extern crate alloc;

#[path = "../../basic/src/host.rs"]
mod host;

use alloc::format;
use cpm64_basic::{run_bytecode, Bytecode, BYTECODE_ADDR};
use cpm64_sys::*;
use host::{print_long, CpmHost};

#[no_mangle]
pub extern "C" fn main() -> i32 {
    // Bytecode sits at a fixed address; the slice runs to the
    // program heap base and the format is self-describing.
    let len = 0x480000usize - BYTECODE_ADDR;
    let bytes = unsafe { core::slice::from_raw_parts(BYTECODE_ADDR as *const u8, len) };
    match Bytecode::from_bytes(bytes) {
        Ok(bc) => {
            let mut host = CpmHost;
            match run_bytecode(&mut host, &bc) {
                Ok(()) => 0,
                Err(e) => {
                    print_long(&format!("\r\nError: {e}\r\n"));
                    1
                }
            }
        }
        Err(_) => {
            print_str("BASICRT runtime: no compiled BASIC program attached.\r\n");
            print_str("Use BASIC COMPILE file.BAS to make one.\r\n");
            print_str("In the tradition of BASIC-E by Gordon Eubanks, its original author.\r\n");
            1
        }
    }
}

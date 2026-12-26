//! PIP — Peripheral Interchange Program for CPM64.
//! In tribute to Gary Kildall (1942-1994), creator of CP/M.
//! By Brett Bensley and Mark Bensley.
#![no_std]
#![no_main]
extern crate alloc;
use alloc::string::String;
use alloc::vec::Vec;
use cpm64_sys::*;
use cpm64_util::*;

fn help() {
    print_banner("PIP", "Peripheral Interchange Program (copy files)");
    print_str("Usage: PIP dest=src[,src...] [options]\r\n");
    print_str("  PIP B:=A:*.TXT        copy matching files to B:\r\n");
    print_str("  PIP NEW.TXT=OLD.TXT   copy one file\r\n");
    print_str("  PIP CON:=README.TXT   type file to console\r\n");
    print_str("  PIP LST:=README.TXT   send file to list device\r\n");
    print_str("  PIP ALL.TXT=A.TXT,B.TXT  concatenate\r\n");
    print_str("  PIP NOTES.TXT=CON:    type from keyboard, ^Z line ends\r\n");
    print_str("Options: [T] text (stop at ^Z)  [V] verify after write\r\n");
    print_str("Binary-safe by default.\r\n");
    print_str(SUPPORT);
    print_str("\r\n");
}

fn expand(spec: &Filespec) -> Vec<Filespec> {
    if !spec.has_wildcards() {
        return alloc::vec![spec.clone()];
    }
    let mut out = Vec::new();
    let mut pattern = Fcb::from_filespec(spec);
    let mut entry = search_first(&mut pattern);
    while let Some(e) = entry {
        if e.extent == 0 {
            let mut buf = [0u8; 16];
            let n = e.filename(&mut buf);
            let name = String::from_utf8_lossy(&buf[..n]).into_owned();
            if let Some(mut f) = parse_filespec(&name) {
                f.drive = spec.drive;
                out.push(f);
            }
        }
        entry = search_next();
    }
    out
}

fn read_source(ep: &PipEndpoint, text: bool) -> Option<Vec<u8>> {
    match ep {
        PipEndpoint::Device("CON") => {
            print_str("Type input, end with ^Z on its own line:\r\n");
            let mut data = Vec::new();
            loop {
                let mut buf = [0u8; 128];
                let n = read_line(&mut buf);
                if n == 1 && buf[0] == 0x1A {
                    break;
                }
                data.extend_from_slice(&buf[..n]);
                data.extend_from_slice(b"\r\n");
            }
            Some(data)
        }
        PipEndpoint::Device(_) => None,
        PipEndpoint::File(spec) => {
            let mut buf = alloc::vec![0u8; 512 * 1024];
            let n = read_file(spec, &mut buf)?;
            buf.truncate(n);
            if text {
                if let Some(pos) = buf.iter().position(|&b| b == 0x1A) {
                    buf.truncate(pos);
                }
            }
            Some(buf)
        }
    }
}

fn write_dest(ep: &PipEndpoint, data: &[u8], text: bool) -> bool {
    match ep {
        PipEndpoint::Device("CON") => {
            for &b in data {
                if text && b == 0x1A { break; }
                print_char(b);
            }
            true
        }
        PipEndpoint::Device("LST") => {
            for &b in data {
                if text && b == 0x1A { break; }
                list_out(b);
            }
            true
        }
        PipEndpoint::Device("NUL") => true,
        PipEndpoint::Device(_) => false,
        PipEndpoint::File(spec) => write_file(spec, data),
    }
}

fn verify(dest: &PipEndpoint, data: &[u8]) -> bool {
    if let PipEndpoint::File(spec) = dest {
        let mut buf = alloc::vec![0u8; 512 * 1024];
        match read_file(spec, &mut buf) {
            Some(n) => buf[..n.min(data.len())] == data[..n.min(data.len())],
            None => false,
        }
    } else {
        true
    }
}

#[no_mangle]
pub extern "C" fn main() -> i32 {
    let mut arg_buf = [0u8; 128];
    let n = args(&mut arg_buf);
    let arg_str = String::from_utf8_lossy(&arg_buf[..n]).into_owned();
    let arg_str = arg_str.trim();
    if arg_str.is_empty() || arg_str == "?" || arg_str.eq_ignore_ascii_case("HELP") {
        help();
        return 0;
    }
    let Some(cmd) = parse_pip(arg_str) else {
        print_str("PIP: cannot parse. Try PIP HELP\r\n");
        return 1;
    };
    let dest_is_drive = matches!(&cmd.dest, PipEndpoint::File(f) if f.has_wildcards());
    let mut failures = 0;
    if dest_is_drive {
        let dest_drive = match &cmd.dest {
            PipEndpoint::File(f) => f.drive,
            _ => None,
        };
        for src in &cmd.sources {
            let files = match src {
                PipEndpoint::File(spec) => expand(spec),
                _ => {
                    print_str("PIP: device source needs a file destination\r\n");
                    failures += 1;
                    continue;
                }
            };
            if files.is_empty() {
                print_str("PIP: no files match\r\n");
                failures += 1;
            }
            for file in files {
                let mut dest = file.clone();
                dest.drive = dest_drive;
                let dest_ep = PipEndpoint::File(dest);
                match read_source(&PipEndpoint::File(file.clone()), cmd.text) {
                    Some(data) if write_dest(&dest_ep, &data, cmd.text) => {
                        print_str(&file.display());
                        print_str(" -> ");
                        if let PipEndpoint::File(d) = &dest_ep {
                            print_str(&d.display());
                        }
                        print_str(" (");
                        print_u64(data.len() as u64);
                        print_str(" bytes)\r\n");
                        if cmd.verify && !verify(&dest_ep, &data) {
                            print_str("PIP: verify FAILED\r\n");
                            failures += 1;
                        }
                    }
                    _ => {
                        print_str("PIP: copy failed for ");
                        print_str(&file.display());
                        print_str("\r\n");
                        failures += 1;
                    }
                }
            }
        }
    } else {
        let mut all: Vec<u8> = Vec::new();
        for src in &cmd.sources {
            let files: Vec<PipEndpoint> = match src {
                PipEndpoint::File(spec) => {
                    expand(spec).into_iter().map(PipEndpoint::File).collect()
                }
                dev => alloc::vec![dev.clone()],
            };
            if files.is_empty() {
                print_str("PIP: no files match\r\n");
                failures += 1;
            }
            for f in &files {
                match read_source(f, cmd.text) {
                    Some(data) => all.extend_from_slice(&data),
                    None => {
                        print_str("PIP: cannot read source\r\n");
                        failures += 1;
                    }
                }
            }
        }
        if failures == 0 {
            if write_dest(&cmd.dest, &all, cmd.text) {
                print_str("PIP: ");
                print_u64(all.len() as u64);
                print_str(" bytes copied\r\n");
                if cmd.verify {
                    if verify(&cmd.dest, &all) {
                        print_str("PIP: verify OK\r\n");
                    } else {
                        print_str("PIP: verify FAILED\r\n");
                        failures += 1;
                    }
                }
            } else {
                print_str("PIP: cannot write destination\r\n");
                failures += 1;
            }
        }
    }
    if failures > 0 { 1 } else { 0 }
}

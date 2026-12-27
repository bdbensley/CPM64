//! ED — classic CP/M line editor, included for fun and history.
//! In tribute to Gary Kildall (1942-1994), creator of CP/M.
//! By Brett Bensley and Mark Bensley.
#![no_std]
#![no_main]
extern crate alloc;
use alloc::string::String;
use cpm64_sys::*;
use cpm64_util::*;

fn help() {
    print_str("ED commands (classic CP/M, friendly subset):\r\n");
    print_str("  #T  type all lines      nT type n lines from here\r\n");
    print_str("  nL  move forward n      -nL move back n\r\n");
    print_str("  n   go to line n        Enter = next line\r\n");
    print_str("  I   insert lines (end with ^Z alone on a line)\r\n");
    print_str("  nK  kill n lines here   Ftext find text\r\n");
    print_str("  S/old/new/  substitute  E end (save)  Q quit (no save)\r\n");
    print_str("  H   this help\r\n");
}

fn type_lines(buf: &EdBuffer, count: usize) {
    let start = buf.cp;
    let end = start.saturating_add(count).min(buf.lines.len());
    for i in start..end {
        print_u64((i + 1) as u64);
        print_str(": ");
        print_str(&buf.lines[i]);
        print_str("\r\n");
    }
    if start >= buf.lines.len() {
        print_str("(end of file)\r\n");
    }
}

#[no_mangle]
pub extern "C" fn main() -> i32 {
    let mut arg_buf = [0u8; 128];
    let n = args(&mut arg_buf);
    let arg_str = String::from_utf8_lossy(&arg_buf[..n]).into_owned();
    let arg_str = arg_str.trim();
    print_banner("ED", "classic line editor (for fun and history)");
    if arg_str.is_empty() || arg_str == "?" || arg_str.eq_ignore_ascii_case("HELP") {
        print_str("Usage: ED [d:]file\r\n");
        help();
        print_str(SUPPORT);
        print_str("\r\n");
        return 0;
    }
    let Some(spec) = parse_filespec(arg_str) else {
        print_str("ED: cannot parse filespec\r\n");
        return 1;
    };
    // Cap well inside the program heap: v0.4.1 allocated 256 KiB
    // against a 256 KiB heap and panicked before the first prompt.
    const ED_MAX_FILE: u64 = 128 * 1024;
    if let Some(size) = file_size(&spec) {
        if size > ED_MAX_FILE {
            print_str("ED: file too large to edit (over 128K): ");
            print_str(&spec.display());
            print_str("\r\n");
            return 1;
        }
    }
    let mut raw = alloc::vec![0u8; ED_MAX_FILE as usize];
    let mut buffer = match read_file(&spec, &mut raw) {
        Some(n) => {
            let text = String::from_utf8_lossy(&raw[..n]).into_owned();
            print_str("Editing ");
            print_str(&spec.display());
            print_str("\r\n");
            EdBuffer::from_text(&text)
        }
        None => {
            print_str("New file ");
            print_str(&spec.display());
            print_str("\r\n");
            EdBuffer::default()
        }
    };
    print_u64(buffer.lines.len() as u64);
    print_str(" line(s). H for help, E to save and exit.\r\n");

    loop {
        print_char(b'*');
        let mut line_buf = [0u8; 128];
        let n = read_line(&mut line_buf);
        let line = String::from_utf8_lossy(&line_buf[..n]).into_owned();
        match parse_ed_command(&line) {
            Some(EdCommand::Type(count)) => type_lines(&buffer, count),
            Some(EdCommand::Move(delta)) => {
                buffer.move_cp(delta);
                print_str("Line ");
                print_u64((buffer.cp + 1) as u64);
                print_str("\r\n");
            }
            Some(EdCommand::Goto(n)) => {
                buffer.cp = n.saturating_sub(1).min(buffer.lines.len());
                type_lines(&buffer, 1);
            }
            Some(EdCommand::Insert) => {
                print_str("Inserting; ^Z alone ends:\r\n");
                loop {
                    let mut b = [0u8; 128];
                    let m = read_line(&mut b);
                    if m == 1 && b[0] == 0x1A {
                        break;
                    }
                    buffer.insert(String::from_utf8_lossy(&b[..m]).into_owned());
                }
            }
            Some(EdCommand::Kill(count)) => {
                let done = buffer.delete(count);
                print_u64(done as u64);
                print_str(" line(s) killed\r\n");
            }
            Some(EdCommand::Find(needle)) => match buffer.find(&needle) {
                Some(n) => {
                    print_str("Found at line ");
                    print_u64(n as u64);
                    print_str("\r\n");
                    type_lines(&buffer, 1);
                }
                None => print_str("Not found\r\n"),
            },
            Some(EdCommand::Substitute(old, new)) => {
                match buffer.substitute(&old, &new) {
                    Some(n) => {
                        print_str("Changed line ");
                        print_u64(n as u64);
                        print_str("\r\n");
                        type_lines(&buffer, 1);
                    }
                    None => print_str("Not found\r\n"),
                }
            }
            Some(EdCommand::Help) => help(),
            Some(EdCommand::End) => {
                // Classic ED keeps a .BAK of the original.
                let mut bak = spec.clone();
                bak.ext = "BAK".into();
                if let Some(n) = read_file(&spec, &mut raw) {
                    let _ = write_file(&bak, &raw[..n]);
                }
                if write_file(&spec, buffer.to_text().as_bytes()) {
                    print_str("Saved ");
                    print_str(&spec.display());
                    print_str("\r\n");
                    return 0;
                }
                print_str("ED: cannot write file\r\n");
                return 1;
            }
            Some(EdCommand::Quit) => {
                print_str("Quit, no save\r\n");
                return 0;
            }
            None => print_str("? (H for help)\r\n"),
        }
    }
}

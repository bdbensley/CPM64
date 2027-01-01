//! CCP (Console Command Processor) for the native 64-bit CP/M OS.
//!
//! The CCP is the command-line shell. It is generic over a [`System`]
//! trait (implemented by the kernel on top of the BDOS), so it can be
//! host-tested with a fake system.
//!
//! Built-ins: DIR, ERA, REN, TYPE (stops at ^Z, sanitises
//! control/high-bit bytes, pages every 22 lines with --More--,
//! Ctrl-C/Escape breaks out), SAVE, USER, DRIVES,
//! FORMAT (`FORMAT d:`, asks for confirmation before erasing),
//! USB (rescan/report USB devices), INSTALL (list raw disks /
//! install onto an internal disk, typed ERASE confirmation),
//! drive switching (`B:`), and
//! BYE / SHUTDOWN (clean shutdown: sync drives, power off).
//! Anything else is run as a native program: the name as given,
//! then `<name>.BIN`. Drive letters run A:-Z:; switching to a
//! drive that is not installed reports `No drive X:` and leaves
//! the current drive unchanged. Drive prefixes on file arguments
//! (`DIR B:`, `TYPE B:FILE.TXT`, `B:HELLO`) act on that drive
//! without changing the current one.
//!
//! Programs are stored without an extension (e.g. `HELLO`) or as
//! `.BIN` (e.g. `HELLO.BIN`). Unknown commands print `?<cmd>` like
//! real CP/M.

#![no_std]

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

/// Error running a program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramError {
    NotFound,
    LoadFailed,
}

/// What the CCP should do after a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CcpAction {
    Continue,
    Exit,
}

/// The OS services the CCP needs. The kernel implements this on top of
/// the BDOS (file ops) and the program loader (run_program/save_memory).
pub trait System {
    fn print_str(&mut self, s: &str);
    fn print_char(&mut self, ch: u8);
    /// Print a run of bytes at once. The kernel override batches
    /// console output so TYPE scrolls/blits once per file instead
    /// of once per line (v0.4.3 fast scrolling).
    fn print_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.print_char(b);
        }
    }
    /// Read a line from the console (backspace + echo handled), without
    /// the trailing CR. Returns the number of bytes placed in `buf`.
    fn read_line(&mut self, buf: &mut [u8]) -> usize;
    /// Non-blocking key check: one waiting key byte, or None.
    /// TYPE polls this between chunks/lines so Ctrl-C (0x03) or
    /// Escape (0x1B) breaks out of a long file. The default never
    /// reports a key, so existing implementors compile unchanged
    /// (TYPE then breaks only at its --More-- prompts).
    fn poll_key(&mut self) -> Option<u8> {
        None
    }
    /// Blocking read of one key byte, without echo. TYPE's
    /// --More-- prompt waits on this (Space/Enter continue,
    /// Q/Escape/Ctrl-C stop). The default reads a whole line and
    /// returns its first byte (CR for an empty line, i.e. Enter),
    /// so existing implementors compile unchanged.
    fn wait_key(&mut self) -> u8 {
        let mut buf = [0u8; 128];
        let n = self.read_line(&mut buf);
        if n > 0 {
            buf[0]
        } else {
            b'\r'
        }
    }
    /// List files matching `pattern` (None = "*.*") on `drive`
    /// (None = current). Returns the filenames found.
    fn dir(&mut self, drive: Option<u8>, pattern: Option<&str>) -> Vec<String>;
    /// Delete files matching `pattern` on `drive`. Returns the count.
    fn delete(&mut self, drive: Option<u8>, pattern: &str) -> usize;
    /// Rename `old` to `new` on `drive`.
    fn rename(&mut self, drive: Option<u8>, old: &str, new: &str) -> Result<(), ()>;
    /// Read a whole file. None if not found.
    fn read_file(&mut self, drive: Option<u8>, name: &str) -> Option<Vec<u8>>;
    /// Write (create/replace) a whole file.
    fn write_file(&mut self, drive: Option<u8>, name: &str, data: &[u8]) -> Result<(), ()>;
    fn current_disk(&self) -> u8;
    /// Select a drive (0 = A, ..., 25 = Z). Returns false if the
    /// drive is not installed or cannot be logged in; the current
    /// drive is unchanged then.
    fn set_disk(&mut self, disk: u8) -> bool;
    /// One-line description of a drive slot for the DRIVES command
    /// (backing store + login state), or None if the slot is empty.
    fn drive_line(&mut self, drive: u8) -> Option<String>;
    fn user(&self) -> u8;
    fn set_user(&mut self, user: u8);
    /// Load and run a native program from `drive` (None = current);
    /// `args` is the command tail.
    fn run_program(&mut self, drive: Option<u8>, name: &str, args: &str) -> Result<(), ProgramError>;
    /// SAVE: write `pages` * 256 bytes starting at the program load
    /// address into `name` on `drive`.
    fn save_memory(&mut self, pages: u8, drive: Option<u8>, name: &str) -> Result<(), ()>;
    /// FORMAT: erase `drive` (0 = A, ..., 25 = Z) and write a fresh
    /// empty filesystem. The CCP warns the user and asks for
    /// confirmation before calling this. On error, return a one-line
    /// message WITHOUT a trailing CRLF; the CCP prints it followed
    /// by CRLF. The default implementation reports FORMAT as
    /// unsupported, so existing implementors compile unchanged.
    fn format_drive(&mut self, _drive: u8) -> Result<(), String> {
        Err("FORMAT not supported".to_string())
    }
    /// USB: rescan/report USB devices. Return one string per line
    /// to print, WITHOUT trailing CRLF (the CCP appends CRLF to
    /// each line); an empty vec prints nothing. The default
    /// implementation reports no USB support, so existing
    /// implementors compile unchanged.
    fn usb_command(&mut self) -> Vec<String> {
        vec!["No USB support".to_string()]
    }
    /// INSTALL with no argument: lines listing the install source
    /// and the numbered raw disks (no trailing CRLF per line).
    fn install_list(&mut self) -> Vec<String> {
        vec!["INSTALL not supported".to_string()]
    }
    /// Validate install target `n` (1-based, as listed). Ok is the
    /// target description to show in the ERASE warning; Err is a
    /// one-line message (no CRLF) explaining the refusal.
    fn install_target(&mut self, _n: u32) -> Result<String, String> {
        Err("INSTALL not supported".to_string())
    }
    /// Execute the install onto disk `n` (already confirmed).
    /// Returns report lines (no trailing CRLF per line).
    fn install_execute(&mut self, _n: u32) -> Vec<String> {
        vec!["INSTALL not supported".to_string()]
    }
    /// Shut the machine down (BYE).
    fn exit(&mut self);
}

/// Parse an optional drive prefix ("B:") off the front of `s`.
/// Returns (drive, rest). drive is 0-based (0 = A).
fn split_drive(s: &str) -> (Option<u8>, &str) {
    let b = s.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        let c = b[0];
        if c.is_ascii_alphabetic() {
            return (Some(c.to_ascii_uppercase() - b'A'), &s[2..]);
        }
    }
    (None, s)
}

/// Parse the FORMAT argument: "C:" or "C" (case-insensitive, the
/// whole tail and nothing else). Returns the 0-based drive number
/// (0 = A), or None if the argument is missing or invalid.
fn parse_format_drive(tail: &str) -> Option<u8> {
    let letter = match tail.trim().as_bytes() {
        [c] | [c, b':'] if c.is_ascii_alphabetic() => *c,
        _ => return None,
    };
    Some(letter.to_ascii_uppercase() - b'A')
}

/// Expand a `*` wildcard pattern into a `?` pattern for the BDOS.
/// "*" -> "????????", "*.TXT" -> "????????.TXT", "FOO.*" -> "FOO.???".
fn expand_pattern(pat: &str) -> String {
    let (name, ext) = match pat.split_once('.') {
        Some((n, e)) => (n, e),
        None => (pat, ""),
    };
    let expand = |part: &str, width: usize| -> String {
        if part == "*" {
            "?".repeat(width)
        } else if part.contains('*') {
            // "FO*" -> "FO??????"
            let mut out = String::new();
            for ch in part.chars() {
                if ch == '*' {
                    while out.len() < width {
                        out.push('?');
                    }
                } else {
                    out.push(ch);
                }
            }
            while out.len() < width {
                out.push(' ');
            }
            out.trim_end().to_string()
        } else {
            part.to_string()
        }
    };
    let n = expand(name, 8);
    let e = expand(ext, 3);
    if e.is_empty() {
        n
    } else {
        alloc::format!("{}.{}", n, e)
    }
}

pub struct Ccp<S: System> {
    pub sys: S,
}

impl<S: System> Ccp<S> {
    pub fn new(sys: S) -> Self {
        Self { sys }
    }

    /// Main loop. Never returns (exits via sys.exit()).
    pub fn run(&mut self) -> ! {
        loop {
            let disk = self.sys.current_disk();
            self.sys
                .print_str(&alloc::format!("{}>", (b'A' + disk) as char));
            let mut buf = [0u8; 128];
            let len = self.sys.read_line(&mut buf);
            let line = String::from_utf8_lossy(&buf[..len]).into_owned();
            if self.execute(&line) == CcpAction::Exit {
                self.sys.exit();
            }
        }
    }

    /// TYPE a file's bytes, safely and breakably:
    ///
    /// * stops at the CP/M end-of-text mark ^Z (0x1A); record
    ///   padding after it is never shown;
    /// * LF-only line endings become CRLF (an existing CRLF is
    ///   not doubled, a lone CR also ends a line);
    /// * tab is kept; every other control byte, DEL, and
    ///   high-bit byte is shown as `.` instead of going raw to
    ///   the console, so a binary file cannot wedge the display;
    /// * pages every 22 lines with a `--More--` prompt
    ///   (Space/Enter for the next page, Q/Escape/Ctrl-C to
    ///   stop; other keys are ignored), unless nothing but ^Z
    ///   padding remains;
    /// * polls for Ctrl-C/Escape after every line and every
    ///   512-byte chunk, so even one very long line can be
    ///   broken out of. Other keys polled mid-output are
    ///   discarded.
    fn type_data(&mut self, data: &[u8]) {
        const PAGE_LINES: usize = 22;
        const CHUNK: usize = 512;
        let mut out: Vec<u8> = Vec::new();
        let mut lines_on_page = 0usize;
        let mut after_cr = false;
        let mut stopped_at_more = false;
        let mut i = 0usize;
        'outer: while i < data.len() {
            let b = data[i];
            i += 1;
            match b {
                0x1A => break, // ^Z: CP/M end of text
                b'\r' | b'\n' => {
                    if b == b'\n' && after_cr {
                        after_cr = false;
                        continue; // second half of a CRLF
                    }
                    after_cr = b == b'\r';
                    out.extend_from_slice(b"\r\n");
                    lines_on_page += 1;
                    if !self.type_flush_poll(&mut out) {
                        break 'outer;
                    }
                    // Anything left to show? The LF half of this
                    // line's own CRLF does not count, nor does ^Z
                    // padding after it.
                    let rest = &data[i..];
                    let rest = if after_cr && rest.first() == Some(&b'\n') {
                        &rest[1..]
                    } else {
                        rest
                    };
                    let more_text =
                        rest.iter().take_while(|&&x| x != 0x1A).next().is_some();
                    if lines_on_page >= PAGE_LINES && more_text {
                        if !self.type_more() {
                            stopped_at_more = true;
                            break 'outer;
                        }
                        lines_on_page = 0;
                    }
                }
                b'\t' => {
                    after_cr = false;
                    out.push(b'\t');
                }
                0x20..=0x7E => {
                    after_cr = false;
                    out.push(b);
                }
                _ => {
                    // Other controls / DEL / high-bit: placeholder.
                    after_cr = false;
                    out.push(b'.');
                }
            }
            if out.len() >= CHUNK && !self.type_flush_poll(&mut out) {
                break;
            }
        }
        if !out.is_empty() {
            self.sys.print_bytes(&out);
        }
        // The --More-- stop path already ended its line; every
        // other ending gets the CRLF TYPE has always printed.
        if !stopped_at_more {
            self.sys.print_str("\r\n");
        }
    }

    /// Flush one TYPE chunk (batched, so the console scrolls and
    /// blits once per chunk) and poll the break keys. False means
    /// Ctrl-C or Escape was pressed: stop typing.
    fn type_flush_poll(&mut self, out: &mut Vec<u8>) -> bool {
        if !out.is_empty() {
            self.sys.print_bytes(out);
            out.clear();
        }
        !matches!(self.sys.poll_key(), Some(0x03) | Some(0x1B))
    }

    /// The --More-- prompt. True = show the next page (prompt
    /// erased), False = stop (prompt erased, line ended).
    fn type_more(&mut self) -> bool {
        self.sys.print_str("--More--");
        loop {
            match self.sys.wait_key() {
                b' ' | b'\r' | b'\n' => {
                    self.sys.print_str("\r        \r");
                    return true;
                }
                b'q' | b'Q' | 0x1B | 0x03 => {
                    self.sys.print_str("\r        \r\n");
                    return false;
                }
                _ => {} // ignore other keys, keep waiting
            }
        }
    }

    /// Execute one command line. Returns Exit for BYE.
    pub fn execute(&mut self, line: &str) -> CcpAction {
        let line = line.trim();
        if line.is_empty() {
            return CcpAction::Continue;
        }

        // Split into command word and the rest (the tail).
        let (cmd_word, tail) = match line.split_once(|c: char| c.is_whitespace()) {
            Some((w, t)) => (w, t.trim()),
            None => (line, ""),
        };
        let cmd = cmd_word.to_ascii_uppercase();

        // Drive switch: "B:" (a bare drive letter + colon, nothing else).
        if cmd.len() == 2 && cmd.ends_with(':') && cmd.as_bytes()[0].is_ascii_alphabetic() {
            let disk = cmd.as_bytes()[0] - b'A';
            if !self.sys.set_disk(disk) {
                self.sys
                    .print_str(&alloc::format!("No drive {}:\r\n", (b'A' + disk) as char));
            }
            return CcpAction::Continue;
        }

        match cmd.as_str() {
            "DIR" => {
                let (drive, pat) = split_drive(tail);
                let pattern = if pat.is_empty() {
                    None
                } else {
                    Some(expand_pattern(pat))
                };
                let files = self.sys.dir(drive, pattern.as_deref());
                // Classic CP/M DIR: 4 filenames per line.
                let mut col = 0;
                for f in &files {
                    self.sys.print_str(f);
                    self.sys.print_str("  ");
                    col += 1;
                    if col >= 4 {
                        self.sys.print_str("\r\n");
                        col = 0;
                    }
                }
                if col != 0 {
                    self.sys.print_str("\r\n");
                }
                if files.is_empty() {
                    self.sys.print_str("No files\r\n");
                }
            }
            "ERA" => {
                let (drive, pat) = split_drive(tail);
                if pat.is_empty() {
                    self.sys.print_str("No file specified\r\n");
                } else {
                    let pattern = expand_pattern(pat);
                    self.sys.delete(drive, &pattern);
                }
            }
            "REN" => {
                // REN [d:]new=[d:]old (both names on the same drive)
                match tail.split_once('=') {
                    Some((new, old)) => {
                        let (new_drive, new) = split_drive(new.trim());
                        let (old_drive, old) = split_drive(old.trim());
                        let drive = match (new_drive, old_drive) {
                            (Some(a), Some(b)) if a != b => {
                                self.sys.print_str("Rename must stay on one drive\r\n");
                                return CcpAction::Continue;
                            }
                            (Some(a), _) => Some(a),
                            (_, b) => b,
                        };
                        match self.sys.rename(drive, old, new) {
                            Ok(()) => {}
                            Err(()) => self.sys.print_str("File not found\r\n"),
                        }
                    }
                    None => self.sys.print_str("Usage: REN new=old\r\n"),
                }
            }
            "TYPE" => {
                let (drive, name) = split_drive(tail);
                if name.is_empty() {
                    self.sys.print_str("No file specified\r\n");
                } else {
                    match self.sys.read_file(drive, name) {
                        Some(data) => self.type_data(&data),
                        None => self.sys.print_str("File not found\r\n"),
                    }
                }
            }
            "SAVE" => {
                // SAVE <pages> [d:]file
                let (pages_s, rest) = match tail.split_once(|c: char| c.is_whitespace()) {
                    Some((p, r)) => (p, r.trim()),
                    None => (tail, ""),
                };
                match pages_s.parse::<u8>() {
                    Ok(pages) => {
                        let (drive, name) = split_drive(rest);
                        if name.is_empty() {
                            self.sys.print_str("No file specified\r\n");
                        } else {
                            match self.sys.save_memory(pages, drive, name) {
                                Ok(()) => {}
                                Err(()) => self.sys.print_str("Save failed\r\n"),
                            }
                        }
                    }
                    Err(_) => self.sys.print_str("Usage: SAVE <pages> file\r\n"),
                }
            }
            "DRIVES" => {
                // List the populated drive-table slots, A: through Z:.
                let current = self.sys.current_disk();
                let mut any = false;
                for drive in 0..26u8 {
                    if let Some(line) = self.sys.drive_line(drive) {
                        any = true;
                        let marker = if drive == current { " (current)" } else { "" };
                        self.sys.print_str(&alloc::format!(
                            "{}: {}{}\r\n",
                            (b'A' + drive) as char,
                            line,
                            marker
                        ));
                    }
                }
                if !any {
                    self.sys.print_str("No drives installed\r\n");
                }
            }
            "FORMAT" => match parse_format_drive(tail) {
                None => self.sys.print_str("Usage: FORMAT d:\r\n"),
                Some(drive) => {
                    let letter = (b'A' + drive) as char;
                    self.sys.print_str(&alloc::format!(
                        "FORMAT {}: will erase ALL files on drive {}:\r\n",
                        letter, letter
                    ));
                    self.sys.print_str("Are you sure? (Y/N) ");
                    let mut buf = [0u8; 128];
                    let len = self.sys.read_line(&mut buf);
                    let answer = String::from_utf8_lossy(&buf[..len]);
                    // Only an exact single "Y" (any case) proceeds.
                    if answer.trim().eq_ignore_ascii_case("y") {
                        match self.sys.format_drive(drive) {
                            Ok(()) => self.sys.print_str(&alloc::format!(
                                "Drive {}: formatted\r\n",
                                letter
                            )),
                            Err(msg) => {
                                self.sys.print_str(&msg);
                                self.sys.print_str("\r\n");
                            }
                        }
                    } else {
                        self.sys.print_str("Format cancelled\r\n");
                    }
                }
            },
            "USB" => {
                // One returned string per line; the CCP adds the
                // CRLF. An empty vec prints nothing.
                for line in self.sys.usb_command() {
                    self.sys.print_str(&line);
                    self.sys.print_str("\r\n");
                }
            }
            "INSTALL" => {
                if tail.is_empty() {
                    for line in self.sys.install_list() {
                        self.sys.print_str(&line);
                        self.sys.print_str("\r\n");
                    }
                } else {
                    match tail.parse::<u32>() {
                        Ok(n) if n >= 1 => match self.sys.install_target(n) {
                            Ok(description) => {
                                self.sys.print_str(&alloc::format!(
                                    "INSTALL will ERASE disk {}: {}\r\n",
                                    n, description
                                ));
                                self.sys.print_str(
                                    "ALL data on that disk will be destroyed.\r\n",
                                );
                                self.sys.print_str(&alloc::format!(
                                    "Type ERASE {} to confirm: ",
                                    n
                                ));
                                let mut buf = [0u8; 128];
                                let len = self.sys.read_line(&mut buf);
                                let answer = String::from_utf8_lossy(&buf[..len]);
                                let expected = alloc::format!("ERASE {}", n);
                                if answer.trim().eq_ignore_ascii_case(&expected) {
                                    for line in self.sys.install_execute(n) {
                                        self.sys.print_str(&line);
                                        self.sys.print_str("\r\n");
                                    }
                                } else {
                                    self.sys.print_str("Install cancelled\r\n");
                                }
                            }
                            Err(msg) => {
                                self.sys.print_str(&msg);
                                self.sys.print_str("\r\n");
                            }
                        },
                        _ => self.sys.print_str("Usage: INSTALL [n]\r\n"),
                    }
                }
            }
            "USER" => match tail.parse::<u8>() {
                Ok(n) if n <= 15 => self.sys.set_user(n),
                _ => self.sys.print_str("Usage: USER n (0-15)\r\n"),
            },
            "BYE" | "SHUTDOWN" => {
                return CcpAction::Exit;
            }
            _ => {
                // Try to run it as a program: the name as given, then
                // <name>.BIN. A drive prefix (B:HELLO) loads the
                // program from that drive; the current drive stays.
                // The tail is the program's arguments.
                let (drive, name) = split_drive(cmd_word);
                let args = tail;
                let result = self.sys.run_program(drive, name, args);
                let result = match result {
                    Err(ProgramError::NotFound) => {
                        let bin = alloc::format!("{}.BIN", name);
                        self.sys.run_program(drive, &bin, args)
                    }
                    other => other,
                };
                if result.is_err() {
                    self.sys.print_str(&alloc::format!("?{}\r\n", cmd_word));
                }
            }
        }
        CcpAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec;

    pub struct FakeSystem {
        pub output: Vec<u8>,
        pub input_lines: Vec<String>,
        /// Per-drive file maps (26 slots); `present` marks installed drives.
        pub drives: Vec<BTreeMap<String, Vec<u8>>>,
        pub present: [bool; 26],
        pub disk: u8,
        pub user: u8,
        pub ran: Vec<(String, String)>,
        pub exited: bool,
        /// bytes at the "program load address" (for SAVE).
        pub program_mem: Vec<u8>,
        /// Drives passed to format_drive, in call order.
        pub format_calls: Vec<u8>,
        /// If set, format_drive fails with this message (no CRLF).
        pub format_error: Option<String>,
        /// How many times usb_command was called.
        pub usb_calls: usize,
        /// Lines usb_command returns (no CRLF).
        pub usb_lines: Vec<String>,
        /// Targets passed to install_execute, in call order.
        pub install_calls: Vec<u32>,
        /// If set, install_target fails with this message.
        pub install_error: Option<String>,
        /// Scripted poll_key results, in order (then None).
        pub poll_keys: Vec<Option<u8>>,
        /// Scripted wait_key bytes, in order (then Space, so a
        /// --More-- prompt in a test that did not script one
        /// continues instead of hanging).
        pub wait_keys: Vec<u8>,
    }

    impl FakeSystem {
        pub fn new() -> Self {
            let mut present = [false; 26];
            present[0] = true; // A:
            present[1] = true; // B:
            Self {
                output: Vec::new(),
                input_lines: Vec::new(),
                drives: (0..26).map(|_| BTreeMap::new()).collect(),
                present,
                disk: 0,
                user: 0,
                ran: Vec::new(),
                exited: false,
                program_mem: vec![0u8; 65536],
                format_calls: Vec::new(),
                format_error: None,
                usb_calls: 0,
                usb_lines: vec!["USB: fake device".to_string()],
                install_calls: Vec::new(),
                install_error: None,
                poll_keys: Vec::new(),
                wait_keys: Vec::new(),
            }
        }
        pub fn out_str(&self) -> String {
            String::from_utf8_lossy(&self.output).into_owned()
        }
        pub fn put(&mut self, drive: u8, name: &str, data: Vec<u8>) {
            self.drives[drive as usize].insert(name.to_string(), data);
        }
        pub fn has(&self, drive: u8, name: &str) -> bool {
            self.drives[drive as usize].contains_key(name)
        }
        pub fn get(&self, drive: u8, name: &str) -> Option<&Vec<u8>> {
            self.drives[drive as usize].get(name)
        }
        fn resolve(&self, drive: Option<u8>) -> u8 {
            drive.unwrap_or(self.disk)
        }
        fn match_pattern(&self, drive: u8, pattern: &str) -> Vec<String> {
            let (pname, pext) = match pattern.split_once('.') {
                Some((n, e)) => (n, e),
                None => (pattern, ""),
            };
            let mut out = Vec::new();
            for name in self.drives[drive as usize].keys() {
                let (fname, fext) = match name.split_once('.') {
                    Some((n, e)) => (n, e),
                    None => (name.as_str(), ""),
                };
                let match_part = |pat: &str, val: &str| -> bool {
                    // CP/M names are space-padded to the field width.
                    let mut padded = val.to_string();
                    while padded.len() < pat.len() {
                        padded.push(' ');
                    }
                    if padded.len() != pat.len() {
                        return false;
                    }
                    pat.chars()
                        .zip(padded.chars())
                        .all(|(p, v)| p == '?' || p.to_ascii_uppercase() == v.to_ascii_uppercase())
                };
                if match_part(pname, fname) && match_part(pext, fext) {
                    out.push(name.clone());
                }
            }
            out.sort();
            out
        }
    }

    impl System for FakeSystem {
        fn print_str(&mut self, s: &str) {
            self.output.extend_from_slice(s.as_bytes());
        }
        fn print_char(&mut self, ch: u8) {
            self.output.push(ch);
        }
        fn read_line(&mut self, buf: &mut [u8]) -> usize {
            if self.input_lines.is_empty() {
                return 0;
            }
            let line = self.input_lines.remove(0);
            let n = line.len().min(buf.len());
            buf[..n].copy_from_slice(&line.as_bytes()[..n]);
            n
        }
        fn poll_key(&mut self) -> Option<u8> {
            if self.poll_keys.is_empty() {
                None
            } else {
                self.poll_keys.remove(0)
            }
        }
        fn wait_key(&mut self) -> u8 {
            if self.wait_keys.is_empty() {
                b' '
            } else {
                self.wait_keys.remove(0)
            }
        }
        fn dir(&mut self, drive: Option<u8>, pattern: Option<&str>) -> Vec<String> {
            let drive = self.resolve(drive);
            if !self.present[drive as usize] {
                return Vec::new();
            }
            match pattern {
                Some(p) => self.match_pattern(drive, p),
                None => {
                    let mut names: Vec<String> =
                        self.drives[drive as usize].keys().cloned().collect();
                    names.sort();
                    names
                }
            }
        }
        fn delete(&mut self, drive: Option<u8>, pattern: &str) -> usize {
            let drive = self.resolve(drive);
            let names = self.match_pattern(drive, pattern);
            let n = names.len();
            for name in names {
                self.drives[drive as usize].remove(&name);
            }
            n
        }
        fn rename(&mut self, drive: Option<u8>, old: &str, new: &str) -> Result<(), ()> {
            let drive = self.resolve(drive);
            let old_up = old.to_ascii_uppercase();
            let key = self.drives[drive as usize]
                .keys()
                .find(|k| k.to_ascii_uppercase() == old_up)
                .cloned();
            match key {
                Some(k) => {
                    let data = self.drives[drive as usize].remove(&k).unwrap();
                    self.drives[drive as usize].insert(new.to_ascii_uppercase(), data);
                    Ok(())
                }
                None => Err(()),
            }
        }
        fn read_file(&mut self, drive: Option<u8>, name: &str) -> Option<Vec<u8>> {
            let drive = self.resolve(drive);
            let up = name.to_ascii_uppercase();
            self.drives[drive as usize]
                .iter()
                .find(|(k, _)| k.to_ascii_uppercase() == up)
                .map(|(_, v)| v.clone())
        }
        fn write_file(&mut self, drive: Option<u8>, name: &str, data: &[u8]) -> Result<(), ()> {
            let drive = self.resolve(drive);
            if !self.present[drive as usize] {
                return Err(());
            }
            self.drives[drive as usize].insert(name.to_ascii_uppercase(), data.to_vec());
            Ok(())
        }
        fn current_disk(&self) -> u8 {
            self.disk
        }
        fn set_disk(&mut self, disk: u8) -> bool {
            if (disk as usize) < 26 && self.present[disk as usize] {
                self.disk = disk;
                true
            } else {
                false
            }
        }
        fn drive_line(&mut self, drive: u8) -> Option<String> {
            if self.present[drive as usize] {
                Some(alloc::format!("fake drive {}", (b'A' + drive) as char))
            } else {
                None
            }
        }
        fn user(&self) -> u8 {
            self.user
        }
        fn set_user(&mut self, user: u8) {
            self.user = user;
        }
        fn run_program(
            &mut self,
            drive: Option<u8>,
            name: &str,
            args: &str,
        ) -> Result<(), ProgramError> {
            let drive = self.resolve(drive);
            let up = name.to_ascii_uppercase();
            if self.drives[drive as usize].contains_key(&up) {
                self.ran.push((up, args.to_string()));
                Ok(())
            } else {
                Err(ProgramError::NotFound)
            }
        }
        fn save_memory(&mut self, pages: u8, drive: Option<u8>, name: &str) -> Result<(), ()> {
            let drive = self.resolve(drive);
            let n = pages as usize * 256;
            let data = self.program_mem[..n].to_vec();
            self.drives[drive as usize].insert(name.to_ascii_uppercase(), data);
            Ok(())
        }
        fn format_drive(&mut self, drive: u8) -> Result<(), String> {
            self.format_calls.push(drive);
            match &self.format_error {
                Some(msg) => Err(msg.clone()),
                None => Ok(()),
            }
        }
        fn usb_command(&mut self) -> Vec<String> {
            self.usb_calls += 1;
            self.usb_lines.clone()
        }
        fn install_list(&mut self) -> Vec<String> {
            vec![
                "Install source: fake stick".to_string(),
                "  1: fake internal disk".to_string(),
            ]
        }
        fn install_target(&mut self, n: u32) -> Result<String, String> {
            match &self.install_error {
                Some(msg) => Err(msg.clone()),
                None => Ok(alloc::format!("fake disk {}", n)),
            }
        }
        fn install_execute(&mut self, n: u32) -> Vec<String> {
            self.install_calls.push(n);
            vec!["Installed.".to_string()]
        }
        fn exit(&mut self) {
            self.exited = true;
        }
    }

    fn ccp() -> Ccp<FakeSystem> {
        let mut sys = FakeSystem::new();
        sys.put(0, "HELLO.TXT", b"Hello from drive A!\r\n".to_vec());
        sys.put(0, "README.TXT", b"Read me.\r\n".to_vec());
        sys.put(0, "HELLO", vec![0x90; 16]);
        sys.put(1, "BONLY.TXT", b"Only on drive B.\r\n".to_vec());
        Ccp::new(sys)
    }

    #[test]
    fn dir_lists_all_files() {
        let mut c = ccp();
        c.execute("DIR");
        let out = c.sys.out_str();
        assert!(out.contains("HELLO.TXT"), "out={}", out);
        assert!(out.contains("README.TXT"), "out={}", out);
        assert!(out.contains("HELLO"), "out={}", out);
    }

    #[test]
    fn dir_with_pattern() {
        let mut c = ccp();
        c.execute("DIR *.TXT");
        let out = c.sys.out_str();
        assert!(out.contains("HELLO.TXT"), "out={}", out);
        assert!(out.contains("README.TXT"), "out={}", out);
        assert!(!out.contains("HELLO  "), "out={}", out); // bare HELLO not listed
    }

    #[test]
    fn type_prints_file() {
        let mut c = ccp();
        c.execute("TYPE HELLO.TXT");
        assert!(c.sys.out_str().contains("Hello from drive A!"));
    }

    /// "L01\r\nL02\r\n..." for `n` lines, for paging tests.
    fn numbered_lines(n: usize) -> Vec<u8> {
        let mut data = Vec::new();
        for i in 1..=n {
            data.extend_from_slice(alloc::format!("L{:02}\r\n", i).as_bytes());
        }
        data
    }

    #[test]
    fn type_stops_at_ctrl_z() {
        let mut c = ccp();
        c.sys.put(0, "PAD.TXT", b"hello\x1aSECRET PADDING".to_vec());
        c.execute("TYPE PAD.TXT");
        let out = c.sys.out_str();
        assert!(out.contains("hello"), "out={:?}", out);
        assert!(!out.contains("SECRET"), "out={:?}", out);
    }

    #[test]
    fn type_lf_only_becomes_crlf_and_crlf_not_doubled() {
        let mut c = ccp();
        c.sys.put(0, "LF.TXT", b"a\nb\r\nc\rd".to_vec());
        c.execute("TYPE LF.TXT");
        let out = c.sys.out_str();
        assert!(out.contains("a\r\nb\r\nc\r\nd"), "out={:?}", out);
        assert!(!out.contains("\r\r"), "out={:?}", out);
        assert!(!out.contains("\n\n"), "out={:?}", out);
    }

    #[test]
    fn type_sanitises_controls_and_high_bit_keeps_tab() {
        let mut c = ccp();
        c.sys
            .put(0, "BIN.TXT", b"a\x00\x07\x7f\x80\xff\tb".to_vec());
        c.execute("TYPE BIN.TXT");
        // NUL, BEL, DEL, 0x80, 0xFF each become '.', tab survives,
        // and nothing non-ASCII reaches the console.
        assert!(c.sys.out_str().contains("a.....\tb"), "out={:?}", c.sys.out_str());
        assert!(c.sys.output.iter().all(|&b| b < 0x80));
    }

    #[test]
    fn type_pages_every_22_lines_and_q_stops() {
        let mut c = ccp();
        c.sys.put(0, "LONG.TXT", numbered_lines(50));
        c.sys.wait_keys = vec![b' ', b'q'];
        c.execute("TYPE LONG.TXT");
        let out = c.sys.out_str();
        assert!(out.contains("L01") && out.contains("L22"), "out={:?}", out);
        assert!(out.contains("L23") && out.contains("L44"), "out={:?}", out);
        assert!(!out.contains("L45"), "Q must stop: out={:?}", out);
        assert_eq!(out.matches("--More--").count(), 2, "out={:?}", out);
    }

    #[test]
    fn type_more_enter_continues_and_ctrl_c_stops() {
        let mut c = ccp();
        c.sys.put(0, "LONG.TXT", numbered_lines(30));
        c.sys.wait_keys = vec![b'\r'];
        c.execute("TYPE LONG.TXT");
        let out = c.sys.out_str();
        assert!(out.contains("L30"), "Enter continues: out={:?}", out);
        assert_eq!(out.matches("--More--").count(), 1, "out={:?}", out);

        let mut c = ccp();
        c.sys.put(0, "LONG.TXT", numbered_lines(30));
        c.sys.wait_keys = vec![0x03]; // Ctrl-C at the prompt
        c.execute("TYPE LONG.TXT");
        let out = c.sys.out_str();
        assert!(out.contains("L22"), "out={:?}", out);
        assert!(!out.contains("L23"), "Ctrl-C must stop: out={:?}", out);
    }

    #[test]
    fn type_exactly_one_page_does_not_prompt() {
        let mut c = ccp();
        c.sys.put(0, "PAGE.TXT", numbered_lines(22));
        c.execute("TYPE PAGE.TXT");
        let out = c.sys.out_str();
        assert!(out.contains("L22"), "out={:?}", out);
        assert!(!out.contains("--More--"), "out={:?}", out);
        // 22 lines then ^Z padding: still no prompt.
        let mut data = numbered_lines(22);
        data.extend_from_slice(b"\x1a\x1a\x1a");
        c.sys.put(0, "PAGE.TXT", data);
        c.sys.output.clear();
        c.execute("TYPE PAGE.TXT");
        assert!(!c.sys.out_str().contains("--More--"));
    }

    #[test]
    fn type_poll_ctrl_c_breaks_long_single_line() {
        let mut c = ccp();
        c.sys.put(0, "WIDE.TXT", vec![b'x'; 5000]);
        // First 512-byte chunk passes, Ctrl-C lands at the second.
        c.sys.poll_keys = vec![None, Some(0x03)];
        c.execute("TYPE WIDE.TXT");
        let shown = c.sys.output.iter().filter(|&&b| b == b'x').count();
        assert_eq!(shown, 1024, "stopped after two chunks");
    }

    #[test]
    fn type_poll_escape_breaks_between_lines() {
        let mut c = ccp();
        c.sys.put(0, "LONG.TXT", numbered_lines(30));
        c.sys.poll_keys = vec![None, None, Some(0x1B)];
        c.execute("TYPE LONG.TXT");
        let out = c.sys.out_str();
        assert!(out.contains("L03"), "out={:?}", out);
        assert!(!out.contains("L04"), "Esc must stop: out={:?}", out);
        assert!(!out.contains("--More--"), "out={:?}", out);
    }

    #[test]
    fn type_missing_file() {
        let mut c = ccp();
        c.execute("TYPE NOPE.TXT");
        assert!(c.sys.out_str().contains("File not found"));
    }

    #[test]
    fn era_deletes() {
        let mut c = ccp();
        c.execute("ERA README.TXT");
        assert!(!c.sys.has(0, "README.TXT"));
        assert!(c.sys.has(0, "HELLO.TXT"));
    }

    #[test]
    fn ren_renames() {
        let mut c = ccp();
        c.execute("REN NEW.TXT=HELLO.TXT");
        assert!(!c.sys.has(0, "HELLO.TXT"));
        assert!(c.sys.has(0, "NEW.TXT"));
    }

    #[test]
    fn ren_missing_reports() {
        let mut c = ccp();
        c.execute("REN NEW.TXT=NOPE.TXT");
        assert!(c.sys.out_str().contains("File not found"));
    }

    #[test]
    fn drive_switch() {
        let mut c = ccp();
        c.execute("B:");
        assert_eq!(c.sys.disk, 1);
        c.execute("A:");
        assert_eq!(c.sys.disk, 0);
    }

    #[test]
    fn drive_switch_to_absent_drive_fails() {
        let mut c = ccp();
        c.execute("Z:");
        assert_eq!(c.sys.disk, 0); // unchanged
        assert!(c.sys.out_str().contains("No drive Z:"), "out={}", c.sys.out_str());
    }

    #[test]
    fn drive_switch_changes_file_view() {
        let mut c = ccp();
        c.execute("B:");
        c.execute("DIR");
        let out = c.sys.out_str();
        assert!(out.contains("BONLY.TXT"), "out={}", out);
        assert!(!out.contains("HELLO.TXT"), "out={}", out);
    }

    #[test]
    fn dir_with_drive_prefix_keeps_current() {
        let mut c = ccp();
        c.execute("DIR B:");
        let out = c.sys.out_str();
        assert!(out.contains("BONLY.TXT"), "out={}", out);
        assert_eq!(c.sys.disk, 0);
    }

    #[test]
    fn type_with_drive_prefix() {
        let mut c = ccp();
        c.execute("TYPE B:BONLY.TXT");
        assert!(c.sys.out_str().contains("Only on drive B."));
        assert_eq!(c.sys.disk, 0);
    }

    #[test]
    fn drives_command_lists_installed_drives() {
        let mut c = ccp();
        c.execute("DRIVES");
        let out = c.sys.out_str();
        assert!(out.contains("A: fake drive A (current)"), "out={}", out);
        assert!(out.contains("B: fake drive B"), "out={}", out);
        assert!(!out.contains("Z:"), "out={}", out);
    }

    #[test]
    fn runs_program_from_drive_prefix() {
        let mut c = ccp();
        c.sys.put(1, "BPROG", vec![0x90; 8]);
        c.execute("B:BPROG");
        assert_eq!(c.sys.ran.len(), 1);
        assert_eq!(c.sys.ran[0].0, "BPROG");
        assert_eq!(c.sys.disk, 0); // current drive unchanged
    }

    #[test]
    fn save_with_drive_prefix() {
        let mut c = ccp();
        c.execute("SAVE 1 B:OUT.BIN");
        assert!(c.sys.has(1, "OUT.BIN"));
        assert!(!c.sys.has(0, "OUT.BIN"));
    }

    #[test]
    fn user_command() {
        let mut c = ccp();
        c.execute("USER 3");
        assert_eq!(c.sys.user, 3);
        c.execute("USER 99");
        assert_eq!(c.sys.user, 3); // unchanged (out of range)
    }

    #[test]
    fn unknown_command_prints_question() {
        let mut c = ccp();
        c.execute("FROBNICATE");
        assert!(c.sys.out_str().contains("?FROBNICATE"), "out={}", c.sys.out_str());
    }

    #[test]
    fn runs_program_by_bare_name() {
        let mut c = ccp();
        c.execute("HELLO");
        assert_eq!(c.sys.ran.len(), 1);
        assert_eq!(c.sys.ran[0].0, "HELLO");
    }

    #[test]
    fn runs_program_with_args() {
        let mut c = ccp();
        c.execute("HELLO foo bar");
        assert_eq!(c.sys.ran.len(), 1);
        assert_eq!(c.sys.ran[0].1, "foo bar");
    }

    #[test]
    fn runs_dot_bin_fallback() {
        let mut c = ccp();
        c.sys.drives[0].remove("HELLO");
        c.sys.put(0, "PROG.BIN", vec![0x90; 8]);
        c.execute("PROG");
        assert_eq!(c.sys.ran.len(), 1);
        assert_eq!(c.sys.ran[0].0, "PROG.BIN");
    }

    #[test]
    fn save_writes_pages() {
        let mut c = ccp();
        for i in 0..512 {
            c.sys.program_mem[i] = (i % 256) as u8;
        }
        c.execute("SAVE 2 OUT.BIN");
        let data = c.sys.get(0, "OUT.BIN").unwrap();
        assert_eq!(data.len(), 512);
        assert_eq!(data[0], 0);
        assert_eq!(data[511], 255);
    }

    #[test]
    fn bye_exits() {
        let mut c = ccp();
        let action = c.execute("BYE");
        assert_eq!(action, CcpAction::Exit);
        let action = c.execute("SHUTDOWN");
        assert_eq!(action, CcpAction::Exit);
    }

    #[test]
    fn empty_line_is_noop() {
        let mut c = ccp();
        let action = c.execute("   ");
        assert_eq!(action, CcpAction::Continue);
        assert!(c.sys.output.is_empty());
    }

    #[test]
    fn format_without_drive_prints_usage() {
        let mut c = ccp();
        c.execute("FORMAT");
        assert!(c.sys.out_str().contains("Usage: FORMAT d:\r\n"), "out={}", c.sys.out_str());
        assert!(c.sys.format_calls.is_empty());
        // An invalid drive argument gets the same usage line.
        c.execute("FORMAT 1:");
        assert!(c.sys.format_calls.is_empty());
    }

    #[test]
    fn format_declined_cancels() {
        let mut c = ccp();
        c.sys.input_lines.push("N".to_string());
        c.execute("FORMAT C:");
        let out = c.sys.out_str();
        assert!(out.contains("FORMAT C: will erase ALL files on drive C:\r\n"), "out={}", out);
        assert!(out.contains("Are you sure? (Y/N) "), "out={}", out);
        assert!(out.contains("Format cancelled\r\n"), "out={}", out);
        assert!(c.sys.format_calls.is_empty());
        // Only an exact single Y proceeds; "yes" cancels too.
        c.sys.input_lines.push("yes".to_string());
        c.execute("FORMAT C:");
        assert!(c.sys.format_calls.is_empty());
    }

    #[test]
    fn format_confirmed_formats_drive() {
        let mut c = ccp();
        c.sys.input_lines.push("Y".to_string());
        c.execute("FORMAT C:");
        assert_eq!(c.sys.format_calls, vec![2]); // C: is drive 2
        assert!(
            c.sys.out_str().contains("Drive C: formatted\r\n"),
            "out={}",
            c.sys.out_str()
        );
    }

    #[test]
    fn format_error_is_printed() {
        let mut c = ccp();
        c.sys.format_error = Some("No drive C:".to_string());
        // Lowercase y confirms; bare letter (no colon) also parses.
        c.sys.input_lines.push("y".to_string());
        c.execute("FORMAT C");
        assert_eq!(c.sys.format_calls, vec![2]);
        let out = c.sys.out_str();
        assert!(out.contains("No drive C:\r\n"), "out={}", out);
        assert!(!out.contains("formatted"), "out={}", out);
    }

    #[test]
    fn usb_command_prints_lines() {
        let mut c = ccp();
        c.sys.usb_lines = vec![
            "USB: 1 device found".to_string(),
            "  mass storage, drive C:".to_string(),
        ];
        c.execute("USB");
        assert_eq!(c.sys.usb_calls, 1);
        let out = c.sys.out_str();
        assert!(out.contains("USB: 1 device found\r\n"), "out={}", out);
        assert!(out.contains("  mass storage, drive C:\r\n"), "out={}", out);
    }
    #[test]
    fn install_list_prints_lines() {
        let mut c = ccp();
        c.execute("INSTALL");
        let out = c.sys.out_str();
        assert!(out.contains("Install source: fake stick\r\n"), "out={}", out);
        assert!(out.contains("1: fake internal disk\r\n"), "out={}", out);
        assert!(c.sys.install_calls.is_empty());
    }

    #[test]
    fn install_confirmed_executes() {
        let mut c = ccp();
        c.sys.input_lines.push("ERASE 1".to_string());
        c.execute("INSTALL 1");
        let out = c.sys.out_str();
        assert!(out.contains("INSTALL will ERASE disk 1: fake disk 1\r\n"), "out={}", out);
        assert!(out.contains("Type ERASE 1 to confirm: "), "out={}", out);
        assert!(out.contains("Installed.\r\n"), "out={}", out);
        assert_eq!(c.sys.install_calls, vec![1]);
    }

    #[test]
    fn install_wrong_confirmation_cancels() {
        let mut c = ccp();
        // Right word, wrong disk number: must not proceed.
        c.sys.input_lines.push("ERASE 2".to_string());
        c.execute("INSTALL 1");
        assert!(c.sys.out_str().contains("Install cancelled\r\n"));
        assert!(c.sys.install_calls.is_empty());
        // A bare Y is not enough either.
        c.sys.input_lines.push("Y".to_string());
        c.execute("INSTALL 1");
        assert!(c.sys.install_calls.is_empty());
    }

    #[test]
    fn install_refused_target_prints_error() {
        let mut c = ccp();
        c.sys.install_error = Some("INSTALL: refusing to erase the source".to_string());
        c.execute("INSTALL 1");
        let out = c.sys.out_str();
        assert!(out.contains("refusing to erase the source\r\n"), "out={}", out);
        assert!(c.sys.install_calls.is_empty());
    }

    #[test]
    fn install_bad_argument_prints_usage() {
        let mut c = ccp();
        c.execute("INSTALL C:");
        assert!(c.sys.out_str().contains("Usage: INSTALL [n]\r\n"));
        c.execute("INSTALL 0");
        assert!(c.sys.install_calls.is_empty());
    }
}

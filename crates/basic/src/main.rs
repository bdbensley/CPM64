//! BASIC — BASIC-E style interpreter and compiler for CPM64.
//!
//! In the tradition of BASIC-E by Gordon Eubanks, its original
//! author. CPM64 implementation by Brett Bensley and Mark Bensley;
//! independent work, not affiliated with or endorsed by Gordon
//! Eubanks.
//!
//! Develop and test in the interpreter (numbered lines, LIST, RUN,
//! LOAD, SAVE), then COMPILE writes a standalone native CPM64
//! program (BASICRT runtime + bytecode) that runs from A> with no
//! BASIC present. No PEEK, no POKE — BDOS(fn, arg) reaches the OS.
#![no_std]
#![no_main]
extern crate alloc;

mod host;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use cpm64_basic::{
    compile_program, default_compile_name, run_bytecode, run_source, strip_ext_ci, Program,
    RUNTIME_PAD,
};
use cpm64_sys::*;
use cpm64_util::*;
use host::{print_long, CpmHost};

fn banner() {
    print_str("BASIC v");
    print_str(CPM64_VERSION);
    print_str(" - BASIC-E style interpreter and compiler\r\n");
    print_str("In the tradition of BASIC-E by Gordon Eubanks, its original author.\r\n");
    print_str("CPM64 implementation by Brett Bensley and Mark Bensley.\r\n");
    print_str("Independent work, not affiliated with or endorsed by Gordon Eubanks.\r\n");
}

fn help() {
    banner();
    print_str("Usage: BASIC            interpreter\r\n");
    print_str("       BASIC file.BAS   load and run, then return\r\n");
    print_str("       BASIC COMPILE file.BAS [out.BIN]\r\n");
    print_str("\r\nInterpreter commands:\r\n");
    print_str("  10 PRINT \"HI\"   enter/replace a line (number alone deletes)\r\n");
    print_str("  LIST [n[-m]]   RUN   NEW   EDIT n\r\n");
    print_str("  LOAD file      SAVE file   COMPILE [outfile] (bare prompts)\r\n");
    print_str("  HELP           SYSTEM (back to A>)\r\n");
    print_str("  Any other line runs at once, e.g. PRINT 2+2\r\n");
    print_str("\r\nLanguage: classic BASIC-E source runs as written:\r\n");
    print_str("  PRINT INPUT LET IF/THEN/ELSE FOR/NEXT STEP ON GOTO/GOSUB\r\n");
    print_str("  GO TO/GO SUB DEF FN DIM DATA/READ/RESTORE REMARK STOP\r\n");
    print_str("  FILE f$[(reclen)] PRINT #n[;|,rec;] READ #n[;|,rec;]\r\n");
    print_str("  IF END #n THEN line, CLOSE n[,n], dotted names, \\ joins lines\r\n");
    print_str("  FILE \"F.TXT\"(n) CREATE f AS n OPEN f AS n DELETE n/f\r\n");
    print_str("  Plus WHILE/WEND OPEN f FOR INPUT|OUTPUT|APPEND AS #n,\r\n");
    print_str("  INPUT #n, EOF(n), COLOR, FONT, CLS, REM, END\r\n");
    print_str("  Functions: ABS INT SGN SQR SIN COS TAN ATN EXP LOG RND\r\n");
    print_str("  COSH SINH FRE POS TAB LEN VAL STR$ CHR$ ASC LEFT$\r\n");
    print_str("  RIGHT$ MID$ INSTR UPPER$ LOWER$\r\n");
    print_str("  BDOS(fn,arg) reaches the OS. No PEEK, no POKE.\r\n");
    print_str("  Strings end in $, integers in %. DIM A(10) is 0..10.\r\n");
    print_str(SUPPORT);
    print_str("\r\n");
}

/// Default the extension (.BAS/.BIN) when the name has none.
fn with_ext(name: &str, ext: &str) -> String {
    let name = name.trim();
    if name.contains('.') {
        String::from(name)
    } else {
        format!("{name}.{ext}")
    }
}

fn load_program(host: &mut CpmHost, prog: &mut Program, name: &str) -> Result<String, String> {
    use cpm64_basic::Host;
    let file = with_ext(name, "BAS");
    match host.read_file(&file) {
        Some(bytes) => {
            // Old CP/M source may carry WordStar-style high bits;
            // BASIC source is ASCII, so strip them when present.
            let bytes: Vec<u8> = if bytes.iter().any(|b| *b >= 128) {
                bytes.iter().map(|b| b & 0x7f).collect()
            } else {
                bytes
            };
            let text = String::from_utf8_lossy(&bytes).into_owned();
            // Trim CP/M ^Z record padding.
            let text = text.trim_end_matches('\u{1a}');
            prog.load_source(text);
            Ok(file)
        }
        None => Err(format!("cannot load {file}")),
    }
}

/// Classic `- \ | /` spinner in one spot (Brett's IMPORT
/// request, same here): COMPILE writes 192 KiB and must never
/// look locked again.
struct Spinner { frame: usize, pending: usize, active: bool }
impl Spinner {
    fn start(label: &str) -> Spinner {
        print_str(label);
        print_char(b'-');
        Spinner { frame: 0, pending: 0, active: true }
    }
    fn tick(&mut self, bytes: usize) {
        self.pending += bytes;
        while self.pending >= 16 * 1024 {
            self.pending -= 16 * 1024;
            self.frame = (self.frame + 1) % 4;
            print_char(0x08);
            print_char(b"-\\|/"[self.frame]);
        }
    }
    fn finish(&mut self) {
        if self.active {
            self.active = false;
            print_char(0x08);
            print_char(b' ');
            print_char(0x08);
            print_str("\r\n");
        }
    }
}
impl Drop for Spinner { fn drop(&mut self) { self.finish(); } }

fn cancel_pressed() -> bool {
    // BDOS 6 direct input: Ctrl-C or Esc, non-blocking.
    matches!(direct_console_io(0xFF), 3 | 27)
}

/// COMPILE: BASICRT runtime stub padded to RUNTIME_PAD, bytecode
/// appended, written as a standalone CPM64 program. Streamed in
/// stack chunks: holding the stub plus the 192 KiB padded image
/// in heap Vecs exhausted the program heap (Brett, 2026-12-27:
/// COMPILE DEMO.BAS DEMO.BIN died with an internal fault).
fn compile_to(_host: &mut CpmHost, source: &str, out_name: &str) -> Result<String, String> {
    if source.trim().is_empty() {
        return Err(String::from("no program to compile; enter lines or LOAD a file first"));
    }
    print_str("Compiling program...\r\n");
    let bc = compile_program(source)?.to_bytes();
    if RUNTIME_PAD + bc.len() > 512 * 1024 {
        return Err(String::from("compiled program is too large"));
    }
    let out = with_ext(out_name, "BIN");
    let out_spec = parse_filespec(&out)
        .ok_or_else(|| format!("bad output name {out}"))?;
    if out_spec.name == "BASICRT" && out_spec.ext.is_empty() {
        return Err(String::from(
            "cannot compile over BASICRT, the runtime itself; choose another name",
        ));
    }
    // Find the runtime before creating/truncating the output.
    let runtime_spec = ["BASICRT", "A:BASICRT"]
        .iter()
        .filter_map(|name| parse_filespec(name))
        .find(|spec| file_size(spec).is_some())
        .ok_or("cannot find BASICRT runtime on disk")?;
    if file_size(&runtime_spec).unwrap_or(0) > RUNTIME_PAD as u64 {
        return Err(String::from("BASICRT runtime is too large"));
    }
    let mut reader = FileReader::open(&runtime_spec)
        .ok_or("cannot find BASICRT runtime on disk")?;
    let mut writer = FileWriter::create(&out_spec)
        .ok_or_else(|| format!("cannot write {out}"))?;
    let mut spinner = Spinner::start(&format!("Writing {out} (Ctrl-C cancels) "));
    let mut cancelled = false;
    let mut ok = true;
    let mut written = 0usize;
    let mut chunk = [0u8; 4096];
    loop {
        let n = reader.read(&mut chunk);
        if n == 0 {
            break;
        }
        if written + n > RUNTIME_PAD {
            ok = false;
            break;
        }
        ok = writer.write(&chunk[..n]);
        written += n;
        spinner.tick(n);
        if cancel_pressed() {
            cancelled = true;
            ok = false;
            break;
        }
        if !ok {
            break;
        }
    }
    reader.close();
    // Zero pad out to RUNTIME_PAD, then the bytecode.
    let zeros = [0u8; 4096];
    while ok && written < RUNTIME_PAD {
        let n = (RUNTIME_PAD - written).min(zeros.len());
        ok = writer.write(&zeros[..n]);
        written += n;
        spinner.tick(n);
        if cancel_pressed() {
            cancelled = true;
            ok = false;
        }
    }
    if ok {
        ok = writer.write(&bc);
        spinner.tick(bc.len());
    }
    spinner.finish();
    if writer.finish() && ok {
        Ok(out)
    } else {
        // Never leave a partial program behind: running one can
        // crash the machine. Remove it and say so plainly.
        delete_file(&out_spec);
        if cancelled {
            Err(format!("compile cancelled; partial {out} removed"))
        } else {
            Err(format!(
                "cannot write {out} (disk full or write-protected?); partial file removed"
            ))
        }
    }
}

fn run_program(host: &mut CpmHost, prog: &Program) {
    if prog.lines.is_empty() {
        print_str("No program. Enter numbered lines, or LOAD a file.\r\n");
        return;
    }
    match compile_program(&prog.source()) {
        Ok(bc) => {
            if let Err(e) = run_bytecode(host, &bc) {
                print_long(&format!("\r\nError: {e}\r\n"));
            }
        }
        Err(e) => print_long(&format!("Error: {e}\r\n")),
    }
}

#[no_mangle]
pub extern "C" fn main() -> i32 {
    let mut arg_buf = [0u8; 128];
    let n = args(&mut arg_buf);
    let arg_str = String::from_utf8_lossy(&arg_buf[..n]).into_owned();
    let arg_str = arg_str.trim();
    let mut host = CpmHost;
    let mut prog = Program::new();
    let mut current_name = String::from("PROGRAM.BAS");

    if arg_str.eq_ignore_ascii_case("HELP") || arg_str == "?" {
        help();
        return 0;
    }
    let upper = arg_str.to_ascii_uppercase();
    if let Some(rest) = upper.strip_prefix("COMPILE ") {
        let mut parts = rest.split_whitespace();
        let Some(file) = parts.next() else {
            print_str("Usage: BASIC COMPILE file.BAS [out.BIN]\r\n");
            return 1;
        };
        match load_program(&mut host, &mut prog, file) {
            Ok(loaded) => {
                let out = parts
                    .next()
                    .map(String::from)
                    .unwrap_or_else(|| default_compile_name(&loaded));
                match compile_to(&mut host, &prog.source(), &out) {
                    Ok(written) => {
                        print_long(&format!("Compiled {loaded} -> {written}\r\n"));
                        return 0;
                    }
                    Err(e) => {
                        print_long(&format!("Error: {e}\r\n"));
                        return 1;
                    }
                }
            }
            Err(e) => {
                print_long(&format!("Error: {e}\r\n"));
                return 1;
            }
        }
    }
    if !arg_str.is_empty() {
        // BASIC file.BAS: load and run, then back to A>.
        match load_program(&mut host, &mut prog, arg_str) {
            Ok(_) => {
                run_program(&mut host, &prog);
                return 0;
            }
            Err(e) => {
                print_long(&format!("Error: {e}\r\n"));
                return 1;
            }
        }
    }

    banner();
    print_str("HELP for commands, SYSTEM to exit. No PEEK, no POKE.\r\n");
    loop {
        print_str("Ok\r\n");
        let mut line_buf = [0u8; 255];
        let n = read_line(&mut line_buf);
        print_str("\r\n");
        let line = String::from_utf8_lossy(&line_buf[..n]).into_owned();
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Numbered line: enter/replace/delete.
        let digits: usize = line.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 {
            if let Ok(number) = line[..digits].parse::<u32>() {
                prog.set_line(number, &line[digits..]);
                continue;
            }
        }
        let mut split = line.splitn(2, char::is_whitespace);
        let cmd = split.next().unwrap_or("").to_ascii_uppercase();
        let rest = split.next().unwrap_or("").trim();
        match cmd.as_str() {
            "SYSTEM" | "EXIT" | "BYE" | "QUIT" => return 0,
            "HELP" | "?" => help(),
            "NEW" => {
                prog.clear();
                current_name = String::from("PROGRAM.BAS");
            }
            "RUN" => run_program(&mut host, &prog),
            "LIST" => {
                let (lo, hi) = parse_list_range(rest);
                for (number, text) in &prog.listing() {
                    if *number >= lo && *number <= hi {
                        print_long(&format!("{number} {text}\r\n"));
                    }
                }
            }
            "EDIT" => match rest.parse::<u32>() {
                Ok(number) => match prog.get_line(number) {
                    Some(text) => { let text = String::from(text);
                        print_long(&format!("{number} {text}\r\n"));
                        print_str("Retype the line, or Enter to keep it:\r\n");
                        let mut b = [0u8; 255];
                        let m = read_line(&mut b);
                        print_str("\r\n");
                        let new = String::from_utf8_lossy(&b[..m]).into_owned();
                        if !new.trim().is_empty() {
                            prog.set_line(number, new.trim());
                        }
                    }
                    None => print_long(&format!("No line {number}\r\n")),
                },
                Err(_) => print_str("Usage: EDIT line-number\r\n"),
            },
            "LOAD" => match load_program(&mut host, &mut prog, rest) {
                Ok(file) => {
                    current_name = file.clone();
                    print_long(&format!("Loaded {file}, {} line(s)\r\n", prog.lines.len()));
                }
                Err(e) => print_long(&format!("Error: {e}\r\n")),
            },
            "SAVE" => {
                use cpm64_basic::Host;
                let file = if rest.is_empty() {
                    current_name.clone()
                } else {
                    with_ext(rest, "BAS")
                };
                if host.write_file(&file, prog.source().as_bytes()) {
                    current_name = file.clone();
                    print_long(&format!("Saved {file}\r\n"));
                } else {
                    print_long(&format!("Error: cannot save {file}\r\n"));
                }
            }
            "COMPILE" => {
                if prog.lines.is_empty() {
                    print_str("No program. Enter numbered lines, or LOAD a file.\r\n");
                    continue;
                }
                let out = if rest.is_empty() {
                    let default = default_compile_name(&current_name);
                    print_long(&format!("Output file [{default}]: "));
                    let mut b = [0u8; 64];
                    let m = read_line(&mut b);
                    print_str("\r\n");
                    let typed = String::from_utf8_lossy(&b[..m]).into_owned();
                    let typed = typed.trim();
                    if typed.is_empty() {
                        default
                    } else if typed == "\u{3}" || typed == "\u{1b}" {
                        print_str("Compile cancelled.\r\n");
                        continue;
                    } else {
                        String::from(typed)
                    }
                } else {
                    String::from(rest)
                };
                match compile_to(&mut host, &prog.source(), &out) {
                    Ok(written) => print_long(&format!(
                        "Compiled -> {written} (runs from A> as {})\r\n",
                        strip_ext_ci(&written, "bin")
                    )),
                    Err(e) => print_long(&format!("Error: {e}\r\n")),
                }
            }
            _ => {
                // Direct statement.
                if let Err(e) = run_source(&mut host, line) {
                    print_long(&format!("Error: {e}\r\n"));
                }
            }
        }
    }
}

fn parse_list_range(rest: &str) -> (u32, u32) {
    let rest = rest.trim();
    if rest.is_empty() {
        return (0, u32::MAX);
    }
    if let Some((a, b)) = rest.split_once('-') {
        (
            a.trim().parse().unwrap_or(0),
            b.trim().parse().unwrap_or(u32::MAX),
        )
    } else {
        let n = rest.parse().unwrap_or(0);
        (n, n)
    }
}

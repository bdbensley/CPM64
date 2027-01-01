//! CPM64 BASIC — a BASIC-E style language for CPM64.
//!
//! In the tradition of BASIC-E by Gordon Eubanks, its original
//! author. CPM64 implementation by Brett Bensley and Mark Bensley;
//! independent work, not affiliated with or endorsed by Gordon
//! Eubanks.
//!
//! One engine, two ways to run: the `BASIC` transient is an
//! interpreter (REPL: enter numbered lines, LIST, RUN, LOAD, SAVE)
//! and a compiler (`COMPILE` writes a standalone native CPM64
//! program: the BASICRT runtime stub with this crate's bytecode
//! appended, runnable from `A>` with no BASIC present). Both paths
//! compile source to the same bytecode and execute it on the same
//! VM, so what you test in the interpreter is what the compiled
//! program does.
//!
//! Compatibility: classic BASIC-E source (the 1976 language by
//! Gordon Eubanks) loads and runs with as little editing as
//! possible -- DEF FN, FILE with sequential and random-access
//! blocked records, READ #/PRINT # with record numbers, IF END,
//! ON GOTO/GOSUB, TAB/POS/FRE, COSH/SINH/TAN, dotted identifiers,
//! backslash line continuation, REMARK, GO TO/GO SUB, word
//! relational operators, and -1 for true are all supported.
//!
//! There is deliberately **no PEEK and no POKE** (Brett's rule):
//! programs reach the operating system through the `BDOS(fn, arg)`
//! function and the COLOR/FONT/CLS statements instead of touching
//! memory. 8080 port access (INP/OUT) is likewise not part of
//! CPM64 BASIC; those statements parse, then explain themselves.
//!
//! This crate is pure (`no_std` + alloc, host-testable); all I/O
//! goes through the [`Host`] trait.

#![no_std]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

mod parse;
mod vm;

pub use vm::{compile_program, run_bytecode, run_source, Bytecode};

/// Compiled-program layout: the BASICRT runtime stub is padded to
/// this many bytes, then the bytecode follows. The program loads
/// at 0x400100, so bytecode lives at 0x400100 + RUNTIME_PAD, well
/// below the program heap at 0x480000.
pub const RUNTIME_PAD: usize = 192 * 1024;
pub const BYTECODE_ADDR: usize = 0x400100 + RUNTIME_PAD;

/// Strip a trailing `.ext` (given without the dot) from a file
/// name, case-insensitively: `test1.bas`, `TEST1.BAS` and
/// `Test1.Bas` all strip to their stem. A name without that
/// extension is returned unchanged.
pub fn strip_ext_ci<'a>(name: &'a str, ext: &str) -> &'a str {
    let bytes = name.as_bytes();
    let suffix_len = ext.len() + 1;
    if bytes.len() > suffix_len
        && bytes[bytes.len() - suffix_len] == b'.'
        && bytes[bytes.len() - ext.len()..].eq_ignore_ascii_case(ext.as_bytes())
    {
        &name[..bytes.len() - suffix_len]
    } else {
        name
    }
}

/// Default COMPILE output name for a loaded source file: the
/// source stem in upper case with `.BIN`, so `LOAD test1.bas`
/// then bare `COMPILE` offers `TEST1.BIN` (Brett's Dell photo
/// 2027-01-01 showed `test1.bas.BIN`: only an upper-case `.BAS`
/// was being stripped). A stemless name falls back to
/// `PROGRAM.BIN`.
pub fn default_compile_name(source_name: &str) -> String {
    let stem = strip_ext_ci(source_name.trim(), "bas");
    if stem.is_empty() {
        String::from("PROGRAM.BIN")
    } else {
        format!("{}.BIN", stem.to_ascii_uppercase())
    }
}

/// A BASIC value: a number (f64) or a string. Variables ending in
/// `$` hold strings, `%` hold integers (truncated on store), the
/// rest hold numbers.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Num(f64),
    Str(String),
}

impl Value {
    pub fn num(&self) -> Result<f64, String> {
        match self {
            Value::Num(n) => Ok(*n),
            Value::Str(s) => parse_number(s)
                .ok_or_else(|| format!("expected a number, got \"{s}\"")),
        }
    }
    pub fn string(&self) -> String {
        match self {
            Value::Num(n) => format_number(*n),
            Value::Str(s) => s.clone(),
        }
    }
    pub fn truthy(&self) -> Result<bool, String> {
        Ok(self.num()? != 0.0)
    }
}

// Float helpers (no libm/std float methods in no_std).
pub fn ftrunc(n: f64) -> f64 { (n as i64) as f64 }
pub fn ffloor(n: f64) -> f64 { let t = ftrunc(n); if n < t { t - 1.0 } else { t } }
pub fn fabs(n: f64) -> f64 { if n < 0.0 { -n } else { n } }
pub fn fround(n: f64) -> f64 { ffloor(n + 0.5) }

/// Parse a number the way BASIC does: leading spaces, sign,
/// digits, fraction, exponent. Returns None if no digits.
pub fn parse_number(s: &str) -> Option<f64> {
    let b = s.trim().as_bytes();
    let mut i = 0;
    let mut neg = false;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        neg = b[i] == b'-';
        i += 1;
    }
    let mut val = 0.0f64;
    let mut digits = false;
    while i < b.len() && b[i].is_ascii_digit() {
        val = val * 10.0 + (b[i] - b'0') as f64;
        i += 1;
        digits = true;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let mut place = 0.1;
        while i < b.len() && b[i].is_ascii_digit() {
            val += (b[i] - b'0') as f64 * place;
            place /= 10.0;
            i += 1;
            digits = true;
        }
    }
    if !digits {
        return None;
    }
    if i < b.len() && (b[i] == b'E' || b[i] == b'e') {
        let mut j = i + 1;
        let mut eneg = false;
        if j < b.len() && (b[j] == b'-' || b[j] == b'+') {
            eneg = b[j] == b'-';
            j += 1;
        }
        let mut exp = 0i32;
        let mut edigits = false;
        while j < b.len() && b[j].is_ascii_digit() {
            exp = exp * 10 + (b[j] - b'0') as i32;
            j += 1;
            edigits = true;
        }
        if edigits {
            let mut mult = 1.0f64;
            for _ in 0..exp.min(308) {
                mult *= 10.0;
            }
            val = if eneg { val / mult } else { val * mult };
        }
    }
    Some(if neg { -val } else { val })
}

/// Format a number for PRINT/STR$: integers without a decimal
/// point, fractions trimmed to 6 decimal places.
pub fn format_number(n: f64) -> String {
    if n != n {
        return String::from("NaN");
    }
    if fabs(n) > 1.7976931348623157e308 {
        return String::from(if n > 0.0 { "Inf" } else { "-Inf" });
    }
    if n == ftrunc(n) && fabs(n) < 1e15 {
        return format!("{}", n as i64);
    }
    let neg = n < 0.0;
    let a = fabs(n);
    let int_part = ftrunc(a) as u64;
    let mut frac = a - int_part as f64;
    let mut digits = String::new();
    for _ in 0..6 {
        frac *= 10.0;
        let d = ftrunc(frac) as u32;
        digits.push((b'0' + d.min(9) as u8) as char);
        frac -= d as f64;
    }
    while digits.ends_with('0') {
        digits.pop();
    }
    if digits.is_empty() {
        format!("{}{}", if neg { "-" } else { "" }, int_part)
    } else {
        format!("{}{}.{}", if neg { "-" } else { "" }, int_part, digits)
    }
}

/// Everything the VM needs from the outside world. The CPM64
/// transients implement this over BDOS; host tests use a mock.
pub trait Host {
    fn print(&mut self, s: &str);
    /// Read one console line (without the newline).
    fn read_line(&mut self) -> String;
    /// Whole file, None if it does not exist.
    fn read_file(&mut self, name: &str) -> Option<Vec<u8>>;
    /// Replace/create a whole file. False on error.
    fn write_file(&mut self, name: &str, data: &[u8]) -> bool;
    /// Delete a file. False if it did not exist / could not go.
    fn delete_file(&mut self, _name: &str) -> bool {
        false
    }
    /// BDOS(fn, arg) — the sanctioned way to reach the OS.
    fn bdos(&mut self, func: i64, arg: i64) -> i64;
    /// COLOR fg$ [, bg$] by DEVICE palette name. False if unknown.
    fn color(&mut self, fg: &str, bg: Option<&str>) -> bool;
    /// FONT n (1-4). False if out of range.
    fn font(&mut self, n: i64) -> bool;
    fn cls(&mut self);
}

/// Split source text into logical lines the classic way:
/// a backslash as the last character continues the statement on
/// the next physical line, a leading `$` compiler-option line is
/// accepted and ignored, ^Z ends the source, and a standalone END
/// statement ends the source program (anything after it is
/// ignored, as in classic BASIC-E).
pub fn logical_lines(source: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut pending = String::new();
    let mut first = true;
    for raw in source.lines() {
        let mut line = raw.trim_end_matches('\r');
        if let Some(z) = line.find('\u{1a}') {
            line = &line[..z];
            if !pending.is_empty() {
                pending.push(' ');
            }
            pending.push_str(line);
            if !pending.trim().is_empty() {
                out.push(core::mem::take(&mut pending));
            }
            break;
        }
        if first && pending.is_empty() && line.starts_with('$') {
            // Classic compiler-option line ($A $B ...): accept, ignore.
            first = false;
            continue;
        }
        if !line.trim().is_empty() {
            first = false;
        }
        let trimmed_end = line.trim_end();
        if let Some(stripped) = trimmed_end.strip_suffix('\\') {
            if !pending.is_empty() {
                pending.push(' ');
            }
            pending.push_str(stripped);
            continue;
        }
        if !pending.is_empty() {
            pending.push(' ');
            pending.push_str(line);
            out.push(core::mem::take(&mut pending));
        } else {
            out.push(String::from(line));
        }
        // Standalone END terminates the source program.
        let last = out.last().map(|l| l.trim()).unwrap_or("");
        let digits: usize = last.chars().take_while(|c| c.is_ascii_digit()).count();
        let body = last[digits..].trim().to_ascii_uppercase();
        if body == "END" || body.starts_with("END:") || body.starts_with("END ") {
            break;
        }
    }
    if !pending.trim().is_empty() {
        out.push(pending);
    }
    out
}

/// A program being edited in the interpreter: numbered lines.
/// Lines entered at the prompt are kept in number order; a loaded
/// file keeps its written order (classic BASIC-E line numbers are
/// labels and need not ascend).
#[derive(Clone, Default)]
pub struct Program {
    pub lines: Vec<(u32, String)>,
}

impl Program {
    pub fn new() -> Program {
        Program::default()
    }
    /// Insert/replace a line; empty text deletes it. New lines go
    /// in number order (the interpreter editing model).
    pub fn set_line(&mut self, number: u32, text: &str) {
        let text = text.trim();
        if let Some(slot) = self.lines.iter_mut().find(|(n, _)| *n == number) {
            if text.is_empty() {
                self.lines.retain(|(n, _)| *n != number);
            } else {
                slot.1 = String::from(text);
            }
            return;
        }
        if text.is_empty() {
            return;
        }
        let at = self
            .lines
            .iter()
            .position(|(n, _)| *n > number)
            .unwrap_or(self.lines.len());
        self.lines.insert(at, (number, String::from(text)));
    }
    pub fn get_line(&self, number: u32) -> Option<&str> {
        self.lines
            .iter()
            .find(|(n, _)| *n == number)
            .map(|(_, t)| t.as_str())
    }
    pub fn clear(&mut self) {
        self.lines.clear();
    }
    /// Lines for LIST: sorted by line number, as classic BASIC
    /// lists them. Stored/source order is preserved for RUN and
    /// SAVE (line numbers are labels; fall-through follows the
    /// written order, so sorting the program itself could
    /// change what it does). Brett's TEST1.BAS lists 90 END
    /// after 200 in the file; LIST shows it in number order.
    pub fn listing(&self) -> Vec<(u32, String)> {
        let mut lines = self.lines.clone();
        lines.sort_by_key(|(n, _)| *n);
        lines
    }
    /// Source text, "10 PRINT ..." per line, in stored order.
    pub fn source(&self) -> String {
        let mut out = String::new();
        for (n, text) in &self.lines {
            out.push_str(&format!("{n} {text}\n"));
        }
        out
    }
    /// Load from source text, keeping the written order. Lines
    /// without numbers are given unused numbers (10, 20, 30...
    /// skipping labels the program itself uses), so an unnumbered
    /// line can never overwrite a labelled one.
    pub fn load_source(&mut self, source: &str) {
        self.clear();
        let logical = logical_lines(source);
        let mut used: Vec<u32> = Vec::new();
        for line in &logical {
            let t = line.trim();
            let digits: usize = t.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits > 0 {
                if let Ok(n) = t[..digits].parse::<u32>() {
                    used.push(n);
                }
            }
        }
        let mut next = 10u32;
        let fresh = |used: &Vec<u32>, next: &mut u32| -> u32 {
            while used.contains(next) {
                *next += 10;
            }
            let n = *next;
            *next += 10;
            n
        };
        for raw in &logical {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            let digits: usize = line.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits > 0 {
                if let Ok(n) = line[..digits].parse::<u32>() {
                    let body = line[digits..].trim();
                    if !body.is_empty() {
                        self.lines.push((n, String::from(body)));
                    }
                    continue;
                }
            }
            let n = fresh(&used, &mut next);
            used.push(n);
            self.lines.push((n, String::from(line)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_default_strips_bas_any_case() {
        // Brett's Dell photo 2027-01-01: LOAD test1.bas, bare
        // COMPILE offered test1.bas.BIN. The default must strip
        // .bas whatever case it was typed in.
        for name in ["test1.bas", "TEST1.BAS", "Test1.Bas", "tEsT1.bAs"] {
            assert_eq!(default_compile_name(name), "TEST1.BIN", "{name}");
        }
        assert_eq!(default_compile_name("test1"), "TEST1.BIN");
        assert_eq!(default_compile_name("PROGRAM.BAS"), "PROGRAM.BIN");
        assert_eq!(default_compile_name("a:test1.bas"), "A:TEST1.BIN");
        // Only one extension strips, and only .bas.
        assert_eq!(default_compile_name("test1.bas.bas"), "TEST1.BAS.BIN");
        assert_eq!(default_compile_name("notes.txt"), "NOTES.TXT.BIN");
        assert_eq!(strip_ext_ci("test1.bin", "bin"), "test1");
        assert_eq!(strip_ext_ci("TEST1.BIN", "bin"), "TEST1");
        assert_eq!(strip_ext_ci("test1.bas", "bin"), "test1.bas");
    }
}

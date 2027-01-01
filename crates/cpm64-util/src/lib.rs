//! Pure helpers shared by the CPM64 transient commands (PIP, STAT,
//! DUMP, ED, DEVICE) and the kernel's boot-time DEVICE.CFG reader.
//! No I/O here: parsers, the colour palette, and the ED line buffer,
//! all host-testable.
//!
//! In tribute to Gary Kildall (1942-1994), creator of CP/M.
//! By Brett Bensley and Mark Bensley.

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

pub mod fat;

/// Tribute line printed by every transient's banner/help.
pub const TRIBUTE: &str = "In tribute to Gary Kildall (1942-1994), creator of CP/M.";
/// Authorship line printed by every transient's banner/help.
pub const AUTHORS: &str = "By Brett Bensley and Mark Bensley.";
/// Support line (Brett's standing rule for his software).
pub const SUPPORT: &str =
    "Support: Venmo @Brett-Bensley-2, PayPal paypal.me/BrettBensley or bdbensley@gmail.com";

// ---------------------------------------------------------------------
// Colour palette (DEVICE CONSOLE COLOR=...)
// ---------------------------------------------------------------------

/// One named console colour. RGB is 0xRRGGBB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NamedColor {
    pub name: &'static str,
    pub rgb: u32,
}

/// The DEVICE palette: classic terminal colours plus amber/green
/// phosphor for the history-minded.
pub const PALETTE: &[NamedColor] = &[
    NamedColor { name: "BLACK", rgb: 0x000000 },
    NamedColor { name: "BLUE", rgb: 0x0000AA },
    NamedColor { name: "GREEN", rgb: 0x00AA00 },
    NamedColor { name: "CYAN", rgb: 0x00AAAA },
    NamedColor { name: "RED", rgb: 0xAA0000 },
    NamedColor { name: "MAGENTA", rgb: 0xAA00AA },
    NamedColor { name: "BROWN", rgb: 0xAA5500 },
    NamedColor { name: "WHITE", rgb: 0xAAAAAA },
    NamedColor { name: "GRAY", rgb: 0x555555 },
    NamedColor { name: "BRIGHTBLUE", rgb: 0x5555FF },
    NamedColor { name: "BRIGHTGREEN", rgb: 0x55FF55 },
    NamedColor { name: "BRIGHTCYAN", rgb: 0x55FFFF },
    NamedColor { name: "BRIGHTRED", rgb: 0xFF5555 },
    NamedColor { name: "BRIGHTMAGENTA", rgb: 0xFF55FF },
    NamedColor { name: "YELLOW", rgb: 0xFFFF55 },
    NamedColor { name: "BRIGHTWHITE", rgb: 0xFFFFFF },
    NamedColor { name: "AMBER", rgb: 0xFFB000 },
    NamedColor { name: "PHOSPHOR", rgb: 0x33FF33 },
];

/// Look a colour up by name (case-insensitive; spaces, '-' and '_'
/// ignored, so "bright green" and "BRIGHT-GREEN" both work).
pub fn color_by_name(name: &str) -> Option<NamedColor> {
    let want: String = name
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '_'))
        .map(|c| c.to_ascii_uppercase())
        .collect();
    PALETTE.iter().copied().find(|c| c.name == want)
}

/// Name of an RGB value if it is in the palette.
pub fn color_name(rgb: u32) -> Option<&'static str> {
    PALETTE.iter().find(|c| c.rgb == rgb).map(|c| c.name)
}

/// Default console colours: white on black.
pub const DEFAULT_FG: u32 = 0xFFFFFF;
pub const DEFAULT_BG: u32 = 0x000000;

// ---------------------------------------------------------------------
// Filespecs: [d:]NAME[.EXT] with ? and * wildcards
// ---------------------------------------------------------------------

/// A parsed filespec. `drive` is 0=A..25=Z or None for current.
/// Name/ext are uppercased, `*` already expanded to `?`s, but not
/// space-padded (use [`Filespec::fcb_pattern`] for that).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filespec {
    pub drive: Option<u8>,
    pub name: String,
    pub ext: String,
}

impl Filespec {
    pub fn has_wildcards(&self) -> bool {
        self.name.contains('?') || self.ext.contains('?')
    }

    /// Space-padded 8.3 pattern with '?' wildcards, for an FCB.
    pub fn fcb_pattern(&self) -> ([u8; 8], [u8; 3]) {
        let mut name = [b' '; 8];
        let mut ext = [b' '; 3];
        for (i, b) in self.name.bytes().take(8).enumerate() {
            name[i] = b;
        }
        for (i, b) in self.ext.bytes().take(3).enumerate() {
            ext[i] = b;
        }
        (name, ext)
    }

    /// "B:NAME.EXT" display form (drive letter only if present).
    pub fn display(&self) -> String {
        let mut s = String::new();
        if let Some(d) = self.drive {
            s.push((b'A' + d) as char);
            s.push(':');
        }
        s.push_str(&self.name);
        if !self.ext.is_empty() {
            s.push('.');
            s.push_str(&self.ext);
        }
        s
    }

    /// Does this pattern match a concrete 8.3 name (space-padded
    /// fields, as in a directory entry)? '?' matches any one
    /// character including a padding space.
    pub fn matches(&self, name: &[u8; 8], ext: &[u8; 3]) -> bool {
        let (pn, pe) = self.fcb_pattern();
        pn.iter().zip(name).all(|(p, c)| *p == b'?' || p == c)
            && pe.iter().zip(ext).all(|(p, c)| *p == b'?' || p == c)
    }
}

fn expand_wild(part: &str, width: usize) -> Option<String> {
    let mut out = String::new();
    for ch in part.chars() {
        if ch == '*' {
            while out.len() < width {
                out.push('?');
            }
        } else {
            if !(ch.is_ascii_alphanumeric() || matches!(ch, '?' | '_' | '-' | '$' | '~')) {
                return None;
            }
            out.push(ch.to_ascii_uppercase());
        }
        if out.len() > width {
            return None;
        }
    }
    Some(out)
}

/// Parse `[d:]name[.ext]`. `*` expands to `?`s (CP/M style).
/// A bare `d:` parses as drive + `*.*` (whole drive), which is
/// what PIP/STAT want. Returns None on invalid input.
pub fn parse_filespec(s: &str) -> Option<Filespec> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (drive, rest) = if s.len() >= 2 && s.as_bytes()[1] == b':' {
        let d = s.as_bytes()[0].to_ascii_uppercase();
        if !d.is_ascii_uppercase() {
            return None;
        }
        (Some(d - b'A'), &s[2..])
    } else {
        (None, s)
    };
    if rest.is_empty() {
        return Some(Filespec {
            drive,
            name: "????????".into(),
            ext: "???".into(),
        });
    }
    let (name_part, ext_part) = match rest.split_once('.') {
        Some((n, e)) => (n, e),
        None => (rest, ""),
    };
    if name_part.is_empty() {
        return None;
    }
    Some(Filespec {
        drive,
        name: expand_wild(name_part, 8)?,
        ext: expand_wild(ext_part, 3)?,
    })
}

/// Is this token a CP/M logical device name (CON:, LST:, NUL:, ...)?
/// Returns the uppercased device name without the colon.
pub fn device_name(s: &str) -> Option<&'static str> {
    let t = s.trim().trim_end_matches(':');
    for dev in ["CON", "LST", "NUL", "RDR", "PUN"] {
        if t.eq_ignore_ascii_case(dev) {
            return Some(dev);
        }
    }
    None
}

// ---------------------------------------------------------------------
// PIP command line: PIP dest=src[,src...]  (options in [brackets])
// ---------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PipEndpoint {
    Device(&'static str),
    File(Filespec),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipCommand {
    pub dest: PipEndpoint,
    pub sources: Vec<PipEndpoint>,
    /// [T] text mode: stop each source at ^Z, ensure trailing CRLF.
    pub text: bool,
    /// [V] verify after write (re-read and compare).
    pub verify: bool,
}

/// Parse the PIP argument tail (everything after "PIP").
/// Classic form: `PIP B:=A:*.TXT`, `PIP CON:=README.TXT`,
/// `PIP NEW.TXT=OLD.TXT`, `PIP ALL.TXT=A.TXT,B.TXT[T]`.
pub fn parse_pip(args: &str) -> Option<PipCommand> {
    let args = args.trim();
    let (body, text, verify) = strip_options(args)?;
    let (dest_s, src_s) = body.split_once('=')?;
    let dest = parse_endpoint(dest_s.trim())?;
    let mut sources = Vec::new();
    for part in src_s.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        sources.push(parse_endpoint(part)?);
    }
    if sources.is_empty() {
        return None;
    }
    Some(PipCommand { dest, sources, text, verify })
}

fn parse_endpoint(s: &str) -> Option<PipEndpoint> {
    if let Some(dev) = device_name(s) {
        // Only CON:/LST:/NUL: are meaningful endpoints here.
        return match dev {
            "CON" | "LST" | "NUL" => Some(PipEndpoint::Device(dev)),
            _ => None,
        };
    }
    // A bare drive as destination means "same names on that drive";
    // parse_filespec turns "B:" into B:*.* which PIP interprets.
    parse_filespec(s).map(PipEndpoint::File)
}

fn strip_options(args: &str) -> Option<(&str, bool, bool)> {
    let mut text = false;
    let mut verify = false;
    let mut body = args;
    if let Some(open) = args.rfind('[') {
        if !args.ends_with(']') {
            return None;
        }
        for ch in args[open + 1..args.len() - 1].chars() {
            match ch.to_ascii_uppercase() {
                'T' => text = true,
                'V' => verify = true,
                ' ' => {}
                _ => return None,
            }
        }
        body = args[..open].trim_end();
    }
    Some((body, text, verify))
}

// ---------------------------------------------------------------------
// DEVICE command line + DEVICE.CFG persistence
// ---------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceCommand {
    /// DEVICE  /  DEVICE CONSOLE  — list everything / one device.
    List(Option<String>),
    /// DEVICE CONSOLE COLOR=GREEN ON BLACK (either side optional).
    SetColor { fg: Option<NamedColor>, bg: Option<NamedColor> },
    /// DEVICE CONSOLE FONT=1..4 (glyph scale; LARGE=2, NORMAL=1).
    SetFont { scale: u32 },
    /// DEVICE CONSOLE CURSOR=BLOCK/UNDERLINE/OFF.
    SetCursor { style: CursorStyle },
    /// DEVICE CONSOLE RESET — white on black, normal font,
    /// block cursor, config removed.
    Reset,
}

/// Console cursor style (DEVICE / DEVICE.CFG CONSOLE.CURSOR).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CursorStyle {
    #[default]
    Block,
    Underline,
    Off,
}

impl CursorStyle {
    pub fn code(self) -> u32 {
        match self { CursorStyle::Block => 0, CursorStyle::Underline => 1, CursorStyle::Off => 2 }
    }
    pub fn from_code(code: u32) -> Option<Self> {
        match code { 0 => Some(CursorStyle::Block), 1 => Some(CursorStyle::Underline), 2 => Some(CursorStyle::Off), _ => None }
    }
    pub fn name(self) -> &'static str {
        match self { CursorStyle::Block => "BLOCK", CursorStyle::Underline => "UNDERLINE", CursorStyle::Off => "OFF" }
    }
}

/// Parse BLOCK / UNDERLINE (also LINE) / OFF (also NONE).
pub fn parse_cursor_style(s: &str) -> Option<CursorStyle> {
    match s.trim().to_ascii_uppercase().as_str() {
        "BLOCK" => Some(CursorStyle::Block),
        "UNDERLINE" | "LINE" => Some(CursorStyle::Underline),
        "OFF" | "NONE" => Some(CursorStyle::Off),
        _ => None,
    }
}

/// Font scale 1..=4, or aliases NORMAL=1, LARGE/BIG=2 (also 1X..4X).
pub fn parse_font_scale(s: &str) -> Option<u32> {
    match s.trim().to_ascii_uppercase().as_str() {
        "NORMAL" | "SMALL" | "1" | "1X" => Some(1),
        "LARGE" | "BIG" | "2" | "2X" => Some(2),
        "3" | "3X" => Some(3),
        "4" | "4X" => Some(4),
        _ => None,
    }
}

/// Parse the DEVICE argument tail.
pub fn parse_device(args: &str) -> Option<DeviceCommand> {
    let args = args.trim();
    if args.is_empty() {
        return Some(DeviceCommand::List(None));
    }
    let upper: String = args.chars().map(|c| c.to_ascii_uppercase()).collect();
    let mut words = upper.split_whitespace();
    let first = words.next()?;
    if first != "CONSOLE" {
        // DEVICE <name> lists one device; anything else is an error
        // the caller reports with the known-device list.
        if words.next().is_none() {
            return Some(DeviceCommand::List(Some(first.into())));
        }
        return None;
    }
    let rest: Vec<&str> = words.collect();
    if rest.is_empty() {
        return Some(DeviceCommand::List(Some("CONSOLE".into())));
    }
    if rest == ["RESET"] {
        return Some(DeviceCommand::Reset);
    }
    let joined = rest.join(" ");
    if let Some(spec) = joined.strip_prefix("FONT=") {
        return parse_font_scale(spec.trim()).map(|scale| DeviceCommand::SetFont { scale });
    }
    if let Some(spec) = joined.strip_prefix("CURSOR=") {
        return parse_cursor_style(spec.trim()).map(|style| DeviceCommand::SetCursor { style });
    }
    // COLOR=<fg> [ON <bg>]  |  COLOR=ON <bg>  |  COLOR=<fg>
    let spec = joined.strip_prefix("COLOR=")?.trim();
    if spec.is_empty() {
        return None;
    }
    let (fg_s, bg_s) = match spec.split_once(" ON ") {
        Some((f, b)) => (f.trim(), Some(b.trim())),
        None => {
            if let Some(b) = spec.strip_prefix("ON ") {
                ("", Some(b.trim()))
            } else {
                (spec, None)
            }
        }
    };
    let fg = if fg_s.is_empty() { None } else { Some(color_by_name(fg_s)?) };
    let bg = match bg_s {
        None => None,
        Some(b) => Some(color_by_name(b)?),
    };
    if fg.is_none() && bg.is_none() {
        return None;
    }
    Some(DeviceCommand::SetColor { fg, bg })
}

/// DEVICE.CFG: plain text, easy to read and edit by hand (ED can
/// edit it on-machine). Format rules:
/// * `#` starts a comment line; blank lines are fine.
/// * Settings are simple `KEY=VALUE` lines, e.g.
///   `CONSOLE.FOREGROUND=GREEN`.
/// * The parser is forgiving: case and spaces around `=` do not
///   matter, unknown keys/lines are ignored with a warning, never
///   a failure. Missing keys keep the documented defaults.

/// The default DEVICE.CFG, fully commented. DEVICE writes this
/// (with the chosen colours filled in) when no config exists yet.
pub fn format_device_cfg(fg: u32, bg: u32, font_scale: u32, cursor: CursorStyle) -> String {
    let fg_name = color_name(fg).unwrap_or("BRIGHTWHITE");
    let bg_name = color_name(bg).unwrap_or("BLACK");
    let font_name = font_scale.clamp(1, 4);
    let cursor_name = cursor.name();
    alloc::format!(
        "# CPM64 device configuration\r\n\
         # Written by DEVICE; edit freely with ED, then reboot.\r\n\
         # Lines starting with # are comments. Settings look like:\r\n\
         #   KEY=VALUE\r\n\
         # Unknown lines are ignored (DEVICE warns, nothing breaks).\r\n\
         #\r\n\
         # Console colours. Names: BLACK BLUE GREEN CYAN RED MAGENTA\r\n\
         # BROWN WHITE GRAY BRIGHTBLUE BRIGHTGREEN BRIGHTCYAN\r\n\
         # BRIGHTRED BRIGHTMAGENTA YELLOW BRIGHTWHITE AMBER PHOSPHOR\r\n\
         # Defaults if a line is missing: FOREGROUND=BRIGHTWHITE,\r\n\
         # BACKGROUND=BLACK (white on black), FONT=1, CURSOR=BLOCK.\r\n\
         # Console font size: CONSOLE.FONT=1 to 4 (glyph scale;\r\n\
         # 1 normal, 2 large, 3 and 4 bigger, fewer cols/rows).\r\n\
         # Cursor style: CONSOLE.CURSOR=BLOCK (blinking block),\r\n\
         # UNDERLINE, or OFF.\r\n\
         CONSOLE.FOREGROUND={fg_name}\r\n\
         CONSOLE.BACKGROUND={bg_name}\r\n\
         CONSOLE.FONT={font_name}\r\n\
         CONSOLE.CURSOR={cursor_name}\r\n"
    )
}

/// Result of parsing DEVICE.CFG: colours plus human warnings for
/// anything ignored (unknown key, unknown colour, malformed line).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceCfg {
    pub fg: u32,
    pub bg: u32,
    /// CONSOLE.FONT=1..4 glyph scale; default 1.
    pub font_scale: u32,
    /// CONSOLE.CURSOR=BLOCK/UNDERLINE/OFF; default BLOCK.
    pub cursor: CursorStyle,
    pub warnings: Vec<String>,
}

/// Parse DEVICE.CFG text. Forgiving by design (see above).
pub fn parse_device_cfg(text: &str) -> DeviceCfg {
    let mut cfg = DeviceCfg { fg: DEFAULT_FG, bg: DEFAULT_BG, font_scale: 1, cursor: CursorStyle::Block, warnings: Vec::new() };
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim().trim_end_matches('\u{1a}').trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            cfg.warnings.push(alloc::format!(
                "DEVICE.CFG line {} ignored (not KEY=VALUE): {line}",
                i + 1
            ));
            continue;
        };
        let key_norm: String = key
            .trim()
            .chars()
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let value = value.trim();
        // Accept CONSOLE.FOREGROUND / CONSOLE_FOREGROUND / FOREGROUND
        // (and BACKGROUND spellings) so hand edits are hard to get wrong.
        let is_fg = matches!(
            key_norm.as_str(),
            "CONSOLE.FOREGROUND" | "CONSOLE_FOREGROUND" | "FOREGROUND" | "CONSOLE.FG" | "FG"
        );
        let is_bg = matches!(
            key_norm.as_str(),
            "CONSOLE.BACKGROUND" | "CONSOLE_BACKGROUND" | "BACKGROUND" | "CONSOLE.BG" | "BG"
        );
        let is_font = matches!(
            key_norm.as_str(),
            "CONSOLE.FONT" | "CONSOLE_FONT" | "FONT" | "CONSOLE.FONT_SIZE" | "FONT_SIZE"
        );
        let is_cursor = matches!(
            key_norm.as_str(),
            "CONSOLE.CURSOR" | "CONSOLE_CURSOR" | "CURSOR"
        );
        if is_cursor {
            match parse_cursor_style(value) {
                Some(style) => cfg.cursor = style,
                None => cfg.warnings.push(alloc::format!(
                    "DEVICE.CFG line {} ignored (unknown cursor '{value}'; use BLOCK, UNDERLINE or OFF)",
                    i + 1
                )),
            }
        } else if is_font {
            match parse_font_scale(value) {
                Some(scale) => cfg.font_scale = scale,
                None => cfg.warnings.push(alloc::format!(
                    "DEVICE.CFG line {} ignored (unknown font '{value}'; use 1 to 4)",
                    i + 1
                )),
            }
        } else if is_fg || is_bg {
            match color_by_name(value) {
                Some(c) => {
                    if is_fg { cfg.fg = c.rgb } else { cfg.bg = c.rgb }
                }
                None => cfg.warnings.push(alloc::format!(
                    "DEVICE.CFG line {} ignored (unknown colour '{value}')",
                    i + 1
                )),
            }
        } else {
            cfg.warnings.push(alloc::format!(
                "DEVICE.CFG line {} ignored (unknown setting '{key_norm}')",
                i + 1
            ));
        }
    }
    cfg
}

/// Rewrite DEVICE.CFG with new colours, preserving the existing
/// file's comments and any other lines: only the FOREGROUND /
/// BACKGROUND values change in place. Missing keys are appended
/// (with a short comment). With no existing file, writes the
/// fully commented default.
pub fn rewrite_device_cfg(existing: Option<&str>, fg: u32, bg: u32, font_scale: u32, cursor: CursorStyle) -> String {
    let Some(existing) = existing.filter(|t| !t.trim().is_empty()) else {
        return format_device_cfg(fg, bg, font_scale, cursor);
    };
    let fg_name = color_name(fg).unwrap_or("BRIGHTWHITE");
    let bg_name = color_name(bg).unwrap_or("BLACK");
    let mut out = String::new();
    let font_name = font_scale.clamp(1, 4);
    let cursor_name = cursor.name();
    let mut seen_fg = false;
    let mut seen_bg = false;
    let mut seen_font = false;
    let mut seen_cursor = false;
    for raw in existing.lines() {
        let line = raw.trim_end_matches('\u{1a}');
        let trimmed = line.trim();
        let mut replaced = false;
        if !trimmed.starts_with('#') && !trimmed.starts_with(';') {
            if let Some((key, _)) = trimmed.split_once('=') {
                let key_norm: String =
                    key.trim().chars().map(|c| c.to_ascii_uppercase()).collect();
                if matches!(
                    key_norm.as_str(),
                    "CONSOLE.FOREGROUND" | "CONSOLE_FOREGROUND" | "FOREGROUND" | "CONSOLE.FG" | "FG"
                ) {
                    out.push_str(&alloc::format!("CONSOLE.FOREGROUND={fg_name}\r\n"));
                    seen_fg = true;
                    replaced = true;
                } else if matches!(
                    key_norm.as_str(),
                    "CONSOLE.BACKGROUND" | "CONSOLE_BACKGROUND" | "BACKGROUND" | "CONSOLE.BG" | "BG"
                ) {
                    out.push_str(&alloc::format!("CONSOLE.BACKGROUND={bg_name}\r\n"));
                    seen_bg = true;
                    replaced = true;
                } else if matches!(
                    key_norm.as_str(),
                    "CONSOLE.FONT" | "CONSOLE_FONT" | "FONT" | "CONSOLE.FONT_SIZE" | "FONT_SIZE"
                ) {
                    out.push_str(&alloc::format!("CONSOLE.FONT={font_name}\r\n"));
                    seen_font = true;
                    replaced = true;
                } else if matches!(
                    key_norm.as_str(),
                    "CONSOLE.CURSOR" | "CONSOLE_CURSOR" | "CURSOR"
                ) {
                    out.push_str(&alloc::format!("CONSOLE.CURSOR={cursor_name}\r\n"));
                    seen_cursor = true;
                    replaced = true;
                }
            }
        }
        if !replaced && !trimmed.is_empty() || !replaced && trimmed.is_empty() {
            out.push_str(line.trim_end_matches('\r'));
            out.push_str("\r\n");
        }
    }
    if !seen_fg {
        out.push_str("# Console text colour (added by DEVICE)\r\n");
        out.push_str(&alloc::format!("CONSOLE.FOREGROUND={fg_name}\r\n"));
    }
    if !seen_bg {
        out.push_str("# Console background colour (added by DEVICE)\r\n");
        out.push_str(&alloc::format!("CONSOLE.BACKGROUND={bg_name}\r\n"));
    }
    if !seen_font {
        out.push_str("# Console font size 1 to 4 (added by DEVICE)\r\n");
        out.push_str(&alloc::format!("CONSOLE.FONT={font_name}\r\n"));
    }
    if !seen_cursor {
        out.push_str("# Cursor style BLOCK, UNDERLINE or OFF (added by DEVICE)\r\n");
        out.push_str(&alloc::format!("CONSOLE.CURSOR={cursor_name}\r\n"));
    }
    out
}

// ---------------------------------------------------------------------
// ED line buffer (classic ED, for fun and history)
// ---------------------------------------------------------------------

/// The ED text buffer: a list of lines (no terminators), a current
/// line pointer (CP), classic ED style. Line numbers in commands
/// are 1-based; internally CP is a 0-based index, and CP == len
/// means "past the last line" (append position).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EdBuffer {
    pub lines: Vec<String>,
    pub cp: usize,
}

impl EdBuffer {
    pub fn from_text(text: &str) -> Self {
        let mut lines: Vec<String> = Vec::new();
        for raw in text.split('\n') {
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            // ^Z ends a CP/M text file.
            let line = match line.find('\u{1a}') {
                Some(i) => &line[..i],
                None => line,
            };
            lines.push(line.into());
            if raw.contains('\u{1a}') {
                break;
            }
        }
        // A trailing newline produces a final empty piece; drop it
        // so "a\n" is one line, not two. Empty text = no lines.
        if lines.last().map(|l| l.is_empty()).unwrap_or(false) {
            lines.pop();
        }
        if text.is_empty() {
            lines.clear();
        }
        EdBuffer { lines, cp: 0 }
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for line in &self.lines {
            out.push_str(line);
            out.push_str("\r\n");
        }
        out.push('\u{1a}');
        out
    }

    /// Insert a line at CP; CP moves past it (classic I command).
    pub fn insert(&mut self, line: String) {
        let at = self.cp.min(self.lines.len());
        self.lines.insert(at, line);
        self.cp = at + 1;
    }

    /// Delete `n` lines starting at CP. Returns how many went.
    pub fn delete(&mut self, n: usize) -> usize {
        let mut done = 0;
        while done < n && self.cp < self.lines.len() {
            self.lines.remove(self.cp);
            done += 1;
        }
        done
    }

    /// Move CP by `delta` lines, clamped to [0, len].
    pub fn move_cp(&mut self, delta: isize) {
        let len = self.lines.len() as isize;
        self.cp = (self.cp as isize + delta).clamp(0, len) as usize;
    }

    /// Substitute first occurrence of `old` with `new` at or after
    /// CP, searching forward (classic S, one replacement). On
    /// success CP moves to the changed line. Returns the line
    /// number (1-based) changed, if any.
    pub fn substitute(&mut self, old: &str, new: &str) -> Option<usize> {
        if old.is_empty() {
            return None;
        }
        for i in self.cp..self.lines.len() {
            if let Some(pos) = self.lines[i].find(old) {
                let mut line = self.lines[i].clone();
                line.replace_range(pos..pos + old.len(), new);
                self.lines[i] = line;
                self.cp = i;
                return Some(i + 1);
            }
        }
        None
    }

    /// Find `needle` at or after CP (classic F). Moves CP to the
    /// matching line; returns its 1-based number.
    pub fn find(&mut self, needle: &str) -> Option<usize> {
        for i in self.cp..self.lines.len() {
            if self.lines[i].contains(needle) {
                self.cp = i;
                return Some(i + 1);
            }
        }
        None
    }
}

/// One parsed ED command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EdCommand {
    /// nT / #T / T — type lines from CP.
    Type(usize),
    /// nL — move CP forward n lines (negative with -nL).
    Move(isize),
    /// I — insert mode (lines until a lone ^Z or empty command end).
    Insert,
    /// nK — kill n lines at CP.
    Kill(usize),
    /// Sold^Znew^Z — substitute.
    Substitute(String, String),
    /// Ftext^Z — find.
    Find(String),
    /// E — end: save and exit.
    End,
    /// Q — quit without saving.
    Quit,
    /// H — help.
    Help,
    /// Bare number — go to that line (1-based; 0 = first line).
    Goto(usize),
}

/// Parse one ED command line. Classic ED separates S/F arguments
/// with ^Z; we also accept the rest of the line for F, and
/// `S/old/new/` as a friendly alternative.
pub fn parse_ed_command(line: &str) -> Option<EdCommand> {
    let line = line.trim_end_matches(['\r', '\n']);
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Some(EdCommand::Move(1)); // bare Enter: next line
    }
    // Optional leading count (digits or # for "all").
    let mut idx = 0;
    let bytes = trimmed.as_bytes();
    let mut count: Option<usize> = None;
    let mut negative = false;
    if bytes[0] == b'-' {
        negative = true;
        idx = 1;
    }
    if idx < bytes.len() && bytes[idx] == b'#' {
        count = Some(usize::MAX);
        idx += 1;
    } else {
        let start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx > start {
            count = trimmed[start..idx].parse().ok();
        }
    }
    if idx >= bytes.len() {
        return count.map(EdCommand::Goto);
    }
    let cmd = (bytes[idx] as char).to_ascii_uppercase();
    let rest = &trimmed[idx + 1..];
    match cmd {
        'T' => Some(EdCommand::Type(count.unwrap_or(1))),
        'L' => {
            let n = count.unwrap_or(1) as isize;
            Some(EdCommand::Move(if negative { -n } else { n }))
        }
        'K' => Some(EdCommand::Kill(count.unwrap_or(1))),
        'I' => Some(EdCommand::Insert),
        'E' => Some(EdCommand::End),
        'Q' => Some(EdCommand::Quit),
        'H' | '?' => Some(EdCommand::Help),
        'F' => {
            let needle = rest.trim_end_matches('\u{1a}');
            if needle.is_empty() {
                None
            } else {
                Some(EdCommand::Find(needle.into()))
            }
        }
        'S' => {
            // S/old/new/  or  Sold^Znew^Z
            if let Some(body) = rest.strip_prefix('/') {
                let mut parts = body.splitn(3, '/');
                let old = parts.next()?;
                let new = parts.next()?;
                if old.is_empty() {
                    return None;
                }
                return Some(EdCommand::Substitute(old.into(), new.into()));
            }
            let mut parts = rest.split('\u{1a}');
            let old = parts.next()?;
            let new = parts.next().unwrap_or("");
            if old.is_empty() {
                None
            } else {
                Some(EdCommand::Substitute(old.into(), new.into()))
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------
// DUMP formatting
// ---------------------------------------------------------------------

/// Format one 16-byte hex dump line: `0000  48 65 ...  |Hello...|`.
pub fn dump_line(offset: usize, bytes: &[u8]) -> String {
    let mut s = alloc::format!("{offset:04X}  ");
    for i in 0..16 {
        if i < bytes.len() {
            s.push_str(&alloc::format!("{:02X} ", bytes[i]));
        } else {
            s.push_str("   ");
        }
        if i == 7 {
            s.push(' ');
        }
    }
    s.push_str(" |");
    for &b in bytes.iter().take(16) {
        s.push(if (0x20..0x7F).contains(&b) { b as char } else { '.' });
    }
    s.push('|');
    s
}

/// Human size: bytes under 1K, else K with one decimal trimmed.
pub fn human_size(bytes: u64) -> String {
    if bytes < 1024 {
        alloc::format!("{bytes} bytes")
    } else if bytes < 1024 * 1024 {
        let k = bytes as f64 / 1024.0;
        if k == (k as u64) as f64 {
            alloc::format!("{}K", k as u64)
        } else {
            alloc::format!("{k:.1}K")
        }
    } else {
        let m = bytes as f64 / (1024.0 * 1024.0);
        alloc::format!("{m:.2}M")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_lookup() {
        assert_eq!(color_by_name("green").unwrap().rgb, 0x00AA00);
        assert_eq!(color_by_name("Bright Green").unwrap().name, "BRIGHTGREEN");
        assert_eq!(color_by_name("amber").unwrap().rgb, 0xFFB000);
        assert!(color_by_name("puce").is_none());
        assert_eq!(color_name(0xFFFFFF), Some("BRIGHTWHITE"));
    }

    #[test]
    fn filespec_parse() {
        let f = parse_filespec("b:*.txt").unwrap();
        assert_eq!(f.drive, Some(1));
        assert_eq!(f.name, "????????");
        assert_eq!(f.ext, "TXT");
        assert!(f.has_wildcards());
        let f = parse_filespec("HELLO").unwrap();
        assert_eq!(f.drive, None);
        assert_eq!(f.display(), "HELLO");
        let f = parse_filespec("A:").unwrap();
        assert_eq!(f.name, "????????");
        assert!(parse_filespec("TOOLONGNAME.TXT").is_none());
        assert!(parse_filespec("").is_none());
        assert!(parse_filespec("1:FOO").is_none());
    }

    #[test]
    fn filespec_match() {
        let f = parse_filespec("*.TXT").unwrap();
        assert!(f.matches(b"HELLO   ", b"TXT"));
        assert!(!f.matches(b"HELLO   ", b"BIN"));
        let f = parse_filespec("HE?LO.TXT").unwrap();
        assert!(f.matches(b"HELLO   ", b"TXT"));
    }

    #[test]
    fn pip_parse() {
        let c = parse_pip("B:=A:*.TXT").unwrap();
        assert_eq!(c.sources.len(), 1);
        assert!(!c.text);
        let c = parse_pip("CON:=README.TXT").unwrap();
        assert_eq!(c.dest, PipEndpoint::Device("CON"));
        let c = parse_pip("ALL.TXT=A.TXT,B.TXT[TV]").unwrap();
        assert_eq!(c.sources.len(), 2);
        assert!(c.text && c.verify);
        assert!(parse_pip("NOEQUALS").is_none());
        assert!(parse_pip("A.TXT=").is_none());
        assert!(parse_pip("A.TXT=B.TXT[X]").is_none());
    }

    #[test]
    fn device_parse() {
        assert_eq!(parse_device("").unwrap(), DeviceCommand::List(None));
        assert_eq!(
            parse_device("CONSOLE").unwrap(),
            DeviceCommand::List(Some("CONSOLE".into()))
        );
        match parse_device("CONSOLE COLOR=GREEN ON BLACK").unwrap() {
            DeviceCommand::SetColor { fg, bg } => {
                assert_eq!(fg.unwrap().name, "GREEN");
                assert_eq!(bg.unwrap().name, "BLACK");
            }
            other => panic!("{other:?}"),
        }
        match parse_device("console color=amber").unwrap() {
            DeviceCommand::SetColor { fg, bg } => {
                assert_eq!(fg.unwrap().name, "AMBER");
                assert!(bg.is_none());
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(parse_device("CONSOLE RESET").unwrap(), DeviceCommand::Reset);
        assert!(parse_device("CONSOLE COLOR=PUCE").is_none());
        assert_eq!(parse_device("CONSOLE FONT=LARGE").unwrap(), DeviceCommand::SetFont { scale: 2 });
        assert_eq!(parse_device("console font=normal").unwrap(), DeviceCommand::SetFont { scale: 1 });
        assert_eq!(parse_device("CONSOLE FONT=3").unwrap(), DeviceCommand::SetFont { scale: 3 });
        assert_eq!(parse_device("CONSOLE FONT=4").unwrap(), DeviceCommand::SetFont { scale: 4 });
        assert!(parse_device("CONSOLE FONT=5").is_none());
        assert!(parse_device("CONSOLE FONT=0").is_none());
        assert!(parse_device("CONSOLE FONT=HUGE").is_none());
        assert_eq!(parse_device("CONSOLE CURSOR=BLOCK").unwrap(), DeviceCommand::SetCursor { style: CursorStyle::Block });
        assert_eq!(parse_device("console cursor=underline").unwrap(), DeviceCommand::SetCursor { style: CursorStyle::Underline });
        assert_eq!(parse_device("CONSOLE CURSOR=OFF").unwrap(), DeviceCommand::SetCursor { style: CursorStyle::Off });
        assert!(parse_device("CONSOLE CURSOR=ROUND").is_none());
    }

    #[test]
    fn device_cfg_roundtrip() {
        let cfg = format_device_cfg(0x00AA00, 0x000000, 3, CursorStyle::Underline);
        assert!(cfg.contains("# CPM64 device configuration"));
        assert!(cfg.contains("CONSOLE.FOREGROUND=GREEN"));
        assert!(cfg.contains("CONSOLE.FONT=3"));
        assert!(cfg.contains("CONSOLE.CURSOR=UNDERLINE"));
        let parsed = parse_device_cfg(&cfg);
        assert_eq!((parsed.fg, parsed.bg, parsed.font_scale, parsed.cursor), (0x00AA00, 0x000000, 3, CursorStyle::Underline));
        assert!(parsed.warnings.is_empty());
        let parsed = parse_device_cfg("");
        assert_eq!((parsed.fg, parsed.bg), (DEFAULT_FG, DEFAULT_BG));
        // Forgiving: case, spaces, old key spellings, junk lines warn.
        let parsed = parse_device_cfg(
            "# mine\nconsole.foreground = amber\nJUNK=1\nnot a setting\nCONSOLE.BACKGROUND=PUCE\n",
        );
        assert_eq!(parsed.fg, 0xFFB000);
        assert_eq!(parsed.bg, DEFAULT_BG);
        assert_eq!(parsed.warnings.len(), 3);
    }

    #[test]
    fn device_cfg_rewrite_preserves_comments() {
        let existing = "# my colours, do not lose this\nCONSOLE.FOREGROUND=GREEN\n# bg below\n";
        let out = rewrite_device_cfg(Some(existing), 0xFFB000, 0x0000AA, 4, CursorStyle::Off);
        assert!(out.contains("# my colours, do not lose this"));
        assert!(out.contains("CONSOLE.FOREGROUND=AMBER"));
        assert!(out.contains("# bg below"));
        assert!(out.contains("CONSOLE.BACKGROUND=BLUE"));
        assert!(out.contains("CONSOLE.FONT=4"));
        assert!(out.contains("CONSOLE.CURSOR=OFF"));
        assert_eq!(parse_device_cfg(&out).warnings.len(), 0);
        let fresh = rewrite_device_cfg(None, 0x00AA00, 0, 1, CursorStyle::Block);
        assert!(fresh.contains("CONSOLE.FOREGROUND=GREEN"));
    }

    #[test]
    fn ed_buffer_ops() {
        let mut b = EdBuffer::from_text("one\r\ntwo\r\nthree\r\n\u{1a}");
        assert_eq!(b.lines.len(), 3);
        b.insert("zero".into());
        assert_eq!(b.lines[0], "zero");
        assert_eq!(b.cp, 1);
        assert_eq!(b.find("three"), Some(4));
        assert_eq!(b.substitute("three", "3"), Some(4));
        assert_eq!(b.lines[3], "3");
        b.cp = 0;
        assert_eq!(b.delete(2), 2);
        assert_eq!(b.lines, alloc::vec!["two", "3"]);
        assert!(b.to_text().ends_with('\u{1a}'));
        assert_eq!(EdBuffer::from_text("").lines.len(), 0);
    }

    #[test]
    fn ed_command_parse() {
        assert_eq!(parse_ed_command("#T").unwrap(), EdCommand::Type(usize::MAX));
        assert_eq!(parse_ed_command("3L").unwrap(), EdCommand::Move(3));
        assert_eq!(parse_ed_command("-2L").unwrap(), EdCommand::Move(-2));
        assert_eq!(parse_ed_command("I").unwrap(), EdCommand::Insert);
        assert_eq!(parse_ed_command("E").unwrap(), EdCommand::End);
        assert_eq!(
            parse_ed_command("S/old/new/").unwrap(),
            EdCommand::Substitute("old".into(), "new".into())
        );
        assert_eq!(
            parse_ed_command("Fhello").unwrap(),
            EdCommand::Find("hello".into())
        );
        assert!(parse_ed_command("Z").is_none());
    }

    #[test]
    fn dump_format() {
        let line = dump_line(0, b"Hello");
        assert!(line.starts_with("0000  48 65 6C 6C 6F"));
        assert!(line.ends_with("|Hello|"));
        assert_eq!(human_size(512), "512 bytes");
        assert_eq!(human_size(8192), "8K");
    }
}

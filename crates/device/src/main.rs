//! DEVICE — show and set CPM64 devices (CP/M 3 name; not MODE).
//! In tribute to Gary Kildall (1942-1994), creator of CP/M.
//! By Brett Bensley and Mark Bensley.
#![no_std]
#![no_main]
extern crate alloc;
use alloc::string::String;
use cpm64_sys::*;
use cpm64_util::*;

const CFG_NAME: &str = "DEVICE.CFG";

fn cfg_spec() -> Filespec {
    // Config always lives on A: so boot finds it.
    let mut spec = parse_filespec(CFG_NAME).unwrap();
    spec.drive = Some(0);
    spec
}

fn read_cfg() -> Option<String> {
    let mut buf = alloc::vec![0u8; 16384];
    let n = read_file(&cfg_spec(), &mut buf)?;
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

fn color_label(rgb: u32) -> String {
    match color_name(rgb) {
        Some(name) => name.into(),
        None => alloc::format!("{rgb:06X}"),
    }
}

fn show_all() {
    print_banner("DEVICE", "show and set devices");
    let (fg, bg) = get_console_colors().unwrap_or((DEFAULT_FG, DEFAULT_BG));
    print_str("CONSOLE  framebuffer + keyboard, colour ");
    print_str(&color_label(fg));
    print_str(" on ");
    print_str(&color_label(bg));
    print_str(", font ");
    print_u64(get_font_scale().unwrap_or(1) as u64);
    print_str(", cursor ");
    print_str(CursorStyle::from_code(get_cursor_style().unwrap_or(0)).unwrap_or(CursorStyle::Block).name());
    print_str("\r\n");
    print_str("KEYBOARD USB HID / PS/2 (input)\r\n");
    print_str("LST      list device (serial)\r\n");
    print_str("CON      console in/out\r\n");
    print_str("NUL      null device (discards output)\r\n");
    for drive in 0..26u8 {
        if let Some(info) = get_drive_info(Some(drive)) {
            print_char(b'A' + drive);
            print_str(":       ");
            print_str(info.kind_label());
            print_str(", ");
            print_str(&human_size(info.free_bytes));
            print_str(" free\r\n");
        }
    }
    // Config status + warnings (forgiving parser, never failure).
    match read_cfg() {
        Some(text) => {
            let cfg = parse_device_cfg(&text);
            print_str("Config: A:DEVICE.CFG (applied at boot)\r\n");
            for w in &cfg.warnings {
                print_str("  warning: ");
                print_str(w);
                print_str("\r\n");
            }
        }
        None => print_str("Config: none (defaults white on black, font 1, cursor BLOCK)\r\n"),
    }
    print_str("\r\nSet colours: DEVICE CONSOLE COLOR=GREEN ON BLACK\r\n");
    print_str("             DEVICE CONSOLE COLOR=AMBER\r\n");
    print_str("Set font:    DEVICE CONSOLE FONT=2 (1 to 4)\r\n");
    print_str("Set cursor:  DEVICE CONSOLE CURSOR=BLOCK (or UNDERLINE, OFF)\r\n");
    print_str("Reset:       DEVICE CONSOLE RESET\r\n");
    print_str("Colours: BLACK BLUE GREEN CYAN RED MAGENTA BROWN WHITE\r\n");
    print_str("  GRAY BRIGHTBLUE BRIGHTGREEN BRIGHTCYAN BRIGHTRED\r\n");
    print_str("  BRIGHTMAGENTA YELLOW BRIGHTWHITE AMBER PHOSPHOR\r\n");
    print_str(SUPPORT);
    print_str("\r\n");
}

fn current_cursor() -> CursorStyle {
    CursorStyle::from_code(get_cursor_style().unwrap_or(0)).unwrap_or(CursorStyle::Block)
}

fn persist(fg: u32, bg: u32, font_scale: u32, cursor: CursorStyle) -> bool {
    let existing = read_cfg();
    if let Some(text) = &existing {
        for w in &parse_device_cfg(text).warnings {
            print_str("warning: ");
            print_str(w);
            print_str("\r\n");
        }
    }
    let cfg_text = rewrite_device_cfg(existing.as_deref(), fg, bg, font_scale, cursor);
    write_file(&cfg_spec(), cfg_text.as_bytes())
}

#[no_mangle]
pub extern "C" fn main() -> i32 {
    let mut arg_buf = [0u8; 128];
    let n = args(&mut arg_buf);
    let arg_str = String::from_utf8_lossy(&arg_buf[..n]).into_owned();
    let arg_str = arg_str.trim();
    if arg_str == "?" || arg_str.eq_ignore_ascii_case("HELP") {
        show_all();
        return 0;
    }
    let upper: String = arg_str.chars().map(|c| c.to_ascii_uppercase()).collect();
    if upper.contains("FONT=") && parse_device(arg_str).is_none() {
        print_str("DEVICE: font size must be 1 to 4 (NORMAL=1, LARGE=2).\r\n");
        print_str("Try: DEVICE CONSOLE FONT=2\r\n");
        return 1;
    }
    if upper.contains("CURSOR=") && parse_device(arg_str).is_none() {
        print_str("DEVICE: cursor must be BLOCK, UNDERLINE or OFF.\r\n");
        print_str("Try: DEVICE CONSOLE CURSOR=UNDERLINE\r\n");
        return 1;
    }
    match parse_device(arg_str) {
        Some(DeviceCommand::List(None)) => {
            show_all();
            0
        }
        Some(DeviceCommand::List(Some(name))) => {
            if name == "CONSOLE" {
                show_all();
                0
            } else {
                print_str("DEVICE: unknown device ");
                print_str(&name);
                print_str("\r\nKnown: CONSOLE KEYBOARD LST CON NUL, drives A:-Z:\r\n");
                1
            }
        }
        Some(DeviceCommand::SetColor { fg, bg }) => {
            let (cur_fg, cur_bg) =
                get_console_colors().unwrap_or((DEFAULT_FG, DEFAULT_BG));
            let new_fg = fg.map(|c| c.rgb).unwrap_or(cur_fg);
            let new_bg = bg.map(|c| c.rgb).unwrap_or(cur_bg);
            if set_console_colors(new_fg, new_bg).is_none() {
                print_str("DEVICE: console cannot set colours\r\n");
                return 1;
            }
            clear_screen();
            if persist(new_fg, new_bg, get_font_scale().unwrap_or(1), current_cursor()) {
                print_str("Console colour ");
                print_str(&color_label(new_fg));
                print_str(" on ");
                print_str(&color_label(new_bg));
                print_str(", saved to A:DEVICE.CFG\r\n");
                0
            } else {
                print_str("DEVICE: colour set, but cannot write A:DEVICE.CFG\r\n");
                1
            }
        }
        Some(DeviceCommand::SetFont { scale }) => {
            if set_font_scale(scale).is_none() {
                print_str("DEVICE: console cannot set font size\r\n");
                return 1;
            }
            clear_screen();
            let (fg, bg) = get_console_colors().unwrap_or((DEFAULT_FG, DEFAULT_BG));
            if persist(fg, bg, scale, current_cursor()) {
                print_str("Console font ");
                print_u64(scale as u64);
                print_str(", saved to A:DEVICE.CFG\r\n");
                0
            } else {
                print_str("DEVICE: font set, but cannot write A:DEVICE.CFG\r\n");
                1
            }
        }
        Some(DeviceCommand::SetCursor { style }) => {
            if set_cursor_style(style.code()).is_none() {
                print_str("DEVICE: console cannot set cursor style\r\n");
                return 1;
            }
            let (fg, bg) = get_console_colors().unwrap_or((DEFAULT_FG, DEFAULT_BG));
            if persist(fg, bg, get_font_scale().unwrap_or(1), style) {
                print_str("Console cursor ");
                print_str(style.name());
                print_str(", saved to A:DEVICE.CFG\r\n");
                0
            } else {
                print_str("DEVICE: cursor set, but cannot write A:DEVICE.CFG\r\n");
                1
            }
        }
        Some(DeviceCommand::Reset) => {
            let _ = reset_console_colors();
            clear_screen();
            let mut fcb = Fcb::from_filespec(&cfg_spec());
            let _ = fcb.delete();
            print_str("Console reset to white on black, font 1, cursor BLOCK; A:DEVICE.CFG removed\r\n");
            0
        }
        None => {
            print_str("DEVICE: cannot parse. Try DEVICE HELP\r\n");
            1
        }
    }
}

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
    let mut buf = alloc::vec![0u8; 8192];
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
        None => print_str("Config: none (defaults white on black)\r\n"),
    }
    print_str("\r\nSet colours: DEVICE CONSOLE COLOR=GREEN ON BLACK\r\n");
    print_str("             DEVICE CONSOLE COLOR=AMBER\r\n");
    print_str("Reset:       DEVICE CONSOLE RESET\r\n");
    print_str("Colours: BLACK BLUE GREEN CYAN RED MAGENTA BROWN WHITE\r\n");
    print_str("  GRAY BRIGHTBLUE BRIGHTGREEN BRIGHTCYAN BRIGHTRED\r\n");
    print_str("  BRIGHTMAGENTA YELLOW BRIGHTWHITE AMBER PHOSPHOR\r\n");
    print_str(SUPPORT);
    print_str("\r\n");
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
            // Persist, preserving comments in an existing config.
            let existing = read_cfg();
            if let Some(text) = &existing {
                for w in &parse_device_cfg(text).warnings {
                    print_str("warning: ");
                    print_str(w);
                    print_str("\r\n");
                }
            }
            let cfg_text = rewrite_device_cfg(existing.as_deref(), new_fg, new_bg);
            if write_file(&cfg_spec(), cfg_text.as_bytes()) {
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
        Some(DeviceCommand::Reset) => {
            let _ = reset_console_colors();
            clear_screen();
            let mut fcb = Fcb::from_filespec(&cfg_spec());
            let _ = fcb.delete();
            print_str("Console reset to white on black; A:DEVICE.CFG removed\r\n");
            0
        }
        None => {
            print_str("DEVICE: cannot parse. Try DEVICE HELP\r\n");
            1
        }
    }
}

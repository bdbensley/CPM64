//! Dual console: output goes to both the framebuffer and the serial
//! port; input comes from the USB HID keyboard, the PS/2 keyboard,
//! or the serial port, whichever has data. The serial side is what
//! makes automated QEMU testing possible; the USB keyboard is what
//! makes a modern laptop (no PS/2) usable.

use bdos::Console;
use bios::timing::{elapsed_ms, rdtsc};
use bios::{CursorStyle, FramebufferConsole, KeyEvent, KeyboardState, Ps2Keyboard, Serial};

pub struct DualConsole {
    serial: Serial,
    fb: FramebufferConsole,
    keyboard: Ps2Keyboard,
    kb_state: KeyboardState,
}

impl DualConsole {
    pub fn new(fb: FramebufferConsole) -> Self {
        Self {
            serial: Serial::new(),
            fb,
            keyboard: Ps2Keyboard::new(),
            kb_state: KeyboardState::new(),
        }
    }

    /// PS/2 init outcome for the boot log (internal keyboard).
    pub fn ps2_diag(&self) -> alloc::string::String {
        alloc::format!(
            "PS/2 keyboard: config {:02x}, scanning {} ({} ms); serial COM1 {}",
            self.keyboard.config,
            if self.keyboard.scan_ack { "ACK" } else { "no ACK" },
            self.keyboard.init_ms,
            if self.serial.present { "present" } else { "absent (ignored)" }
        )
    }

    /// Write a string directly (early boot, before the BDOS exists).
    pub fn write_str(&mut self, s: &str) {
        for b in s.bytes() {
            self.serial.write_byte(b);
        }
        self.fb.write_str(s);
    }

    /// One key byte if any input source has one, else None.
    /// Never blocks: PS/2 scancodes that translate to no event
    /// (modifier presses/releases, extended keys) are drained and
    /// skipped, so a bare Ctrl or Shift press cannot stall a poll
    /// (BDOS function 6 / TYPE break check) waiting for a byte
    /// that is not coming. Keyboards first: serial is a
    /// test/debug path, and an absent UART must never starve real
    /// keyboards (v0.3.5 Dell: floating COM1 status blocked here
    /// forever). Control characters pass through as bytes:
    /// Ctrl-C arrives as 0x03 (PS/2 and USB both translate
    /// Ctrl+letter), Escape as 0x1B.
    fn poll_key_byte(&mut self) -> Option<u8> {
        if let Some(b) = crate::usb::poll_keyboard() {
            return Some(b);
        }
        // Bounded drain: each iteration consumes one scancode.
        for _ in 0..64 {
            if !self.keyboard.data_ready() {
                break;
            }
            let scancode = self.keyboard.read_scancode();
            if let Some(event) = self.kb_state.translate(scancode) {
                match event {
                    KeyEvent::Char(c) => {
                        // Only ASCII chars fit in a byte; control
                        // chars (Ctrl-C = 0x03) are < 0x80 and pass.
                        if (c as u32) < 0x80 {
                            return Some(c as u8);
                        }
                    }
                    KeyEvent::Enter => return Some(b'\r'),
                    KeyEvent::Backspace => return Some(0x08),
                    KeyEvent::Tab => return Some(b'\t'),
                    KeyEvent::Escape => return Some(0x1B),
                    KeyEvent::Ignore => {}
                }
            }
        }
        if self.serial.data_ready() {
            return Some(self.serial.read_byte());
        }
        None
    }
}

impl Console for DualConsole {
    /// Blocking read. Polls serial, USB keyboard, then PS/2.
    /// Translates key events to bytes (Enter -> CR, Backspace -> 0x08).
    fn read_char(&mut self) -> u8 {
        // Cursor solid on entry, then blink ~530 ms per phase from
        // the poll loop (TSC; no timer interrupts in this kernel).
        // One cell repaint per toggle; output paths erase/repaint
        // themselves, so blinking never slows printing.
        self.fb.show_cursor();
        let mut blink_start = rdtsc();
        loop {
            if elapsed_ms(blink_start, 530) {
                self.fb.tick_cursor();
                blink_start = rdtsc();
            }
            if let Some(b) = self.poll_key_byte() {
                return b;
            }
            core::hint::spin_loop();
        }
    }

    /// Non-blocking read for BDOS function 6 / TYPE polling:
    /// drains modifier-only PS/2 events instead of blocking on
    /// them (see `poll_key_byte`).
    fn poll_char(&mut self) -> Option<u8> {
        self.poll_key_byte()
    }

    /// Write one byte to both the framebuffer and the serial port.
    fn write_char(&mut self, ch: u8) {
        self.serial.write_byte(ch);
        // The framebuffer console handles \r, \n, \t and backspace.
        self.fb.write_char(ch as char);
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.serial.write_byte(b);
        }
        self.fb.write_bytes(bytes);
    }

    fn char_ready(&mut self) -> bool {
        self.serial.data_ready()
            || crate::usb::keyboard_ready()
            || self.keyboard.data_ready()
    }

    /// Printer output: routed to the serial port in v1.
    fn list_out(&mut self, ch: u8) {
        self.serial.write_byte(ch);
    }

    fn set_console_colors(&mut self, fg: u32, bg: u32) -> bool {
        self.fb.set_colors(fg, bg);
        true
    }

    fn console_colors(&mut self) -> (u32, u32) {
        self.fb.colors()
    }

    fn clear_screen(&mut self) {
        self.fb.clear();
    }
    fn set_font_scale(&mut self, scale: u32) -> bool {
        self.fb.set_font_scale(scale as usize)
    }
    fn font_scale(&mut self) -> u32 {
        self.fb.font_scale() as u32
    }
    fn set_cursor_style(&mut self, code: u32) -> bool {
        match CursorStyle::from_code(code) {
            Some(style) => { self.fb.set_cursor_style(style); true }
            None => false,
        }
    }
    fn cursor_style(&mut self) -> u32 {
        self.fb.cursor_style().code()
    }
    fn show_cursor(&mut self) { self.fb.show_cursor(); }
    fn tick_cursor(&mut self) { self.fb.tick_cursor(); }
}

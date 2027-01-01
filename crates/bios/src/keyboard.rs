//! PS/2 keyboard driver (polling, set-1 scancodes).
//!
//! [`KeyboardState::translate`] is pure logic — feed it scancode bytes
//! and it returns [`KeyEvent`]s — and is fully host-testable.
//! [`Ps2Keyboard`] is the thin hardware wrapper: it initialises
//! the 8042 (enable port, translation on, scanning on — firmware
//! often leaves all three off after UEFI ExitBootServices), then
//! reads the status port (`0x64`, bit 0 = output buffer full) and
//! the data port (`0x60`) via the `x86_64` crate's [`Port`].
//!
//! Layout is US QWERTY. Letters honour Shift XOR Caps Lock; the digit
//! row and punctuation honour Shift. Ctrl+letter produces the control
//! character 1-26 (Ctrl-C = 0x03) as `KeyEvent::Char`, so console
//! readers that pass ASCII through deliver it as a byte. Extended
//! (`0xE0`) codes are ignored (arrow keys, etc. produce no event in
//! this BIOS), except right Ctrl (`0xE0 0x1D`), which is tracked.

use crate::timing::{elapsed_ms, ms_since, rdtsc};
use x86_64::instructions::port::Port;

/// Status port for the PS/2 controller.
pub const PS2_STATUS_PORT: u16 = 0x64;
/// Data port for the PS/2 controller.
pub const PS2_DATA_PORT: u16 = 0x60;

/// An event produced by a key press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyEvent {
    /// A printable character.
    Char(char),
    Backspace,
    Enter,
    Tab,
    Escape,
    /// The scancode produced no event (release, modifier, unknown,
    /// or extended key). `translate` returns `None` for these rather
    /// than `Some(Ignore)`; this variant exists for callers that want
    /// an explicit "nothing" value.
    Ignore,
}

/// Modifier / prefix state for scancode translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyboardState {
    /// Either Shift key is currently held.
    pub shift: bool,
    /// Either Ctrl key is currently held.
    pub ctrl: bool,
    /// Caps Lock is toggled on.
    pub caps_lock: bool,
    /// An `0xE0` extended prefix was seen; the next byte is extended.
    pub extended: bool,
    // Track the two Shift keys separately so releasing one while the
    // other is still held does not clear `shift`.
    left_shift: bool,
    right_shift: bool,
    // Same for Ctrl: left is plain 0x1D, right is extended 0xE0 0x1D.
    left_ctrl: bool,
    right_ctrl: bool,
}

impl KeyboardState {
    pub fn new() -> Self {
        KeyboardState {
            shift: false,
            ctrl: false,
            caps_lock: false,
            extended: false,
            left_shift: false,
            right_shift: false,
            left_ctrl: false,
            right_ctrl: false,
        }
    }

    /// Feed one scancode byte; returns an event when a key *press*
    /// produces one.
    ///
    /// Handles: key releases (scancode with bit 7 set), left/right
    /// Shift press/release (`0x2A`/`0x36`, `0xAA`/`0xB6`), left/right
    /// Ctrl press/release (`0x1D`/`0x9D`, extended `0xE0 0x1D` /
    /// `0xE0 0x9D`; Ctrl+letter yields `Char(1..=26)`), Caps Lock
    /// toggle (`0x3A`), the `0xE0` extended prefix (the following code
    /// is treated as extended and ignored, right Ctrl aside),
    /// Backspace (`0x0E`), Enter (`0x1C`), Tab (`0x0F`), Escape
    /// (`0x01`), Space (`0x39`), digits, letters (with Shift/Caps
    /// Lock), and US punctuation. Unknown codes produce `None`.
    pub fn translate(&mut self, scancode: u8) -> Option<KeyEvent> {
        // Extended prefix: the next byte belongs to an extended key.
        if scancode == 0xE0 {
            self.extended = true;
            return None;
        }
        if self.extended {
            self.extended = false;
            // Right Ctrl is the one extended key tracked; every
            // other extended code (arrows, keypad, ...) is ignored.
            match scancode {
                0x1D => {
                    self.right_ctrl = true;
                    self.ctrl = true;
                }
                0x9D => {
                    self.right_ctrl = false;
                    self.ctrl = self.left_ctrl || self.right_ctrl;
                }
                _ => {}
            }
            return None;
        }

        // Key release (bit 7 set).
        if scancode & 0x80 != 0 {
            let code = scancode & 0x7F;
            match code {
                0x2A => {
                    self.left_shift = false;
                    self.shift = self.left_shift || self.right_shift;
                }
                0x36 => {
                    self.right_shift = false;
                    self.shift = self.left_shift || self.right_shift;
                }
                0x1D => {
                    self.left_ctrl = false;
                    self.ctrl = self.left_ctrl || self.right_ctrl;
                }
                _ => {}
            }
            return None;
        }

        // Ctrl+letter -> control character 1-26 (Ctrl-C = 0x03),
        // whatever Shift/Caps Lock say. Modifier and special-key
        // codes map to no lowercase letter, so they fall through.
        if self.ctrl {
            if let Some(base) = map_char(scancode, false, false) {
                if base.is_ascii_lowercase() {
                    let control = (base as u8 - b'a' + 1) as char;
                    return Some(KeyEvent::Char(control));
                }
            }
        }

        match scancode {
            0x1D => {
                self.left_ctrl = true;
                self.ctrl = true;
                None
            }
            0x2A => {
                self.left_shift = true;
                self.shift = true;
                None
            }
            0x36 => {
                self.right_shift = true;
                self.shift = true;
                None
            }
            0x3A => {
                self.caps_lock = !self.caps_lock;
                None
            }
            0x0E => Some(KeyEvent::Backspace),
            0x1C => Some(KeyEvent::Enter),
            0x0F => Some(KeyEvent::Tab),
            0x01 => Some(KeyEvent::Escape),
            0x39 => Some(KeyEvent::Char(' ')),
            code => map_char(code, self.shift, self.caps_lock).map(KeyEvent::Char),
        }
    }
}

/// Map a set-1 make code (no release bit, no `0xE0` prefix) to a
/// character, or `None` if the code is not a printable key.
fn map_char(code: u8, shift: bool, caps_lock: bool) -> Option<char> {
    // Letters: base is lowercase; uppercase iff Shift XOR Caps Lock.
    let letter: Option<char> = match code {
        0x10 => Some('q'),
        0x11 => Some('w'),
        0x12 => Some('e'),
        0x13 => Some('r'),
        0x14 => Some('t'),
        0x15 => Some('y'),
        0x16 => Some('u'),
        0x17 => Some('i'),
        0x18 => Some('o'),
        0x19 => Some('p'),
        0x1E => Some('a'),
        0x1F => Some('s'),
        0x20 => Some('d'),
        0x21 => Some('f'),
        0x22 => Some('g'),
        0x23 => Some('h'),
        0x24 => Some('j'),
        0x25 => Some('k'),
        0x26 => Some('l'),
        0x2C => Some('z'),
        0x2D => Some('x'),
        0x2E => Some('c'),
        0x2F => Some('v'),
        0x30 => Some('b'),
        0x31 => Some('n'),
        0x32 => Some('m'),
        _ => None,
    };
    if let Some(base) = letter {
        if shift ^ caps_lock {
            return Some(base.to_ascii_uppercase());
        }
        return Some(base);
    }

    // Digits and punctuation: (unshifted, shifted).
    let pair: Option<(char, char)> = match code {
        0x02 => Some(('1', '!')),
        0x03 => Some(('2', '@')),
        0x04 => Some(('3', '#')),
        0x05 => Some(('4', '$')),
        0x06 => Some(('5', '%')),
        0x07 => Some(('6', '^')),
        0x08 => Some(('7', '&')),
        0x09 => Some(('8', '*')),
        0x0A => Some(('9', '(')),
        0x0B => Some(('0', ')')),
        0x0C => Some(('-', '_')),
        0x0D => Some(('=', '+')),
        0x1A => Some(('[', '{')),
        0x1B => Some((']', '}')),
        0x27 => Some((';', ':')),
        0x28 => Some(('\'', '"')),
        0x29 => Some(('`', '~')),
        0x2B => Some(('\\', '|')),
        0x33 => Some((',', '<')),
        0x34 => Some(('.', '>')),
        0x35 => Some(('/', '?')),
        _ => None,
    };
    pair.map(|(normal, shifted)| if shift { shifted } else { normal })
}

/// PS/2 keyboard hardware access (polling).
pub struct Ps2Keyboard {
    /// Controller config byte after init (0xFF = unreadable/absent).
    pub config: u8,
    /// True if the keyboard ACKed enable-scanning (0xF4).
    pub scan_ack: bool,
    /// Approximate init time for the boot log.
    pub init_ms: u64,
}

impl Ps2Keyboard {
    /// Initialise the 8042: enable port 1, set scancode
    /// translation (set 2 -> set 1), clear the port-disable bit,
    /// and tell the keyboard to start scanning. Firmware/UEFI
    /// often leaves the internal keyboard clock disabled or
    /// scanning off after ExitBootServices, so relying on
    /// firmware state left the Dell internal keyboard dead even
    /// though the controller exists. All waits are bounded: a
    /// machine with no PS/2 hardware must not hang here.
    pub fn new() -> Self {
        let started = rdtsc();
        let mut kb = Ps2Keyboard { config: 0xFF, scan_ack: false, init_ms: 0 };
        // Flush any stale output bytes.
        for _ in 0..16 {
            if !kb.data_ready() { break; }
            let _ = kb.read_scancode();
        }
        // Enable first PS/2 port.
        kb.write_command(0xAE);
        // Read controller config, fix it, write it back:
        // bit6 translation on, bit4 port-1 clock disable off,
        // bit0 port-1 IRQ off (we poll; no IDT).
        kb.write_command(0x20);
        if let Some(cfg) = kb.read_data_timeout(25) {
            let fixed = (cfg | 0x40) & !0x10 & !0x01;
            kb.write_command(0x60);
            kb.write_data(fixed);
            kb.config = fixed;
        }
        // Enable scanning on the keyboard itself; expect ACK 0xFA
        // (a BAT-complete 0xAA may arrive first).
        for _ in 0..2 {
            kb.write_data(0xF4);
            match kb.read_data_timeout(100) {
                Some(0xFA) => { kb.scan_ack = true; break; }
                Some(0xAA) => {
                    if kb.read_data_timeout(100) == Some(0xFA) {
                        kb.scan_ack = true;
                        break;
                    }
                }
                Some(0xFE) => continue, // resend request
                _ => break,
            }
        }
        // Drain anything left (e.g. BAT byte) so it is not typed.
        for _ in 0..16 {
            if !kb.data_ready() { break; }
            let _ = kb.read_scancode();
        }
        kb.init_ms = ms_since(started);
        kb
    }

    fn wait_input_empty(&self) -> bool {
        // Time-bounded, not iteration-bounded: port I/O speed
        // varies wildly on real chipsets, and 100k reads could
        // turn a missing/slow controller into a visible boot stall.
        let start = rdtsc();
        let mut status: Port<u8> = Port::new(PS2_STATUS_PORT);
        loop {
            if unsafe { status.read() } & 0x02 == 0 {
                return true;
            }
            if elapsed_ms(start, 5) {
                return false;
            }
            core::hint::spin_loop();
        }
    }

    fn write_command(&self, cmd: u8) {
        if self.wait_input_empty() {
            let mut status: Port<u8> = Port::new(PS2_STATUS_PORT);
            unsafe { status.write(cmd) };
        }
    }

    fn write_data(&self, byte: u8) {
        if self.wait_input_empty() {
            let mut data: Port<u8> = Port::new(PS2_DATA_PORT);
            unsafe { data.write(byte) };
        }
    }

    fn read_data_timeout(&self, timeout_ms: u64) -> Option<u8> {
        let start = rdtsc();
        loop {
            if self.data_ready() {
                return Some(self.read_scancode());
            }
            if elapsed_ms(start, timeout_ms) {
                return None;
            }
            core::hint::spin_loop();
        }
    }

    /// True if a scancode is waiting (status port `0x64`, bit 0).
    pub fn data_ready(&self) -> bool {
        let mut status: Port<u8> = Port::new(PS2_STATUS_PORT);
        unsafe { status.read() & 0x01 != 0 }
    }

    /// Read one scancode byte from the data port (`0x60`).
    /// The caller should check [`Ps2Keyboard::data_ready`] first, or
    /// accept blocking on the controller.
    pub fn read_scancode(&self) -> u8 {
        let mut data: Port<u8> = Port::new(PS2_DATA_PORT);
        unsafe { data.read() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    fn feed(state: &mut KeyboardState, codes: &[u8]) -> Vec<KeyEvent> {
        codes
            .iter()
            .filter_map(|&c| state.translate(c))
            .collect()
    }

    #[test]
    fn letters_without_shift_are_lowercase() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x1E, 0x30, 0x2C]), vec![
            KeyEvent::Char('a'),
            KeyEvent::Char('b'),
            KeyEvent::Char('z'),
        ]);
    }

    #[test]
    fn letters_with_shift_are_uppercase() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x2A, 0x1E, 0xAA]), vec![
            KeyEvent::Char('A'),
        ]);
        // Shift released: back to lowercase.
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('a')]);
    }

    #[test]
    fn right_shift_works_and_release_clears_shift() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x36, 0x20]), vec![KeyEvent::Char('D')]);
        assert_eq!(feed(&mut k, &[0xB6, 0x20]), vec![KeyEvent::Char('d')]);
    }

    #[test]
    fn holding_both_shifts_releasing_one_keeps_shift() {
        let mut k = KeyboardState::new();
        feed(&mut k, &[0x2A, 0x36]);
        assert!(k.shift);
        feed(&mut k, &[0xAA]);
        assert!(k.shift);
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('A')]);
        feed(&mut k, &[0xB6]);
        assert!(!k.shift);
    }

    #[test]
    fn caps_lock_toggles_and_xors_with_shift() {
        let mut k = KeyboardState::new();
        feed(&mut k, &[0x3A]); // caps on
        assert!(k.caps_lock);
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('A')]);
        // Shift + caps = lowercase.
        assert_eq!(feed(&mut k, &[0x2A, 0x1E, 0xAA]), vec![
            KeyEvent::Char('a'),
        ]);
        feed(&mut k, &[0x3A]); // caps off
        assert!(!k.caps_lock);
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('a')]);
        // Caps release produces nothing.
        assert_eq!(feed(&mut k, &[0xBA]), vec![]);
    }

    #[test]
    fn special_keys() {
        let mut k = KeyboardState::new();
        assert_eq!(
            feed(&mut k, &[0x0E, 0x1C, 0x0F, 0x01, 0x39]),
            vec![
                KeyEvent::Backspace,
                KeyEvent::Enter,
                KeyEvent::Tab,
                KeyEvent::Escape,
                KeyEvent::Char(' '),
            ]
        );
    }

    #[test]
    fn digit_row_with_shift_produces_symbols() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x02, 0x03, 0x0B]), vec![
            KeyEvent::Char('1'),
            KeyEvent::Char('2'),
            KeyEvent::Char('0'),
        ]);
        assert_eq!(feed(&mut k, &[0x2A, 0x02, 0x03, 0x0B, 0xAA]), vec![
            KeyEvent::Char('!'),
            KeyEvent::Char('@'),
            KeyEvent::Char(')'),
        ]);
    }

    #[test]
    fn punctuation_with_shift() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x0C, 0x0D, 0x33, 0x35]), vec![
            KeyEvent::Char('-'),
            KeyEvent::Char('='),
            KeyEvent::Char(','),
            KeyEvent::Char('/'),
        ]);
        assert_eq!(feed(&mut k, &[0x2A, 0x0C, 0x0D, 0x33, 0x35, 0xAA]), vec![
            KeyEvent::Char('_'),
            KeyEvent::Char('+'),
            KeyEvent::Char('<'),
            KeyEvent::Char('?'),
        ]);
    }

    #[test]
    fn key_releases_produce_nothing() {
        let mut k = KeyboardState::new();
        assert_eq!(feed(&mut k, &[0x1E, 0x9E, 0x30, 0xB0]), vec![
            KeyEvent::Char('a'),
            KeyEvent::Char('b'),
        ]);
    }

    #[test]
    fn unknown_and_extended_codes_are_ignored() {
        let mut k = KeyboardState::new();
        // 0x00, 0x7F, 0xE1 (pause prefix), and an unknown make code.
        assert_eq!(feed(&mut k, &[0x00, 0x7F, 0x5B]), vec![]);
        // Extended: 0xE0 prefix + code (e.g. right arrow 0x4D) ignored,
        // and the following normal key still works.
        assert_eq!(feed(&mut k, &[0xE0, 0x4D]), vec![]);
        assert!(!k.extended);
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('a')]);
        // Extended release (0xE0 0xAA) is ignored, not a shift release.
        feed(&mut k, &[0x2A]);
        assert_eq!(feed(&mut k, &[0xE0, 0xAA]), vec![]);
        assert!(k.shift);
    }

    #[test]
    fn left_ctrl_letter_is_control_char() {
        let mut k = KeyboardState::new();
        // Ctrl down, C (0x2E) -> 0x03, Ctrl up, C is plain again.
        assert_eq!(feed(&mut k, &[0x1D]), vec![]);
        assert!(k.ctrl);
        assert_eq!(feed(&mut k, &[0x2E]), vec![KeyEvent::Char('\u{3}')]);
        assert_eq!(feed(&mut k, &[0x9D]), vec![]);
        assert!(!k.ctrl);
        assert_eq!(feed(&mut k, &[0x2E]), vec![KeyEvent::Char('c')]);
        // Ends of the range: Ctrl-A = 1, Ctrl-Z = 26.
        assert_eq!(
            feed(&mut k, &[0x1D, 0x1E, 0x2C, 0x9D]),
            vec![KeyEvent::Char('\u{1}'), KeyEvent::Char('\u{1a}')]
        );
    }

    #[test]
    fn right_ctrl_is_extended_and_tracked() {
        let mut k = KeyboardState::new();
        // Right Ctrl press is 0xE0 0x1D, release 0xE0 0x9D.
        assert_eq!(feed(&mut k, &[0xE0, 0x1D]), vec![]);
        assert!(k.ctrl);
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('\u{1}')]);
        assert_eq!(feed(&mut k, &[0xE0, 0x9D]), vec![]);
        assert!(!k.ctrl);
        assert_eq!(feed(&mut k, &[0x1E]), vec![KeyEvent::Char('a')]);
    }

    #[test]
    fn holding_both_ctrls_releasing_one_keeps_ctrl() {
        let mut k = KeyboardState::new();
        feed(&mut k, &[0x1D, 0xE0, 0x1D]);
        assert!(k.ctrl);
        feed(&mut k, &[0x9D]); // left released, right still held
        assert!(k.ctrl);
        assert_eq!(feed(&mut k, &[0x2E]), vec![KeyEvent::Char('\u{3}')]);
        feed(&mut k, &[0xE0, 0x9D]);
        assert!(!k.ctrl);
        assert_eq!(feed(&mut k, &[0x2E]), vec![KeyEvent::Char('c')]);
    }

    #[test]
    fn ctrl_ignores_shift_and_caps_and_non_letters() {
        let mut k = KeyboardState::new();
        // Shift+Ctrl+C is still 0x03, not 'C' or a shifted symbol.
        assert_eq!(
            feed(&mut k, &[0x2A, 0x1D, 0x2E, 0x9D, 0xAA]),
            vec![KeyEvent::Char('\u{3}')]
        );
        // Caps Lock likewise; Ctrl+digit/space stay plain keys.
        feed(&mut k, &[0x3A, 0x1D]);
        assert_eq!(feed(&mut k, &[0x2E]), vec![KeyEvent::Char('\u{3}')]);
        assert_eq!(
            feed(&mut k, &[0x02, 0x39, 0x9D]),
            vec![KeyEvent::Char('1'), KeyEvent::Char(' ')]
        );
    }
}

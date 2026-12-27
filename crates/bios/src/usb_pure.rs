//! Pure, host-testable USB logic for the xHCI driver.
//!
//! This module contains no hardware access: descriptor parsing, HID
//! boot-keyboard report translation, USB Bulk-Only Transport (BOT)
//! command/status wrappers, SCSI CDB construction, xHCI Transfer
//! Request Block (TRB) encoding/decoding, transfer/command ring
//! bookkeeping, and control-transfer setup packets.
//!
//! Everything here uses only `core` + `alloc`, so it compiles both in
//! the bare-metal `no_std` BIOS crate and under `cargo test` on the
//! host. The (separately written) xHCI driver owns all MMIO, DMA
//! buffer allocation, and cache/coherency concerns; it feeds byte
//! slices and physical addresses in here and acts on the results.
//!
//! All multi-byte fields in USB descriptors, BOT wrappers, and xHCI
//! TRBs are little-endian; SCSI CDB fields are big-endian. The
//! builders/parsers below handle that explicitly.

use alloc::vec::Vec;

// ---------------------------------------------------------------------
// Device descriptor
// ---------------------------------------------------------------------

/// Parsed USB device descriptor (18 bytes, descriptor type 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceDescriptor {
    pub vendor_id: u16,
    pub product_id: u16,
    pub device_class: u8,
    pub device_subclass: u8,
    pub device_protocol: u8,
    /// `bMaxPacketSize0` — max packet size of endpoint 0.
    pub max_packet_size0: u8,
    pub num_configurations: u8,
}

/// Parse an 18-byte device descriptor.
///
/// Returns `None` if the slice is shorter than 18 bytes, if the
/// declared `bLength` is less than 18 or extends past the slice, or
/// if `bDescriptorType` is not 1 (DEVICE). Extra trailing bytes in
/// the slice (e.g. a full 64-byte control-transfer buffer) are fine.
pub fn parse_device_descriptor(b: &[u8]) -> Option<DeviceDescriptor> {
    if b.len() < 18 {
        return None;
    }
    let declared = b[0] as usize;
    if declared < 18 || declared > b.len() {
        return None;
    }
    if b[1] != 1 {
        return None;
    }
    Some(DeviceDescriptor {
        device_class: b[4],
        device_subclass: b[5],
        device_protocol: b[6],
        max_packet_size0: b[7],
        vendor_id: u16::from_le_bytes([b[8], b[9]]),
        product_id: u16::from_le_bytes([b[10], b[11]]),
        num_configurations: b[17],
    })
}

// ---------------------------------------------------------------------
// Configuration / interface / endpoint descriptors
// ---------------------------------------------------------------------

/// Parsed endpoint descriptor (7 bytes, descriptor type 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointDescriptor {
    /// Raw `bEndpointAddress`: bit 7 = direction, bits 3..0 = number.
    pub address: u8,
    /// Raw `bmAttributes`: bits 1..0 = transfer type.
    pub attributes: u8,
    /// `wMaxPacketSize` as reported (bits 10..0 are the packet size;
    /// bits 12..11 are the high-bandwidth multiplier for HS/SS).
    pub max_packet_size: u16,
    pub interval: u8,
}

impl EndpointDescriptor {
    /// Endpoint number (0..=15).
    pub fn number(&self) -> u8 {
        self.address & 0x0F
    }

    /// True for an IN endpoint (device -> host).
    pub fn is_in(&self) -> bool {
        self.address & 0x80 != 0
    }

    /// Transfer type: 0 = control, 1 = isochronous, 2 = bulk,
    /// 3 = interrupt.
    pub fn transfer_type(&self) -> u8 {
        self.attributes & 0x03
    }
}

/// Parsed interface descriptor (9 bytes, descriptor type 4) with the
/// endpoint descriptors that followed it in the configuration blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceDescriptor {
    pub number: u8,
    pub alt_setting: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<EndpointDescriptor>,
}

/// Parsed configuration descriptor (9-byte header, type 2) plus the
/// interface/endpoint tree found by walking the descriptor chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDescriptor {
    /// `wTotalLength` — total bytes of the whole descriptor set.
    pub total_length: u16,
    pub config_value: u8,
    /// Only alternate-setting-0 interfaces are collected (see
    /// [`parse_config_descriptor`]).
    pub interfaces: Vec<InterfaceDescriptor>,
}

/// Parse a configuration descriptor set.
///
/// The first descriptor must be a configuration descriptor (type 2,
/// at least 9 bytes). The chain is then walked descriptor by
/// descriptor:
///
/// * Interface descriptors (type 4) with `bAlternateSetting == 0`
///   are collected. Interfaces with a non-zero alternate setting are
///   skipped, and endpoint descriptors belonging to them are *not*
///   attached to any collected interface.
/// * Endpoint descriptors (type 5) attach to the most recently
///   collected interface.
/// * All other descriptor types (HID, class-specific, IAD, ...) are
///   skipped by their `bLength`.
///
/// Robustness: the walk never panics and never loops. It stops at
/// the end of the slice, at `wTotalLength` (whichever comes first),
/// or at the first malformed entry (a `bLength` of 0 or 1, or one
/// that runs past the end of the available data), returning whatever
/// was collected up to that point. `None` is returned only when the
/// configuration header itself is missing/invalid.
pub fn parse_config_descriptor(b: &[u8]) -> Option<ConfigDescriptor> {
    if b.len() < 9 {
        return None;
    }
    let header_len = b[0] as usize;
    if header_len < 9 || header_len > b.len() {
        return None;
    }
    if b[1] != 2 {
        return None;
    }
    let total_length = u16::from_le_bytes([b[2], b[3]]);
    if (total_length as usize) < 9 {
        return None;
    }
    let config_value = b[5];

    // Never walk past the declared total length or the slice.
    let end = core::cmp::min(total_length as usize, b.len());

    let mut interfaces: Vec<InterfaceDescriptor> = Vec::new();
    // True while the most recent interface descriptor was collected
    // (alt setting 0); endpoints only attach in that state, so the
    // endpoints of a skipped alternate setting go nowhere.
    let mut current_collected = false;

    let mut off = header_len;
    while off + 2 <= end {
        let len = b[off] as usize;
        let dtype = b[off + 1];
        // A zero/one-byte length would not advance the walk; a length
        // running past the data is truncated. Stop either way.
        if len < 2 || off + len > end {
            break;
        }
        match dtype {
            4 if len >= 9 => {
                let alt_setting = b[off + 3];
                if alt_setting == 0 {
                    interfaces.push(InterfaceDescriptor {
                        number: b[off + 2],
                        alt_setting,
                        class: b[off + 5],
                        subclass: b[off + 6],
                        protocol: b[off + 7],
                        endpoints: Vec::new(),
                    });
                    current_collected = true;
                } else {
                    current_collected = false;
                }
            }
            5 if len >= 7 => {
                if current_collected {
                    if let Some(iface) = interfaces.last_mut() {
                        iface.endpoints.push(EndpointDescriptor {
                            address: b[off + 2],
                            attributes: b[off + 3],
                            max_packet_size: u16::from_le_bytes([b[off + 4], b[off + 5]]),
                            interval: b[off + 6],
                        });
                    }
                }
            }
            _ => {
                // Unknown / class-specific / short interface or
                // endpoint descriptor: skip it by length. Note a
                // malformed (short) interface descriptor does not
                // change `current_collected`.
            }
        }
        off += len;
    }

    Some(ConfigDescriptor {
        total_length,
        config_value,
        interfaces,
    })
}

// ---------------------------------------------------------------------
// HID boot-protocol keyboard
// ---------------------------------------------------------------------

/// State for translating HID boot-protocol keyboard reports into
/// CP/M console bytes.
///
/// A boot report is 8 bytes: modifier byte, reserved byte, then six
/// keycode (usage ID) slots listing the keys currently held. Only
/// *newly* pressed keys produce output — a key that stays held
/// across reports is emitted once (no auto-repeat; CP/M console
/// input is polled, so repeat is the caller's choice if wanted).
///
/// Mapping (US layout):
///
/// * Letters: lower-case, upper-case with Shift XOR Caps Lock.
/// * Digits and punctuation: shifted symbols with Shift; Caps Lock
///   does not affect them.
/// * Space, Enter = CR (`0x0D`), Escape = `0x1B`, Backspace =
///   `0x08`, Tab = `0x09`, Delete = `0x7F`.
/// * Ctrl (either side) + letter = control code 1..=26 regardless
///   of Shift/Caps. Ctrl+`[` = ESC, Ctrl+`\` = `0x1C`, Ctrl+`]` =
///   `0x1D`, Ctrl+`^` (Ctrl+Shift+6) = `0x1E`, Ctrl+`_`/`-` =
///   `0x1F`, Ctrl+Space / Ctrl+2 = `0x00`, Ctrl+`?`/`/` = `0x7F`.
/// * Caps Lock (usage `0x39`) toggles the internal caps state on
///   press and produces no byte. (Driving the keyboard LEDs via a
///   SET_REPORT request is the driver's job; read [`Self::caps_lock`]
///   after feeding a report if it wants to sync them.)
/// * Keypad digits/operators map to their ASCII equivalents
///   (Num Lock is assumed on); keypad Enter = CR.
/// * Arrow keys, Home/End/PgUp/PgDn/Insert, function keys, and
///   other non-character usages produce nothing — CP/M console
///   input has no standard encoding for them here.
/// * Alt is ignored (Alt+key produces the plain key byte).
/// * Usage 0 (empty slot), 1 (rollover error), 2/3 (POST/phantom),
///   and the modifier usages `0xE0..=0xE7` appearing as keycodes
///   are ignored. A rollover report (any slot == 1) leaves the
///   previous-key set untouched, so keys still held afterwards are
///   not re-emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HidKeyboardState {
    caps_lock: bool,
    prev_keys: [u8; 6],
}

impl Default for HidKeyboardState {
    fn default() -> Self {
        Self::new()
    }
}

impl HidKeyboardState {
    pub const fn new() -> Self {
        HidKeyboardState {
            caps_lock: false,
            prev_keys: [0; 6],
        }
    }

    /// Current Caps Lock state (for LED sync by the driver).
    pub fn caps_lock(&self) -> bool {
        self.caps_lock
    }

    /// Feed one 8-byte boot report, appending console bytes for
    /// newly pressed keys to `out` (existing contents are kept).
    pub fn feed_report(&mut self, report: &[u8; 8], out: &mut Vec<u8>) {
        let modifiers = report[0];
        let shift = modifiers & 0x22 != 0; // LeftShift | RightShift
        let ctrl = modifiers & 0x11 != 0; // LeftCtrl | RightCtrl

        let mut keys = [0u8; 6];
        keys.copy_from_slice(&report[2..8]);

        // Rollover error: the keyboard cannot report the real set.
        // Emit nothing and keep prev_keys so held keys don't repeat
        // when a valid report returns.
        if keys.contains(&1) {
            return;
        }

        for &key in keys.iter() {
            if key == 0 || (0xE0..=0xE7).contains(&key) {
                continue;
            }
            if self.prev_keys.contains(&key) {
                continue; // still held from the previous report
            }
            if key == 0x39 {
                // Caps Lock: toggle on press, no byte.
                self.caps_lock = !self.caps_lock;
                continue;
            }
            if let Some(byte) = translate_key(key, shift, ctrl, self.caps_lock) {
                out.push(byte);
            }
        }
        self.prev_keys = keys;
    }
}

/// Translate one newly pressed usage ID to a console byte.
fn translate_key(key: u8, shift: bool, ctrl: bool, caps: bool) -> Option<u8> {
    // Letters: usages 0x04..=0x1D are 'a'..='z'.
    if (0x04..=0x1D).contains(&key) {
        let index = key - 0x04;
        if ctrl {
            return Some(index + 1); // Ctrl-A = 1 .. Ctrl-Z = 26
        }
        let upper = shift ^ caps;
        return Some(if upper { b'A' + index } else { b'a' + index });
    }

    if ctrl {
        // The classic ASCII control combinations for punctuation.
        return match key {
            0x2C => Some(0x00),          // Ctrl-Space = NUL
            0x1F => Some(0x00),          // Ctrl-2 (Ctrl-@ position)
            0x2F => Some(0x1B),          // Ctrl-[ = ESC
            0x31 => Some(0x1C),          // Ctrl-\
            0x30 => Some(0x1D),          // Ctrl-]
            0x23 if shift => Some(0x1E), // Ctrl-^ (Ctrl-Shift-6)
            0x2D => Some(0x1F),          // Ctrl-- / Ctrl-_
            0x38 => Some(0x7F),          // Ctrl-/ (Ctrl-? position)
            0x28 => Some(0x0D),          // Ctrl-Enter = CR
            0x29 => Some(0x1B),          // Ctrl-Escape
            0x2A => Some(0x08),          // Ctrl-Backspace
            0x2B => Some(0x09),          // Ctrl-Tab
            _ => None,
        };
    }

    // (unshifted, shifted) pairs for the digit row and punctuation.
    let pair = match key {
        0x1E => (b'1', b'!'),
        0x1F => (b'2', b'@'),
        0x20 => (b'3', b'#'),
        0x21 => (b'4', b'$'),
        0x22 => (b'5', b'%'),
        0x23 => (b'6', b'^'),
        0x24 => (b'7', b'&'),
        0x25 => (b'8', b'*'),
        0x26 => (b'9', b'('),
        0x27 => (b'0', b')'),
        0x2D => (b'-', b'_'),
        0x2E => (b'=', b'+'),
        0x2F => (b'[', b'{'),
        0x30 => (b']', b'}'),
        0x31 => (b'\\', b'|'),
        0x33 => (b';', b':'),
        0x34 => (b'\'', b'"'),
        0x35 => (b'`', b'~'),
        0x36 => (b',', b'<'),
        0x37 => (b'.', b'>'),
        0x38 => (b'/', b'?'),
        _ => (0, 0),
    };
    if pair.0 != 0 {
        return Some(if shift { pair.1 } else { pair.0 });
    }

    match key {
        0x28 => Some(0x0D), // Enter -> CR
        0x29 => Some(0x1B), // Escape
        0x2A => Some(0x08), // Backspace
        0x2B => Some(0x09), // Tab
        0x2C => Some(b' '), // Space
        0x4C => Some(0x7F), // Delete -> DEL
        // Keypad (Num Lock assumed on).
        0x54 => Some(b'/'),
        0x55 => Some(b'*'),
        0x56 => Some(b'-'),
        0x57 => Some(b'+'),
        0x58 => Some(0x0D),                       // Keypad Enter -> CR
        0x59..=0x61 => Some(b'1' + (key - 0x59)), // Keypad 1..=9
        0x62 => Some(b'0'),
        0x63 => Some(b'.'),
        0x67 => Some(b'='),
        // Arrows (0x4F..=0x52), Home/End/PgUp/PgDn/Insert, F-keys,
        // Num Lock, etc.: no console byte.
        _ => None,
    }
}

// ---------------------------------------------------------------------
// USB Bulk-Only Transport (mass storage)
// ---------------------------------------------------------------------

/// Command Block Wrapper signature, "USBC" little-endian.
pub const CBW_SIGNATURE: u32 = 0x4342_5355;
/// Command Status Wrapper signature, "USBS" little-endian.
pub const CSW_SIGNATURE: u32 = 0x5342_5355;

/// Build a 31-byte Command Block Wrapper.
///
/// `data_in` selects the data-stage direction (true = device to
/// host, flag `0x80`; false = host to device / no data, flag
/// `0x00`). `lun` is masked to 4 bits. `cdb` is truncated to the
/// 16 bytes the wrapper can hold and zero-padded if shorter;
/// `bCBWCBLength` records the (truncated) CDB length.
pub fn build_cbw(tag: u32, transfer_length: u32, data_in: bool, lun: u8, cdb: &[u8]) -> [u8; 31] {
    let mut cbw = [0u8; 31];
    cbw[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
    cbw[4..8].copy_from_slice(&tag.to_le_bytes());
    cbw[8..12].copy_from_slice(&transfer_length.to_le_bytes());
    cbw[12] = if data_in { 0x80 } else { 0x00 };
    cbw[13] = lun & 0x0F;
    let cdb_len = core::cmp::min(cdb.len(), 16);
    cbw[14] = cdb_len as u8;
    cbw[15..15 + cdb_len].copy_from_slice(&cdb[..cdb_len]);
    cbw
}

/// Parsed Command Status Wrapper (13 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Csw {
    pub tag: u32,
    /// Bytes of the expected transfer that were *not* transferred.
    pub data_residue: u32,
    /// 0 = command passed, 1 = command failed, 2 = phase error.
    pub status: u8,
}

/// Parse a Command Status Wrapper. Returns `None` if the slice is
/// shorter than 13 bytes or the signature is wrong.
pub fn parse_csw(b: &[u8]) -> Option<Csw> {
    if b.len() < 13 {
        return None;
    }
    if u32::from_le_bytes([b[0], b[1], b[2], b[3]]) != CSW_SIGNATURE {
        return None;
    }
    Some(Csw {
        tag: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        data_residue: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
        status: b[12],
    })
}

// ---------------------------------------------------------------------
// SCSI CDB builders
//
// Each returns a zero-padded 16-byte buffer plus the actual CDB
// length, ready to hand to `build_cbw` as `&cdb[..len]`. Multi-byte
// CDB fields are big-endian.
// ---------------------------------------------------------------------

/// INQUIRY (0x12), 6-byte CDB. `alloc_len` is the 16-bit allocation
/// length (bytes 3..4).
pub fn scsi_inquiry(alloc_len: u16) -> ([u8; 16], usize) {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x12;
    cdb[3..5].copy_from_slice(&alloc_len.to_be_bytes());
    (cdb, 6)
}

/// TEST UNIT READY (0x00), 6-byte CDB.
pub fn scsi_test_unit_ready() -> ([u8; 16], usize) {
    ([0u8; 16], 6)
}

/// REQUEST SENSE (0x03), 6-byte CDB.
pub fn scsi_request_sense(alloc_len: u8) -> ([u8; 16], usize) {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x03;
    cdb[4] = alloc_len;
    (cdb, 6)
}

/// READ CAPACITY(10) (0x25), 10-byte CDB, LBA 0 / PMI 0 — returns
/// the last logical block address and block length (8 data bytes).
pub fn scsi_read_capacity10() -> ([u8; 16], usize) {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x25;
    (cdb, 10)
}

/// READ(10) (0x28), 10-byte CDB.
pub fn scsi_read10(lba: u32, blocks: u16) -> ([u8; 16], usize) {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x28;
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&blocks.to_be_bytes());
    (cdb, 10)
}

/// WRITE(10) (0x2A), 10-byte CDB. `fua` sets Force Unit Access
/// (write through to the medium, bypassing any write cache).
pub fn scsi_write10(lba: u32, blocks: u16, fua: bool) -> ([u8; 16], usize) {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x2A;
    if fua {
        cdb[1] |= 0x08; // FUA bit
    }
    cdb[2..6].copy_from_slice(&lba.to_be_bytes());
    cdb[7..9].copy_from_slice(&blocks.to_be_bytes());
    (cdb, 10)
}

/// SYNCHRONIZE CACHE(10) (0x35): flush the device write cache
/// to the medium (shutdown sync; writes already use FUA).
pub fn scsi_sync_cache10() -> ([u8; 16], usize) {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x35;
    (cdb, 10)
}

/// START STOP UNIT (0x1B), 6-byte CDB.
///
/// `load_eject == true` loads the medium and starts the unit
/// (LoEj + Start); `false` stops the unit and ejects the medium
/// (LoEj, no Start).
pub fn scsi_start_stop(load_eject: bool) -> ([u8; 16], usize) {
    let mut cdb = [0u8; 16];
    cdb[0] = 0x1B;
    cdb[4] = if load_eject { 0x03 } else { 0x02 };
    (cdb, 6)
}

// ---------------------------------------------------------------------
// xHCI TRBs
// ---------------------------------------------------------------------

/// TRB type: Normal (bulk/interrupt data).
pub const TRB_TYPE_NORMAL: u32 = 1;
/// TRB type: Setup Stage (control).
pub const TRB_TYPE_SETUP: u32 = 2;
/// TRB type: Data Stage (control).
pub const TRB_TYPE_DATA: u32 = 3;
/// TRB type: Status Stage (control).
pub const TRB_TYPE_STATUS: u32 = 4;
/// TRB type: Link (ring wrap).
pub const TRB_TYPE_LINK: u32 = 6;
/// TRB type: Enable Slot command.
pub const TRB_TYPE_ENABLE_SLOT: u32 = 9;
/// TRB type: Disable Slot command.
pub const TRB_TYPE_DISABLE_SLOT: u32 = 10;
/// TRB type: Address Device command.
pub const TRB_TYPE_ADDRESS_DEVICE: u32 = 11;
/// TRB type: Configure Endpoint command.
pub const TRB_TYPE_CONFIGURE_ENDPOINT: u32 = 12;
/// TRB type: Evaluate Context command.
pub const TRB_TYPE_EVALUATE_CONTEXT: u32 = 13;
/// TRB type: Reset Endpoint command.
pub const TRB_TYPE_RESET_ENDPOINT: u32 = 14;
/// TRB type: Stop Endpoint command.
pub const TRB_TYPE_STOP_ENDPOINT: u32 = 15;
/// TRB type: Transfer Event.
pub const TRB_TYPE_TRANSFER_EVENT: u32 = 32;
/// TRB type: Command Completion Event.
pub const TRB_TYPE_COMMAND_COMPLETION: u32 = 33;
/// TRB type: Port Status Change Event.
pub const TRB_TYPE_PORT_STATUS_CHANGE: u32 = 34;

/// An xHCI Transfer Request Block: 16 bytes — a 64-bit parameter, a
/// 32-bit status word, and a 32-bit control word, all little-endian
/// in memory.
///
/// The constructors below always leave the cycle bit (control bit 0)
/// clear; ring code ORs in the current cycle state from
/// [`RingState::advance`] when it writes the TRB into a ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Trb {
    pub param: u64,
    pub status: u32,
    pub control: u32,
}

/// Event TRBs share the TRB layout; the event-specific accessors
/// (`completion_code`, `slot_id`, `endpoint_id`,
/// `residual_length`) are methods on [`Trb`].
pub type EventTrb = Trb;

impl Trb {
    /// Serialize to the 16-byte little-endian in-memory form.
    pub fn to_bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0..8].copy_from_slice(&self.param.to_le_bytes());
        b[8..12].copy_from_slice(&self.status.to_le_bytes());
        b[12..16].copy_from_slice(&self.control.to_le_bytes());
        b
    }

    /// Parse the 16-byte little-endian in-memory form.
    pub fn from_bytes(b: &[u8; 16]) -> Trb {
        Trb {
            param: u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            status: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            control: u32::from_le_bytes([b[12], b[13], b[14], b[15]]),
        }
    }

    /// TRB type (control bits 15..10).
    pub fn trb_type(&self) -> u32 {
        (self.control >> 10) & 0x3F
    }

    /// Cycle bit (control bit 0).
    pub fn cycle(&self) -> bool {
        self.control & 0x01 != 0
    }

    // -- Event TRB accessors ----------------------------------------

    /// Completion code (status bits 31..24). 1 = Success.
    pub fn completion_code(&self) -> u32 {
        self.status >> 24
    }

    /// Slot ID (control bits 31..24).
    pub fn slot_id(&self) -> u8 {
        (self.control >> 24) as u8
    }

    /// Endpoint ID (control bits 20..16).
    pub fn endpoint_id(&self) -> u8 {
        ((self.control >> 16) & 0x1F) as u8
    }

    /// Residual transfer length (status bits 23..0): bytes of the
    /// transfer that were not moved.
    pub fn residual_length(&self) -> u32 {
        self.status & 0x00FF_FFFF
    }
}

/// Normal TRB for a bulk/interrupt data buffer.
///
/// `length` is masked to the 17-bit TRB Transfer Length field.
/// `ioc` sets Interrupt On Completion (control bit 5).
pub fn normal_trb(buffer_phys: u64, length: u32, ioc: bool) -> Trb {
    Trb {
        param: buffer_phys,
        status: length & 0x1_FFFF,
        control: (TRB_TYPE_NORMAL << 10) | if ioc { 1 << 5 } else { 0 },
    }
}

/// Setup Stage TRB carrying an 8-byte setup packet inline
/// (Immediate Data, control bit 6, is set; transfer length is 8).
///
/// `transfer_type` is the Transfer Type field (control bits 17..16):
/// 0 = no data stage, 2 = OUT data stage, 3 = IN data stage. It is
/// masked to 2 bits.
pub fn setup_trb(setup: [u8; 8], transfer_type: u32) -> Trb {
    Trb {
        param: u64::from_le_bytes(setup),
        status: 8,
        control: (TRB_TYPE_SETUP << 10) | (1 << 6) | ((transfer_type & 0x03) << 16),
    }
}

/// Data Stage TRB for a control transfer's data buffer.
///
/// `data_in` sets the Direction bit (control bit 16): true = IN
/// (device to host), false = OUT. `length` is masked to 17 bits.
pub fn data_trb(buffer_phys: u64, length: u32, data_in: bool) -> Trb {
    Trb {
        param: buffer_phys,
        status: length & 0x1_FFFF,
        control: (TRB_TYPE_DATA << 10) | if data_in { 1 << 16 } else { 0 },
    }
}

/// Status Stage TRB terminating a control transfer.
///
/// `data_in` describes the direction of the preceding *data* stage
/// (pass `false` when there was no data stage). The status stage
/// itself runs in the opposite direction, so the Direction bit is
/// set when `data_in` is false. `ioc` sets Interrupt On Completion.
pub fn status_trb(data_in: bool, ioc: bool) -> Trb {
    Trb {
        param: 0,
        status: 0,
        control: (TRB_TYPE_STATUS << 10)
            | if data_in { 0 } else { 1 << 16 }
            | if ioc { 1 << 5 } else { 0 },
    }
}

/// A command TRB for the command ring: `param` is command-specific
/// (e.g. input-context physical address), `trb_type` one of the
/// command `TRB_TYPE_*` constants, `slot_id` goes in control bits
/// 31..24 (pass 0 for Enable Slot, which has no slot yet).
pub fn command_trb(param: u64, trb_type: u32, slot_id: u8) -> Trb {
    Trb {
        param,
        status: 0,
        control: ((trb_type & 0x3F) << 10) | ((slot_id as u32) << 24),
    }
}

/// Link TRB pointing back to the start of a ring segment.
///
/// `ring_phys` is the physical address of the first TRB in the ring
/// (the low 4 bits are reserved and masked off). `toggle_cycle`
/// sets the Toggle Cycle bit (control bit 1), which a single-segment
/// ring wants so the controller flips its cycle expectation at wrap.
pub fn link_trb(ring_phys: u64, toggle_cycle: bool) -> Trb {
    Trb {
        param: ring_phys & !0x0F,
        status: 0,
        control: (TRB_TYPE_LINK << 10) | if toggle_cycle { 1 << 1 } else { 0 },
    }
}

// ---------------------------------------------------------------------
// Ring bookkeeping
// ---------------------------------------------------------------------

/// Producer state for a single-segment xHCI ring (transfer or
/// command).
///
/// `size` is the total number of TRB slots in the ring *including*
/// the final slot, which is permanently reserved for a Link TRB
/// back to the ring start. Usable entries are therefore
/// `0 .. size - 1`.
///
/// The cycle state starts at `true` (the xHCI convention: the
/// controller's consumer cycle state is initialized to 1, and the
/// Link TRB carries Toggle Cycle). Each call to [`Self::advance`]
/// hands out the next usable index together with the cycle bit to
/// write into that TRB, then moves on; wrapping from the last usable
/// entry back to index 0 flips the cycle bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingState {
    /// Next usable index to write.
    pub index: usize,
    /// Cycle bit to write into the next TRB.
    pub cycle: bool,
    /// Total slots in the ring, including the Link TRB slot.
    pub size: usize,
}

impl RingState {
    /// Create a ring of `size` total slots (last one reserved for
    /// the Link TRB). Panics if `size < 2`, since such a ring would
    /// have no usable entries — that is a programming error, not a
    /// runtime condition.
    pub fn new(size: usize) -> Self {
        assert!(
            size >= 2,
            "xHCI ring needs at least 1 usable TRB + Link TRB"
        );
        RingState {
            index: 0,
            cycle: true,
            size,
        }
    }

    /// Number of usable entries (total minus the Link TRB slot).
    pub fn usable(&self) -> usize {
        self.size - 1
    }

    /// Reserve the next entry: returns `(index, cycle)` — write the
    /// TRB at `index` with its cycle bit set to `cycle` — then
    /// advances to the following entry, wrapping from the last
    /// usable index back to 0 and toggling the cycle bit on wrap.
    ///
    /// Example with `size == 4` (usable indices 0, 1, 2; index 3 is
    /// the Link TRB): successive calls return `(0, true)`,
    /// `(1, true)`, `(2, true)`, `(0, false)`, `(1, false)`,
    /// `(2, false)`, `(0, true)`, ...
    pub fn advance(&mut self) -> (usize, bool) {
        let result = (self.index, self.cycle);
        self.index += 1;
        if self.index >= self.size - 1 {
            self.index = 0;
            self.cycle = !self.cycle;
        }
        result
    }
}

// ---------------------------------------------------------------------
// Control-transfer setup packet
// ---------------------------------------------------------------------

/// Build an 8-byte setup packet: `bmRequestType`, `bRequest`, then
/// `wValue`, `wIndex`, `wLength` as little-endian u16s.
pub fn setup_packet(request_type: u8, request: u8, value: u16, index: u16, length: u16) -> [u8; 8] {
    let mut p = [0u8; 8];
    p[0] = request_type;
    p[1] = request;
    p[2..4].copy_from_slice(&value.to_le_bytes());
    p[4..6].copy_from_slice(&index.to_le_bytes());
    p[6..8].copy_from_slice(&length.to_le_bytes());
    p
}

/// Parse a Supported Protocol extended capability (ID 2) from its
/// first three dwords. Returns (major version, first port (1-based),
/// port count). Real Intel PCH xHCI splits its root ports into a
/// USB 2.0 range and a USB 3.x range this way; knowing which is
/// which matters for reset behaviour and boot diagnostics.
pub fn parse_supported_protocol(dw: [u32; 3]) -> Option<(u8, u8, u8)> {
    if dw[0] & 0xFF != 2 {
        return None;
    }
    let major = (dw[0] >> 24) as u8;
    let offset = (dw[2] & 0xFF) as u8;
    let count = ((dw[2] >> 8) & 0xFF) as u8;
    if major == 0 || offset == 0 || count == 0 {
        return None;
    }
    Some((major, offset, count))
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    // -- Device descriptor ------------------------------------------

    fn sample_device_descriptor() -> [u8; 18] {
        // A mass-storage-ish device: VID 0x0781, PID 0x5583.
        [
            18, 1, // bLength, bDescriptorType
            0x00, 0x03, // bcdUSB 3.00
            0x00, 0x00, 0x00, // class/subclass/protocol (per-interface)
            64,   // bMaxPacketSize0
            0x81, 0x07, // idVendor 0x0781
            0x83, 0x55, // idProduct 0x5583
            0x00, 0x01, // bcdDevice
            1, 2, 3, // string indices
            1, // bNumConfigurations
        ]
    }

    #[test]
    fn device_descriptor_parses() {
        let d = parse_device_descriptor(&sample_device_descriptor()).unwrap();
        assert_eq!(d.vendor_id, 0x0781);
        assert_eq!(d.product_id, 0x5583);
        assert_eq!(d.device_class, 0);
        assert_eq!(d.max_packet_size0, 64);
        assert_eq!(d.num_configurations, 1);
    }

    #[test]
    fn device_descriptor_class_fields_and_trailing_bytes() {
        let mut buf = vec![0u8; 64]; // oversized control buffer
        buf[..18].copy_from_slice(&sample_device_descriptor());
        buf[4] = 0x03; // HID
        buf[5] = 0x01; // boot
        buf[6] = 0x01; // keyboard
        buf[7] = 8;
        buf[17] = 2;
        let d = parse_device_descriptor(&buf).unwrap();
        assert_eq!(d.device_class, 0x03);
        assert_eq!(d.device_subclass, 0x01);
        assert_eq!(d.device_protocol, 0x01);
        assert_eq!(d.max_packet_size0, 8);
        assert_eq!(d.num_configurations, 2);
    }

    #[test]
    fn device_descriptor_rejects_malformed() {
        assert!(parse_device_descriptor(&[]).is_none());
        assert!(parse_device_descriptor(&sample_device_descriptor()[..17]).is_none());

        let mut bad = sample_device_descriptor();
        bad[1] = 2; // not a device descriptor
        assert!(parse_device_descriptor(&bad).is_none());

        let mut bad = sample_device_descriptor();
        bad[0] = 9; // declared length too short
        assert!(parse_device_descriptor(&bad).is_none());

        let mut bad = sample_device_descriptor();
        bad[0] = 32; // declared length past the slice
        assert!(parse_device_descriptor(&bad).is_none());
    }

    // -- Configuration descriptor -----------------------------------

    /// Config(9) + HID interface(9) + HID class desc(9) + interrupt
    /// IN endpoint(7) + MSC interface(9) + bulk IN(7) + bulk OUT(7).
    fn sample_config() -> Vec<u8> {
        let mut v = vec![
            9, 2, 0, 0, 2, 1, 0, 0x80, 50, // config: total patched below, value 1
            9, 4, 0, 0, 1, 0x03, 0x01, 0x01, 0, // iface 0: HID boot keyboard
            9, 0x21, 0x11, 0x01, 0, 1, 0x22, 63, 0, // HID descriptor (skip)
            7, 5, 0x81, 0x03, 8, 0, 10, // ep1 IN interrupt, 8 bytes
            9, 4, 1, 0, 2, 0x08, 0x06, 0x50, 0, // iface 1: MSC BOT
            7, 5, 0x82, 0x02, 0x00, 0x02, 0, // ep2 IN bulk, 512 bytes
            7, 5, 0x02, 0x02, 0x00, 0x02, 0, // ep2 OUT bulk, 512 bytes
        ];
        let total = v.len() as u16;
        v[2..4].copy_from_slice(&total.to_le_bytes());
        v
    }

    #[test]
    fn config_descriptor_parses_tree() {
        let blob = sample_config();
        let c = parse_config_descriptor(&blob).unwrap();
        assert_eq!(c.total_length as usize, blob.len());
        assert_eq!(c.config_value, 1);
        assert_eq!(c.interfaces.len(), 2);

        let hid = &c.interfaces[0];
        assert_eq!(hid.number, 0);
        assert_eq!(hid.alt_setting, 0);
        assert_eq!(hid.class, 0x03);
        assert_eq!(hid.subclass, 0x01);
        assert_eq!(hid.protocol, 0x01);
        assert_eq!(hid.endpoints.len(), 1);
        let ep = hid.endpoints[0];
        assert_eq!(ep.number(), 1);
        assert!(ep.is_in());
        assert_eq!(ep.transfer_type(), 3); // interrupt
        assert_eq!(ep.max_packet_size, 8);
        assert_eq!(ep.interval, 10);

        let msc = &c.interfaces[1];
        assert_eq!(msc.number, 1);
        assert_eq!(msc.class, 0x08);
        assert_eq!(msc.subclass, 0x06);
        assert_eq!(msc.protocol, 0x50);
        assert_eq!(msc.endpoints.len(), 2);
        assert!(msc.endpoints[0].is_in());
        assert_eq!(msc.endpoints[0].number(), 2);
        assert_eq!(msc.endpoints[0].transfer_type(), 2); // bulk
        assert_eq!(msc.endpoints[0].max_packet_size, 512);
        assert!(!msc.endpoints[1].is_in());
        assert_eq!(msc.endpoints[1].number(), 2);
    }

    #[test]
    fn config_descriptor_skips_alt_settings_and_their_endpoints() {
        let mut v = vec![
            9, 2, 0, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 0x08, 0x06, 0x50,
            0, // iface 0 alt 0
            7, 5, 0x81, 0x02, 64, 0, 0, // ep1 IN bulk
            9, 4, 0, 1, 1, 0x08, 0x06, 0x50, 0, // iface 0 alt 1 (skip)
            7, 5, 0x83, 0x02, 64, 0, 0, // alt-1 endpoint (must not attach)
        ];
        let total = v.len() as u16;
        v[2..4].copy_from_slice(&total.to_le_bytes());
        let c = parse_config_descriptor(&v).unwrap();
        assert_eq!(c.interfaces.len(), 1);
        assert_eq!(c.interfaces[0].endpoints.len(), 1);
        assert_eq!(c.interfaces[0].endpoints[0].number(), 1);
    }

    #[test]
    fn config_descriptor_rejects_bad_header() {
        assert!(parse_config_descriptor(&[]).is_none());
        assert!(parse_config_descriptor(&[9, 2, 9, 0]).is_none()); // truncated
                                                                   // Wrong type.
        assert!(parse_config_descriptor(&[9, 1, 9, 0, 0, 1, 0, 0x80, 50]).is_none());
        // Header length too short.
        assert!(parse_config_descriptor(&[4, 2, 9, 0, 0, 1, 0, 0x80, 50]).is_none());
        // Total length smaller than the header.
        assert!(parse_config_descriptor(&[9, 2, 5, 0, 0, 1, 0, 0x80, 50]).is_none());
    }

    #[test]
    fn config_descriptor_survives_malformed_chain() {
        // Zero-length descriptor after a good interface: must stop,
        // not loop, and keep what was collected.
        let mut v = vec![
            9, 2, 0, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 0, 0x03, 0x01, 0x01, 0, 0, 5, 0x81, 0x03, 8,
            0, 10, // bLength 0
        ];
        let total = v.len() as u16;
        v[2..4].copy_from_slice(&total.to_le_bytes());
        let c = parse_config_descriptor(&v).unwrap();
        assert_eq!(c.interfaces.len(), 1);
        assert!(c.interfaces[0].endpoints.is_empty());

        // Descriptor claiming to run past the end: stop.
        let mut v = vec![
            9, 2, 0, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 0x03, 0x01, 0x01, 0, 7, 5,
            0x81, // truncated endpoint
        ];
        let total = v.len() as u16;
        v[2..4].copy_from_slice(&total.to_le_bytes());
        let c = parse_config_descriptor(&v).unwrap();
        assert_eq!(c.interfaces.len(), 1);
        assert!(c.interfaces[0].endpoints.is_empty());

        // wTotalLength larger than the slice: walk the slice only.
        let mut v = sample_config();
        v[2..4].copy_from_slice(&9999u16.to_le_bytes());
        let c = parse_config_descriptor(&v).unwrap();
        assert_eq!(c.interfaces.len(), 2);

        // wTotalLength cuts the chain early: later interfaces unseen.
        let mut v = sample_config();
        v[2..4].copy_from_slice(&18u16.to_le_bytes()); // header + first iface
        let c = parse_config_descriptor(&v).unwrap();
        assert_eq!(c.interfaces.len(), 1);
        assert!(c.interfaces[0].endpoints.is_empty());

        // Endpoint before any interface: ignored, no panic.
        let mut v = vec![9, 2, 0, 0, 0, 1, 0, 0x80, 50, 7, 5, 0x81, 0x03, 8, 0, 10];
        let total = v.len() as u16;
        v[2..4].copy_from_slice(&total.to_le_bytes());
        let c = parse_config_descriptor(&v).unwrap();
        assert!(c.interfaces.is_empty());
    }

    // -- HID keyboard ------------------------------------------------

    fn report(modifiers: u8, keys: &[u8]) -> [u8; 8] {
        let mut r = [0u8; 8];
        r[0] = modifiers;
        for (i, &k) in keys.iter().enumerate() {
            r[2 + i] = k;
        }
        r
    }

    #[test]
    fn hid_letters_and_new_key_diff() {
        let mut kb = HidKeyboardState::new();
        let mut out = Vec::new();
        kb.feed_report(&report(0, &[0x04]), &mut out); // 'a' down
        assert_eq!(out, vec![b'a']);
        // Still held: no repeat.
        kb.feed_report(&report(0, &[0x04]), &mut out);
        assert_eq!(out, vec![b'a']);
        // 'b' joins while 'a' held: only 'b' is new.
        kb.feed_report(&report(0, &[0x04, 0x05]), &mut out);
        assert_eq!(out, vec![b'a', b'b']);
        // All released, then 'a' again: emitted again.
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0, &[0x04]), &mut out);
        assert_eq!(out, vec![b'a', b'b', b'a']);
        // Whole alphabet endpoints.
        let mut kb = HidKeyboardState::new();
        let mut out = Vec::new();
        kb.feed_report(&report(0, &[0x1D]), &mut out);
        assert_eq!(out, vec![b'z']);
    }

    #[test]
    fn hid_shift_and_caps() {
        let mut kb = HidKeyboardState::new();
        let mut out = Vec::new();
        kb.feed_report(&report(0x02, &[0x04]), &mut out); // Shift-A
        assert_eq!(out, vec![b'A']);
        kb.feed_report(&report(0, &[]), &mut out);
        // Right shift works too; digit row shifts to symbols.
        kb.feed_report(&report(0x20, &[0x1E, 0x27]), &mut out); // ! )
        assert_eq!(out, vec![b'A', b'!', b')']);
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0, &[0x1E, 0x27]), &mut out); // 1 0
        assert_eq!(out, vec![b'A', b'!', b')', b'1', b'0']);
    }

    #[test]
    fn hid_caps_lock_toggles_and_xors_with_shift() {
        let mut kb = HidKeyboardState::new();
        let mut out = Vec::new();
        kb.feed_report(&report(0, &[0x39]), &mut out); // Caps on, no byte
        assert!(out.is_empty());
        assert!(kb.caps_lock());
        // Holding caps across reports must not re-toggle.
        kb.feed_report(&report(0, &[0x39]), &mut out);
        assert!(kb.caps_lock());
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0, &[0x04]), &mut out); // 'A' via caps
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0x02, &[0x04]), &mut out); // Shift+caps = 'a'
        kb.feed_report(&report(0, &[]), &mut out);
        // Caps does not shift digits.
        kb.feed_report(&report(0, &[0x1E]), &mut out);
        assert_eq!(out, vec![b'A', b'a', b'1']);
        // Toggle back off.
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0, &[0x39]), &mut out);
        assert!(!kb.caps_lock());
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0, &[0x04]), &mut out);
        assert_eq!(out, vec![b'A', b'a', b'1', b'a']);
    }

    #[test]
    fn hid_punctuation_shifted_and_unshifted() {
        let cases: &[(u8, u8, u8)] = &[
            (0x2D, b'-', b'_'),
            (0x2E, b'=', b'+'),
            (0x2F, b'[', b'{'),
            (0x30, b']', b'}'),
            (0x31, b'\\', b'|'),
            (0x33, b';', b':'),
            (0x34, b'\'', b'"'),
            (0x35, b'`', b'~'),
            (0x36, b',', b'<'),
            (0x37, b'.', b'>'),
            (0x38, b'/', b'?'),
            (0x1F, b'2', b'@'),
            (0x20, b'3', b'#'),
            (0x21, b'4', b'$'),
            (0x22, b'5', b'%'),
            (0x23, b'6', b'^'),
            (0x24, b'7', b'&'),
            (0x25, b'8', b'*'),
            (0x26, b'9', b'('),
        ];
        for &(key, plain, shifted) in cases {
            let mut kb = HidKeyboardState::new();
            let mut out = Vec::new();
            kb.feed_report(&report(0, &[key]), &mut out);
            assert_eq!(out, vec![plain], "key {key:#04x} unshifted");
            let mut kb = HidKeyboardState::new();
            let mut out = Vec::new();
            kb.feed_report(&report(0x02, &[key]), &mut out);
            assert_eq!(out, vec![shifted], "key {key:#04x} shifted");
        }
    }

    #[test]
    fn hid_control_keys_and_specials() {
        let mut kb = HidKeyboardState::new();
        let mut out = Vec::new();
        kb.feed_report(&report(0, &[0x28]), &mut out); // Enter
        kb.feed_report(&report(0, &[0x29]), &mut out); // Escape
        kb.feed_report(&report(0, &[0x2A]), &mut out); // Backspace
        kb.feed_report(&report(0, &[0x2B]), &mut out); // Tab
        kb.feed_report(&report(0, &[0x2C]), &mut out); // Space
        kb.feed_report(&report(0, &[0x4C]), &mut out); // Delete
        assert_eq!(out, vec![0x0D, 0x1B, 0x08, 0x09, b' ', 0x7F]);
    }

    #[test]
    fn hid_ctrl_combinations() {
        let mut kb = HidKeyboardState::new();
        let mut out = Vec::new();
        kb.feed_report(&report(0x01, &[0x06]), &mut out); // Ctrl-C = 3
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0x10, &[0x04]), &mut out); // RightCtrl-A = 1
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0x01, &[0x1D]), &mut out); // Ctrl-Z = 26
        kb.feed_report(&report(0, &[]), &mut out);
        // Shift does not change Ctrl-letter.
        kb.feed_report(&report(0x03, &[0x08]), &mut out); // Ctrl-Shift-E = 5
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0x01, &[0x2F]), &mut out); // Ctrl-[ = ESC
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0x01, &[0x30]), &mut out); // Ctrl-] = 0x1D
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0x01, &[0x31]), &mut out); // Ctrl-\ = 0x1C
        kb.feed_report(&report(0, &[]), &mut out);
        kb.feed_report(&report(0x01, &[0x2C]), &mut out); // Ctrl-Space = 0
        assert_eq!(out, vec![3, 1, 26, 5, 0x1B, 0x1D, 0x1C, 0x00]);
    }

    #[test]
    fn hid_rollover_and_ignored_keys() {
        let mut kb = HidKeyboardState::new();
        let mut out = Vec::new();
        kb.feed_report(&report(0, &[0x04]), &mut out); // 'a'
                                                       // Rollover report: nothing emitted, prev set preserved...
        kb.feed_report(&report(0, &[1, 1, 1, 1, 1, 1]), &mut out);
        assert_eq!(out, vec![b'a']);
        // ...so 'a' still held afterwards does not repeat.
        kb.feed_report(&report(0, &[0x04]), &mut out);
        assert_eq!(out, vec![b'a']);
        kb.feed_report(&report(0, &[]), &mut out);
        // Arrows, F1, Home, modifier usages as keycodes: nothing.
        kb.feed_report(&report(0, &[0x4F, 0x50, 0x51, 0x52, 0x3A, 0x4A]), &mut out);
        assert_eq!(out, vec![b'a']);
        kb.feed_report(&report(0, &[0xE0, 0xE1]), &mut out);
        assert_eq!(out, vec![b'a']);
    }

    #[test]
    fn hid_keypad() {
        let mut kb = HidKeyboardState::new();
        let mut out = Vec::new();
        kb.feed_report(&report(0, &[0x59, 0x5A, 0x5B]), &mut out); // 1 2 3
        kb.feed_report(&report(0, &[0x62, 0x63, 0x57]), &mut out); // 0 . +
        kb.feed_report(&report(0, &[0x54, 0x55, 0x56]), &mut out); // / * -
        kb.feed_report(&report(0, &[0x58]), &mut out); // keypad Enter
        assert_eq!(
            out,
            vec![b'1', b'2', b'3', b'0', b'.', b'+', b'/', b'*', b'-', 0x0D]
        );
    }

    // -- BOT ---------------------------------------------------------

    #[test]
    fn cbw_layout() {
        let (cdb, len) = scsi_read10(0x0102_0304, 8);
        let cbw = build_cbw(0xAABB_CCDD, 4096, true, 0, &cdb[..len]);
        assert_eq!(cbw.len(), 31);
        assert_eq!(&cbw[0..4], b"USBC");
        assert_eq!(&cbw[4..8], &[0xDD, 0xCC, 0xBB, 0xAA]); // tag LE
        assert_eq!(&cbw[8..12], &[0x00, 0x10, 0x00, 0x00]); // 4096 LE
        assert_eq!(cbw[12], 0x80); // data IN
        assert_eq!(cbw[13], 0); // LUN
        assert_eq!(cbw[14], 10); // CDB length
        assert_eq!(&cbw[15..25], &cdb[..10]);
        assert!(cbw[25..31].iter().all(|&x| x == 0)); // zero padding
    }

    #[test]
    fn cbw_out_direction_lun_mask_and_cdb_truncation() {
        let long_cdb = [0xFFu8; 20];
        let cbw = build_cbw(1, 0, false, 0x1F, &long_cdb);
        assert_eq!(cbw[12], 0x00); // data OUT / none
        assert_eq!(cbw[13], 0x0F); // LUN masked to 4 bits
        assert_eq!(cbw[14], 16); // CDB truncated to 16
        assert!(cbw[15..31].iter().all(|&x| x == 0xFF));
    }

    #[test]
    fn csw_parses_and_rejects() {
        let mut b = [0u8; 13];
        b[0..4].copy_from_slice(b"USBS");
        b[4..8].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        b[8..12].copy_from_slice(&512u32.to_le_bytes());
        b[12] = 1;
        let csw = parse_csw(&b).unwrap();
        assert_eq!(csw.tag, 0x1122_3344);
        assert_eq!(csw.data_residue, 512);
        assert_eq!(csw.status, 1);

        assert!(parse_csw(&b[..12]).is_none()); // truncated
        let mut bad = b;
        bad[0] = b'X'; // bad signature
        assert!(parse_csw(&bad).is_none());
        // Signatures are the documented constants.
        assert_eq!(CBW_SIGNATURE, u32::from_le_bytes(*b"USBC"));
        assert_eq!(CSW_SIGNATURE, u32::from_le_bytes(*b"USBS"));
    }

    // -- SCSI CDBs ----------------------------------------------------

    #[test]
    fn scsi_cdb_bytes() {
        let (cdb, len) = scsi_inquiry(36);
        assert_eq!(len, 6);
        assert_eq!(&cdb[..len], &[0x12, 0, 0, 0, 36, 0]);
        let (cdb, _) = scsi_inquiry(0x0100);
        assert_eq!(&cdb[..6], &[0x12, 0, 0, 0x01, 0x00, 0]); // BE alloc len

        let (cdb, len) = scsi_test_unit_ready();
        assert_eq!((len, &cdb[..len]), (6, &[0, 0, 0, 0, 0, 0][..]));

        let (cdb, len) = scsi_request_sense(18);
        assert_eq!(&cdb[..len], &[0x03, 0, 0, 0, 18, 0]);

        let (cdb, len) = scsi_read_capacity10();
        assert_eq!(len, 10);
        assert_eq!(cdb[0], 0x25);
        assert!(cdb[1..10].iter().all(|&x| x == 0));

        let (cdb, len) = scsi_read10(0x0102_0304, 0x0506);
        assert_eq!(len, 10);
        assert_eq!(
            &cdb[..len],
            &[0x28, 0, 0x01, 0x02, 0x03, 0x04, 0, 0x05, 0x06, 0]
        );

        let (cdb, len) = scsi_write10(0xDEAD_BEEF, 1, false);
        assert_eq!(&cdb[..len], &[0x2A, 0, 0xDE, 0xAD, 0xBE, 0xEF, 0, 0, 1, 0]);
        let (cdb, _) = scsi_write10(0, 1, true);
        assert_eq!(cdb[1], 0x08); // FUA

        let (cdb, len) = scsi_start_stop(true);
        assert_eq!(&cdb[..len], &[0x1B, 0, 0, 0, 0x03, 0]);
        let (cdb, _) = scsi_start_stop(false);
        assert_eq!(cdb[4], 0x02);
    }

    // -- TRBs ----------------------------------------------------------

    #[test]
    fn trb_bytes_round_trip() {
        let trb = Trb {
            param: 0x1122_3344_5566_7788,
            status: 0x99AA_BBCC,
            control: 0xDDEE_FF00,
        };
        let bytes = trb.to_bytes();
        assert_eq!(
            bytes,
            [
                0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, // param LE
                0xCC, 0xBB, 0xAA, 0x99, // status LE
                0x00, 0xFF, 0xEE, 0xDD, // control LE
            ]
        );
        assert_eq!(Trb::from_bytes(&bytes), trb);
    }

    #[test]
    fn normal_trb_fields() {
        let trb = normal_trb(0x1000, 512, true);
        assert_eq!(trb.param, 0x1000);
        assert_eq!(trb.status, 512);
        assert_eq!(trb.trb_type(), TRB_TYPE_NORMAL);
        assert!(!trb.cycle()); // cycle is the ring code's job
        assert_ne!(trb.control & (1 << 5), 0); // IOC
        let trb = normal_trb(0x1000, 0xFFFF_FFFF, false);
        assert_eq!(trb.status, 0x1_FFFF); // length masked to 17 bits
        assert_eq!(trb.control & (1 << 5), 0);
    }

    #[test]
    fn setup_data_status_trb_fields() {
        let setup = setup_packet(0x80, 6, 0x0100, 0, 18); // GET_DESCRIPTOR device
        let trb = setup_trb(setup, 3); // IN data stage
        assert_eq!(trb.param.to_le_bytes(), setup);
        assert_eq!(trb.status, 8);
        assert_eq!(trb.trb_type(), TRB_TYPE_SETUP);
        assert_ne!(trb.control & (1 << 6), 0); // IDT
        assert_eq!((trb.control >> 16) & 3, 3); // TRT = IN

        let trb = data_trb(0x2000, 18, true);
        assert_eq!(trb.trb_type(), TRB_TYPE_DATA);
        assert_eq!(trb.status, 18);
        assert_ne!(trb.control & (1 << 16), 0); // DIR = IN
        let trb = data_trb(0x2000, 18, false);
        assert_eq!(trb.control & (1 << 16), 0); // DIR = OUT

        // Status stage runs opposite the data stage.
        let trb = status_trb(true, true); // data was IN -> status OUT
        assert_eq!(trb.trb_type(), TRB_TYPE_STATUS);
        assert_eq!(trb.control & (1 << 16), 0);
        assert_ne!(trb.control & (1 << 5), 0); // IOC
        let trb = status_trb(false, false); // no/OUT data -> status IN
        assert_ne!(trb.control & (1 << 16), 0);
        assert_eq!(trb.control & (1 << 5), 0);
    }

    #[test]
    fn command_and_link_trb_fields() {
        let trb = command_trb(0, TRB_TYPE_ENABLE_SLOT, 0);
        assert_eq!(trb.trb_type(), TRB_TYPE_ENABLE_SLOT);
        assert_eq!(trb.slot_id(), 0);

        let trb = command_trb(0x4000, TRB_TYPE_ADDRESS_DEVICE, 3);
        assert_eq!(trb.param, 0x4000);
        assert_eq!(trb.trb_type(), TRB_TYPE_ADDRESS_DEVICE);
        assert_eq!(trb.slot_id(), 3);
        assert!(!trb.cycle());

        let trb = link_trb(0x5000, true);
        assert_eq!(trb.param, 0x5000);
        assert_eq!(trb.trb_type(), TRB_TYPE_LINK);
        assert_ne!(trb.control & (1 << 1), 0); // Toggle Cycle
        let trb = link_trb(0x500F, false);
        assert_eq!(trb.param, 0x5000); // low 4 bits masked off
        assert_eq!(trb.control & (1 << 1), 0);
    }

    #[test]
    fn event_trb_decoding() {
        // Transfer event: success, 16 residual bytes, slot 2, ep 3.
        let ev: EventTrb = Trb {
            param: 0x6000, // pointer to the completed TRB
            status: (1 << 24) | 16,
            control: (TRB_TYPE_TRANSFER_EVENT << 10) | (3 << 16) | (2 << 24) | 1,
        };
        assert_eq!(ev.trb_type(), TRB_TYPE_TRANSFER_EVENT);
        assert_eq!(ev.completion_code(), 1); // Success
        assert_eq!(ev.residual_length(), 16);
        assert_eq!(ev.slot_id(), 2);
        assert_eq!(ev.endpoint_id(), 3);
        assert!(ev.cycle());

        // Command completion with a failure code.
        let ev = Trb {
            param: 0x7000,
            status: 5 << 24, // TRB Error
            control: (TRB_TYPE_COMMAND_COMPLETION << 10) | (1 << 24),
        };
        assert_eq!(ev.completion_code(), 5);
        assert_eq!(ev.residual_length(), 0);
        assert_eq!(ev.slot_id(), 1);
        assert!(!ev.cycle());
    }

    // -- Ring ----------------------------------------------------------

    #[test]
    fn ring_advance_wraps_and_toggles_cycle() {
        let mut ring = RingState::new(4); // usable 0,1,2; 3 = Link
        assert_eq!(ring.usable(), 3);
        let seq: Vec<(usize, bool)> = (0..8).map(|_| ring.advance()).collect();
        assert_eq!(
            seq,
            vec![
                (0, true),
                (1, true),
                (2, true),
                (0, false),
                (1, false),
                (2, false),
                (0, true),
                (1, true),
            ]
        );
        // State after the sequence: next write is index 2, cycle true.
        assert_eq!(ring.index, 2);
        assert!(ring.cycle);
    }

    #[test]
    fn ring_minimum_size() {
        let mut ring = RingState::new(2); // one usable entry + Link
        assert_eq!(ring.advance(), (0, true));
        assert_eq!(ring.advance(), (0, false));
        assert_eq!(ring.advance(), (0, true));
    }

    #[test]
    #[should_panic]
    fn ring_rejects_degenerate_size() {
        let _ = RingState::new(1);
    }

    // -- Setup packet ---------------------------------------------------

    #[test]
    fn setup_packet_bytes() {
        // SET_ADDRESS 5: host-to-device, request 5, value 5.
        assert_eq!(setup_packet(0x00, 5, 5, 0, 0), [0x00, 5, 5, 0, 0, 0, 0, 0]);
        // GET_DESCRIPTOR config, 9 bytes: value 0x0200, length 9.
        assert_eq!(
            setup_packet(0x80, 6, 0x0200, 0, 9),
            [0x80, 6, 0x00, 0x02, 0, 0, 9, 0]
        );
        // Little-endian u16 fields throughout.
        assert_eq!(
            setup_packet(0x21, 0x0B, 0x0102, 0x0304, 0x0506),
            [0x21, 0x0B, 0x02, 0x01, 0x04, 0x03, 0x06, 0x05]
        );
    }

    #[test]
    fn supported_protocol_parse() {
        // Intel PCH style: USB 2.0 ports 1..=14, USB 3.x ports 15..=18.
        let usb2 = [2 | (3 << 8) | (2 << 24), 0x2042_5355, 1 | (14 << 8)];
        assert_eq!(parse_supported_protocol(usb2), Some((2, 1, 14)));
        let usb3 = [2 | (3 << 24), 0x2042_5355, 15 | (4 << 8)];
        assert_eq!(parse_supported_protocol(usb3), Some((3, 15, 4)));
        assert_eq!(parse_supported_protocol([1, 0, 0]), None);
        assert_eq!(parse_supported_protocol([2, 0, 0]), None);
    }
}

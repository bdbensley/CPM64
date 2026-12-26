//! Pure protocol logic for internal-disk storage: AHCI command
//! structures, NVMe command/identify structures, and GPT
//! parsing/building for the installer. No hardware access —
//! everything here is host-tested (see the unit tests below). The
//! hardware sides live in [`crate::ahci`] and [`crate::nvme`].
//!
//! All sector counts in this module are 512-byte sectors unless a
//! name says otherwise.

use alloc::string::String;
use alloc::vec::Vec;

// ------------------------------------------------------------------
// AHCI / ATA
// ------------------------------------------------------------------

/// ATA commands used by the AHCI driver.
pub mod ata_cmd {
    pub const IDENTIFY_DEVICE: u8 = 0xEC;
    pub const READ_DMA_EXT: u8 = 0x25;
    pub const WRITE_DMA_EXT: u8 = 0x35;
    pub const FLUSH_CACHE_EXT: u8 = 0xEA;
}

/// Build a Register Host-to-Device FIS (20 bytes used of the
/// 64-byte command FIS area) for an ATA command with LBA48
/// addressing. `count` is the sector count (0 = 65536 for DMA
/// commands; the driver chunks well below that). For IDENTIFY and
/// FLUSH, pass lba/count 0.
pub fn h2d_fis(command: u8, lba: u64, count: u16) -> [u8; 20] {
    let mut fis = [0u8; 20];
    fis[0] = 0x27; // FIS type: Register H2D
    fis[1] = 0x80; // C bit: this FIS updates the command register
    fis[2] = command;
    fis[3] = 0; // features low
    fis[4] = lba as u8;
    fis[5] = (lba >> 8) as u8;
    fis[6] = (lba >> 16) as u8;
    fis[7] = 0x40; // device: LBA mode
    fis[8] = (lba >> 24) as u8;
    fis[9] = (lba >> 32) as u8;
    fis[10] = (lba >> 40) as u8;
    fis[11] = 0; // features high
    fis[12] = count as u8;
    fis[13] = (count >> 8) as u8;
    // fis[14] ICC, fis[15] control: 0
    fis
}

/// AHCI command header (32 bytes). `cfl` is the command FIS length
/// in dwords (5 for the 20-byte H2D FIS), `write` sets the W bit,
/// `prdtl` is the number of PRDT entries. PRDBC (bytes transferred)
/// is written by hardware, so it starts at 0.
pub fn command_header(cfl: u8, write: bool, prdtl: u16, table_phys: u64) -> [u8; 32] {
    let mut hdr = [0u8; 32];
    let dw0: u32 = (cfl as u32 & 0x1F)
        | if write { 1 << 6 } else { 0 }
        | ((prdtl as u32) << 16);
    hdr[0..4].copy_from_slice(&dw0.to_le_bytes());
    // hdr[4..8] PRDBC = 0
    hdr[8..16].copy_from_slice(&table_phys.to_le_bytes());
    hdr
}

/// One PRDT entry (16 bytes): data base address, byte count - 1
/// (bit 31 = interrupt on completion, left clear — we poll).
pub fn prdt_entry(data_phys: u64, byte_count: u32) -> [u8; 16] {
    let mut e = [0u8; 16];
    e[0..8].copy_from_slice(&data_phys.to_le_bytes());
    let dbc = byte_count.saturating_sub(1) & 0x3F_FFFF;
    e[12..16].copy_from_slice(&dbc.to_le_bytes());
    e
}

/// What IDENTIFY DEVICE tells us that the driver needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtaIdentify {
    /// Model string (words 27-46, byte-swapped ASCII, trimmed).
    pub model: String,
    /// Total addressable sectors in *logical* sectors (LBA48 count
    /// if present, else LBA28).
    pub logical_sectors: u64,
    /// Logical sector size in bytes (512 unless word 106 says the
    /// drive reports a different size in words 117-118).
    pub logical_sector_bytes: u32,
    /// True if the drive supports the LBA48 command set (word 83
    /// bit 10) — required for READ/WRITE DMA EXT.
    pub lba48: bool,
}

fn ident_word(data: &[u8; 512], word: usize) -> u16 {
    u16::from_le_bytes([data[word * 2], data[word * 2 + 1]])
}

/// Parse a 512-byte IDENTIFY DEVICE response.
pub fn parse_identify(data: &[u8; 512]) -> AtaIdentify {
    let mut model = String::new();
    for w in 27..=46 {
        let word = ident_word(data, w);
        for b in [word >> 8, word & 0xFF] {
            let b = b as u8;
            if (0x20..0x7F).contains(&b) {
                model.push(b as char);
            }
        }
    }
    let model = String::from(model.trim());
    let lba48 = ident_word(data, 83) & (1 << 10) != 0;
    let sectors48 = (ident_word(data, 100) as u64)
        | ((ident_word(data, 101) as u64) << 16)
        | ((ident_word(data, 102) as u64) << 32)
        | ((ident_word(data, 103) as u64) << 48);
    let sectors28 =
        (ident_word(data, 60) as u64) | ((ident_word(data, 61) as u64) << 16);
    let logical_sectors = if lba48 && sectors48 > 0 {
        sectors48
    } else {
        sectors28
    };
    // Word 106: bit 14 set + bit 15 clear = valid; bit 12 = logical
    // sector longer than 256 words, size in words 117-118 (in words).
    let w106 = ident_word(data, 106);
    let logical_sector_bytes = if w106 & 0xC000 == 0x4000 && w106 & (1 << 12) != 0 {
        let words = (ident_word(data, 117) as u32) | ((ident_word(data, 118) as u32) << 16);
        if words > 0 {
            words * 2
        } else {
            512
        }
    } else {
        512
    };
    AtaIdentify {
        model,
        logical_sectors,
        logical_sector_bytes,
        lba48,
    }
}

// ------------------------------------------------------------------
// NVMe
// ------------------------------------------------------------------

/// NVMe admin opcodes.
pub mod nvme_admin {
    pub const DELETE_IO_SQ: u8 = 0x00;
    pub const CREATE_IO_SQ: u8 = 0x01;
    pub const CREATE_IO_CQ: u8 = 0x05;
    pub const IDENTIFY: u8 = 0x06;
    pub const SET_FEATURES: u8 = 0x09;
}

/// NVMe NVM command-set opcodes.
pub mod nvme_io {
    pub const FLUSH: u8 = 0x00;
    pub const WRITE: u8 = 0x01;
    pub const READ: u8 = 0x02;
}

/// One NVMe submission-queue entry (64 bytes).
pub fn nvme_command(
    opcode: u8,
    cid: u16,
    nsid: u32,
    prp1: u64,
    prp2: u64,
    cdw10: u32,
    cdw11: u32,
    cdw12: u32,
    cdw13: u32,
) -> [u8; 64] {
    let mut cmd = [0u8; 64];
    cmd[0] = opcode;
    // cmd[1] flags (fused/PSDT = 0: PRP), cmd[2..4] CID
    cmd[2..4].copy_from_slice(&cid.to_le_bytes());
    cmd[4..8].copy_from_slice(&nsid.to_le_bytes());
    // cmd[8..16] reserved, cmd[16..24] MPTR
    cmd[24..32].copy_from_slice(&prp1.to_le_bytes());
    cmd[32..40].copy_from_slice(&prp2.to_le_bytes());
    cmd[40..44].copy_from_slice(&cdw10.to_le_bytes());
    cmd[44..48].copy_from_slice(&cdw11.to_le_bytes());
    cmd[48..52].copy_from_slice(&cdw12.to_le_bytes());
    cmd[52..56].copy_from_slice(&cdw13.to_le_bytes());
    cmd
}

/// Read/Write command: SLBA in CDW10/11, NLB-1 in CDW12 low 16
/// bits, FUA (force unit access) in CDW12 bit 30 for writes.
pub fn nvme_rw_command(
    write: bool,
    cid: u16,
    nsid: u32,
    slba: u64,
    nlb: u32,
    prp1: u64,
    prp2: u64,
) -> [u8; 64] {
    let cdw12 = (nlb.saturating_sub(1) & 0xFFFF) | if write { 1 << 30 } else { 0 };
    nvme_command(
        if write { nvme_io::WRITE } else { nvme_io::READ },
        cid,
        nsid,
        prp1,
        prp2,
        slba as u32,
        (slba >> 32) as u32,
        cdw12,
        0,
    )
}

/// Completion-queue entry DW3 decode: (phase bit, status code).
/// DW3 layout: CID bits 15-0, Phase bit 16, SC bits 24-17, SCT
/// bits 27-25, CRD/M/DNR bits 29-31. The status code combines
/// SCT<<8 | SC; 0 means success.
pub fn nvme_cqe_status(dw3: u32) -> (bool, u32) {
    let phase = dw3 & (1 << 16) != 0;
    let sc = (dw3 >> 17) & 0xFF;
    let sct = (dw3 >> 25) & 0x7;
    (phase, (sct << 8) | sc)
}

/// What Identify Controller tells us that the driver needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NvmeIdentifyController {
    /// Model number (bytes 24-63, ASCII, trimmed).
    pub model: String,
    /// Serial number (bytes 4-23, ASCII, trimmed).
    pub serial: String,
    /// Number of namespaces (NN, bytes 516-519).
    pub num_namespaces: u32,
    /// Maximum data transfer size exponent (MDTS, byte 77): the
    /// largest transfer is 2^MDTS * minimum page size; 0 = no limit
    /// stated.
    pub mdts: u8,
}

fn nvme_ascii(data: &[u8], range: core::ops::Range<usize>) -> String {
    let mut s = String::new();
    for &b in &data[range] {
        if (0x20..0x7F).contains(&b) {
            s.push(b as char);
        }
    }
    String::from(s.trim())
}

/// Parse a 4096-byte Identify Controller response.
pub fn parse_identify_controller(data: &[u8; 4096]) -> NvmeIdentifyController {
    NvmeIdentifyController {
        serial: nvme_ascii(data, 4..24),
        model: nvme_ascii(data, 24..64),
        mdts: data[77],
        num_namespaces: u32::from_le_bytes([data[516], data[517], data[518], data[519]]),
    }
}

/// What Identify Namespace tells us that the driver needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NvmeIdentifyNamespace {
    /// Namespace size in logical blocks (NSZE, bytes 0-7).
    pub nsze: u64,
    /// Logical block size in bytes (2^LBADS of the active LBA
    /// format; 512 or 4096 on real drives).
    pub lba_bytes: u32,
}

/// Parse a 4096-byte Identify Namespace response. Returns None if
/// the namespace is empty/inactive (NSZE 0).
pub fn parse_identify_namespace(data: &[u8; 4096]) -> Option<NvmeIdentifyNamespace> {
    let nsze = u64::from_le_bytes(data[0..8].try_into().unwrap());
    if nsze == 0 {
        return None;
    }
    let flbas = data[26] & 0x0F;
    // LBA format descriptors start at byte 128, 4 bytes each;
    // LBADS is bits 23-16.
    let off = 128 + (flbas as usize) * 4;
    let lbads = data[off + 2];
    if lbads == 0 || lbads > 24 {
        return None;
    }
    Some(NvmeIdentifyNamespace {
        nsze,
        lba_bytes: 1u32 << lbads,
    })
}

/// PRP entries for a physically contiguous buffer: PRP1 is the
/// buffer start; if the transfer spans more than the rest of the
/// first page plus one more page, PRP2 must point at a PRP list.
/// Returns (prp1, prp2_is_list, list entries). The driver copies
/// the list into a DMA page when `prp2_is_list`; otherwise PRP2 is
/// the single second-page address (or 0 for a one-page transfer).
pub fn prp_entries(buf_phys: u64, byte_len: usize) -> (u64, bool, Vec<u64>) {
    const PAGE: u64 = 4096;
    let prp1 = buf_phys;
    if byte_len == 0 {
        return (prp1, false, Vec::new());
    }
    let first_page_room = (PAGE - (buf_phys & (PAGE - 1))) as usize;
    if byte_len <= first_page_room {
        return (prp1, false, Vec::new());
    }
    let rest = byte_len - first_page_room;
    let second_page = (buf_phys & !(PAGE - 1)) + PAGE;
    if rest <= PAGE as usize {
        return (prp1, false, alloc::vec![second_page]);
    }
    // PRP list: one entry per page after the first.
    let pages = rest.div_ceil(PAGE as usize);
    let mut list = Vec::with_capacity(pages);
    for i in 0..pages {
        list.push(second_page + (i as u64) * PAGE);
    }
    (prp1, true, list)
}

// ------------------------------------------------------------------
// GPT (installer)
// ------------------------------------------------------------------

/// CRC-32 (IEEE 802.3, the one GPT uses), table generated at
/// compile time.
const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                0xEDB8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = crc32_table();

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        let idx = ((crc ^ b as u32) & 0xFF) as usize;
        crc = CRC32_TABLE[idx] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// EFI system partition type GUID, stored little-endian as GPT
/// does (C12A7328-F81F-11D2-BA4B-00A0C93EC93B).
pub const ESP_TYPE_GUID: [u8; 16] = [
    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
];

/// One GPT partition entry, decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GptPartition {
    pub type_guid: [u8; 16],
    pub unique_guid: [u8; 16],
    pub first_lba: u64,
    pub last_lba: u64,
    pub attributes: u64,
}

impl GptPartition {
    pub fn is_esp(&self) -> bool {
        self.type_guid == ESP_TYPE_GUID
    }
    pub fn sectors(&self) -> u64 {
        self.last_lba.saturating_sub(self.first_lba) + 1
    }
}

/// Parsed GPT header (the fields the installer needs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GptHeader {
    pub my_lba: u64,
    pub alternate_lba: u64,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    pub disk_guid: [u8; 16],
    pub entries_lba: u64,
    pub num_entries: u32,
    pub entry_size: u32,
}

fn rd_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}
fn rd_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}
fn wr_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}
fn wr_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// Parse and CRC-check a GPT header sector. None if the signature,
/// header size, or header CRC is wrong.
pub fn parse_gpt_header(sector: &[u8; 512]) -> Option<GptHeader> {
    if &sector[0..8] != b"EFI PART" {
        return None;
    }
    let header_size = rd_u32(sector, 12) as usize;
    if !(92..=512).contains(&header_size) {
        return None;
    }
    let stored_crc = rd_u32(sector, 16);
    let mut check = *sector;
    wr_u32(&mut check, 16, 0);
    if crc32(&check[..header_size]) != stored_crc {
        return None;
    }
    let mut disk_guid = [0u8; 16];
    disk_guid.copy_from_slice(&sector[56..72]);
    Some(GptHeader {
        my_lba: rd_u64(sector, 24),
        alternate_lba: rd_u64(sector, 32),
        first_usable_lba: rd_u64(sector, 40),
        last_usable_lba: rd_u64(sector, 48),
        disk_guid,
        entries_lba: rd_u64(sector, 72),
        num_entries: rd_u32(sector, 80),
        entry_size: rd_u32(sector, 84),
    })
}

/// Decode the non-empty partition entries from the entries array
/// (`num_entries * entry_size` bytes, entry_size >= 128).
pub fn parse_gpt_entries(entries: &[u8], num_entries: u32, entry_size: u32) -> Vec<GptPartition> {
    let mut out = Vec::new();
    if entry_size < 128 {
        return out;
    }
    for i in 0..num_entries as usize {
        let off = i * entry_size as usize;
        if off + 128 > entries.len() {
            break;
        }
        let e = &entries[off..off + 128];
        if e[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let mut type_guid = [0u8; 16];
        let mut unique_guid = [0u8; 16];
        type_guid.copy_from_slice(&e[0..16]);
        unique_guid.copy_from_slice(&e[16..32]);
        out.push(GptPartition {
            type_guid,
            unique_guid,
            first_lba: rd_u64(e, 32),
            last_lba: rd_u64(e, 40),
            attributes: rd_u64(e, 48),
        });
    }
    out
}

/// Build a complete GPT for a target disk of `total_sectors`
/// 512-byte sectors carrying `partitions` (first two entries are
/// used as given; names are written for the ESP and CP/M entries).
/// Returns the sectors to write: (lba, sector) pairs for the
/// protective MBR, primary header + entries, and backup entries +
/// header at the end of the disk. The caller copies partition
/// contents separately.
pub fn build_gpt(
    total_sectors: u64,
    disk_guid: [u8; 16],
    partitions: &[GptPartition],
    names: &[&str],
) -> Vec<(u64, [u8; 512])> {
    const NUM_ENTRIES: u32 = 128;
    const ENTRY_SIZE: u32 = 128;
    const ENTRIES_SECTORS: u64 = (NUM_ENTRIES as u64 * ENTRY_SIZE as u64) / 512; // 32
    let last_lba = total_sectors - 1;
    let backup_entries_lba = last_lba - ENTRIES_SECTORS;
    let last_usable = backup_entries_lba - 1;

    // Partition entries array.
    let mut entries = alloc::vec![0u8; (NUM_ENTRIES * ENTRY_SIZE) as usize];
    for (i, part) in partitions.iter().enumerate() {
        if i >= NUM_ENTRIES as usize {
            break;
        }
        let off = i * ENTRY_SIZE as usize;
        entries[off..off + 16].copy_from_slice(&part.type_guid);
        entries[off + 16..off + 32].copy_from_slice(&part.unique_guid);
        wr_u64(&mut entries, off + 32, part.first_lba);
        wr_u64(&mut entries, off + 40, part.last_lba);
        wr_u64(&mut entries, off + 48, part.attributes);
        if let Some(name) = names.get(i) {
            for (j, unit) in name.encode_utf16().take(36).enumerate() {
                let noff = off + 56 + j * 2;
                entries[noff..noff + 2].copy_from_slice(&unit.to_le_bytes());
            }
        }
    }
    let entries_crc = crc32(&entries);

    let make_header = |my_lba: u64, alternate_lba: u64, entries_lba: u64| -> [u8; 512] {
        let mut hdr = [0u8; 512];
        hdr[0..8].copy_from_slice(b"EFI PART");
        wr_u32(&mut hdr, 8, 0x0001_0000); // revision 1.0
        wr_u32(&mut hdr, 12, 92); // header size
        // 16..20 CRC filled below
        wr_u64(&mut hdr, 24, my_lba);
        wr_u64(&mut hdr, 32, alternate_lba);
        wr_u64(&mut hdr, 40, 34); // first usable
        wr_u64(&mut hdr, 48, last_usable);
        hdr[56..72].copy_from_slice(&disk_guid);
        wr_u64(&mut hdr, 72, entries_lba);
        wr_u32(&mut hdr, 80, NUM_ENTRIES);
        wr_u32(&mut hdr, 84, ENTRY_SIZE);
        wr_u32(&mut hdr, 88, entries_crc);
        let crc = crc32(&hdr[..92]);
        wr_u32(&mut hdr, 16, crc);
        hdr
    };

    let mut out: Vec<(u64, [u8; 512])> = Vec::new();
    // Protective MBR.
    let mut mbr = [0u8; 512];
    mbr[446 + 4] = 0xEE;
    wr_u32(&mut mbr, 446 + 8, 1); // starting LBA
    let pmbr_size = (total_sectors - 1).min(0xFFFF_FFFF) as u32;
    wr_u32(&mut mbr, 446 + 12, pmbr_size);
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    out.push((0, mbr));
    // Primary header + entries.
    out.push((1, make_header(1, last_lba, 2)));
    for i in 0..ENTRIES_SECTORS {
        let mut sector = [0u8; 512];
        let off = (i * 512) as usize;
        sector.copy_from_slice(&entries[off..off + 512]);
        out.push((2 + i, sector));
    }
    // Backup entries + header.
    for i in 0..ENTRIES_SECTORS {
        let mut sector = [0u8; 512];
        let off = (i * 512) as usize;
        sector.copy_from_slice(&entries[off..off + 512]);
        out.push((backup_entries_lba + i, sector));
    }
    out.push((last_lba, make_header(last_lba, 1, backup_entries_lba)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn fis_lba48_layout() {
        let fis = h2d_fis(ata_cmd::READ_DMA_EXT, 0x0000_1234_5678_9ABC, 128);
        assert_eq!(fis[0], 0x27);
        assert_eq!(fis[1], 0x80);
        assert_eq!(fis[2], 0x25);
        assert_eq!(&fis[4..7], &[0xBC, 0x9A, 0x78]);
        assert_eq!(fis[7], 0x40);
        assert_eq!(&fis[8..11], &[0x56, 0x34, 0x12]);
        assert_eq!(&fis[12..14], &[128, 0]);
    }

    #[test]
    fn command_header_and_prdt() {
        let hdr = command_header(5, true, 1, 0x1234_5000);
        let dw0 = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
        assert_eq!(dw0 & 0x1F, 5);
        assert_ne!(dw0 & (1 << 6), 0);
        assert_eq!(dw0 >> 16, 1);
        assert_eq!(u64::from_le_bytes(hdr[8..16].try_into().unwrap()), 0x1234_5000);
        let e = prdt_entry(0x8000_0000, 65536);
        assert_eq!(u64::from_le_bytes(e[0..8].try_into().unwrap()), 0x8000_0000);
        assert_eq!(u32::from_le_bytes(e[12..16].try_into().unwrap()), 65535);
    }

    fn ident_fixture() -> [u8; 512] {
        let mut d = [0u8; 512];
        let put_word = |d: &mut [u8; 512], w: usize, v: u16| {
            d[w * 2..w * 2 + 2].copy_from_slice(&v.to_le_bytes());
        };
        // Model "QEMU HARDDISK" byte-swapped per word.
        let model = b"QEMU HARDDISK       ";
        for (i, pair) in model.chunks(2).enumerate() {
            let word = ((pair[0] as u16) << 8) | pair[1] as u16;
            put_word(&mut d, 27 + i, word);
        }
        put_word(&mut d, 83, 1 << 10); // LBA48 supported
        // 1_000_000 sectors LBA48.
        put_word(&mut d, 100, 1_000_000u32 as u16);
        put_word(&mut d, 101, (1_000_000u32 >> 16) as u16);
        d
    }

    #[test]
    fn identify_parse_512() {
        let id = parse_identify(&ident_fixture());
        assert_eq!(id.model, "QEMU HARDDISK");
        assert_eq!(id.logical_sectors, 1_000_000);
        assert_eq!(id.logical_sector_bytes, 512);
        assert!(id.lba48);
    }

    #[test]
    fn identify_parse_4k_logical() {
        let mut d = ident_fixture();
        // Word 106: valid + long logical sector; words 117-118: 4096/2.
        d[106 * 2..106 * 2 + 2].copy_from_slice(&(0x4000u16 | (1 << 12)).to_le_bytes());
        d[117 * 2..117 * 2 + 2].copy_from_slice(&2048u16.to_le_bytes());
        let id = parse_identify(&d);
        assert_eq!(id.logical_sector_bytes, 4096);
    }

    #[test]
    fn nvme_rw_command_layout() {
        let cmd = nvme_rw_command(true, 7, 1, 0x1_0000_0002, 128, 0x8000, 0x9000);
        assert_eq!(cmd[0], nvme_io::WRITE);
        assert_eq!(u16::from_le_bytes(cmd[2..4].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(cmd[4..8].try_into().unwrap()), 1);
        assert_eq!(u64::from_le_bytes(cmd[24..32].try_into().unwrap()), 0x8000);
        assert_eq!(u32::from_le_bytes(cmd[40..44].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(cmd[44..48].try_into().unwrap()), 1);
        let cdw12 = u32::from_le_bytes(cmd[48..52].try_into().unwrap());
        assert_eq!(cdw12 & 0xFFFF, 127);
        assert_ne!(cdw12 & (1 << 30), 0); // FUA
        let rd = nvme_rw_command(false, 8, 1, 0, 1, 0x8000, 0);
        assert_eq!(rd[0], nvme_io::READ);
        assert_eq!(u32::from_le_bytes(rd[48..52].try_into().unwrap()), 0);
    }

    #[test]
    fn nvme_cqe_status_decode() {
        // DW3: CID low 16, phase bit 16, SC bits 24-17, SCT 27-25.
        assert_eq!(nvme_cqe_status((1 << 16) | 7), (true, 0));
        assert_eq!(nvme_cqe_status(7), (false, 0));
        // SC=0x02 (invalid field), SCT=0, phase 1, CID 7.
        assert_eq!(nvme_cqe_status((2 << 17) | (1 << 16) | 7), (true, 2));
        // SCT=2, SC=0x80: status = 0x280.
        assert_eq!(
            nvme_cqe_status((2 << 25) | (0x80 << 17) | (1 << 16)),
            (true, 0x280)
        );
    }

    #[test]
    fn nvme_identify_parse() {
        let mut c = [0u8; 4096];
        c[4..9].copy_from_slice(b"SN123");
        c[24..36].copy_from_slice(b"QEMU NVMe   ");
        c[77] = 5; // MDTS
        c[516..520].copy_from_slice(&1u32.to_le_bytes());
        let idc = parse_identify_controller(&c);
        assert_eq!(idc.serial, "SN123");
        assert_eq!(idc.model, "QEMU NVMe");
        assert_eq!(idc.mdts, 5);
        assert_eq!(idc.num_namespaces, 1);

        let mut n = [0u8; 4096];
        n[0..8].copy_from_slice(&2_000_000u64.to_le_bytes());
        n[25] = 0; // NLBAF
        n[26] = 0; // FLBAS -> format 0
        n[128 + 2] = 9; // LBADS 512
        let idn = parse_identify_namespace(&n).unwrap();
        assert_eq!(idn.nsze, 2_000_000);
        assert_eq!(idn.lba_bytes, 512);
        n[128 + 2] = 12; // 4096
        assert_eq!(parse_identify_namespace(&n).unwrap().lba_bytes, 4096);
        n[0..8].copy_from_slice(&0u64.to_le_bytes());
        assert!(parse_identify_namespace(&n).is_none());
    }

    #[test]
    fn prp_entry_cases() {
        // One page, aligned.
        let (p1, is_list, list) = prp_entries(0x10_0000, 4096);
        assert_eq!(p1, 0x10_0000);
        assert!(!is_list && list.is_empty());
        // Two pages: PRP2 is the second page address.
        let (_, is_list, list) = prp_entries(0x10_0000, 8192);
        assert!(!is_list);
        assert_eq!(list, vec![0x10_1000]);
        // 64 KiB: PRP list with 15 entries.
        let (_, is_list, list) = prp_entries(0x10_0000, 65536);
        assert!(is_list);
        assert_eq!(list.len(), 15);
        assert_eq!(list[0], 0x10_1000);
        assert_eq!(list[14], 0x10_F000);
        // Unaligned start spanning into a second page.
        let (_, is_list, list) = prp_entries(0x10_0800, 4096);
        assert!(!is_list);
        assert_eq!(list, vec![0x10_1000]);
    }

    #[test]
    fn crc32_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn gpt_build_and_parse_roundtrip() {
        let total = 1_000_000u64; // ~512 MB disk
        let esp = GptPartition {
            type_guid: ESP_TYPE_GUID,
            unique_guid: [1; 16],
            first_lba: 34,
            last_lba: 34 + 30_000 - 1,
            attributes: 0,
        };
        let cpm = GptPartition {
            type_guid: [2; 16],
            unique_guid: [3; 16],
            first_lba: 262_144,
            last_lba: 262_144 + 16_384 - 1,
            attributes: 0,
        };
        let sectors = build_gpt(total, [9; 16], &[esp, cpm], &["EFI System", "CPM64FS"]);
        let get = |lba: u64| sectors.iter().find(|(l, _)| *l == lba).unwrap().1;
        // Protective MBR.
        let mbr = get(0);
        assert_eq!(mbr[446 + 4], 0xEE);
        assert_eq!(&mbr[510..512], &[0x55, 0xAA]);
        // Primary header parses, CRC ok, points at backup.
        let hdr = parse_gpt_header(&get(1)).unwrap();
        assert_eq!(hdr.my_lba, 1);
        assert_eq!(hdr.alternate_lba, total - 1);
        assert_eq!(hdr.last_usable_lba, total - 34);
        assert_eq!(hdr.disk_guid, [9; 16]);
        // Backup header at last LBA.
        let bhdr = parse_gpt_header(&get(total - 1)).unwrap();
        assert_eq!(bhdr.my_lba, total - 1);
        assert_eq!(bhdr.alternate_lba, 1);
        assert_eq!(bhdr.entries_lba, total - 33);
        // Entries decode back.
        let mut entries = Vec::new();
        for i in 0..32 {
            entries.extend_from_slice(&get(2 + i));
        }
        let parts = parse_gpt_entries(&entries, 128, 128);
        assert_eq!(parts.len(), 2);
        assert!(parts[0].is_esp());
        assert_eq!(parts[0].sectors(), 30_000);
        assert_eq!(parts[1].first_lba, 262_144);
        // Entries CRC in header matches.
        assert_eq!(rd_u32(&get(1), 88), crc32(&entries));
        // Corrupt header fails CRC.
        let mut bad = get(1);
        bad[40] ^= 0xFF;
        assert!(parse_gpt_header(&bad).is_none());
    }
}

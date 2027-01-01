//! FAT12/16/32 filesystem for IMPORT/EXPORT: read files from, and
//! write files to, a USB stick formatted by Linux, Windows, or a
//! Mac. Pure logic over a 512-byte-sector device trait, so it is
//! host-testable against generated images.
//!
//! Supported: MBR and GPT partition tables, a bare FAT volume at
//! sector 0 (superfloppy), FAT12/16/32, long filenames (LFN) on
//! read, subdirectories on read, 8.3 names on write (the CPM64
//! side is 8.3 anyway), streaming read and write (no whole-file
//! buffers). exFAT is recognised and refused with a friendly
//! message: reformat the stick as FAT32 (Windows/Linux/Mac all
//! offer it) or use a smaller stick.
//!
//! In tribute to Gary Kildall (1942-1994), creator of CP/M.
//! By Brett Bensley and Mark Bensley.

use alloc::string::String;
use alloc::vec::Vec;

/// A block device addressed in 512-byte sectors.
pub trait SectorDevice {
    fn sector_count(&self) -> u64;
    /// Logical block size of the device (512, or 4096 on 4Kn
    /// sticks). Partition-table LBAs are in these units; the
    /// SectorDevice itself is always addressed in 512s.
    fn logical_block_size(&self) -> u32 {
        512
    }
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), FatError>;
    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), FatError>;
    fn flush(&mut self) -> Result<(), FatError> {
        Ok(())
    }
}

/// Friendly errors: every variant explains itself in plain words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FatError {
    /// Device read/write failed.
    Io,
    /// No FAT partition found on the device.
    NoFatPartition,
    /// The stick is exFAT, which IMPORT/EXPORT does not read yet.
    ExFat,
    /// A partition exists but its FAT boot sector is not usable.
    BadBootSector(String),
    /// File or directory not found.
    NotFound(String),
    /// The FAT chain is damaged (loop, bad cluster, truncation).
    Corrupt(String),
    /// No room: disk full or root directory full.
    Full(String),
    /// Name cannot be used.
    BadName(String),
}

impl FatError {
    pub fn message(&self) -> String {
        match self {
            FatError::Io => "the USB stick reported a read/write error".into(),
            FatError::NoFatPartition => {
                "no FAT partition found on that stick (is it formatted FAT12/16/32?)".into()
            }
            FatError::ExFat => {
                "that stick is exFAT, which IMPORT/EXPORT cannot read yet; \
                 reformat it as FAT32 on the other computer and try again"
                    .into()
            }
            FatError::BadBootSector(m) => alloc::format!("unusable FAT boot sector: {m}"),
            FatError::NotFound(m) => alloc::format!("not found on the stick: {m}"),
            FatError::Corrupt(m) => alloc::format!("the stick's FAT filesystem looks damaged: {m}"),
            FatError::Full(m) => alloc::format!("no room on the stick: {m}"),
            FatError::BadName(m) => alloc::format!("bad file name: {m}"),
        }
    }
}

fn u16le(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}
fn u32le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}
fn u64le(b: &[u8], off: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(v)
}

/// FAT variant, decided by cluster count as the spec requires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FatKind {
    Fat12,
    Fat16,
    Fat32,
}

impl FatKind {
    pub fn label(self) -> &'static str {
        match self {
            FatKind::Fat12 => "FAT12",
            FatKind::Fat16 => "FAT16",
            FatKind::Fat32 => "FAT32",
        }
    }
    fn eoc(self) -> u32 {
        match self {
            FatKind::Fat12 => 0x0FFF,
            FatKind::Fat16 => 0xFFFF,
            FatKind::Fat32 => 0x0FFF_FFFF,
        }
    }
    fn is_eoc(self, v: u32) -> bool {
        match self {
            FatKind::Fat12 => v >= 0x0FF8,
            FatKind::Fat16 => v >= 0xFFF8,
            FatKind::Fat32 => v >= 0x0FFF_FFF8,
        }
    }
    fn is_bad(self, v: u32) -> bool {
        match self {
            FatKind::Fat12 => v == 0x0FF7,
            FatKind::Fat16 => v == 0xFFF7,
            FatKind::Fat32 => v == 0x0FFF_FFF7,
        }
    }
}

/// One directory entry as IMPORT sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FatEntry {
    /// Long filename if present, else the 8.3 name.
    pub name: String,
    /// The raw 8.3 short name, "NAME.EXT" form.
    pub short_name: String,
    pub is_dir: bool,
    pub size: u32,
    pub first_cluster: u32,
}

/// A mounted FAT volume on a sector device.
pub struct FatVolume<D: SectorDevice> {
    dev: D,
    /// First sector of the partition (0 for superfloppy).
    part_start: u64,
    /// Sectors in the partition.
    part_sectors: u64,
    kind: FatKind,
    sectors_per_cluster: u32,
    fat_start: u64, // relative to part_start
    fat_sectors: u32,
    num_fats: u32,
    root_start: u64, // FAT12/16 fixed root dir, relative
    root_sectors: u32,
    data_start: u64, // relative
    root_cluster: u32, // FAT32
    cluster_count: u32,
    /// Volume label from the boot sector, if any.
    pub label: String,
    /// Human description of where the volume was found.
    pub found_via: String,
    /// One cached FAT sector (absolute LBA, contents, dirty).
    fat_cache: Option<(u64, [u8; 512])>,
}

struct Bpb {
    sectors_per_cluster: u32,
    reserved: u32,
    num_fats: u32,
    root_entries: u32,
    total_sectors: u64,
    fat_sectors: u32,
    root_cluster: u32,
    label: String,
}

/// Parse a FAT BPB from a boot sector. None if it is not a usable
/// FAT boot sector; Some(Err) style detail is folded into the
/// caller's message, so this returns Result for the friendly text.
fn parse_bpb(sec: &[u8; 512], fallback_total512: u64) -> Result<Bpb, FatError> {
    if sec[510] != 0x55 || sec[511] != 0xAA {
        return Err(FatError::BadBootSector("missing 55AA signature".into()));
    }
    if &sec[3..11] == b"EXFAT   " {
        return Err(FatError::ExFat);
    }
    let bytes_per_sector = u16le(sec, 11) as u32;
    if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096) {
        return Err(FatError::BadBootSector(alloc::format!(
            "{bytes_per_sector}-byte sectors are not supported"
        )));
    }
    // Normalise everything to 512-byte units (4Kn volumes carry
    // BPB fields in 4096-byte logical sectors).
    let scale = (bytes_per_sector / 512) as u64;
    let spc_raw = sec[13] as u32;
    if spc_raw == 0 || !spc_raw.is_power_of_two() || spc_raw > 128 {
        return Err(FatError::BadBootSector("bad sectors-per-cluster".into()));
    }
    let sectors_per_cluster = spc_raw * scale as u32;
    let reserved = u16le(sec, 14) as u32 * scale as u32;
    let num_fats = sec[16] as u32;
    let root_entries = u16le(sec, 17) as u32;
    let total16 = u16le(sec, 19) as u64;
    let fat16 = u16le(sec, 22) as u32;
    let total32 = u32le(sec, 32) as u64;
    let fat32 = u32le(sec, 36);
    if reserved == 0 || num_fats == 0 || num_fats > 4 {
        return Err(FatError::BadBootSector("bad reserved/FAT count".into()));
    }
    let total_raw = if total16 != 0 { total16 } else { total32 };
    // Some formatters leave total=0; the partition size is then
    // the truth.
    let total_sectors = if total_raw != 0 {
        total_raw * scale
    } else {
        fallback_total512
    };
    let fat_sectors = (if fat16 != 0 { fat16 } else { fat32 }) * scale as u32;
    if total_sectors == 0 || fat_sectors == 0 {
        return Err(FatError::BadBootSector("zero size in boot sector".into()));
    }
    // Jump instruction, or a recognisable FAT type string: a few
    // formatters omit the jump, and rejecting them helps nobody.
    let has_jump = sec[0] == 0xEB || sec[0] == 0xE9;
    let has_fat_string = &sec[54..57] == b"FAT" || &sec[82..85] == b"FAT";
    if !has_jump && !has_fat_string {
        return Err(FatError::BadBootSector("no jump instruction".into()));
    }
    let root_cluster = if fat16 == 0 { u32le(sec, 44) } else { 0 };
    let label_off = if fat16 == 0 { 71 } else { 43 };
    let label = String::from_utf8_lossy(&sec[label_off..label_off + 11])
        .trim()
        .into();
    Ok(Bpb {
        sectors_per_cluster,
        reserved,
        num_fats,
        root_entries,
        total_sectors,
        fat_sectors,
        root_cluster,
        label,
    })
}

/// Strong evidence sector 0 is itself a FAT boot sector (a
/// superfloppy / whole-device format), not an MBR: valid BPB,
/// FAT type string, and a volume size covering the device.
/// mkfs.vfat whole-device images have boot-code bytes where an
/// MBR partition table would sit, which used to send us chasing
/// garbage partitions.
fn strong_superfloppy(sec: &[u8; 512], device_sectors: u64) -> Option<Bpb> {
    let bpb = parse_bpb(sec, device_sectors).ok()?;
    let has_fat_string = &sec[54..57] == b"FAT" || &sec[82..85] == b"FAT";
    if has_fat_string && bpb.total_sectors > device_sectors / 2 {
        Some(bpb)
    } else {
        None
    }
}

struct Candidate {
    start: u64,   // 512-byte units
    count: u64,   // 512-byte units
    desc: String,
    prefer: bool, // FAT-typed
}

/// Read `buf.len()` bytes at a byte offset via 512 sectors.
fn read_bytes<D: SectorDevice>(dev: &mut D, byte_off: u64, buf: &mut [u8]) -> Result<(), FatError> {
    let mut done = 0usize;
    while done < buf.len() {
        let pos = byte_off + done as u64;
        let mut sec = [0u8; 512];
        dev.read_sector(pos / 512, &mut sec)?;
        let at = (pos % 512) as usize;
        let n = (512 - at).min(buf.len() - done);
        buf[done..done + n].copy_from_slice(&sec[at..at + n]);
        done += n;
    }
    Ok(())
}

/// Collect partition candidates from GPT, MBR, and extended
/// (EBR logical) partitions, merged: hybrid disks carry both a
/// protective/hybrid MBR and a GPT, and either may hold the FAT
/// volume. LBAs are scaled from logical-block to 512 units.
fn collect_candidates<D: SectorDevice>(
    dev: &mut D,
    sec0: &[u8; 512],
    total: u64,
) -> Vec<Candidate> {
    let scale = (dev.logical_block_size().max(512) / 512) as u64;
    let mut candidates: Vec<Candidate> = Vec::new();
    let push = |candidates: &mut Vec<Candidate>, start: u64, count: u64, desc: String, prefer: bool| {
        if start != 0 && count != 0 && !candidates.iter().any(|c| c.start == start) {
            candidates.push(Candidate { start, count, desc, prefer });
        }
    };
    // GPT (header at LBA 1 in logical blocks).
    let mut hdr = [0u8; 512];
    if total > scale && dev.read_sector(scale, &mut hdr).is_ok() && &hdr[0..8] == b"EFI PART" {
        let entries_lba = u64le(&hdr, 72);
        let num_entries = u32le(&hdr, 80).min(1024);
        let entry_size = u32le(&hdr, 84);
        if (128..=4096).contains(&entry_size) {
            for idx in 0..num_entries {
                let mut e = alloc::vec![0u8; entry_size as usize];
                let byte_off = entries_lba * scale * 512 + idx as u64 * entry_size as u64;
                if read_bytes(dev, byte_off, &mut e).is_err() {
                    break;
                }
                let first = u64le(&e, 32);
                let last = u64le(&e, 40);
                if first != 0 && last >= first {
                    let is_fat_guid = guid_eq(&e[0..16], &GUID_BASIC_DATA)
                        || guid_eq(&e[0..16], &GUID_ESP);
                    push(
                        &mut candidates,
                        first * scale,
                        (last - first + 1) * scale,
                        alloc::format!("GPT partition {}", idx + 1),
                        is_fat_guid,
                    );
                }
            }
        }
    }
    // MBR primary partitions (+ extended chains).
    for i in 0..4 {
        let e = &sec0[446 + i * 16..446 + (i + 1) * 16];
        let ptype = e[4];
        let first = u32le(e, 8) as u64 * scale;
        let count = u32le(e, 12) as u64 * scale;
        if ptype == 0 || ptype == 0xEE {
            continue;
        }
        if matches!(ptype, 0x05 | 0x0F | 0x85) {
            // Extended: walk the EBR chain for logical partitions.
            let ext_start = first;
            let mut ebr = ext_start;
            for _ in 0..32 {
                let mut sec = [0u8; 512];
                if dev.read_sector(ebr, &mut sec).is_err() {
                    break;
                }
                let mut next_ebr: Option<u64> = None;
                for j in 0..4 {
                    let le = &sec[446 + j * 16..446 + (j + 1) * 16];
                    let lt = le[4];
                    let lf = u32le(le, 8) as u64 * scale;
                    let lc = u32le(le, 12) as u64 * scale;
                    if lt == 0 || lf == 0 || lc == 0 {
                        continue;
                    }
                    if matches!(lt, 0x05 | 0x0F | 0x85) {
                        next_ebr = Some(ext_start + lf);
                    } else {
                        push(
                            &mut candidates,
                            ebr + lf,
                            lc,
                            alloc::format!("logical partition (type {:02X})", lt),
                            is_fat_partition_type(lt),
                        );
                    }
                }
                match next_ebr {
                    Some(n) if n != ebr && n < total => ebr = n,
                    _ => break,
                }
            }
            continue;
        }
        push(
            &mut candidates,
            first,
            count,
            alloc::format!("MBR partition {} (type {:02X})", i + 1, ptype),
            is_fat_partition_type(ptype),
        );
    }
    candidates
}

/// Human diagnostic lines for IMPORT /DIAG: what is actually on
/// the device, so a photo separates "stick never enumerated"
/// from "partition layout we mishandle".
pub fn diagnose<D: SectorDevice>(dev: &mut D) -> Vec<String> {
    let mut lines = Vec::new();
    let total = dev.sector_count();
    lines.push(alloc::format!(
        "capacity {} MiB, logical block {} bytes",
        total / 2048,
        dev.logical_block_size()
    ));
    let mut sec0 = [0u8; 512];
    if let Err(e) = dev.read_sector(0, &mut sec0) {
        lines.push(alloc::format!("sector 0 read failed: {}", e.message()));
        return lines;
    }
    lines.push(alloc::format!(
        "sector 0: sig {:02X}{:02X}, OEM \"{}\", jump {:02X}",
        sec0[510],
        sec0[511],
        String::from_utf8_lossy(&sec0[3..11]).trim(),
        sec0[0]
    ));
    match parse_bpb(&sec0, total) {
        Ok(b) => lines.push(alloc::format!(
            "sector 0 BPB: cluster {}x512, reserved {}, FATs {}, total {} sectors, label \"{}\"{}",
            b.sectors_per_cluster,
            b.reserved,
            b.num_fats,
            b.total_sectors,
            b.label,
            if strong_superfloppy(&sec0, total).is_some() {
                " (whole-stick FAT volume)"
            } else {
                ""
            }
        )),
        Err(e) => lines.push(alloc::format!("sector 0 BPB: {}", e.message())),
    }
    for i in 0..4 {
        let e = &sec0[446 + i * 16..446 + (i + 1) * 16];
        if e[4] != 0 {
            lines.push(alloc::format!(
                "MBR entry {}: type {:02X}, first LBA {}, {} sectors",
                i + 1,
                e[4],
                u32le(e, 8),
                u32le(e, 12)
            ));
        }
    }
    let scale = (dev.logical_block_size().max(512) / 512) as u64;
    let mut hdr = [0u8; 512];
    if total > scale && dev.read_sector(scale, &mut hdr).is_ok() && &hdr[0..8] == b"EFI PART" {
        lines.push(alloc::format!(
            "GPT header present: {} entries of {} bytes at LBA {}",
            u32le(&hdr, 80),
            u32le(&hdr, 84),
            u64le(&hdr, 72)
        ));
    }
    for c in collect_candidates(dev, &sec0, total) {
        let mut sec = [0u8; 512];
        let verdict = if c.start >= total {
            "past end of device".into()
        } else if dev.read_sector(c.start, &mut sec).is_err() {
            "boot sector read failed".into()
        } else {
            match parse_bpb(&sec, c.count) {
                Ok(b) => alloc::format!(
                    "FAT volume, label \"{}\", cluster {}x512, total {} sectors",
                    b.label, b.sectors_per_cluster, b.total_sectors
                ),
                Err(e) => e.message(),
            }
        };
        lines.push(alloc::format!(
            "{} at sector {} ({} sectors): {}",
            c.desc, c.start, c.count, verdict
        ));
    }
    lines
}

fn is_fat_partition_type(t: u8) -> bool {
    matches!(t, 0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E | 0x1B | 0x1C | 0x1E | 0xEF)
}

/// GUIDs we recognise in a GPT (little-endian on disk).
fn guid_eq(a: &[u8], b: &[u8; 16]) -> bool {
    a.len() >= 16 && &a[..16] == b
}
/// Microsoft basic data partition.
const GUID_BASIC_DATA: [u8; 16] = [
    0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
];
/// EFI system partition (FAT by definition).
const GUID_ESP: [u8; 16] = [
    0x28, 0x73, 0x2A, 0x1C, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B,
];

impl<D: SectorDevice> FatVolume<D> {
    /// Find and mount the first FAT volume on the device: a bare
    /// volume at sector 0, else the first FAT partition in an MBR
    /// or GPT. exFAT volumes produce [`FatError::ExFat`].
    pub fn open(mut dev: D) -> Result<Self, FatError> {
        let total = dev.sector_count();
        if total == 0 {
            return Err(FatError::Io);
        }
        let mut sec0 = [0u8; 512];
        dev.read_sector(0, &mut sec0)?;

        // Whole-device FAT volume (mkfs.vfat superfloppy)?
        if let Some(bpb) = strong_superfloppy(&sec0, total) {
            return Self::mount(dev, 0, total, bpb, "whole stick (no partition table)".into());
        }

        let mut candidates = collect_candidates(&mut dev, &sec0, total);
        if candidates.is_empty() {
            match parse_bpb(&sec0, total) {
                Ok(bpb) => return Self::mount(dev, 0, total, bpb, "whole stick".into()),
                Err(FatError::ExFat) => return Err(FatError::ExFat),
                Err(_) => return Err(FatError::NoFatPartition),
            }
        }
        // FAT-typed partitions first, then the rest; exFAT anywhere
        // with no FAT alternative is reported as exFAT, and a
        // partition boot-sector read failure is reported as the
        // I/O error it is, not as "no FAT partition".
        candidates.sort_by_key(|c| !c.prefer);
        let mut saw_exfat = false;
        let mut saw_read_error = false;
        let mut first_err: Option<FatError> = None;
        for c in candidates {
            if c.start >= total {
                continue;
            }
            let mut sec = [0u8; 512];
            if dev.read_sector(c.start, &mut sec).is_err() {
                saw_read_error = true;
                continue;
            }
            match parse_bpb(&sec, c.count) {
                Ok(bpb) => {
                    let sectors = c.count.min(total - c.start);
                    return Self::mount(dev, c.start, sectors, bpb, c.desc);
                }
                Err(FatError::ExFat) => saw_exfat = true,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if saw_exfat {
            Err(FatError::ExFat)
        } else if saw_read_error && first_err.is_none() {
            Err(FatError::Io)
        } else {
            Err(first_err.unwrap_or(FatError::NoFatPartition))
        }
    }

    fn mount(dev: D, part_start: u64, part_sectors: u64, bpb: Bpb, found_via: String) -> Result<Self, FatError> {
        let fat_start = bpb.reserved as u64;
        let root_sectors = ((bpb.root_entries * 32) + 511) / 512;
        let root_start = fat_start + (bpb.num_fats as u64) * (bpb.fat_sectors as u64);
        let data_start = root_start + root_sectors as u64;
        if data_start >= bpb.total_sectors {
            return Err(FatError::BadBootSector("data area past end of volume".into()));
        }
        let data_sectors = bpb.total_sectors - data_start;
        let cluster_count = (data_sectors / bpb.sectors_per_cluster as u64) as u32;
        let kind = if cluster_count < 4085 {
            FatKind::Fat12
        } else if cluster_count < 65525 {
            FatKind::Fat16
        } else {
            FatKind::Fat32
        };
        if kind == FatKind::Fat32 && bpb.root_cluster < 2 {
            return Err(FatError::BadBootSector("FAT32 root cluster missing".into()));
        }
        Ok(FatVolume {
            dev,
            part_start,
            part_sectors: part_sectors.min(bpb.total_sectors),
            kind,
            sectors_per_cluster: bpb.sectors_per_cluster,
            fat_start,
            fat_sectors: bpb.fat_sectors,
            num_fats: bpb.num_fats,
            root_start,
            root_sectors,
            data_start,
            root_cluster: bpb.root_cluster,
            cluster_count,
            label: bpb.label,
            found_via,
            fat_cache: None,
        })
    }

    pub fn kind(&self) -> FatKind {
        self.kind
    }
    pub fn volume_sectors(&self) -> u64 {
        self.part_sectors
    }
    pub fn cluster_bytes(&self) -> u32 {
        self.sectors_per_cluster * 512
    }

    fn cluster_lba(&self, cluster: u32) -> u64 {
        self.part_start
            + self.data_start
            + ((cluster - 2) as u64) * (self.sectors_per_cluster as u64)
    }

    fn valid_cluster(&self, c: u32) -> bool {
        c >= 2 && c < self.cluster_count + 2
    }

    /// Read one FAT sector through the cache (absolute LBA in the
    /// first FAT).
    fn fat_sector(&mut self, index: u64) -> Result<&[u8; 512], FatError> {
        let lba = self.part_start + self.fat_start + index;
        if self.fat_cache.as_ref().map(|(l, _)| *l) != Some(lba) {
            let mut buf = [0u8; 512];
            self.dev.read_sector(lba, &mut buf)?;
            self.fat_cache = Some((lba, buf));
        }
        Ok(&self.fat_cache.as_ref().unwrap().1)
    }

    /// FAT entry for a cluster.
    pub fn fat_entry(&mut self, cluster: u32) -> Result<u32, FatError> {
        match self.kind {
            FatKind::Fat12 => {
                let off = cluster as u64 + (cluster as u64) / 2;
                let sec = self.fat_sector(off / 512)?.clone();
                let lo = sec[(off % 512) as usize] as u32;
                let hi = if off % 512 == 511 {
                    self.fat_sector(off / 512 + 1)?[0] as u32
                } else {
                    sec[(off % 512) as usize + 1] as u32
                };
                let v = lo | (hi << 8);
                Ok(if cluster & 1 == 0 { v & 0x0FFF } else { v >> 4 })
            }
            FatKind::Fat16 => {
                let off = cluster as u64 * 2;
                let sec = self.fat_sector(off / 512)?;
                Ok(u16le(sec, (off % 512) as usize) as u32)
            }
            FatKind::Fat32 => {
                let off = cluster as u64 * 4;
                let sec = self.fat_sector(off / 512)?;
                Ok(u32le(sec, (off % 512) as usize) & 0x0FFF_FFFF)
            }
        }
    }

    /// Set a FAT entry in every FAT copy.
    fn set_fat_entry(&mut self, cluster: u32, value: u32) -> Result<(), FatError> {
        for fat in 0..self.num_fats as u64 {
            let base = self.part_start + self.fat_start + fat * (self.fat_sectors as u64);
            match self.kind {
                FatKind::Fat12 => {
                    let off = cluster as u64 + (cluster as u64) / 2;
                    // Read-modify-write up to two sectors.
                    let mut bytes = [0u8; 2];
                    for (i, b) in bytes.iter_mut().enumerate() {
                        let o = off + i as u64;
                        let mut sec = [0u8; 512];
                        self.dev.read_sector(base + o / 512, &mut sec)?;
                        *b = sec[(o % 512) as usize];
                    }
                    let cur = (bytes[0] as u32) | ((bytes[1] as u32) << 8);
                    let new = if cluster & 1 == 0 {
                        (cur & 0xF000) | (value & 0x0FFF)
                    } else {
                        (cur & 0x000F) | ((value & 0x0FFF) << 4)
                    };
                    bytes = [(new & 0xFF) as u8, (new >> 8) as u8];
                    for (i, b) in bytes.iter().enumerate() {
                        let o = off + i as u64;
                        let mut sec = [0u8; 512];
                        self.dev.read_sector(base + o / 512, &mut sec)?;
                        sec[(o % 512) as usize] = *b;
                        self.dev.write_sector(base + o / 512, &sec)?;
                    }
                }
                FatKind::Fat16 => {
                    let off = cluster as u64 * 2;
                    let mut sec = [0u8; 512];
                    self.dev.read_sector(base + off / 512, &mut sec)?;
                    sec[(off % 512) as usize..(off % 512) as usize + 2]
                        .copy_from_slice(&(value as u16).to_le_bytes());
                    self.dev.write_sector(base + off / 512, &sec)?;
                }
                FatKind::Fat32 => {
                    let off = cluster as u64 * 4;
                    let mut sec = [0u8; 512];
                    self.dev.read_sector(base + off / 512, &mut sec)?;
                    let at = (off % 512) as usize;
                    let cur = u32le(&sec, at);
                    let new = (cur & 0xF000_0000) | (value & 0x0FFF_FFFF);
                    sec[at..at + 4].copy_from_slice(&new.to_le_bytes());
                    self.dev.write_sector(base + off / 512, &sec)?;
                }
            }
        }
        self.fat_cache = None;
        Ok(())
    }

    /// Follow a cluster chain, with loop/damage protection.
    fn chain(&mut self, first: u32) -> Result<Vec<u32>, FatError> {
        let mut out = Vec::new();
        let mut c = first;
        while self.valid_cluster(c) {
            out.push(c);
            // A chain can hold each valid cluster at most once,
            // so longer than cluster_count means it loops (or
            // revisits a cluster): stop instead of following a
            // damaged FAT forever.
            if out.len() > self.cluster_count as usize {
                return Err(FatError::Corrupt("cluster chain loops".into()));
            }
            let next = self.fat_entry(c)?;
            if self.kind.is_eoc(next) {
                return Ok(out);
            }
            if next == 0 || self.kind.is_bad(next) {
                return Err(FatError::Corrupt(alloc::format!(
                    "chain ends early at cluster {c}"
                )));
            }
            c = next;
        }
        if first == 0 {
            Ok(out)
        } else {
            Err(FatError::Corrupt(alloc::format!("bad first cluster {first}")))
        }
    }

    /// Sectors holding a directory: the fixed root region
    /// (FAT12/16) or a cluster chain (FAT32 root, subdirectories).
    fn dir_sectors(&mut self, first_cluster: Option<u32>) -> Result<Vec<u64>, FatError> {
        match first_cluster {
            None => Ok((0..self.root_sectors as u64)
                .map(|i| self.part_start + self.root_start + i)
                .collect()),
            Some(c) => {
                let mut out = Vec::new();
                for cluster in self.chain(c)? {
                    let base = self.cluster_lba(cluster);
                    for i in 0..self.sectors_per_cluster as u64 {
                        out.push(base + i);
                    }
                }
                Ok(out)
            }
        }
    }

    fn root_first_cluster(&self) -> Option<u32> {
        if self.kind == FatKind::Fat32 {
            Some(self.root_cluster)
        } else {
            None
        }
    }

    /// List one directory (root when `path` is empty, else a
    /// slash-separated subdirectory path). Volume labels and
    /// deleted entries are skipped; "." and ".." are skipped.
    pub fn list_dir(&mut self, path: &str) -> Result<Vec<FatEntry>, FatError> {
        let mut cluster = self.root_first_cluster();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let entries = self.list_sectors(cluster)?;
            let found = entries
                .iter()
                .find(|e| e.is_dir && name_eq(&e.name, part) || e.is_dir && name_eq(&e.short_name, part));
            match found {
                Some(e) => cluster = Some(e.first_cluster),
                None => return Err(FatError::NotFound(alloc::format!("directory {part}"))),
            }
        }
        self.list_sectors(cluster)
    }

    fn list_sectors(&mut self, first_cluster: Option<u32>) -> Result<Vec<FatEntry>, FatError> {
        let sectors = self.dir_sectors(first_cluster)?;
        let mut out = Vec::new();
        let mut lfn_parts: Vec<(u8, String)> = Vec::new();
        let mut lfn_checksum: u8 = 0;
        for lba in sectors {
            let mut sec = [0u8; 512];
            self.dev.read_sector(lba, &mut sec)?;
            for i in 0..16 {
                let e = &sec[i * 32..(i + 1) * 32];
                if e[0] == 0x00 {
                    return Ok(out);
                }
                if e[0] == 0xE5 {
                    lfn_parts.clear();
                    continue;
                }
                let attr = e[11];
                if attr == 0x0F {
                    // Long filename entry.
                    let seq = e[0] & 0x1F;
                    if e[0] & 0x40 != 0 {
                        lfn_parts.clear();
                        lfn_checksum = e[13];
                    }
                    if e[13] == lfn_checksum && seq >= 1 && seq <= 20 {
                        let mut s = String::new();
                        for (off, len) in [(1usize, 10usize), (14, 12), (28, 4)] {
                            for j in (0..len).step_by(2) {
                                let ch = u16le(e, off + j);
                                if ch == 0 || ch == 0xFFFF {
                                    break;
                                }
                                if let Some(c) = char::from_u32(ch as u32) {
                                    s.push(c);
                                }
                            }
                        }
                        lfn_parts.push((seq, s));
                    }
                    continue;
                }
                if attr & 0x08 != 0 {
                    // Volume label.
                    lfn_parts.clear();
                    continue;
                }
                let short = short_name_string(&e[0..11]);
                if short == "." || short == ".." {
                    lfn_parts.clear();
                    continue;
                }
                let name = if !lfn_parts.is_empty()
                    && lfn_checksum == short_checksum(&e[0..11])
                {
                    lfn_parts.sort_by_key(|(seq, _)| *seq);
                    let joined: String = lfn_parts.iter().map(|(_, s)| s.as_str()).collect();
                    if joined.is_empty() { short.clone() } else { joined }
                } else {
                    short.clone()
                };
                lfn_parts.clear();
                let first_cluster =
                    ((u16le(e, 20) as u32) << 16) | (u16le(e, 26) as u32);
                out.push(FatEntry {
                    name,
                    short_name: short,
                    is_dir: attr & 0x10 != 0,
                    size: u32le(e, 28),
                    first_cluster,
                });
            }
        }
        Ok(out)
    }

    /// Find a file by path ("NAME.EXT" or "DIR/NAME.EXT"),
    /// matching long or short names case-insensitively.
    pub fn find_file(&mut self, path: &str) -> Result<FatEntry, FatError> {
        let (dir, name) = match path.rfind('/') {
            Some(i) => (&path[..i], &path[i + 1..]),
            None => ("", path),
        };
        let entries = self.list_dir(dir)?;
        entries
            .into_iter()
            .find(|e| !e.is_dir && (name_eq(&e.name, name) || name_eq(&e.short_name, name)))
            .ok_or_else(|| FatError::NotFound(path.into()))
    }

    /// Stream a file's contents to `sink` in chunks; sink returns
    /// false to stop early. Returns bytes delivered.
    pub fn read_file<F: FnMut(&[u8]) -> bool>(
        &mut self,
        entry: &FatEntry,
        mut sink: F,
    ) -> Result<u32, FatError> {
        if entry.size == 0 {
            return Ok(0);
        }
        let chain = self.chain(entry.first_cluster)?;
        let mut remaining = entry.size;
        let mut delivered = 0u32;
        for cluster in chain {
            let base = self.cluster_lba(cluster);
            for i in 0..self.sectors_per_cluster as u64 {
                if remaining == 0 {
                    return Ok(delivered);
                }
                let mut sec = [0u8; 512];
                self.dev.read_sector(base + i, &mut sec)?;
                let n = remaining.min(512) as usize;
                if !sink(&sec[..n]) {
                    return Ok(delivered + n as u32);
                }
                delivered += n as u32;
                remaining -= n as u32;
            }
        }
        if remaining > 0 {
            return Err(FatError::Corrupt(alloc::format!(
                "{} is truncated ({} bytes missing)",
                entry.name, remaining
            )));
        }
        Ok(delivered)
    }

    /// Free bytes on the volume. Scans the first FAT sector by
    /// sector counting zero entries, rather than calling
    /// [`Self::fat_entry`] per cluster: on a big stick that was
    /// millions of calls (plus a 512-byte sector clone per call
    /// on FAT12) to learn that most of the FAT is empty. Reserved
    /// entries 0/1 and padding entries past the last valid
    /// cluster are not counted.
    pub fn free_bytes(&mut self) -> Result<u64, FatError> {
        self.free_bytes_with_progress(|_| {})
    }

    /// [`Self::free_bytes`], calling `progress` with the number
    /// of FAT bytes scanned after each sector, so the caller can
    /// spin a progress indicator during the scan.
    pub fn free_bytes_with_progress<F: FnMut(u64)>(
        &mut self,
        mut progress: F,
    ) -> Result<u64, FatError> {
        // Copied out: fat_sector borrows self mutably below.
        let kind = self.kind;
        // Valid clusters are 2..end.
        let end = self.cluster_count as u64 + 2;
        if end <= 2 {
            return Ok(0);
        }
        let last = end - 1;
        // Byte span of the last valid entry in the FAT.
        let (last_off, entry_span) = match kind {
            FatKind::Fat12 => (last + last / 2, 2u64),
            FatKind::Fat16 => (last * 2, 2),
            FatKind::Fat32 => (last * 4, 4),
        };
        // Never scan past the FAT itself: a boot sector claiming
        // more clusters than its FAT can describe is damaged, and
        // entries the FAT cannot describe are not free space we
        // can vouch for. (fat_entry would have read on into
        // whatever follows the FAT and counted that instead.)
        let scan_bytes = (last_off + entry_span).min(self.fat_sectors as u64 * 512);
        let sectors = scan_bytes.div_ceil(512);
        let mut free = 0u64;
        // FAT12 only: an entry starting on a sector's last byte
        // finishes on the next sector's first byte; carry it over.
        let mut pending12: Option<(u64, u8)> = None; // (cluster, low byte)
        for index in 0..sectors {
            let base = index * 512; // byte offset of this sector in the FAT
            {
                let sec = self.fat_sector(index)?;
                match kind {
                    FatKind::Fat12 => {
                        if let Some((cluster, lo)) = pending12.take() {
                            let v = lo as u32 | ((sec[0] as u32) << 8);
                            let v = if cluster & 1 == 0 { v & 0x0FFF } else { v >> 4 };
                            if v == 0 {
                                free += 1;
                            }
                        }
                        // Clusters whose entry starts in this
                        // sector: off(c) = c + c/2, so invert
                        // approximately and adjust. FAT12 volumes
                        // are small (<4085 clusters); this loop
                        // is short either way.
                        let mut c = (base * 2 / 3).max(2);
                        while c > 2 && c - 1 + (c - 1) / 2 >= base {
                            c -= 1;
                        }
                        while c + c / 2 < base {
                            c += 1;
                        }
                        while c < end {
                            let off = c + c / 2;
                            if off >= base + 512 {
                                break;
                            }
                            if off == base + 511 {
                                pending12 = Some((c, sec[511]));
                                break;
                            }
                            let at = (off - base) as usize;
                            let v = sec[at] as u32 | ((sec[at + 1] as u32) << 8);
                            let v = if c & 1 == 0 { v & 0x0FFF } else { v >> 4 };
                            if v == 0 {
                                free += 1;
                            }
                            c += 1;
                        }
                    }
                    FatKind::Fat16 | FatKind::Fat32 => {
                        let (per_sector, entry_bytes, mask) = match kind {
                            FatKind::Fat16 => (256u64, 2usize, 0xFFFFu32),
                            _ => (128, 4, 0x0FFF_FFFF),
                        };
                        let first = index * per_sector;
                        let lo = first.max(2);
                        let hi = (first + per_sector).min(end);
                        if lo < hi {
                            if lo == first && hi == first + per_sector {
                                // Interior sector: every entry is
                                // a valid cluster. Scan a u64 at a
                                // time; an all-zero word is 4
                                // (FAT16) or 2 (FAT32) free
                                // clusters at once, which is most
                                // of a typical stick.
                                for word in sec.chunks_exact(8) {
                                    let w = u64le(word, 0);
                                    if w == 0 {
                                        free += (8 / entry_bytes) as u64;
                                        continue;
                                    }
                                    for i in 0..8 / entry_bytes {
                                        let v = (w >> (i * entry_bytes * 8)) as u32 & mask;
                                        if v == 0 {
                                            free += 1;
                                        }
                                    }
                                }
                            } else {
                                // First/last sector: skip reserved
                                // and padding entries one by one.
                                for c in lo..hi {
                                    let at = (c - first) as usize * entry_bytes;
                                    let v = if entry_bytes == 2 {
                                        u16le(sec, at) as u32
                                    } else {
                                        u32le(sec, at) & mask
                                    };
                                    if v == 0 {
                                        free += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            progress(512);
        }
        // A FAT12 entry still pending here would finish past the
        // end of the FAT (damaged boot sector); it is not counted.
        Ok(free * self.cluster_bytes() as u64)
    }

    fn alloc_cluster(&mut self, after: Option<u32>) -> Result<u32, FatError> {
        let start = after.map(|c| c + 1).unwrap_or(2);
        for c in (start..self.cluster_count + 2).chain(2..start) {
            if self.fat_entry(c)? == 0 {
                self.set_fat_entry(c, self.kind.eoc())?;
                return Ok(c);
            }
        }
        Err(FatError::Full("disk is full".into()))
    }

    fn free_chain(&mut self, first: u32) -> Result<(), FatError> {
        if first < 2 {
            return Ok(());
        }
        // Tolerant: stop at damage rather than failing the write.
        let mut c = first;
        let mut guard = 0u32;
        while self.valid_cluster(c) && guard <= self.cluster_count {
            let next = self.fat_entry(c).unwrap_or(0);
            self.set_fat_entry(c, 0)?;
            if self.kind.is_eoc(next) || next == 0 {
                break;
            }
            c = next;
            guard += 1;
        }
        Ok(())
    }

    /// Locate a root-directory slot: (sector LBA, offset in sector)
    /// for an existing short name, or the first free slot.
    fn root_slot(&mut self, short11: &[u8; 11]) -> Result<(u64, usize, Option<FatEntry>), FatError> {
        let sectors = self.dir_sectors(self.root_first_cluster())?;
        let mut first_free: Option<(u64, usize)> = None;
        let mut lfn_start: Option<(u64, usize)> = None;
        for &lba in &sectors {
            let mut sec = [0u8; 512];
            self.dev.read_sector(lba, &mut sec)?;
            for i in 0..16 {
                let e = &sec[i * 32..(i + 1) * 32];
                if e[0] == 0x00 || e[0] == 0xE5 {
                    if first_free.is_none() {
                        first_free = Some(lfn_start.unwrap_or((lba, i * 32)));
                    }
                    if e[0] == 0x00 {
                        // End of directory; nothing beyond.
                        let (l, o) = first_free.unwrap();
                        return Ok((l, o, None));
                    }
                    lfn_start = None;
                    continue;
                }
                if e[11] == 0x0F {
                    if lfn_start.is_none() {
                        lfn_start = Some((lba, i * 32));
                    }
                    continue;
                }
                if &e[0..11] == short11 && e[11] & 0x18 == 0 {
                    let entry = FatEntry {
                        name: short_name_string(&e[0..11]),
                        short_name: short_name_string(&e[0..11]),
                        is_dir: false,
                        size: u32le(e, 28),
                        first_cluster: ((u16le(e, 20) as u32) << 16) | (u16le(e, 26) as u32),
                    };
                    // Delete any LFN entries belonging to it, so a
                    // replaced file does not keep a stale long name.
                    if let Some((llba, loff)) = lfn_start {
                        self.delete_lfn_range(llba, loff, lba, i * 32)?;
                    }
                    return Ok((lba, i * 32, Some(entry)));
                }
                lfn_start = None;
            }
        }
        if let Some((l, o)) = first_free {
            return Ok((l, o, None));
        }
        // FAT32 root full: grow it by one cluster.
        if self.kind == FatKind::Fat32 {
            let chain = self.chain(self.root_cluster)?;
            let last = *chain.last().unwrap_or(&self.root_cluster);
            let new_cluster = self.alloc_cluster(Some(last))?;
            self.set_fat_entry(last, new_cluster)?;
            let base = self.cluster_lba(new_cluster);
            let zero = [0u8; 512];
            for i in 0..self.sectors_per_cluster as u64 {
                self.dev.write_sector(base + i, &zero)?;
            }
            return Ok((base, 0, None));
        }
        Err(FatError::Full("root directory is full".into()))
    }

    fn delete_lfn_range(
        &mut self,
        from_lba: u64,
        from_off: usize,
        to_lba: u64,
        to_off: usize,
    ) -> Result<(), FatError> {
        let mut lba = from_lba;
        let mut off = from_off;
        while lba < to_lba || (lba == to_lba && off < to_off) {
            let mut sec = [0u8; 512];
            self.dev.read_sector(lba, &mut sec)?;
            sec[off] = 0xE5;
            self.dev.write_sector(lba, &sec)?;
            off += 32;
            if off >= 512 {
                off = 0;
                lba += 1;
            }
        }
        Ok(())
    }

    /// Write a file into the root directory, replacing any file
    /// with the same 8.3 name. `source` is called repeatedly to
    /// fill a buffer; returning 0 ends the file. Streaming: the
    /// file is allocated cluster by cluster as data arrives.
    /// Returns bytes written.
    pub fn write_root_file<F: FnMut(&mut [u8]) -> usize>(
        &mut self,
        name83: &str,
        mut source: F,
    ) -> Result<u32, FatError> {
        let short11 = to_short11(name83)
            .ok_or_else(|| FatError::BadName(alloc::format!("{name83} is not an 8.3 name")))?;
        let (slot_lba, slot_off, existing) = self.root_slot(&short11)?;
        if let Some(old) = &existing {
            self.free_chain(old.first_cluster)?;
        }
        let cluster_bytes = self.cluster_bytes() as usize;
        let mut first_cluster = 0u32;
        let mut last_cluster = 0u32;
        let mut total = 0u32;
        let mut buf = alloc::vec![0u8; cluster_bytes];
        loop {
            // Fill one cluster (source may return short reads).
            let mut filled = 0usize;
            while filled < cluster_bytes {
                let n = source(&mut buf[filled..cluster_bytes]);
                if n == 0 {
                    break;
                }
                filled += n;
            }
            if filled == 0 {
                break;
            }
            let cluster = self.alloc_cluster(if last_cluster == 0 { None } else { Some(last_cluster) })?;
            if first_cluster == 0 {
                first_cluster = cluster;
            } else {
                self.set_fat_entry(last_cluster, cluster)?;
            }
            last_cluster = cluster;
            let base = self.cluster_lba(cluster);
            for i in 0..self.sectors_per_cluster as usize {
                let mut sec = [0u8; 512];
                let start = i * 512;
                if start < filled {
                    let n = (filled - start).min(512);
                    sec[..n].copy_from_slice(&buf[start..start + n]);
                }
                self.dev.write_sector(base + i as u64, &sec)?;
            }
            total += filled as u32;
            if filled < cluster_bytes {
                break;
            }
        }
        // Directory entry last, so an interrupted write does not
        // leave a plausible-looking file (clusters may leak; the
        // next format/chkdsk reclaims them, and EXPORT overwriting
        // the same name frees the old chain first).
        let mut sec = [0u8; 512];
        self.dev.read_sector(slot_lba, &mut sec)?;
        let e = &mut sec[slot_off..slot_off + 32];
        for b in e.iter_mut() {
            *b = 0;
        }
        e[0..11].copy_from_slice(&short11);
        e[11] = 0x20; // archive
        // Fixed valid date 2026-12-27, time 12:00:00. CPM64 has no
        // clock to stamp from; a real date beats 1980 in listings.
        let date: u16 = ((2026 - 1980) << 9) | (12 << 5) | 27;
        let time: u16 = (12 << 11) | (0 << 5) | 0;
        e[14..16].copy_from_slice(&time.to_le_bytes());
        e[16..18].copy_from_slice(&date.to_le_bytes());
        e[18..20].copy_from_slice(&date.to_le_bytes());
        e[20..22].copy_from_slice(&((first_cluster >> 16) as u16).to_le_bytes());
        e[22..24].copy_from_slice(&time.to_le_bytes());
        e[24..26].copy_from_slice(&date.to_le_bytes());
        e[26..28].copy_from_slice(&(first_cluster as u16).to_le_bytes());
        e[28..32].copy_from_slice(&total.to_le_bytes());
        self.dev.write_sector(slot_lba, &sec)?;
        self.dev.flush()?;
        Ok(total)
    }

    /// Does a root file with this 8.3 name already exist?
    pub fn root_exists(&mut self, name83: &str) -> Result<Option<FatEntry>, FatError> {
        let entries = self.list_dir("")?;
        Ok(entries
            .into_iter()
            .find(|e| !e.is_dir && name_eq(&e.short_name, name83)))
    }
}

fn name_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// "NAME     EXT" raw field -> "NAME.EXT".
pub fn short_name_string(raw: &[u8]) -> String {
    let name = String::from_utf8_lossy(&raw[0..8]);
    let ext = String::from_utf8_lossy(&raw[8..11]);
    let name = name.trim_end();
    let ext = ext.trim_end();
    // 0x05 first byte means a real 0xE5 (Kanji); not our problem.
    if ext.is_empty() {
        name.into()
    } else {
        alloc::format!("{name}.{ext}")
    }
}

fn short_checksum(raw11: &[u8]) -> u8 {
    let mut sum = 0u8;
    for &b in &raw11[..11] {
        sum = ((sum & 1) << 7) | (sum >> 1);
        sum = sum.wrapping_add(b);
    }
    sum
}

/// "NAME.EXT" -> raw 11-byte field, if it is a valid 8.3 name.
pub fn to_short11(name83: &str) -> Option<[u8; 11]> {
    let (name, ext) = match name83.split_once('.') {
        Some((n, e)) => (n, e),
        None => (name83, ""),
    };
    if name.is_empty() || name.len() > 8 || ext.len() > 3 {
        return None;
    }
    let valid = |s: &str| {
        s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'-' | b'$' | b'~' | b'#' | b'@' | b'!' | b'%' | b'(' | b')' | b'{' | b'}' | b'\'' | b'`')
        })
    };
    if !valid(name) || !valid(ext) {
        return None;
    }
    let mut out = [b' '; 11];
    for (i, b) in name.bytes().enumerate() {
        out[i] = b.to_ascii_uppercase();
    }
    for (i, b) in ext.bytes().enumerate() {
        out[8 + i] = b.to_ascii_uppercase();
    }
    Some(out)
}

/// Map any filename to a CPM64 8.3 name: uppercase, spaces and
/// extra dots removed, invalid characters become '_', long names
/// truncate with a ~1, ~2, ... suffix so they stay unique against
/// `taken` (existing 8.3 names, uppercase "NAME.EXT" form).
pub fn map_to_83(long_name: &str, taken: &[String]) -> String {
    let base = long_name.rsplit(['/', '\\']).next().unwrap_or(long_name);
    let (stem, ext) = match base.rfind('.') {
        Some(i) if i > 0 => (&base[..i], &base[i + 1..]),
        _ => (base, ""),
    };
    let clean = |s: &str| -> String {
        s.chars()
            .filter(|c| *c != ' ' && *c != '.')
            .map(|c| {
                let c = c.to_ascii_uppercase();
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '$') {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let stem_clean = clean(stem);
    let ext_clean = clean(ext);
    let ext3: String = ext_clean.chars().take(3).collect();
    let needs_suffix = stem_clean.len() > 8 || ext_clean.len() > 3 || stem_clean.is_empty();
    let make = |n: Option<u32>| -> String {
        let stem8 = match n {
            None => stem_clean.chars().take(8).collect::<String>(),
            Some(n) => {
                let suffix = alloc::format!("~{n}");
                let keep = 8usize.saturating_sub(suffix.len());
                let mut s: String = stem_clean.chars().take(keep).collect();
                if s.is_empty() {
                    s.push_str("FILE");
                    s.truncate(keep);
                }
                s.push_str(&suffix);
                s
            }
        };
        if ext3.is_empty() {
            stem8
        } else {
            alloc::format!("{stem8}.{ext3}")
        }
    };
    if !needs_suffix {
        let candidate = make(None);
        if !taken.iter().any(|t| name_eq(t, &candidate)) {
            return candidate;
        }
    }
    for n in 1..1000 {
        let candidate = make(Some(n));
        if !taken.iter().any(|t| name_eq(t, &candidate)) {
            return candidate;
        }
    }
    make(Some(999))
}

/// Wildcard match (* and ?) case-insensitive, for IMPORT patterns
/// against long and short names.
pub fn wildcard_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_uppercase()).collect();
    let n: Vec<char> = name.chars().map(|c| c.to_ascii_uppercase()).collect();
    fn go(p: &[char], n: &[char]) -> bool {
        if p.is_empty() {
            return n.is_empty();
        }
        match p[0] {
            '*' => {
                for skip in 0..=n.len() {
                    if go(&p[1..], &n[skip..]) {
                        return true;
                    }
                }
                false
            }
            '?' => !n.is_empty() && go(&p[1..], &n[1..]),
            c => !n.is_empty() && n[0] == c && go(&p[1..], &n[1..]),
        }
    }
    go(&p, &n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    #[derive(Clone)]
    struct RamDev {
        data: Vec<u8>,
    }
    impl SectorDevice for RamDev {
        fn sector_count(&self) -> u64 {
            (self.data.len() / 512) as u64
        }
        fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), FatError> {
            let off = lba as usize * 512;
            if off + 512 > self.data.len() {
                return Err(FatError::Io);
            }
            buf.copy_from_slice(&self.data[off..off + 512]);
            Ok(())
        }
        fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), FatError> {
            let off = lba as usize * 512;
            if off + 512 > self.data.len() {
                return Err(FatError::Io);
            }
            self.data[off..off + 512].copy_from_slice(buf);
            Ok(())
        }
    }

    struct Builder {
        kind: FatKind,
        img: Vec<u8>,
        spc: u32,
        reserved: u32,
        nfats: u32,
        root_entries: u32,
        fat_sectors: u32,
        total: u32,
        next_cluster: u32,
        fat: Vec<u32>,
        root_pos: usize, // next root dir entry index
    }

    impl Builder {
        fn new(kind: FatKind) -> Self {
            let (total, spc, reserved, root_entries, fat_sectors) = match kind {
                FatKind::Fat12 => (2880, 1, 1, 224, 9),
                FatKind::Fat16 => (32768, 2, 1, 512, 64),
                FatKind::Fat32 => (131072, 1, 32, 0, 1024),
            };
            let mut b = Builder {
                kind,
                img: vec![0u8; total as usize * 512],
                spc,
                reserved,
                nfats: 2,
                root_entries,
                fat_sectors,
                total,
                next_cluster: 2,
                fat: vec![0; 200000],
                root_pos: 0,
            };
            b.fat[0] = 0x0FFF_FFF8;
            b.fat[1] = kind.eoc();
            if kind == FatKind::Fat32 {
                // Root directory cluster 2.
                b.fat[2] = kind.eoc();
                b.next_cluster = 3;
            }
            b.write_bpb();
            b
        }
        fn root_sectors(&self) -> u32 {
            (self.root_entries * 32 + 511) / 512
        }
        fn data_start(&self) -> u32 {
            self.reserved + self.nfats * self.fat_sectors + self.root_sectors()
        }
        fn cluster_off(&self, c: u32) -> usize {
            (self.data_start() + (c - 2) * self.spc) as usize * 512
        }
        fn write_bpb(&mut self) {
            let s = &mut self.img[0..512];
            s[0] = 0xEB;
            s[1] = 0x3C;
            s[2] = 0x90;
            s[3..11].copy_from_slice(b"CPM64   ");
            s[11..13].copy_from_slice(&512u16.to_le_bytes());
            s[13] = self.spc as u8;
            s[14..16].copy_from_slice(&(self.reserved as u16).to_le_bytes());
            s[16] = self.nfats as u8;
            s[17..19].copy_from_slice(&(self.root_entries as u16).to_le_bytes());
            if self.total < 65536 {
                s[19..21].copy_from_slice(&(self.total as u16).to_le_bytes());
            } else {
                s[32..36].copy_from_slice(&self.total.to_le_bytes());
            }
            s[21] = 0xF8;
            if self.kind == FatKind::Fat32 {
                s[36..40].copy_from_slice(&self.fat_sectors.to_le_bytes());
                s[44..48].copy_from_slice(&2u32.to_le_bytes());
                s[71..82].copy_from_slice(b"CPM64 TEST ");
                s[82..90].copy_from_slice(b"FAT32   ");
            } else {
                s[22..24].copy_from_slice(&(self.fat_sectors as u16).to_le_bytes());
                s[43..54].copy_from_slice(b"CPM64 TEST ");
                s[54..62].copy_from_slice(if self.kind == FatKind::Fat12 {
                    b"FAT12   "
                } else {
                    b"FAT16   "
                });
            }
            s[510] = 0x55;
            s[511] = 0xAA;
        }
        fn flush_fat(&mut self) {
            for f in 0..self.nfats {
                let base = (self.reserved + f * self.fat_sectors) as usize * 512;
                for (c, &v) in self.fat.iter().enumerate() {
                    match self.kind {
                        FatKind::Fat12 => {
                            let off = base + c + c / 2;
                            if off + 1 >= base + self.fat_sectors as usize * 512 {
                                break;
                            }
                            let cur = (self.img[off] as u32) | ((self.img[off + 1] as u32) << 8);
                            let new = if c & 1 == 0 {
                                (cur & 0xF000) | (v & 0x0FFF)
                            } else {
                                (cur & 0x000F) | ((v & 0x0FFF) << 4)
                            };
                            self.img[off] = (new & 0xFF) as u8;
                            self.img[off + 1] = (new >> 8) as u8;
                        }
                        FatKind::Fat16 => {
                            let off = base + c * 2;
                            if off + 2 > base + self.fat_sectors as usize * 512 {
                                break;
                            }
                            self.img[off..off + 2].copy_from_slice(&(v as u16).to_le_bytes());
                        }
                        FatKind::Fat32 => {
                            let off = base + c * 4;
                            if off + 4 > base + self.fat_sectors as usize * 512 {
                                break;
                            }
                            self.img[off..off + 4].copy_from_slice(&v.to_le_bytes());
                        }
                    }
                }
            }
        }
        fn alloc_chain(&mut self, bytes: usize, fragmented: bool) -> u32 {
            if bytes == 0 {
                return 0;
            }
            let cluster_bytes = (self.spc * 512) as usize;
            let n = bytes.div_ceil(cluster_bytes);
            let mut first = 0;
            let mut prev = 0;
            for i in 0..n {
                let c = self.next_cluster;
                self.next_cluster += if fragmented && i + 1 < n { 3 } else { 1 };
                if first == 0 {
                    first = c;
                }
                if prev != 0 {
                    self.fat[prev as usize] = c;
                }
                self.fat[c as usize] = self.kind.eoc();
                prev = c;
            }
            first
        }
        fn write_data(&mut self, first: u32, data: &[u8]) {
            let cluster_bytes = (self.spc * 512) as usize;
            let mut c = first;
            let mut off = 0;
            while off < data.len() {
                let dst = self.cluster_off(c);
                let n = (data.len() - off).min(cluster_bytes);
                self.img[dst..dst + n].copy_from_slice(&data[off..off + n]);
                off += n;
                let next = self.fat[c as usize];
                if self.kind.is_eoc(next) {
                    break;
                }
                c = next;
            }
        }
        fn root_entry_off(&self, idx: usize) -> usize {
            if self.kind == FatKind::Fat32 {
                self.cluster_off(2) + idx * 32
            } else {
                ((self.reserved + self.nfats * self.fat_sectors) as usize * 512) + idx * 32
            }
        }
        fn put_entry(&mut self, off: usize, short11: &[u8; 11], attr: u8, cluster: u32, size: u32) {
            let e = &mut self.img[off..off + 32];
            for b in e.iter_mut() {
                *b = 0;
            }
            e[0..11].copy_from_slice(short11);
            e[11] = attr;
            e[20..22].copy_from_slice(&((cluster >> 16) as u16).to_le_bytes());
            e[26..28].copy_from_slice(&(cluster as u16).to_le_bytes());
            e[28..32].copy_from_slice(&size.to_le_bytes());
        }
        fn add_lfn(&mut self, long: &str, short11: &[u8; 11]) {
            let chars: Vec<u16> = long.encode_utf16().collect();
            let parts = chars.len().div_ceil(13);
            let checksum = short_checksum(short11);
            for p in (0..parts).rev() {
                let off = self.root_entry_off(self.root_pos);
                self.root_pos += 1;
                let e = &mut self.img[off..off + 32];
                for b in e.iter_mut() {
                    *b = 0xFF;
                }
                e[0] = (p as u8 + 1) | if p == parts - 1 { 0x40 } else { 0 };
                e[11] = 0x0F;
                e[12] = 0;
                e[13] = checksum;
                e[26] = 0;
                e[27] = 0;
                let mut positions: Vec<usize> = Vec::new();
                for j in (0..10).step_by(2) {
                    positions.push(1 + j);
                }
                for j in (0..12).step_by(2) {
                    positions.push(14 + j);
                }
                for j in (0..4).step_by(2) {
                    positions.push(28 + j);
                }
                for (k, pos) in positions.iter().enumerate() {
                    let idx = p * 13 + k;
                    let ch = if idx < chars.len() {
                        chars[idx]
                    } else if idx == chars.len() {
                        0
                    } else {
                        0xFFFF
                    };
                    e[*pos..*pos + 2].copy_from_slice(&ch.to_le_bytes());
                }
            }
        }
        fn add_file(&mut self, short: &str, long: Option<&str>, data: &[u8], fragmented: bool) {
            let short11 = to_short11(short).unwrap();
            if let Some(l) = long {
                self.add_lfn(l, &short11);
            }
            let first = self.alloc_chain(data.len(), fragmented);
            self.write_data(first, data);
            let off = self.root_entry_off(self.root_pos);
            self.root_pos += 1;
            self.put_entry(off, &short11, 0x20, first, data.len() as u32);
        }
        fn add_subdir_file(&mut self, dir: &str, short: &str, data: &[u8]) {
            let dir_cluster = self.alloc_chain(512, false);
            let first = self.alloc_chain(data.len(), false);
            self.write_data(first, data);
            let base = self.cluster_off(dir_cluster);
            let dot = *b".          ";
            let dotdot = *b"..         ";
            self.put_entry(base, &dot, 0x10, dir_cluster, 0);
            self.put_entry(base + 32, &dotdot, 0x10, 0, 0);
            let short11 = to_short11(short).unwrap();
            self.put_entry(base + 64, &short11, 0x20, first, data.len() as u32);
            let dir11 = to_short11(dir).unwrap();
            let off = self.root_entry_off(self.root_pos);
            self.root_pos += 1;
            self.put_entry(off, &dir11, 0x10, dir_cluster, 0);
        }
        fn finish(mut self) -> RamDev {
            self.flush_fat();
            RamDev { data: self.img }
        }
    }

    fn read_all(vol: &mut FatVolume<RamDev>, path: &str) -> Vec<u8> {
        let entry = vol.find_file(path).unwrap();
        let mut out = Vec::new();
        vol.read_file(&entry, |chunk| {
            out.extend_from_slice(chunk);
            true
        })
        .unwrap();
        out
    }

    #[test]
    fn fat12_16_32_list_and_read() {
        for kind in [FatKind::Fat12, FatKind::Fat16, FatKind::Fat32] {
            let mut b = Builder::new(kind);
            let hello: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
            b.add_file("HELLO.BAS", Some("hello world program.bas"), &hello, true);
            b.add_file("NOTES.TXT", None, b"plain notes\r\n", false);
            b.add_subdir_file("PROGRAMS", "DEMO.BAS", b"10 PRINT \"HI\"\r\n");
            let mut vol = FatVolume::open(b.finish()).unwrap();
            assert_eq!(vol.kind(), kind);
            let entries = vol.list_dir("").unwrap();
            assert_eq!(entries.len(), 3, "{kind:?}: {entries:?}");
            assert_eq!(entries[0].name, "hello world program.bas");
            assert_eq!(entries[0].short_name, "HELLO.BAS");
            assert!(entries[2].is_dir);
            assert_eq!(read_all(&mut vol, "hello world program.bas"), hello);
            assert_eq!(read_all(&mut vol, "HELLO.BAS"), hello);
            assert_eq!(read_all(&mut vol, "PROGRAMS/DEMO.BAS"), b"10 PRINT \"HI\"\r\n");
            assert!(vol.free_bytes().unwrap() > 0);
        }
    }

    #[test]
    fn write_replace_and_reread() {
        for kind in [FatKind::Fat12, FatKind::Fat16, FatKind::Fat32] {
            let mut b = Builder::new(kind);
            b.add_file("OLD.TXT", Some("old long name.txt"), b"old contents", false);
            b.add_file("KEEP.TXT", None, b"keep me", false);
            let mut vol = FatVolume::open(b.finish()).unwrap();
            let data: Vec<u8> = (0..9000u32).map(|i| (i % 253) as u8).collect();
            let mut pos = 0usize;
            let written = vol
                .write_root_file("OLD.TXT", |buf| {
                    let n = (data.len() - pos).min(buf.len()).min(1000);
                    buf[..n].copy_from_slice(&data[pos..pos + n]);
                    pos += n;
                    n
                })
                .unwrap();
            assert_eq!(written as usize, data.len());
            // New file too.
            let mut src: &[u8] = b"brand new file";
            vol.write_root_file("NEW.BAS", |buf| {
                let n = src.len().min(buf.len());
                buf[..n].copy_from_slice(&src[..n]);
                src = &src[n..];
                n
            })
            .unwrap();
            // Reopen from the same device bytes.
            let dev = RamDev { data: vol.dev.data.clone() };
            let mut vol2 = FatVolume::open(dev).unwrap();
            assert_eq!(read_all(&mut vol2, "OLD.TXT"), data);
            assert_eq!(read_all(&mut vol2, "KEEP.TXT"), b"keep me");
            assert_eq!(read_all(&mut vol2, "NEW.BAS"), b"brand new file");
            // Stale LFN must be gone after replace.
            let names: Vec<String> = vol2.list_dir("").unwrap().iter().map(|e| e.name.clone()).collect();
            assert!(!names.iter().any(|n| n == "old long name.txt"), "{names:?}");
        }
    }

    #[test]
    fn mbr_gpt_and_exfat() {
        // MBR-wrapped FAT16.
        let mut b = Builder::new(FatKind::Fat16);
        b.add_file("A.TXT", None, b"mbr", false);
        let vol_img = b.finish().data;
        let start = 2048usize;
        let mut disk = vec![0u8; (start + vol_img.len() / 512) * 512];
        disk[start * 512..start * 512 + vol_img.len()].copy_from_slice(&vol_img);
        disk[446] = 0x80;
        disk[446 + 4] = 0x0C;
        disk[446 + 8..446 + 12].copy_from_slice(&(start as u32).to_le_bytes());
        disk[446 + 12..446 + 16].copy_from_slice(&((vol_img.len() / 512) as u32).to_le_bytes());
        disk[510] = 0x55;
        disk[511] = 0xAA;
        let mut vol = FatVolume::open(RamDev { data: disk }).unwrap();
        assert_eq!(read_all(&mut vol, "A.TXT"), b"mbr");
        assert!(vol.found_via.contains("MBR"));

        // GPT-wrapped FAT32.
        let mut b = Builder::new(FatKind::Fat32);
        b.add_file("B.TXT", None, b"gpt", false);
        let vol_img = b.finish().data;
        let start = 4096usize;
        let total_sectors = start + vol_img.len() / 512 + 64;
        let mut disk = vec![0u8; total_sectors * 512];
        disk[start * 512..start * 512 + vol_img.len()].copy_from_slice(&vol_img);
        disk[446 + 4] = 0xEE;
        disk[446 + 12..446 + 16].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        disk[510] = 0x55;
        disk[511] = 0xAA;
        let hdr = &mut disk[512..1024];
        hdr[0..8].copy_from_slice(b"EFI PART");
        hdr[72..80].copy_from_slice(&2u64.to_le_bytes());
        hdr[80..84].copy_from_slice(&128u32.to_le_bytes());
        hdr[84..88].copy_from_slice(&128u32.to_le_bytes());
        let e = &mut disk[1024..1024 + 128];
        e[0..16].copy_from_slice(&GUID_BASIC_DATA);
        e[32..40].copy_from_slice(&(start as u64).to_le_bytes());
        e[40..48].copy_from_slice(&((start + vol_img.len() / 512 - 1) as u64).to_le_bytes());
        let mut vol = FatVolume::open(RamDev { data: disk }).unwrap();
        assert_eq!(read_all(&mut vol, "B.TXT"), b"gpt");
        assert!(vol.found_via.contains("GPT"));

        // exFAT superfloppy and exFAT MBR partition.
        let mut img = vec![0u8; 1024 * 512];
        img[3..11].copy_from_slice(b"EXFAT   ");
        img[510] = 0x55;
        img[511] = 0xAA;
        assert_eq!(
            FatVolume::open(RamDev { data: img }).err(),
            Some(FatError::ExFat)
        );
        // No FAT at all.
        let img = vec![0u8; 1024 * 512];
        assert!(matches!(
            FatVolume::open(RamDev { data: img }),
            Err(FatError::NoFatPartition) | Err(FatError::BadBootSector(_))
        ));
    }


    fn wrap_mbr(vol_img: &[u8], start: usize, ptype: u8) -> Vec<u8> {
        let mut disk = vec![0u8; (start + vol_img.len() / 512) * 512];
        disk[start * 512..start * 512 + vol_img.len()].copy_from_slice(vol_img);
        disk[446] = 0x80;
        disk[446 + 4] = ptype;
        disk[446 + 8..446 + 12].copy_from_slice(&(start as u32).to_le_bytes());
        disk[446 + 12..446 + 16]
            .copy_from_slice(&((vol_img.len() / 512) as u32).to_le_bytes());
        disk[510] = 0x55;
        disk[511] = 0xAA;
        disk
    }

    #[test]
    fn windows_mbr_fat32_and_diag() {
        // Windows-style: MBR, type 0C, partition at sector 2048.
        let mut b = Builder::new(FatKind::Fat32);
        b.add_file("WIN.BAS", None, b"windows stick", false);
        let disk = wrap_mbr(&b.finish().data, 2048, 0x0C);
        let mut dev = RamDev { data: disk };
        let lines = diagnose(&mut dev);
        assert!(lines.iter().any(|l| l.contains("MBR entry 1: type 0C")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("FAT volume")), "{lines:?}");
        let mut vol = FatVolume::open(dev).unwrap();
        assert_eq!(read_all(&mut vol, "WIN.BAS"), b"windows stick");
    }

    #[test]
    fn superfloppy_with_boot_code_at_446() {
        // mkfs.vfat whole-device: boot code bytes where an MBR
        // partition table would sit must not mislead us.
        let mut b = Builder::new(FatKind::Fat32);
        b.add_file("WHOLE.BAS", None, b"whole device", false);
        let mut img = b.finish().data;
        img[446 + 4] = 0x83;
        img[446 + 8..446 + 12].copy_from_slice(&999_999u32.to_le_bytes());
        img[446 + 12..446 + 16].copy_from_slice(&12_345u32.to_le_bytes());
        let mut vol = FatVolume::open(RamDev { data: img }).unwrap();
        assert_eq!(read_all(&mut vol, "WHOLE.BAS"), b"whole device");
    }

    #[test]
    fn extended_logical_partition() {
        let mut b = Builder::new(FatKind::Fat16);
        b.add_file("LOGICAL.TXT", None, b"in a logical", false);
        let vol_img = b.finish().data;
        let ext_start = 2048usize;
        let logical = ext_start + 2048;
        let mut disk = vec![0u8; (logical + vol_img.len() / 512) * 512];
        disk[logical * 512..logical * 512 + vol_img.len()].copy_from_slice(&vol_img);
        disk[446 + 4] = 0x0F;
        disk[446 + 8..446 + 12].copy_from_slice(&(ext_start as u32).to_le_bytes());
        disk[446 + 12..446 + 16]
            .copy_from_slice(&((2048 + vol_img.len() / 512) as u32).to_le_bytes());
        disk[510] = 0x55;
        disk[511] = 0xAA;
        let ebr = ext_start * 512;
        disk[ebr + 446 + 4] = 0x0C;
        disk[ebr + 446 + 8..ebr + 446 + 12].copy_from_slice(&2048u32.to_le_bytes());
        disk[ebr + 446 + 12..ebr + 446 + 16]
            .copy_from_slice(&((vol_img.len() / 512) as u32).to_le_bytes());
        disk[ebr + 510] = 0x55;
        disk[ebr + 511] = 0xAA;
        let mut vol = FatVolume::open(RamDev { data: disk }).unwrap();
        assert_eq!(read_all(&mut vol, "LOGICAL.TXT"), b"in a logical");
    }

    #[test]
    fn hybrid_mbr_gpt_falls_back_to_mbr() {
        // GPT first partition is not FAT; MBR entry holds the FAT.
        let mut b = Builder::new(FatKind::Fat16);
        b.add_file("HYBRID.TXT", None, b"hybrid", false);
        let vol_img = b.finish().data;
        let start = 8192usize;
        let mut disk = wrap_mbr(&vol_img, start, 0x0C);
        // Add a GPT pointing at a non-FAT first partition.
        let hdr = &mut disk[512..1024];
        hdr[0..8].copy_from_slice(b"EFI PART");
        hdr[72..80].copy_from_slice(&2u64.to_le_bytes());
        hdr[80..84].copy_from_slice(&128u32.to_le_bytes());
        hdr[84..88].copy_from_slice(&128u32.to_le_bytes());
        let e = &mut disk[1024..1024 + 128];
        e[0..16].copy_from_slice(&GUID_BASIC_DATA);
        e[32..40].copy_from_slice(&4096u64.to_le_bytes());
        e[40..48].copy_from_slice(&8191u64.to_le_bytes());
        let mut vol = FatVolume::open(RamDev { data: disk }).unwrap();
        assert_eq!(read_all(&mut vol, "HYBRID.TXT"), b"hybrid");
    }

    #[test]
    fn total_zero_bpb_uses_partition_size() {
        let mut b = Builder::new(FatKind::Fat16);
        b.add_file("ZERO.TXT", None, b"zero total", false);
        let mut vol_img = b.finish().data;
        vol_img[19] = 0;
        vol_img[20] = 0;
        vol_img[32..36].copy_from_slice(&0u32.to_le_bytes());
        let disk = wrap_mbr(&vol_img, 2048, 0x06);
        let mut vol = FatVolume::open(RamDev { data: disk }).unwrap();
        assert_eq!(read_all(&mut vol, "ZERO.TXT"), b"zero total");
    }

    #[derive(Clone)]
    struct RamDev4k {
        data: Vec<u8>,
    }
    impl SectorDevice for RamDev4k {
        fn sector_count(&self) -> u64 {
            (self.data.len() / 512) as u64
        }
        fn logical_block_size(&self) -> u32 {
            4096
        }
        fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), FatError> {
            let off = lba as usize * 512;
            if off + 512 > self.data.len() {
                return Err(FatError::Io);
            }
            buf.copy_from_slice(&self.data[off..off + 512]);
            Ok(())
        }
        fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), FatError> {
            let off = lba as usize * 512;
            if off + 512 > self.data.len() {
                return Err(FatError::Io);
            }
            self.data[off..off + 512].copy_from_slice(buf);
            Ok(())
        }
    }

    #[test]
    fn four_kn_gpt_and_bpb() {
        // 4Kn stick: GPT LBAs and BPB fields in 4096 units.
        let mut b = Builder::new(FatKind::Fat32);
        // Enlarge to 600000x512 so 4K clusters still count as
        // FAT32 (>65525 clusters), as a real formatter requires.
        b.total = 600_000;
        b.spc = 8; // 4K clusters in 512 units
        b.img.resize(600_000 * 512, 0);
        b.write_bpb();
        b.add_file("FOURK.BAS", None, b"four k native", false);
        let mut vol_img = b.finish().data;
        // Builder layout in 512s: spc1 reserved32 fat1024.
        // Express in 4096 units: bps4096 spc1 reserved4 fat128 total75000.
        vol_img[11..13].copy_from_slice(&4096u16.to_le_bytes());
        vol_img[13] = 1;
        vol_img[14..16].copy_from_slice(&4u16.to_le_bytes());
        vol_img[32..36].copy_from_slice(&75000u32.to_le_bytes());
        vol_img[36..40].copy_from_slice(&128u32.to_le_bytes());
        let start512 = 4096usize; // GPT first LBA 512 in 4K units
        let mut disk = vec![0u8; (start512 + vol_img.len() / 512 + 64) * 512];
        disk[start512 * 512..start512 * 512 + vol_img.len()].copy_from_slice(&vol_img);
        disk[446 + 4] = 0xEE;
        disk[510] = 0x55;
        disk[511] = 0xAA;
        // GPT header at LBA1 (4096 bytes), entries at LBA2.
        let hdr = &mut disk[4096..4608];
        hdr[0..8].copy_from_slice(b"EFI PART");
        hdr[72..80].copy_from_slice(&2u64.to_le_bytes());
        hdr[80..84].copy_from_slice(&128u32.to_le_bytes());
        hdr[84..88].copy_from_slice(&128u32.to_le_bytes());
        let e = &mut disk[8192..8192 + 128];
        e[0..16].copy_from_slice(&GUID_BASIC_DATA);
        e[32..40].copy_from_slice(&512u64.to_le_bytes());
        e[40..48].copy_from_slice(&((512 + 75000 - 1) as u64).to_le_bytes());
        let mut vol = FatVolume::open(RamDev4k { data: disk }).unwrap();
        assert_eq!(vol.kind(), FatKind::Fat32);
        let entry = vol.find_file("FOURK.BAS").unwrap();
        let mut out = Vec::new();
        vol.read_file(&entry, |c| {
            out.extend_from_slice(c);
            true
        })
        .unwrap();
        assert_eq!(out, b"four k native");
    }

    #[test]
    fn free_bytes_counts_exactly() {
        for kind in [FatKind::Fat12, FatKind::Fat16, FatKind::Fat32] {
            let mut b = Builder::new(kind);
            // Enough clusters to cross FAT sector boundaries
            // (the FAT12 entry for cluster 341 straddles two
            // sectors; a FAT16 sector holds 256 entries, FAT32
            // 128), fragmented so free gaps sit inside the used
            // area and must still be counted.
            let big: Vec<u8> = vec![
                0xA5;
                match kind {
                    FatKind::Fat12 => 200_000,
                    FatKind::Fat16 => 300_000,
                    FatKind::Fat32 => 100_000,
                }
            ];
            b.add_file("BIG.BIN", None, &big, true);
            b.add_file("SMALL.TXT", None, b"small", false);
            // Reserved entries 0/1 must not count even when zero,
            // and a FAT32 entry with only reserved high-nibble
            // bits set is still free (fat_entry masks them off).
            b.fat[0] = 0;
            b.fat[1] = 0;
            if kind == FatKind::Fat32 {
                b.fat[5000] = 0xF000_0000;
            }
            let cluster_count = ((b.total - b.data_start()) / b.spc) as u64;
            let mask = match kind {
                FatKind::Fat12 => 0x0FFF,
                FatKind::Fat16 => 0xFFFF,
                FatKind::Fat32 => 0x0FFF_FFFF,
            };
            let expected_free = (2..cluster_count + 2)
                .filter(|&c| b.fat[c as usize] & mask == 0)
                .count() as u64;
            let cluster_bytes = (b.spc * 512) as u64;
            let mut vol = FatVolume::open(b.finish()).unwrap();
            assert_eq!(vol.cluster_count as u64, cluster_count, "{kind:?}");
            // Padding entries past the last valid cluster are
            // zero in the image; exact equality proves the scan
            // excludes them (and the reserved entries above).
            assert_eq!(
                vol.free_bytes().unwrap(),
                expected_free * cluster_bytes,
                "{kind:?}"
            );
            // The progress callback sees every scanned sector.
            let mut scanned = 0u64;
            let again = vol
                .free_bytes_with_progress(|n| scanned += n)
                .unwrap();
            assert_eq!(again, expected_free * cluster_bytes, "{kind:?}");
            assert!(scanned >= 512 && scanned % 512 == 0, "{kind:?}: {scanned}");
        }
    }

    #[test]
    fn corrupt_cluster_chain_loop_errors() {
        for kind in [FatKind::Fat12, FatKind::Fat16, FatKind::Fat32] {
            let mut b = Builder::new(kind);
            let data = vec![0x5Au8; 2000];
            b.add_file("LOOP.TXT", None, &data, false);
            // Point the file's last cluster back at its first:
            // reading must report damage, not loop forever.
            let first = if kind == FatKind::Fat32 { 3 } else { 2 };
            let clusters = (data.len() as u32).div_ceil(b.spc * 512);
            b.fat[(first + clusters - 1) as usize] = first;
            let mut vol = FatVolume::open(b.finish()).unwrap();
            let entry = vol.find_file("LOOP.TXT").unwrap();
            assert!(
                matches!(vol.read_file(&entry, |_| true), Err(FatError::Corrupt(_))),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn name_mapping_and_wildcards() {
        let taken = vec!["HELLO.BAS".to_string()];
        assert_eq!(map_to_83("hello.bas", &[]), "HELLO.BAS");
        assert_eq!(map_to_83("hello world program.bas", &[]), "HELLOW~1.BAS");
        assert_eq!(map_to_83("hello.bas", &taken), "HELLO~1.BAS");
        assert_eq!(map_to_83("my file (final).txt", &[]), "MYFILE~1.TXT");
        assert_eq!(map_to_83("README", &[]), "README");
        assert!(wildcard_match("*.BAS", "hello.bas"));
        assert!(wildcard_match("HELLO.*", "HELLO.BAS"));
        assert!(wildcard_match("*.*", "anything.txt"));
        assert!(!wildcard_match("*.BAS", "notes.txt"));
        assert!(wildcard_match("?.TXT", "A.TXT"));
    }
}

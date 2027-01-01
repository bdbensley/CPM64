//! In-OS installer: copy the running system onto an internal
//! HDD/SSD (or another stick) so the machine boots CPM64 from
//! that disk, no host computer needed.
//!
//! How it works: the boot stick (or any raw disk carrying the
//! install layout — GPT with an EFI system partition and the CP/M
//! filesystem at `INSTALL_CPM_LBA`) is the source. `INSTALL`
//! lists raw disks; `INSTALL n` plus a typed `ERASE n`
//! confirmation copies the ESP and the CP/M filesystem (files
//! included) to target `n`, then writes a fresh GPT sized for
//! the target (protective MBR, primary + backup GPT at the end
//! of the disk). The ESP contains `EFI/BOOT/BOOTX64.EFI`, the
//! UEFI fallback boot path, so no NVRAM boot entry is needed —
//! pick the disk in the firmware boot menu.
//!
//! Safeguards: the source disk can never be its own target, the
//! target must be big enough, the CCP requires typing `ERASE n`,
//! and drive letters backed by the target are remounted from the
//! new filesystem afterwards so no stale directory can write
//! into it. Dual-boot is not supported: installing erases the
//! target disk's partition table and the copied ranges.

use crate::disk::CPM_DISK_SECTORS;
use crate::storage::{self, InternalDiskAdapter, RawId};
use crate::usb::UsbDiskAdapter;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use bios::storage_pure::{
    build_gpt, parse_gpt_entries, parse_gpt_header, GptPartition,
};
use cpmfs::{CpmFs, Disk, INSTALL_CPM_LBA};
use spin::Mutex;

/// Which raw disk backs each drive letter (for post-install
/// remount), and whether that letter holds a mounted CP/M
/// filesystem (for IMPORT/EXPORT: such devices are never
/// offered as raw FAT candidates). Registered at boot and on
/// USB rescan.
static LETTER_RAW: Mutex<[Option<(RawId, bool)>; 26]> = Mutex::new([None; 26]);

pub fn register_letter(letter: u8, raw: Option<RawId>, cpm_mounted: bool) {
    if (letter as usize) < 26 {
        LETTER_RAW.lock()[letter as usize] = raw.map(|id| (id, cpm_mounted));
    }
}

/// Raw disks backing mounted CP/M drive letters. BDOS function
/// 103 (IMPORT/EXPORT) never offers these: the system/boot
/// volume and CP/M data sticks are untouchable as "FAT".
/// Raw disk registered for a letter, if any.
pub fn letter_raw(letter: u8) -> Option<RawId> {
    LETTER_RAW
        .lock()
        .get(letter as usize)
        .copied()
        .flatten()
        .map(|(id, _)| id)
}

pub fn cpm_mounted_raws() -> Vec<RawId> {
    LETTER_RAW
        .lock()
        .iter()
        .filter_map(|slot| match slot {
            Some((id, true)) => Some(*id),
            _ => None,
        })
        .collect()
}

/// One raw disk in the installer's numbered list.
struct RawEntry {
    id: RawId,
    describe: String,
    sectors512: u64,
    kind: bdos::DriveKind,
}

/// All raw disks, internal first then USB, in stable order.
/// Numbers in the INSTALL list are 1-based indexes into this.
fn raw_entries() -> Vec<RawEntry> {
    let mut out = Vec::new();
    for disk in storage::internal_disks() {
        out.push(RawEntry {
            id: disk.raw_id(),
            describe: disk.describe(),
            sectors512: disk.sectors512(),
            kind: disk.kind(),
        });
    }
    for device in crate::usb::known_storage() {
        out.push(RawEntry {
            id: RawId::Usb {
                slot: device.slot_id,
                lun: device.lun,
            },
            describe: alloc::format!(
                "USB storage slot {} LUN {} ({} MiB)",
                device.slot_id,
                device.lun,
                device.num_blocks * (device.block_size as u64) / (1024 * 1024)
            ),
            sectors512: device.num_blocks * (device.block_size as u64) / 512,
            kind: bdos::DriveKind::Usb,
        });
    }
    out
}

/// A disk carrying the install layout, usable as install source.
struct Source {
    id: RawId,
    describe: String,
    esp: GptPartition,
    cpm: GptPartition,
    disk_guid: [u8; 16],
}

/// Check one raw disk for the install layout: valid GPT, an ESP
/// partition ending before the CP/M offset, a partition at
/// `INSTALL_CPM_LBA`, and the CP/M filesystem magic there.
fn probe_source(entry: &RawEntry) -> Option<Source> {
    let mut sector = [0u8; 512];
    storage::raw_read(entry.id, 1, &mut sector).ok()?;
    let header = parse_gpt_header(&sector)?;
    if header.entry_size < 128 || header.num_entries > 1024 {
        return None;
    }
    let entries_bytes = (header.num_entries * header.entry_size) as usize;
    let mut entries = alloc::vec![0u8; entries_bytes];
    storage::raw_read(entry.id, header.entries_lba, &mut entries).ok()?;
    let partitions = parse_gpt_entries(&entries, header.num_entries, header.entry_size);
    let esp = partitions.iter().find(|p| p.is_esp())?.clone();
    if esp.last_lba >= INSTALL_CPM_LBA {
        return None;
    }
    let cpm = partitions
        .iter()
        .find(|p| p.first_lba == INSTALL_CPM_LBA)?
        .clone();
    if cpm.sectors() < CPM_DISK_SECTORS {
        return None;
    }
    let mut magic = [0u8; 512];
    storage::raw_read(entry.id, INSTALL_CPM_LBA, &mut magic).ok()?;
    if &magic[0..8] != b"CPM64FS\0" {
        return None;
    }
    Some(Source {
        id: entry.id,
        describe: entry.describe.clone(),
        esp,
        cpm,
        disk_guid: header.disk_guid,
    })
}

/// Find the install source: USB disks first (the boot stick is
/// the usual source), then internal disks.
fn find_source(entries: &[RawEntry]) -> Option<Source> {
    let usb_first = entries
        .iter()
        .filter(|e| matches!(e.id, RawId::Usb { .. }))
        .chain(entries.iter().filter(|e| !matches!(e.id, RawId::Usb { .. })));
    for entry in usb_first {
        if let Some(source) = probe_source(entry) {
            return Some(source);
        }
    }
    None
}

/// Lines for bare `INSTALL`: source, numbered targets, usage.
pub fn install_list() -> Vec<String> {
    let entries = raw_entries();
    let mut lines = Vec::new();
    if entries.is_empty() {
        lines.push(String::from("INSTALL: no AHCI/NVMe/USB disks found"));
        return lines;
    }
    let source = find_source(&entries);
    match &source {
        Some(s) => lines.push(alloc::format!("Install source: {}", s.describe)),
        None => lines.push(String::from(
            "INSTALL: no install source found (boot from the install stick)",
        )),
    }
    lines.push(String::from("Disks:"));
    for (i, entry) in entries.iter().enumerate() {
        let marker = match &source {
            Some(s) if s.id == entry.id => " [source]",
            _ => "",
        };
        lines.push(alloc::format!("  {}: {}{}", i + 1, entry.describe, marker));
    }
    lines.push(String::from(
        "INSTALL n installs CPM64 onto disk n, ERASING it.",
    ));
    lines
}

/// Validate target `n` (1-based). Ok(description) if the CCP may
/// ask for ERASE confirmation; Err(message) otherwise.
pub fn install_target(n: u32) -> Result<String, String> {
    let entries = raw_entries();
    let entry = entries
        .get((n as usize).wrapping_sub(1))
        .ok_or_else(|| alloc::format!("INSTALL: no disk {} (type INSTALL to list)", n))?;
    let source = find_source(&entries)
        .ok_or_else(|| String::from("INSTALL: no install source found"))?;
    if source.id == entry.id {
        return Err(String::from(
            "INSTALL: that disk is the install source; refusing to erase it",
        ));
    }
    let needed = INSTALL_CPM_LBA + CPM_DISK_SECTORS + 34;
    if entry.sectors512 < needed {
        return Err(alloc::format!(
            "INSTALL: disk {} is too small (need {} MiB)",
            n,
            needed / 2048
        ));
    }
    Ok(entry.describe.clone())
}

/// Copy `sectors` 512-byte sectors from source to target at the
/// same LBA, printing a dot every 16 MiB.
fn copy_range(
    source: RawId,
    target: RawId,
    first_lba: u64,
    sectors: u64,
    dots: &mut u64,
) -> Result<(), String> {
    const CHUNK_SECTORS: u64 = 128; // 64 KiB
    let mut buf = alloc::vec![0u8; (CHUNK_SECTORS * 512) as usize];
    let mut done = 0u64;
    while done < sectors {
        let n = CHUNK_SECTORS.min(sectors - done);
        let bytes = (n * 512) as usize;
        storage::raw_read(source, first_lba + done, &mut buf[..bytes])
            .map_err(|e| alloc::format!("INSTALL: source read failed ({:?})", e))?;
        storage::raw_write(target, first_lba + done, &buf[..bytes])
            .map_err(|e| alloc::format!("INSTALL: target write failed ({:?})", e))?;
        done += n;
        *dots += n;
        if *dots >= 32768 {
            *dots = 0;
            crate::bdos_lock(|bdos| bdos.console_output(b'.'));
        }
    }
    Ok(())
}

/// Execute the install onto disk `n` (1-based, already confirmed
/// by the CCP). Returns report lines.
pub fn install_execute(n: u32) -> Vec<String> {
    let entries = raw_entries();
    let mut lines = Vec::new();
    let Some(entry) = entries.get((n as usize).wrapping_sub(1)) else {
        lines.push(alloc::format!("INSTALL: no disk {}", n));
        return lines;
    };
    let Some(source) = find_source(&entries) else {
        lines.push(String::from("INSTALL: no install source found"));
        return lines;
    };
    if source.id == entry.id {
        lines.push(String::from(
            "INSTALL: refusing to install onto the source disk",
        ));
        return lines;
    }
    let target = entry.id;
    lines.push(alloc::format!(
        "Installing from {} to {} ...",
        source.describe, entry.describe
    ));

    // Copy partition contents first, GPT last: an interrupted
    // install does not leave a bootable-looking broken disk.
    let mut dots = 0u64;
    let esp_sectors = source.esp.sectors();
    if let Err(msg) = copy_range(source.id, target, source.esp.first_lba, esp_sectors, &mut dots)
    {
        lines.push(msg);
        return lines;
    }
    if let Err(msg) = copy_range(
        source.id,
        target,
        INSTALL_CPM_LBA,
        CPM_DISK_SECTORS,
        &mut dots,
    ) {
        lines.push(msg);
        return lines;
    }
    crate::bdos_lock(|bdos| {
        bdos.console_output(b'\r');
        bdos.console_output(b'\n');
    });

    // Fresh GPT sized for the target disk.
    let gpt_sectors = build_gpt(
        entry.sectors512,
        source.disk_guid,
        &[source.esp, source.cpm],
        &["EFI System", "CPM64FS"],
    );
    for (lba, sector) in &gpt_sectors {
        if let Err(e) = storage::raw_write(target, *lba, sector) {
            lines.push(alloc::format!("INSTALL: GPT write failed ({:?})", e));
            return lines;
        }
    }
    storage::raw_flush(target);

    // Verify: GPT header parses and the CP/M magic is in place.
    let mut sector = [0u8; 512];
    let verified = storage::raw_read(target, 1, &mut sector).is_ok()
        && parse_gpt_header(&sector).is_some()
        && storage::raw_read(target, INSTALL_CPM_LBA, &mut sector).is_ok()
        && &sector[0..8] == b"CPM64FS\0";
    if !verified {
        lines.push(String::from(
            "INSTALL: verification failed - do not boot from that disk",
        ));
        return lines;
    }

    // Remount any drive letters backed by the target from the new
    // filesystem, so no stale directory writes into it.
    let letters: Vec<u8> = {
        let map = LETTER_RAW.lock();
        (0..26u8)
            .filter(|&l| matches!(map[l as usize], Some((id, _)) if id == target))
            .collect()
    };
    for letter in letters {
        let disk: Box<dyn Disk + Send> = match target {
            RawId::Usb { slot, lun } => {
                let device = crate::usb::known_storage()
                    .into_iter()
                    .find(|d| d.slot_id == slot && d.lun == lun);
                match device {
                    Some(device) => Box::new(UsbDiskAdapter {
                        device,
                        base_lba512: INSTALL_CPM_LBA,
                        sectors: CPM_DISK_SECTORS,
                    }),
                    None => continue,
                }
            }
            id => Box::new(InternalDiskAdapter {
                id,
                base_lba512: INSTALL_CPM_LBA,
                sectors: CPM_DISK_SECTORS,
            }),
        };
        let disk: &'static mut (dyn Disk + Send) = Box::leak(disk);
        let fs = CpmFs::new(disk);
        let label: &'static str =
            Box::leak(alloc::format!("install image, {}", entry.describe).into_boxed_str());
        crate::bdos_lock(|bdos| {
            bdos.mount_drive(letter, fs, entry.kind, label);
        });
        register_letter(letter, Some(target), true);
        lines.push(alloc::format!(
            "Drive {}: remounted from installed filesystem",
            (b'A' + letter) as char
        ));
    }

    lines.push(alloc::format!(
        "Installed on {}. Remove the stick, reboot, and pick that",
        entry.describe
    ));
    lines.push(String::from(
        "disk in the firmware boot menu (Secure Boot off).",
    ));
    lines
}

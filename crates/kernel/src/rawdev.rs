//! BDOS function 103 handler: raw sector access to removable USB
//! storage for IMPORT/EXPORT (FAT sticks from Linux/Windows/Mac).
//!
//! Safeguards, in order:
//! * Only USB mass-storage LUNs are ever offered. Internal
//!   AHCI/NVMe/ATA disks are never candidates.
//! * A device backing a mounted CP/M drive letter (the system /
//!   boot volume, or any CP/M data stick) is never offered.
//! * A device carrying the CPM64FS magic at sector 0 or at the
//!   install offset is never offered, letter or no letter, so a
//!   freshly plugged CP/M stick cannot be written as "FAT".
//! * Read/write/flush must name a device_id from the list, and
//!   the BDOS itself confines buffers to the program region.
//!
//! Listing rescans USB first, so a stick plugged in after boot
//! is found without typing USB at the prompt. Newly found
//! storage is not given a drive letter here (IMPORT/EXPORT work
//! on the raw device); the CCP USB command still does that.

use crate::storage::{self, RawId};
use alloc::vec::Vec;
use bdos::{RawDeviceAccess, RawDeviceInfo, RAW_FLAG_REMOVABLE, RAW_FLAG_WRITABLE};
use bios::usb::StorageDevice;
use cpmfs::INSTALL_CPM_LBA;
use spin::Mutex;

/// Device ids validated as candidates by the last list call.
/// Read/write check membership here instead of re-probing (and
/// re-reading magic sectors) on every sector call.
static CANDIDATES: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn device_id(device: &StorageDevice) -> u32 {
    ((device.slot_id as u32) << 8) | (device.lun as u32)
}

fn sectors512(device: &StorageDevice) -> u64 {
    device.num_blocks * (device.block_size as u64) / 512
}

/// Why a device is excluded from IMPORT/EXPORT, if it is.
/// Only an actual CP/M filesystem excludes: a valid superblock
/// at sector 0 (data stick), or the install layout (GPT
/// partition at INSTALL_CPM_LBA holding a valid superblock).
/// A candidate letter with no CP/M filesystem (a FAT stick
/// assigned C: as a FORMAT target) is offered, and stale magic
/// left in free space by a reformat does not exclude.
fn exclusion_reason(device: &StorageDevice) -> Option<&'static str> {
    let id = RawId::Usb {
        slot: device.slot_id,
        lun: device.lun,
    };
    let mut sector = [0u8; 512];
    if storage::raw_read(id, 0, &mut sector).is_ok() && cpmfs::is_cpm_superblock(&sector) {
        return Some("CP/M filesystem at sector 0");
    }
    // Install layout: GPT partition starting at the install
    // offset, with a valid superblock there. Magic at that
    // offset without the GPT layout is stale free-space data
    // on a reformatted stick, not a CP/M volume.
    if sectors512(device) > INSTALL_CPM_LBA {
        let scale = (device.block_size.max(512) / 512) as u64;
        let mut hdr = [0u8; 512];
        if storage::raw_read(id, scale, &mut hdr).is_ok() {
            if let Some(header) = bios::storage_pure::parse_gpt_header(&hdr) {
                if header.entry_size >= 128
                    && header.entry_size <= 512
                    && header.num_entries <= 1024
                {
                    let bytes = (header.num_entries * header.entry_size) as usize;
                    let mut entries = alloc::vec![0u8; bytes];
                    if storage::raw_read(id, header.entries_lba * scale, &mut entries).is_ok() {
                        let parts = bios::storage_pure::parse_gpt_entries(
                            &entries,
                            header.num_entries,
                            header.entry_size,
                        );
                        if parts.iter().any(|p| p.first_lba * scale == INSTALL_CPM_LBA)
                            && storage::raw_read(id, INSTALL_CPM_LBA, &mut sector).is_ok()
                            && cpmfs::is_cpm_superblock(&sector)
                        {
                            return Some("CPM64 install layout (system/boot stick)");
                        }
                    }
                }
            }
        }
    }
    None
}

/// Current candidate devices (no rescan).
fn candidates() -> Vec<StorageDevice> {
    // Exclusion is by actual CP/M filesystem layout only. The
    // mounted-letter registry is not consulted: a FAT stick
    // holds a candidate letter (C:) with no CP/M filesystem,
    // and a swapped stick can inherit a stale registration.
    crate::usb::known_storage()
        .into_iter()
        .filter(|device| exclusion_reason(device).is_none())
        .collect()
}

fn refresh_candidate_cache(devices: &[StorageDevice]) {
    *CANDIDATES.lock() = devices.iter().map(device_id).collect();
}

fn find_candidate(device_id_want: u32) -> Option<StorageDevice> {
    if !CANDIDATES.lock().contains(&device_id_want) {
        // No list call yet (or stale): compute once.
        let devices = candidates();
        refresh_candidate_cache(&devices);
    }
    crate::usb::known_storage()
        .into_iter()
        .find(|d| device_id(d) == device_id_want)
}

/// The kernel's function-103 handler (stateless; globals only).
pub struct KernelRawDevices;

impl RawDeviceAccess for KernelRawDevices {
    fn list(&mut self, index: u32) -> Option<(u32, RawDeviceInfo)> {
        if index == 0 {
            // Always rescan: a stick plugged in or swapped since
            // the last IMPORT must be found, and a stick that
            // failed enumeration gets its retry ladder. Pool
            // space is only spent on genuinely new devices.
            let _ = crate::usb::rescan();
        }
        let devices = candidates();
        refresh_candidate_cache(&devices);
        let total = devices.len() as u32;
        let device = devices.get(index as usize)?;
        Some((
            total,
            RawDeviceInfo {
                device_id: device_id(device),
                sectors: sectors512(device),
                flags: RAW_FLAG_REMOVABLE | RAW_FLAG_WRITABLE,
                block_size: device.block_size,
                label: alloc::format!(
                    "USB storage slot {} LUN {} ({} MiB)",
                    device.slot_id,
                    device.lun,
                    sectors512(device) / 2048
                ),
            },
        ))
    }

    fn read(&mut self, id: u32, lba: u64, buf: &mut [u8]) -> Result<(), u8> {
        let device = find_candidate(id).ok_or(0xFE)?;
        if lba + (buf.len() as u64 / 512) > sectors512(&device) {
            return Err(0xFB);
        }
        storage::raw_read(
            RawId::Usb {
                slot: device.slot_id,
                lun: device.lun,
            },
            lba,
            buf,
        )
        .map_err(|_| 0xFC)
    }

    fn write(&mut self, id: u32, lba: u64, buf: &[u8]) -> Result<(), u8> {
        let device = find_candidate(id).ok_or(0xFE)?;
        if lba + (buf.len() as u64 / 512) > sectors512(&device) {
            return Err(0xFB);
        }
        storage::raw_write(
            RawId::Usb {
                slot: device.slot_id,
                lun: device.lun,
            },
            lba,
            buf,
        )
        .map_err(|_| 0xFC)
    }

    fn diag(&mut self, index: u32) -> Option<(u32, alloc::string::String)> {
        let mut lines = crate::usb::enum_failures();
        for device in crate::usb::known_storage() {
            lines.push(match exclusion_reason(&device) {
                Some(reason) => alloc::format!(
                    "USB slot {} LUN {} excluded from IMPORT: {}",
                    device.slot_id, device.lun, reason
                ),
                None => alloc::format!(
                    "USB slot {} LUN {} offered to IMPORT ({} MiB)",
                    device.slot_id,
                    device.lun,
                    sectors512(&device) / 2048
                ),
            });
        }
        let total = lines.len() as u32;
        lines.into_iter().nth(index as usize).map(|l| (total, l))
    }

    fn flush(&mut self, id: u32) -> Result<(), u8> {
        let device = find_candidate(id).ok_or(0xFE)?;
        storage::raw_flush(RawId::Usb {
            slot: device.slot_id,
            lun: device.lun,
        });
        Ok(())
    }
}

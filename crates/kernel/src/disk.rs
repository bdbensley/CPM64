//! Disk layer: adapters that make the bios ATA driver and USB mass
//! storage look like a [`cpmfs::Disk`], the boot-time drive-table
//! population, and the RAM-disk fallbacks (seeded from the full
//! embedded CP/M disk image).
//!
//! Drive letters are always ordinary A:-Z: (there are no special
//! USB drive names in CPM64). Assignment at boot, in order:
//!
//! * Mountable CP/M filesystems are collected in priority order:
//!   ATA candidates first (below), then internal AHCI/NVMe disks,
//!   then USB storage LUNs in enumeration order (CP/M filesystem
//!   at sector 0, else at the install offset `INSTALL_CPM_LBA` —
//!   the boot stick case, which makes the boot stick itself
//!   persistent storage). An installed internal disk therefore
//!   wins A: over the boot stick, which takes the next letter.
//! * **A:** is the first mountable filesystem, else the embedded
//!   RAM disk. **B:** is the next mountable filesystem, else a RAM
//!   disk (copy of the embedded image, or blank if A: already is
//!   the embedded image). **C:** onward are the remaining mountable
//!   filesystems, then any internal/USB storage with no CP/M
//!   filesystem yet (so `FORMAT C:` has a target; selecting such a
//!   drive fails to log in until formatted).
//!
//! ATA candidates, probed in order:
//! 1. ATA drive 1 (primary slave), sector 0 — the two-drive QEMU
//!    setup (`disk/boot.img` + `disk/cpm.img`).
//! 2. ATA drive 0 (primary master), sector 0 — a bare CP/M image
//!    attached as the only drive.
//! 3. ATA drive 0 at `INSTALL_CPM_LBA` — the single install image.
//! 4. ATA drive 1 at `INSTALL_CPM_LBA` — same, on the slave.
//!
//! The embedded RAM disk is the CP/M image compiled into the kernel
//! (`include_bytes!`), so any UEFI machine can boot and run even
//! with no usable disk at all. Volatile: writes are lost on reboot.

use crate::storage::{InternalDisk, InternalDiskAdapter, RawId};
use crate::usb::UsbDiskAdapter;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use bdos::DriveKind;
use bios::usb::StorageDevice;
use bios::AtaDisk;
use cpmfs::{CpmFs, Disk, DiskError, OffsetDisk, RamDisk, DISK_SIZE, INSTALL_CPM_LBA};

/// The CP/M disk image is 8 MiB = 16384 sectors.
pub const CPM_DISK_SECTORS: u64 = DISK_SIZE / 512;

/// Adapter: bios `AtaDisk` -> cpmfs `Disk`.
///
/// Note: this adapter deliberately does NOT clamp the LBA to the
/// CP/M disk size. It is also used underneath `OffsetDisk` for the
/// install image, where the filesystem lives at
/// `INSTALL_CPM_LBA` (262144) on a much larger disk — a clamp here
/// would reject those sectors. Out-of-range LBAs fail at the drive
/// itself (ATA error), and the filesystem only ever addresses sectors
/// inside its own layout, so nothing here can read past the disk.
pub struct AtaDiskAdapter {
    ata: AtaDisk,
}

impl AtaDiskAdapter {
    pub fn new(ata: AtaDisk) -> Self {
        Self { ata }
    }
}

impl Disk for AtaDiskAdapter {
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), DiskError> {
        self.ata
            .read_sector(lba as u32, buf)
            .map_err(|_| DiskError::Io)
    }

    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), DiskError> {
        self.ata
            .write_sector(lba as u32, buf)
            .map_err(|_| DiskError::Io)
    }

    fn num_sectors(&self) -> u64 {
        CPM_DISK_SECTORS
    }
}

/// Where the mounted disk came from (for the boot message).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DiskSource {
    /// ATA primary slave, CP/M filesystem at sector 0.
    AtaDrive1,
    /// ATA primary master, CP/M filesystem at sector 0.
    AtaDrive0,
    /// ATA primary master, CP/M filesystem at `INSTALL_CPM_LBA`
    /// (single install image).
    AtaDrive0Install,
    /// ATA primary slave, CP/M filesystem at `INSTALL_CPM_LBA`.
    AtaDrive1Install,
    /// Embedded image, used as a RAM disk (volatile).
    RamEmbedded,
    /// Freshly formatted blank RAM disk (volatile). Used for B:
    /// when A: already is the embedded image.
    RamBlank,
    /// USB mass storage, CP/M filesystem at sector 0 (data stick).
    Usb { slot: u8, lun: u8 },
    /// USB mass storage, CP/M filesystem at `INSTALL_CPM_LBA`
    /// (the boot/install stick — persistent).
    UsbInstall { slot: u8, lun: u8 },
    /// USB mass storage with no CP/M filesystem yet (FORMAT target).
    UsbUnformatted { slot: u8, lun: u8 },
    /// Internal AHCI/NVMe disk, CP/M filesystem at sector 0.
    Internal { kind: DriveKind },
    /// Internal AHCI/NVMe disk, CP/M filesystem at
    /// `INSTALL_CPM_LBA` (installed system disk).
    InternalInstall { kind: DriveKind },
    /// Internal disk with no CP/M filesystem yet (FORMAT target;
    /// FORMAT erases the start of the disk).
    InternalUnformatted { kind: DriveKind },
}

impl DiskSource {
    /// One-line boot message for this source as drive A:
    /// (without trailing CRLF).
    pub fn message(&self) -> String {
        match self {
            DiskSource::AtaDrive1 => {
                String::from("Disk: ATA CP/M filesystem found (drive A:)")
            }
            DiskSource::AtaDrive0 => {
                String::from("Disk: ATA CP/M filesystem found on ATA drive 0 (drive A:)")
            }
            DiskSource::AtaDrive0Install => String::from(
                "Disk: ATA CP/M filesystem found on install image, ATA drive 0 (drive A:)",
            ),
            DiskSource::AtaDrive1Install => String::from(
                "Disk: ATA CP/M filesystem found on install image, ATA drive 1 (drive A:)",
            ),
            DiskSource::RamEmbedded => String::from(
                "Disk: no CP/M filesystem on ATA, internal disk, or USB; using embedded RAM disk (changes lost on reboot)",
            ),
            DiskSource::RamBlank => {
                String::from("Disk: blank RAM disk (changes lost on reboot)")
            }
            DiskSource::Usb { .. } => {
                String::from("Disk: USB CP/M filesystem found (drive A:)")
            }
            DiskSource::UsbInstall { .. } => String::from(
                "Disk: USB CP/M filesystem found on install image (drive A:)",
            ),
            DiskSource::UsbUnformatted { .. } => {
                String::from("Disk: USB storage without CP/M filesystem (drive A:)")
            }
            DiskSource::Internal { kind } => alloc::format!(
                "Disk: {} CP/M filesystem found (drive A:)",
                kind.label()
            ),
            DiskSource::InternalInstall { kind } => alloc::format!(
                "Disk: {} CP/M filesystem found on install image (drive A:)",
                kind.label()
            ),
            DiskSource::InternalUnformatted { kind } => alloc::format!(
                "Disk: {} without CP/M filesystem (drive A:)",
                kind.label()
            ),
        }
    }

    /// Short label for the drive table / DRIVES listing.
    pub fn label(&self) -> String {
        match self {
            DiskSource::AtaDrive1 => String::from("ATA drive 1"),
            DiskSource::AtaDrive0 => String::from("ATA drive 0"),
            DiskSource::AtaDrive0Install => String::from("install image, ATA drive 0"),
            DiskSource::AtaDrive1Install => String::from("install image, ATA drive 1"),
            DiskSource::RamEmbedded => String::from("embedded RAM disk"),
            DiskSource::RamBlank => String::from("blank RAM disk"),
            DiskSource::Usb { slot, lun } => {
                alloc::format!("USB storage slot {} LUN {}", slot, lun)
            }
            DiskSource::UsbInstall { slot, lun } => {
                alloc::format!("install image, USB storage slot {} LUN {}", slot, lun)
            }
            DiskSource::UsbUnformatted { slot, lun } => alloc::format!(
                "USB storage slot {} LUN {} (no CP/M filesystem - FORMAT to use)",
                slot,
                lun
            ),
            // Internal labels carry the model string; BootDrive
            // overrides label() with the full description.
            DiskSource::Internal { kind } => alloc::format!("{} disk", kind.label()),
            DiskSource::InternalInstall { kind } => {
                alloc::format!("install image, {} disk", kind.label())
            }
            DiskSource::InternalUnformatted { kind } => alloc::format!(
                "{} disk (no CP/M filesystem - FORMAT to use)",
                kind.label()
            ),
        }
    }

    /// Drive-table kind for this source.
    pub fn kind(&self) -> DriveKind {
        match self {
            DiskSource::AtaDrive1 | DiskSource::AtaDrive0 => DriveKind::Ata,
            DiskSource::AtaDrive0Install | DiskSource::AtaDrive1Install => {
                DriveKind::Partition
            }
            DiskSource::RamEmbedded | DiskSource::RamBlank => DriveKind::Ram,
            DiskSource::Usb { .. }
            | DiskSource::UsbInstall { .. }
            | DiskSource::UsbUnformatted { .. } => DriveKind::Usb,
            DiskSource::Internal { kind }
            | DiskSource::InternalInstall { kind }
            | DiskSource::InternalUnformatted { kind } => *kind,
        }
    }
}

/// Try one ATA candidate: `drive` (0 = master, 1 = slave) with the
/// CP/M filesystem at `base_lba` on that drive. Returns the mounted
/// disk on success, `None` if the drive is absent or has no valid
/// CP/M filesystem at that offset.
fn try_ata(drive: u8, base_lba: u64) -> Option<Box<dyn Disk + Send>> {
    let mut ata = AtaDisk::new(drive);
    if !ata.present() {
        return None;
    }
    let mut boxed: Box<dyn Disk + Send> = if base_lba == 0 {
        Box::new(AtaDiskAdapter::new(ata))
    } else {
        Box::new(OffsetDisk::new(
            AtaDiskAdapter::new(ata),
            base_lba,
            CPM_DISK_SECTORS,
        ))
    };
    let ok = {
        let mut fs = CpmFs::new(&mut *boxed);
        fs.mount().is_ok()
    };
    if ok {
        Some(boxed)
    } else {
        None
    }
}

/// The full CP/M disk image, compiled into the kernel. Built by
/// `tools/mkdisk` (`disk/cpm.img`) before the kernel compiles — see
/// `build.sh`. The RAM-disk fallback mounts this image in memory.
pub const CPM_IMG: &[u8] = include_bytes!("../../../disk/cpm.img");

/// Seed files for the RAM disk fallback-of-last-resort (used only if
/// the embedded image somehow fails to mount — e.g. a stale build).
pub const HELLO_TXT: &[u8] = b"Hello from drive A!\r\nThis is a sample text file for TYPE.\r\n";
pub const README_TXT: &[u8] = b"CPM64 -- native 64-bit CP/M\r\n\r\nThis disk was created by mkdisk.\r\nCommands: DIR, TYPE, ERA, REN, SAVE, USER, DRIVES, FORMAT, USB, INSTALL, B:, BYE\r\nPrograms: HELLO MEMINFO PIP STAT DUMP ED DEVICE (on disk images)\r\n";

/// The HELLO program flat binary, embedded in the kernel so the
/// fallback RAM disk can carry it. Built by build.sh before the kernel.
pub const HELLO_BIN: &[u8] = include_bytes!("../../../disk/hello.bin");

/// Create a RAM disk from the embedded CP/M image. If the image does
/// not mount (stale or corrupt build), fall back to formatting a fresh
/// RAM disk and seeding the three files, as before.
pub fn make_ram_disk() -> RamDisk {
    let mut ram = RamDisk::from_bytes(CPM_IMG.to_vec());
    let ok = {
        let mut fs = CpmFs::new(&mut ram);
        fs.mount().is_ok()
    };
    if ok {
        return ram;
    }
    // Fallback: fresh format + seed files.
    let mut ram = RamDisk::new(DISK_SIZE as usize);
    {
        let mut fs = CpmFs::new(&mut ram);
        fs.format().expect("RAM disk format failed");
        fs.mount().expect("RAM disk mount failed");
        fs.write("HELLO.TXT", 0, HELLO_TXT)
            .expect("seed HELLO.TXT failed");
        fs.write("README.TXT", 0, README_TXT)
            .expect("seed README.TXT failed");
        fs.write("HELLO", 0, HELLO_BIN).expect("seed HELLO failed");
    }
    ram
}

/// Create a blank RAM disk: freshly formatted, with one seed file
/// explaining itself. Used for B: when A: is the embedded image.
pub fn make_blank_ram_disk() -> RamDisk {
    let mut ram = RamDisk::new(DISK_SIZE as usize);
    {
        let mut fs = CpmFs::new(&mut ram);
        fs.format().expect("blank RAM disk format failed");
        fs.mount().expect("blank RAM disk mount failed");
        fs.write(
            "BDRIVE.TXT",
            0,
            b"Drive B: is a RAM disk.\r\nFiles saved here are lost on reboot.\r\n",
        )
        .expect("seed BDRIVE.TXT failed");
    }
    ram
}

/// One drive to install in the BDOS drive table.
pub struct BootDrive {
    pub disk: Box<dyn Disk + Send>,
    pub source: DiskSource,
    /// Full label for DRIVES/boot lines (model strings included).
    pub label: String,
    /// Raw disk backing this letter, if the installer can address
    /// it (AHCI/NVMe/USB; ATA PIO drives are not raw-addressable).
    pub raw: Option<RawId>,
}

impl BootDrive {
    fn new(disk: Box<dyn Disk + Send>, source: DiskSource) -> Self {
        let label = source.label();
        BootDrive {
            disk,
            source,
            label,
            raw: None,
        }
    }
}

/// Try one USB storage LUN: CP/M filesystem at sector 0 first
/// (data stick), then at the install offset (boot stick). Returns
/// the boot drive and whether it mounted.
fn try_usb(device: &StorageDevice) -> (BootDrive, bool) {
    let total512 = device.num_blocks * (device.block_size as u64) / 512;
    for (base, source) in [
        (
            0u64,
            DiskSource::Usb {
                slot: device.slot_id,
                lun: device.lun,
            },
        ),
        (
            INSTALL_CPM_LBA,
            DiskSource::UsbInstall {
                slot: device.slot_id,
                lun: device.lun,
            },
        ),
    ] {
        if total512 < base + CPM_DISK_SECTORS {
            continue;
        }
        let mut boxed: Box<dyn Disk + Send> = Box::new(UsbDiskAdapter {
            device: *device,
            base_lba512: base,
            sectors: CPM_DISK_SECTORS,
        });
        let ok = {
            let mut fs = CpmFs::new(&mut *boxed);
            fs.mount().is_ok()
        };
        if ok {
            let mut boot = BootDrive::new(boxed, source);
            boot.raw = Some(RawId::Usb {
                slot: device.slot_id,
                lun: device.lun,
            });
            return (boot, true);
        }
    }
    // No CP/M filesystem: still assign a letter (FORMAT target),
    // windowed at sector 0.
    let mut boot = BootDrive::new(
        Box::new(UsbDiskAdapter {
            device: *device,
            base_lba512: 0,
            sectors: CPM_DISK_SECTORS.min(total512),
        }),
        DiskSource::UsbUnformatted {
            slot: device.slot_id,
            lun: device.lun,
        },
    );
    boot.raw = Some(RawId::Usb {
        slot: device.slot_id,
        lun: device.lun,
    });
    (boot, false)
}

/// As [`usb_boot_drive`], also reporting whether a CP/M
/// filesystem mounted (false = FORMAT/IMPORT-EXPORT candidate).
pub fn usb_boot_drive_mounted(device: &StorageDevice) -> (BootDrive, bool) {
    try_usb(device)
}

/// Try one internal disk: CP/M filesystem at sector 0 first
/// (data disk), then at the install offset (installed system
/// disk). Returns the boot drive and whether it mounted.
fn try_internal(disk: &InternalDisk) -> (BootDrive, bool) {
    let kind = disk.kind();
    for (base, source) in [
        (0u64, DiskSource::Internal { kind }),
        (INSTALL_CPM_LBA, DiskSource::InternalInstall { kind }),
    ] {
        if disk.sectors512() < base + CPM_DISK_SECTORS {
            continue;
        }
        let mut boxed: Box<dyn Disk + Send> = Box::new(InternalDiskAdapter {
            id: disk.raw_id(),
            base_lba512: base,
            sectors: CPM_DISK_SECTORS,
        });
        let ok = {
            let mut fs = CpmFs::new(&mut *boxed);
            fs.mount().is_ok()
        };
        if ok {
            let mut boot = BootDrive::new(boxed, source);
            boot.label = if base == 0 {
                disk.describe()
            } else {
                alloc::format!("install image, {}", disk.describe())
            };
            boot.raw = Some(disk.raw_id());
            return (boot, true);
        }
    }
    let mut boot = BootDrive::new(
        Box::new(InternalDiskAdapter {
            id: disk.raw_id(),
            base_lba512: 0,
            sectors: CPM_DISK_SECTORS.min(disk.sectors512()),
        }),
        DiskSource::InternalUnformatted { kind },
    );
    boot.label = alloc::format!(
        "{} (no CP/M filesystem - FORMAT erases disk start)",
        disk.describe()
    );
    boot.raw = Some(disk.raw_id());
    (boot, false)
}

/// Populate the drive table. Returns (letter, drive) pairs with
/// 0-based letters; A: and B: are always present (see module docs
/// for the assignment rules).
pub fn select_drives(
    usb_storage: &[StorageDevice],
    internal: &[InternalDisk],
) -> Vec<(u8, BootDrive)> {
    // Mountable filesystems in priority order: ATA, then USB.
    let candidates: [(u8, u64, DiskSource); 4] = [
        (1, 0, DiskSource::AtaDrive1),
        (0, 0, DiskSource::AtaDrive0),
        (0, INSTALL_CPM_LBA, DiskSource::AtaDrive0Install),
        (1, INSTALL_CPM_LBA, DiskSource::AtaDrive1Install),
    ];
    let mut mountable: Vec<BootDrive> = Vec::new();
    let mut seen_ata: Vec<(u8, u64)> = Vec::new();
    for (drive, base_lba, source) in candidates {
        if seen_ata.contains(&(drive, base_lba)) {
            continue;
        }
        if let Some(disk) = try_ata(drive, base_lba) {
            seen_ata.push((drive, base_lba));
            mountable.push(BootDrive::new(disk, source));
        }
    }
    let mut unformatted: Vec<BootDrive> = Vec::new();
    for disk in internal {
        let (boot, mounted) = try_internal(disk);
        if mounted {
            mountable.push(boot);
        } else {
            unformatted.push(boot);
        }
    }
    for device in usb_storage {
        let (boot, mounted) = try_usb(device);
        if mounted {
            mountable.push(boot);
        } else {
            unformatted.push(boot);
        }
    }

    let mut result: Vec<(u8, BootDrive)> = Vec::new();
    let mut next_letter = 0u8;
    let mut push = |result: &mut Vec<(u8, BootDrive)>, boot: BootDrive| {
        if next_letter < 26 {
            result.push((next_letter, boot));
            next_letter += 1;
        }
    };

    // A: first mountable, else embedded RAM disk.
    let a_is_embedded = mountable.is_empty();
    if mountable.is_empty() {
        push(
            &mut result,
            BootDrive::new(Box::new(make_ram_disk()), DiskSource::RamEmbedded),
        );
    } else {
        push(&mut result, mountable.remove(0));
    }
    // B: next mountable, else RAM (embedded copy, or blank when A:
    // already is the embedded image).
    if mountable.is_empty() {
        if a_is_embedded {
            push(
                &mut result,
                BootDrive::new(Box::new(make_blank_ram_disk()), DiskSource::RamBlank),
            );
        } else {
            push(
                &mut result,
                BootDrive::new(Box::new(make_ram_disk()), DiskSource::RamEmbedded),
            );
        }
    } else {
        push(&mut result, mountable.remove(0));
    }
    // C: onward: remaining mountable, then unformatted internal/USB.
    for boot in mountable {
        push(&mut result, boot);
    }
    for boot in unformatted {
        push(&mut result, boot);
    }
    result
}

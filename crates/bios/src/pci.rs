//! Minimal PCI configuration-space access via the legacy I/O ports
//! (0xCF8 address / 0xCFC data), enough to find the controllers we
//! drive (xHCI, AHCI, NVMe), size and enable their MMIO BARs, and
//! turn on bus mastering.
//!
//! The legacy mechanism still works on essentially all x86 laptops
//! for the functions we need (the xHCI controller lives on bus 0 on
//! almost every machine; we scan all buses anyway). ECAM/MMCONFIG is
//! not used: it needs the ACPI MCFG table, which this kernel does
//! not parse.

use x86_64::instructions::port::Port;

const CONFIG_ADDRESS: u16 = 0xCF8;
const CONFIG_DATA: u16 = 0xCFC;

/// A PCI function address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciAddress {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl PciAddress {
    fn config_address(&self, offset: u8) -> u32 {
        0x8000_0000
            | ((self.bus as u32) << 16)
            | ((self.device as u32) << 11)
            | ((self.function as u32) << 8)
            | ((offset as u32) & 0xFC)
    }

    pub fn read32(&self, offset: u8) -> u32 {
        unsafe {
            Port::<u32>::new(CONFIG_ADDRESS).write(self.config_address(offset));
            Port::<u32>::new(CONFIG_DATA).read()
        }
    }

    pub fn write32(&self, offset: u8, value: u32) {
        unsafe {
            Port::<u32>::new(CONFIG_ADDRESS).write(self.config_address(offset));
            Port::<u32>::new(CONFIG_DATA).write(value);
        }
    }

    pub fn vendor_id(&self) -> u16 {
        (self.read32(0x00) & 0xFFFF) as u16
    }

    pub fn device_id(&self) -> u16 {
        (self.read32(0x00) >> 16) as u16
    }

    /// (class, subclass, programming interface) from offset 0x08.
    pub fn class_codes(&self) -> (u8, u8, u8) {
        let v = self.read32(0x08);
        (
            (v >> 24) as u8,
            (v >> 16) as u8,
            (v >> 8) as u8,
        )
    }

    pub fn header_type(&self) -> u8 {
        (self.read32(0x0C) >> 16) as u8
    }

    /// Enable memory-space decoding and bus mastering (required for
    /// MMIO register access and DMA). Interrupt-disable is left as
    /// firmware set it: this driver polls, it never takes IRQs.
    pub fn enable_mmio_and_bus_master(&self) {
        let cmd = self.read32(0x04);
        // Bits 1 (memory space) and 2 (bus master) of the low word.
        self.write32(0x04, cmd | 0x0000_0006);
    }

    /// Read BAR0 (and BAR1 if it is a 64-bit BAR), returning
    /// (physical base address, size in bytes). See [`Self::bar_mmio`].
    pub fn bar0_mmio(&self) -> Option<(u64, u64)> {
        self.bar_mmio(0)
    }

    /// Read BAR `index` (0-5, plus the next BAR if it is a 64-bit
    /// BAR), returning (physical base address, size in bytes). Size
    /// is probed the standard way: write all-ones, read back the
    /// mask, restore. Returns None if the BAR is not a memory BAR.
    /// AHCI's ABAR is BAR5; xHCI and NVMe use BAR0.
    pub fn bar_mmio(&self, index: u8) -> Option<(u64, u64)> {
        if index > 5 {
            return None;
        }
        let off = 0x10 + index * 4;
        let bar0 = self.read32(off);
        if bar0 & 0x1 != 0 {
            return None; // I/O BAR, not memory.
        }
        let is_64 = (bar0 >> 1) & 0x3 == 0x2;
        let bar1 = if is_64 { self.read32(off + 4) } else { 0 };

        // Probe size. Disable memory decoding while probing so the
        // all-ones address does not alias real memory.
        let cmd = self.read32(0x04);
        self.write32(0x04, cmd & !0x0000_0002);
        self.write32(off, 0xFFFF_FFFF);
        let mask0 = self.read32(off);
        let mask1 = if is_64 {
            self.write32(off + 4, 0xFFFF_FFFF);
            self.read32(off + 4)
        } else {
            0
        };
        self.write32(off, bar0);
        if is_64 {
            self.write32(off + 4, bar1);
        }
        self.write32(0x04, cmd);

        let base = ((bar1 as u64) << 32) | ((bar0 & 0xFFFF_FFF0) as u64);
        let mask = ((mask1 as u64) << 32) | ((mask0 & 0xFFFF_FFF0) as u64);
        if mask == 0 {
            return None;
        }
        let size = (!mask).wrapping_add(1);
        Some((base, size))
    }
}

/// Find the first PCI function with the given class codes
/// (class, subclass, programming interface), scanning all buses.
pub fn find_by_class(class: u8, subclass: u8, prog_if: u8) -> Option<PciAddress> {
    for bus in 0..=255u16 {
        for device in 0..32u8 {
            let addr0 = PciAddress {
                bus: bus as u8,
                device,
                function: 0,
            };
            if addr0.vendor_id() == 0xFFFF {
                continue;
            }
            let multifunction = addr0.header_type() & 0x80 != 0;
            let functions = if multifunction { 8 } else { 1 };
            for function in 0..functions {
                let addr = PciAddress {
                    bus: bus as u8,
                    device,
                    function,
                };
                if addr.vendor_id() == 0xFFFF {
                    continue;
                }
                if addr.class_codes() == (class, subclass, prog_if) {
                    return Some(addr);
                }
            }
        }
    }
    None
}

/// Find the first xHCI host controller (class 0x0C serial bus,
/// subclass 0x03 USB, programming interface 0x30 xHCI).
///
/// Modern laptops have exactly one and it is xHCI-only (no UHCI /
/// EHCI companion), which is why this driver targets xHCI. If a
/// machine somehow has several, only the first is used.
pub fn find_xhci() -> Option<PciAddress> {
    find_by_class(0x0C, 0x03, 0x30)
}

/// Find the first AHCI SATA controller (class 0x01 mass storage,
/// subclass 0x06 SATA, programming interface 0x01 AHCI). RAID/VMD
/// mode controllers report different class codes and are not found
/// here — the firmware must be in AHCI (or NVMe) mode.
pub fn find_ahci() -> Option<PciAddress> {
    find_by_class(0x01, 0x06, 0x01)
}

/// Find the first NVMe controller (class 0x01 mass storage,
/// subclass 0x08 non-volatile memory, programming interface 0x02
/// NVMe).
pub fn find_nvme() -> Option<PciAddress> {
    find_by_class(0x01, 0x08, 0x02)
}

/// The controllers this OS drives, found in one bus scan (three
/// separate full scans would triple the port-I/O cost at boot).
#[derive(Clone, Copy, Debug, Default)]
pub struct Controllers {
    pub xhci: Option<PciAddress>,
    pub ahci: Option<PciAddress>,
    pub nvme: Option<PciAddress>,
}

/// Scan all buses once for xHCI (0C/03/30), AHCI (01/06/01), and
/// NVMe (01/08/02) controllers; first of each wins.
pub fn scan_controllers() -> Controllers {
    let mut found = Controllers::default();
    for bus in 0..=255u16 {
        // Most machines expose all three on bus 0; do not spend
        // thousands of absent-device config reads proving the
        // other 255 buses are empty once everything is found.
        if found.xhci.is_some() && found.ahci.is_some() && found.nvme.is_some() {
            break;
        }
        for device in 0..32u8 {
            let addr0 = PciAddress {
                bus: bus as u8,
                device,
                function: 0,
            };
            if addr0.vendor_id() == 0xFFFF {
                continue;
            }
            let multifunction = addr0.header_type() & 0x80 != 0;
            let functions = if multifunction { 8 } else { 1 };
            for function in 0..functions {
                let addr = PciAddress {
                    bus: bus as u8,
                    device,
                    function,
                };
                if addr.vendor_id() == 0xFFFF {
                    continue;
                }
                match addr.class_codes() {
                    (0x0C, 0x03, 0x30) if found.xhci.is_none() => found.xhci = Some(addr),
                    (0x01, 0x06, 0x01) if found.ahci.is_none() => found.ahci = Some(addr),
                    (0x01, 0x08, 0x02) if found.nvme.is_none() => found.nvme = Some(addr),
                    _ => {}
                }
            }
        }
    }
    found
}

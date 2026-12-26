//! MMIO BAR mapping helper shared by the DMA drivers (xHCI,
//! AHCI, NVMe). Each controller gets a fixed high-canonical
//! virtual window, far from the program region and the
//! physical-memory offset mapping.

use crate::memory::BootFrameAllocator;
use x86_64::structures::paging::{
    Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

/// Virtual windows for controller BARs (16 MiB max each).
pub const XHCI_MMIO_BASE: u64 = 0xFFFF_A000_0000_0000;
pub const AHCI_MMIO_BASE: u64 = 0xFFFF_A001_0000_0000;
pub const NVME_MMIO_BASE: u64 = 0xFFFF_A002_0000_0000;

/// Map a BAR (uncached) at `virt_base`. Returns false if mapping
/// fails (out of frames for page tables).
pub fn map_bar(
    mapper: &mut OffsetPageTable<'static>,
    frame_allocator: &mut BootFrameAllocator,
    virt_base: u64,
    bar_phys: u64,
    bar_size: u64,
) -> bool {
    let map_size = bar_size.clamp(4096, 16 * 1024 * 1024);
    let pages = (map_size as usize).div_ceil(4096);
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::WRITE_THROUGH;
    for i in 0..pages {
        let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(
            bar_phys + (i as u64) * 4096,
        ));
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(
            virt_base + (i as u64) * 4096,
        ));
        match unsafe { mapper.map_to(page, frame, flags, frame_allocator) } {
            Ok(flush) => flush.flush(),
            Err(_) => return false,
        }
    }
    true
}

//! Physically contiguous DMA memory handed over by the kernel,
//! shared by the polling DMA drivers (xHCI, AHCI, NVMe). Bump
//! allocator; allocations are zeroed and never freed (device
//! removal leaks its ring/buffer memory until reboot — documented
//! limitation, fine for a CP/M machine).

/// Physically contiguous DMA memory handed over by the kernel.
/// Bump allocator; allocations are zeroed and never freed.
pub struct DmaPool {
    phys_base: u64,
    virt_base: usize,
    size: usize,
    offset: usize,
}

impl DmaPool {
    pub fn new(phys_base: u64, virt_base: usize, size: usize) -> Self {
        Self {
            phys_base,
            virt_base,
            size,
            offset: 0,
        }
    }

    /// Allocate `size` bytes with `align` alignment.
    /// Returns (physical address, virtual pointer).
    pub fn alloc(&mut self, size: usize, align: usize) -> Option<(u64, *mut u8)> {
        let start = self.offset.div_ceil(align) * align;
        let end = start.checked_add(size)?;
        if end > self.size {
            return None;
        }
        self.offset = end;
        let virt = (self.virt_base + start) as *mut u8;
        unsafe {
            core::ptr::write_bytes(virt, 0, size);
        }
        Some((self.phys_base + start as u64, virt))
    }

    pub fn alloc_page(&mut self) -> Option<(u64, *mut u8)> {
        self.alloc(4096, 4096)
    }

    pub fn size(&self) -> usize { self.size }
    pub fn used(&self) -> usize { self.offset }
    pub fn remaining(&self) -> usize { self.size.saturating_sub(self.offset) }
}


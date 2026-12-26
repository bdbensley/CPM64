//! TSC-based busy-wait timing shared by the polling drivers
//! (xHCI, AHCI, NVMe). The kernel has no timer/interrupt setup, so
//! timeouts and settle delays spin on the timestamp counter.

/// Read the CPU timestamp counter.
pub fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack));
    }
    ((hi as u64) << 32) | lo as u64
}

/// Busy-wait roughly `ms` milliseconds. TSC frequency is unknown;
/// assuming ~3 GHz makes the real wait longer on slower parts,
/// which is the safe direction for device settle/reset times.
pub fn delay_ms(ms: u64) {
    let start = rdtsc();
    let ticks = ms.saturating_mul(3_000_000);
    while rdtsc().wrapping_sub(start) < ticks {
        core::hint::spin_loop();
    }
}

/// True if more than `ms` (at the same assumed 3 GHz) has elapsed
/// since `start` (a previous [`rdtsc`] value).
pub fn elapsed_ms(start: u64, ms: u64) -> bool {
    rdtsc().wrapping_sub(start) > ms.saturating_mul(3_000_000)
}

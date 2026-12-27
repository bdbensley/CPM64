//! Minimal ACPI power-off (S5) support.
//!
//! We parse just enough firmware tables to shut a real machine
//! down politely: RSDP -> RSDT/XSDT -> FADT (PM1 control blocks,
//! SMI command) + DSDT (`\_S5` sleep types). This is deliberately
//! not an AML interpreter; the `_S5` package is located by name
//! and its first two integer elements are decoded, which is the
//! shape every PC firmware uses.
//!
//! Safety model: every table is signature- and checksum-checked
//! and length-capped before use. If anything looks wrong we
//! return an error and the caller falls back to "safe to power
//! off" + halt. Physical table memory is reached through the
//! kernel's physical-memory offset mapping.

/// Why ACPI power-off could not be attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpiError {
    NoRsdp,
    BadTable,
    NoFadt,
    NoDsdt,
    NoS5,
    ReducedHardware,
}

/// Everything needed to enter S5.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerOff {
    pub pm1a_cnt: u32,
    pub pm1b_cnt: u32,
    pub smi_cmd: u32,
    pub acpi_enable: u8,
    pub slp_typ_a: u16,
    pub slp_typ_b: u16,
}

fn checksum_ok(bytes: &[u8]) -> bool {
    bytes.iter().fold(0u8, |a, &b| a.wrapping_add(b)) == 0
}
fn u16le(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(off)?, *b.get(off + 1)?]))
}
fn u32le(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes([
        *b.get(off)?,
        *b.get(off + 1)?,
        *b.get(off + 2)?,
        *b.get(off + 3)?,
    ]))
}
fn u64le(b: &[u8], off: usize) -> Option<u64> {
    let mut v = [0u8; 8];
    v.copy_from_slice(b.get(off..off + 8)?);
    Some(u64::from_le_bytes(v))
}

/// Validate an RSDP and return (revision, RSDT phys, XSDT phys).
pub fn parse_rsdp(b: &[u8]) -> Result<(u8, u32, u64), AcpiError> {
    if b.len() < 20 || &b[0..8] != b"RSD PTR " || !checksum_ok(&b[..20]) {
        return Err(AcpiError::BadTable);
    }
    let revision = b[15];
    let rsdt = u32le(b, 16).ok_or(AcpiError::BadTable)?;
    let mut xsdt = 0u64;
    if revision >= 2 {
        if b.len() < 36 {
            return Err(AcpiError::BadTable);
        }
        let len = u32le(b, 20).ok_or(AcpiError::BadTable)? as usize;
        if len < 36 || len > b.len() || !checksum_ok(&b[..len]) {
            return Err(AcpiError::BadTable);
        }
        xsdt = u64le(b, 24).ok_or(AcpiError::BadTable)?;
    }
    Ok((revision, rsdt, xsdt))
}

/// SDT header length, if signature matches and checksum passes.
pub fn sdt_len(b: &[u8], sig: &[u8; 4]) -> Option<usize> {
    if b.len() < 36 || &b[0..4] != sig {
        return None;
    }
    let len = u32le(b, 4)? as usize;
    if len < 36 || len > b.len() || !checksum_ok(&b[..len]) {
        return None;
    }
    Some(len)
}

/// Table pointers from an RSDT (4-byte) or XSDT (8-byte) body.
pub fn sdt_entries(b: &[u8], wide: bool) -> alloc::vec::Vec<u64> {
    let mut out = alloc::vec::Vec::new();
    let Some(len) = sdt_len(b, if wide { b"XSDT" } else { b"RSDT" }) else {
        return out;
    };
    let step = if wide { 8 } else { 4 };
    let mut off = 36;
    while off + step <= len {
        let v = if wide { u64le(b, off) } else { u32le(b, off).map(|v| v as u64) };
        if let Some(v) = v {
            if v != 0 {
                out.push(v);
            }
        }
        off += step;
    }
    out
}

/// FADT fields we need. Returns (power-off skeleton, DSDT phys).
pub fn parse_fadt(b: &[u8]) -> Result<(PowerOff, u64), AcpiError> {
    let len = sdt_len(b, b"FACP").ok_or(AcpiError::BadTable)?;
    if len < 116 {
        return Err(AcpiError::BadTable);
    }
    // HW_REDUCED_ACPI flag (FADT flags, bit 20): no PM1 registers.
    let flags = u32le(b, 112).ok_or(AcpiError::BadTable)?;
    if flags & (1 << 20) != 0 {
        return Err(AcpiError::ReducedHardware);
    }
    let mut dsdt = u32le(b, 40).ok_or(AcpiError::BadTable)? as u64;
    // X_DSDT (offset 140) wins when present.
    if len >= 148 {
        let x = u64le(b, 140).unwrap_or(0);
        if x != 0 {
            dsdt = x;
        }
    }
    // Prefer X_PM1a/b_CNT GAS (offsets 172/184) when I/O-space;
    // otherwise the legacy 32-bit fields (64/68).
    let gas_io = |off: usize| -> u32 {
        if len >= off + 12 && b[off] == 1 {
            // Address space 1 = system I/O.
            let addr = u64le(b, off + 4).unwrap_or(0);
            if addr <= 0xFFFF {
                return addr as u32;
            }
        }
        0
    };
    let mut pm1a = gas_io(172);
    if pm1a == 0 {
        pm1a = u32le(b, 64).ok_or(AcpiError::BadTable)?;
    }
    let mut pm1b = gas_io(184);
    if pm1b == 0 {
        pm1b = u32le(b, 68).unwrap_or(0);
    }
    if pm1a == 0 {
        return Err(AcpiError::BadTable);
    }
    Ok((
        PowerOff {
            pm1a_cnt: pm1a,
            pm1b_cnt: pm1b,
            smi_cmd: u32le(b, 48).unwrap_or(0),
            acpi_enable: *b.get(52).unwrap_or(&0),
            slp_typ_a: 0,
            slp_typ_b: 0,
        },
        dsdt,
    ))
}

/// Decode one AML integer at `i`; returns (value, next index).
fn aml_int(b: &[u8], i: usize) -> Option<(u64, usize)> {
    match *b.get(i)? {
        0x00 => Some((0, i + 1)),       // ZeroOp
        0x01 => Some((1, i + 1)),       // OneOp
        0x0A => Some((*b.get(i + 1)? as u64, i + 2)), // BytePrefix
        0x0B => Some((u16le(b, i + 1)? as u64, i + 3)), // WordPrefix
        0x0C => Some((u32le(b, i + 1)? as u64, i + 5)), // DWordPrefix
        0x0E => Some((u64le(b, i + 1)?, i + 9)), // QWordPrefix
        0xFF => Some((u64::MAX, i + 1)), // OnesOp
        _ => None,
    }
}

/// AML package length at `i`; returns (total length incl. the
/// length bytes, next index). Top two bits of the first byte say
/// how many length bytes follow.
fn aml_pkg_len(b: &[u8], i: usize) -> Option<(usize, usize)> {
    let first = *b.get(i)?;
    let extra = (first >> 6) as usize;
    if extra == 0 {
        return Some(((first & 0x3F) as usize, i + 1));
    }
    let mut len = (first & 0x0F) as usize;
    for k in 0..extra {
        len |= (*b.get(i + 1 + k)? as usize) << (4 + 8 * k);
    }
    Some((len, i + 1 + extra))
}

/// Find `\_S5` in DSDT AML and decode (SLP_TYPa, SLP_TYPb).
/// The name may appear as `_S5_` plain, or with a root/parent
/// prefix byte before it; the value must be a Package whose
/// first two elements are integers (extra elements ignored).
pub fn parse_s5(dsdt: &[u8]) -> Result<(u16, u16), AcpiError> {
    let len = sdt_len(dsdt, b"DSDT").ok_or(AcpiError::BadTable)?;
    let aml = &dsdt[36..len];
    let mut i = 0;
    while i + 4 <= aml.len() {
        if &aml[i..i + 4] == b"_S5_" {
            // Expect: PackageOp (0x12), PkgLength, NumElements,
            // then the integer elements.
            let mut j = i + 4;
            if aml.get(j) == Some(&0x12) {
                j += 1;
                if let Some((_pkg, after_len)) = aml_pkg_len(aml, j) {
                    j = after_len;
                    if let Some(&count) = aml.get(j) {
                        j += 1;
                        if count >= 2 {
                            if let Some((a, next)) = aml_int(aml, j) {
                                if let Some((bb, _)) = aml_int(aml, next) {
                                    if a <= 7 && bb <= 7 {
                                        return Ok((a as u16, bb as u16));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    Err(AcpiError::NoS5)
}

/// Read a physical table through the offset mapping, capped.
unsafe fn table<'a>(phys: u64, offset: u64, cap: usize) -> &'a [u8] {
    if phys == 0 {
        return &[];
    }
    let ptr = (phys + offset) as *const u8;
    // First read the declared length (SDT offset 4) when it is
    // plausible; RSDP is fixed-size, handled by the caller cap.
    let mut head = [0u8; 8];
    for (k, slot) in head.iter_mut().enumerate() {
        *slot = unsafe { core::ptr::read_volatile(ptr.add(k)) };
    }
    let declared = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
    let n = if declared >= 36 && declared <= cap { declared } else { cap };
    unsafe { core::slice::from_raw_parts(ptr, n) }
}

/// Locate everything needed for S5 from the RSDP physical address.
pub fn find_power_off(rsdp_phys: u64, phys_offset: u64) -> Result<PowerOff, AcpiError> {
    if rsdp_phys == 0 {
        return Err(AcpiError::NoRsdp);
    }
    let rsdp = unsafe { table(rsdp_phys, phys_offset, 36) };
    let (_rev, rsdt, xsdt) = parse_rsdp(rsdp)?;
    let (root, wide) = if xsdt != 0 { (xsdt, true) } else { (rsdt as u64, false) };
    if root == 0 {
        return Err(AcpiError::BadTable);
    }
    let root_bytes = unsafe { table(root, phys_offset, 64 * 1024) };
    for entry in sdt_entries(root_bytes, wide) {
        let head = unsafe { table(entry, phys_offset, 36) };
        if head.len() >= 4 && &head[0..4] == b"FACP" {
            let fadt = unsafe { table(entry, phys_offset, 1024) };
            let (mut po, dsdt_phys) = parse_fadt(fadt)?;
            if dsdt_phys == 0 {
                return Err(AcpiError::NoDsdt);
            }
            let dsdt = unsafe { table(dsdt_phys, phys_offset, 4 * 1024 * 1024) };
            let (a, b) = parse_s5(dsdt)?;
            po.slp_typ_a = a;
            po.slp_typ_b = b;
            return Ok(po);
        }
    }
    Err(AcpiError::NoFadt)
}

fn io_delay() {
    // Port 0x80 writes are the classic ~1us delay.
    unsafe {
        x86_64::instructions::port::Port::<u8>::new(0x80).write(0);
    }
}

/// Attempt ACPI S5. Returns only if the machine is still on
/// (firmware ignored us); caller then halts with a message.
pub fn power_off(po: &PowerOff) -> ! {
    use x86_64::instructions::port::Port;
    unsafe {
        // Enable ACPI mode if firmware left it off (SCI_EN bit 0).
        let mut pm1a: Port<u16> = Port::new(po.pm1a_cnt as u16);
        if pm1a.read() & 1 == 0 && po.smi_cmd != 0 && po.acpi_enable != 0 {
            Port::<u8>::new(po.smi_cmd as u16).write(po.acpi_enable);
            for _ in 0..3000 {
                if pm1a.read() & 1 != 0 {
                    break;
                }
                io_delay();
            }
        }
        // SLP_EN (bit 13) | SLP_TYP (bits 10-12).
        pm1a.write((po.slp_typ_a << 10) | (1 << 13));
        if po.pm1b_cnt != 0 {
            Port::<u16>::new(po.pm1b_cnt as u16)
                .write((po.slp_typ_b << 10) | (1 << 13));
        }
        // Give the chipset a moment; if we are still here the
        // caller prints the safe-to-power-off message and halts.
        for _ in 0..100_000 {
            io_delay();
        }
    }
    loop {
        x86_64::instructions::hlt();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    fn fix_checksum(b: &mut [u8]) {
        // SDT checksum byte is offset 9; RSDP handled separately.
        b[9] = 0;
        let sum = b.iter().fold(0u8, |a, &x| a.wrapping_add(x));
        b[9] = 0u8.wrapping_sub(sum);
    }
    fn sdt(sig: &[u8; 4], body_len: usize) -> Vec<u8> {
        let mut b = vec![0u8; 36 + body_len];
        b[0..4].copy_from_slice(sig);
        b[4..8].copy_from_slice(&((36 + body_len) as u32).to_le_bytes());
        b
    }

    #[test]
    fn rsdp_v2_and_entries() {
        let mut r = vec![0u8; 36];
        r[0..8].copy_from_slice(b"RSD PTR ");
        r[15] = 2;
        r[16..20].copy_from_slice(&0x1000u32.to_le_bytes());
        r[20..24].copy_from_slice(&36u32.to_le_bytes());
        r[24..32].copy_from_slice(&0x2000u64.to_le_bytes());
        r[8] = 0;
        let s = r[..20].iter().fold(0u8, |a, &x| a.wrapping_add(x));
        r[8] = 0u8.wrapping_sub(s);
        r[32] = 0;
        let s = r.iter().fold(0u8, |a, &x| a.wrapping_add(x));
        r[32] = 0u8.wrapping_sub(s);
        assert_eq!(parse_rsdp(&r), Ok((2, 0x1000, 0x2000)));

        let mut x = sdt(b"XSDT", 16);
        x[36..44].copy_from_slice(&0x3000u64.to_le_bytes());
        x[44..52].copy_from_slice(&0x4000u64.to_le_bytes());
        fix_checksum(&mut x);
        assert_eq!(sdt_entries(&x, true), vec![0x3000, 0x4000]);
    }

    #[test]
    fn fadt_and_s5_package() {
        let mut f = sdt(b"FACP", 220);
        f[40..44].copy_from_slice(&0x5000u32.to_le_bytes()); // DSDT
        f[48..52].copy_from_slice(&0xB2u32.to_le_bytes()); // SMI_CMD
        f[52] = 0xA0; // ACPI_ENABLE
        f[64..68].copy_from_slice(&0x404u32.to_le_bytes()); // PM1a_CNT
        f[68..72].copy_from_slice(&0x0u32.to_le_bytes());
        fix_checksum(&mut f);
        let (po, dsdt) = parse_fadt(&f).unwrap();
        assert_eq!(po.pm1a_cnt, 0x404);
        assert_eq!(po.smi_cmd, 0xB2);
        assert_eq!(dsdt, 0x5000);

        // DSDT AML: Name(_S5_, Package(){5,0}) in byte form:
        // 08 5F 53 35 5F 12 06 04 0A 05 00 00 00 (typical shape)
        let aml: [u8; 13] = [
            0x08, b'_', b'S', b'5', b'_', 0x12, 0x06, 0x04, 0x0A, 0x05, 0x00, 0x00, 0x00,
        ];
        let mut d = sdt(b"DSDT", aml.len());
        d[36..].copy_from_slice(&aml);
        fix_checksum(&mut d);
        assert_eq!(parse_s5(&d), Ok((5, 0)));
    }

    #[test]
    fn s5_word_and_multibyte_pkglen() {
        // Package with word ints and a 2-byte package length.
        let mut aml = vec![0x08, b'_', b'S', b'5', b'_', 0x12, 0x48, 0x01, 0x02];
        aml.extend_from_slice(&[0x0B, 0x07, 0x00, 0x0B, 0x07, 0x00]);
        let mut d = sdt(b"DSDT", aml.len());
        d[36..].copy_from_slice(&aml);
        fix_checksum(&mut d);
        assert_eq!(parse_s5(&d), Ok((7, 7)));
        // Garbage DSDT: no _S5.
        let mut d2 = sdt(b"DSDT", 4);
        fix_checksum(&mut d2);
        assert_eq!(parse_s5(&d2), Err(AcpiError::NoS5));
    }
}

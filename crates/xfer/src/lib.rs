//! IMPORT / EXPORT: copy files between CPM64 and a FAT12/16/32
//! USB stick formatted by Linux, Windows, or a Mac.
//!
//! The stick is reached through BDOS function 103 (raw removable
//! sectors). The kernel never offers the system/boot volume or a
//! mounted CP/M filesystem, and internal disks are never offered
//! at all, so these commands cannot touch the CPM64 system disk.
//! The user confirms the device (and, for EXPORT, any overwrite)
//! before anything is written.
//!
//! In tribute to Gary Kildall (1942-1994), creator of CP/M.
//! By Brett Bensley and Mark Bensley.

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use cpm64_sys::*;
use cpm64_util::fat::{
    diagnose, map_to_83, wildcard_match, FatEntry, FatError, FatVolume, SectorDevice,
};
use cpm64_util::{human_size, parse_filespec, Filespec};

/// Sector device over BDOS function 103, with a one-sector read
/// cache (directory and FAT walks revisit sectors).
struct RawStick {
    device_id: u32,
    sectors: u64,
    block_size: u32,
    cache: Option<(u64, [u8; 512])>,
}

impl RawStick {
    fn new(device: &RawDevice) -> Self {
        RawStick {
            device_id: device.device_id,
            sectors: device.sectors,
            block_size: if device.block_size == 0 { 512 } else { device.block_size },
            cache: None,
        }
    }
}

impl SectorDevice for RawStick {
    fn sector_count(&self) -> u64 {
        self.sectors
    }
    fn logical_block_size(&self) -> u32 {
        self.block_size
    }
    fn read_sector(&mut self, lba: u64, buf: &mut [u8; 512]) -> Result<(), FatError> {
        if let Some((cached_lba, data)) = &self.cache {
            if *cached_lba == lba {
                buf.copy_from_slice(data);
                return Ok(());
            }
        }
        if raw_device_read(self.device_id, lba, buf) {
            self.cache = Some((lba, *buf));
            Ok(())
        } else {
            Err(FatError::Io)
        }
    }
    fn write_sector(&mut self, lba: u64, buf: &[u8; 512]) -> Result<(), FatError> {
        if raw_device_write(self.device_id, lba, buf) {
            self.cache = Some((lba, *buf));
            Ok(())
        } else {
            Err(FatError::Io)
        }
    }
    fn flush(&mut self) -> Result<(), FatError> {
        if raw_device_flush(self.device_id) {
            Ok(())
        } else {
            Err(FatError::Io)
        }
    }
}

fn print_line(s: &str) {
    print_str(s);
    print_str("\r\n");
}

/// Classic rotating progress spinner: `- \ | /` in one spot,
/// advanced by backspacing over the previous frame. Brett asked
/// for it because IMPORT off a real stick takes long enough to
/// wonder whether anything is happening.
///
/// Throttled by bytes: callers report progress with
/// [`Spinner::tick`] and the frame advances once per
/// [`SPINNER_STEP_BYTES`], so console output never becomes the
/// bottleneck. Always [`Spinner::finish`] before printing
/// anything else (prompts, results); dropping an unfinished
/// spinner finishes it, so an early return cannot leave a
/// dangling frame for the next print to garble.
struct Spinner {
    frame: usize,
    /// Bytes reported since the last frame advance.
    pending: u64,
    active: bool,
}

/// Frames in Brett's order: dash, backslash, bar, slash.
const SPINNER_FRAMES: [u8; 4] = *b"-\\|/";
/// Advance one frame per this many bytes of progress (32 KiB:
/// visible movement on a slow stick, negligible console cost).
const SPINNER_STEP_BYTES: u64 = 32 * 1024;

impl Spinner {
    /// Print `label` (which should end with a space) and the
    /// first frame.
    fn start(label: &str) -> Self {
        print_str(label);
        print_char(SPINNER_FRAMES[0]);
        Spinner {
            frame: 0,
            pending: 0,
            active: true,
        }
    }

    /// Report `bytes` of progress; advances the frame once per
    /// [`SPINNER_STEP_BYTES`] accumulated.
    fn tick(&mut self, bytes: u64) {
        self.pending += bytes;
        while self.pending >= SPINNER_STEP_BYTES {
            self.pending -= SPINNER_STEP_BYTES;
            self.step();
        }
    }

    /// Advance one frame now, for progress that is not measured
    /// in bytes (probing one candidate stick, say).
    fn step(&mut self) {
        if !self.active {
            return;
        }
        self.frame = (self.frame + 1) % SPINNER_FRAMES.len();
        print_char(0x08); // backspace over the previous frame
        print_char(SPINNER_FRAMES[self.frame]);
    }

    /// Erase the spinner and end the line. The label stays, so
    /// the transcript still says what was being done.
    fn finish(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        print_char(0x08);
        print_char(b' ');
        print_char(0x08);
        print_str("\r\n");
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.finish();
    }
}

fn banner(import: bool) {
    if import {
        print_banner("IMPORT", "copy files from a FAT USB stick to CPM64");
    } else {
        print_banner("EXPORT", "copy files from CPM64 to a FAT USB stick");
    }
}

fn help(import: bool) {
    banner(import);
    if import {
        print_line("IMPORT                     list files on the stick");
        print_line("IMPORT file.BAS            copy one file to the current drive");
        print_line("IMPORT \"long name.bas\"     long filenames: quote them");
        print_line("IMPORT *.BAS               copy all matching files");
        print_line("IMPORT DIR1/*.TXT B:       from a folder, to drive B:");
        print_line("IMPORT OLD.BAS NEW.BAS     copy with a CPM64 name of your choice");
        print_line("Add /Y to skip the device confirmation.");
        print_line("IMPORT /DIAG               show stick/enumeration diagnostics");
        print_line("Long names become 8.3 (HELLO WORLD.BAS -> HELLOW~1.BAS).");
    } else {
        print_line("EXPORT                     list files on the stick");
        print_line("EXPORT file.BAS            copy one file to the stick root");
        print_line("EXPORT *.BAS               copy all matching files");
        print_line("EXPORT B:NOTES.TXT         from drive B:");
        print_line("EXPORT OLD.BAS NEW.BAS     name on the stick of your choice");
        print_line("Add /Y to skip the device/overwrite confirmation.");
        print_line("EXPORT /DIAG               show stick/enumeration diagnostics");
        print_line("Text files (.TXT .BAS .CFG) stop at ^Z; others copy whole records.");
    }
    print_line("The stick must be FAT12/16/32 (not exFAT). The CPM64 system");
    print_line("disk is never offered and can never be written by these commands.");
    print_line(cpm64_util::SUPPORT);
}

/// Split the command tail into tokens, honouring "quoted names".
fn tokenize(args: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in args.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    out.push(core::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn ask_yes(prompt: &str) -> bool {
    print_str(prompt);
    print_str(" (Y/N) ");
    let mut buf = [0u8; 16];
    let n = read_line(&mut buf);
    print_str("\r\n");
    n > 0 && (buf[0] == b'Y' || buf[0] == b'y')
}

fn list_devices() -> Vec<RawDevice> {
    let mut devices = Vec::new();
    let mut index = 0;
    while let Some((total, device)) = raw_device_list(index) {
        devices.push(device);
        index += 1;
        if index >= total {
            break;
        }
    }
    devices
}

/// USB enumeration failures from the kernel, if any: a stick
/// that never enumerated is not a FAT problem, and IMPORT must
/// say so instead of "no FAT partition".
fn print_enum_failures() {
    let mut index = 0;
    while let Some((total, line)) = raw_diag_list(index) {
        print_line(&line);
        index += 1;
        if index >= total {
            break;
        }
    }
    if index > 0 {
        print_line("A USB device failed enumeration above: try another");
        print_line("port, replug the stick, or type USB to rescan.");
    }
}

fn describe_volume(device: &RawDevice, vol: &FatVolume<RawStick>) {
    print_str("Stick: ");
    print_str(device.label_str());
    print_str("\r\nVolume: ");
    print_str(vol.kind().label());
    if !vol.label.is_empty() {
        print_str(" \"");
        print_str(vol.label.trim());
        print_str("\"");
    }
    print_str(" (");
    print_str(&vol.found_via);
    print_str(", ");
    print_str(&human_size(vol.volume_sectors() * 512));
    print_line(")");
}

/// Probe every candidate stick and open the FAT volume.
/// The boot/CP/M stick and empty card readers are skipped by
/// trying each device, not by guessing: auto-select when one
/// FAT volume exists, prompt only when several do.
fn choose_and_open() -> Option<FatVolume<RawStick>> {
    // Probing a stick (partition tables, boot sectors) can take
    // a moment on real USB; spin while it happens. The spinner
    // is finished before every print below, so prompts and
    // results start on a clean line.
    let mut spinner = Spinner::start("Looking for FAT stick ");
    let devices = list_devices();
    if devices.is_empty() {
        spinner.finish();
        print_line("No FAT stick found. Plug in a USB stick formatted");
        print_line("FAT12/16/32 by Linux, Windows, or a Mac, then try again.");
        print_line("(The CPM64 system disk is never offered here.)");
        print_enum_failures();
        return None;
    }
    let mut opened: Vec<(RawDevice, FatVolume<RawStick>)> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for device in &devices {
        spinner.step();
        match FatVolume::open(RawStick::new(device)) {
            Ok(vol) => opened.push((*device, vol)),
            Err(e) => failures.push(alloc::format!(
                "{}: {}",
                device.label_str(),
                e.message()
            )),
        }
    }
    spinner.finish();
    if opened.is_empty() {
        print_line("Cannot use that stick:");
        for f in &failures {
            print_str("  ");
            print_line(f);
        }
        print_enum_failures();
        print_line("IMPORT /DIAG shows the partition details.");
        return None;
    }
    if opened.len() == 1 {
        let (device, vol) = opened.into_iter().next().unwrap();
        describe_volume(&device, &vol);
        return Some(vol);
    }
    print_line("More than one FAT stick found:");
    for (i, (device, vol)) in opened.iter().enumerate() {
        print_str("  ");
        print_u64((i + 1) as u64);
        print_str(": ");
        print_str(device.label_str());
        print_str(" ");
        print_str(vol.kind().label());
        if !vol.label.is_empty() {
            print_str(" \"");
            print_str(vol.label.trim());
            print_str("\"");
        }
        print_str("\r\n");
    }
    print_str("Which stick? (number, Enter cancels) ");
    let mut buf = [0u8; 16];
    let n = read_line(&mut buf);
    print_str("\r\n");
    let text = core::str::from_utf8(&buf[..n]).unwrap_or("").trim();
    match text.parse::<usize>() {
        Ok(choice) if choice >= 1 && choice <= opened.len() => {
            let (device, vol) = opened.into_iter().nth(choice - 1).unwrap();
            describe_volume(&device, &vol);
            Some(vol)
        }
        _ => {
            print_line("Cancelled.");
            None
        }
    }
}

/// IMPORT /DIAG: enumeration failures plus per-device partition
/// and BPB details, friendly enough for a photo.
fn do_diag(import: bool) -> i32 {
    banner(import);
    print_line("USB enumeration failures (latest per port):");
    let mut index = 0;
    while let Some((total, line)) = raw_diag_list(index) {
        print_str("  ");
        print_line(&line);
        index += 1;
        if index >= total {
            break;
        }
    }
    if index == 0 {
        print_line("  none");
    }
    let devices = list_devices();
    if devices.is_empty() {
        print_line("No candidate USB storage devices.");
        print_line("(The CPM64 system disk is never offered here.)");
        return 1;
    }
    for device in &devices {
        print_str("Device: ");
        print_line(device.label_str());
        let mut stick = RawStick::new(device);
        for line in diagnose(&mut stick) {
            print_str("  ");
            print_line(&line);
        }
        match FatVolume::open(RawStick::new(device)) {
            Ok(vol) => {
                print_str("  verdict: usable ");
                print_str(vol.kind().label());
                print_str(" volume (");
                print_str(&vol.found_via);
                print_line(")");
            }
            Err(e) => {
                print_str("  verdict: ");
                print_line(&e.message());
            }
        }
    }
    0
}

fn list_stick(vol: &mut FatVolume<RawStick>) -> i32 {
    match vol.list_dir("") {
        Ok(entries) => {
            if entries.is_empty() {
                print_line("The stick's root folder is empty.");
                return 0;
            }
            let mut taken: Vec<String> = Vec::new();
            for e in &entries {
                if e.is_dir {
                    print_str(&e.name);
                    print_line("  <DIR>");
                } else {
                    print_str(&e.name);
                    print_str("  ");
                    print_str(&human_size(e.size as u64));
                    let mapped = map_to_83(&e.name, &taken);
                    taken.push(mapped.clone());
                    if !mapped.eq_ignore_ascii_case(&e.name) {
                        print_str("  -> CPM64 name ");
                        print_str(&mapped);
                    }
                    print_str("\r\n");
                }
            }
            // The free-space scan reads the whole FAT; on a big
            // stick that is the slow part of listing, so spin
            // through it (one frame per 32 KiB of FAT scanned).
            let mut spinner = Spinner::start("Checking free space ");
            let free = vol.free_bytes_with_progress(|bytes| spinner.tick(bytes));
            spinner.finish();
            if let Ok(free) = free {
                print_str("Free on stick: ");
                print_line(&human_size(free));
            }
            0
        }
        Err(e) => {
            print_str("Cannot list the stick: ");
            print_line(&e.message());
            1
        }
    }
}

/// Existing CPM64 filenames on a drive (for 8.3 mapping).
fn cpm_names(drive: Option<u8>) -> Vec<String> {
    let mut names = Vec::new();
    let spec = Filespec {
        drive,
        name: "????????".into(),
        ext: "???".into(),
    };
    let mut pattern = Fcb::from_filespec(&spec);
    let mut entry = search_first(&mut pattern);
    while let Some(e) = entry {
        if e.extent == 0 {
            let mut buf = [0u8; 16];
            let n = e.filename(&mut buf);
            let name = String::from_utf8_lossy(&buf[..n]).into_owned();
            if !names.contains(&name) {
                names.push(name);
            }
        }
        entry = search_next();
    }
    names
}

fn dest_spec(drive: Option<u8>, name83: &str) -> Option<Filespec> {
    let text = match drive {
        Some(d) => alloc::format!("{}:{}", (b'A' + d) as char, name83),
        None => alloc::format!("{name83}"),
    };
    parse_filespec(&text)
}

fn import_one(
    vol: &mut FatVolume<RawStick>,
    entry: &FatEntry,
    dest: &Filespec,
) -> bool {
    let Some(mut writer) = FileWriter::create(dest) else {
        print_str("Cannot create ");
        print_line(&dest.display());
        return false;
    };
    let mut spinner = Spinner::start(&alloc::format!("Importing {} ", entry.name));
    let mut failed = false;
    let result = vol.read_file(entry, |chunk| {
        if !writer.write(chunk) {
            failed = true;
            return false;
        }
        spinner.tick(chunk.len() as u64);
        true
    });
    let finished = writer.finish();
    spinner.finish();
    match result {
        Ok(bytes) if !failed && finished => {
            print_str(&entry.name);
            print_str(" -> ");
            print_str(&dest.display());
            print_str(" (");
            print_str(&human_size(bytes as u64));
            print_line(")");
            true
        }
        Ok(_) => {
            print_str("Write failed for ");
            print_line(&dest.display());
            false
        }
        Err(e) => {
            print_str("Read failed for ");
            print_str(&entry.name);
            print_str(": ");
            print_line(&e.message());
            false
        }
    }
}

fn do_import(args: &[String], yes: bool) -> i32 {
    let Some(mut vol) = choose_and_open() else { return 1 };
    if args.is_empty() {
        return list_stick(&mut vol);
    }
    let pattern = &args[0];
    let dest_arg = args.get(1);
    let (dir, name_pat) = match pattern.rfind('/') {
        Some(i) => (&pattern[..i], &pattern[i + 1..]),
        None => ("", pattern.as_str()),
    };
    let wildcard = name_pat.contains('*') || name_pat.contains('?');
    // Resolve the file list first, so confirmation can say what
    // will happen and a typo fails before any prompt.
    let entries: Vec<FatEntry> = if wildcard {
        match vol.list_dir(dir) {
            Ok(all) => all
                .into_iter()
                .filter(|e| {
                    !e.is_dir
                        && (wildcard_match(name_pat, &e.name)
                            || wildcard_match(name_pat, &e.short_name))
                })
                .collect(),
            Err(e) => {
                print_str("Cannot list the stick: ");
                print_line(&e.message());
                return 1;
            }
        }
    } else {
        match vol.find_file(pattern) {
            Ok(e) => alloc::vec![e],
            Err(e) => {
                print_line(&e.message());
                print_line("Type IMPORT by itself to list the stick.");
                return 1;
            }
        }
    };
    if entries.is_empty() {
        print_str("Nothing on the stick matches ");
        print_line(pattern);
        return 1;
    }
    // Destination drive / explicit name.
    let mut dest_drive: Option<u8> = None;
    let mut dest_name: Option<String> = None;
    if let Some(dest) = dest_arg {
        let Some(spec) = parse_filespec(dest) else {
            print_str("Bad destination name: ");
            print_line(dest);
            return 1;
        };
        dest_drive = spec.drive;
        if !spec.has_wildcards() {
            if wildcard {
                print_line("With a wildcard, the destination is a drive only, like B:");
                return 1;
            }
            dest_name = Some(spec.display());
        }
    }
    if !yes {
        print_str("Copy ");
        print_u64(entries.len() as u64);
        print_str(if entries.len() == 1 { " file" } else { " files" });
        print_str(" from this stick to CPM64");
        if let Some(d) = dest_drive {
            print_str(" drive ");
            print_char(b'A' + d);
            print_str(":");
        }
        print_str("?");
        if !ask_yes("") {
            print_line("Cancelled; nothing copied.");
            return 0;
        }
    }
    let mut taken = cpm_names(dest_drive);
    let mut ok = 0;
    for entry in &entries {
        let name83 = match &dest_name {
            Some(n) => {
                // Strip any drive prefix; drive already resolved.
                let bare = n.rsplit(':').next().unwrap_or(n);
                map_to_83(bare, &[])
            }
            None => map_to_83(&entry.name, &taken),
        };
        taken.push(name83.clone());
        let Some(dest) = dest_spec(dest_drive, &name83) else {
            print_str("Bad CPM64 name for ");
            print_line(&entry.name);
            continue;
        };
        if import_one(&mut vol, entry, &dest) {
            ok += 1;
        }
    }
    print_u64(ok);
    print_str(" of ");
    print_u64(entries.len() as u64);
    print_line(" file(s) imported.");
    if ok == entries.len() as u64 { 0 } else { 1 }
}

fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext.to_ascii_uppercase().as_str(),
        "TXT" | "BAS" | "CFG" | "ASM" | "MD" | "PRN" | "LST" | "DOC"
    )
}

fn export_one(
    vol: &mut FatVolume<RawStick>,
    source: &Filespec,
    dest_name83: &str,
) -> bool {
    let Some(mut reader) = FileReader::open(source) else {
        print_str("Cannot open ");
        print_line(&source.display());
        return false;
    };
    let text = is_text_ext(&source.ext);
    let mut spinner = Spinner::start(&alloc::format!("Exporting {} ", source.display()));
    let mut done = false;
    let result = vol.write_root_file(dest_name83, |buf| {
        if done {
            return 0;
        }
        let n = reader.read(buf);
        if text {
            if let Some(at) = buf[..n].iter().position(|&b| b == 0x1A || b == 0) {
                done = true;
                spinner.tick(at as u64);
                return at;
            }
        }
        if n == 0 {
            done = true;
        }
        spinner.tick(n as u64);
        n
    });
    reader.close();
    spinner.finish();
    match result {
        Ok(bytes) => {
            print_str(&source.display());
            print_str(" -> ");
            print_str(dest_name83);
            print_str(" on stick (");
            print_str(&human_size(bytes as u64));
            print_line(")");
            true
        }
        Err(e) => {
            print_str("Export failed for ");
            print_str(&source.display());
            print_str(": ");
            print_line(&e.message());
            false
        }
    }
}

fn do_export(args: &[String], yes: bool) -> i32 {
    let Some(mut vol) = choose_and_open() else { return 1 };
    if args.is_empty() {
        let code = list_stick(&mut vol);
        print_line("EXPORT file.BAS copies a CPM64 file to this stick.");
        return code;
    }
    let Some(source_pat) = parse_filespec(&args[0]) else {
        print_str("Bad file name: ");
        print_line(&args[0]);
        return 1;
    };
    // Resolve sources (wildcard or single).
    let mut sources: Vec<Filespec> = Vec::new();
    if source_pat.has_wildcards() {
        let mut pattern = Fcb::from_filespec(&source_pat);
        let mut entry = search_first(&mut pattern);
        while let Some(e) = entry {
            if e.extent == 0 {
                let mut buf = [0u8; 16];
                let n = e.filename(&mut buf);
                let name = String::from_utf8_lossy(&buf[..n]).into_owned();
                if let Some(spec) = dest_spec(source_pat.drive, &name) {
                    if !sources.contains(&spec) {
                        sources.push(spec);
                    }
                }
            }
            entry = search_next();
        }
        if sources.is_empty() {
            print_str("No CPM64 files match ");
            print_line(&args[0]);
            return 1;
        }
    } else {
        if file_size(&source_pat).is_none() {
            print_str("No such CPM64 file: ");
            print_line(&source_pat.display());
            return 1;
        }
        sources.push(source_pat.clone());
    }
    // Destination name (single file only).
    let mut dest_name: Option<String> = None;
    if let Some(dest) = args.get(1) {
        if sources.len() > 1 {
            print_line("With a wildcard, files keep their CPM64 names on the stick.");
            return 1;
        }
        dest_name = Some(map_to_83(dest, &[]));
    }
    // Overwrite check, for the confirmation prompt.
    let mut overwrites: Vec<String> = Vec::new();
    for source in &sources {
        let name83 = dest_name
            .clone()
            .unwrap_or_else(|| map_to_83(&source.display(), &[]));
        if let Ok(Some(_)) = vol.root_exists(&name83) {
            overwrites.push(name83);
        }
    }
    if !yes {
        print_str("Copy ");
        print_u64(sources.len() as u64);
        print_str(if sources.len() == 1 { " file" } else { " files" });
        print_str(" from CPM64 to this stick?");
        if !overwrites.is_empty() {
            print_str("\r\nThis replaces on the stick: ");
            print_str(&overwrites.join(", "));
        }
        if !ask_yes("") {
            print_line("Cancelled; nothing written.");
            return 0;
        }
    }
    let mut ok = 0;
    for source in &sources {
        let name83 = dest_name
            .clone()
            .unwrap_or_else(|| map_to_83(&source.display(), &[]));
        if export_one(&mut vol, source, &name83) {
            ok += 1;
        }
    }
    print_u64(ok);
    print_str(" of ");
    print_u64(sources.len() as u64);
    print_line(" file(s) exported. Safe to remove the stick after BYE,");
    print_line("or wait a moment for the write to settle.");
    if ok == sources.len() as u64 { 0 } else { 1 }
}

/// Entry point shared by the IMPORT and EXPORT binaries.
pub fn run(import: bool) -> i32 {
    let mut buf = [0u8; 256];
    let n = args(&mut buf);
    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
    let tokens = tokenize(&text);
    let mut yes = false;
    let mut positional: Vec<String> = Vec::new();
    for token in tokens {
        if token.eq_ignore_ascii_case("/DIAG") {
            return do_diag(import);
        } else if token.eq_ignore_ascii_case("/Y") {
            yes = true;
        } else if token == "/?" || token.eq_ignore_ascii_case("HELP") {
            help(import);
            return 0;
        } else {
            positional.push(token);
        }
    }
    if positional.len() > 2 {
        help(import);
        return 1;
    }
    if import {
        do_import(&positional, yes)
    } else {
        do_export(&positional, yes)
    }
}

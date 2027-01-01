//! mkdisk: build an 8 MiB CPM64FS disk image seeded with sample files.
//!
//! Usage: `mkdisk <output.img> [program.bin ...]`
//!
//! Creates the image, formats it with CpmFs, writes the seed files
//! embedded from `seed/` (HELLO.TXT, README.TXT), and writes each
//! flat binary argument under its uppercased stem (hello.bin ->
//! HELLO, pip.bin -> PIP, ...). Prints a summary afterwards.

use cpmfs::{CpmFs, RamDisk, DISK_SIZE};
use std::env;
use std::fs;
use std::process::ExitCode;

const HELLO_TXT: &[u8] = include_bytes!("../seed/HELLO.TXT");
const README_TXT: &[u8] = include_bytes!("../seed/README.TXT");
const HELLO_BAS: &[u8] = include_bytes!("../seed/HELLO.BAS");
const DEMO_BAS: &[u8] = include_bytes!("../seed/DEMO.BAS");

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    if args.len() < 2 {
        return Err(format!(
            "usage: {} <output.img> [program.bin ...]",
            args.get(0).map(|s| s.as_str()).unwrap_or("mkdisk")
        ));
    }
    let output = &args[1];

    let mut disk = RamDisk::new(DISK_SIZE as usize);
    let mut fs = CpmFs::new(&mut disk);
    fs.format().map_err(|e| format!("format failed: {e:?}"))?;

    let mut written: Vec<(String, u64)> = Vec::new();

    fs.write("HELLO.TXT", 0, HELLO_TXT)
        .map_err(|e| format!("writing HELLO.TXT failed: {e:?}"))?;
    written.push(("HELLO.TXT".to_string(), HELLO_TXT.len() as u64));

    fs.write("README.TXT", 0, README_TXT)
        .map_err(|e| format!("writing README.TXT failed: {e:?}"))?;
    written.push(("README.TXT".to_string(), README_TXT.len() as u64));

    fs.write("HELLO.BAS", 0, HELLO_BAS)
        .map_err(|e| format!("writing HELLO.BAS failed: {e:?}"))?;
    written.push(("HELLO.BAS".to_string(), HELLO_BAS.len() as u64));

    fs.write("DEMO.BAS", 0, DEMO_BAS)
        .map_err(|e| format!("writing DEMO.BAS failed: {e:?}"))?;
    written.push(("DEMO.BAS".to_string(), DEMO_BAS.len() as u64));

    for path in &args[2..] {
        let stem = std::path::Path::new(path)
            .file_stem()
            .map(|s| s.to_string_lossy().to_ascii_uppercase())
            .unwrap_or_default();
        match fs::read(path) {
            Ok(bin) => {
                fs.write(&stem, 0, &bin)
                    .map_err(|e| format!("writing {stem} failed: {e:?}"))?;
                written.push((stem, bin.len() as u64));
            }
            Err(e) => {
                eprintln!("warning: could not read program '{path}': {e}; skipping");
            }
        }
    }

    let free_blocks = fs.free_blocks();
    let entries = fs
        .list_dir()
        .map_err(|e| format!("listing directory failed: {e:?}"))?;
    // Drop the fs borrow so we can move the disk bytes out.
    drop(fs);
    let image = disk.into_bytes();
    fs::write(output, &image)
        .map_err(|e| format!("writing image '{output}' failed: {e}"))?;

    println!("wrote {} ({} bytes, {} sectors)", output, image.len(), image.len() / 512);
    println!("files:");
    for (name, len) in &written {
        println!("  {name:<12} {len} bytes");
    }
    println!(
        "directory entries: {} ({} extent(s))",
        entries.len(),
        entries.len()
    );
    println!("free blocks: {free_blocks} ({} KiB free)", free_blocks * 2);
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mkdisk: {e}");
            ExitCode::FAILURE
        }
    }
}

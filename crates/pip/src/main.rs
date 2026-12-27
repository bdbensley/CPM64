//! PIP — Peripheral Interchange Program for CPM64.
//! In tribute to Gary Kildall (1942-1994), creator of CP/M.
//! By Brett Bensley and Mark Bensley.
//!
//! Streaming copy (4 KiB chunks): no whole-file buffer, so files
//! of any size copy within the program heap. (v0.4.1 allocated a
//! 512 KiB buffer against a 256 KiB heap and panicked on the Dell.)
#![no_std]
#![no_main]
extern crate alloc;
use alloc::string::String;
use alloc::vec::Vec;
use cpm64_sys::*;
use cpm64_util::*;

fn help() {
    print_banner("PIP", "Peripheral Interchange Program (copy files)");
    print_str("Usage: PIP dest=src[,src...] [options]\r\n");
    print_str("  PIP B:=A:*.TXT        copy matching files to B:\r\n");
    print_str("  PIP NEW.TXT=OLD.TXT   copy one file\r\n");
    print_str("  PIP CON:=README.TXT   type file to console\r\n");
    print_str("  PIP LST:=README.TXT   send file to list device\r\n");
    print_str("  PIP ALL.TXT=A.TXT,B.TXT  concatenate\r\n");
    print_str("  PIP NOTES.TXT=CON:    type from keyboard, ^Z line ends\r\n");
    print_str("Options: [T] text (stop at ^Z)  [V] verify after write\r\n");
    print_str("Binary-safe by default.\r\n");
    print_str(SUPPORT);
    print_str("\r\n");
}

fn expand(spec: &Filespec) -> Vec<Filespec> {
    if !spec.has_wildcards() {
        return alloc::vec![spec.clone()];
    }
    let mut out = Vec::new();
    let mut pattern = Fcb::from_filespec(spec);
    let mut entry = search_first(&mut pattern);
    while let Some(e) = entry {
        if e.extent == 0 {
            let mut buf = [0u8; 16];
            let n = e.filename(&mut buf);
            let name = String::from_utf8_lossy(&buf[..n]).into_owned();
            if let Some(mut f) = parse_filespec(&name) {
                f.drive = spec.drive;
                out.push(f);
            }
        }
        entry = search_next();
    }
    out
}

enum Sink {
    File(FileWriter),
    Con,
    Lst,
    Nul,
}

impl Sink {
    fn open(ep: &PipEndpoint) -> Option<Sink> {
        match ep {
            PipEndpoint::Device("CON") => Some(Sink::Con),
            PipEndpoint::Device("LST") => Some(Sink::Lst),
            PipEndpoint::Device("NUL") => Some(Sink::Nul),
            PipEndpoint::Device(_) => None,
            PipEndpoint::File(spec) => FileWriter::create(spec).map(Sink::File),
        }
    }
    fn write(&mut self, data: &[u8]) -> bool {
        match self {
            Sink::File(w) => w.write(data),
            Sink::Con => {
                for &b in data {
                    print_char(b);
                }
                true
            }
            Sink::Lst => {
                for &b in data {
                    list_out(b);
                }
                true
            }
            Sink::Nul => true,
        }
    }
    fn finish(&mut self) -> bool {
        match self {
            Sink::File(w) => w.finish(),
            _ => true,
        }
    }
}

/// Stream one source into the sink. Returns bytes copied.
fn copy_source(ep: &PipEndpoint, sink: &mut Sink, text: bool) -> Option<u64> {
    let mut total: u64 = 0;
    let mut chunk = [0u8; 4096];
    match ep {
        PipEndpoint::Device("CON") => {
            print_str("Type input, end with ^Z on its own line:\r\n");
            loop {
                let mut buf = [0u8; 128];
                let n = read_line(&mut buf);
                if n == 1 && buf[0] == 0x1A {
                    break;
                }
                if !sink.write(&buf[..n]) || !sink.write(b"\r\n") {
                    return None;
                }
                total += n as u64 + 2;
            }
            Some(total)
        }
        PipEndpoint::Device(_) => None,
        PipEndpoint::File(spec) => {
            let mut reader = FileReader::open(spec)?;
            loop {
                let n = reader.read(&mut chunk);
                if n == 0 {
                    break;
                }
                let mut data = &chunk[..n];
                let mut stop = false;
                if text {
                    if let Some(pos) = data.iter().position(|&b| b == 0x1A) {
                        data = &data[..pos];
                        stop = true;
                    }
                }
                if !sink.write(data) {
                    reader.close();
                    return None;
                }
                total += data.len() as u64;
                if stop {
                    break;
                }
            }
            reader.close();
            Some(total)
        }
    }
}

/// Verify dest file equals the concatenated sources, streaming.
fn verify(dest: &Filespec, sources: &[Filespec], text: bool) -> bool {
    let Some(mut d) = FileReader::open(dest) else {
        return false;
    };
    let mut dbuf = [0u8; 4096];
    let mut dpos = 0usize;
    let mut dlen = 0usize;
    for spec in sources {
        let Some(mut s) = FileReader::open(spec) else {
            return false;
        };
        let mut sbuf = [0u8; 4096];
        loop {
            let n = s.read(&mut sbuf);
            if n == 0 {
                break;
            }
            let mut data = &sbuf[..n];
            let mut stop = false;
            if text {
                if let Some(pos) = data.iter().position(|&b| b == 0x1A) {
                    data = &data[..pos];
                    stop = true;
                }
            }
            let mut off = 0;
            while off < data.len() {
                if dpos >= dlen {
                    dlen = d.read(&mut dbuf);
                    dpos = 0;
                    if dlen == 0 {
                        return false;
                    }
                }
                let m = (data.len() - off).min(dlen - dpos);
                if dbuf[dpos..dpos + m] != data[off..off + m] {
                    return false;
                }
                dpos += m;
                off += m;
            }
            if stop {
                break;
            }
        }
        s.close();
    }
    d.close();
    true
}

fn same_file(a: &Filespec, b: &Filespec) -> bool {
    a.drive.unwrap_or_else(get_current_disk) == b.drive.unwrap_or_else(get_current_disk)
        && a.name == b.name
        && a.ext == b.ext
}

#[no_mangle]
pub extern "C" fn main() -> i32 {
    let mut arg_buf = [0u8; 128];
    let n = args(&mut arg_buf);
    let arg_str = String::from_utf8_lossy(&arg_buf[..n]).into_owned();
    let arg_str = arg_str.trim();
    if arg_str.is_empty() || arg_str == "?" || arg_str.eq_ignore_ascii_case("HELP") {
        help();
        return 0;
    }
    let Some(cmd) = parse_pip(arg_str) else {
        print_str("PIP: cannot parse. Try PIP HELP\r\n");
        return 1;
    };
    let dest_is_drive = matches!(&cmd.dest, PipEndpoint::File(f) if f.has_wildcards());
    let mut failures = 0;
    if dest_is_drive {
        let dest_drive = match &cmd.dest {
            PipEndpoint::File(f) => f.drive,
            _ => None,
        };
        for src in &cmd.sources {
            let files = match src {
                PipEndpoint::File(spec) => expand(spec),
                _ => {
                    print_str("PIP: device source needs a file destination\r\n");
                    failures += 1;
                    continue;
                }
            };
            if files.is_empty() {
                print_str("PIP: no files match\r\n");
                failures += 1;
            }
            for file in files {
                let mut dest = file.clone();
                dest.drive = dest_drive;
                if same_file(&file, &dest) {
                    print_str("PIP: source and destination are the same file: ");
                    print_str(&file.display());
                    print_str("\r\n");
                    failures += 1;
                    continue;
                }
                let dest_ep = PipEndpoint::File(dest.clone());
                let copied = Sink::open(&dest_ep).and_then(|mut sink| {
                    let r = copy_source(&PipEndpoint::File(file.clone()), &mut sink, cmd.text);
                    if r.is_some() && sink.finish() {
                        r
                    } else {
                        None
                    }
                });
                match copied {
                    Some(bytes) => {
                        print_str(&file.display());
                        print_str(" -> ");
                        print_str(&dest.display());
                        print_str(" (");
                        print_u64(bytes);
                        print_str(" bytes)\r\n");
                        if cmd.verify && !verify(&dest, core::slice::from_ref(&file), cmd.text) {
                            print_str("PIP: verify FAILED\r\n");
                            failures += 1;
                        }
                    }
                    None => {
                        print_str("PIP: copy failed for ");
                        print_str(&file.display());
                        print_str(" (missing source or cannot write destination)\r\n");
                        failures += 1;
                    }
                }
            }
        }
    } else {
        // Expand and pre-check sources before truncating destination.
        let mut files: Vec<PipEndpoint> = Vec::new();
        let mut file_specs: Vec<Filespec> = Vec::new();
        for src in &cmd.sources {
            match src {
                PipEndpoint::File(spec) => {
                    let expanded = expand(spec);
                    if expanded.is_empty() {
                        print_str("PIP: no files match\r\n");
                        failures += 1;
                    }
                    for f in expanded {
                        if let PipEndpoint::File(dest) = &cmd.dest {
                            if same_file(&f, dest) {
                                print_str("PIP: source and destination are the same file\r\n");
                                failures += 1;
                            }
                        }
                        if file_size(&f).is_none() {
                            print_str("PIP: cannot read source ");
                            print_str(&f.display());
                            print_str("\r\n");
                            failures += 1;
                        }
                        file_specs.push(f.clone());
                        files.push(PipEndpoint::File(f));
                    }
                }
                dev => files.push(dev.clone()),
            }
        }
        if failures == 0 {
            match Sink::open(&cmd.dest) {
                Some(mut sink) => {
                    let mut total: u64 = 0;
                    for f in &files {
                        match copy_source(f, &mut sink, cmd.text) {
                            Some(bytes) => total += bytes,
                            None => {
                                print_str("PIP: copy failed while reading/writing\r\n");
                                failures += 1;
                                break;
                            }
                        }
                    }
                    if failures == 0 && !sink.finish() {
                        print_str("PIP: cannot finish writing destination\r\n");
                        failures += 1;
                    }
                    if failures == 0 {
                        print_str("PIP: ");
                        print_u64(total);
                        print_str(" bytes copied\r\n");
                        if cmd.verify {
                            let ok = match &cmd.dest {
                                PipEndpoint::File(dest) => verify(dest, &file_specs, cmd.text),
                                _ => true,
                            };
                            if ok {
                                print_str("PIP: verify OK\r\n");
                            } else {
                                print_str("PIP: verify FAILED\r\n");
                                failures += 1;
                            }
                        }
                    }
                }
                None => {
                    print_str("PIP: cannot write destination\r\n");
                    failures += 1;
                }
            }
        }
    }
    if failures > 0 { 1 } else { 0 }
}

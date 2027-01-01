# CPM64 — a native 64-bit CP/M in Rust

![CPM64 logo](assets/cpm64-logo.png)

By Brett Bensley and Mark Bensley.

Version **0.5.0**. New in this release: **BASIC** — a BASIC-E
style language so people can write programs for CPM64: an
interpreter to develop and test in (numbered lines, LIST, RUN,
LOAD, SAVE, EDIT), and a compiler (`COMPILE`) that writes a
standalone native CPM64 program (BASICRT runtime stub plus
bytecode) runnable from `A>` with no BASIC present. Classic
BASIC-E source loads and runs with as little editing as possible
(DEF FN, FILE sequential/random-access records, READ #/PRINT #
with record numbers, IF END, ON GOTO/GOSUB, TAB/POS/FRE,
COSH/SINH/TAN, dotted identifiers, backslash continuation), plus
WHILE/WEND, OPEN/CLOSE/INPUT #/EOF, COLOR/FONT/CLS, and
`BDOS(fn, arg)` to reach the OS. **No PEEK
and no POKE**, by design. BASIC credits Gordon Eubanks, original
author of BASIC-E (see [BASIC](#basic)); the CPM64 implementation
is by Brett Bensley and Mark Bensley. Also new: **IMPORT/EXPORT**
— copy files between CPM64 and a FAT12/16/32 USB stick formatted
by Linux, Windows, or a Mac (MBR/GPT, long filenames mapped to
8.3, wildcards; exFAT refused with a friendly message), over new
BDOS extension 103, which never offers the system/boot volume
or any mounted CP/M filesystem. Awaiting Brett's Dell test.
Version 0.4.3: **elegant shutdown** —
`BYE` or `SHUTDOWN` syncs every drive (AHCI/NVMe flush, USB
SYNCHRONIZE CACHE), prints "safe to power off", and attempts
ACPI S5 power-off on real hardware (RSDP/FADT/DSDT `\_S5`
parsed, checksummed; halt with a message if ACPI is
unavailable). Writes were already synchronous with no
filesystem cache (AHCI FLUSH, NVMe/USB FUA, ATA FLUSH per
write), so powering off at the prompt was already safe; BYE
makes it polite and definite. Also **blinking console
cursor** (block by default; `DEVICE CONSOLE CURSOR=BLOCK`,
`UNDERLINE`, or `OFF`, persisted as `CONSOLE.CURSOR` in
`A:DEVICE.CFG`, correct at every font scale/colour, erased
before output/scroll so it never ghosts) and **fast scrolling** —
the console renders into a shadow framebuffer in cached RAM and
blits only dirty row spans to the (uncached) GOP framebuffer,
write-only, once per batched write; TYPE now prints in one batch
instead of byte-by-byte, so a screenful that scrolls many lines
touches VRAM once instead of once per line (v0.4.2 on the Dell:
clean but ~1 s per TYPE screen). Colours and DEVICE font scales
1-4 unchanged. Version 0.4.2: **ED/PIP/DUMP panic fix
and large font** — PIP and DUMP now stream files in 4 KiB chunks
instead of allocating a 512 KiB whole-file buffer against the
program heap (the v0.4.1 Dell panic), ED caps files at 128 KiB
with a friendly error, the program heap is 512 KiB, and
`DEVICE CONSOLE FONT=1` to `FONT=4` sets glyph scale
(LARGE=2, NORMAL=1 aliases) (persisted as `CONSOLE.FONT` in `A:DEVICE.CFG`, applied at
boot; RESET restores normal). Version 0.4.1: **smooth scrolling** —
the console no longer clears and re-renders the whole screen on
every scrolled line (on an uncached framebuffer that tore visibly
on real hardware); pixel rows now shift with one overlapping copy,
long output batches its scrolls into a single move, and glyphs
draw with word-sized pixel writes. Version 0.4.0 added the
**transient commands**
— `PIP`, `STAT`, `DUMP`, `ED`, and `DEVICE` seeded on the disk
(see [Transient commands](#transient-commands)) — plus BDOS
extensions 101 (drive information) and 102 (console colours),
console foreground/background colours persisted in a plain-text
`A:DEVICE.CFG`, a 1 MiB program region (was 64 KiB) with a
512 KiB program heap, and `cpm64-sys` Phase-0 helpers (command
tail, search/rename/size/user wrappers, whole-file read/write).
`ED` is included for fun and history. An assembler (`ASM`) is
deliberately **deferred to other developers** for the processors
they need to work on; CPM64 provides the system, BDOS, and
program format, and the Rust cross-build is the toolchain.
Hardware status: **v0.4.3 is hardware-verified** on Brett's
Dell (service tag GJBXNQ2, 2026-12-27) — BYE ACPI shutdown
powered the machine off cleanly, the DEVICE console cursor
works, scrolling is fast, and ED, PIP (file copy), DUMP,
STAT, and DEVICE colours and adjustable font all work on the
real machine. v0.3.6 was hardware-proven end to end the day
before (below): USB boot, persistent A:, both keyboards,
INSTALL onto the spare internal Toshiba, and booting from
that disk with no stick present. Version 0.3.6:
absent-COM1 detection — most modern laptops have no serial port, reads float to 0xFF, and the console's serial-first check entered a blocking receive that starved both USB and PS/2 keyboards (real Dell, v0.3.5: everything enumerated, nothing typed; QEMU has a real COM1 and hid it). The UART is now probed via its scratch register, ignored when absent, keyboards poll before serial, and the boot log prints COM1 present/absent. Version 0.3.5: USB keyboard input fixed on real hardware — the interrupt-IN report TRB is now queued only after SET_CONFIGURATION/SET_PROTOCOL (queueing it earlier let the device STALL the unconfigured endpoint, halting it in the xHC: enumerated and "ready" but never typed on a real Dell; QEMU NAKs instead), periodic endpoints carry Max ESIT Payload, error completions recover via Reset Endpoint + Set TR Dequeue + clear-halt, boot log prints keyboard endpoint/interval/protocol diagnostics, and the PS/2 controller is now initialised (port enable, translation, scanning) for internal laptop keyboards. Version 0.3.4: a tribute to Gary Kildall on the start screen, in this README, and in the on-disk README.TXT (see [Tribute](#tribute)). Version 0.3.3: USB enumeration powers every root port and waits for attach before scanning (after HCRST, Intel PCH ports come up unpowered, so v0.3.2 saw no connected devices on a real Dell), reset debounce + retry, and per-port boot diagnostics (legacy handoff outcome, USB2/USB3 port protocol map, CCS/PP port bitmaps, connected-port PORTSC, enumeration failure stage). Version 0.3.2 sized the xHCI DMA pool from controller capabilities (real controllers can demand up to 1023 scratchpad pages; the old fixed 256 KiB pool failed init with OutOfMemory on real hardware), capped enabled slots at 32, and printed slots/ports/scratchpads/DMA pool diagnostics. Version 0.3.1 added **BDOS function 100, get
memory information** — a CPM64 extension (see
[BDOS-entry ABI](#bdos-entry-abi-for-programs)) reporting total,
allocator-pool and free RAM, kernel heap size/free, and the
program layout (base, entry, maximum image size, stack), plus a
`MEMINFO` demo program that prints it. Version 0.3.0 added
**USB and internal-disk
support for laptops** — an xHCI host-controller driver (the only
USB controller modern laptops have) with HID boot-protocol
keyboard and bulk-only mass storage, plus **AHCI** (SATA HDD/SSD)
and **NVMe** (SSD) drivers for internal drives. Everything takes
ordinary drive letters in the A:-Z: table (there are no special
drive names): an installed internal disk is A:, else the boot
stick's CP/M filesystem becomes A: and persists across reboots, a
second stick becomes B:, and so on. New CCP commands: `USB`
(rescan/list devices), `FORMAT d:` (format a drive, with
confirmation), and `INSTALL` (install onto an internal HDD/SSD
from the booted stick, typed ERASE confirmation). Previous
release (0.2.0) added the BDOS drive table A:-Z:.

**Real-hardware verified 2026-12-26** on a Dell laptop (service
tag GJBXNQ2): booted from USB stick, USB storage persistent as
drive A:, internal and external keyboards typing, and `DIR`,
`DRIVES`, `MEMINFO` (8,075 MiB usable RAM reported), and `HELLO`
all run. `INSTALL` is **hardware-proven** on the same machine:
installed from the stick onto a spare internal Toshiba
MQ01ABD100 (the source-refusal safety was verified first — it
refused to erase the boot stick), then booted from the internal
disk through the firmware boot select with no stick present,
drive A: on the AHCI disk, `DIR`/`DRIVES`/`HELLO` working, and
a user file (`HELLO2.TXT`) carried over from the stick. Only
ever point `INSTALL` at a disk you are willing to erase.

A bootable x86-64 operating system that **is** CP/M, rewritten for
64-bit. No emulation: the CCP (command processor), BDOS (file and
console API, CP/M 2.2 functions 0–37 plus CPM64 extensions 100–103) and BIOS (hardware drivers) are
all native Rust running on the bare metal. Programs are native 64-bit
flat binaries that call the BDOS the CP/M way.

```
                       +------------------+
                       |  native program  |  flat binary, linked at 0x400100
                       |  (e.g. HELLO)    |  RBX = BDOS entry, RSP = fresh stack
                       +--------+---------+
                                | BDOS entry (RBX)  /  `ret` or function 0
                       +--------v---------+
                       |  CCP             |  prompt A>, DIR ERA REN TYPE SAVE
                       |  (crates/ccp)    |  USER DRIVES, B:, BYE; runs programs
                       +--------+---------+
                                | BDOS functions 0-37
                       +--------v---------+
                       |  BDOS            |  FCB file ops, console I/O, DMA,
                       |  (crates/bdos)   |  26-entry drive table (A:-Z:)
                       +--------+---------+
                       |  cpmfs           |  CP/M filesystem: 32-byte dir
                       |  (crates/cpmfs)  |  entries, extents, 128-byte records
                       +--------+---------+
                       |  BIOS            |  serial COM1, framebuffer console,
                       |  (crates/bios)   |  PS/2 + USB HID keyboard, ATA disk,
                       |                  |  xHCI USB, AHCI + NVMe disks
                       +--------+---------+
                       |  kernel          |  bootloader entry, frame allocator,
                       |  (crates/kernel) |  heap, page-table mapping, program
                       |                  |  loader + context switch
                       +------------------+
```

## What each crate does

| Crate | Description |
|---|---|
| `crates/kernel` | The bootable kernel (`no_std`, `no_main`, `x86_64-unknown-none`). Entry via the `bootloader` crate, panic handler, frame allocator + heap, dual console, USB + internal-storage initialisation (xHCI/AHCI/NVMe MMIO mapping + DMA pools, one PCI scan), drive-table population (ATA + AHCI/NVMe + USB probing, RAM-disk fallbacks), the in-OS installer (`INSTALL`), global BDOS, BDOS entry, program loader and context switch, CCP loop. |
| `crates/cpmfs` | CP/M filesystem (`no_std` + `alloc`, host-testable). `Disk` trait, `RamDisk`, `CpmFs` (format/mount/list/create/read/write/delete/rename), 32-byte directory entries, extents, 128-byte records. |
| `crates/bios` | Hardware drivers (`no_std` + `alloc`). Serial COM1 (`uart_16550`), framebuffer text console (`font8x8`, host-testable `TextGrid`), PS/2 keyboard (set-1 scancodes, shift/caps), ATA PIO LBA28 disk, USB (PCI discovery, xHCI host controller polling with root-hub + external-hub enumeration, HID boot keyboard, bulk-only mass storage), AHCI SATA (polling, DMA EXT LBA48), and NVMe (polling, admin + one I/O queue pair). The pure protocol logic (`usb_pure`, `storage_pure`: descriptors, HID reports, BOT/SCSI packets, TRBs, AHCI/NVMe command structures, GPT parse/build) is host-tested. |
| `crates/bdos` | CP/M 2.2 BDOS functions 0–37 plus CPM64 extensions 100 (memory), 101 (drive info), 102 (console colours), 103 (raw removable sectors) (`no_std` + `alloc`, host-testable). FCB handling, console I/O, file open/close/search/read/write/make/delete/rename, random access, DMA, user number, and a 26-entry drive table (A:-Z:) with login/read-only vectors and reset-drive semantics. Works on any `Disk` via the `cpmfs` trait. |
| `crates/ccp` | Console Command Processor (`no_std` + `alloc`, host-testable). Prompt `A>`, built-ins DIR/ERA/REN/TYPE/SAVE/USER/DRIVES/FORMAT/USB/INSTALL, validated drive switching (`B:`), drive-prefixed file arguments, BYE, and program running. Generic over a `System` trait the kernel implements on top of the BDOS. |
| `crates/cpm64-sys` | User library for native programs (`no_std` + bump-allocator heap). `_start` (captures RBX), `bdos()` wrapper, `args()` command tail, console/FCB/search/rename/size/user wrappers, whole-file + streaming read/write, drive-info (101), console-colour/font (102) and raw-device (103) wrappers, banner helper, `exit`. |
| `crates/cpm64-util` | Pure, host-testable helpers shared by transients and kernel: filespec/PIP/DEVICE/ED parsers, colour palette, `DEVICE.CFG` format/parse/rewrite, ED line buffer, DUMP formatting. |
| `crates/pip` `stat` `dump` `ed` `device` | Transient commands, seeded on the disk as PIP/STAT/DUMP/ED/DEVICE. |
| `crates/xfer` | IMPORT/EXPORT transients (FAT USB stick transfer), seeded as IMPORT and EXPORT; FAT12/16/32 logic lives in `cpm64-util::fat`, host-tested on generated images. |
| `crates/cpm64-basic` | BASIC-E style language core (`no_std` + alloc, host-testable): lexer/parser, bytecode compiler and VM shared by interpreter and compiled programs. No PEEK/POKE; `BDOS(fn, arg)` reaches the OS. |
| `crates/basic` `basicrt` | `BASIC` interpreter/compiler transient and `BASICRT` runtime stub seeded for compiled programs. |
| `crates/hello` | Demo native program. Prints `Hello from native CP/M!` via BDOS function 9 and exits via function 0. Built as a flat binary. |
| `crates/meminfo` | Demo native program. Calls BDOS function 100 via `cpm64-sys` and prints the memory information. Built as a flat binary, seeded on the disk as `MEMINFO`. |
| `crates/runner` | Host tool. Builds the UEFI disk image from the kernel (bootloader crate) and launches QEMU. |
| `tools/mkdisk` | Host tool. Builds an 8 MiB CP/M disk image (`disk/cpm.img`) with seed files and every transient binary passed to it. |
| `tools/mkinstall` | Host tool. Builds the single install image (`disk/install.img`): the UEFI boot image plus the CP/M filesystem at a fixed LBA offset, with the GPT extended and the backup GPT relocated. |

## Transient commands

Seeded on the disk; every one prints the Gary Kildall tribute and
authorship in its banner/help (`HELP` or `?` as the argument) —
except BASIC, which credits Gordon Eubanks, original author of
BASIC-E (see [BASIC](#basic)).

| Command | What it does | Examples |
|---|---|---|
| `PIP` | Copy files (Peripheral Interchange Program). Wildcards, drive prefixes, `CON:`/`LST:`/`NUL:` devices, binary-safe by default; `[T]` text mode stops at ^Z, `[V]` verifies after write. | `PIP B:=A:*.TXT` · `PIP CON:=README.TXT` · `PIP ALL.TXT=A.TXT,B.TXT` · `PIP NOTES.TXT=CON:` |
| `STAT` | Drive free/used space and file sizes (BDOS 101). | `STAT` · `STAT B:` · `STAT *.TXT` |
| `DUMP` | Hex dump a file. | `DUMP HELLO.TXT` |
| `ED` | Classic line editor, for fun and history. Create/edit text on-machine; keeps a `.BAK`. Commands: `#T` type all, `nT`, `nL`/`-nL` move, bare number go to line, `I` insert (^Z line ends), `nK` kill, `Ftext` find, `S/old/new/` substitute, `E` save+exit, `Q` quit, `H` help. | `ED NOTES.TXT` |
| `BASIC` | BASIC-E style interpreter and compiler (below). | `BASIC` · `BASIC HELLO.BAS` · `BASIC COMPILE HELLO.BAS` |
| `IMPORT` | Copy files from a FAT12/16/32 USB stick (Linux/Windows/Mac) to CPM64. Bare IMPORT lists the stick; long names map to 8.3 (`HELLO WORLD.BAS` -> `HELLOW~1.BAS`); device confirmed before copying (`/Y` skips). | `IMPORT` · `IMPORT *.BAS` · `IMPORT "long name.bas" NEW.BAS` · `IMPORT DIR1/*.TXT B:` |
| `EXPORT` | Copy CPM64 files to the stick's root folder, replacing same-named files after confirmation. Text files stop at ^Z. | `EXPORT` · `EXPORT DEMO.BAS` · `EXPORT *.BAS` · `EXPORT B:NOTES.TXT` |
| `DEVICE` | Show/set devices (the CP/M 3 name — no MS-DOS nod). Lists console/keyboard/LST/CON/NUL and drives; sets console colours from a named palette, font size (scale 1-4), and cursor style (BLOCK/UNDERLINE/OFF), persisted. | `DEVICE` · `DEVICE CONSOLE COLOR=GREEN ON BLACK` · `DEVICE CONSOLE FONT=2` (1-4; LARGE/NORMAL aliases) · `DEVICE CONSOLE CURSOR=UNDERLINE` · `DEVICE CONSOLE RESET` |

IMPORT/EXPORT details: the stick may be MBR- or GPT-partitioned
or a bare FAT volume; FAT12/16/32 with long filenames and
subdirectories (read side) are supported, writes go to the root
folder with 8.3 names. exFAT sticks are recognised and refused
with a message saying to reformat as FAT32. The stick is reached
through BDOS function 103, whose candidate list is USB storage
only and excludes actual CP/M filesystems (valid superblock, or
the install layout) by construction (kernel-side), so
IMPORT/EXPORT can never write the CPM64 system disk. A FAT stick
assigned a candidate drive letter (e.g. C:, "no CP/M filesystem")
is still offered and read as FAT. Every IMPORT/EXPORT rescans
USB (enumeration retries slow sticks), so plugged-in or swapped
sticks are found; `IMPORT /DIAG` shows enumeration failures,
which devices are offered/excluded and why, and the partition/
BPB details.

Colours: BLACK BLUE GREEN CYAN RED MAGENTA BROWN WHITE GRAY
BRIGHTBLUE BRIGHTGREEN BRIGHTCYAN BRIGHTRED BRIGHTMAGENTA YELLOW
BRIGHTWHITE AMBER PHOSPHOR. A colour change recolours the whole
screen at once and clears with the new background.

## BASIC

In the tradition of BASIC-E by **Gordon Eubanks, its original
author**. The CPM64 implementation is by Brett Bensley and Mark
Bensley; independent work, not affiliated with or endorsed by
Gordon Eubanks.

Develop and test in the interpreter, then compile:

```
A>BASIC
10 PRINT "HELLO"
20 FOR I=1 TO 5: PRINT I*I;: NEXT I
30 PRINT " DONE"
RUN
SAVE HELLO
COMPILE
SYSTEM
A>HELLO
```

`BASIC file.BAS` loads and runs a program; `BASIC COMPILE
file.BAS [out.BIN]` compiles from the command line. Bare
`COMPILE` in the interpreter prompts `Output file [NAME.BIN]:`
(Enter takes the default) and shows a `- \ | /` spinner while
writing; Ctrl-C cancels and removes the partial file. LIST
shows lines in number order; the stored source order (and
fall-through) is preserved. COMPILE
writes the BASICRT runtime stub padded to 192 KiB with the
program's bytecode appended — a standalone native CPM64 program
that runs from `A>` with no BASIC present. Interpreter and
compiled program execute the same bytecode on the same VM, so
what you test is what you ship. `HELLO.BAS` and `DEMO.BAS` are
seeded on the disk.

Language: classic BASIC-E first, so old `.BAS` source text runs
as written. PRINT (with `;` and `,` separators, 14-column comma
zones, `TAB(n)`/`POS`), INPUT with prompt (one line, fields
separated by commas or blanks, re-entered if the count is
wrong), LET (optional), IF/THEN/ELSE (THEN line-number is a
GOTO), FOR/NEXT/STEP (TO and STEP re-evaluated at NEXT, STEP 0
loops until exited), ON expr GOTO/GOSUB line lists, GOTO/GO TO,
GOSUB/GO SUB, RETURN, DEF FN user functions (`DEF FNA(X,Y)=...`,
string functions too), DIM arrays (`DIM A(10)` is 0..10,
multi-dimension, several arrays per DIM), DATA/READ/RESTORE
(unquoted DATA strings allowed), REM/REMARK, STOP, END (ends the
source program). Identifiers may be long and dotted
(`PAY.RECORD.FILE.NUMBER.76`); line numbers are labels and need
not ascend; a backslash at end of line continues a statement; a
leading `$` compiler-option line is accepted and ignored.
Numbers are floating point; `$` variables hold strings, `%`
variables integers. Operators `+ - * / MOD ^ **` (power),
`= <> < > <= >=` and word forms `EQ NE LT LE GT GE`,
`NOT AND OR XOR` bitwise with -1 for true; `+` joins strings.
Functions: ABS INT SGN SQR SIN COS TAN ATN EXP LOG COSH SINH
RND LEN VAL STR$ CHR$ (modulo 128) ASC LEFT$ RIGHT$ MID$ FRE POS
TAB, plus INSTR UPPER$ LOWER$ EOF. File I/O, classic form:
`FILE name$` opens sequentially (first file is #1, up to six
open), `FILE name$(reclen)` opens blocked records for random
access; `PRINT #n; list`, `READ #n; vars`, and the random forms
`PRINT #n, record; list` / `READ #n, record; vars`;
`IF END #n THEN line` traps end of file; `CLOSE n[, n]`. Fields
in files are comma/blank delimited, strings may be quoted,
blocked records are blank-padded to their length. The CPM64
forms `OPEN "F.TXT" FOR INPUT|OUTPUT|APPEND AS #1`,
`PRINT #1; ...`, `INPUT #1, A$`, `CLOSE #1`, `EOF(1)` work
alongside, as do the CBASIC-style spellings old programs use:
`FILE "TEST.DAT"(1)`, `CREATE "TEST.DAT" AS 1` (create/truncate),
`OPEN "TEST.DAT" AS 1` (existing file, read/write),
`INPUT #1; LINE$; NUM` (comma-separated fields; one variable
reads a whole line), `DELETE 1` / `DELETE "TEST.DAT"`, and bare
`CLOSE` for all channels. Console: `COLOR "GREEN","BLACK"` (DEVICE palette
names), `FONT 1` to `FONT 4`, `CLS`. Errors are friendly and
name the line.

**No PEEK, no POKE** — deliberately dropped. 8080 port access
(`INP`/`OUT`) is likewise not part of CPM64 BASIC; those parse,
then explain themselves if executed. Programs reach the
operating system through `BDOS(fn, arg)`, which returns the A
register (HL for functions 12/24/29), e.g. `PRINT BDOS(12,0)`.

Honest limits: no graphics beyond COLOR/FONT/CLS, file channels
buffer whole files in memory, direct-mode variables do not
persist between lines, compiled programs need BASICRT on the
disk at compile time (not at run time), array size caps at
65536 elements, and numbers carry f64 precision rather than the
original seven digits (old programs print the same, occasionally
with more digits).

### DEVICE.CFG

`DEVICE` persists colours, font size, and cursor style in **`A:DEVICE.CFG`** — plain text,
easy to read, understand, and edit (ED can edit it on-machine);
applied at boot before the banner. `#` lines are comments,
settings are simple `KEY=VALUE` lines, defaults are documented
in the file itself, and the parser is forgiving: case and spaces
do not matter, unknown lines are ignored with a warning (shown
by `DEVICE`), never a failure. When `DEVICE` rewrites the file
it preserves your comments and other lines, changing only the
colour/font/cursor values in place. `DEVICE CONSOLE RESET` removes it.

```
# CPM64 device configuration
# Written by DEVICE; edit freely with ED, then reboot.
# Lines starting with # are comments. Settings look like:
#   KEY=VALUE
# Unknown lines are ignored (DEVICE warns, nothing breaks).
#
# Console colours. Names: BLACK BLUE GREEN CYAN RED MAGENTA
# BROWN WHITE GRAY BRIGHTBLUE BRIGHTGREEN BRIGHTCYAN
# BRIGHTRED BRIGHTMAGENTA YELLOW BRIGHTWHITE AMBER PHOSPHOR
# Defaults if a line is missing: FOREGROUND=BRIGHTWHITE,
# BACKGROUND=BLACK (white on black), FONT=1, CURSOR=BLOCK.
# Console font size: CONSOLE.FONT=1 to 4 (glyph scale;
# 1 normal, 2 large, 3 and 4 bigger, fewer cols/rows).
# Cursor style: CONSOLE.CURSOR=BLOCK (blinking block),
# UNDERLINE, or OFF.
CONSOLE.FOREGROUND=GREEN
CONSOLE.BACKGROUND=BLACK
CONSOLE.FONT=2
CONSOLE.CURSOR=BLOCK
```


## On-disk format (CP/M filesystem)

Documented in `crates/cpmfs/src/lib.rs`; summary:

* 512-byte sectors, 128-byte records, 2048-byte blocks, 8 MiB disk (16384 sectors).
* Sector 0: superblock, magic `CPM64FS\0` (total sectors 16384, block size 2048, directory entries and data-start sector — geometry is read from the superblock at mount).
* Directory from sector 1: 256 entries × 32 bytes on disks formatted since v0.5.0 (classic CP/M layout: user, 8-char name, 3-char ext, extent, record count, 8 × 2-byte block numbers). Disks formatted earlier with 64 entries still mount — mount honours the superblock geometry.
* Block N lives at sector (data start) + N·4: data start 17 on new disks, 5 on 64-entry disks. Extent = 8 blocks = 16 KiB = 128 records.
* `file_size` is record-rounded (total records × 128); reads past the written bytes in the last record return zeros.
* Deviation: the superblock stores `total_blocks = 4095`, but only blocks fully inside the disk are usable (1–4090 new format, 1–4093 old) — block 0 is the "unused" sentinel in directory entries.

## Build

Prerequisites (installed by `apt` on Debian/Ubuntu; Rust via rustup):

```sh
apt-get install -y qemu-system-x86 ovmf
rustup toolchain install nightly
rustup component add --toolchain nightly llvm-tools-preview rust-src
rustup target add --toolchain nightly x86_64-unknown-none
```

Build everything (transient programs → disk image → kernel → UEFI image):

```sh
./build.sh
```

This produces `disk/*.bin` transients, `disk/cpm.img` (8 MiB CP/M disk),
`disk/boot.img` (UEFI boot image) and `disk/install.img` (single
install image — boot image + CP/M disk in one GPT disk, see
[Install on real hardware](#install-on-real-hardware)).

Prebuilt disk images are attached to each
[GitHub release](https://github.com/bdbensley/CPM64/releases)
(`install.img`, `boot.img`, `cpm.img`, plus an install zip with the
scripts) — they are release assets, not in git, since `install.img`
exceeds GitHub's 100 MiB file limit. A source ZIP download therefore
has no `disk/` images; grab them from the release or build them.

## Run

```sh
./run.sh
```

Boots QEMU interactively (serial console on stdio, no graphical
display). Type at the `A>` prompt; `BYE` shuts QEMU down cleanly.
Ctrl-A X quits the QEMU monitor if you get stuck.

```
CPM64 v0.3.6 -- native 64-bit CP/M
Booting...
USB: xHCI controller at PCI 00:03.0 (8 ports)
USB: port 2 storage 46f4:0001 slot 1
USB: port 5 keyboard 0627:0001 slot 3
USB keyboard ready
Disk: USB CP/M filesystem found on install image (drive A:)
Drive B: USB storage slot 2 LUN 0 (USB disk)

CPM64 v0.3.6 -- native 64-bit CP/M
In tribute to Gary Kildall (1942-1994), creator of CP/M.
(C) 2026 Bensley Computers. Type DIR to list files, DRIVES to list drives, USB to rescan USB, HELLO to run the demo.
A>DIR
HELLO  HELLO.TXT  README.TXT
A>TYPE HELLO.TXT
Hello from drive A!
This is a sample text file for TYPE.

A>HELLO
Hello from native CP/M!
A>DRIVES
A: ATA disk (ATA drive 1) [logged in] (current)
B: RAM disk (embedded RAM disk)
A>B:
B>SAVE 1 NOTES.BIN
B>A:
A>DIR B:
HELLO  HELLO.TXT  NOTES.BIN  README.TXT
A>Z:
No drive Z:
A>BYE
```

## Install on real hardware

The OS runs on real UEFI hardware from a single USB stick or an
internal HDD/SSD (SATA in AHCI mode, or NVMe). One image carries
everything: the bootloader + kernel on the EFI system partition
(ESP, with the fallback `EFI/BOOT/BOOTX64.EFI` path, so no NVRAM
boot entry is needed — pick the disk in the firmware boot menu),
and the CP/M filesystem at a fixed offset on the same disk.

### Build the install image

```sh
./build.sh        # also produces disk/install.img (136 MiB)
```

### Write it to a USB stick

```sh
lsblk                          # find your stick, e.g. /dev/sdb
sudo ./install-usb.sh /dev/sdb
```

The script shows `lsblk` for the target, makes you type the device
name back to confirm (or pass `--yes`), then writes the image with
`dd bs=4M conv=fsync` and `sync`. For an internal HDD/SSD instead (SATA or NVMe), either write the
image from a host Linux machine:

```sh
lsblk                          # find the disk, e.g. /dev/sda or /dev/nvme0n1
sudo ./install-disk.sh /dev/nvme0n1
```

or boot the USB stick on the target machine and install from
CP/M itself — no host computer needed:

```
A>INSTALL
Install source: USB storage slot 1 LUN 0 (136 MiB)
Disks:
  1: NVMe ns1 <model> (512 MiB)
  2: USB storage slot 1 LUN 0 (136 MiB) [source]
INSTALL n installs CPM64 onto disk n, ERASING it.
A>INSTALL 1
INSTALL will ERASE disk 1: NVMe ns1 <model> (512 MiB)
ALL data on that disk will be destroyed.
Type ERASE 1 to confirm: ERASE 1
...
Installed on NVMe ns1 <model> (512 MiB). Remove the stick, reboot, and pick that
disk in the firmware boot menu (Secure Boot off).
```

`INSTALL` copies the ESP and the CP/M filesystem (your files on
A: included) from the boot stick, then writes a fresh GPT sized
for the target disk (backup GPT at the end of the disk). It
refuses to install onto the source disk itself, and drive
letters backed by the target are remounted from the new
filesystem afterwards. **Installing erases the target disk** —
there is no dual-boot; the old partition table and the copied
ranges are overwritten.

**Safety warnings — read before running the installer:**

* The installer **destroys all data on the target device**. There is
  no default device: you must name it on the command line.
* With no device argument it lists the machine's disks and exits.
* It refuses to run on a partition (e.g. `/dev/sdb1`), on a device
  that is not a block device, and on the device holding the root
  filesystem or any system mountpoint (`/`, `/usr`, `/var`, `/home`,
  `/boot`, …). It unmounts other mounted partitions on the target
  (e.g. an auto-mounted USB) before writing.
* It cannot protect you from naming the *wrong* whole disk. Check
  `lsblk` (size, model, existing partitions) before confirming.
  If in doubt, unplug every USB stick except the target and re-run
  `lsblk`.

### Boot it (laptop)

Plug the stick in, boot the machine, pick the stick in the UEFI boot
menu (or set it as the first boot device). **Secure Boot must be
off** — the kernel is not signed. On a modern laptop (xHCI USB, no
PS/2, SATA in AHCI mode) you should see something like:

```
CPM64 v0.3.6 -- native 64-bit CP/M
Booting...
USB: xHCI controller at PCI 00:14.0 (16 ports)
USB: port 1 storage ....:.... slot 1
USB: port 3 keyboard ....:.... slot 2
USB keyboard ready
Disk: USB CP/M filesystem found on install image (drive A:)
Drive B: embedded RAM disk (RAM disk), changes lost on reboot

CPM64 v0.3.6 -- native 64-bit CP/M
In tribute to Gary Kildall (1942-1994), creator of CP/M.
(C) 2026 Bensley Computers. Type DIR to list files, DRIVES to list drives, USB to rescan USB, HELLO to run the demo.
A>
```

The built-in laptop keyboard is usually a USB HID device behind
the xHCI controller (often behind an internal hub), so it works
the same way an external USB keyboard does. A: is the boot stick
itself — files saved on A: **persist across reboots**. Plug in a
second stick and it becomes B: (or run `USB` to rescan after
plugging one in; it takes the next free letter). A stick with no
CP/M filesystem still gets a letter so you can `FORMAT` it — that
erases the stick and writes the 8 MiB CP/M filesystem at sector 0
(the rest of the stick is unused; there is no FAT support, so the
stick will not be readable as files by Windows/Linux afterwards).

Internal disks (AHCI SATA, NVMe) are probed after ATA and before
USB: an internal disk carrying a CP/M filesystem — an installed
system disk, or a data disk — wins A: over the boot stick, which
takes the next letter. An internal disk with no CP/M filesystem
gets a letter after the mountable filesystems so `FORMAT` (or
`INSTALL`) has a target; its DRIVES label says so, and `FORMAT`
on it erases the start of the disk. Booting from an installed
internal disk prints e.g.:

```
AHCI: AHCI port 0 <model> (<size> MiB)
NVMe: NVMe ns1 <model> (<size> MiB)
Disk: NVMe disk CP/M filesystem found on install image (drive A:)
```

### The fixed offset — why the CP/M disk lives at LBA 262144

Before v0.3.0 the kernel had no USB driver and could only talk to
ATA (IDE ports `0x1F0`), so it could not read a filesystem off the
USB stick at runtime. The install image layout solves that, and
still does on machines where USB enumeration fails:

1. **Embedded RAM disk.** The full 8 MiB CP/M image is compiled into
   the kernel (`include_bytes!`). The bootloader already loads the
   kernel into RAM, so this works on any UEFI machine regardless of
   boot device. Writes live in RAM only — **lost on reboot**.
2. **Probing at a fixed offset.** The same image also carries the
   CP/M filesystem at a fixed LBA. The kernel probes ATA drives,
   internal AHCI/NVMe disks, *and USB storage* at that offset, so
   the boot stick (or an installed internal disk) is persistent
   storage (see [Drive table at boot](#drive-table-at-boot)).

The offset is **LBA 262144 (128 MiB)** — `INSTALL_CPM_LBA` in
`crates/cpmfs/src/lib.rs`, the single source of truth shared by
`tools/mkinstall` (builds the image) and the kernel (probes it).
128 MiB is far beyond the boot image size (the EFI system partition
is ~15 MiB once the kernel embeds the 8 MiB CP/M image), so the
offset stays stable as the kernel grows. `mkinstall` refuses to
build if the boot image ever outgrows it.

Install image layout (512-byte sectors, 278561 total = 136 MiB):

| LBA range | Contents |
|---|---|
| 0 | Protective MBR |
| 1 | Primary GPT header |
| 2–33 | Primary partition entries |
| 34–~30753 | Partition 1: EFI system partition (bootloader + kernel) |
| ~30754–262143 | Zero padding |
| 262144–278527 | Partition 2: CP/M filesystem (`CPM64FS`, 8 MiB) |
| 278528–278559 | Backup partition entries |
| 278560 | Backup GPT header |

The 33 sectors after the CP/M filesystem hold the relocated backup
GPT, so the backup GPT never overlaps the filesystem: the CP/M
partition's last LBA is exactly the last usable LBA.

### Remaining real-hardware caveats

* **UEFI only, Secure Boot off.** No legacy BIOS boot, no signed
  kernel.
* **USB is xHCI only, polled.** Modern laptops are xHCI-only,
  which is what the driver targets. Very old machines with only
  UHCI/EHCI USB get no USB keyboard/storage (PS/2 + ATA still
  work). Everything is polled — no interrupts — which is fine for
  a keyboard and sector-at-a-time disk I/O. Only the first xHCI
  controller found is used. External hubs are enumerated;
  hot-plug is via the `USB` rescan command, not automatic, and
  removing a stick that backs a drive letter makes that drive
  report I/O errors until reboot.
* **Internal disks: AHCI or NVMe mode, not RAID/VMD.** SATA is
  driven through AHCI (the default on modern laptops); the old
  ATA PIO driver still covers IDE/legacy mode on the classic
  ports. NVMe SSDs are driven directly. Intel RST / RAID / VMD
  mode hides the disks behind a different PCI class and is **not**
  supported — switch the firmware storage mode to AHCI (SATA) or
  NVMe. Note that switching modes can stop an existing Windows
  install on that disk from booting; installing CPM64 erases
  the disk anyway (no dual-boot).
* **Drive letters are plain A:-Z:.** A:/B: are the first
  mountable filesystems (ATA, then internal AHCI/NVMe, then USB)
  with RAM-disk fallbacks; further filesystems and unformatted
  internal/USB disks take C: onward. Empty slots report
  `No drive X:`.
* **No TRIM.** NVMe Dataset Management / SATA TRIM are never
  sent; the 8 MiB CP/M filesystem reuses its blocks in place.
  4K-native logical sectors work via read-modify-write.
* **Keyboard: USB HID boot protocol + PS/2 + serial.** US layout,
  shift/caps/ctrl (Ctrl-letter gives CP/M control codes). No mouse.
* **QEMU is not real hardware.** USB boot/storage/keyboard and
  `INSTALL` to an internal AHCI disk (including booting from
  that disk with no stick present) are verified on a real Dell
  laptop (see above); USB, AHCI, NVMe, and the
  install-from-stick flow are also verified in QEMU (see
  below). Real laptops vary: xHCI quirks,
  internal-hub topology, firmware handoff, port routing on
  older Intel chipsets (ports routed to a companion EHCI
  controller are not switched to xHCI), AHCI controller
  variants, and NVMe quirks.

## Test

Host unit tests (cpmfs, bdos, ccp, bios, mkdisk, mkinstall):

```sh
cargo test -p cpmfs -p bdos -p ccp -p mkdisk -p mkinstall
cargo +nightly test -p bios   # bios needs nightly (x86_64 crate uses #![feature])
```

Automated QEMU test (boots the OS, drives it over serial: DIR, TYPE
HELLO.TXT, HELLO, DRIVES, B: switching with a SAVE on B:, DIR B:,
an absent-drive Z: check, BYE; asserts the expected output and no
panic):

```sh
./test.sh
```

Install-path QEMU tests (single-drive IDE boot with persistence
across a reboot, and UHCI USB-storage boot on the embedded RAM
disk):

```sh
./test-install.sh
```

Laptop QEMU test (xHCI only, no IDE: boot stick = A: persistent,
data stick = B:, blank stick = C: + `FORMAT`, USB keyboard typed
via QEMU monitor `sendkey`, persistence across reboot; then the
same with keyboard/data stick behind a USB hub):

```sh
./test-usb.sh
```

Internal-disk QEMU tests (boot from AHCI and NVMe disks with
persistence; install from the USB stick onto blank NVMe and AHCI
disks — source refusal and wrong-confirmation cancel checked —
then boot from the internal disk alone):

```sh
./test-internal.sh
```

## How to write a native program

1. Create a `no_std`, `no_main` binary crate depending on `cpm64-sys`:

```rust
#![no_std]
#![no_main]
use cpm64_sys::*;

#[no_mangle]
pub extern "C" fn main() -> i32 {
    print_str("Hello from native CP/M!\r\n");
    0
}
```

2. Link it at `0x400100` with a linker script (see
   `crates/hello/link.ld`): `ENTRY(_start)`, `. = 0x400100;`, and put
   `.text._start` first (the kernel jumps to the load address).

3. Build it as a **static, non-PIE** flat binary — this is essential.
   A PIE binary loads function addresses from the GOT, which is all
   zeros in a flat binary (no dynamic linker), so it would jump to
   address 0 and triple-fault. Use:

```sh
RUSTFLAGS="-C link-arg=-Tlink.ld -C relocation-model=static" \
  cargo +nightly build --target x86_64-unknown-none -p <your-program>
llvm-objcopy -O binary target/x86_64-unknown-none/debug/<your-program> <your-program>.bin
```

4. Put the binary on the disk: add it to `tools/mkdisk` (or copy it
   into `disk/` and rebuild the image with `mkdisk`), then run it
   from the CCP by typing its name (`HELLO` — no extension, or
   `<name>.BIN`).

The `cpm64-sys` API: `print_str`, `print_char`, `read_char`,
`read_line`, `set_dma`, `get_version` (CP/M compatibility level),
`CPM64_VERSION` (native OS version), `get_current_disk`,
`select_disk`, `get_login_vector`, `get_readonly_vector`,
`write_protect_current_disk`, `reset_drives`, `reset_disk_system`,
`get_memory_info` (100), `get_drive_info` (101), console-colour wrappers (102), `args()`, `search_first`/`search_next`, `read_file`/`write_file`,
and the `Fcb` type (`new` / `new_on_drive` / `set_drive`, plus
`open`/`close`/`make`/`delete`/`read_seq`/`write_seq`/
`read_random`/`write_random`/`set_random_record`), plus `exit`.
The FCB drive byte is honored by every BDOS file function
(0 = current drive, 1 = A:, ..., 26 = Z:), and open/make stamp
the resolved drive back into the FCB.

## BDOS-entry ABI (for programs)

The kernel jumps to the program entry (`0x400100`) with:

* **RBX** = address of the BDOS entry:
  `extern "C" fn bdos_entry(func: u64, arg1: u64, arg2: u64) -> u64`
* **RSP** = top of a fresh 64 KiB stack (mapped at `0x600000..0x610000`),
  with the kernel's exit stub address pushed (so a bare `ret` returns
  to the kernel).

`cpm64-sys` captures RBX in `_start` and uses it for every BDOS call.
`bdos(func, arg1, arg2)` returns a packed value: low byte = A,
bits 8–39 = HL (32 bits wide so the A:-Z: login/read-only vectors
fit; the low 16 bits keep their CP/M 2.2 meaning).

Program memory layout:

| Address | Contents |
|---|---|
| `0x400000..0x400100` | Zero page (like CP/M page 0). Command tail at `0x400080`: `[len, chars...]` (the default DMA). |
| `0x400100` | Program entry (flat binary linked here). |
| `0x400080` | Default DMA (program base + `0x80`). |
| `0x400100..0x480000` | Program image (loader rejects overlap with the heap). |
| `0x480000..0x500000` | Program heap (512 KiB, bump allocator in `cpm64-sys`, zeroed each run). |
| `0x600000..0x610000` | Program stack (64 KiB), RSP starts at `0x610000`. |

BDOS function 0 (system reset) returns to the CCP. A bare `ret`
from the program also returns to the CCP (via the exit stub).

### BDOS function 100: get memory information (CPM64 extension)

Function 100 is a CPM64 extension, numbered well clear of the
CP/M 2.2 functions (0–37) and CP/M Plus additions. DE (arg1)
points at a caller-supplied parameter block whose first `u32`
holds the buffer capacity in bytes (at least 128). On success
the BDOS fills the block and returns A=0, HL=layout version (1);
if the address is 0 or the capacity is too small it returns
A=0xFF, HL=required size (and writes the required size into the
block when capacity allows). All fields are little-endian at
fixed offsets; future versions may append fields, version-1
offsets will not move:

| Offset | Type | Field |
|---|---|---|
| 0 | u32 | `size` (in: capacity, out: bytes written = 128) |
| 4 | u32 | `version` (= 1) |
| 8 | u64 | `total_usable_ram` — all usable RAM in the UEFI map |
| 16 | u64 | `allocator_ram` — pool at/above 16 MiB the kernel allocates frames from |
| 24 | u64 | `free_ram_estimate` — pool bytes not yet handed out (bump allocator; only decreases until reboot) |
| 32 | u64 | `kernel_heap_size` (32 MiB) |
| 40 | u64 | `kernel_heap_free` — live figure at call time |
| 48 | u64 | `program_base` (0x400000) |
| 56 | u64 | `program_entry` (0x400100) |
| 64 | u64 | `program_max_image_size` — largest flat binary the loader accepts (1 MiB − 4 KiB) |
| 72 | u64 | `program_region_size` — bytes mapped for zero page + image (1 MiB) |
| 80 | u64 | `stack_base` (0x600000) |
| 88 | u64 | `stack_size` (64 KiB) |
| 96 | u64 | `stack_top` (0x610000, initial RSP) |
| 104 | u64 | `page_size` (4096) |
| 112 | u64 | `default_dma` (0x400080) |
| 120 | u64 | `flags` — bit 0: heap-free is live; bit 1: free-RAM estimate is live |

The program region was raised to 1 MiB in v0.4.0 (stack moved to
0x600000, heap at the region's top 512 KiB); function 100 exists
so programs can ask instead of assuming any of this. In Rust, `cpm64_sys::get_memory_info()` wraps the
call and returns a typed `MemoryInfo`. Type `MEMINFO` at the
prompt to see it on your machine.

### BDOS functions 101/102/103: drive info, console colours, raw removable sectors (CPM64 extensions)

Same versioned parameter-block handshake as function 100
(capacity in the first `u32`; A=0/HL=version on success,
A=0xFF/HL=required size on a too-small buffer).

* **101 get drive info** (64-byte block): drive byte in at
  offset 8 (0=A..25=Z, 0xFF=current); out: kind code, logged-in,
  read-only, block size, capacity/free/used bytes, directory
  entries total/used, user number. A=0xFE if the drive is absent.
  `cpm64_sys::get_drive_info()`. STAT is built on it.
* **102 console colours/font** (32-byte block, layout v2): op at
  offset 8 (0=get, 1=set colours, 2=reset white-on-black +
  normal font, 3=clear screen, 4=set font scale), fg/bg
  `0xRRGGBB` at offsets 12/16, font scale (1/2) at offset 20,
  values in effect returned there. A=0xFE if unsupported.
  `cpm64_sys::get/set/reset_console_colors()`, `clear_screen()`,
  `get/set_font_scale()`.
  DEVICE is built on it.
* **103 raw removable-device sectors** (128-byte block): op at
  offset 8 (0=list, 1=read, 2=write, 3=flush), index/device_id/
  sector count/LBA/buffer address in, capacity/flags/label out
  on list. Only USB storage that is not a mounted CP/M volume is
  ever offered (system/boot disk excluded kernel-side, internal
  disks never offered); buffers must lie in the program region
  or stack; at most 128 sectors per call.
  `cpm64_sys::raw_device_list/read/write/flush()`.
  IMPORT/EXPORT are built on it.

## Boot path

**UEFI via the `bootloader` crate (0.11.17)** — the primary (and only)
path. The bootloader crate handles long mode, GDT, paging, the
framebuffer and the memory map; the `runner` builds a GPT disk image
with an EFI system partition (`disk/boot.img`) and QEMU boots it with
OVMF. The GRUB/multiboot2 fallback was not needed and is not
implemented.

QEMU command (see `crates/runner/src/main.rs` and `tests/drive_test.py`):

```
qemu-system-x86_64 -m 128 \
  -drive if=pflash,format=raw,unit=0,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
  -drive if=pflash,format=raw,unit=1,file=<copy of OVMF_VARS_4M.fd> \
  -drive file=disk/boot.img,format=raw,if=ide,index=0 \
  -drive file=disk/cpm.img,format=raw,if=ide,index=1 \
  -serial stdio -display none \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04
```

The CP/M disk is the second IDE drive (primary slave, index 1); the
kernel's ATA driver reads it as drive 1. `BYE` writes to the
isa-debug-exit port (0xF4), which makes QEMU exit (code 1 = clean
shutdown; the runner maps it to success).

## Drive table at boot

The BDOS owns a 26-entry drive table (A:-Z:). Each populated slot
is an independent CP/M filesystem with its own login and read-only
state; the FCB drive byte (0 = current, 1 = A:, ..., 26 = Z:)
routes every file operation. BDOS function 24 returns the login
vector (bit i = drive i logged in; 32 bits natively, low 16 bits
are the classic A:-P: vector), function 37 resets (logs out) the
drives named in its mask so the next access re-reads their
directories, and function 28/29 write-protect the current drive
and report the read-only vector. In the CCP, `B:` switches drives
(an absent drive reports `No drive X:` and changes nothing),
drive prefixes (`DIR B:`, `TYPE B:FILE.TXT`, `SAVE 1 B:F.BIN`,
`B:HELLO`) act on that drive without switching, and `DRIVES`
lists the populated slots.

At boot the kernel collects mountable CP/M filesystems in
priority order — four ATA candidates (drive 1 sector 0, drive 0
sector 0, drive 0 at LBA 262144, drive 1 at LBA 262144), then
internal AHCI/NVMe disks, then every USB mass-storage LUN in
enumeration order (filesystem at sector 0 for a data disk/stick,
else at LBA 262144 for an installed system disk or the
boot/install stick) — and assigns letters:

* **A:** is the first mountable filesystem. If none probes clean,
  A: is the embedded RAM disk (the CP/M image compiled into the
  kernel; volatile).
* **B:** is the next mountable filesystem, otherwise a RAM disk:
  a copy of the embedded image, or a freshly formatted blank RAM
  disk (seeded with `BDRIVE.TXT`) when A: already is the embedded
  image.
* **C:** onward are the remaining mountable filesystems, then any
  internal/USB storage with no CP/M filesystem yet — those get a
  letter so `FORMAT C:` (or `INSTALL`) can prepare them, but
  selecting one fails to log in until formatted.

There are no special drive names: internal and USB storage are
plain letters, exactly like ATA. The boot screen prints a `Disk:`
line for A: and a `Drive X:` line for every other populated
letter. ATA, internal, and USB drives persist across reboots;
RAM disks do not.
Sticks plugged in after boot are picked up by the CCP `USB`
command (rescan) and take the next free letters.

## Known limitations (v0.4)

* **Ring 0 only.** Everything (kernel, CCP, programs) runs in ring 0
  with no privilege separation or memory protection — authentic to
  CP/M, and it keeps v1 tractable.
* **Polling everything, no IDT/interrupts.** PS/2, serial, and USB
  (xHCI event ring) are all polled; there is no interrupt
  descriptor table. A CPU fault with no IDT triple-faults and
  resets the machine.
* **USB: xHCI only, first controller, boot-protocol HID, BOT
  storage.** No UHCI/EHCI, no USB audio/network/etc., no FAT.
  Device removal is not reclaimed (slot/DMA memory leaks until
  reboot; a removed stick's drive letter reports I/O errors).
  Older Intel chipsets that route ports to a companion EHCI
  controller are not switched over to xHCI.
* **Internal storage: first AHCI + first NVMe controller,
  polled, one command at a time.** No NCQ, no ATAPI, no port
  multipliers, no RAID/VMD, no TRIM, no dual-boot install.
  AHCI disks need LBA48; NVMe namespaces are capped at 16
  probed. Logical sector sizes other than 512/4096 are skipped.
* **No real clock.** There is no timer/RTC driver yet.
* **RAM disk volatility.** RAM drives (the A:/B: fallbacks when
  no ATA/internal/USB filesystem probes clean) lose all changes
  on reboot; ATA, internal, and USB drives persist.
* **Program size limit.** Images must fit below the heap
  (entry 0x400100, heap top-of-region at 0x480000); larger
  programs fail to load. Heap is a 512 KiB bump allocator
  (no free; resets each run).
* **Program frames are leaked.** The bump frame allocator has no
  free; a program's frames are not returned when it exits (the
  *mappings* are removed so the addresses can be reused). With 128 MiB
  of RAM this is not a practical limit for v1.
* **File sizes are record-rounded.** `file_size` is total records ×
  128; `TYPE` strips trailing NUL/Ctrl-Z padding.
* **BDOS functions 38/40** are unimplemented (return 0); the
  allocation-vector and disk-parameter-block address functions
  (27/31) return 0 in the native ABI (per-drive details are
  available through BDOS function 101 / STAT instead). The
  login vector (24), read-only vector (29), write-protect (28),
  and reset-drives (37) functions are fully implemented over the
  26-drive table.
* **USER areas are not isolated yet.** `USER n` (0–15) sets the
  user number — BDOS function 32 get/set works, STAT displays
  it, and it persists across programs until reset/reboot — but
  user-area file isolation is not yet implemented: DIR, PIP,
  ED, and the other commands see all files from every user
  area, and new files are created as user 0 regardless of the
  current `USER n`. Classic CP/M user areas are separate
  namespaces; CPM64's are not yet. Planned for later.
* **No FAT support.** The disk is CP/M filesystem only.

## Roadmap

* Transient commands — **done in v0.4.0**: PIP, STAT, DUMP, ED
  (for fun and history), DEVICE with console colours.
* **ASM: deliberately deferred to other developers**, for the
  processors they need to work on. CPM64 provides the system,
  BDOS, and program format; the Rust cross-build is the
  toolchain. (DDT remains an open question for later.)
* SUBMIT batch files (CCP command queue) — next transient work.
* USER-area file isolation (separate namespaces per user
  number 0–15; today `USER n` sets the number only — see
  Known limitations). Parked for now at Brett's direction.
* **CPM64N (later):** a network version — Ethernet driver
  (Intel e1000/igb family first), then the TCP/IP stack in
  layers (ARP/IP/ICMP, UDP, TCP, DHCP/DNS) with network
  calls for programs and DEVICE showing the network device.
  Deliberately later: CPM64 solid first.

* Ring 3 + real syscalls (user/supervisor separation).
* IDT and interrupts (timer, keyboard IRQ, ATA IRQ).
* FAT filesystem support (in addition to the CP/M filesystem).
* Real-time clock driver.
* Z80/8080 `.COM` compatibility layer (optional — an 8080 emulator
  as a *program*, not in the kernel).
* Booting on real hardware (USB stick / hard disk). — **Done**
  on a real Dell laptop 2026-12-26: USB stick boot (persistent
  USB A:, internal + external keyboards,
  DIR/DRIVES/MEMINFO/HELLO), `INSTALL` onto a spare internal
  Toshiba AHCI disk, and booting from that disk through the
  firmware boot select with no stick present. Still to do:
  testing across more machines.
* More populated drives: ATA secondary channel. — **Drive table
  done in v0.2; USB mass storage, AHCI, and NVMe done in v0.3**
  (xHCI + HID keyboard, internal HDD/SSD install + run, laptop
  target).

## Tribute

CPM64 is offered in tribute to Gary Kildall (1942–1994), who created
CP/M at Digital Research and, with it, much of the shape of the
personal-computer operating system. This is an independent tribute
project by Brett Bensley and Mark Bensley; it is not affiliated with
or endorsed by Digital Research or the Kildall estate. CP/M is a
trademark of its respective owner.

## Support

Support the efforts by contributions to Venmo @Brett-Bensley-2, or
PayPal https://www.paypal.me/BrettBensley or bdbensley@gmail.com

## Terms of use - please read

**WARNING: `INSTALL` and the install scripts/images erase the target
disk or stick completely** - files, partitions, and any other
operating system on it. There is no dual-boot support and no undo;
choosing the wrong target can erase your main system.

CPM64 is provided free of charge, "as is," with no warranty of any
kind, and you use it at your own risk. Back up everything you cannot
afford to lose, verify the target and your backups before installing,
and try it first on spare hardware. To the fullest extent permitted
by law, Brett Bensley, Mark Bensley, and Bensley Computers are not
liable for lost or corrupted data, erased disks, or other damages
arising from its use. The full terms are in [`TERMS.txt`](TERMS.txt);
by installing or using CPM64 you accept them. The MIT/Apache-2.0
license files still govern your rights in the source code.

## License

CP/M64-native is dual-licensed under the MIT License and the Apache
License, Version 2.0. You may use, modify, and distribute it under
the terms of either license — see `LICENSE-MIT` and `LICENSE-APACHE`.
Copyright (c) 2026 Brett Bensley.

CPM64 disk image (v0.5.0)
==================================

This disk was built by mkdisk for the bare-metal 64-bit CP/M
operating system written in Rust. It is not an emulator image:
the kernel runs natively on x86-64 hardware and reads this
filesystem (CPM64FS) directly.

In tribute to Gary Kildall (1942-1994), creator of CP/M.
CPM64 is an independent tribute project, not affiliated with
or endorsed by Digital Research or the Kildall estate.

Drives: the BDOS drive table covers A: through Z:. ATA, internal
AHCI/NVMe disks, and USB storage (xHCI) take plain drive letters
in probe order: an installed internal disk is A:, else on a
laptop booting from USB the boot stick is A: and persists, a
second stick is B:, and so on. RAM disks fill A:/B: when nothing
else probes clean. Type DRIVES to see what is installed, B: to
switch drives, DIR B: to list another drive, USB to rescan for
newly plugged sticks, FORMAT d: to format a drive, INSTALL to
install onto an internal HDD/SSD (erases that disk).

Files on this disk:
  HELLO.TXT  - sample text file; try TYPE HELLO.TXT
  README.TXT - this file
  HELLO      - sample flat binary program
  MEMINFO    - prints memory info (BDOS function 100)
  PIP        - copy files: PIP B:=A:*.TXT, PIP CON:=README.TXT
  STAT       - drive free/used and file sizes: STAT, STAT *.TXT
  DUMP       - hex dump: DUMP HELLO.TXT
  ED         - classic line editor: ED NOTES.TXT (H for help)
  DEVICE     - devices, console colours, font size, cursor:
               DEVICE CONSOLE COLOR=GREEN ON BLACK
               DEVICE CONSOLE FONT=2 (size 1 to 4; LARGE=2)
               DEVICE CONSOLE CURSOR=BLOCK (UNDERLINE/OFF)
               DEVICE CONSOLE RESET
  DEVICE.CFG - created by DEVICE on A:; plain text, edit with ED
  BASIC      - BASIC-E style interpreter and compiler:
               BASIC, BASIC HELLO.BAS, BASIC COMPILE HELLO.BAS
               In the tradition of BASIC-E by Gordon Eubanks,
               its original author. No PEEK, no POKE;
               BDOS(fn,arg) reaches the OS.
  IMPORT     - copy files from a FAT USB stick: IMPORT, IMPORT *.BAS
  EXPORT     - copy files to a FAT USB stick: EXPORT DEMO.BAS
               Stick must be FAT12/16/32 (not exFAT), formatted by
               Linux/Windows/Mac. The CPM64 system disk is never
               offered and cannot be written by these commands.
  BASICRT    - runtime stub COMPILE uses; not run by itself
  HELLO.BAS  - sample BASIC program
  DEMO.BAS   - BASIC demo: arrays, DATA, files, colour

Shutdown: type BYE or SHUTDOWN. Drives are synced, then the
machine powers itself off (ACPI) or says it is safe to switch
off. Writes reach the disk as they happen (no write cache),
so switching off at the A> prompt is safe too -- just avoid
powering off in the middle of a write or INSTALL.

Note: USER n sets the user number (STAT shows it), but
user-area file isolation is not yet implemented: all files
are visible from every user area, and new files are created
as user 0. Planned for later.

Format: 512-byte sectors, 2048-byte blocks, 128-byte records,
8 MiB disk, 256 directory entries. See crates/cpmfs for the
filesystem implementation.

#!/usr/bin/env python3
"""QEMU end-to-end test for IMPORT/EXPORT: boot stick (CPM64) plus
a second USB stick carrying an MBR+FAT16 volume with a long-named
.BAS file, like a stick formatted by Windows/Linux. IMPORT lists
and copies it (8.3 mapping), BASIC runs the imported program,
EXPORT writes DEMO.BAS to the stick, and the host verifies the
stick image afterwards. The boot stick must never be offered as
the FAT device. Run build.sh first."""
import os, shutil, struct, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from drive_test import run_session

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WORK = "/tmp/cpm64-xfer-test"
os.makedirs(WORK, exist_ok=True)
boot = os.path.join(WORK, "boot.img")
shutil.copyfile(os.path.join(ROOT, "disk/install.img"), boot)

# --- Build a FAT16 volume (16 MiB) in an MBR partition, like a
# Windows/Linux-formatted stick, with an LFN file and a plain file.
total, spc, reserved, nfats, root_entries, fat_sectors = 32768, 2, 1, 2, 512, 64
vol = bytearray(total * 512)
vol[0:3] = b"\xeb\x3c\x90"
vol[3:11] = b"MSWIN4.1"
struct.pack_into("<H", vol, 11, 512)
vol[13] = spc
struct.pack_into("<H", vol, 14, reserved)
vol[16] = nfats
struct.pack_into("<H", vol, 17, root_entries)
struct.pack_into("<H", vol, 19, total)
vol[21] = 0xF8
struct.pack_into("<H", vol, 22, fat_sectors)
vol[43:54] = b"BRETT STICK"
vol[54:62] = b"FAT16   "
vol[510:512] = b"\x55\xaa"
root_start = reserved + nfats * fat_sectors
data_start = root_start + root_entries * 32 // 512
fat = [0] * 20000
fat[0] = 0xFFF8
fat[1] = 0xFFFF
next_cluster = 2

def add_file(idx, short11, data, lfn=None):
    global next_cluster
    pos = idx
    if lfn:
        chars = [ord(c) for c in lfn]
        parts = (len(chars) + 12) // 13
        checksum = 0
        for b in short11:
            checksum = (((checksum & 1) << 7) | (checksum >> 1))
            checksum = (checksum + b) & 0xFF
        for p in range(parts - 1, -1, -1):
            off = root_start * 512 + pos * 32
            pos += 1
            e = bytearray(b"\xff" * 32)
            e[0] = (p + 1) | (0x40 if p == parts - 1 else 0)
            e[11] = 0x0F
            e[12] = 0
            e[13] = checksum
            e[26:28] = b"\x00\x00"
            positions = list(range(1, 11, 2)) + list(range(14, 26, 2)) + list(range(28, 32, 2))
            for k, at in enumerate(positions):
                i = p * 13 + k
                ch = chars[i] if i < len(chars) else (0 if i == len(chars) else 0xFFFF)
                struct.pack_into("<H", e, at, ch)
            vol[off:off+32] = e
    cluster_bytes = spc * 512
    n = max(1, (len(data) + cluster_bytes - 1) // cluster_bytes)
    first = next_cluster
    for i in range(n):
        c = next_cluster
        next_cluster += 1
        fat[c] = 0xFFFF if i == n - 1 else c + 1
        dst = (data_start + (c - 2) * spc) * 512
        chunk = data[i*cluster_bytes:(i+1)*cluster_bytes]
        vol[dst:dst+len(chunk)] = chunk
    off = root_start * 512 + pos * 32
    e = bytearray(32)
    e[0:11] = short11
    e[11] = 0x20
    struct.pack_into("<H", e, 26, first)
    struct.pack_into("<I", e, 28, len(data))
    vol[off:off+32] = e
    return pos + 1

idx = add_file(0, b"GREET   BAS", b'10 PRINT "HELLO FROM THE STICK"\r\n20 END\r\n', "greeting program.bas")
idx = add_file(idx, b"NOTES   TXT", b"notes from windows\r\n")
for f in range(nfats):
    base = (reserved + f * fat_sectors) * 512
    for c, v in enumerate(fat):
        if base + c * 2 + 2 <= base + fat_sectors * 512:
            struct.pack_into("<H", vol, base + c * 2, v)

start = 2048
disk = bytearray((start + total) * 512)
disk[start*512:start*512+len(vol)] = vol
disk[446] = 0x80
disk[446+4] = 0x0E
struct.pack_into("<I", disk, 446+8, start)
struct.pack_into("<I", disk, 446+12, total)
disk[510:512] = b"\x55\xaa"
fat_img = os.path.join(WORK, "fatstick.img")
with open(fat_img, "wb") as fh:
    fh.write(disk)

qemu_args = [
    "-device", "qemu-xhci,id=xhci",
    "-drive", f"file={boot},format=raw,if=none,id=bootstick",
    "-device", "usb-storage,bus=xhci.0,drive=bootstick,bootindex=1",
    "-drive", f"file={fat_img},format=raw,if=none,id=fatstick",
    "-device", "usb-storage,bus=xhci.0,drive=fatstick",
]
commands = [
    "IMPORT",
    "IMPORT *.BAS /Y",
    "DIR",
    "TYPE GREETI~1.BAS",
    "BASIC GREETI~1.BAS",
    "EXPORT DEMO.BAS /Y",
    "EXPORT",
    "BYE",
]
expected = [
    ("banner", "CPM64 v0.5.0"),
    ("import list lfn", "greeting program.bas"),
    ("import list notes", "NOTES.TXT"),
    ("volume label", "BRETT STICK"),
    ("imported", "1 of 1 file(s) imported"),
    ("mapped name in dir", "GREETI~1.BAS"),
    ("type imported", "HELLO FROM THE STICK"),
    ("basic imported", "HELLO FROM THE STICK"),
    ("exported", "1 of 1 file(s) exported"),
    ("export list shows demo", "DEMO.BAS"),
]
out, failures = run_session("xfer", qemu_args, commands, expected)

# Host-side check: DEMO.BAS really landed on the FAT stick.
with open(fat_img, "rb") as fh:
    img = fh.read()
if b"DEMO    BAS" in img:
    print("[xfer] OK: DEMO.BAS directory entry on stick")
else:
    print("[xfer] FAIL: DEMO.BAS not on stick")
    failures.append("demo on stick")
if b"CPM64 BASIC DEMO" in img:
    print("[xfer] OK: DEMO.BAS contents on stick")
else:
    print("[xfer] FAIL: DEMO.BAS contents missing")
    failures.append("demo contents")

print("FAILURES:", failures if failures else "none")
sys.exit(1 if failures else 0)

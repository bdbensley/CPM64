#!/usr/bin/env python3
"""QEMU "laptop" test for CPM64 v0.3.1 USB support.

Simulates a modern laptop: xHCI-only USB, no IDE disks, no PS/2
keyboard use. Devices:
  - install.img as a USB storage stick (boots the machine; its
    CP/M filesystem at the install offset must become drive A:,
    persistent across reboot)
  - cpm.img as a second USB stick (CP/M filesystem at sector 0,
    must become drive B:)
  - a blank stick (no filesystem; must become drive C:, FORMAT-able)
  - a USB HID keyboard, driven via QEMU monitor sendkey

With --hub, the keyboard and data stick sit behind a USB hub
instead of directly on the root hub.

Session 1: boot, check USB enumeration lines and drive letters,
type DIR on the USB keyboard, SAVE files on A:/B:, FORMAT C: and
SAVE there, DRIVES, USB, BYE.
Session 2: reboot on the same stick images; the saved files must
still be there (persistence on real USB storage).

Serial and monitor are Unix sockets. Exits 0 on success.
"""

import argparse
import os
import shutil
import socket
import subprocess
import sys
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
INSTALL_IMG = os.path.join(ROOT, "disk", "install.img")
CPM_IMG = os.path.join(ROOT, "disk", "cpm.img")
OVMF_CODE = "/usr/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS = "/usr/share/OVMF/OVMF_VARS_4M.fd"
WORK = "/tmp/cpm64-usb-laptop-test"


class Session:
    def __init__(self, label, qemu_args):
        self.label = label
        self.serial_path = f"{WORK}-{label}-serial.sock"
        self.monitor_path = f"{WORK}-{label}-monitor.sock"
        for path in (self.serial_path, self.monitor_path):
            if os.path.exists(path):
                os.unlink(path)
        vars_copy = f"{WORK}-{label}-ovmf-vars.fd"
        shutil.copyfile(OVMF_VARS, vars_copy)
        cmd = [
            "qemu-system-x86_64",
            "-m", "256",
            "-drive", f"if=pflash,format=raw,unit=0,readonly=on,file={OVMF_CODE}",
            "-drive", f"if=pflash,format=raw,unit=1,file={vars_copy}",
        ] + qemu_args + [
            "-serial", f"unix:{self.serial_path},server,nowait",
            "-monitor", f"unix:{self.monitor_path},server,nowait",
            "-display", "none", "-nic", "none",
            "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
        ]
        print(f"[{label}] starting QEMU:", " ".join(cmd))
        self.proc = subprocess.Popen(
            cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, cwd=ROOT
        )
        self.output = []
        self.lock = threading.Lock()
        self.serial = self._connect(self.serial_path)
        self.monitor = self._connect(self.monitor_path)
        threading.Thread(target=self._reader, daemon=True).start()
        # Drain monitor banner.
        self.monitor.settimeout(0.5)
        try:
            self.monitor.recv(4096)
        except socket.timeout:
            pass
        self.monitor.settimeout(5)

    def _connect(self, path):
        deadline = time.time() + 15
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                s.connect(path)
                return s
            except OSError:
                time.sleep(0.2)
        raise RuntimeError(f"could not connect to {path}")

    def _reader(self):
        while True:
            try:
                chunk = self.serial.recv(4096)
            except OSError:
                return
            if not chunk:
                return
            with self.lock:
                self.output.append(chunk)

    def text(self):
        with self.lock:
            return b"".join(self.output).decode("utf-8", "replace")

    def wait_for(self, needle, timeout=60):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if needle in self.text():
                return True
            if self.proc.poll() is not None:
                return False
            time.sleep(0.1)
        return False

    def send(self, line, settle=1.2):
        print(f"[{self.label}] >>> {line}")
        self.serial.sendall((line + "\r").encode())
        time.sleep(settle)

    def sendkey(self, keys):
        """Type via the USB keyboard: list of QEMU key names."""
        for key in keys:
            print(f"[{self.label}] sendkey {key}")
            self.monitor.sendall(f"sendkey {key}\n".encode())
            time.sleep(0.35)
            try:
                self.monitor.recv(4096)
            except socket.timeout:
                pass

    def screendump(self, path):
        self.monitor.sendall(f"screendump {path}\n".encode())
        time.sleep(1.0)
        try:
            self.monitor.recv(4096)
        except socket.timeout:
            pass

    def finish(self, timeout=20):
        try:
            rc = self.proc.wait(timeout=timeout)
            print(f"[{self.label}] QEMU exited with code {rc}")
            return True
        except subprocess.TimeoutExpired:
            print(f"[{self.label}] FAIL: QEMU did not exit")
            self.proc.kill()
            return False


def check(failures, label, out, name, needle):
    if needle in out:
        print(f"[{label}] OK: {name}")
    else:
        print(f"[{label}] FAIL: {name} ({needle!r} missing)")
        failures.append(f"{label}: {name}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--hub", action="store_true",
                    help="put keyboard + data stick behind a USB hub")
    args = ap.parse_args()
    suffix = "-hub" if args.hub else ""

    for path in (INSTALL_IMG, CPM_IMG, OVMF_CODE, OVMF_VARS):
        if not os.path.exists(path):
            print(f"FAIL: missing {path} (run build.sh first / install ovmf)")
            return 1

    boot_stick = f"{WORK}{suffix}-boot.img"
    data_stick = f"{WORK}{suffix}-data.img"
    blank_stick = f"{WORK}{suffix}-blank.img"
    shutil.copyfile(INSTALL_IMG, boot_stick)
    shutil.copyfile(CPM_IMG, data_stick)
    with open(blank_stick, "wb") as f:
        f.truncate(16 * 1024 * 1024)

    if args.hub:
        devices = [
            "-device", "qemu-xhci,id=xhci",
            "-drive", f"id=bootstick,file={boot_stick},format=raw,if=none",
            "-device", "usb-storage,bus=xhci.0,drive=bootstick,bootindex=1",
            "-device", "usb-hub,bus=xhci.0,id=hub0",
            "-device", "usb-kbd,bus=xhci.0,port=2.1",
            "-drive", f"id=datastick,file={data_stick},format=raw,if=none",
            "-device", "usb-storage,bus=xhci.0,port=2.2,drive=datastick",
            "-drive", f"id=blankstick,file={blank_stick},format=raw,if=none",
            "-device", "usb-storage,bus=xhci.0,drive=blankstick",
        ]
    else:
        devices = [
            "-device", "qemu-xhci,id=xhci",
            "-device", "usb-kbd,bus=xhci.0",
            "-drive", f"id=bootstick,file={boot_stick},format=raw,if=none",
            "-device", "usb-storage,bus=xhci.0,drive=bootstick,bootindex=1",
            "-drive", f"id=datastick,file={data_stick},format=raw,if=none",
            "-device", "usb-storage,bus=xhci.0,drive=datastick",
            "-drive", f"id=blankstick,file={blank_stick},format=raw,if=none",
            "-device", "usb-storage,bus=xhci.0,drive=blankstick",
        ]

    failures = []

    # ---- Session 1 ----
    s = Session(f"usb1{suffix}", devices)
    if not s.wait_for("A>", timeout=90):
        print(s.text())
        print("RESULT: FAIL (no A> prompt)")
        s.proc.kill()
        return 1
    boot_out = s.text()
    print("---- boot output ----")
    print(boot_out)
    print("---- end boot output ----")
    for name, needle in [
        ("banner v0.3.1", "CPM64 v0.3.1"),
        ("xhci found", "USB: xHCI controller"),
        ("keyboard enumerated", "keyboard"),
        ("keyboard ready", "USB keyboard ready"),
        ("A is USB install image", "Disk: USB CP/M filesystem found on install image (drive A:)"),
        ("B is USB data stick", "Drive B: USB storage"),
        ("C is unformatted USB", "no CP/M filesystem - FORMAT to use"),
    ]:
        check(failures, "usb1", boot_out, name, needle)
    if args.hub:
        check(failures, "usb1", boot_out, "hub enumerated", "hub")

    # Type DIR on the USB keyboard (lowercase; CCP uppercases).
    s.sendkey(["d", "i", "r", "ret"])
    time.sleep(1.5)
    check(failures, "usb1", s.text(), "USB keyboard DIR", "HELLO.TXT")
    # Shift test: type HELLO with shift held per key.
    s.sendkey(["shift-h", "shift-e", "shift-l", "shift-l", "shift-o", "ret"])
    time.sleep(1.5)
    check(failures, "usb1", s.text(), "USB keyboard HELLO",
          "Hello from native CP/M!")

    s.send("DIR B:")
    s.send("SAVE 1 USBTEST.BIN")
    s.send("DIR")
    s.send("B:")
    s.send("SAVE 1 BUSB.BIN")
    s.send("DIR")
    s.send("A:")
    s.send("FORMAT C:", settle=1.0)
    s.send("Y", settle=2.0)
    s.send("DIR C:")
    s.send("SAVE 1 C:CFILE.BIN")
    s.send("DIR C:")
    s.send("DRIVES")
    s.send("USB", settle=2.0)
    s.screendump(f"{WORK}{suffix}-screen.ppm")
    s.send("BYE")
    if not s.finish():
        failures.append("usb1: qemu did not exit")
    out1 = s.text()
    print("---- session 1 output ----")
    print(out1)
    print("---- end session 1 ----")
    for name, needle in [
        ("saved on A listed", "USBTEST.BIN"),
        ("saved on B listed", "BUSB.BIN"),
        ("format prompt", "will erase ALL files on drive C:"),
        ("formatted", "Drive C: formatted"),
        ("saved on C listed", "CFILE.BIN"),
        ("drives A USB", "A: USB disk"),
        ("drives B USB", "B: USB disk"),
        ("drives C USB", "C: USB disk"),
        ("usb command lists keyboard", "keyboard"),
    ]:
        check(failures, "usb1", out1, name, needle)

    # ---- Session 2: persistence across reboot ----
    s2 = Session(f"usb2{suffix}", devices)
    if not s2.wait_for("A>", timeout=90):
        print(s2.text())
        print("RESULT: FAIL (no A> prompt on reboot)")
        s2.proc.kill()
        return 1
    s2.send("DIR")
    s2.send("DIR B:")
    s2.send("DIR C:")
    s2.send("TYPE HELLO.TXT")
    s2.send("BYE")
    if not s2.finish():
        failures.append("usb2: qemu did not exit")
    out2 = s2.text()
    print("---- session 2 output ----")
    print(out2)
    print("---- end session 2 ----")
    for name, needle in [
        ("A file persisted", "USBTEST.BIN"),
        ("B file persisted", "BUSB.BIN"),
        ("C file persisted", "CFILE.BIN"),
        ("hello.txt intact", "Hello from drive A!"),
    ]:
        check(failures, "usb2", out2, name, needle)

    for bad in ("KERNEL PANIC", "panicked"):
        if bad in out1 + out2:
            failures.append(f"forbidden: {bad}")

    if failures:
        print(f"RESULT: FAIL ({len(failures)} failure(s)): {failures}")
        return 1
    print("RESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())

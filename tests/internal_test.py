#!/usr/bin/env python3
"""QEMU tests for CPM64 internal HDD/SSD support.

Modes:
  ahci          boot install.img from an AHCI disk; A: must be the
                AHCI install image, SAVE persists across reboot.
  nvme          same from an NVMe namespace.
  install-nvme  boot the USB stick with a blank NVMe disk present,
                INSTALL onto it (typed ERASE confirmation), then
                boot from the NVMe disk alone; files persist.
  install-ahci  same, target is a blank AHCI disk.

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
OVMF_CODE = "/usr/share/OVMF/OVMF_CODE_4M.fd"
OVMF_VARS = "/usr/share/OVMF/OVMF_VARS_4M.fd"
# /tmp is a small tmpfs on the build VM; keep images under target/.
WORK = os.path.join(ROOT, "target", "cpm64-internal-test")
os.makedirs(os.path.dirname(WORK), exist_ok=True)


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

    def wait_for(self, needle, timeout=90):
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


def ahci_device(img, bootindex=None):
    dev = f"ide-hd,drive=disk0,bus=ahci0.0"
    if bootindex:
        dev += f",bootindex={bootindex}"
    return [
        "-device", "ahci,id=ahci0",
        "-drive", f"id=disk0,file={img},format=raw,if=none",
        "-device", dev,
    ]


def nvme_device(img, bootindex=None):
    dev = "nvme,drive=disk0,serial=cpm64nvme"
    if bootindex:
        dev += f",bootindex={bootindex}"
    return [
        "-drive", f"id=disk0,file={img},format=raw,if=none",
        "-device", dev,
    ]


def boot_internal_test(kind):
    """ahci / nvme: boot install.img from the internal disk."""
    failures = []
    img = f"{WORK}-{kind}.img"
    shutil.copyfile(INSTALL_IMG, img)
    devices = ahci_device(img, 1) if kind == "ahci" else nvme_device(img, 1)
    label = "AHCI" if kind == "ahci" else "NVMe"

    s = Session(f"{kind}1", devices)
    if not s.wait_for("A>"):
        print(s.text())
        print(f"RESULT: FAIL ({kind}: no A> prompt)")
        s.proc.kill()
        return 1
    boot_out = s.text()
    print(boot_out)
    for name, needle in [
        ("controller found", f"{label}:"),
        ("A is internal install image",
         f"Disk: {label} disk CP/M filesystem found on install image (drive A:)"),
    ]:
        check(failures, kind, boot_out, name, needle)
    s.send("DIR")
    s.send("DRIVES")
    s.send("HELLO")  # SAVE needs a program run first (program region)
    s.send("SAVE 1 INTERNAL.BIN")
    s.send("DIR")
    s.send("INSTALL", settle=2.0)
    s.screendump(f"{WORK}-{kind}-screen.ppm")
    s.send("BYE")
    if not s.finish():
        failures.append(f"{kind}1: qemu did not exit")
    out1 = s.text()
    print(out1)
    for name, needle in [
        ("seed files listed", "HELLO.TXT"),
        ("drives A internal", f"A: {label} disk"),
        ("saved file listed", "INTERNAL.BIN"),
        ("install lists source", "Install source:"),
    ]:
        check(failures, kind, out1, name, needle)

    s2 = Session(f"{kind}2", devices)
    if not s2.wait_for("A>"):
        print(s2.text())
        print(f"RESULT: FAIL ({kind}: no A> prompt on reboot)")
        s2.proc.kill()
        return 1
    s2.send("DIR")
    s2.send("TYPE HELLO.TXT")
    s2.send("BYE")
    if not s2.finish():
        failures.append(f"{kind}2: qemu did not exit")
    out2 = s2.text()
    print(out2)
    check(failures, kind, out2, "file persisted", "INTERNAL.BIN")
    check(failures, kind, out2, "hello.txt intact", "Hello from drive A!")
    for bad in ("KERNEL PANIC", "panicked"):
        if bad in out1 + out2:
            failures.append(f"forbidden: {bad}")
    if failures:
        print(f"RESULT: FAIL ({len(failures)}): {failures}")
        return 1
    print(f"RESULT: PASS ({kind})")
    return 0


def install_test(kind):
    """install-ahci / install-nvme: USB stick -> blank internal."""
    failures = []
    stick = f"{WORK}-install-{kind}-stick.img"
    target = f"{WORK}-install-{kind}-target.img"
    shutil.copyfile(INSTALL_IMG, stick)
    with open(target, "wb") as f:
        f.truncate(512 * 1024 * 1024)
    label = "AHCI" if kind == "ahci" else "NVMe"
    target_dev = ahci_device(target) if kind == "ahci" else nvme_device(target)
    usb_dev = [
        "-device", "qemu-xhci,id=xhci",
        "-device", "usb-kbd,bus=xhci.0",
        "-drive", f"id=bootstick,file={stick},format=raw,if=none",
        "-device", "usb-storage,bus=xhci.0,drive=bootstick,bootindex=1",
    ]

    # Session 1: boot stick, install onto blank internal disk (#1).
    s = Session(f"inst-{kind}1", usb_dev + target_dev)
    if not s.wait_for("A>"):
        print(s.text())
        print(f"RESULT: FAIL (install-{kind}: no A> prompt)")
        s.proc.kill()
        return 1
    boot_out = s.text()
    print(boot_out)
    for name, needle in [
        ("A is USB install image",
         "Disk: USB CP/M filesystem found on install image (drive A:)"),
        ("internal unformatted letter",
         "no CP/M filesystem - FORMAT erases disk start"),
    ]:
        check(failures, f"inst-{kind}", boot_out, name, needle)
    s.send("INSTALL", settle=2.0)
    check(failures, f"inst-{kind}", s.text(), "install source listed",
          "Install source: USB storage")
    check(failures, f"inst-{kind}", s.text(), "target listed first",
          f"1: {label}")
    # Refusal: disk 2 is the source stick.
    s.send("INSTALL 2", settle=2.0)
    check(failures, f"inst-{kind}", s.text(), "source refusal",
          "refusing to erase it")
    # Wrong confirmation cancels.
    s.send("INSTALL 1", settle=1.0)
    if not s.wait_for("Type ERASE 1 to confirm:", timeout=30):
        failures.append(f"inst-{kind}: no ERASE prompt")
    s.send("Y", settle=1.0)
    check(failures, f"inst-{kind}", s.text(), "wrong confirm cancels",
          "Install cancelled")
    # Real install.
    s.send("INSTALL 1", settle=1.0)
    if not s.wait_for("Type ERASE 1 to confirm:", timeout=30):
        failures.append(f"inst-{kind}: no ERASE prompt (2nd)")
    s.send("ERASE 1", settle=1.0)
    if not s.wait_for("Installed on", timeout=240):
        print(s.text())
        failures.append(f"inst-{kind}: install did not complete")
    s.send("DIR C:", settle=2.0)
    s.send("HELLO")
    s.send("SAVE 1 C:INST.BIN")
    s.send("DIR C:")
    s.send("BYE")
    if not s.finish():
        failures.append(f"inst-{kind}1: qemu did not exit")
    out1 = s.text()
    print(out1)
    for name, needle in [
        ("erase warning", "INSTALL will ERASE disk 1:"),
        ("installed", "Installed on"),
        ("remounted letter", "remounted from installed filesystem"),
        ("installed fs has seed files", "HELLO.TXT"),
        ("saved on installed disk", "INST.BIN"),
    ]:
        check(failures, f"inst-{kind}", out1, name, needle)

    # Session 2: internal disk alone (no stick), save + reboot.
    internal_only = (
        ahci_device(target, 1) if kind == "ahci" else nvme_device(target, 1)
    ) + ["-device", "qemu-xhci,id=xhci", "-device", "usb-kbd,bus=xhci.0"]
    s2 = Session(f"inst-{kind}2", internal_only)
    if not s2.wait_for("A>"):
        print(s2.text())
        print(f"RESULT: FAIL (install-{kind}: internal boot failed)")
        s2.proc.kill()
        return 1
    boot2 = s2.text()
    print(boot2)
    check(failures, f"inst-{kind}", boot2, "A is internal install image",
          f"Disk: {label} disk CP/M filesystem found on install image (drive A:)")
    s2.send("DIR")
    s2.send("HELLO")
    s2.send("SAVE 1 BOOTED.BIN")
    s2.screendump(f"{WORK}-install-{kind}-screen.ppm")
    s2.send("BYE")
    if not s2.finish():
        failures.append(f"inst-{kind}2: qemu did not exit")
    out2 = s2.text()
    print(out2)
    check(failures, f"inst-{kind}", out2, "inst file on A", "INST.BIN")

    s3 = Session(f"inst-{kind}3", internal_only)
    if not s3.wait_for("A>"):
        print(s3.text())
        print(f"RESULT: FAIL (install-{kind}: internal reboot failed)")
        s3.proc.kill()
        return 1
    s3.send("DIR")
    s3.send("BYE")
    if not s3.finish():
        failures.append(f"inst-{kind}3: qemu did not exit")
    out3 = s3.text()
    print(out3)
    check(failures, f"inst-{kind}", out3, "booted file persisted", "BOOTED.BIN")
    check(failures, f"inst-{kind}", out3, "inst file persisted", "INST.BIN")

    for bad in ("KERNEL PANIC", "panicked"):
        if bad in out1 + out2 + out3:
            failures.append(f"forbidden: {bad}")
    if failures:
        print(f"RESULT: FAIL ({len(failures)}): {failures}")
        return 1
    print(f"RESULT: PASS (install-{kind})")
    return 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("mode", choices=["ahci", "nvme", "install-ahci", "install-nvme"])
    args = ap.parse_args()
    for path in (INSTALL_IMG, OVMF_CODE, OVMF_VARS):
        if not os.path.exists(path):
            print(f"FAIL: missing {path} (run build.sh first / install ovmf)")
            return 1
    if args.mode in ("ahci", "nvme"):
        return boot_internal_test(args.mode)
    return install_test(args.mode.split("-", 1)[1])


if __name__ == "__main__":
    sys.exit(main())

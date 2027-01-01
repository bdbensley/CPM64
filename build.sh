#!/bin/bash
# Build everything for the native 64-bit CP/M OS.
# Transient programs must exist before mkdisk seeds the disk image,
# and hello before the kernel (embedded for the RAM-disk fallback).
set -e
cd "$(dirname "$0")"
source ~/.cargo/env

OBJCOPY="$HOME/.rustup/toolchains/nightly-x86_64-unknown-linux-gnu/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-objcopy"

# relocation-model=static: flat binaries, no GOT/PIE indirection.
for prog in hello meminfo pip stat dump ed device basic basicrt; do
  echo "== $prog program (flat binary) =="
  RUSTFLAGS="-C link-arg=-Tcrates/$prog/link.ld -C relocation-model=static" cargo +nightly build --target x86_64-unknown-none -p $prog
  "$OBJCOPY" -O binary "target/x86_64-unknown-none/debug/$prog" "disk/$prog.bin"
  echo "   disk/$prog.bin ($(stat -c%s disk/$prog.bin) bytes)"
done

# IMPORT/EXPORT share one crate (xfer) with two binaries.
for prog in import export; do
  echo "== $prog program (flat binary) =="
  RUSTFLAGS="-C link-arg=-Tcrates/xfer/link.ld -C relocation-model=static" cargo +nightly build --target x86_64-unknown-none -p xfer --bin $prog
  "$OBJCOPY" -O binary "target/x86_64-unknown-none/debug/$prog" "disk/$prog.bin"
  echo "   disk/$prog.bin ($(stat -c%s disk/$prog.bin) bytes)"
done

echo "== CP/M disk image =="
cargo run -q -p mkdisk -- disk/cpm.img disk/hello.bin disk/meminfo.bin disk/pip.bin disk/stat.bin disk/dump.bin disk/ed.bin disk/device.bin disk/basic.bin disk/basicrt.bin disk/import.bin disk/export.bin

echo "== kernel + UEFI boot image =="
cargo +nightly build -p runner
./target/debug/runner --image-only

echo "== single install image (boot + CP/M disk in one GPT image) =="
cargo run -q -p mkinstall -- disk/boot.img disk/cpm.img disk/install.img

echo "Build complete: disk/boot.img, disk/cpm.img, disk/install.img"

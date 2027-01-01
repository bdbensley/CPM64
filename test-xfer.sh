#!/bin/bash
# QEMU IMPORT/EXPORT test: FAT stick as second USB device.
set -e
cd "$(dirname "$0")"
./build.sh
python3 tests/xfer_test.py
echo "RESULT: test-xfer.sh PASS"

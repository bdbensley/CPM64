#!/bin/bash
# QEMU "laptop" test: xHCI + USB keyboard + USB mass storage
# (boot stick = A:, data stick = B:, blank stick = C: + FORMAT),
# persistence across reboot, then the same with keyboard/data
# behind a USB hub. See tests/usb_test.py.
set -e
cd "$(dirname "$0")"
./build.sh
python3 tests/usb_test.py
python3 tests/usb_test.py --hub
echo "RESULT: test-usb.sh PASS (direct + hub)"

#!/bin/bash
# QEMU tests for internal HDD/SSD support (AHCI + NVMe):
#   ahci / nvme          boot install.img from the internal disk,
#                        A: is the internal install image, SAVE
#                        persists across reboot.
#   install-ahci/nvme    boot the USB stick with a blank internal
#                        disk, INSTALL onto it (source refusal and
#                        wrong-confirmation cancel checked first),
#                        then boot from the internal disk alone;
#                        files persist across another reboot.
# See tests/internal_test.py.
set -e
cd "$(dirname "$0")"
./build.sh
python3 tests/internal_test.py ahci
python3 tests/internal_test.py nvme
python3 tests/internal_test.py install-nvme
python3 tests/internal_test.py install-ahci
echo "RESULT: test-internal.sh PASS (ahci + nvme + install-nvme + install-ahci)"

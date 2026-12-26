#!/bin/bash
# Write the CPM64 install image (disk/install.img) to an internal
# HDD/SSD (SATA /dev/sdX or NVMe /dev/nvme0n1). Same script as
# install-usb.sh, with --disk: same safety checks (refuses system
# disks, requires typing the device name to confirm), same dd.
# Alternative: boot the USB stick and use the CCP INSTALL command.
# In tribute to Gary Kildall (1942-1994), creator of CP/M.
#
# Usage: ./install-disk.sh /dev/sdX [--yes]
set -euo pipefail
exec "$(dirname "$0")/install-usb.sh" --disk "$@"

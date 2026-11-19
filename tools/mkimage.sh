#!/usr/bin/env bash
# Build a bootable CompactFlash image for the net4501:
#   MBR (syslinux mbr.bin) + one bootable FAT16 partition at sector 2048 containing
#   SYSLINUX (ldlinux.sys/.c32), mboot.c32, the kernel, syslinux.cfg and ELANOS.CFG.
#
# usage: tools/mkimage.sh [kernel-elf] [size-MiB]      (defaults: release build, 64 MiB)
# output: target/disk.img
#
# Test in QEMU:   tools/qemu-disk.sh       (boots the image like the board's BIOS would)
# Write to a card (DESTROYS everything on it; double-check the device with lsblk first!):
#   sudo dd if=target/disk.img of=/dev/sdX bs=1M conv=fsync status=progress
set -euo pipefail
export MTOOLS_SKIP_CHECK=1

cd "$(dirname "$0")/.."
KERNEL="${1:-target/i486-none/release/elanos}"
SIZE_MB="${2:-64}"
IMG=target/disk.img
SYSLINUX="${SYSLINUX:-/usr/lib/syslinux/bios}"
START=2048                       # partition start (sectors); 1 MiB aligned
OFFSET=$((START * 512))
PART_SECTORS=$((SIZE_MB * 2048 - START))

[[ -f "$KERNEL" ]] || { echo "kernel not found: $KERNEL (run cargo build --release)" >&2; exit 1; }

rm -f "$IMG"
truncate -s "${SIZE_MB}M" "$IMG"
echo "start=$START, size=$PART_SECTORS, type=6, bootable" | sfdisk -q "$IMG"
mkfs.fat -F 16 -n ELANOS -h "$START" --offset "$START" "$IMG" $((PART_SECTORS / 2)) >/dev/null

FS="$IMG@@$OFFSET"
STRIPPED=$(mktemp)
trap 'rm -f "$STRIPPED"' EXIT
objcopy --strip-debug "$KERNEL" "$STRIPPED"

mcopy -i "$FS" "$SYSLINUX"/{ldlinux.c32,mboot.c32,libcom32.c32} ::/
mcopy -i "$FS" tools/image/syslinux.cfg ::/syslinux.cfg
mcopy -i "$FS" tools/image/elanos.cfg ::/ELANOS.CFG
mcopy -i "$FS" "$STRIPPED" ::/elanos.elf
# A subdirectory with a long file name, to exercise the FAT driver.
mmd -i "$FS" ::/docs
mcopy -i "$FS" README.md "::/docs/elanOS README.md"

syslinux --offset "$OFFSET" --install "$IMG"
dd if="$SYSLINUX/mbr.bin" of="$IMG" bs=440 count=1 conv=notrunc status=none

echo "$IMG (${SIZE_MB} MiB):"
mdir -i "$FS" -/ ::/ | grep -vE '^\s*$|Directory for|files|bytes free' | sed 's/^/  /'

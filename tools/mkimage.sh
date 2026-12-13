#!/usr/bin/env bash
# Build a bootable CompactFlash image for the net4501:
#   MBR (syslinux mbr.bin) + one bootable FAT16 partition containing SYSLINUX
#   (ldlinux.sys/.c32), mboot.c32, the kernel, syslinux.cfg and ANKYLO.CFG.
#
# Old-style DOS layout on purpose: 255 heads x 63 sectors, partition from sector 63 to the
# end of the last whole cylinder, the layout old BIOSes expect when they guess the geometry
# from the partition table. (A 1 MiB-aligned layout also booted on the board; this is just
# the safer choice. Resets during POST seen while testing came from power-cycling, not this.)
#
# usage: tools/mkimage.sh [kernel-elf] [size-MiB]      (defaults: release build, 16 MiB)
# output: target/disk.img
#
# Test in QEMU:   tools/qemu-disk.sh       (boots the image like the board's BIOS would)
# Write to a card (DESTROYS everything on it; double-check the device with lsblk first!):
#   sudo dd if=target/disk.img of=/dev/sdX bs=1M conv=fsync status=progress
set -euo pipefail
export MTOOLS_SKIP_CHECK=1

cd "$(dirname "$0")/.."
KERNEL="${1:-target/i486-none/release/ankylosauros}"
SIZE_MB="${2:-16}"
IMG=target/disk.img
SYSLINUX="${SYSLINUX:-/usr/lib/syslinux/bios}"
HEADS=255 SPT=63
CYL_SECTORS=$((HEADS * SPT))     # 16065 sectors per cylinder
CYLINDERS=$((SIZE_MB * 2048 / CYL_SECTORS))
TOTAL=$((CYLINDERS * CYL_SECTORS))
START=$SPT                       # partition start: head 1 of cylinder 0
OFFSET=$((START * 512))
PART_SECTORS=$((TOTAL - START))

[[ -f "$KERNEL" ]] || { echo "kernel not found: $KERNEL (run cargo build --release)" >&2; exit 1; }
# A QEMU build (--features qemu) has the SC520 code stubbed out and the wrong timer clock.
if grep -aq '(qemu build)' "$KERNEL"; then
    echo "$KERNEL is a QEMU build, not for the board (run cargo build --release)" >&2; exit 1
fi

rm -f "$IMG"
truncate -s $((TOTAL * 512)) "$IMG"
echo "start=$START, size=$PART_SECTORS, type=6, bootable" | sfdisk -q "$IMG"
mkfs.fat -F 16 -n ANKYLO -g "$HEADS/$SPT" -h "$START" --offset "$START" "$IMG" $((PART_SECTORS / 2)) >/dev/null

FS="$IMG@@$OFFSET"
STRIPPED=$(mktemp)
trap 'rm -f "$STRIPPED"' EXIT
objcopy --strip-debug "$KERNEL" "$STRIPPED"

mcopy -i "$FS" "$SYSLINUX"/{ldlinux.c32,mboot.c32,libcom32.c32} ::/
mcopy -i "$FS" tools/image/syslinux.cfg ::/syslinux.cfg
mcopy -i "$FS" tools/image/ankylo.cfg ::/ANKYLO.CFG
mcopy -i "$FS" "$STRIPPED" ::/ankylo.elf
# A subdirectory with a long file name, to exercise the FAT driver.
mmd -i "$FS" ::/docs
mcopy -i "$FS" README.md "::/docs/AnkylosaurOS README.md"

syslinux --offset "$OFFSET" --install "$IMG"
dd if="$SYSLINUX/mbr.bin" of="$IMG" bs=440 count=1 conv=notrunc status=none

# The partition's CHS fields must match that geometry (start 0/1/1, end on a cylinder edge).
python3 - "$IMG" "$CYLINDERS" <<'PY'
import sys
e = open(sys.argv[1], 'rb').read(512)[446:462]
chs = lambda b: (((b[1] & 0xC0) << 2) | b[2], b[0], b[1] & 63)
want = ((0, 1, 1), (int(sys.argv[2]) - 1, 254, 63))
got = (chs(e[1:4]), chs(e[5:8]))
sys.exit(0 if got == want else f"partition CHS {got}, expected {want}")
PY

echo "$IMG ($((TOTAL / 2048)) MiB, $CYLINDERS cylinders of $HEADS/$SPT):"
mdir -i "$FS" -/ ::/ | grep -vE '^\s*$|Directory for|files|bytes free' | sed 's/^/  /'

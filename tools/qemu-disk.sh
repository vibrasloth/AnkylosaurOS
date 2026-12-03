#!/usr/bin/env bash
# Boot target/disk.img (from tools/mkimage.sh) in QEMU the way the board boots its CF card:
# BIOS -> MBR -> SYSLINUX -> mboot.c32 -> AnkylosaurOS. Exit with Ctrl-A X.
set -euo pipefail
cd "$(dirname "$0")/.."
IMG="${1:-target/disk.img}"
[[ -f "$IMG" ]] || { echo "no $IMG (run tools/mkimage.sh)" >&2; exit 1; }
exec qemu-system-i386 -cpu 486 -m 32 -nographic -serial mon:stdio -no-reboot \
    -drive file="$IMG",format=raw,if=ide,index=0 -boot c \
    -netdev user,id=n0,hostfwd=tcp:127.0.0.1:${HTTP_PORT:-4501}-:80,hostfwd=tcp:127.0.0.1:${TELNET_PORT:-4523}-:23 -device pcnet,netdev=n0,romfile= \
    -netdev user,id=n1 -device pcnet,netdev=n1,romfile= \
    -netdev user,id=n2 -device pcnet,netdev=n2,romfile= \
    "${@:2}"

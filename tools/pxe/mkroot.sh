#!/usr/bin/env bash
# Assemble a TFTP root for PXE-booting AnkylosaurOS: pxelinux + mboot.c32 + kernel.
# usage: tools/pxe/mkroot.sh [kernel-elf]   (default: target/i486-none/release/ankylosauros)
set -euo pipefail

cd "$(dirname "$0")/../.."
KERNEL="${1:-target/i486-none/release/ankylosauros}"
ROOT=target/tftp
SYSLINUX="${SYSLINUX:-/usr/lib/syslinux/bios}"

[[ -f "$KERNEL" ]] || { echo "kernel not found: $KERNEL (run cargo build --release)" >&2; exit 1; }
# A QEMU build (--features qemu) has the SC520 code stubbed out and the wrong timer clock.
if grep -aq '(qemu build)' "$KERNEL"; then
    echo "$KERNEL is a QEMU build, not for the board (run cargo build --release)" >&2; exit 1
fi

mkdir -p "$ROOT/pxelinux.cfg"
cp "$SYSLINUX"/{pxelinux.0,ldlinux.c32,mboot.c32,libcom32.c32} "$ROOT/"
cp tools/pxe/pxelinux.cfg "$ROOT/pxelinux.cfg/default"
# Strip debug info for the download (the board only loads the code; keep the unstripped
# ELF in target/ for addr2line).
objcopy --strip-debug "$KERNEL" "$ROOT/ankylo.elf"
echo "$ROOT"

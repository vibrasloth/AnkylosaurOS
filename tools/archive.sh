#!/usr/bin/env bash
# Save everything needed to rebuild and reboot AnkylosaurOS without the internet, into
# target/archive/: the pinned Rust toolchain, the SYSLINUX files, the source tree (with
# vendor/), and a stripped kernel + CF image. Copy that directory somewhere safe.
#
# Restore the toolchain on another machine:
#   tar -C ~/.rustup/toolchains -xzf rust-toolchain-<name>.tar.gz
# then build with `cargo build --release --offline`, and SYSLINUX=<dir>/bios tools/mkimage.sh.
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=target/archive
TC="$(basename "$(rustc --print sysroot)")"
SYSLINUX="${SYSLINUX:-/usr/lib/syslinux/bios}"
mkdir -p "$OUT"

cargo build --release --offline
tools/mkimage.sh >/dev/null

tar -C "$(dirname "$(rustc --print sysroot)")" -czf "$OUT/rust-toolchain-$TC.tar.gz" "$TC"
tar -C "$(dirname "$SYSLINUX")" -czf "$OUT/syslinux-bios.tar.gz" "$(basename "$SYSLINUX")"
cp "$(command -v syslinux)" "$OUT/syslinux"   # the installer mkimage.sh runs
git archive --format=tar.gz -o "$OUT/ankylosauros-src-$(git rev-parse --short HEAD).tar.gz" HEAD
gzip -c target/disk.img > "$OUT/disk.img.gz"
ls -lh "$OUT"

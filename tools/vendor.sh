#!/usr/bin/env bash
# Re-vendor all crates (ours + the standard library's, which build-std compiles) into vendor/.
# Run after changing Cargo.toml dependencies or bumping the nightly in rust-toolchain.toml.
set -euo pipefail
cd "$(dirname "$0")/.."
SYSROOT="$(rustc --print sysroot)"
rm -rf vendor
cargo vendor --versioned-dirs --sync "$SYSROOT/lib/rustlib/src/rust/library/Cargo.toml" vendor >/dev/null
echo "vendored $(ls vendor | wc -l) crates ($(du -sh vendor | cut -f1)); config already points at vendor/"

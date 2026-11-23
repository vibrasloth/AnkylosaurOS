#!/usr/bin/env bash
# PXE-boot the TFTP root in QEMU (built-in DHCP/TFTP + iPXE ROM) to test the
# same pxelinux -> mboot.c32 -> AnkylosaurOS path the real board uses.
set -euo pipefail
cd "$(dirname "$0")/../.."
ROOT="$(realpath target/tftp)"
exec qemu-system-i386 -cpu 486 -m 32 -nographic -serial mon:stdio -no-reboot \
    -boot n \
    -netdev user,id=n0,tftp="$ROOT",bootfile=pxelinux.0 -device pcnet,netdev=n0 \
    "$@"

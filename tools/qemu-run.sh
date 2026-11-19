#!/usr/bin/env bash
# Boot a kernel ELF in QEMU configured to resemble a Soekris net4501.
# Used as the cargo runner: `cargo run` -> tools/qemu-run.sh target/.../elanos
# Exit QEMU with Ctrl-A X.  DEBUG=1 waits for gdb on :1234.
set -euo pipefail

KERNEL="${1:?usage: qemu-run.sh <kernel-elf>}"
shift || true

args=(
    -cpu 486
    -m 32
    -nographic
    -serial mon:stdio
    -no-reboot
    -kernel "$KERNEL"
    # Three AMD PCnet NICs, like the net4501's Am79C973s.
    # romfile= disables the iPXE option ROMs (faster boot, quieter console).
    # eth0: host port $HTTP_PORT (default 4501) forwards to the guest's web server on :80.
    -netdev user,id=n0,hostfwd=tcp:127.0.0.1:${HTTP_PORT:-4501}-:80 -device pcnet,netdev=n0,romfile=
    -netdev user,id=n1 -device pcnet,netdev=n1,romfile=
    -netdev user,id=n2 -device pcnet,netdev=n2,romfile=
)

if [[ "${DEBUG:-0}" == "1" ]]; then
    args+=(-s -S)
    echo "QEMU waiting for gdb: gdb -ex 'target remote :1234' $KERNEL" >&2
fi

exec qemu-system-i386 "${args[@]}" "$@"

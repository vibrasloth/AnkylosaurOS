#!/usr/bin/env bash
# Serve AnkylosaurOS to the net4501 over PXE with dnsmasq. Needs root (ports 67/69).
#
#   sudo tools/pxe/serve.sh proxy  <iface>   # board on your LAN: the router keeps doing
#                                            # DHCP, we only answer PXE requests + TFTP
#   sudo tools/pxe/serve.sh direct <iface>   # board cabled straight to this PC's NIC:
#                                            # we hand out 10.45.1.x addresses ourselves
#
# Plug in the net4501's first port (eth0), then in comBIOS
# (Ctrl-P at boot) run `boot f0`, or `set BootDrive=F0 80 81 FF` to make it default.
# Rebuild with `cargo build --release` + rerun mkroot.sh; no need to restart dnsmasq
# if you only rerun mkroot.sh.
set -euo pipefail

MODE="${1:?usage: serve.sh proxy|direct <iface>}"
IFACE="${2:?usage: serve.sh proxy|direct <iface>}"
cd "$(dirname "$0")/../.."
ROOT="$(realpath target/tftp)"
[[ -f "$ROOT/ankylo.elf" ]] || { echo "run tools/pxe/mkroot.sh first" >&2; exit 1; }

args=(
    --no-daemon --log-dhcp --port=0
    --interface="$IFACE" --bind-interfaces
    --enable-tftp --tftp-root="$ROOT"
)

case "$MODE" in
proxy)
    net=$(ip -4 -o addr show dev "$IFACE" | awk '{print $4}' | head -1)
    [[ -n "$net" ]] || { echo "no IPv4 address on $IFACE" >&2; exit 1; }
    base=${net%/*}
    args+=(--dhcp-range="${base%.*}.0,proxy" --pxe-service=x86PC,"AnkylosaurOS",pxelinux)
    ;;
direct)
    if ! ip -4 addr show dev "$IFACE" | grep -q 10.45.1.1; then
        ip addr add 10.45.1.1/24 dev "$IFACE"
    fi
    args+=(--dhcp-range=10.45.1.50,10.45.1.99,12h --dhcp-boot=pxelinux.0)
    ;;
*) echo "mode must be proxy or direct" >&2; exit 1 ;;
esac

exec dnsmasq "${args[@]}"

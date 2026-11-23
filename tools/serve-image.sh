#!/usr/bin/env bash
# Serve target/disk.img (from tools/mkimage.sh) over HTTP for the board's `install` command.
# Only the image is served (from target/www/, a symlink), so rebuilding it needs no restart.
#
#   tools/serve-image.sh [iface] [port]     (defaults: the default-route interface, 8000)
#
# Then on the board: install http://<this-pc>:8000/disk.img   (or set install_url= in
# ANKYLO.CFG and just type `install`). Ctrl-C to stop.
set -euo pipefail
cd "$(dirname "$0")/.."
IFACE="${1:-$(ip route show default | awk '{print $5; exit}')}"
PORT="${2:-8000}"
IP=$(ip -4 -o addr show dev "$IFACE" | awk '{print $4}' | cut -d/ -f1 | head -1)
[[ -n "$IP" ]] || { echo "no IPv4 address on $IFACE" >&2; exit 1; }
[[ -f target/disk.img ]] || { echo "no target/disk.img (run tools/mkimage.sh)" >&2; exit 1; }
mkdir -p target/www
ln -sf ../disk.img target/www/disk.img
echo "serving target/disk.img; on the board:  install http://$IP:$PORT/disk.img"
exec python3 -m http.server "$PORT" --bind "$IP" --directory target/www

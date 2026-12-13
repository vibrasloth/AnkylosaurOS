# AnkylosaurOS

A from-scratch Rust kernel for the **Soekris net4501**: AMD Élan SC520 (486-class, 133 MHz),
64 MB RAM, 3× National Semiconductor DP83816A NICs, serial console, CF storage.

## Build & run in QEMU

```sh
cargo qemu           # QEMU build (PC timer clock, SC520 stubs) booted in QEMU; Ctrl-A X to quit
DEBUG=1 cargo qemu   # waits for gdb: gdb -ex 'target remote :1234' target/qemu/i486-none/debug/ankylosauros
cargo build --release   # board build (Élan PIT clock, real SC520 hardware)
```

Tests: `tools/test.py` builds the kernel, boots it in QEMU several times (with FAT12/16/32
test disks it makes itself) and drives the shell over the serial console. It covers boot,
memory, threads, files, ping/HTTP/telnet, and fault recovery (each `crash` kind must recover or
must halt). About 10 s after the build. `-k main` runs one boot, `--release` tests the optimized
build, `-v` shows the consoles; logs go to `target/test-logs/`. It can't replace the board:
the DP83816A and SC520 aren't emulated.

Toolchain is pinned nightly (`rust-toolchain.toml`). The custom target `i486-none.json` targets
a 486 CPU with no MMX/SSE, soft-float and 32-bit max atomics (the Élan has no CMPXCHG8B).

In the shell, `help` lists commands. The line editor has history (up/down), cursor movement
(left/right, Home/End), tab completion of command names and Ctrl-U/K/W/L/C. Ctrl-A is taken
by both QEMU and picocom, so use Home instead (or press Ctrl-A twice).

Handy commands: `mem` (memory map, frames, paging, heap), `peek`/`poke` (memory),
`in`/`out` (I/O ports), and `crash int3|ud|gp|div0|null|wp|overflow|panic` to show the fault
reporting (a fault kills only the shell's thread; a new shell starts).

## Networking

The stack (smoltcp) runs on one interface, eth0 by default, configured by DHCP. Override it
on the kernel command line (the `APPEND` line in `tools/pxe/pxelinux.cfg`):

```
APPEND ankylo.elf netif=eth1 ip=192.168.1.50/24,192.168.1.1
```

In QEMU, `cargo qemu` forwards host port 4501 to the guest's web server:
`curl http://127.0.0.1:4501/` (change with `HTTP_PORT=...`). Shell: `ifconfig`,
`ip dhcp | ip <addr/len> [gw]`, `ping <ip> [count]`, `netstat`, `nic`, `arping`.

### Network console (telnet)

`telnet <board-ip>` (port 23) gives each client its own shell (`ankylo:tty1>`), running next to
the serial one: up to two sessions at once (a third client is told they're all in use), each with
its own history; output of background threads goes to the session that started them. Kernel
messages (DHCP, sessions logging in and out) appear on the serial console only. `who` lists the
shells, `ps` shows each thread's tty. `logout` ends a session; closing the client also does
(a running command is stopped as with Ctrl-C), and a client that vanishes is dropped after ~2
minutes (TCP keep-alive). `install` and `stress mem` run in one session at a time. Settings
(cmdline or `ANKYLO.CFG`):

```
telnet_password=something   # asked before attaching; clear text, trusted LAN only
telnet=off                  # no server at all
```

Without a password anyone on the LAN gets the full shell (`poke`, `install`, `reboot`...).
A fatal fault (even one caused from a session) is only reported on serial.
In QEMU: `telnet 127.0.0.1 4523` (`TELNET_PORT=...`).

## Booting from the CF card

```sh
cargo build --release && tools/mkimage.sh     # target/disk.img: MBR + FAT16 + SYSLINUX + kernel
tools/qemu-disk.sh                            # boot it in QEMU exactly like the board would
```

To write the card (this **erases the whole card**). Find the device with `lsblk` and make
sure it's the CF reader, not one of your disks:

```sh
lsblk -o NAME,SIZE,MODEL,TRAN                 # the 8 GB card shows up as e.g. /dev/sdX
sudo dd if=target/disk.img of=/dev/sdX bs=1M conv=fsync status=progress
```

The card then holds `ANKYLO.CFG` (`netif=`, `ip=`), which you can edit from any PC.
`syslinux.cfg`'s `APPEND` line overrides it. In comBIOS, boot from the CF with `boot 80`
(or put `80` first in `BootDrive`).

`cargo qemu` attaches `target/disk.img` (or `DISK=...`) as the IDE master automatically, so
the storage commands work there too: `disk`, `part`, `ls`, `cat`, `crc32`, `sector`, `config`.

### Updating the card over the network (`install`)

Once the card boots AnkylosaurOS, it never has to leave the board again:

```sh
cargo build --release && tools/mkimage.sh     # new target/disk.img (16 MiB)
tools/serve-image.sh                          # serves it on :8000, prints the install command
```

On the board: `install http://<pc-ip>:8000/disk.img`, answer `y`, then `reboot`. It downloads
the whole image into RAM first and checks it (size, MBR, FAT partition), shows its CRC-32,
then writes only the 32 KiB chunks that differ from what's on the card, flushes, reads
everything back to verify, and remounts. A kernel-only change writes well under 1 MiB.
`install -y` skips the question; `install_url=` in `ANKYLO.CFG` lets you type just `install`.

Rerunning `tools/mkimage.sh` while `serve-image.sh` runs is fine (it serves a symlink). If a
card ever ends up unbootable, netboot (`boot f0` in comBIOS) and install again.

## Running on the board

**Serial console:** a null-modem cable to the DB9, then `picocom -b 19200 /dev/ttyUSB0`
(exit with Ctrl-A Ctrl-X). Press Ctrl-P during the memory test to enter the comBIOS monitor.
If you see garbage, comBIOS is set to another speed (this board had 9600 from m0n0wall/FreeBSD):
connect at that speed, then `set ConSpeed=19200` in the monitor.

**PXE netboot (dev loop):**

```sh
cargo build --release && tools/pxe/mkroot.sh     # builds target/tftp/
tools/pxe/qemu-test.sh                            # optional: test the PXE path in QEMU
sudo tools/pxe/serve.sh proxy enp7s0              # board on the LAN (router does DHCP)
sudo tools/pxe/serve.sh direct <iface>            # board cabled directly to this PC
```

In comBIOS: `boot f0` boots once from the network. `set BootDrive=F0 80 81 FF` makes the
network the first boot device. After a rebuild, rerun `mkroot.sh` and power-cycle the board.

## First hardware test (milestone 4 checklist)

Boot the **release** (board) build over PXE, then run. ✅ = verified on the board (2026-11-22).
PXE in `proxy` mode works alongside a router that already hands out a PXE option (netboot.xyz).

| Command | Expect |
|---|---|
| ✅ boot banner | `sc520: product 0x00 ...`, `cpu 133 MHz`, last reset `[none recorded]` after power-on (comBIOS/SYS_RST leave RESSTA at 0), `[watchdog]` after a watchdog reset |
| ✅ `uptime` (twice, ~1 min apart) | advances and matches a wall clock. If it's stuck, the PIT→IRQ0 routing is the problem |
| ✅ typing at the prompt | echoes. If not, the UART1→IRQ4 routing is the problem (board: UART1MAP=0x0c, PIT0MAP=0x01) |
| ✅ `led on` / `led off` / `led heartbeat` | error LED lights, turns off, blinks once a second |
| ✅ `clocks` | ~1189161 Hz (Élan PLL), not 1193182 (board measured 1189104 Hz, 48 ppm) |
| ✅ `gpio` | pin table; PIO9 = out (LED). Board: free pins 5, 6 read low, 7, 8, 11, 12, 21, 22 high; comBIOS drives PIO19 (low) and PIO20 (high) as outputs |
| ✅ `wdt on 4`, wait 10 s | nothing happens (the idle loop feeds it) |
| ✅ `wdt hang` | board resets after ~4 s; next boot shows last reset `[watchdog]` |
| ✅ `reboot` | board resets. RESSTA reads 0 afterwards (SYS_RST clears it, like power-on), so the banner says `[none recorded]` |
| ✅ `mem` | real memory map from comBIOS + pxelinux; this board has 64 MB |
| ✅ `pci` | SC520 host bridge `1022:3000` + three `100b:0020` DP8381x NICs at 00:12–00:14, irq 10/11/5 |
| ✅ `nic` | eth0–eth2 as **DP83816A** (srr `0x0505`), MACs `00:00:24:cb:0b:74`–`76`, link speed/duplex |
| ✅ `arping eth0 <router-ip> <unused-ip-on-your-LAN>` | reply with the router's MAC; repeat on eth1/eth2 with a cable moved over |
| ✅ `ifconfig` (a few seconds after boot) | a DHCP lease from your router |
| ✅ `ping <router-ip>` / `ping <board-ip>` from the PC | replies both ways (board → router verified) |
| ✅ browse to `http://<board-ip>/` | status page; the LED links switch the error LED |
| ✅ `disk` | the CF card's model/serial/size, flagged CompactFlash |
| ✅ `part`, `ls`, `cat /ANKYLO.CFG` | after booting from a card written with `mkimage.sh` (boots standalone: comBIOS → SYSLINUX → AnkylosaurOS) |
| ✅ `crc32 /ankylo.elf` | matches `zlib.crc32` of the stripped kernel on the PC (board: 271220 bytes in 150 ms, ~1.8 MB/s) |

## Reproducible builds

The board will outlive today's tools, so the build doesn't depend on them staying around:

- **Pinned toolchain:** `rust-toolchain.toml` names an exact nightly (`nightly-2026-11-19`), not
  whatever `nightly` is today. Bump it on purpose, test in QEMU and on the board, then re-vendor.
- **Vendored crates:** `vendor/` holds every crate the build uses: ours (smoltcp, spin) *and*
  the standard library's (build-std compiles `core`/`alloc` from source and needs them).
  `.cargo/config.toml` points cargo there, so `cargo build --offline` works with no network.
  After changing dependencies or the nightly, run `tools/vendor.sh`.
- **Offline archive:** `tools/archive.sh` writes `target/archive/`: the toolchain (~280 MB),
  SYSLINUX files and installer, a source tarball and a CF image. Copy it somewhere safe after
  each release. Restore instructions are at the top of the script. `mkimage.sh` and
  `pxe/mkroot.sh` take `SYSLINUX=<dir>` to use the archived boot files.

## Versions

`MAJOR.MINOR.PATCH`, tagged `vX.Y.Z`; what changed is in [CHANGELOG.md](CHANGELOG.md). MINOR goes
up when a roadmap item is done. Builds between releases report `-dev` (`version`, the boot
banner, the web page). `tools/release.py X.Y.Z` runs the tests, dates the changelog, commits,
tags, and moves `main` to the next `-dev` version.

`tools/dist.py vX.Y.Z` builds the download for a release from its tag: both kernels (board and
QEMU) with the license texts, in `target/dist/vX.Y.Z/`. The build is reproducible: running it on
the same tag gives the same SHA-256. There's no prebuilt CF card image, because it would contain
SYSLINUX (GPL); make one with `tools/mkimage.sh <ankylo-board.elf>`.

## Roadmap

1. ✅ Multiboot entry, 16550 serial console, `println!`
2. ✅ GDT / IDT / exceptions, PIC, PIT timer, interrupt-driven serial
3. ✅ Memory map, frame allocator, paging, heap (`alloc`)
4. ✅ SC520 MMCR: error LED, watchdog, GPIO, GP timer 2, reset (verified on the board)
5. ✅ Serial shell: line editor, history, completion, peek/poke/in/out
6. ✅ PCI + NIC drivers: DP83815/16 (board, verified) and PCnet (QEMU): `pci`, `nic`, `arping`
7. ✅ Networking via smoltcp: DHCP/static, ping both ways, HTTP status page with LED control
8. ✅ ATA PIO driver for the CF card, FAT12/16/32 (read-only, long names), ANKYLO.CFG, bootable CF image (verified on the board)
9. ✅ `install`: update the CF card over the network (HTTP download, ATA writes, verify), verified on the board: 15.6 MiB in 3.2 s (~4.9 MB/s), compare + write + verify in 18 s
10. ✅ Network console: telnet on port 23, optional password (verified on the board)
11. 🚧 Kernel threads: preemptive round-robin scheduler, `ps`, `thread spin|bench|overflow`; verified on the board (~4 µs per yield/switch, busy threads with the watchdog on). network thread (verified on the board: web page and inbound ping answer during `stress cpu`), wait queues and timed sleep (idle threads no longer wake every tick; `thread wake|sleep`; verified on the board: ~16 µs per wake round trip, sleeps exact to the tick). A shell per telnet session (ttys, `who`; verified on the board). A faulting or panicking thread is killed instead of halting the system when that's safe (no lock held, interrupts on), and a killed shell is replaced (`crash`, `thread fault|overflow`; verified on the board from a telnet session: `thread overflow`, `crash null`, `crash overflow`). Next: priorities?

## License

MIT (see [LICENSE](LICENSE)): use it for anything; it comes as is, with no warranty. A hobby
project shared for whoever finds it interesting; no support promised. The crates in `vendor/`
are third-party code under their own licenses (see each crate's directory).

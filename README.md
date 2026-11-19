# elanOS

A from-scratch Rust kernel for the **Soekris net4501**: AMD Élan SC520 (486-class, 133 MHz),
32–64 MB RAM, 3× Am79C973 NICs, serial console, CF storage.

## Build & run in QEMU

```sh
cargo qemu           # QEMU build (PC timer clock, SC520 stubs) booted in QEMU; Ctrl-A X to quit
DEBUG=1 cargo qemu   # waits for gdb: gdb -ex 'target remote :1234' target/i486-none/debug/elanos
cargo build --release   # board build (Élan PIT clock, real SC520 hardware)
```

Toolchain is pinned nightly (`rust-toolchain.toml`). The custom target `i486-none.json` targets
a 486 CPU with no MMX/SSE, soft-float and 32-bit max atomics (the Élan has no CMPXCHG8B).

In the shell, `help` lists commands. `mem` shows the memory map, frames, paging and heap;
`int3`, `ud`, `gp`, `div0`, `null`, `wp` and `overflow` deliberately crash the kernel to show
the fault reporting.

## Running on the board

**Serial console:** a null-modem cable to the DB9, then `picocom -b 19200 /dev/ttyUSB0`
(exit with Ctrl-A Ctrl-X). Press Ctrl-P during the memory test to enter the comBIOS monitor.

**PXE netboot (dev loop):**

```sh
cargo build --release && tools/pxe/mkroot.sh     # builds target/tftp/
tools/pxe/qemu-test.sh                            # optional: test the PXE path in QEMU
sudo tools/pxe/serve.sh proxy enp7s0              # board on the LAN (router does DHCP)
sudo tools/pxe/serve.sh direct <iface>            # board cabled directly to this PC
```

In comBIOS: `boot f0` boots once from the network. `set BootDrive=F0 80 81 FF` makes the
network the first boot device. After a rebuild, rerun `mkroot.sh` and power-cycle the board.

## Roadmap

1. ✅ Multiboot entry, 16550 serial console, `println!`
2. ✅ GDT / IDT / exceptions, PIC, PIT timer, interrupt-driven serial
3. ✅ Memory map, frame allocator, paging, heap (`alloc`)
4. SC520 MMCR: error LED, watchdog, GPIO, GP timers, reset
5. Serial shell
6. PCI + Am79C973 (pcnet) driver
7. Networking via smoltcp: ping, HTTP status page
8. ATA PIO driver for the CF card, FAT16 config

# Changelog

Versions are `MAJOR.MINOR.PATCH`: MINOR goes up when a roadmap item (or something of that size)
is done, PATCH for fixes to a release. Builds between releases say `-dev`. There are no
compatibility promises: it's a hobby kernel.

## Unreleased

- QEMU builds go to `target/qemu`, and the CF image and PXE scripts refuse QEMU kernels (a
  QEMU kernel could end up in a board image).
- `tools/dist.py` builds reproducible kernel downloads from a version tag.

## 0.1.0 (2026-12-12)

First tagged version. What's there:

- Boots via Multiboot (PXE or a CF card) on the Soekris net4501, and in QEMU.
- Paging with guard pages, frame allocator, heap; exceptions with register dumps.
- Preemptive kernel threads, wait queues, timed sleep.
- A thread that faults, overflows its stack or panics is killed on its own when that's safe;
  a killed shell is replaced.
- Drivers: 16550 serial, SC520 (watchdog, LED, GPIO, timers, reset), PCI, DP83815/16 and
  PCnet Ethernet, ATA PIO.
- Networking (smoltcp): DHCP or static IPv4, ping, HTTP status page, telnet with a shell per
  session.
- Read-only FAT12/16/32, config file, `install` to update the CF card over the network.
- Automated QEMU tests (`tools/test.py`).

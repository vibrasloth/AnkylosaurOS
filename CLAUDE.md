# AnkylosaurOS — Rust kernel for the Soekris net4501

From-scratch `no_std` kernel for one specific board. Learning/tinkering project, not a router.
See README.md for the user-facing workflow and the roadmap (keep its checklist updated).

## Hardware (the only target that matters)
- CPU: AMD Élan SC520, Am5x86 core = **486-class**, 133 MHz. Has x87 FPU. **No** TSC (`rdtsc`),
  CMPXCHG8B, CMOV, CPUID-dependent features, MMX or SSE.
- RAM: 64 MB SDRAM (verified). NICs: 3× National Semiconductor **DP83816A** (PCI 100b:0020,
  srr 0x0505) at 00:12–00:14, I/O 0xe000/0xe100/0xe200, IRQ 10/11/5, MACs 00:00:24:cb:0b:74–76.
  (Not the Am79C973 an early assumption said; QEMU can't emulate these.)
- Console: COM1 (0x3F8, 16550-compatible), **19200 8N1**. The board's comBIOS was at 9600
  (old FreeBSD install) and was switched with `set ConSpeed=19200`. No video at all.
- comBIOS boot order `BootDrive` (80 = CF, F0 = PXE); `boot f0` netboots once. PXE proxy mode
  works next to the LAN's own PXE option (netboot.xyz).
- Storage: 8 GB CF card in true-IDE mode (known good with this board). Firmware: comBIOS.
- SC520 MMCR (memory-mapped config registers) at `0xFFFEF000`: error LED, watchdog, PIO/GPIO,
  GP timers, SDRAM config, interrupt routing, reset. **Not emulated by QEMU**: gate behind the
  `qemu` cargo feature and verify on real hardware only.

## Build / run
- Default build (`cargo build --release`) = **board** build. `--features qemu` = QEMU build
  (PC-standard PIT clock 1193182 Hz vs Élan 1189200 Hz; SC520-only code stubbed).
- QEMU builds go to `--target-dir target/qemu` (`cargo qemu`, tools/test.py), so
  `target/i486-none/release` only ever holds the board build. Never build `--features qemu`
  into the default target dir: a release QEMU build there once ended up in a CF image for the
  board (no watchdog, wrong clock). mkimage.sh and pxe/mkroot.sh now refuse QEMU kernels.
- `cargo qemu` (alias for `run --features qemu`) boots in QEMU via `tools/qemu-run.sh`
  (`-cpu 486 -m 32`, 3× pcnet NICs with option ROMs disabled). Exit QEMU with Ctrl-A X.
- `DEBUG=1 cargo qemu` → QEMU waits for gdb on :1234. Resolve dumped EIPs with
  `addr2line -fe target/qemu/i486-none/debug/ankylosauros <eip>`.
- **Run `tools/test.py` after every change** (builds, then ~10 s of QEMU boots; exit 0 = pass;
  details in the script's docstring). Add a check there for each new command or behavior. It
  waits for the prompt `ankylo> `, so keep that and the messages it matches stable (or update
  both). Board-only parts (DP83816A, SC520 MMCR) still need the real board.
- Non-interactive QEMU check (for verifying changes by hand): pipe input and use a timeout, write output
  to a file, strip `\r` and ANSI codes, e.g.
  `(sleep 3) | timeout 5 tools/qemu-run.sh target/qemu/i486-none/debug/ankylosauros > log 2>&1`.
- PXE path: `tools/pxe/mkroot.sh` → `target/tftp/`; `tools/pxe/qemu-test.sh` tests it in QEMU;
  `sudo tools/pxe/serve.sh proxy|direct <iface>` serves the real board (needs the user — sudo).

## Toolchain gotchas (pinned nightly via rust-toolchain.toml, managed by rustup)
- Custom target `i486-none.json`: `cpu=i486`, `-mmx,-sse,-sse2,+soft-float`,
  `"rustc-abi": "softfloat"` (not `x86-softfloat` — rejected by this nightly),
  `max-atomic-width: 32` (so no `AtomicU64`), panic=abort, static, linked with rust-lld.
- `.cargo/config.toml` needs `json-target-spec = true` plus `build-std` (core, compiler_builtins,
  alloc) with `compiler-builtins-mem`.
- `build.rs` passes `-Tlinker.ld`. Kernel loads at 1 MiB; `.multiboot` must stay first in `.text`.
- After changing codegen-related settings, verify no non-486 instructions slipped in:
  `objdump -d target/qemu/i486-none/debug/ankylosauros | grep -E '\b(cmov|rdtsc|cmpxchg8b|cpuid|xmm)'`
  must print nothing.
- Toolchain is pinned to `nightly-2026-11-19`; all crates (incl. std's, for build-std) are
  vendored in `vendor/` and `.cargo/config.toml` replaces crates.io with it. Adding or bumping a
  dependency, or bumping the nightly, requires `tools/vendor.sh` (commit vendor/ with it).
  Builds must keep working with `--offline`. `tools/archive.sh` makes an offline backup.

## Memory layout (identity mapped, no higher half yet)
- `0x0` page unmapped (null guard). `0x1000..ram_end` identity mapped; kernel at 1 MiB with
  `[__kernel_start, __ro_end)` read-only (CR0.WP set, applies to ring 0). Boot stack (64 KiB,
  in .bss) has an unmapped guard page `__stack_guard` below it. Heap: 4 MiB at `0xD0000000`.
- 486 = 4 KiB pages only (no PSE/PAE/NX). Page tables live in identity-mapped frames and are
  edited via their physical addresses (`mm::paging::{map, unmap, translate}`).
- `mm::frame`: bitmap, 1 = free, max 512 MiB; first 1 MiB, kernel image and multiboot modules
  reserved. `alloc_contiguous(count, align)` for DMA buffers.
- Heap: own first-fit free-list allocator (`mm::heap`), sizes/addresses multiples of 8, merges
  on free. `alloc` crate (Vec/String/Box) available. Don't allocate in IRQ handlers.
- `_start` zeroes .bss itself. GDT: 0x08 code, 0x10 data, 0x18 main TSS (in TR), 0x20
  double-fault TSS; vector 8 is a task gate so stack overflows are reported, not triple faults.
- Multiboot info is copied into `multiboot::get()` (memory map, cmdline, loader, modules).

## Threads (src/sched.rs, src/sync.rs)
- Preemptive round robin, single CPU, ring 0, one address space. `isr_common` calls
  `isr_dispatch(*mut TrapFrame) -> *mut TrapFrame`; returning another thread's saved frame IS
  the context switch. `sched::schedule` runs after every hardware IRQ (timer = 10 ms slice)
  and on `int 0x81` (`yield_now`, blocking, `exit`). No FPU state (soft-float).
- Thread 0 = "main" (boot stack, runs the shell); an idle thread does the only real `sti; hlt`
  (`arch::halt_until_interrupt`). Blocking: `sched::WaitQueue` (`wait(timeout_ticks)`,
  `wake_all` from threads or IRQ handlers; a wake with no sleeper is remembered so the next
  `wait` returns at once: no lost wakeups, occasional spurious ones, so re-check),
  `sched::sleep_ticks/sleep_until` (also `pit::sleep_ms`), and `wait_interrupt`
  (`arch::enable_interrupts_and_halt`, State `WaitIrq`: any hardware IRQ incl. the tick) for
  polling loops (`ping`, fetch, console drain). Queues: each tty's `input` (UART IRQ for tty0,
  `Tty::push_input`, `request_redraw`, `hang_up`; a shell sleeps <= 250 ms for idle work)
  and `net::WAKE` (NIC IRQ, output to a network tty; the net thread sleeps
  until smoltcp's `poll_delay`, at most 1 s). Idle QEMU: ~4 switches/s for main, ~1 for net.
  Verified on the board: `thread wake 5000` = 16 us per round trip (2 wakeups + 2 blocks), 0
  timeouts; `thread sleep 1000` = 101 ticks.
- `sched::spawn(name, closure)`: 32 KiB stack at `0xE0000000 + slot * 64 KiB` (64 slots), 32
  KiB unmapped guard below; stacks are pre-filled so `ps` shows the high-water mark. Finished
  threads are reaped (stack unmapped, frames freed) from `spawn`/`ps`, never from an IRQ.
- Stack overflow in a thread = double fault (the #PF can't push either), reported with the slot.
- Fatal faults, double faults and panics kill just the running thread when safe
  (`sched::killable`, `idt::kill_or_halt`): interrupts were on where it happened (so no spin
  lock held), it holds no `sync::Mutex`/`Exclusive` (guards count per thread: `CURRENT_LOCKS`,
  swapped on each switch), not the idle thread. Otherwise the system halts and says why. The
  register dump goes to COM1, a one-line notice to the thread's tty. If the thread was a tty's
  shell (`Tty::shell_id`, set by the shell itself), `shell::replace_killed` starts a new one
  (COM1: thread "shell"; thread 0 can die, its boot stack is abandoned). The thread's heap
  allocations leak. Double fault recovery: the DF task rewrites the main TSS (EIP =
  `double_fault_resume`: clts, then `isr_resume` with ESP = next thread's frame) and IRETs
  with NT set (task return); the main TSS needs CR3 (`gdt::set_task_cr3`).
  Verified on the board (2026-12-09) in a telnet session: `thread overflow`, `crash null`,
  `crash overflow` recover. `crash locked` halts as designed, but a telnet user only sees
  the session freeze: the reason is on COM1, and only the watchdog (if on) resets the board.
- `global_asm!` blocks must start with their own `.section` directive: otherwise they continue
  in whatever section the previous block left (once: `.bss.stack`, release QEMU build only).
- Locks: `SCHED`, heap, frames, paging, console/RX rings are `spin::Mutex` taken with
  interrupts off, so never held across a preemption. Long-held `NET`, `NICS`, `FS`, `DRIVES`
  are `sync::Mutex` (spins with `yield_now`): take only with interrupts on, never in an IRQ.
- Verified on the board: `thread bench` = ~4 us (~530 cycles) per yield + switch; `thread spin
  30 2` with the watchdog on (shell stays responsive, no reset).
- Threads: 0 main (shell), 1 idle, 2 net (`net_thread` in main.rs, spawned after `net::init`).
  Verified on the board: HTTP and inbound ping answer while the shell runs `stress cpu 10`.
- `thread spin|bench|wake|sleep|overflow|fault` exercise it; `ps` lists threads and queue
  wakeup counts. Not yet: priorities.
- Measured in QEMU: telnet keystroke to echo transmit ~0.1 ms in the kernel. The ~10 ms a
  client sees is slirp delivering the packet (the old tick-driven code measured the same).

## SC520 (src/drivers/sc520.rs)
- Sources: NetBSD `sys/arch/i386/pci/elan520reg.h`, FreeBSD `sys/i386/i386/elan-mmcr.c` +
  `sys/i386/include/elan_mmcr.h` (stable/13). Verify new registers against these; don't guess.
- MMCR mapped uncached (PCD|PWT) by `sc520::init()`. `PRESENT = !cfg!(feature = "qemu")`:
  every function is a no-op in QEMU builds but still compiled.
- Error LED = PIO9 (PIOSET/PIOCLR 0x0200). Free pins on the net4501: PIO 5-8, 11, 12, 21, 22;
  `set_direction`/`set_level` refuse anything else.
- Watchdog: every WDTMRCTL write needs keys 0x3333,0xCCCC; feed = 0xAAAA,0x5555; clear GPECHO
  around writes (silicon bug). Fed from `crate::idle()` (the shell's input wait, at least every
  250 ms), so a wedged shell or scheduler gets reset; busy *threads* don't starve it.
  Verified on the board after the wait-queue change: idle with `wdt on 1` (serial and with
  telnet attached) never resets; `wdt hang` still does.
- RESSTA is read+cleared at boot (reset cause); verified: watchdog bit survives to the next boot. RESCFG bit 0 = software reset (`arch::reboot`), verified; it leaves RESSTA at 0, as does power-on.
  A triple fault (`crash triple`) is recorded as CPU shutdown (verified), so any reset that
  shows `[none recorded]` without a `reboot` was not a kernel crash or the watchdog.
- Resolved (2026-11-30): unexplained resets ([none recorded]) were the **worn original power
  adapter** (SMP SAD112, 12 V 1 A). Symptoms: resets during the first heavy RAM-write sweep
  after a boot (install download, `stress mem`; breadcrumbs caught two at ~4-5 MiB / ~150 ms
  into pass 1 writing), later resets at idle, comBIOS POST loops showing `0000 Mbyte Memory`,
  and a buzzing board. CPU, NIC (`stress net`) and RAM contents (`stress mem` verify) were all
  fine. A new adapter (12 V DC, >= 1 A, 5.5 x 2.1 mm plug, center positive; manual: 2.1 mm
  jack, 6-20 V, 10 W max) fixed it: boots first try, `stress mem 1` / `stress mem 1 down`
  after power-on pass. Not yet re-tested: first `install` of a boot. Breadcrumbs
  (src/breadcrumb.rs, CMOS 0x7A-0x7F, printed at boot) and `stress` stay as diagnostics.
- GP timer 2 free-runs at 33.333 MHz/4 = 8.33 MHz (16-bit, wraps every 7.9 ms).
- PIT clock on the Élan = 1189161 Hz (32768*45*25/31), not 1193182.
- Running the *board* build in QEMU is a useful smoke test (no faults), but the MMCR reads
  BIOS ROM bytes there, so the values are garbage.

## PCI / network (src/drivers/pci.rs, nic.rs, dp83815.rs, pcnet.rs)
- PCI config mechanism #1; `pci::init()` scans bus 0 and bridges once; `pci::devices()`.
- `nic.rs` is the common layer: `Hw` trait per driver (two-phase tx_buf/tx_send, rx_peek/
  rx_release), `Nic` adds name/MAC/stats. NICs are `eth0..` in PCI order in `nic::NICS` (a
  Mutex: take it in normal context only). `nic::alloc_dma` = contiguous uncached DMA pages.
- dp83815 (board): follows FreeBSD sis(4). 3-word descriptors 16 bytes apart, circular via link
  words. TX OWN=1 → chip; **RX OWN=0 → chip**, chip sets OWN when filled; RX length includes
  CRC. CR TXE/RXE restarts an idle ring (rx_release always writes RXE). MAC from EEPROM (words
  6–9, shifted + bit-reversed), falling back to the RFCR perfect-match registers. Link/duplex
  from the PHY's MII registers at 0x80+4*n, rechecked once a second from `Hw::service`. Rev
  ≤15D errata fixups are implemented but untested (board is 16A). Untestable in QEMU.
- pcnet (QEMU): DWIO + SWSTYLE 2, 16 RX / 8 TX descriptors, 1536-byte buffers.
- The IRQ handler (registered via `idt::register_irq`; lines can be shared) only acks the chip and
  sets `nic::PENDING`; descriptor work happens in `Nic::receive/transmit` from normal
  context. All RAP+RDP/BDP pairs run with interrupts disabled.
- The network thread (`net_thread`, main.rs) runs `net::poll()` and `nic::idle_poll` (driver
  housekeeping, drains RX on NICs the stack doesn't own), then sleeps on `net::WAKE` (NIC IRQ,
  telnet output) until smoltcp's next timer, at most 1 s; while a command holds NET it polls
  the drivers every tick. `net::owned_nic()` is a
  static, not read through NET: a command holding NET mustn't make eth0 look unowned (the
  thread would then drain and drop the stack's frames; that broke downloads once).
- QEMU emulates the Am79C970A (chip id 0x2621) via the pcnet driver.
  slirp answers ARP for 10.0.2.2 (gateway) and 10.0.2.3 (DNS): `arping eth0 10.0.2.2 10.0.2.15`.
- Network stack (src/net/): smoltcp 0.14 (no default features). One `Interface` on the NIC
  chosen by cmdline `netif=` (default eth0), DHCP or `ip=a.b.c.d/nn,gw`. `net::poll()` runs
  in the network thread; it locks `NICS` only around `iface.poll` so services (HTTP status page)
  can read NIC stats. Commands that wait (`ping`) hold the `NET` lock and poll the stack
  themselves. TX is zero-copy via `Nic::transmit_with`; RX copies out of the DMA buffer.
- HTTP server: 3 sockets listening on :80 (TIME-WAIT tolerance). Don't use `may_recv()` to
  detect a departed client: it's false in SYN-RECEIVED. Check for `State::CloseWait`.
- QEMU: host port 4501 → guest :80 on eth0 (`HTTP_PORT` env). Test with curl while the kernel
  runs in the background. smoltcp answers ICMP echo itself (needs its `auto-icmp-echo-reply`
  feature: a default one, and we build with default-features off; it was missing until
  2026-12-03, so the board never answered pings). slirp answers ping to 10.0.2.2 but can't
  ping the guest; to test inbound traffic, connect two QEMUs with `-netdev socket,listen=` /
  `connect=` (distinct `mac=`, `-append ip=10.9.0.x/24`) and ping one from the other.
- Console (src/console.rs): ttys, `console::TTYS` = 3: tty0 = COM1, tty1-2 = telnet sessions
  (`console::tty(i)`: `out` 16 KiB NVT ring, `inp` ring, `input` WaitQueue, `hangup`, `open`
  = a connection uses it, `shell` = a shell thread runs on it). Every thread has a tty
  (`sched::current_tty()`, a lock-free atomic updated on each switch; `spawn` inherits it,
  `spawn_on(tty, ..)`). `print!` goes to the current thread's tty; `log!`/`logln!` always to
  COM1 (use them for kernel messages: DHCP, telnet events; code in `Net::poll` may run inside
  a session's `ping`). Fatal fault/panic reports set `console::set_fatal` -> COM1 only;
  resumable int3/debug report on the thread's tty. Read input via `console::{try_read,
  read_byte, read_input}`, never `uart::` directly; after a hangup `try_read`/`read_byte`
  return Ctrl-C and `read_input` returns `Hangup`. When a tty's `out` fills, `_print` runs
  `net::poll()` to drain it (gives up after 1 s, marks it `stalled`, then drops output).
- Telnet (src/net/telnet.rs, port 23; verified on the board): serviced from `Net::poll`, so also during `ping`/fetch
  loops. Character mode (WILL ECHO/SGA, refuses other options). `TTYS` sockets: one per
  network tty + one to turn a client away. On login it takes a free tty and spawns a shell
  thread `ttyN` running `shell::session(tty)` (returns on hangup -> editor/history dropped,
  clears `shell`). Peer close/timeout -> `hang_up` + `open` cleared; `logout` -> the shell
  hangs up its own tty, telnet drains `out` and closes. A tty is reused once `open` and
  `shell` are both false. `telnet_password`, `telnet=off`. Commands with static state or that
  borrow most frames claim a `sync::Exclusive` (`install`/`stress mem`, `thread bench/wake`).
  QEMU: host 4523 -> :23 (`TELNET_PORT`); test with a python socket client (handles IAC);
  several clients at once work. Per-session shells verified on the board (2026-12-07).
- `mkroot.sh` strips debug info from the served kernel (6.5 MB → ~220 KB); use the
  unstripped `target/i486-none/release/ankylosauros` for `addr2line`.
- Gotcha: `M.lock().a != M.lock().b` deadlocks (the first guard lives to the end of the
  statement). Take the guard once.

## Storage (src/drivers/ata.rs, src/fs/, src/config.rs)
- ATA PIO, legacy primary channel 0x1F0/0x3F6 (the net4501 CF socket in true-IDE mode is
  there; no PCI IDE). Polled with nIEN set, LBA28, ≤255 sectors per command. Read + write
  (write/flush only used by `install`; the FAT driver stays read-only). Timeouts use
  the PIT, so it needs interrupts on.
- `fs::mount()` mounts the first FAT partition (MBR types 01/04/06/0B/0C/0E) or a
  partitionless volume. Sector 0 with a jump + 512-byte BPB = superfloppy, not an MBR (both
  end in 55 AA). FAT12/16/32 read-only, LFN with checksum check, case-insensitive paths.
- Reading a file reserves its exact size up front with `try_reserve_exact`. Growing a Vec
  per cluster doubled capacity and ran the 4 MiB heap out of memory (kernel panic).
- `config::get(key)`: kernel cmdline first, then /ANKYLO.CFG (`key=value`, `#` comments).
  `net::init` uses `netif` and `ip`.
- `tools/mkimage.sh` → `target/disk.img` (MBR, FAT16 from sector 63 to a cylinder boundary at
  255/63, SYSLINUX); verified booting standalone on the board from the CF card.
  `tools/qemu-disk.sh` boots it via the BIOS. `cargo qemu` attaches it as hda (`DISK=`).
- `install [url] [-y]` (src/install.rs): HTTP GET (src/net/fetch.rs, IPv4 only, HTTP/1.0,
  holds the NET lock and polls like `ping`) into free frames (`RamImage`, not the heap; keeps
  2 MiB of frames free), checks MBR + active FAT partition + FAT boot sector, asks y/N, writes
  only differing 32 KiB chunks (`ata::Drive::write`, `flush`), verifies by reading back, then
  remounts `fs`. Feeds the watchdog in every loop. Image size default is 16 MiB (2 cylinders)
  so it fits in RAM. Host side: `tools/serve-image.sh`. Config key `install_url`. Verified on
  the board: HTTP download ~4.9 MB/s; card reads ~1.8 MB/s dominate (compare + verify).
- ATA writes: `rep outsw` needs esi, which LLVM reserves on x86-32: xchg it in and out.
- `crate::crc` = table-driven CRC-32 (incremental `Crc32`), shared by `crc32` and `install`.
- Verify file reads with the `crc32` command against `python3 -c 'zlib.crc32(...)'`; test
  FAT12/32 with `mkfs.fat -F 12|32` superfloppy images and `DISK=... tools/qemu-run.sh`.

## Code conventions
- Edition 2024: `#[unsafe(no_mangle)]`, explicit `unsafe {}` blocks inside `unsafe fn`.
- Entry asm lives in `global_asm!` (Intel syntax) in `src/boot.rs`; no separate nasm step.
- Hardware access: `arch::port::{inb,outb,...}` for I/O ports, volatile reads/writes for MMIO.
  Keep each device in `src/drivers/<name>.rs`.
- Output via `println!`/`print!` (the current thread's tty; serial writes run with interrupts
  disabled), `log!`/`logln!` for kernel messages (COM1). Never print from IRQ handlers. Exception/panic paths force-unlock the console before printing.
- Interrupts: all vectors go through 16-byte stubs in `arch/idt.rs` → `isr_dispatch(&mut TrapFrame)`.
  Add IRQ handlers to the match there and `pic::unmask(irq)` in the driver's init. PIC remapped
  to vectors 0x20–0x2F. Interrupt gates clear IF on entry; no nested interrupts.
- Data shared with IRQ handlers: a `spin::Mutex` locked only with interrupts disabled
  (`arch::without_interrupts`). Wait on a `sched::WaitQueue` the IRQ handler wakes, or for
  polling loops `arch::enable_interrupts_and_halt()` (blocks only the current thread until the
  next interrupt; check the condition with interrupts off first).
- Keep dependencies minimal and `no_std` (currently `spin`; `smoltcp` planned for networking).
- Shell: add commands to the `COMMANDS` table in `src/shell/commands.rs` (`cmd!` macro: name,
  usage, group, help, `fn(&mut Args)`). `help` and tab completion come from the table. Parse
  numbers with `shell::parse_num` (`0x` hex or decimal). Memory-touching debug commands must
  check `paging::lookup` first so typos can't fault.
- `crash int3|ud|gp|div0|null|wp|overflow|panic|locked|cli|triple` doubles as a regression test
  for fault handling after touching arch/ or mm/: int3 resumes, the faults up to `panic` kill
  the shell (a new one starts), `locked`/`cli` must halt, `triple` resets the board on purpose.
- `stress cpu <secs>` / `stress net <url> [n]` / `stress mem [passes]`: load and RAM tests for
  chasing resets (watchdog fed; `mem` borrows all free frames but 1 MiB and returns them).
- Testing the editor in QEMU: Ctrl-A is QEMU's monitor escape (also picocom's), so send Home
  (`\033[H`) instead. When rendering captured output, drop ANSI escapes and keep the text after
  the last `\r` on each line.
- Use `\n` in strings; the UART driver converts it to CRLF.

## Repo
- Versions: `Cargo.toml` is the only source (`CARGO_PKG_VERSION` everywhere else). Add a line
  under "Unreleased" in CHANGELOG.md with every user-visible change. `tools/release.py X.Y.Z`
  makes a release (tests, commit, annotated tag, next `-dev`); only when the user asks. Never
  move a tag that was pushed. Don't cite commit hashes in the changelog or docs: the public
  copy of the repo has different ones.
- Downloads: `tools/dist.py vX.Y.Z` (docstring has the details) builds from the tag with
  `--remap-path-prefix` and refuses to write anything containing the home path, user or host
  name. Never publish a binary built any other way: plain builds embed `$HOME` in panic
  locations, even stripped. Kernels only; a CF image would carry SYSLINUX's GPL obligations.
- `docs/` = the GitHub Pages site (index.html, self-contained, no external requests). Keep its
  Status list in step with the README roadmap.
- Remote: `ssh://git@gitlab.example.org/user/soekris.git` (private, branch `main`).

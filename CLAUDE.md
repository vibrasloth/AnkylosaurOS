# elanOS — Rust kernel for the Soekris net4501

From-scratch `no_std` kernel for one specific board. Learning/tinkering project, not a router.
See README.md for the user-facing workflow and the roadmap (keep its checklist updated).

## Hardware (the only target that matters)
- CPU: AMD Élan SC520, Am5x86 core = **486-class**, 133 MHz. Has x87 FPU. **No** TSC (`rdtsc`),
  CMPXCHG8B, CMOV, CPUID-dependent features, MMX or SSE.
- RAM: 32–64 MB SDRAM (user's board reports ~32 MB). NICs: 3× AMD Am79C973 (PCnet-FAST III).
- Console: COM1 (0x3F8, 16550-compatible), **19200 8N1** — comBIOS default. No video at all.
- Storage: 8 GB CF card in true-IDE mode (known good with this board). Firmware: comBIOS.
- SC520 MMCR (memory-mapped config registers) at `0xFFFEF000`: error LED, watchdog, PIO/GPIO,
  GP timers, SDRAM config, interrupt routing, reset. **Not emulated by QEMU**: gate behind the
  `qemu` cargo feature and verify on real hardware only.

## Build / run
- Default build (`cargo build --release`) = **board** build. `--features qemu` = QEMU build
  (PC-standard PIT clock 1193182 Hz vs Élan 1189200 Hz; SC520-only code stubbed).
- `cargo qemu` (alias for `run --features qemu`) boots in QEMU via `tools/qemu-run.sh`
  (`-cpu 486 -m 32`, 3× pcnet NICs with option ROMs disabled). Exit QEMU with Ctrl-A X.
- `DEBUG=1 cargo qemu` → QEMU waits for gdb on :1234. Resolve dumped EIPs with
  `addr2line -fe target/i486-none/debug/elanos <eip>`.
- Non-interactive QEMU check (for verifying changes): pipe input and use a timeout, write output
  to a file, strip `\r` and ANSI codes, e.g.
  `(sleep 3) | timeout 5 tools/qemu-run.sh target/i486-none/debug/elanos > log 2>&1`.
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
  `objdump -d target/i486-none/debug/elanos | grep -E '\b(cmov|rdtsc|cmpxchg8b|cpuid|xmm)'`
  must print nothing.

## Code conventions
- Edition 2024: `#[unsafe(no_mangle)]`, explicit `unsafe {}` blocks inside `unsafe fn`.
- Entry asm lives in `global_asm!` (Intel syntax) in `src/boot.rs`; no separate nasm step.
- Hardware access: `arch::port::{inb,outb,...}` for I/O ports, volatile reads/writes for MMIO.
  Keep each device in `src/drivers/<name>.rs`.
- Output via `println!`/`print!` (serial; runs with interrupts disabled). Never print from IRQ
  handlers. Exception/panic paths force-unlock the console before printing.
- Interrupts: all vectors go through 16-byte stubs in `arch/idt.rs` → `isr_dispatch(&mut TrapFrame)`.
  Add IRQ handlers to the match there and `pic::unmask(irq)` in the driver's init. PIC remapped
  to vectors 0x20–0x2F. Interrupt gates clear IF on entry; no nested interrupts.
- Data shared with IRQ handlers: a `spin::Mutex` locked only with interrupts disabled
  (`arch::without_interrupts`); idle with `arch::enable_interrupts_and_halt()` (sti; hlt).
- Keep dependencies minimal and `no_std` (currently `spin`; `smoltcp` planned for networking).
- Use `\n` in strings; the UART driver converts it to CRLF.

## Repo
- Remote: `ssh://git@gitlab.example.org/user/soekris.git` (private, branch `main`).

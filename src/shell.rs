//! Minimal serial command shell. (Grows into the real shell in milestone 5.)

use crate::arch::pit;
use crate::drivers::{sc520, uart};
use crate::mm::{self, frame, heap, paging};
use crate::{multiboot, print, println};
use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::arch::asm;

const MAX_LINE: usize = 128;

pub fn run() -> ! {
    println!("type 'help' for commands.");
    let mut line = [0u8; MAX_LINE];
    loop {
        print!("elan> ");
        let len = read_line(&mut line);
        let cmd = core::str::from_utf8(&line[..len]).unwrap_or("").trim();
        execute(cmd);
    }
}

/// Read a line with echo and backspace handling. Returns its length.
fn read_line(buf: &mut [u8]) -> usize {
    let mut len = 0;
    loop {
        match uart::read_byte() {
            b'\r' | b'\n' => {
                println!();
                return len;
            }
            0x08 | 0x7F => {
                if len > 0 {
                    len -= 1;
                    print!("\x08 \x08");
                }
            }
            0x03 => {
                // Ctrl-C: abandon the line
                println!("^C");
                return 0;
            }
            b @ 0x20..=0x7E if len < buf.len() => {
                buf[len] = b;
                len += 1;
                print!("{}", b as char);
            }
            _ => {}
        }
    }
}

fn execute(cmd: &str) {
    let mut args = cmd.split_whitespace();
    let Some(name) = args.next() else { return };
    match name {
        "help" => {
            println!("  help     this text");
            println!("  uptime   time since boot");
            println!("  ticks    raw timer tick count ({} Hz)", pit::TICK_HZ);
            println!("  mem      memory map, frames, paging, heap");
            println!("  boot     boot loader info");
            println!("  heaptest exercise the heap allocator");
            println!("  reboot   reset the board");
            println!("SC520 hardware (board build only):");
            println!("  sc520    chip info, reset cause, interrupt routing");
            println!("  led on|off|heartbeat   error LED (heartbeat = blink once a second)");
            println!("  gpio [pin [in|out|high|low]]   show pins / drive a free pin");
            println!("  wdt [on [secs]|off|hang]       watchdog; hang = stop feeding it");
            println!("  clocks   measure the PIT input clock against GP timer 2");
            println!("crash tests (all halt except int3):");
            println!("  int3     breakpoint exception (resumes)");
            println!("  ud       invalid opcode");
            println!("  gp       general protection fault");
            println!("  div0     divide error");
            println!("  null     read from address 0 (page fault)");
            println!("  wp       write to kernel code (page fault)");
            println!("  overflow recurse until the stack runs out (double fault)");
        }
        "uptime" => {
            let ms = pit::uptime_ms();
            let s = ms / 1000;
            println!("up {}d {:02}:{:02}:{:02}.{:03}", s / 86400, s / 3600 % 24, s / 60 % 60, s % 60, ms % 1000);
        }
        "ticks" => println!("{}", pit::ticks()),
        "mem" => mem(),
        "boot" => boot(),
        "heaptest" => heaptest(),
        "reboot" => {
            println!("rebooting...");
            crate::arch::reboot();
        }
        "sc520" => sc520_info(),
        "led" => led(args.next()),
        "gpio" => gpio(args.next(), args.next()),
        "wdt" => wdt(args.next(), args.next()),
        "clocks" => clocks(),
        "int3" => unsafe { asm!("int3") },
        "ud" => unsafe { asm!("ud2") },
        "gp" => unsafe {
            // 0x40 is past the end of our 5-entry GDT -> #GP with error code 0x40
            asm!("mov ds, {0:x}", in(reg) 0x40u32);
        },
        "div0" => unsafe {
            asm!("div ecx", inout("eax") 1u32 => _, inout("edx") 0u32 => _, in("ecx") 0u32);
        },
        "null" => unsafe {
            asm!("mov {0}, [0]", out(reg) _, options(nostack));
        },
        "wp" => unsafe {
            let target = mm::kernel_start() + 0x1000;
            asm!("mov dword ptr [{0}], 0", in(reg) target, options(nostack));
        },
        "overflow" => {
            println!("recursing...");
            let n = recurse(0);
            println!("{}", n); // unreachable
        }
        _ => println!("unknown command: {} (try 'help')", cmd),
    }
}

#[allow(unconditional_recursion)]
#[inline(never)]
fn recurse(depth: u32) -> u32 {
    let frame = core::hint::black_box([depth; 64]); // 256 bytes per level
    recurse(depth + 1).wrapping_add(frame[0])
}

fn kib(bytes: u64) -> u64 {
    bytes / 1024
}

fn mem() {
    let boot = multiboot::get();
    println!("memory map:");
    for r in boot.regions() {
        println!(
            "  {:#010x}-{:#010x} {:>7} KiB  {}",
            r.base,
            r.base + r.len - 1,
            kib(r.len),
            r.kind_name()
        );
    }
    let (usable, free) = frame::stats();
    let page = mm::PAGE_SIZE as u64;
    println!(
        "frames: {} free / {} usable ({} / {} KiB), ram end {:#010x}",
        free,
        usable,
        kib(free as u64 * page),
        kib(usable as u64 * page),
        frame::ram_end()
    );
    println!(
        "kernel: {:#010x}-{:#010x} ({} KiB, ro below {:#010x}), stack guard {:#010x}",
        mm::kernel_start(),
        mm::kernel_end(),
        kib((mm::kernel_end() - mm::kernel_start()) as u64),
        mm::kernel_ro_end(),
        mm::stack_guard()
    );
    println!(
        "paging: page dir {:#010x}, {} pages mapped ({} KiB)",
        paging::page_directory(),
        paging::mapped_pages(),
        kib(paging::mapped_pages() as u64 * page)
    );
    let h = heap::stats();
    println!(
        "heap: {:#010x}, {} KiB, {} bytes used, {} free block(s), largest {} KiB",
        heap::HEAP_START,
        kib(h.size as u64),
        h.used,
        h.holes,
        kib(h.largest_hole as u64)
    );
}

fn boot() {
    let b = multiboot::get();
    if !b.from_multiboot {
        println!("not booted via multiboot");
        return;
    }
    println!("loader:  {}", b.loader());
    println!("cmdline: {}", b.cmdline());
    println!("lower/upper memory: {} / {} KiB", b.mem_lower_kib, b.mem_upper_kib);
    println!("modules: {}", b.modules().len());
}

fn heaptest() {
    let before = heap::stats();
    {
        // Growing vector (repeated realloc).
        let mut v: Vec<u32> = Vec::new();
        for i in 0..10_000 {
            v.push(i);
        }
        let sum: u32 = v.iter().sum();
        println!("vec: {} items, sum {} (expect 49995000)", v.len(), sum);

        // Many small boxes freed in an interleaved order to exercise hole merging.
        let mut boxes: Vec<Option<Box<[u8; 48]>>> = (0..500).map(|i| Some(Box::new([i as u8; 48]))).collect();
        for i in (0..boxes.len()).step_by(2) {
            boxes[i] = None;
        }
        let mid = heap::stats();
        println!("boxes: 250 of 500 freed -> {} free blocks", mid.holes);
        drop(boxes);

        // Strings and formatting.
        let s: String = (0..20).map(|i| format!("{:x}", i)).collect();
        println!("string: {}", s);

        // Over-aligned allocation.
        #[repr(align(256))]
        struct Aligned([u8; 300]);
        let a = core::hint::black_box(Box::new(Aligned([7; 300])));
        assert_eq!(a.0[299], 7);
        let addr = &*a as *const Aligned as usize;
        println!("aligned(256) box at {:#x} -> {}", addr, if addr % 256 == 0 { "ok" } else { "MISALIGNED" });
    }
    let after = heap::stats();
    println!(
        "heap used: {} -> {} bytes, free blocks {} -> {} ({})",
        before.used,
        after.used,
        before.holes,
        after.holes,
        if after.used == before.used && after.holes == before.holes { "all freed, fully merged" } else { "LEAK?" }
    );
}

fn not_present() {
    println!("no SC520 in this build (qemu feature)");
}

fn sc520_info() {
    let Some(i) = sc520::info() else { return not_present() };
    println!("product id {:#04x} (0x00 = Elan SC520), stepping {}.{}", i.product, i.stepping.0, i.stepping.1);
    match i.cpu_mhz {
        Some(m) => println!("cpu clock {} MHz, cache {}", m, if i.write_through { "write-through" } else { "write-back" }),
        None => println!("cpu clock: unknown CPUCTL setting"),
    }
    print!("reset status at boot {:#04x}:", i.reset_status);
    for c in sc520::reset_causes(i.reset_status) {
        print!(" [{}]", c);
    }
    println!();
    println!("interrupt router: PIT0MAP={:#04x} UART1MAP={:#04x} (raw)", i.pit0_map, i.uart1_map);
    println!("mmcr @ {:#010x}", sc520::MMCR_BASE);
}

fn led(arg: Option<&str>) {
    if !sc520::PRESENT {
        return not_present();
    }
    match arg {
        Some("on") => {
            sc520::set_heartbeat(false);
            sc520::led(true);
        }
        Some("off") => sc520::set_heartbeat(false),
        Some("heartbeat") => sc520::set_heartbeat(true),
        None => println!(
            "led {}{}",
            if sc520::led_is_on() { "on" } else { "off" },
            if sc520::heartbeat_enabled() { " (heartbeat)" } else { "" }
        ),
        _ => println!("usage: led on|off|heartbeat"),
    }
}

fn gpio(pin: Option<&str>, action: Option<&str>) {
    if !sc520::PRESENT {
        return not_present();
    }
    let Some(pin) = pin else {
        println!("pin  mode  dir  level  note");
        for n in 0..32u8 {
            let p = sc520::pin(n).unwrap();
            let note = if n == sc520::LED_PIN {
                "error LED"
            } else if sc520::SAFE_PINS & (1 << n) != 0 {
                "free"
            } else {
                ""
            };
            println!(
                "{:>3}  {:<4}  {:<3}  {:<5}  {}",
                n,
                if p.interface_fn { "fn" } else { "pio" },
                if p.output { "out" } else { "in" },
                if p.high { "high" } else { "low" },
                note
            );
        }
        return;
    };
    let Ok(n) = pin.parse::<u8>() else { return println!("bad pin number: {}", pin) };
    let result = match action {
        None => {
            match sc520::pin(n) {
                Some(p) => println!("pio{}: {} {}", n, if p.output { "out" } else { "in" }, if p.high { "high" } else { "low" }),
                None => println!("no such pin"),
            }
            return;
        }
        Some("in") => sc520::set_direction(n, false),
        Some("out") => sc520::set_direction(n, true),
        Some("high") => sc520::set_level(n, true),
        Some("low") => sc520::set_level(n, false),
        Some(a) => return println!("unknown action {} (in|out|high|low)", a),
    };
    match result {
        Ok(()) => {}
        Err(sc520::GpioError::NotSafe) => println!("pio{} is not a free pin on the net4501 (free: 5-8, 11, 12, 21, 22)", n),
        Err(sc520::GpioError::NotPresent) => not_present(),
    }
}

fn wdt(action: Option<&str>, arg: Option<&str>) {
    if !sc520::PRESENT {
        return not_present();
    }
    match action {
        None => {
            let (secs, ctl, count) = sc520::watchdog_status().unwrap();
            match secs {
                Some(s) => println!("watchdog enabled, {} s timeout (ctl {:#06x}, count {:#010x})", s, ctl, count),
                None => println!("watchdog disabled (ctl {:#06x})", ctl),
            }
        }
        Some("on") => {
            let secs = arg.and_then(|a| a.parse().ok()).unwrap_or(16);
            let t = sc520::watchdog_enable(secs).unwrap();
            println!("watchdog on: board resets if the kernel stops idling for {} s", t);
        }
        Some("off") => {
            sc520::watchdog_disable();
            println!("watchdog off");
        }
        Some("hang") => {
            match sc520::watchdog_status().unwrap().0 {
                Some(s) => println!("hanging with interrupts off; expect a watchdog reset within {} s", s),
                None => println!("watchdog is off, so this hangs forever (use 'wdt on' first)"),
            }
            crate::arch::halt_forever();
        }
        Some(a) => println!("usage: wdt [on [secs]|off|hang], not {}", a),
    }
}

fn clocks() {
    if !sc520::PRESENT {
        return not_present();
    }
    println!("measuring for 2 s against GP timer 2 ({} Hz)...", sc520::GP_TIMER_HZ);
    let Some(hz) = sc520::measure_pit_hz(2 * pit::TICK_HZ) else {
        return println!("GP timer 2 isn't counting as expected (raw count {:#06x})", sc520::gp_count());
    };
    println!("PIT input clock: {} Hz measured", hz);
    println!("  expected (Elan PLL) {} Hz, PC standard 1193182 Hz, kernel uses {} Hz", 1_189_161, pit::PIT_HZ);
}

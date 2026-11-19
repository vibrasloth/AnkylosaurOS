//! Minimal serial command shell. (Grows into the real shell in milestone 5.)

use crate::arch::pit;
use crate::drivers::uart;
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
    match cmd {
        "" => {}
        "help" => {
            println!("  help     this text");
            println!("  uptime   time since boot");
            println!("  ticks    raw timer tick count ({} Hz)", pit::TICK_HZ);
            println!("  mem      memory map, frames, paging, heap");
            println!("  boot     boot loader info");
            println!("  heaptest exercise the heap allocator");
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

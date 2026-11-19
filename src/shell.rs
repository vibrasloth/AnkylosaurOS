//! Minimal serial command shell. (Grows into the real shell in milestone 5.)

use crate::arch::pit;
use crate::drivers::uart;
use crate::{print, println};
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
            println!("  int3     breakpoint exception (resumes)");
            println!("  ud       invalid opcode exception (halts)");
            println!("  gp       general protection fault (halts)");
            println!("  div0     divide error (halts)");
        }
        "uptime" => {
            let ms = pit::uptime_ms();
            let s = ms / 1000;
            println!("up {}d {:02}:{:02}:{:02}.{:03}", s / 86400, s / 3600 % 24, s / 60 % 60, s % 60, ms % 1000);
        }
        "ticks" => println!("{}", pit::ticks()),
        "int3" => unsafe { asm!("int3") },
        "ud" => unsafe { asm!("ud2") },
        "gp" => unsafe {
            // 0x18 is past the end of our 3-entry GDT -> #GP with error code 0x18
            asm!("mov ds, {0:x}", in(reg) 0x18u32);
        },
        "div0" => unsafe {
            asm!("div ecx", inout("eax") 1u32 => _, inout("edx") 0u32 => _, in("ecx") 0u32);
        },
        _ => println!("unknown command: {} (try 'help')", cmd),
    }
}

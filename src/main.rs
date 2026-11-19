#![no_std]
#![no_main]

mod arch;
mod boot;
mod drivers;

use core::panic::PanicInfo;

const MULTIBOOT_BOOTLOADER_MAGIC: u32 = 0x2BAD_B002;

#[unsafe(no_mangle)]
pub extern "C" fn kmain(magic: u32, mbi: u32) -> ! {
    drivers::uart::init();

    println!();
    println!("elanOS {} for Soekris net4501 (AMD Elan SC520)", env!("CARGO_PKG_VERSION"));

    if magic == MULTIBOOT_BOOTLOADER_MAGIC {
        // multiboot_info: flags @0, mem_lower @4, mem_upper @8 (KiB), valid if flags bit 0.
        let info = mbi as *const u32;
        let (flags, lower, upper) =
            unsafe { (info.read_volatile(), info.add(1).read_volatile(), info.add(2).read_volatile()) };
        if flags & 1 != 0 {
            println!("memory: {} KiB low, {} KiB high ({} MiB total)", lower, upper, (upper + 1024) / 1024);
        }
    } else {
        println!("warning: not booted by a multiboot loader (magic {:#010x})", magic);
    }

    println!("serial console: COM1 @ {} baud. Type to echo.", drivers::uart::BAUD);

    loop {
        let byte = drivers::uart::CONSOLE.lock().try_read_byte();
        if let Some(b) = byte {
            match b {
                b'\r' | b'\n' => println!(),
                _ => print!("{}", b as char),
            }
        }
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // Don't deadlock if we panicked while holding the console lock.
    unsafe { drivers::uart::CONSOLE.force_unlock() };
    println!("\n*** KERNEL PANIC: {}", info);
    arch::halt_forever()
}

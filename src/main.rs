#![no_std]
#![no_main]

mod arch;
mod boot;
mod drivers;
mod shell;

use core::panic::PanicInfo;

const MULTIBOOT_BOOTLOADER_MAGIC: u32 = 0x2BAD_B002;

#[unsafe(no_mangle)]
pub extern "C" fn kmain(magic: u32, mbi: u32) -> ! {
    drivers::uart::init();

    println!();
    println!("elanOS {} for Soekris net4501 (AMD Elan SC520)", env!("CARGO_PKG_VERSION"));
    #[cfg(feature = "qemu")]
    println!("(qemu build)");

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

    arch::init();
    drivers::uart::enable_rx_interrupts();
    arch::enable_interrupts();
    println!(
        "cpu: gdt/idt loaded, pic remapped, pit {} Hz (clock {} Hz), interrupts on",
        arch::pit::TICK_HZ,
        arch::pit::PIT_HZ
    );
    println!("serial console: COM1 @ {} baud, irq {}", drivers::uart::BAUD, drivers::uart::COM1_IRQ);

    shell::run()
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    arch::disable_interrupts();
    // Don't deadlock if we panicked while holding the console lock.
    unsafe { drivers::uart::CONSOLE.force_unlock() };
    println!("\n*** KERNEL PANIC: {}", info);
    arch::halt_forever()
}

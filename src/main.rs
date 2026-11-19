#![no_std]
#![no_main]

extern crate alloc;

mod arch;
mod boot;
mod drivers;
mod mm;
mod multiboot;
mod shell;

use core::panic::PanicInfo;

#[unsafe(no_mangle)]
pub extern "C" fn kmain(magic: u32, mbi: u32) -> ! {
    drivers::uart::init();

    println!();
    println!("elanOS {} for Soekris net4501 (AMD Elan SC520)", env!("CARGO_PKG_VERSION"));
    #[cfg(feature = "qemu")]
    println!("(qemu build)");

    let boot = multiboot::init(magic, mbi);
    if !boot.from_multiboot {
        println!("warning: not booted by a multiboot loader (magic {:#010x})", magic);
    }

    arch::init();
    mm::init(boot);
    let (usable, free) = mm::frame::frame_counts_kib();
    println!(
        "memory: {} KiB usable, {} KiB free, paging on, heap {} KiB @ {:#010x}",
        usable,
        free,
        mm::heap::HEAP_SIZE / 1024,
        mm::heap::HEAP_START
    );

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

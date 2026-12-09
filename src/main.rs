#![no_std]
#![no_main]

extern crate alloc;

mod arch;
mod boot;
mod breadcrumb;
mod config;
mod console;
mod crc;
mod drivers;
mod fs;
mod install;
mod mm;
mod multiboot;
mod net;
mod sched;
mod shell;
mod sync;

use core::panic::PanicInfo;

#[unsafe(no_mangle)]
pub extern "C" fn kmain(magic: u32, mbi: u32) -> ! {
    drivers::uart::init();

    println!();
    println!("AnkylosaurOS {} for Soekris net4501 (AMD Elan SC520)", env!("CARGO_PKG_VERSION"));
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

    drivers::sc520::init();
    match drivers::sc520::info() {
        Some(i) => {
            print!("sc520: product {:#04x} stepping {}.{}, cpu ", i.product, i.stepping.0, i.stepping.1);
            match i.cpu_mhz {
                Some(m) => print!("{} MHz", m),
                None => print!("? MHz"),
            }
            print!(", last reset:");
            let mut causes = drivers::sc520::reset_causes(i.reset_status).peekable();
            if causes.peek().is_none() {
                print!(" [none recorded]");
            }
            for cause in causes {
                print!(" [{}]", cause);
            }
            println!();
        }
        None => println!("sc520: not present (qemu build), LED/watchdog/GPIO disabled"),
    }
    if let Some(crumb) = breadcrumb::take() {
        println!("breadcrumb: the previous run was reset during: {}", crumb);
    }

    sched::init();
    drivers::uart::enable_rx_interrupts();
    arch::enable_interrupts();
    println!(
        "cpu: gdt/idt loaded, pic remapped, pit {} Hz (clock {} Hz), interrupts on",
        arch::pit::TICK_HZ,
        arch::pit::PIT_HZ
    );
    println!(
        "sched: preemptive round robin, {} ms slices, {} KiB thread stacks",
        1000 / arch::pit::TICK_HZ,
        sched::STACK_SIZE / 1024
    );
    println!("serial console: COM1 @ {} baud, irq {}", drivers::uart::BAUD, drivers::uart::COM1_IRQ);

    match drivers::ata::init() {
        0 => println!("disk: no ATA/CF drives"),
        _ => {
            for d in drivers::ata::DRIVES.lock().iter() {
                println!(
                    "disk: {}: {} ({} MiB{}), serial {}, fw {}",
                    d.name,
                    d.model,
                    d.size_mib(),
                    if d.compact_flash { ", CompactFlash" } else { "" },
                    d.serial,
                    d.firmware
                );
            }
        }
    }
    match fs::mount() {
        Some(desc) => {
            println!("fs: mounted {} (read-only)", desc);
            if let Some(n) = config::load() {
                println!("config: {} setting(s) from {}", n, config::FILE);
            }
        }
        None => println!("fs: no FAT file system found"),
    }

    let pci = drivers::pci::init();
    println!("pci: {} device(s)", pci.len());
    let nics = drivers::nic::init();
    for nic in drivers::nic::NICS.lock().iter_mut() {
        let state = nic.describe();
        println!(
            "{}: {} at io {:#06x} irq {}, mac {}, {}",
            nic.name,
            nic.chip,
            nic.io,
            nic.irq,
            drivers::nic::format_mac(&nic.mac),
            state
        );
    }
    if nics == 0 {
        println!("net: no supported network controllers found");
    } else {
        net::init();
        if let Err(e) = sched::spawn("net", net_thread) {
            println!("net: can't start the network thread: {}", e);
        }
    }

    shell::run()
}

/// Work done whenever the shell waits for input: feed the watchdog (so a wedged shell or
/// scheduler resets the board) and free finished threads.
pub fn idle() {
    drivers::sc520::watchdog_feed();
    sched::reap();
}

/// The network thread: runs the stack (DHCP, TCP services, telnet) and drains the NICs it
/// doesn't own, then sleeps until a NIC interrupt, console output for telnet, or the stack's
/// next timer (TCP retransmit, DHCP renew...), at most a second (driver housekeeping: link
/// checks). Commands that drive the stack themselves (`ping`, `install`) hold the NET lock
/// meanwhile; this thread then only does the driver work, every tick.
fn net_thread() {
    const MAX_SLEEP_MS: u64 = 1000;
    loop {
        let owned = net::owned_nic();
        let polled = net::poll();
        drivers::nic::idle_poll(owned);
        let ms = match polled {
            net::Polled::Ran(delay) => delay.unwrap_or(MAX_SLEEP_MS).min(MAX_SLEEP_MS),
            net::Polled::Busy => 0,
        };
        if ms == 0 && matches!(polled, net::Polled::Ran(_)) {
            sched::yield_now(); // more work right away, but let others run
            continue;
        }
        let ticks = (ms as u32 * arch::pit::TICK_HZ).div_ceil(1000).max(1);
        net::WAKE.wait(Some(ticks));
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let if_on = arch::interrupts_enabled();
    arch::disable_interrupts();
    // Don't deadlock if we panicked while holding the console lock.
    unsafe { drivers::uart::CONSOLE.force_unlock() };
    console::set_fatal(true);
    println!("\n*** KERNEL PANIC: {}", info);
    // Kill just this thread if that's safe (halts otherwise).
    arch::idt::kill_or_halt(if_on, "panic");
    sched::die()
}

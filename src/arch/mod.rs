pub mod gdt;
pub mod idt;
pub mod pic;
pub mod pit;
pub mod port;

use core::arch::asm;

/// Bring up the CPU tables and the PIC/PIT. Interrupts are still disabled on return;
/// call `enable_interrupts` once drivers have unmasked their IRQs.
pub fn init() {
    gdt::init();
    idt::init();
    pic::init();
    pit::init();
}

pub fn enable_interrupts() {
    unsafe { asm!("sti", options(nomem, nostack)) };
}

pub fn disable_interrupts() {
    unsafe { asm!("cli", options(nomem, nostack)) };
}

pub fn interrupts_enabled() -> bool {
    let flags: u32;
    unsafe { asm!("pushfd", "pop {}", out(reg) flags, options(nomem, preserves_flags)) };
    flags & (1 << 9) != 0
}

/// Run `f` with interrupts disabled, restoring the previous state afterwards.
pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    let was_enabled = interrupts_enabled();
    if was_enabled {
        disable_interrupts();
    }
    let r = f();
    if was_enabled {
        enable_interrupts();
    }
    r
}

/// Wait for the next interrupt with interrupts enabled. Once the scheduler runs, this blocks
/// only the current thread (`sched::wait_interrupt`); other threads keep running.
pub fn enable_interrupts_and_halt() {
    crate::sched::wait_interrupt();
}

/// Atomically enable interrupts and halt the CPU until the next one (`sti` takes effect after
/// the following instruction, so no interrupt can slip in between and be missed). Stops every
/// thread: only for the idle thread and before the scheduler starts.
pub fn halt_until_interrupt() {
    unsafe { asm!("sti", "hlt", options(nomem, nostack)) };
}

/// Reset the machine: SC520 RESCFG on the board; 8042 reset line, then a triple fault,
/// elsewhere (QEMU with -no-reboot exits instead).
pub fn reboot() -> ! {
    disable_interrupts();
    crate::drivers::sc520::reset();
    unsafe {
        port::outb(0x64, 0xFE);
        let null_idt = gdt::DescriptorTablePointer { limit: 0, base: 0 };
        asm!("lidt [{}]", "int3", in(reg) &null_idt, options(nostack));
    }
    halt_forever()
}

/// Halt the CPU forever with interrupts disabled.
pub fn halt_forever() -> ! {
    loop {
        unsafe { asm!("cli; hlt", options(nomem, nostack)) };
    }
}

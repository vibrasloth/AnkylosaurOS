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

/// Atomically enable interrupts and halt until the next one (`sti` takes effect after the
/// following instruction, so no interrupt can slip in between and be missed).
pub fn enable_interrupts_and_halt() {
    unsafe { asm!("sti", "hlt", options(nomem, nostack)) };
}

/// Halt the CPU forever with interrupts disabled.
pub fn halt_forever() -> ! {
    loop {
        unsafe { asm!("cli; hlt", options(nomem, nostack)) };
    }
}

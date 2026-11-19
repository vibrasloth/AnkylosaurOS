pub mod port;

/// Halt the CPU forever with interrupts disabled.
pub fn halt_forever() -> ! {
    loop {
        unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)) };
    }
}

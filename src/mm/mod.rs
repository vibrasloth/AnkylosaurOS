//! Memory management: physical frames, paging, kernel heap.

pub mod frame;
pub mod heap;
pub mod paging;

use crate::multiboot::BootInfo;

pub const PAGE_SIZE: u32 = 4096;

unsafe extern "C" {
    static __kernel_start: u8;
    static __ro_end: u8;
    static __kernel_end: u8;
    static __stack_guard: u8;
    static __stack_bottom: u8;
    static __stack_top: u8;
}

/// Kernel image symbols from linker.ld / boot.rs.
pub fn kernel_start() -> u32 {
    &raw const __kernel_start as u32
}
pub fn kernel_ro_end() -> u32 {
    &raw const __ro_end as u32
}
pub fn kernel_end() -> u32 {
    &raw const __kernel_end as u32
}
pub fn stack_guard() -> u32 {
    &raw const __stack_guard as u32
}
pub fn stack_bottom() -> u32 {
    &raw const __stack_bottom as u32
}
pub fn stack_top() -> u32 {
    &raw const __stack_top as u32
}

pub const fn align_up(x: u32, a: u32) -> u32 {
    (x + a - 1) & !(a - 1)
}

pub fn init(boot: &BootInfo) {
    frame::init(boot);
    paging::init(frame::ram_end());
    heap::init();
}

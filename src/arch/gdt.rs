//! Flat 32-bit GDT: ring-0 code and data covering all 4 GiB.
//! We replace the loader's GDT because Multiboot makes no promises about where it lives.

use core::arch::asm;

pub const KERNEL_CODE: u16 = 0x08;
pub const KERNEL_DATA: u16 = 0x10;

#[repr(C, packed)]
pub struct DescriptorTablePointer {
    pub limit: u16,
    pub base: u32,
}

static GDT: [u64; 3] = [
    0,                     // null
    0x00CF_9A00_0000_FFFF, // 0x08: code, base 0, limit 4G, 32-bit, DPL0, exec/read
    0x00CF_9200_0000_FFFF, // 0x10: data, base 0, limit 4G, 32-bit, DPL0, read/write
];

pub fn init() {
    let ptr = DescriptorTablePointer {
        limit: (size_of_val(&GDT) - 1) as u16,
        base: GDT.as_ptr() as u32,
    };
    unsafe {
        asm!(
            "lgdt ({ptr})",
            "ljmp ${code}, $2f", // reload CS
            "2:",
            "mov ${data}, %ax",
            "mov %ax, %ds",
            "mov %ax, %es",
            "mov %ax, %fs",
            "mov %ax, %gs",
            "mov %ax, %ss",
            ptr = in(reg) &ptr,
            code = const KERNEL_CODE,
            data = const KERNEL_DATA,
            out("eax") _,
            options(att_syntax, preserves_flags),
        );
    }
}

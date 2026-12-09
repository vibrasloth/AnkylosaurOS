//! GDT: flat 32-bit ring-0 code/data, plus two TSSs.
//!
//! - MAIN_TSS is loaded into TR. Nothing uses it yet except as the place the CPU saves the
//!   interrupted state when a task switch happens (and later, ring-0 stack for user mode).
//! - DOUBLE_FAULT_TSS is the target of a task gate on vector 8. A task switch gives the
//!   double-fault handler a fresh, known-good stack, so a kernel stack overflow (fault while
//!   pushing the #PF frame onto a dead stack) gets reported instead of triple-faulting.

use core::arch::asm;

pub const KERNEL_CODE: u16 = 0x08;
pub const KERNEL_DATA: u16 = 0x10;
pub const MAIN_TSS: u16 = 0x18;
pub const DOUBLE_FAULT_TSS: u16 = 0x20;

#[repr(C, packed)]
pub struct DescriptorTablePointer {
    pub limit: u16,
    pub base: u32,
}

/// 32-bit Task State Segment. Segment selector fields use the low 16 bits.
#[repr(C)]
pub struct Tss {
    pub link: u32,
    pub esp0: u32,
    pub ss0: u32,
    pub esp1: u32,
    pub ss1: u32,
    pub esp2: u32,
    pub ss2: u32,
    pub cr3: u32,
    pub eip: u32,
    pub eflags: u32,
    pub eax: u32,
    pub ecx: u32,
    pub edx: u32,
    pub ebx: u32,
    pub esp: u32,
    pub ebp: u32,
    pub esi: u32,
    pub edi: u32,
    pub es: u32,
    pub cs: u32,
    pub ss: u32,
    pub ds: u32,
    pub fs: u32,
    pub gs: u32,
    pub ldt: u32,
    pub iomap: u32, // trap flag (bit 0) | I/O bitmap offset (bits 16-31)
}

const TSS_SIZE: u32 = size_of::<Tss>() as u32;

impl Tss {
    const fn new() -> Self {
        Self {
            link: 0, esp0: 0, ss0: 0, esp1: 0, ss1: 0, esp2: 0, ss2: 0, cr3: 0, eip: 0,
            eflags: 0, eax: 0, ecx: 0, edx: 0, ebx: 0, esp: 0, ebp: 0, esi: 0, edi: 0, es: 0,
            cs: 0, ss: 0, ds: 0, fs: 0, gs: 0, ldt: 0,
            iomap: TSS_SIZE << 16, // I/O bitmap offset past the limit = no bitmap
        }
    }
}

#[repr(C, align(16))]
struct Stack([u8; 8192]);

static mut GDT: [u64; 5] = [0; 5];
static mut MAIN: Tss = Tss::new();
static mut DOUBLE_FAULT: Tss = Tss::new();
static mut DOUBLE_FAULT_STACK: Stack = Stack([0; 8192]);

/// Build a segment descriptor. `access` = P|DPL|S|type, `flags` = G|D/B|L|AVL.
const fn descriptor(base: u32, limit: u32, access: u8, flags: u8) -> u64 {
    (limit as u64 & 0xFFFF)
        | ((base as u64 & 0xFF_FFFF) << 16)
        | ((access as u64) << 40)
        | (((limit as u64 >> 16) & 0xF) << 48)
        | (((flags as u64) & 0xF) << 52)
        | ((base as u64 >> 24) << 56)
}

pub fn init() {
    unsafe {
        let gdt = &raw mut GDT;
        let main = &raw mut MAIN;
        let df = &raw mut DOUBLE_FAULT;

        // Accessed bits pre-set (0x9B/0x93) so the CPU never needs to write the GDT.
        (*gdt)[1] = descriptor(0, 0xFFFFF, 0x9B, 0xC); // code: 4 KiB granular, 32-bit
        (*gdt)[2] = descriptor(0, 0xFFFFF, 0x93, 0xC); // data
        (*gdt)[3] = descriptor(main as u32, TSS_SIZE - 1, 0x89, 0); // available 32-bit TSS
        (*gdt)[4] = descriptor(df as u32, TSS_SIZE - 1, 0x89, 0);

        let stack = &raw mut DOUBLE_FAULT_STACK;
        (*df).eip = super::idt::double_fault_entry as *const () as u32;
        (*df).esp = stack as u32 + size_of::<Stack>() as u32;
        (*df).eflags = 0x2; // reserved bit 1; IF clear
        (*df).cs = KERNEL_CODE as u32;
        (*df).ss = KERNEL_DATA as u32;
        (*df).ds = KERNEL_DATA as u32;
        (*df).es = KERNEL_DATA as u32;
        (*df).fs = KERNEL_DATA as u32;
        (*df).gs = KERNEL_DATA as u32;

        let ptr = DescriptorTablePointer {
            limit: (size_of::<[u64; 5]>() - 1) as u16,
            base: gdt as u32,
        };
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
            "mov ${tss}, %ax",
            "ltr %ax",
            ptr = in(reg) &ptr,
            code = const KERNEL_CODE,
            data = const KERNEL_DATA,
            tss = const MAIN_TSS,
            out("eax") _,
            options(att_syntax, preserves_flags),
        );
    }
}

/// Both tasks need the kernel page directory: task switches load CR3 from the TSS (and never
/// save it), including the switch back to the main task after a recovered double fault.
pub fn set_task_cr3(cr3: u32) {
    unsafe {
        (*(&raw mut DOUBLE_FAULT)).cr3 = cr3;
        (*(&raw mut MAIN)).cr3 = cr3;
    }
}

/// Make the main task resume at `eip` with stack `esp`, interrupts disabled, flat kernel
/// segments, when the double-fault task returns to it (instead of where it faulted).
pub fn redirect_main_task(eip: u32, esp: u32) {
    let main = unsafe { &mut *(&raw mut MAIN) };
    main.eip = eip;
    main.esp = esp;
    main.eflags = 0x2; // IF clear; the frame resumed at `eip` restores the thread's flags
    main.cs = KERNEL_CODE as u32;
    for seg in [&mut main.ss, &mut main.ds, &mut main.es, &mut main.fs, &mut main.gs] {
        *seg = KERNEL_DATA as u32;
    }
}

/// State of the interrupted task, saved by the CPU on a task switch (i.e. at a double fault).
pub fn interrupted_state() -> &'static Tss {
    unsafe { &*(&raw const MAIN) }
}

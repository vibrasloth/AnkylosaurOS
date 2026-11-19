//! IDT, interrupt entry stubs, and the common Rust dispatcher.
//!
//! Every vector gets a 16-byte stub (at `isr_stubs + 16 * vector`) that pushes a dummy error
//! code (unless the CPU pushed a real one) and the vector number, then jumps to `isr_common`,
//! which saves all registers into a `TrapFrame` and calls `isr_dispatch`.

use super::gdt::{DescriptorTablePointer, KERNEL_CODE, KERNEL_DATA};
use super::{pic, pit};
use crate::drivers::uart;
use core::arch::{asm, global_asm};

global_asm!(
    r#"
    .section .text.isr, "ax"
    .global isr_stubs
    .p2align 4
isr_stubs:
    .set vec, 0
    .rept 256
    .p2align 4
    /* vectors where the CPU pushes an error code itself */
    .if (vec == 8) || (vec == 10) || (vec == 11) || (vec == 12) || (vec == 13) || (vec == 14) || (vec == 17) || (vec == 21) || (vec == 29) || (vec == 30)
    .else
    pushl $0
    .endif
    pushl $vec
    jmp isr_common
    .set vec, vec + 1
    .endr

isr_common:
    pushal
    push %ds
    push %es
    push %fs
    push %gs
    mov ${data}, %ax
    mov %ax, %ds
    mov %ax, %es
    mov %ax, %fs
    mov %ax, %gs
    cld
    push %esp              /* &TrapFrame */
    call isr_dispatch
    add $4, %esp
    pop %gs
    pop %fs
    pop %es
    pop %ds
    popal
    add $8, %esp           /* vector + error code */
    iret
"#,
    data = const KERNEL_DATA,
    options(att_syntax)
);

unsafe extern "C" {
    static isr_stubs: u8;
}

/// Register state saved by `isr_common`, lowest address first.
#[repr(C)]
#[derive(Debug)]
pub struct TrapFrame {
    pub gs: u32,
    pub fs: u32,
    pub es: u32,
    pub ds: u32,
    // pushal order
    pub edi: u32,
    pub esi: u32,
    pub ebp: u32,
    pub _esp: u32, // value of ESP inside isr_common; useless
    pub ebx: u32,
    pub edx: u32,
    pub ecx: u32,
    pub eax: u32,
    // pushed by stub / CPU
    pub vector: u32,
    pub error: u32,
    pub eip: u32,
    pub cs: u32,
    pub eflags: u32,
    // ss:esp follow only on a privilege change (not yet: everything is ring 0)
}

impl TrapFrame {
    /// ESP at the moment of the fault (ring-0 faults don't push SS:ESP).
    fn fault_esp(&self) -> u32 {
        (&self.eflags as *const u32 as u32) + 4
    }
}

const IRQ_BASE: u32 = pic::MASTER_VECTOR as u32;

static mut IDT: [u64; 256] = [0; 256];

fn gate(handler: u32) -> u64 {
    // 32-bit interrupt gate, present, DPL0 (type_attr 0x8E): IF is cleared on entry.
    (handler as u64 & 0xFFFF)
        | ((KERNEL_CODE as u64) << 16)
        | (0x8E_u64 << 40)
        | ((handler as u64 >> 16) << 48)
}

pub fn init() {
    let base = &raw const isr_stubs as u32;
    let idt = &raw mut IDT;
    unsafe {
        for v in 0..256 {
            (*idt)[v] = gate(base + 16 * v as u32);
        }
        let ptr = DescriptorTablePointer {
            limit: (size_of::<[u64; 256]>() - 1) as u16,
            base: idt as u32,
        };
        asm!("lidt [{}]", in(reg) &ptr, options(readonly, nostack, preserves_flags));
    }
}

const EXCEPTION_NAMES: [&str; 32] = [
    "Divide Error (#DE)",
    "Debug (#DB)",
    "NMI",
    "Breakpoint (#BP)",
    "Overflow (#OF)",
    "BOUND Range Exceeded (#BR)",
    "Invalid Opcode (#UD)",
    "Device Not Available (#NM)",
    "Double Fault (#DF)",
    "Coprocessor Segment Overrun",
    "Invalid TSS (#TS)",
    "Segment Not Present (#NP)",
    "Stack-Segment Fault (#SS)",
    "General Protection (#GP)",
    "Page Fault (#PF)",
    "Reserved",
    "x87 FPU Error (#MF)",
    "Alignment Check (#AC)",
    "Machine Check (#MC)",
    "SIMD FP Exception (#XM)",
    "Virtualization (#VE)",
    "Control Protection (#CP)",
    "Reserved",
    "Reserved",
    "Reserved",
    "Reserved",
    "Reserved",
    "Reserved",
    "Reserved",
    "Reserved",
    "Reserved",
    "Reserved",
];

#[unsafe(no_mangle)]
extern "C" fn isr_dispatch(frame: &mut TrapFrame) {
    match frame.vector {
        0..32 => exception(frame),
        v if v >= IRQ_BASE && v < IRQ_BASE + 16 => {
            let irq = (v - IRQ_BASE) as u8;
            if pic::is_spurious(irq) {
                return;
            }
            match irq {
                0 => pit::tick(),
                4 => uart::handle_irq(),
                _ => {}
            }
            pic::eoi(irq);
        }
        v => {
            unsafe { uart::CONSOLE.force_unlock() };
            crate::println!("unexpected interrupt vector {}", v);
        }
    }
}

fn exception(f: &mut TrapFrame) {
    // We may have faulted while holding the console lock.
    unsafe { uart::CONSOLE.force_unlock() };

    let name = EXCEPTION_NAMES[f.vector as usize];
    crate::println!("\n*** EXCEPTION {}: {}  err={:#010x}", f.vector, name, f.error);
    dump(f);

    // Breakpoint and debug traps are resumable; everything else is fatal for now.
    if matches!(f.vector, 1 | 3) {
        crate::println!("(resuming)");
        return;
    }
    crate::println!("system halted.");
    super::halt_forever();
}

fn dump(f: &TrapFrame) {
    let (cr0, cr2, cr3): (u32, u32, u32);
    unsafe {
        asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
        asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
    }
    crate::println!("EIP={:08x} CS={:04x} EFLAGS={:08x}", f.eip, f.cs, f.eflags);
    crate::println!("EAX={:08x} EBX={:08x} ECX={:08x} EDX={:08x}", f.eax, f.ebx, f.ecx, f.edx);
    crate::println!("ESI={:08x} EDI={:08x} EBP={:08x} ESP={:08x}", f.esi, f.edi, f.ebp, f.fault_esp());
    crate::println!("DS={:04x} ES={:04x} FS={:04x} GS={:04x}", f.ds, f.es, f.fs, f.gs);
    crate::println!("CR0={:08x} CR2={:08x} CR3={:08x}", cr0, cr2, cr3);
}

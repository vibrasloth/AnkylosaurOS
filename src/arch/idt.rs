//! IDT, interrupt entry stubs, and the common Rust dispatcher.
//!
//! Every vector gets a 16-byte stub (at `isr_stubs + 16 * vector`) that pushes a dummy error
//! code (unless the CPU pushed a real one) and the vector number, then jumps to `isr_common`,
//! which saves all registers into a `TrapFrame` and calls `isr_dispatch`. That returns the
//! frame to resume: the same one, or another thread's (a context switch, see sched.rs).

use super::gdt::{self, DOUBLE_FAULT_TSS, DescriptorTablePointer, KERNEL_CODE, KERNEL_DATA};
use super::{pic, pit};
use crate::drivers::uart;
use crate::sched;
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicUsize, Ordering};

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
    mov %eax, %esp         /* the frame to resume (another thread's after a switch) */
    .global isr_resume
isr_resume:                /* also entered with ESP = a saved frame after a double fault */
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

// Double-fault task entry (TSS EIP). The CPU pushed an error code on the task's fresh
// stack. If the handler returns, the faulting thread was killed: IRET with NT set returns
// to the main task, whose saved state the handler redirected to another thread. That IRET
// saves this task's EIP just past it, so the next double fault enters at the `jmp`.
global_asm!(
    r#"
    .section .text.double_fault, "ax"
    .global double_fault_entry
double_fault_entry:
    add $4, %esp           /* error code (always 0) */
    call {handler}
    pushfl
    orl $0x4000, (%esp)    /* NT: IRET is a task return (the CPU set it; make sure) */
    popfl
    iret
    jmp double_fault_entry

    /* Where the main task resumes after a recovered double fault (ESP = a saved frame):
       the task switch set CR0.TS; clear it (no FPU state, but keep CR0 as it was). */
    .global double_fault_resume
double_fault_resume:
    clts
    jmp isr_resume
"#,
    handler = sym double_fault_task,
    options(att_syntax)
);

unsafe extern "C" {
    static isr_stubs: u8;
    fn double_fault_resume();
    pub fn double_fault_entry();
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

/// Handlers for IRQs other than the timer (0) and COM1 (4), stored as fn pointers.
/// One handler per line; a driver whose devices share a line handles all of them.
static IRQ_HANDLERS: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];

/// Register `handler(irq)` for an IRQ line (replaces any previous one). Unmask it after.
pub fn register_irq(irq: u8, handler: fn(u8)) {
    IRQ_HANDLERS[irq as usize & 15].store(handler as usize, Ordering::Release);
}

static mut IDT: [u64; 256] = [0; 256];

fn gate(handler: u32) -> u64 {
    // 32-bit interrupt gate, present, DPL0 (type_attr 0x8E): IF is cleared on entry.
    (handler as u64 & 0xFFFF)
        | ((KERNEL_CODE as u64) << 16)
        | (0x8E_u64 << 40)
        | ((handler as u64 >> 16) << 48)
}

fn task_gate(tss_selector: u16) -> u64 {
    // Task gate, present, DPL0 (type_attr 0x85). Offset fields unused.
    ((tss_selector as u64) << 16) | (0x85_u64 << 40)
}

pub fn init() {
    let base = &raw const isr_stubs as u32;
    let idt = &raw mut IDT;
    unsafe {
        for v in 0..256 {
            (*idt)[v] = gate(base + 16 * v as u32);
        }
        // Double fault switches to its own task (and stack): see gdt.rs.
        (*idt)[8] = task_gate(DOUBLE_FAULT_TSS);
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
extern "C" fn isr_dispatch(frame_ptr: *mut TrapFrame) -> *mut TrapFrame {
    let frame = unsafe { &mut *frame_ptr };
    match frame.vector {
        0..32 => exception(frame_ptr),
        sched::YIELD_VECTOR => sched::schedule(frame_ptr, sched::Event::Yield),
        v if v >= IRQ_BASE && v < IRQ_BASE + 16 => {
            let irq = (v - IRQ_BASE) as u8;
            if pic::is_spurious(irq) {
                return frame_ptr;
            }
            match irq {
                0 => {
                    pit::tick();
                    crate::drivers::sc520::on_tick(pit::ticks());
                }
                4 => uart::handle_irq(),
                n => {
                    let h = IRQ_HANDLERS[n as usize].load(Ordering::Acquire);
                    if h != 0 {
                        let handler: fn(u8) = unsafe { core::mem::transmute(h) };
                        handler(n);
                    }
                }
            }
            pic::eoi(irq);
            sched::schedule(frame_ptr, if irq == 0 { sched::Event::Tick } else { sched::Event::Irq })
        }
        v => {
            unsafe { uart::CONSOLE.force_unlock() };
            crate::log!("unexpected interrupt vector {}\n", v);
            frame_ptr
        }
    }
}

/// Report an exception; returns the frame to resume: the same one for int3/debug traps,
/// another thread's when the faulting thread could be killed. Otherwise halts.
fn exception(frame_ptr: *mut TrapFrame) -> *mut TrapFrame {
    let f = unsafe { &*frame_ptr };
    // We may have faulted while holding the console lock.
    unsafe { uart::CONSOLE.force_unlock() };
    // Breakpoint and debug traps are resumable: report them on the thread's own tty. A fatal
    // report goes to COM1 (a network tty's output would never be sent).
    let resumable = matches!(f.vector, 1 | 3);
    crate::console::set_fatal(!resumable);

    let name = EXCEPTION_NAMES[f.vector as usize];
    crate::println!("\n*** EXCEPTION {}: {}  err={:#010x}", f.vector, name, f.error);
    if f.vector == 14 {
        explain_page_fault(f.error);
    }
    dump(f);

    if resumable {
        crate::println!("(resuming)");
        return frame_ptr;
    }
    kill_or_halt(f.eflags & EFLAGS_IF != 0, name);
    sched::schedule(frame_ptr, sched::Event::Yield)
}

const EFLAGS_IF: u32 = 1 << 9;

/// After a fatal fault or panic, reported on COM1 (`set_fatal`): kill the running thread if
/// that's safe (`sched::killable`) and replace it if it was a shell, else halt. `if_on`:
/// interrupts were enabled where it happened. On return the thread is marked dead and the
/// caller switches away from it; interrupts must be disabled.
pub fn kill_or_halt(if_on: bool, what: &str) {
    let victim = sched::killable(if_on).and_then(|v| crate::shell::replace_killed(v.tty, v.id).map(|r| (v, r)));
    let (v, replaced) = match victim {
        Ok(x) => x,
        Err(why) => {
            crate::println!("system halted ({}).", why);
            super::halt_forever();
        }
    };
    crate::println!("killed thread {} ({}) on tty{}{}.", v.id, v.name, v.tty, replaced);
    crate::console::set_fatal(false);
    if v.tty != crate::console::SERIAL {
        // Tell the session too (the register dump went to COM1 only).
        crate::println!("\n*** {}: thread {} ({}) killed{} (details on the console)", what, v.id, v.name, replaced);
    }
    // Redraw the prompts the report broke into; a new shell prints its own.
    for t in [crate::console::SERIAL, v.tty] {
        if !(t == v.tty && !replaced.is_empty()) {
            crate::console::request_redraw(t);
        }
    }
    sched::kill_current();
}

fn control_registers() -> (u32, u32, u32) {
    let (cr0, cr2, cr3): (u32, u32, u32);
    unsafe {
        asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags));
        asm!("mov {}, cr2", out(reg) cr2, options(nomem, nostack, preserves_flags));
        asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
    }
    (cr0, cr2, cr3)
}

fn explain_page_fault(err: u32) {
    let (_, addr, _) = control_registers();
    let what = if err & 1 != 0 { "protection violation" } else { "page not present" };
    let access = if err & 2 != 0 { "write" } else { "read" };
    let mode = if err & 4 != 0 { "user" } else { "kernel" };
    crate::print!("{} {} of {:#010x} ({}): {}", mode, access, addr, what, region_hint(addr));
    crate::println!();
}

fn region_hint(addr: u32) -> &'static str {
    let guard = crate::mm::stack_guard();
    if addr < 0x1000 {
        "null pointer dereference"
    } else if (guard..guard + 0x1000).contains(&addr) {
        "kernel stack overflow (hit guard page)"
    } else if sched::guard_slot(addr).is_some() {
        "thread stack overflow (hit guard area)"
    } else if (crate::mm::kernel_start()..crate::mm::kernel_ro_end()).contains(&addr) {
        "kernel code/rodata is read-only"
    } else if addr >= crate::mm::heap::HEAP_START
        && addr < crate::mm::heap::HEAP_START + crate::mm::heap::HEAP_SIZE
    {
        "inside heap"
    } else {
        "unmapped address"
    }
}

fn dump(f: &TrapFrame) {
    let (cr0, cr2, cr3) = control_registers();
    crate::println!("EIP={:08x} CS={:04x} EFLAGS={:08x}", f.eip, f.cs, f.eflags);
    crate::println!("EAX={:08x} EBX={:08x} ECX={:08x} EDX={:08x}", f.eax, f.ebx, f.ecx, f.edx);
    crate::println!("ESI={:08x} EDI={:08x} EBP={:08x} ESP={:08x}", f.esi, f.edi, f.ebp, f.fault_esp());
    crate::println!("DS={:04x} ES={:04x} FS={:04x} GS={:04x}", f.ds, f.es, f.fs, f.gs);
    crate::println!("CR0={:08x} CR2={:08x} CR3={:08x}", cr0, cr2, cr3);
}

/// The double-fault task's handler (vector 8 task gate, entered via `double_fault_entry`).
/// Runs on its own stack with the interrupted state saved in the main TSS. Returns only if
/// the faulting thread was killed, with the main task redirected to the next thread.
extern "C" fn double_fault_task() {
    unsafe { uart::CONSOLE.force_unlock() };
    crate::console::set_fatal(true);
    let t = gdt::interrupted_state();
    let (cr0, cr2, cr3) = control_registers();
    crate::println!("\n*** DOUBLE FAULT");
    let guard = crate::mm::stack_guard();
    if t.esp >= guard && t.esp < crate::mm::stack_bottom() + 256 {
        crate::println!("ESP {:#010x} is at the boot stack guard page: kernel stack overflow", t.esp);
    }
    if let Some(slot) = sched::guard_slot(t.esp.wrapping_sub(4)) {
        // (Don't look up the owner's name here: that takes the scheduler lock.)
        crate::println!("ESP {:#010x} is at the guard area of thread stack slot {}: stack overflow", t.esp, slot);
    }
    crate::println!("EIP={:08x} CS={:04x} EFLAGS={:08x}", t.eip, t.cs, t.eflags);
    crate::println!("EAX={:08x} EBX={:08x} ECX={:08x} EDX={:08x}", t.eax, t.ebx, t.ecx, t.edx);
    crate::println!("ESI={:08x} EDI={:08x} EBP={:08x} ESP={:08x}", t.esi, t.edi, t.ebp, t.esp);
    crate::println!("CR0={:08x} CR2={:08x} CR3={:08x}", cr0, cr2, cr3);
    let if_on = t.eflags & EFLAGS_IF != 0;
    kill_or_halt(if_on, "double fault");
    // The thread's stack is unusable: resume the next thread's saved frame directly.
    let next = sched::schedule(core::ptr::null_mut(), sched::Event::Yield);
    gdt::redirect_main_task(double_fault_resume as *const () as u32, next as u32);
}

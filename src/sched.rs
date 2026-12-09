//! Kernel threads and a round-robin, preemptive scheduler (single CPU, ring 0, one address
//! space).
//!
//! Context switch: every interrupt entry saves the full register state as a `TrapFrame` on the
//! current stack (arch/idt.rs), and `isr_dispatch` returns the frame to resume. Switching
//! threads = saving the current thread's frame pointer and returning another thread's.
//! Voluntary switches use a software interrupt (`int YIELD_VECTOR`), so there's one path.
//!
//! Scheduling points: every hardware IRQ (timer tick = 10 ms time slice), `yield_now`,
//! `wait_interrupt`, `sleep_*`, `WaitQueue::wait` and `exit`. When no thread is ready the
//! idle thread halts the CPU.
//!
//! Blocking, from cheapest to most wakeups:
//! - `WaitQueue::wait(timeout)`: until someone calls `wake_all` on that queue (from a thread
//!   or an IRQ handler) or the timeout passes. For threads that wait on one known event.
//! - `sleep_ticks` / `sleep_until`: until a tick count.
//! - `wait_interrupt`: until the next hardware interrupt of any kind (incl. the 10 ms tick).
//!   For polling loops that don't know what will happen next.
//! Lost wakeups: check the condition with interrupts disabled, then block. Wakers (IRQ
//! handlers, other threads) can't run in between on a single CPU.
//!
//! Locking rules with preemption:
//! - Data touched by IRQ handlers or the scheduler: spin locks taken with interrupts disabled
//!   (no preemption while held). `SCHED` itself is one.
//! - Long-held locks (network stack, NICs, disk, FS): `sync::Mutex`, which yields while it
//!   waits; never take one with interrupts disabled if another thread may hold it.
//!
//! Thread stacks: 32 KiB each, mapped at `STACK_REGION + slot * SLOT_SIZE` with 32 KiB of
//! unmapped guard below (a stack overflow page-faults instead of corrupting a neighbour).
//! Kernel code is soft-float (no x87 state to save).
//!
//! Faults: a thread that faults (or panics) is killed instead of halting the system when
//! that's safe (`killable`): it faulted with interrupts enabled, so it held no spin lock (they
//! are only taken with interrupts off), it holds no `sync` lock (counted per thread, see
//! `lock_held`), and it isn't the idle thread. What it allocated stays allocated.

use crate::arch::gdt::{KERNEL_CODE, KERNEL_DATA};
use crate::arch::idt::TrapFrame;
use crate::arch::{self, pit};
use crate::mm::{self, PAGE_SIZE, frame, paging};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use spin::Mutex;

pub const YIELD_VECTOR: u32 = 0x81;
pub const STACK_REGION: u32 = 0xE000_0000;
const SLOT_SIZE: u32 = 64 * 1024;
const SLOTS: u32 = 64;
pub const STACK_SIZE: u32 = 32 * 1024;
/// Fill pattern for new stacks, to measure how deep they've been used.
const STACK_FILL: u32 = 0x4B53_5441; // "ATSK"
const EFLAGS_IF: u32 = 1 << 9;
const EFLAGS_RESERVED: u32 = 1 << 1;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Ready,
    /// Blocked until the next hardware interrupt.
    WaitIrq,
    /// Blocked on a wait queue and/or until a tick (`Thread::queue`, `Thread::wake_at`).
    Sleep,
    /// Finished; its stack is freed by `reap`.
    Dead,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Running => "run",
            State::Ready => "ready",
            State::WaitIrq => "wait",
            State::Sleep => "sleep",
            State::Dead => "dead",
        }
    }
}

struct Thread {
    id: u32,
    name: String,
    state: State,
    /// Saved `TrapFrame` address while not running.
    esp: u32,
    /// Stack slot, or None for the boot stack (thread 0).
    slot: Option<u32>,
    idle: bool,
    /// Timer ticks spent running (CPU time in 10 ms units).
    ticks: u32,
    /// Times switched to.
    runs: u32,
    /// While sleeping: the wait queue (its address; 0 = none) and the tick to wake at.
    queue: usize,
    wake_at: Option<u32>,
    /// The last sleep ended by a `wake_all` rather than the timeout.
    woken: bool,
    /// The thread's terminal (console.rs): where its `print!` goes and input comes from.
    tty: usize,
    /// `sync` locks held, saved here while not running (`CURRENT_LOCKS` while running).
    locks: u32,
}

struct Sched {
    threads: Vec<Thread>,
    current: usize,
    next_id: u32,
    slots_used: u64,
}

/// Only locked with interrupts disabled.
static SCHED: Mutex<Sched> = Mutex::new(Sched { threads: Vec::new(), current: 0, next_id: 0, slots_used: 0 });
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// The running thread's tty, updated on every switch (read on every `print!`, lock-free).
static CURRENT_TTY: AtomicUsize = AtomicUsize::new(0);
/// `sync` locks the running thread holds, swapped on every switch (updated lock-free).
static CURRENT_LOCKS: AtomicU32 = AtomicU32::new(0);
/// The running thread's id.
static CURRENT_ID: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Tick,
    Irq,
    Yield,
}

global_asm!(
    r#"
    .section .text.thread_start, "ax"
    .global thread_start
thread_start:
    /* First run of a thread: the scheduler's frame put the closure pointer in EAX. */
    xor ebp, ebp
    push eax
    call {entry}
    ud2
"#,
    entry = sym thread_entry,
);

unsafe extern "C" {
    fn thread_start();
}

type Entry = Box<dyn FnOnce() + Send>;

extern "C" fn thread_entry(arg: u32) -> ! {
    let f = unsafe { Box::from_raw(arg as *mut Entry) };
    f();
    exit()
}

fn slot_top(slot: u32) -> u32 {
    STACK_REGION + (slot + 1) * SLOT_SIZE
}

fn slot_bottom(slot: u32) -> u32 {
    slot_top(slot) - STACK_SIZE
}

/// Is `addr` in a thread stack's guard area? Returns the slot.
pub fn guard_slot(addr: u32) -> Option<u32> {
    if !(STACK_REGION..STACK_REGION + SLOTS * SLOT_SIZE).contains(&addr) {
        return None;
    }
    let slot = (addr - STACK_REGION) / SLOT_SIZE;
    (addr < slot_bottom(slot)).then_some(slot)
}

/// Make the running boot code thread 0 ("main") and start the idle thread. Call before
/// interrupts are enabled, after the heap is up.
pub fn init() {
    arch::without_interrupts(|| {
        let mut s = SCHED.lock();
        s.threads.push(Thread {
            id: 0,
            name: String::from("main"),
            state: State::Running,
            esp: 0,
            slot: None,
            idle: false,
            ticks: 0,
            runs: 1,
            queue: 0,
            wake_at: None,
            woken: false,
            tty: 0,
            locks: CURRENT_LOCKS.load(Ordering::Relaxed),
        });
        s.next_id = 1;
    });
    spawn_inner("idle", true, 0, Box::new(|| loop {
        arch::halt_until_interrupt();
    }))
    .expect("sched: can't create the idle thread");
    ACTIVE.store(true, Ordering::Release);
}

pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// The running thread's tty.
pub fn current_tty() -> usize {
    CURRENT_TTY.load(Ordering::Relaxed)
}

/// The running thread's id.
pub fn current_id() -> u32 {
    CURRENT_ID.load(Ordering::Relaxed)
}

/// The running thread took (+1) or released (-1) a `sync` lock.
pub fn lock_held(delta: i32) {
    CURRENT_LOCKS.fetch_add(delta as u32, Ordering::Relaxed);
}

/// Start a kernel thread running `f`, on the current thread's tty. Returns its id.
pub fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> Result<u32, &'static str> {
    spawn_on(current_tty(), name, f)
}

/// Start a kernel thread running `f` on tty `tty`. Returns its id.
pub fn spawn_on(tty: usize, name: &str, f: impl FnOnce() + Send + 'static) -> Result<u32, &'static str> {
    reap();
    spawn_inner(name, false, tty, Box::new(f))
}

fn spawn_inner(name: &str, idle: bool, tty: usize, f: Entry) -> Result<u32, &'static str> {
    let slot = arch::without_interrupts(|| {
        let mut s = SCHED.lock();
        let slot = (0..SLOTS).find(|&i| s.slots_used & (1 << i) == 0)?;
        s.slots_used |= 1 << slot;
        Some(slot)
    })
    .ok_or("too many threads")?;

    // Map the stack (the guard area below it stays unmapped).
    let bottom = slot_bottom(slot);
    for page in 0..STACK_SIZE / PAGE_SIZE {
        let virt = bottom + page * PAGE_SIZE;
        let mapped = frame::alloc().map(|phys| (phys, paging::map(virt, phys, paging::WRITABLE)));
        if !matches!(mapped, Some((_, Ok(())))) {
            if let Some((phys, Err(_))) = mapped {
                frame::free(phys);
            }
            free_stack(slot);
            return Err("out of memory for the thread stack");
        }
    }
    let words = (STACK_SIZE / 4) as usize;
    unsafe { core::slice::from_raw_parts_mut(bottom as *mut u32, words).fill(STACK_FILL) };

    // The initial frame: "return" from an interrupt into thread_start with EAX = closure.
    let arg = Box::into_raw(Box::new(f)) as u32;
    let frame_addr = slot_top(slot) - size_of::<TrapFrame>() as u32;
    let data = KERNEL_DATA as u32;
    unsafe {
        (frame_addr as *mut TrapFrame).write(TrapFrame {
            gs: data,
            fs: data,
            es: data,
            ds: data,
            edi: 0,
            esi: 0,
            ebp: 0,
            _esp: 0,
            ebx: 0,
            edx: 0,
            ecx: 0,
            eax: arg,
            vector: 0,
            error: 0,
            eip: thread_start as *const () as u32,
            cs: KERNEL_CODE as u32,
            eflags: EFLAGS_IF | EFLAGS_RESERVED,
        });
    }

    let name = String::from(name);
    let id = arch::without_interrupts(|| {
        let mut s = SCHED.lock();
        let id = s.next_id;
        s.next_id += 1;
        s.threads.push(Thread {
            id,
            name,
            state: State::Ready,
            esp: frame_addr,
            slot: Some(slot),
            idle,
            ticks: 0,
            runs: 0,
            queue: 0,
            wake_at: None,
            woken: false,
            tty,
            locks: 0,
        });
        id
    });
    Ok(id)
}

/// Unmap and free a stack slot's pages, then release the slot.
fn free_stack(slot: u32) {
    let bottom = slot_bottom(slot);
    for page in 0..STACK_SIZE / PAGE_SIZE {
        if let Some(phys) = paging::unmap(bottom + page * PAGE_SIZE) {
            frame::free(phys);
        }
    }
    arch::without_interrupts(|| SCHED.lock().slots_used &= !(1 << slot));
}

/// Free the stacks of finished threads. Normal context only (called from `spawn`, `ps` and
/// the idle work).
pub fn reap() {
    let dead: Vec<Thread> = arch::without_interrupts(|| {
        let mut s = SCHED.lock();
        let current_id = s.threads[s.current].id;
        let mut dead = Vec::new();
        let mut i = 0;
        while i < s.threads.len() {
            if s.threads[i].state == State::Dead && s.threads[i].id != current_id {
                dead.push(s.threads.remove(i));
            } else {
                i += 1;
            }
        }
        s.current = s.threads.iter().position(|t| t.id == current_id).unwrap_or(0);
        dead
    });
    for t in dead {
        if let Some(slot) = t.slot {
            free_stack(slot);
        }
    }
}

/// Give the CPU to the next ready thread (returns at once if there's none).
pub fn yield_now() {
    if active() {
        unsafe { asm!("int {v}", v = const YIELD_VECTOR) };
    } else {
        core::hint::spin_loop();
    }
}

/// Block the current thread until the next hardware interrupt, letting other threads run.
/// Returns with interrupts enabled. The replacement for `sti; hlt` in waiting loops: check
/// your condition with interrupts disabled, then call this, and nothing can slip in between.
pub fn wait_interrupt() {
    if !active() {
        arch::halt_until_interrupt();
        return;
    }
    arch::disable_interrupts();
    {
        let mut s = SCHED.lock();
        let cur = s.current;
        if s.threads[cur].idle {
            drop(s);
            arch::halt_until_interrupt();
            return;
        }
        s.threads[cur].state = State::WaitIrq;
    }
    unsafe { asm!("int {v}", v = const YIELD_VECTOR) };
    arch::enable_interrupts();
}

/// Block the current thread on `queue` until woken or until tick `wake_at`. Returns true if
/// woken through the queue (or it had a wakeup pending). Returns with interrupts enabled.
fn block(queue: Option<&WaitQueue>, wake_at: Option<u32>) -> bool {
    if !active() {
        // Before the scheduler runs: nothing can call wake_all for us; any interrupt will do.
        arch::halt_until_interrupt();
        return false;
    }
    arch::disable_interrupts();
    if queue.is_some_and(|q| q.pending.swap(false, Ordering::Relaxed)) {
        arch::enable_interrupts();
        return true;
    }
    if let Some(t) = wake_at {
        if tick_reached(pit::ticks(), t) {
            arch::enable_interrupts();
            return false;
        }
    }
    {
        let mut s = SCHED.lock();
        let cur = s.current;
        assert!(!s.threads[cur].idle, "sched: the idle thread can't sleep");
        let t = &mut s.threads[cur];
        t.state = State::Sleep;
        t.queue = queue.map_or(0, WaitQueue::id);
        t.wake_at = wake_at;
        t.woken = false;
    }
    unsafe { asm!("int {v}", v = const YIELD_VECTOR) };
    // Interrupts are still disabled here (the frame we resumed was saved by `int` above).
    let woken = {
        let s = SCHED.lock();
        s.threads[s.current].woken
    };
    arch::enable_interrupts();
    woken
}

/// `now` is at or past `t` (wrap-safe for differences below 2^31 ticks).
fn tick_reached(now: u32, t: u32) -> bool {
    now.wrapping_sub(t) as i32 >= 0
}

/// Sleep until the tick counter reaches `tick`.
pub fn sleep_until(tick: u32) {
    while !tick_reached(pit::ticks(), tick) {
        block(None, Some(tick));
    }
}

/// Sleep for `n` whole ticks (at least `n - 1` tick periods: the current one is partly gone).
pub fn sleep_ticks(n: u32) {
    sleep_until(pit::ticks().wrapping_add(n));
}

/// Threads blocked until some event. The event's producer makes the condition true, then
/// calls `wake_all`; the consumer re-checks its condition after every `wait`. A `wake_all`
/// that finds nobody waiting is remembered, and the next `wait` returns at once, so a
/// consumer can check its condition with interrupts enabled without missing a wakeup that
/// arrives before it blocks (the cost: an occasional spurious return).
pub struct WaitQueue {
    /// Times `wake_all` woke someone.
    wakeups: AtomicU32,
    /// A `wake_all` found no waiter; the next `wait` returns immediately.
    pending: AtomicBool,
}

impl WaitQueue {
    pub const fn new() -> Self {
        Self { wakeups: AtomicU32::new(0), pending: AtomicBool::new(false) }
    }

    fn id(&self) -> usize {
        self as *const Self as usize
    }

    /// Block until `wake_all` or until `timeout` ticks have passed (None: no timeout).
    /// True if woken. Returns with interrupts enabled.
    pub fn wait(&self, timeout: Option<u32>) -> bool {
        block(Some(self), timeout.map(|t| pit::ticks().wrapping_add(t.max(1))))
    }

    /// Make every thread waiting here ready. Callable from threads and IRQ handlers, with
    /// interrupts in any state. The woken threads run at the next scheduling point (right
    /// after an IRQ handler returns; at the next tick or block from a thread).
    pub fn wake_all(&self) {
        arch::without_interrupts(|| {
            // try_lock: only a fault inside the scheduler could hold SCHED here; never hang
            // the fault report over a wakeup (sleepers still have their timeouts).
            let Some(mut s) = SCHED.try_lock() else { return };
            let id = self.id();
            let mut any = false;
            for t in s.threads.iter_mut().filter(|t| t.state == State::Sleep && t.queue == id) {
                t.state = State::Ready;
                t.woken = true;
                any = true;
            }
            if any {
                self.wakeups.fetch_add(1, Ordering::Relaxed);
            } else {
                self.pending.store(true, Ordering::Relaxed);
            }
        });
    }

    pub fn wakeups(&self) -> u32 {
        self.wakeups.load(Ordering::Relaxed)
    }
}

/// End the current thread.
pub fn exit() -> ! {
    arch::disable_interrupts();
    {
        let mut s = SCHED.lock();
        let cur = s.current;
        assert!(s.threads[cur].slot.is_some(), "sched: thread 0 can't exit");
        s.threads[cur].state = State::Dead;
    }
    unsafe { asm!("int {v}", v = const YIELD_VECTOR) };
    unreachable!("sched: a dead thread was resumed");
}

/// Called by `isr_dispatch` at the end of every hardware interrupt and yield, with
/// interrupts disabled. Returns the frame to resume.
pub fn schedule(frame: *mut TrapFrame, event: Event) -> *mut TrapFrame {
    if !active() {
        return frame;
    }
    // The interrupted code can't hold SCHED: it's only locked with interrupts disabled.
    let mut s = SCHED.lock();
    let cur = s.current;
    s.threads[cur].esp = frame as u32;
    s.threads[cur].locks = CURRENT_LOCKS.load(Ordering::Relaxed);
    if event == Event::Tick {
        s.threads[cur].ticks += 1;
    }
    if event != Event::Yield {
        let now = pit::ticks();
        for t in s.threads.iter_mut() {
            match t.state {
                State::WaitIrq => t.state = State::Ready,
                State::Sleep if event == Event::Tick && t.wake_at.is_some_and(|w| tick_reached(now, w)) => {
                    t.state = State::Ready;
                }
                _ => {}
            }
        }
    }
    if s.threads[cur].state == State::Running {
        s.threads[cur].state = State::Ready;
    }

    // Round robin: the next ready thread after the current one (possibly itself), else idle.
    let n = s.threads.len();
    let next = (1..=n)
        .map(|k| (cur + k) % n)
        .find(|&i| s.threads[i].state == State::Ready && !s.threads[i].idle)
        .or_else(|| s.threads.iter().position(|t| t.idle))
        .unwrap_or(cur);
    if next != cur {
        s.threads[next].runs += 1;
    }
    s.threads[next].state = State::Running;
    s.current = next;
    CURRENT_TTY.store(s.threads[next].tty, Ordering::Relaxed);
    CURRENT_LOCKS.store(s.threads[next].locks, Ordering::Relaxed);
    CURRENT_ID.store(s.threads[next].id, Ordering::Relaxed);
    s.threads[next].esp as *mut TrapFrame
}

/// The thread to kill after a fault (`killable`).
pub struct Victim {
    pub id: u32,
    pub name: String,
    pub tty: usize,
}

/// Can the running thread be killed after a fault instead of halting the system? `if_on`:
/// interrupts were enabled where it faulted. Takes the scheduler lock only once that shows
/// nobody holds it. Err: why not.
pub fn killable(if_on: bool) -> Result<Victim, &'static str> {
    if !active() {
        return Err("before the scheduler started");
    }
    if !if_on {
        return Err("interrupts were disabled: in an IRQ handler or holding a spin lock");
    }
    if CURRENT_LOCKS.load(Ordering::Relaxed) != 0 {
        return Err("the thread holds a lock");
    }
    arch::without_interrupts(|| {
        let s = SCHED.lock();
        let t = &s.threads[s.current];
        if t.idle {
            return Err("the idle thread can't be replaced");
        }
        Ok(Victim { id: t.id, name: t.name.clone(), tty: t.tty })
    })
}

/// Mark the running thread dead: the next `schedule` switches away for good and `reap` frees
/// its stack (the boot stack of thread 0 is simply abandoned). Interrupts disabled.
pub fn kill_current() {
    let mut s = SCHED.lock();
    let cur = s.current;
    s.threads[cur].state = State::Dead;
}

/// Kill the running thread from its own context (after a panic) and switch away.
pub fn die() -> ! {
    arch::disable_interrupts();
    kill_current();
    unsafe { asm!("int {v}", v = const YIELD_VECTOR) };
    unreachable!("sched: a dead thread was resumed");
}

pub struct Info {
    pub id: u32,
    pub name: String,
    pub state: State,
    pub cpu_ms: u64,
    pub runs: u32,
    pub tty: usize,
    /// (bytes used at most, size), measured from the fill pattern.
    pub stack: (u32, u32),
}

/// A snapshot of all threads, for `ps`.
pub fn threads() -> Vec<Info> {
    reap();
    arch::without_interrupts(|| {
        let s = SCHED.lock();
        s.threads
            .iter()
            .map(|t| {
                let stack = match t.slot {
                    Some(slot) => (STACK_SIZE - untouched(slot_bottom(slot), STACK_SIZE, STACK_FILL), STACK_SIZE),
                    // The boot stack is in .bss, so it started out zeroed.
                    None => {
                        let size = mm::stack_top() - mm::stack_bottom();
                        (size - untouched(mm::stack_bottom(), size, 0), size)
                    }
                };
                Info {
                    id: t.id,
                    name: t.name.clone(),
                    state: t.state,
                    cpu_ms: t.ticks as u64 * 1000 / pit::TICK_HZ as u64,
                    runs: t.runs,
                    tty: t.tty,
                    stack,
                }
            })
            .collect()
    })
}

/// Bytes from `bottom` up that still hold `fill`.
fn untouched(bottom: u32, size: u32, fill: u32) -> u32 {
    let words = unsafe { core::slice::from_raw_parts(bottom as *const u32, (size / 4) as usize) };
    words.iter().take_while(|&&w| w == fill).count() as u32 * 4
}

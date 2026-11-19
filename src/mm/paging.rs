//! Two-level 32-bit paging with 4 KiB pages (the 486 has no PSE/4 MiB pages, no PAE, no NX).
//!
//! Layout:
//!   0x00000000            unmapped (null pointer guard)
//!   0x00001000..ram_end   identity mapped; kernel .text/.rodata read-only (CR0.WP is set,
//!                         so this applies to ring 0 too); boot stack guard page unmapped
//!   0xD0000000..          kernel heap (see heap.rs)
//!
//! Page tables live in identity-mapped frames, so they're edited through their physical
//! addresses.

use super::{PAGE_SIZE, frame};
use crate::arch;
use core::arch::asm;
use core::sync::atomic::{AtomicU32, Ordering};
use spin::Mutex;

pub const PRESENT: u32 = 1 << 0;
pub const WRITABLE: u32 = 1 << 1;
#[allow(dead_code)]
pub const USER: u32 = 1 << 2;
pub const WRITE_THROUGH: u32 = 1 << 3;
pub const NO_CACHE: u32 = 1 << 4;

const CR0_WP: u32 = 1 << 16;
const CR0_PG: u32 = 1 << 31;

static PAGE_DIR: AtomicU32 = AtomicU32::new(0);
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug)]
pub enum MapError {
    AlreadyMapped,
    OutOfMemory,
}

pub fn page_directory() -> u32 {
    PAGE_DIR.load(Ordering::Relaxed)
}

fn enabled() -> bool {
    let cr0: u32;
    unsafe { asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags)) };
    cr0 & CR0_PG != 0
}

fn invlpg(virt: u32) {
    if enabled() {
        unsafe { asm!("invlpg [{}]", in(reg) virt, options(nostack, preserves_flags)) };
    }
}

/// Pointer to the page-table entry for `virt`, optionally creating the page table.
unsafe fn pte(virt: u32, create: bool) -> Result<Option<*mut u32>, MapError> {
    let pd = page_directory() as *mut u32;
    unsafe {
        let pde = pd.add((virt >> 22) as usize);
        if *pde & PRESENT == 0 {
            if !create {
                return Ok(None);
            }
            let table = frame::alloc_zeroed().ok_or(MapError::OutOfMemory)?;
            // Permissive at the directory level; the PTE decides.
            *pde = table | PRESENT | WRITABLE | USER;
        }
        let table = (*pde & !0xFFF) as *mut u32;
        Ok(Some(table.add(((virt >> 12) & 0x3FF) as usize)))
    }
}

/// Map the 4 KiB page at `virt` to frame `phys` with `flags` (PRESENT is implied).
pub fn map(virt: u32, phys: u32, flags: u32) -> Result<(), MapError> {
    arch::without_interrupts(|| {
        let _g = LOCK.lock();
        unsafe {
            let e = pte(virt, true)?.unwrap();
            if *e & PRESENT != 0 {
                return Err(MapError::AlreadyMapped);
            }
            *e = (phys & !0xFFF) | (flags & 0xFFF) | PRESENT;
        }
        invlpg(virt);
        Ok(())
    })
}

/// Change the flags of an already-mapped page (e.g. make DMA memory uncached).
pub fn set_flags(virt: u32, flags: u32) -> bool {
    arch::without_interrupts(|| {
        let _g = LOCK.lock();
        let ok = unsafe {
            match pte(virt, false) {
                Ok(Some(e)) if *e & PRESENT != 0 => {
                    *e = (*e & !0xFFF) | (flags & 0xFFF) | PRESENT;
                    true
                }
                _ => false,
            }
        };
        invlpg(virt);
        ok
    })
}

/// Unmap the page at `virt`, returning the frame it pointed to (not freed).
#[allow(dead_code)]
pub fn unmap(virt: u32) -> Option<u32> {
    arch::without_interrupts(|| {
        let _g = LOCK.lock();
        unsafe {
            let e = pte(virt, false).ok()??;
            if *e & PRESENT == 0 {
                return None;
            }
            let phys = *e & !0xFFF;
            *e = 0;
            invlpg(virt);
            Some(phys)
        }
    })
}

/// Physical address `virt` maps to, if mapped.
#[allow(dead_code)]
pub fn translate(virt: u32) -> Option<u32> {
    lookup(virt).map(|(phys, _)| phys)
}

/// (physical address, PTE flags) for `virt`, if mapped.
pub fn lookup(virt: u32) -> Option<(u32, u32)> {
    arch::without_interrupts(|| {
        let _g = LOCK.lock();
        unsafe {
            let e = pte(virt, false).ok()??;
            (*e & PRESENT != 0).then(|| ((*e & !0xFFF) | (virt & 0xFFF), *e & 0xFFF))
        }
    })
}

/// Build the kernel address space and turn paging on.
pub fn init(ram_end: u32) {
    let pd = frame::alloc_zeroed().expect("no frame for page directory");
    PAGE_DIR.store(pd, Ordering::Relaxed);

    let ro = super::kernel_start()..super::kernel_ro_end();
    let guard = super::stack_guard();
    for addr in (PAGE_SIZE..ram_end).step_by(PAGE_SIZE as usize) {
        if addr == guard {
            continue;
        }
        let flags = if ro.contains(&addr) { PRESENT } else { PRESENT | WRITABLE };
        map(addr, addr, flags).expect("identity map");
    }

    // The double-fault task switch loads CR3 from its TSS.
    arch::gdt::set_double_fault_cr3(pd);

    unsafe {
        asm!(
            "mov cr3, {pd}",
            "mov {tmp}, cr0",
            "or {tmp}, {bits}",
            "mov cr0, {tmp}",
            "jmp 2f", // flush prefetch queue after enabling paging (486 manual's advice)
            "2:",
            pd = in(reg) pd,
            tmp = out(reg) _,
            bits = const CR0_PG | CR0_WP,
            options(nostack),
        );
    }
}

/// Number of 4 KiB pages currently mapped (walks all tables).
pub fn mapped_pages() -> usize {
    let pd = page_directory() as *const u32;
    let mut n = 0;
    for i in 0..1024 {
        let pde = unsafe { *pd.add(i) };
        if pde & PRESENT != 0 {
            let t = (pde & !0xFFF) as *const u32;
            n += (0..1024).filter(|&j| unsafe { *t.add(j) } & PRESENT != 0).count();
        }
    }
    n
}

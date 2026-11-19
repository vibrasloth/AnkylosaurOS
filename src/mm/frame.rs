//! Physical frame allocator: one bit per 4 KiB frame (1 = free), tracking up to 512 MiB.
//!
//! Frames are identity mapped by `paging`, so a frame's physical address can be used
//! directly as a pointer.

use super::{PAGE_SIZE, align_up};
use crate::arch;
use crate::multiboot::{BootInfo, REGION_AVAILABLE};
use spin::Mutex;

const MAX_MEMORY: u64 = 512 << 20;
const MAX_FRAMES: usize = (MAX_MEMORY / PAGE_SIZE as u64) as usize;
const WORDS: usize = MAX_FRAMES / 32;

struct Frames {
    free_bits: [u32; WORDS], // zero-initialized (in .bss) = everything used
    usable: usize,
    free: usize,
    hint: usize,
    ram_end: u32,
}

static FRAMES: Mutex<Frames> =
    Mutex::new(Frames { free_bits: [0; WORDS], usable: 0, free: 0, hint: 0, ram_end: 0 });

impl Frames {
    fn is_free(&self, i: usize) -> bool {
        self.free_bits[i / 32] & (1 << (i % 32)) != 0
    }

    fn set_free(&mut self, i: usize) {
        if !self.is_free(i) {
            self.free_bits[i / 32] |= 1 << (i % 32);
            self.free += 1;
        }
    }

    fn set_used(&mut self, i: usize) {
        if self.is_free(i) {
            self.free_bits[i / 32] &= !(1 << (i % 32));
            self.free -= 1;
        }
    }

    /// Mark every frame overlapping [start, end) as used.
    fn reserve(&mut self, start: u32, end: u32) {
        let last = (align_up(end, PAGE_SIZE) / PAGE_SIZE) as usize;
        for i in (start / PAGE_SIZE) as usize..last.min(MAX_FRAMES) {
            self.set_used(i);
        }
    }

    fn alloc(&mut self) -> Option<usize> {
        for n in 0..WORDS {
            let w = (self.hint + n) % WORDS;
            let bits = self.free_bits[w];
            if bits != 0 {
                let i = w * 32 + bits.trailing_zeros() as usize;
                self.set_used(i);
                self.hint = w;
                return Some(i);
            }
        }
        None
    }

    #[allow(dead_code)] // used by the pcnet driver (milestone 6)
    fn alloc_contiguous(&mut self, count: usize, align: usize) -> Option<usize> {
        let limit = (self.ram_end / PAGE_SIZE) as usize;
        let mut start = 0;
        while start + count <= limit {
            if (start..start + count).all(|i| self.is_free(i)) {
                (start..start + count).for_each(|i| self.set_used(i));
                return Some(start);
            }
            start += align;
        }
        None
    }
}

pub fn init(boot: &BootInfo) {
    let mut f = FRAMES.lock();
    for r in boot.regions().iter().filter(|r| r.kind == REGION_AVAILABLE) {
        let start = (r.base + PAGE_SIZE as u64 - 1) & !(PAGE_SIZE as u64 - 1);
        let end = (r.base + r.len).min(MAX_MEMORY) & !(PAGE_SIZE as u64 - 1);
        if start >= end {
            continue;
        }
        for i in (start / PAGE_SIZE as u64) as usize..(end / PAGE_SIZE as u64) as usize {
            f.set_free(i);
        }
        f.ram_end = f.ram_end.max(end as u32);
    }
    f.usable = f.free;

    // Never hand out: the first MiB (real-mode IVT, BIOS data, EBDA, ROMs, loader structures),
    // the kernel image incl. .bss, or boot modules.
    f.reserve(0, 0x10_0000);
    f.reserve(super::kernel_start(), super::kernel_end());
    for m in boot.modules() {
        f.reserve(m.start, m.end);
    }
}

/// Allocate one frame; returns its physical address.
pub fn alloc() -> Option<u32> {
    arch::without_interrupts(|| FRAMES.lock().alloc()).map(|i| i as u32 * PAGE_SIZE)
}

/// Allocate one zero-filled frame.
pub fn alloc_zeroed() -> Option<u32> {
    let phys = alloc()?;
    unsafe { core::ptr::write_bytes(phys as *mut u8, 0, PAGE_SIZE as usize) };
    Some(phys)
}

/// Allocate `count` physically contiguous frames, the first aligned to `align` frames.
/// (For DMA buffers: the pcnet rings and packet buffers.)
#[allow(dead_code)]
pub fn alloc_contiguous(count: usize, align: usize) -> Option<u32> {
    arch::without_interrupts(|| FRAMES.lock().alloc_contiguous(count, align.max(1)))
        .map(|i| i as u32 * PAGE_SIZE)
}

#[allow(dead_code)]
pub fn free(phys: u32) {
    arch::without_interrupts(|| FRAMES.lock().set_free((phys / PAGE_SIZE) as usize));
}

/// (usable frames, free frames)
pub fn stats() -> (usize, usize) {
    arch::without_interrupts(|| {
        let f = FRAMES.lock();
        (f.usable, f.free)
    })
}

/// (usable, free) in KiB
pub fn frame_counts_kib() -> (usize, usize) {
    let (u, f) = stats();
    (u * 4, f * 4)
}

/// End of the highest usable RAM region (page aligned).
pub fn ram_end() -> u32 {
    arch::without_interrupts(|| FRAMES.lock().ram_end)
}

//! Kernel heap: a first-fit free-list allocator over a fixed virtual region.
//!
//! Free blocks ("holes") form an address-sorted singly linked list stored inside the free
//! memory itself. Every block size and address is a multiple of 8 (the size of a hole
//! header), so splitting a hole never leaves an unusable sliver, and freed blocks are
//! merged with their neighbours.

use super::{PAGE_SIZE, frame, paging};
use crate::arch;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr;
use spin::Mutex;

pub const HEAP_START: u32 = 0xD000_0000;
pub const HEAP_SIZE: u32 = 4 * 1024 * 1024;

const MIN: usize = size_of::<Hole>(); // 8 on i486

struct Hole {
    size: usize,
    next: *mut Hole,
}

pub struct Heap {
    head: *mut Hole,
    size: usize,
    used: usize,
}

// The raw pointers only ever point into the heap region, guarded by the Mutex.
unsafe impl Send for Heap {}

const fn align_up(x: usize, a: usize) -> usize {
    (x + a - 1) & !(a - 1)
}

fn block_size(layout: &Layout) -> usize {
    align_up(layout.size().max(MIN), MIN)
}

impl Heap {
    const fn empty() -> Self {
        Self { head: ptr::null_mut(), size: 0, used: 0 }
    }

    unsafe fn init(&mut self, start: usize, size: usize) {
        let h = start as *mut Hole;
        unsafe { h.write(Hole { size, next: ptr::null_mut() }) };
        self.head = h;
        self.size = size;
        self.used = 0;
    }

    unsafe fn alloc(&mut self, layout: Layout) -> *mut u8 {
        let size = block_size(&layout);
        let align = layout.align().max(MIN);
        unsafe {
            // `link` is the pointer that refers to the current hole (head or prev.next).
            let mut link: *mut *mut Hole = &mut self.head;
            while !(*link).is_null() {
                let hole = *link;
                let h_start = hole as usize;
                let h_end = h_start + (*hole).size;
                let start = align_up(h_start, align);
                let end = start + size;
                if end <= h_end {
                    // Leftover tail becomes a new hole.
                    let mut rest = (*hole).next;
                    if end < h_end {
                        let tail = end as *mut Hole;
                        tail.write(Hole { size: h_end - end, next: rest });
                        rest = tail;
                    }
                    if start > h_start {
                        // Alignment padding at the front stays as (a smaller) hole.
                        (*hole).size = start - h_start;
                        (*hole).next = rest;
                    } else {
                        *link = rest;
                    }
                    self.used += size;
                    return start as *mut u8;
                }
                link = &raw mut (*hole).next;
            }
        }
        ptr::null_mut()
    }

    unsafe fn dealloc(&mut self, p: *mut u8, layout: Layout) {
        let size = block_size(&layout);
        let addr = p as usize;
        unsafe {
            // Find the holes before and after the freed block.
            let mut prev: *mut Hole = ptr::null_mut();
            let mut next = self.head;
            while !next.is_null() && (next as usize) < addr {
                prev = next;
                next = (*next).next;
            }

            let block = addr as *mut Hole;
            block.write(Hole { size, next });
            if !next.is_null() && addr + size == next as usize {
                (*block).size += (*next).size;
                (*block).next = (*next).next;
            }

            if prev.is_null() {
                self.head = block;
            } else if prev as usize + (*prev).size == addr {
                (*prev).size += (*block).size;
                (*prev).next = (*block).next;
            } else {
                (*prev).next = block;
            }
        }
        self.used -= size;
    }

    /// (number of holes, largest hole)
    fn holes(&self) -> (usize, usize) {
        let (mut n, mut largest) = (0, 0);
        let mut h = self.head;
        while !h.is_null() {
            unsafe {
                n += 1;
                largest = largest.max((*h).size);
                h = (*h).next;
            }
        }
        (n, largest)
    }
}

pub struct LockedHeap(Mutex<Heap>);

unsafe impl GlobalAlloc for LockedHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        arch::without_interrupts(|| unsafe { self.0.lock().alloc(layout) })
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        arch::without_interrupts(|| unsafe { self.0.lock().dealloc(p, layout) })
    }
}

#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap(Mutex::new(Heap::empty()));

/// Back the heap region with fresh frames and hand it to the allocator.
pub fn init() {
    for off in (0..HEAP_SIZE).step_by(PAGE_SIZE as usize) {
        let f = frame::alloc().expect("out of memory while mapping heap");
        paging::map(HEAP_START + off, f, paging::WRITABLE).expect("map heap");
    }
    unsafe { ALLOCATOR.0.lock().init(HEAP_START as usize, HEAP_SIZE as usize) };
}

pub struct HeapStats {
    pub size: usize,
    pub used: usize,
    pub holes: usize,
    pub largest_hole: usize,
}

pub fn stats() -> HeapStats {
    arch::without_interrupts(|| {
        let h = ALLOCATOR.0.lock();
        let (holes, largest_hole) = h.holes();
        HeapStats { size: h.size, used: h.used, holes, largest_hole }
    })
}

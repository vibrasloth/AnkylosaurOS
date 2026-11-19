//! Multiboot v1 boot information, copied out of loader memory into a static `BootInfo`.

use spin::Once;

pub const BOOTLOADER_MAGIC: u32 = 0x2BAD_B002;

const FLAG_MEM: u32 = 1 << 0;
const FLAG_CMDLINE: u32 = 1 << 2;
const FLAG_MODS: u32 = 1 << 3;
const FLAG_MMAP: u32 = 1 << 6;
const FLAG_LOADER_NAME: u32 = 1 << 9;

pub const REGION_AVAILABLE: u32 = 1;

#[derive(Clone, Copy, Default)]
pub struct MemRegion {
    pub base: u64,
    pub len: u64,
    pub kind: u32,
}

impl MemRegion {
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            1 => "available",
            2 => "reserved",
            3 => "ACPI reclaimable",
            4 => "ACPI NVS",
            5 => "bad RAM",
            _ => "unknown",
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct Module {
    pub start: u32,
    pub end: u32,
}

const MAX_REGIONS: usize = 32;
const MAX_MODULES: usize = 4;

pub struct BootInfo {
    pub from_multiboot: bool,
    pub mem_lower_kib: u32,
    pub mem_upper_kib: u32,
    regions: [MemRegion; MAX_REGIONS],
    region_count: usize,
    modules: [Module; MAX_MODULES],
    module_count: usize,
    cmdline: [u8; 128],
    cmdline_len: usize,
    loader: [u8; 64],
    loader_len: usize,
}

impl BootInfo {
    pub fn regions(&self) -> &[MemRegion] {
        &self.regions[..self.region_count]
    }
    pub fn modules(&self) -> &[Module] {
        &self.modules[..self.module_count]
    }
    pub fn cmdline(&self) -> &str {
        core::str::from_utf8(&self.cmdline[..self.cmdline_len]).unwrap_or("?")
    }
    pub fn loader(&self) -> &str {
        core::str::from_utf8(&self.loader[..self.loader_len]).unwrap_or("?")
    }
}

static BOOT_INFO: Once<BootInfo> = Once::new();

/// Parse the loader's structures (call once, early, before memory gets reused).
pub fn init(magic: u32, mbi: u32) -> &'static BootInfo {
    BOOT_INFO.call_once(|| unsafe { parse(magic, mbi) })
}

pub fn get() -> &'static BootInfo {
    BOOT_INFO.get().expect("multiboot::init not called")
}

unsafe fn rd32(addr: u32) -> u32 {
    unsafe { (addr as *const u32).read_unaligned() }
}

unsafe fn rd64(addr: u32) -> u64 {
    unsafe { (addr as *const u64).read_unaligned() }
}

/// Copy a NUL-terminated string into `buf`, returning its length.
unsafe fn copy_cstr(addr: u32, buf: &mut [u8]) -> usize {
    let mut n = 0;
    while n < buf.len() {
        let b = unsafe { *((addr + n as u32) as *const u8) };
        if b == 0 {
            break;
        }
        buf[n] = b;
        n += 1;
    }
    n
}

unsafe fn parse(magic: u32, mbi: u32) -> BootInfo {
    let mut info = BootInfo {
        from_multiboot: false,
        mem_lower_kib: 0,
        mem_upper_kib: 0,
        regions: [MemRegion::default(); MAX_REGIONS],
        region_count: 0,
        modules: [Module::default(); MAX_MODULES],
        module_count: 0,
        cmdline: [0; 128],
        cmdline_len: 0,
        loader: [0; 64],
        loader_len: 0,
    };
    if magic != BOOTLOADER_MAGIC || mbi == 0 {
        return info;
    }
    info.from_multiboot = true;

    unsafe {
        let flags = rd32(mbi);
        if flags & FLAG_MEM != 0 {
            info.mem_lower_kib = rd32(mbi + 4);
            info.mem_upper_kib = rd32(mbi + 8);
        }
        if flags & FLAG_CMDLINE != 0 {
            info.cmdline_len = copy_cstr(rd32(mbi + 16), &mut info.cmdline);
        }
        if flags & FLAG_MODS != 0 {
            let (count, addr) = (rd32(mbi + 20), rd32(mbi + 24));
            for i in 0..(count as usize).min(MAX_MODULES) {
                let m = addr + 16 * i as u32;
                info.modules[i] = Module { start: rd32(m), end: rd32(m + 4) };
                info.module_count += 1;
            }
        }
        if flags & FLAG_MMAP != 0 {
            let (len, addr) = (rd32(mbi + 44), rd32(mbi + 48));
            let mut p = addr;
            while p < addr + len && info.region_count < MAX_REGIONS {
                let size = rd32(p); // size of this entry, excluding the size field itself
                info.regions[info.region_count] =
                    MemRegion { base: rd64(p + 4), len: rd64(p + 12), kind: rd32(p + 20) };
                info.region_count += 1;
                p += size + 4;
            }
        } else if flags & FLAG_MEM != 0 {
            // No memory map: synthesize one from the basic lower/upper sizes.
            info.regions[0] = MemRegion { base: 0, len: info.mem_lower_kib as u64 * 1024, kind: 1 };
            info.regions[1] =
                MemRegion { base: 0x10_0000, len: info.mem_upper_kib as u64 * 1024, kind: 1 };
            info.region_count = 2;
        }
        if flags & FLAG_LOADER_NAME != 0 {
            info.loader_len = copy_cstr(rd32(mbi + 64), &mut info.loader);
        }
    }
    info
}

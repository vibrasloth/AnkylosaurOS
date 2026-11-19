//! PCI configuration space (mechanism #1, ports 0xCF8/0xCFC) and bus enumeration.
//! The SC520's host bridge supports mechanism #1; comBIOS assigns BARs and IRQ lines.

use crate::arch::{self, port};
use alloc::vec::Vec;
use spin::Once;

const CONFIG_ADDRESS: u16 = 0xCF8;
const CONFIG_DATA: u16 = 0xCFC;

pub const CMD_IO: u16 = 1 << 0;
#[allow(dead_code)]
pub const CMD_MEMORY: u16 = 1 << 1;
pub const CMD_BUS_MASTER: u16 = 1 << 2;

#[derive(Clone, Copy, Debug)]
pub struct Address {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
}

impl Address {
    fn config_addr(&self, offset: u8) -> u32 {
        0x8000_0000
            | (self.bus as u32) << 16
            | (self.dev as u32) << 11
            | (self.func as u32) << 8
            | (offset as u32 & 0xFC)
    }

    pub fn read32(&self, offset: u8) -> u32 {
        arch::without_interrupts(|| unsafe {
            port::outl(CONFIG_ADDRESS, self.config_addr(offset));
            port::inl(CONFIG_DATA)
        })
    }

    pub fn write32(&self, offset: u8, value: u32) {
        arch::without_interrupts(|| unsafe {
            port::outl(CONFIG_ADDRESS, self.config_addr(offset));
            port::outl(CONFIG_DATA, value);
        })
    }

    pub fn read16(&self, offset: u8) -> u16 {
        (self.read32(offset) >> ((offset & 2) * 8)) as u16
    }

    pub fn read8(&self, offset: u8) -> u8 {
        (self.read32(offset) >> ((offset & 3) * 8)) as u8
    }

    /// Set bits in the command register (the status half is written as 0, i.e. untouched:
    /// its bits are write-1-to-clear).
    pub fn enable(&self, bits: u16) {
        let cmd = self.read16(0x04) | bits;
        self.write32(0x04, cmd as u32);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Device {
    pub addr: Address,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub revision: u8,
    pub header_type: u8,
    pub bars: [u32; 6],
    pub irq_line: u8,
    pub irq_pin: u8,
}

impl Device {
    /// I/O port base of BAR `n`, if it's an I/O BAR.
    pub fn io_bar(&self, n: usize) -> Option<u16> {
        let b = self.bars[n];
        (b & 1 == 1 && b & !3 != 0).then(|| (b & !3) as u16)
    }

    pub fn class_name(&self) -> &'static str {
        match (self.class, self.subclass) {
            (0x01, 0x01) => "IDE controller",
            (0x01, _) => "storage controller",
            (0x02, 0x00) => "Ethernet controller",
            (0x02, _) => "network controller",
            (0x03, _) => "display controller",
            (0x06, 0x00) => "host bridge",
            (0x06, 0x01) => "ISA bridge",
            (0x06, 0x04) => "PCI-PCI bridge",
            (0x06, _) => "bridge",
            (0x07, _) => "communication controller",
            (0x0C, 0x03) => "USB controller",
            _ => "device",
        }
    }

    pub fn known_name(&self) -> Option<&'static str> {
        match (self.vendor, self.device) {
            (0x1022, 0x3000) => Some("AMD Elan SC520 host bridge"),
            (0x1022, 0x2000) => Some("AMD PCnet (Am79C97x)"),
            (0x8086, 0x1237) => Some("Intel 440FX host bridge (QEMU)"),
            (0x8086, 0x7000) => Some("Intel PIIX3 ISA bridge (QEMU)"),
            (0x8086, 0x7010) => Some("Intel PIIX3 IDE (QEMU)"),
            (0x8086, 0x7113) => Some("Intel PIIX4 ACPI (QEMU)"),
            (0x1234, 0x1111) => Some("QEMU VGA"),
            _ => None,
        }
    }
}

static DEVICES: Once<Vec<Device>> = Once::new();

fn probe(addr: Address) -> Option<Device> {
    let id = addr.read32(0x00);
    let vendor = id as u16;
    if vendor == 0xFFFF {
        return None;
    }
    let class = addr.read32(0x08);
    let header_type = addr.read8(0x0E);
    let mut bars = [0u32; 6];
    if header_type & 0x7F == 0 {
        for (i, bar) in bars.iter_mut().enumerate() {
            *bar = addr.read32(0x10 + 4 * i as u8);
        }
    }
    let irq = addr.read32(0x3C);
    Some(Device {
        addr,
        vendor,
        device: (id >> 16) as u16,
        class: (class >> 24) as u8,
        subclass: (class >> 16) as u8,
        prog_if: (class >> 8) as u8,
        revision: class as u8,
        header_type,
        bars,
        irq_line: irq as u8,
        irq_pin: (irq >> 8) as u8,
    })
}

fn scan_bus(bus: u8, out: &mut Vec<Device>) {
    for dev in 0..32 {
        let Some(d0) = probe(Address { bus, dev, func: 0 }) else { continue };
        let funcs = if d0.header_type & 0x80 != 0 { 8 } else { 1 };
        for func in 0..funcs {
            let Some(d) = (if func == 0 { Some(d0) } else { probe(Address { bus, dev, func }) }) else {
                continue;
            };
            out.push(d);
            if d.class == 0x06 && d.subclass == 0x04 {
                let secondary = d.addr.read8(0x19);
                if secondary > bus {
                    scan_bus(secondary, out);
                }
            }
        }
    }
}

/// Enumerate all PCI devices (once).
pub fn init() -> &'static [Device] {
    DEVICES.call_once(|| {
        let mut v = Vec::new();
        scan_bus(0, &mut v);
        v
    })
}

pub fn devices() -> &'static [Device] {
    DEVICES.get().map_or(&[], |v| v.as_slice())
}

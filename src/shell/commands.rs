//! Shell command table and implementations.

use super::{Args, COMMANDS_HELP_WIDTH, Command, Group, parse_ip, parse_num};
use crate::arch::{self, pit, port};
use crate::drivers::{ata, nic as netdev, pci, sc520};
use crate::mm::{self, frame, heap, paging};
use crate::sync::Exclusive;
use crate::{multiboot, print, println};
use alloc::{boxed::Box, format, string::String, vec::Vec};
use core::arch::asm;

macro_rules! cmd {
    ($name:literal, $usage:literal, $group:ident, $help:literal, $run:expr) => {
        Command { name: $name, usage: $usage, help: $help, group: Group::$group, run: $run }
    };
}

/// `install` and `stress mem` each borrow nearly all free frames: one at a time.
static BIG_MEMORY: Exclusive = Exclusive::new();
/// `thread bench|wake` use static state.
static THREAD_TEST: Exclusive = Exclusive::new();

/// Claim `e` or say why not.
fn claim<'a>(e: &'a Exclusive, what: &str) -> Option<crate::sync::ExclusiveGuard<'a>> {
    let g = e.try_claim();
    if g.is_none() {
        println!("{}: already running in another session", what);
    }
    g
}

pub static COMMANDS: &[Command] = &[
    cmd!("help", "", System, "this text", |_| help()),
    cmd!("version", "", System, "kernel version and build", |_| version()),
    cmd!("uptime", "", System, "time since boot", |_| uptime()),
    cmd!("ticks", "", System, "raw timer tick count", |_| println!("{}", pit::ticks())),
    cmd!("echo", "<text...>", System, "print the arguments", echo),
    cmd!("clear", "", System, "clear the screen", |_| print!("\x1b[2J\x1b[H")),
    cmd!("boot", "", System, "boot loader info", |_| boot()),
    cmd!("reboot", "", System, "reset the board", |_| {
        println!("rebooting...");
        crate::console::flush(500);
        arch::reboot()
    }),
    cmd!("ps", "", System, "threads: state, CPU time, switches, stack use", |_| ps()),
    cmd!("thread", "spin <secs> [n] | bench [n] | wake [n] | sleep <ms> | overflow | fault", System, "scheduler tests (thread alone: usage)", thread),
    cmd!("mem", "", Memory, "memory map, frames, paging, heap", |_| mem()),
    cmd!("heaptest", "", Memory, "exercise the heap allocator", |_| heaptest()),
    cmd!("sc520", "", Hardware, "chip info, reset cause, interrupt routing", |_| sc520_info()),
    cmd!("led", "[on|off|heartbeat]", Hardware, "error LED", led),
    cmd!("gpio", "[pin [in|out|high|low]]", Hardware, "show pins / drive a free pin", gpio),
    cmd!("wdt", "[on [secs]|off|hang]", Hardware, "watchdog (hang = stop feeding it)", wdt),
    cmd!("clocks", "", Hardware, "measure the PIT clock against GP timer 2", |_| clocks()),
    cmd!("pci", "", Network, "list PCI devices", |_| pci_list()),
    cmd!("nic", "[ethN]", Network, "network interfaces: chip, MAC, IRQ, counters", nic),
    cmd!("ifconfig", "", Network, "IP configuration of the stack's interface", |_| ifconfig()),
    cmd!("ip", "dhcp | <addr/len> [gw]", Network, "configure the interface address", ip),
    cmd!("netstat", "", Network, "TCP socket states", |_| {
        for l in crate::net::netstat() {
            println!("{}", l);
        }
    }),
    cmd!("logout", "", Network, "end this telnet session", |_| {
        if !crate::net::telnet::request_logout() {
            println!("this is the serial console (logout is for telnet sessions)");
        }
    }),
    cmd!("who", "", Network, "shells: COM1 and telnet sessions", |_| who()),
    cmd!("ping", "<ip> [count]", Network, "ICMP echo (Ctrl-C stops)", ping),
    cmd!("arping", "<ethN> <ip> [src-ip]", Network, "send an ARP request, wait for the reply", arping),
    cmd!("disk", "", Storage, "ATA/CF drives: model, serial, size", |_| disk()),
    cmd!("part", "", Storage, "MBR partition table of hda", |_| part()),
    cmd!("ls", "[path]", Storage, "list a directory on the mounted FAT file system", ls),
    cmd!("cat", "<path>", Storage, "print a text file", cat),
    cmd!("crc32", "<path>", Storage, "size and CRC-32 of a file (compare with zlib.crc32)", crc32),
    cmd!("sector", "<lba> [count]", Storage, "hexdump raw sectors of hda", sector),
    cmd!("install", "[url] [-y]", Storage, "download a disk image and write it to the CF card", install),
    cmd!("config", "", System, "settings from the kernel cmdline and ANKYLO.CFG", |_| config()),
    cmd!("peek", "<addr> [len]", Debug, "hexdump memory (mapped pages only)", peek),
    cmd!("poke", "<addr> <value> [1|2|4]", Debug, "write memory (writable pages only)", poke),
    cmd!("in", "<port> [1|2|4]", Debug, "read an I/O port", port_in),
    cmd!("out", "<port> <value> [1|2|4]", Debug, "write an I/O port", port_out),
    cmd!("crash", "<kind>", Debug, "fault on purpose: int3 ud gp div0 null wp overflow panic locked cli triple", crash),
    cmd!("stress", "cpu <secs> | net <url> [n] | mem [passes] [down]", Debug, "load / RAM tests (stress alone: usage)", stress),
];

// ---- system ------------------------------------------------------------------------------

fn help() {
    for group in Group::ALL {
        println!("{}:", group.title());
        for c in COMMANDS.iter().filter(|c| c.group == group) {
            let left = format!("{} {}", c.name, c.usage);
            println!("  {:<w$} {}", left, c.help, w = COMMANDS_HELP_WIDTH);
        }
    }
}

fn version() {
    println!(
        "AnkylosaurOS {} ({} build), PIT clock {} Hz",
        env!("CARGO_PKG_VERSION"),
        if sc520::PRESENT { "board" } else { "qemu" },
        pit::PIT_HZ
    );
}

fn uptime() {
    let ms = pit::uptime_ms();
    let s = ms / 1000;
    println!("up {}d {:02}:{:02}:{:02}.{:03}", s / 86400, s / 3600 % 24, s / 60 % 60, s % 60, ms % 1000);
}

fn echo(args: &mut Args) {
    let words: Vec<&str> = args.collect();
    println!("{}", words.join(" "));
}

fn boot() {
    let b = multiboot::get();
    if !b.from_multiboot {
        println!("not booted via multiboot");
        return;
    }
    println!("loader:  {}", b.loader());
    println!("cmdline: {}", b.cmdline());
    println!("lower/upper memory: {} / {} KiB", b.mem_lower_kib, b.mem_upper_kib);
    println!("modules: {}", b.modules().len());
}

// ---- memory ------------------------------------------------------------------------------

fn kib(bytes: u64) -> u64 {
    bytes / 1024
}

fn mem() {
    let boot = multiboot::get();
    println!("memory map:");
    for r in boot.regions() {
        println!("  {:#010x}-{:#010x} {:>7} KiB  {}", r.base, r.base + r.len - 1, kib(r.len), r.kind_name());
    }
    let (usable, free) = frame::stats();
    let page = mm::PAGE_SIZE as u64;
    println!(
        "frames: {} free / {} usable ({} / {} KiB), ram end {:#010x}",
        free,
        usable,
        kib(free as u64 * page),
        kib(usable as u64 * page),
        frame::ram_end()
    );
    println!(
        "kernel: {:#010x}-{:#010x} ({} KiB, ro below {:#010x}), stack guard {:#010x}",
        mm::kernel_start(),
        mm::kernel_end(),
        kib((mm::kernel_end() - mm::kernel_start()) as u64),
        mm::kernel_ro_end(),
        mm::stack_guard()
    );
    let mapped = paging::mapped_pages();
    println!(
        "paging: page dir {:#010x}, {} pages mapped ({} KiB)",
        paging::page_directory(),
        mapped,
        kib(mapped as u64 * page)
    );
    let h = heap::stats();
    println!(
        "heap: {:#010x}, {} KiB, {} bytes used, {} free block(s), largest {} KiB",
        heap::HEAP_START,
        kib(h.size as u64),
        h.used,
        h.holes,
        kib(h.largest_hole as u64)
    );
}

fn heaptest() {
    let before = heap::stats();
    {
        // Growing vector (repeated realloc).
        let mut v: Vec<u32> = Vec::new();
        for i in 0..10_000 {
            v.push(i);
        }
        let sum: u32 = v.iter().sum();
        println!("vec: {} items, sum {} (expect 49995000)", v.len(), sum);

        // Many small boxes freed in an interleaved order to exercise hole merging.
        let mut boxes: Vec<Option<Box<[u8; 48]>>> = (0..500).map(|i| Some(Box::new([i as u8; 48]))).collect();
        for i in (0..boxes.len()).step_by(2) {
            boxes[i] = None;
        }
        println!("boxes: 250 of 500 freed -> {} free blocks", heap::stats().holes);
        drop(boxes);

        // Strings and formatting.
        let s: String = (0..20).map(|i| format!("{:x}", i)).collect();
        println!("string: {}", s);

        // Over-aligned allocation.
        #[repr(align(256))]
        struct Aligned([u8; 300]);
        let a = core::hint::black_box(Box::new(Aligned([7; 300])));
        assert_eq!(a.0[299], 7);
        let addr = &*a as *const Aligned as usize;
        println!("aligned(256) box at {:#x} -> {}", addr, if addr % 256 == 0 { "ok" } else { "MISALIGNED" });
    }
    let after = heap::stats();
    println!(
        "heap used: {} -> {} bytes, free blocks {} -> {} ({})",
        before.used,
        after.used,
        before.holes,
        after.holes,
        if after.used == before.used && after.holes == before.holes { "all freed, fully merged" } else { "LEAK?" }
    );
}

// ---- SC520 hardware ----------------------------------------------------------------------

fn not_present() {
    println!("no SC520 in this build (qemu feature)");
}

fn sc520_info() {
    let Some(i) = sc520::info() else { return not_present() };
    println!("product id {:#04x} (0x00 = Elan SC520), stepping {}.{}", i.product, i.stepping.0, i.stepping.1);
    match i.cpu_mhz {
        Some(m) => println!("cpu clock {} MHz, cache {}", m, if i.write_through { "write-through" } else { "write-back" }),
        None => println!("cpu clock: unknown CPUCTL setting"),
    }
    print!("reset status at boot {:#04x}:", i.reset_status);
    for c in sc520::reset_causes(i.reset_status) {
        print!(" [{}]", c);
    }
    println!();
    println!("interrupt router: PIT0MAP={:#04x} UART1MAP={:#04x} (raw)", i.pit0_map, i.uart1_map);
    println!("mmcr @ {:#010x}", sc520::MMCR_BASE);
}

fn led(args: &mut Args) {
    if !sc520::PRESENT {
        return not_present();
    }
    match args.next() {
        Some("on") => {
            sc520::set_heartbeat(false);
            sc520::led(true);
        }
        Some("off") => sc520::set_heartbeat(false),
        Some("heartbeat") => sc520::set_heartbeat(true),
        None => println!(
            "led {}{}",
            if sc520::led_is_on() { "on" } else { "off" },
            if sc520::heartbeat_enabled() { " (heartbeat)" } else { "" }
        ),
        _ => println!("usage: led on|off|heartbeat"),
    }
}

fn gpio(args: &mut Args) {
    if !sc520::PRESENT {
        return not_present();
    }
    let Some(pin) = args.next() else {
        println!("pin  mode  dir  level  note");
        for n in 0..32u8 {
            let p = sc520::pin(n).unwrap();
            let note = if n == sc520::LED_PIN {
                "error LED"
            } else if sc520::SAFE_PINS & (1 << n) != 0 {
                "free"
            } else {
                ""
            };
            println!(
                "{:>3}  {:<4}  {:<3}  {:<5}  {}",
                n,
                if p.interface_fn { "fn" } else { "pio" },
                if p.output { "out" } else { "in" },
                if p.high { "high" } else { "low" },
                note
            );
        }
        return;
    };
    let Some(n) = parse_num(pin).filter(|&n| n < 32).map(|n| n as u8) else {
        return println!("bad pin number: {}", pin);
    };
    let result = match args.next() {
        None => {
            let p = sc520::pin(n).unwrap();
            return println!("pio{}: {} {}", n, if p.output { "out" } else { "in" }, if p.high { "high" } else { "low" });
        }
        Some("in") => sc520::set_direction(n, false),
        Some("out") => sc520::set_direction(n, true),
        Some("high") => sc520::set_level(n, true),
        Some("low") => sc520::set_level(n, false),
        Some(a) => return println!("unknown action {} (in|out|high|low)", a),
    };
    match result {
        Ok(()) => {}
        Err(sc520::GpioError::NotSafe) => println!("pio{} is not a free pin on the net4501 (free: 5-8, 11, 12, 21, 22)", n),
        Err(sc520::GpioError::NotPresent) => not_present(),
    }
}

fn wdt(args: &mut Args) {
    if !sc520::PRESENT {
        return not_present();
    }
    match args.next() {
        None => {
            let (secs, ctl, count) = sc520::watchdog_status().unwrap();
            match secs {
                Some(s) => println!("watchdog enabled, {} s timeout (ctl {:#06x}, count {:#010x})", s, ctl, count),
                None => println!("watchdog disabled (ctl {:#06x})", ctl),
            }
        }
        Some("on") => {
            let secs = args.next().and_then(parse_num).unwrap_or(16);
            let t = sc520::watchdog_enable(secs).unwrap();
            println!("watchdog on: board resets if the kernel stops idling for {} s", t);
        }
        Some("off") => {
            sc520::watchdog_disable();
            println!("watchdog off");
        }
        Some("hang") => {
            match sc520::watchdog_status().unwrap().0 {
                Some(s) => println!("hanging with interrupts off; expect a watchdog reset within {} s", s),
                None => println!("watchdog is off, so this hangs forever (use 'wdt on' first)"),
            }
            arch::halt_forever();
        }
        Some(a) => println!("usage: wdt [on [secs]|off|hang], not {}", a),
    }
}

fn clocks() {
    if !sc520::PRESENT {
        return not_present();
    }
    println!("measuring for 2 s against GP timer 2 ({} Hz)...", sc520::GP_TIMER_HZ);
    let Some(hz) = sc520::measure_pit_hz(2 * pit::TICK_HZ) else {
        return println!("GP timer 2 isn't counting as expected (raw count {:#06x})", sc520::gp_count());
    };
    println!("PIT input clock: {} Hz measured", hz);
    println!("  expected (Elan PLL) 1189161 Hz, PC standard 1193182 Hz, kernel uses {} Hz", pit::PIT_HZ);
}

// ---- network -----------------------------------------------------------------------------

fn pci_list() {
    println!("bus:dev.fn  vendor:device  class         irq  description");
    for d in pci::devices() {
        let irq = if d.irq_pin != 0 { format!("{}", d.irq_line) } else { String::from("-") };
        println!(
            " {:02x}:{:02x}.{}   {:04x}:{:04x}      {:02x}.{:02x}.{:02x} r{:02x} {:>4}  {}",
            d.addr.bus,
            d.addr.dev,
            d.addr.func,
            d.vendor,
            d.device,
            d.class,
            d.subclass,
            d.prog_if,
            d.revision,
            irq,
            d.known_name().unwrap_or(d.class_name())
        );
        for (i, &bar) in d.bars.iter().enumerate().filter(|(_, b)| **b != 0) {
            if bar & 1 == 1 {
                println!("             BAR{}: I/O {:#06x}", i, bar & !3);
            } else {
                println!("             BAR{}: mem {:#010x}{}", i, bar & !0xF, if bar & 8 != 0 { " prefetchable" } else { "" });
            }
        }
    }
}

fn nic(args: &mut Args) {
    let want = args.next();
    let mut nics = netdev::NICS.lock();
    if nics.is_empty() {
        return println!("no network interfaces");
    }
    for (i, n) in nics.iter_mut().enumerate().filter(|(_, n)| want.is_none_or(|w| w == n.name)) {
        let s = n.stats(i);
        println!(
            "{}: {}, pci {:02x}:{:02x}.{}, io {:#06x}, irq {}",
            n.name,
            n.chip,
            n.pci.bus,
            n.pci.dev,
            n.pci.func,
            n.io,
            n.irq
        );
        let state = n.describe();
        println!("  mac {}  {}  interrupts {}", netdev::format_mac(&n.mac), state, s.interrupts);
        println!("  rx {} packets / {} bytes, {} errors, {} missed", s.rx_packets, s.rx_bytes, s.rx_errors, s.rx_missed);
        println!("  tx {} packets / {} bytes, {} errors, {} ring full", s.tx_packets, s.tx_bytes, s.tx_errors, s.tx_ring_full);
    }
}

fn ifconfig() {
    let shown = crate::net::with(|n| {
        print!("{}: mac {}  mode {}", n.nic_name, n.mac(), if n.mode == crate::net::Mode::Dhcp { "dhcp" } else { "static" });
        println!();
        match n.address() {
            Some(a) => println!("  inet {}  netmask {}", a, a.netmask()),
            None => println!("  inet (none yet{})", if n.mode == crate::net::Mode::Dhcp { ", waiting for DHCP" } else { "" }),
        }
        if let Some(gw) = n.gateway {
            println!("  gateway {}", gw);
        }
        if !n.dns.is_empty() {
            print!("  dns");
            for d in &n.dns {
                print!(" {}", d);
            }
            println!();
        }
    });
    if shown.is_none() {
        println!("network stack is down");
    }
}

fn ip(args: &mut Args) {
    match args.next() {
        Some("dhcp") => {
            crate::net::with(|n| n.use_dhcp());
            println!("requesting DHCP lease...");
        }
        Some(a) => {
            let Some(addr) = crate::net::parse_cidr(a) else { return println!("expected a.b.c.d/len, got {}", a) };
            let gw = args.next().and_then(|g| g.parse().ok());
            crate::net::with(|n| n.use_static(addr, gw));
        }
        None => println!("usage: ip dhcp | ip <addr/len> [gw]"),
    }
}

fn ping(args: &mut Args) {
    let Some(target) = args.next().and_then(|a| a.parse().ok()) else { return println!("usage: ping <ip> [count]") };
    let count = args.next().and_then(parse_num).unwrap_or(4).max(1);
    crate::net::ping(target, count);
}

fn arping(args: &mut Args) {
    let (Some(ifname), Some(target)) = (args.next(), args.next().and_then(parse_ip)) else {
        return println!("usage: arping <ethN> <ip> [src-ip]");
    };
    let src = args.next().and_then(parse_ip).unwrap_or([0; 4]);
    let mut nics = netdev::NICS.lock();
    let Some(nic) = nics.iter_mut().find(|n| n.name == ifname) else {
        return println!("no interface {}", ifname);
    };

    // Ethernet broadcast + ARP request "who has <target>? tell <src>".
    let mut f = [0u8; 42];
    f[0..6].copy_from_slice(&[0xFF; 6]);
    f[6..12].copy_from_slice(&nic.mac);
    f[12..14].copy_from_slice(&[0x08, 0x06]); // ethertype ARP
    f[14..22].copy_from_slice(&[0, 1, 0x08, 0x00, 6, 4, 0, 1]); // Ethernet/IPv4, request
    f[22..28].copy_from_slice(&nic.mac);
    f[28..32].copy_from_slice(&src);
    f[38..42].copy_from_slice(&target);

    println!(
        "ARP who-has {}.{}.{}.{} tell {}.{}.{}.{} on {}",
        target[0], target[1], target[2], target[3], src[0], src[1], src[2], src[3], nic.name
    );
    let start = pit::ticks();
    if !nic.transmit(&f) {
        return println!("transmit failed (ring full?)");
    }
    while pit::ticks().wrapping_sub(start) < pit::TICK_HZ {
        // Reply: ethertype ARP, opcode 2, sender IP == target.
        let reply = nic.receive(|p| {
            (p.len() >= 42 && p[12..14] == [0x08, 0x06] && p[20..22] == [0, 2] && p[28..32] == target).then(|| {
                let mut mac = [0u8; 6];
                mac.copy_from_slice(&p[22..28]);
                mac
            })
        });
        match reply {
            Some(Some(mac)) => {
                let ms = pit::ticks().wrapping_sub(start) * 1000 / pit::TICK_HZ;
                return println!("reply: {}.{}.{}.{} is-at {}  ({} ms)", target[0], target[1], target[2], target[3], netdev::format_mac(&mac), ms);
            }
            Some(None) => {}                          // some other frame; keep waiting
            None => arch::enable_interrupts_and_halt(), // nothing yet: sleep until an IRQ/tick
        }
    }
    println!("no reply within 1 s");
}

// ---- storage -----------------------------------------------------------------------------

fn disk() {
    let drives = ata::DRIVES.lock();
    if drives.is_empty() {
        return println!("no ATA/CF drives");
    }
    for d in drives.iter() {
        println!("{}: {}", d.name, d.model);
        println!(
            "  {} sectors ({} MiB), {}{}",
            d.sectors,
            d.size_mib(),
            if d.compact_flash { "CompactFlash, " } else { "" },
            if d.lba48 { "LBA48 capable (using LBA28)" } else { "LBA28" }
        );
        println!("  serial {}, firmware {}", d.serial, d.firmware);
    }
    drop(drives);
    if let Some(m) = crate::fs::FS.lock().as_ref() {
        println!(
            "mounted: {}{} {:?} '{}' at sector {} ({} clusters of {} bytes)",
            ata::DRIVES.lock()[m.drive].name,
            m.partition.map_or(String::new(), |p| format!("{}", p)),
            m.fat.kind,
            m.fat.label,
            m.fat.start_lba,
            m.fat.clusters,
            m.fat.cluster_size
        );
    }
}

fn part() {
    match crate::fs::partitions(0) {
        Err(e) => println!("hda: {}", e),
        Ok(None) => println!("hda: no MBR partition table"),
        Ok(Some(parts)) => {
            println!("part boot  type          start      sectors      size");
            for p in parts {
                println!(
                    "hda{}  {}    {:#04x} {:<8} {:>9} {:>12} {:>6} MiB",
                    p.index,
                    if p.bootable { "*" } else { " " },
                    p.kind,
                    p.kind_name(),
                    p.start,
                    p.sectors,
                    p.sectors / 2048
                );
            }
        }
    }
}

/// The rest of the arguments as one path, so names with spaces work unquoted.
fn path_arg(args: &mut Args) -> String {
    let words: Vec<&str> = args.collect();
    words.join(" ")
}

fn ls(args: &mut Args) {
    let path = path_arg(args);
    let path = if path.is_empty() { "/" } else { path.as_str() };
    match crate::fs::list(path) {
        Err(e) => println!("ls {}: {}", path, e),
        Ok(entries) => {
            for e in entries {
                if e.is_dir {
                    println!("  {:>9}  {}/", "<dir>", e.name);
                } else {
                    println!("  {:>9}  {}", e.size, e.name);
                }
            }
        }
    }
}

fn cat(args: &mut Args) {
    let path = path_arg(args);
    if path.is_empty() {
        return println!("usage: cat <path>");
    }
    match crate::fs::read_file(&path) {
        Err(e) => println!("cat {}: {}", path, e),
        Ok(data) => {
            let shown = data.len().min(16 * 1024);
            for &b in &data[..shown] {
                match b {
                    b'\n' => println!(),
                    b'\r' => {}
                    b'\t' | 0x20..=0x7E => print!("{}", b as char),
                    _ => print!("."),
                }
            }
            if data.last() != Some(&b'\n') {
                println!();
            }
            if shown < data.len() {
                println!("[... {} more bytes]", data.len() - shown);
            }
        }
    }
}

/// CRC-32 (IEEE, as zlib/PNG/Ethernet), bitwise: small and plenty fast for files this size.
fn crc32(args: &mut Args) {
    let path = path_arg(args);
    let start = pit::uptime_ms();
    match crate::fs::read_file(&path) {
        Err(e) => println!("crc32 {}: {}", path, e),
        Ok(data) => {
            let ms = pit::uptime_ms() - start;
            println!("{:08x}  {} bytes  {}  (read in {} ms)", crate::crc::crc32(&data), data.len(), path, ms);
        }
    }
}

fn sector(args: &mut Args) {
    let Some(lba) = args.next().and_then(parse_num) else { return println!("usage: sector <lba> [count]") };
    let count = args.next().and_then(parse_num).unwrap_or(1).clamp(1, 8) as usize;
    let mut buf = alloc::vec![0u8; count * ata::SECTOR];
    let result = match ata::DRIVES.lock().first() {
        Some(d) => d.read(lba, &mut buf),
        None => return println!("no drive"),
    };
    match result {
        Ok(()) => hexdump(lba * ata::SECTOR as u32, &buf),
        Err(e) => println!("read error: {}", e),
    }
}

fn config() {
    let all = crate::config::all();
    if all.is_empty() {
        return println!("no settings (defaults in use)");
    }
    for (k, v, src) in all {
        println!("  {:<10} = {:<24} ({})", k, v, src);
    }
}

// ---- debugging ---------------------------------------------------------------------------

/// Check that [addr, addr+len) is mapped (and writable, if `write`), page by page.
fn check_mapped(addr: u32, len: u32, write: bool) -> bool {
    let Some(last) = addr.checked_add(len.max(1) - 1) else {
        println!("range wraps past 4 GiB");
        return false;
    };
    let mut page = addr & !0xFFF;
    loop {
        match paging::lookup(page) {
            None => {
                println!("{:#010x} is not mapped", page.max(addr));
                return false;
            }
            Some((_, flags)) if write && flags & paging::WRITABLE == 0 => {
                println!("{:#010x} is mapped read-only", page.max(addr));
                return false;
            }
            _ => {}
        }
        if page >= (last & !0xFFF) {
            return true;
        }
        page += 0x1000;
    }
}

fn size_arg(arg: Option<&str>) -> Option<u32> {
    match arg.map(parse_num) {
        None => Some(4),
        Some(Some(s @ (1 | 2 | 4))) => Some(s),
        Some(_) => {
            println!("size must be 1, 2 or 4");
            None
        }
    }
}

fn peek(args: &mut Args) {
    let Some(addr) = args.next().and_then(parse_num) else { return println!("usage: peek <addr> [len]") };
    let len = args.next().and_then(parse_num).unwrap_or(64).min(4096);
    if !check_mapped(addr, len, false) {
        return;
    }
    let bytes: Vec<u8> = (0..len).map(|i| unsafe { ((addr + i) as *const u8).read_volatile() }).collect();
    hexdump(addr, &bytes);
}

/// Classic hexdump of `data`, labelling rows from `base`.
fn hexdump(base: u32, data: &[u8]) {
    for (row, bytes) in data.chunks(16).enumerate() {
        let base = base + 16 * row as u32;
        print!("{:08x}  ", base);
        for i in 0..16 {
            match bytes.get(i) {
                Some(b) => print!("{:02x} ", b),
                None => print!("   "),
            }
            if i == 7 {
                print!(" ");
            }
        }
        print!(" |");
        for &b in bytes {
            print!("{}", if (0x20..0x7F).contains(&b) { b as char } else { '.' });
        }
        println!("|");
    }
}

fn poke(args: &mut Args) {
    let (Some(addr), Some(value)) = (args.next().and_then(parse_num), args.next().and_then(parse_num)) else {
        return println!("usage: poke <addr> <value> [1|2|4]");
    };
    let Some(size) = size_arg(args.next()) else { return };
    if addr % size != 0 {
        return println!("address must be {}-byte aligned", size);
    }
    if !check_mapped(addr, size, true) {
        return;
    }
    unsafe {
        match size {
            1 => (addr as *mut u8).write_volatile(value as u8),
            2 => (addr as *mut u16).write_volatile(value as u16),
            _ => (addr as *mut u32).write_volatile(value),
        }
    }
}

fn port_in(args: &mut Args) {
    let Some(p) = args.next().and_then(parse_num).filter(|&p| p <= 0xFFFF) else {
        return println!("usage: in <port> [1|2|4]");
    };
    let Some(size) = size_arg(args.next()) else { return };
    let v = unsafe {
        match size {
            1 => port::inb(p as u16) as u32,
            2 => port::inw(p as u16) as u32,
            _ => port::inl(p as u16),
        }
    };
    println!("{:#06x}: {:#0w$x}", p, v, w = 2 + 2 * size as usize);
}

fn port_out(args: &mut Args) {
    let (Some(p), Some(value)) = (args.next().and_then(parse_num), args.next().and_then(parse_num)) else {
        return println!("usage: out <port> <value> [1|2|4]");
    };
    if p > 0xFFFF {
        return println!("port must be <= 0xffff");
    }
    let Some(size) = size_arg(args.next()) else { return };
    unsafe {
        match size {
            1 => port::outb(p as u16, value as u8),
            2 => port::outw(p as u16, value as u16),
            _ => port::outl(p as u16, value),
        }
    }
}

#[allow(unconditional_recursion)]
#[inline(never)]
fn recurse(depth: u32) -> u32 {
    let frame = core::hint::black_box([depth; 64]); // 256 bytes per level
    recurse(depth + 1).wrapping_add(frame[0])
}

fn crash(args: &mut Args) {
    match args.next() {
        Some("int3") => unsafe { asm!("int3") },
        Some("ud") => unsafe { asm!("ud2") },
        // 0x40 is past the end of our 5-entry GDT -> #GP with error code 0x40
        Some("gp") => unsafe { asm!("mov ds, {0:x}", in(reg) 0x40u32) },
        Some("div0") => unsafe {
            asm!("div ecx", inout("eax") 1u32 => _, inout("edx") 0u32 => _, in("ecx") 0u32);
        },
        Some("null") => unsafe { asm!("mov {0}, [0]", out(reg) _, options(nostack)) },
        Some("wp") => unsafe {
            let target = mm::kernel_start() + 0x1000;
            asm!("mov dword ptr [{0}], 0", in(reg) target, options(nostack));
        },
        Some("overflow") => {
            println!("recursing...");
            let n = recurse(0);
            println!("{}", n); // unreachable
        }
        Some("panic") => panic!("crash panic"),
        // Killing a thread is unsafe in these two cases: they must halt the system.
        Some("locked") => {
            static LOCK: crate::sync::Mutex<()> = crate::sync::Mutex::new(());
            let _g = LOCK.lock();
            unsafe { asm!("mov {0}, [0]", out(reg) _, options(nostack)) };
        }
        Some("cli") => unsafe { asm!("cli", "mov {0}, [0]", out(reg) _, options(nostack)) },
        Some("triple") => {
            // An empty IDT: the breakpoint can't be delivered (#GP), neither can the #GP
            // (#DF), nor the #DF -> CPU shutdown. The SC520 turns that into a reset; the next
            // boot's "last reset" shows what RESSTA recorded for it.
            println!("triple fault: the board resets now");
            let empty_idt = [0u16; 3]; // limit 0, base 0
            unsafe { asm!("cli", "lidt [{0}]", "int3", in(reg) empty_idt.as_ptr(), options(nostack)) };
        }
        _ => {
            println!("usage: crash int3|ud|gp|div0|null|wp|overflow|panic|locked|cli|triple");
            println!("  int3 resumes; the others up to panic kill the shell (a new one starts);");
            println!("  locked (holding a lock) and cli (interrupts off) halt; triple resets");
        }
    }
}

fn install(args: &mut Args) {
    let mut url = None;
    let mut yes = false;
    for a in args {
        match a {
            "-y" => yes = true,
            _ => url = Some(a),
        }
    }
    let Some(_g) = claim(&BIG_MEMORY, "install (or stress mem)") else { return };
    crate::install::run(url, yes);
}

/// Load tests for chasing resets: `stress cpu` keeps the CPU busy without network traffic;
/// `stress net` downloads a URL repeatedly (discarding it, nothing touches the disk).
/// Both feed the watchdog and stop on Ctrl-C.
// ---- threads -----------------------------------------------------------------------------

fn ps() {
    println!("  ID NAME         TTY  STATE   CPU ms  SWITCHES  STACK used/size");
    for t in crate::sched::threads() {
        println!(
            "{:>4} {:<12} {:>3}  {:<5} {:>8} {:>9}  {:>5} / {} KiB",
            t.id,
            t.name,
            t.tty,
            t.state.name(),
            t.cpu_ms,
            t.runs,
            t.stack.0,
            t.stack.1 / 1024
        );
    }
    print!("wakeups:");
    for i in 0..crate::console::TTYS {
        print!(" tty{} {},", i, crate::console::tty(i).input.wakeups());
    }
    println!(" network {}", crate::net::WAKE.wakeups());
}

fn who() {
    let me = crate::console::current();
    let mark = |t: usize| if t == me { "  <- you" } else { "" };
    println!("tty0  COM1 @ {} baud{}", crate::drivers::uart::BAUD, mark(0));
    for (t, remote) in crate::net::telnet_sessions() {
        println!("tty{}  telnet from {}{}", t, remote, mark(t));
    }
}

/// Print a line from a background thread, then have the shell redraw its prompt.
fn bg_println(args: core::fmt::Arguments) {
    println!("\n{}", args);
    crate::console::request_redraw(crate::console::current());
}

fn thread(args: &mut Args) {
    use crate::sched;
    match args.next() {
        Some("spin") => {
            let secs = args.next().and_then(parse_num).unwrap_or(10) as u64;
            let n = args.next().and_then(parse_num).unwrap_or(1);
            for i in 1..=n {
                let name = format!("spin{}", i);
                let r = sched::spawn(&name.clone(), move || {
                    // Busy loop: never yields, so only preemption lets anything else run.
                    let start = pit::uptime_ms();
                    let mut loops = 0u32;
                    while pit::uptime_ms() - start < secs * 1000 {
                        loops = loops.wrapping_add(1);
                        core::hint::black_box(loops);
                    }
                    bg_println(format_args!("{}: done, {} loops in {} s", name, loops, secs));
                });
                match r {
                    Ok(id) => println!("started thread {} (spin{}) for {} s", id, i, secs),
                    Err(e) => return println!("thread: {}", e),
                }
            }
        }
        Some("bench") => {
            let Some(_g) = claim(&THREAD_TEST, "thread bench/wake") else { return };
            // Two threads yielding to each other: each yield is one switch.
            let n = args.next().and_then(parse_num).unwrap_or(20000);
            static DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
            DONE.store(false, core::sync::atomic::Ordering::Relaxed);
            let start = pit::uptime_ms();
            if let Err(e) = sched::spawn("bench", move || {
                for _ in 0..n {
                    sched::yield_now();
                }
                DONE.store(true, core::sync::atomic::Ordering::Relaxed);
            }) {
                return println!("thread: {}", e);
            }
            let mut mine = 0u32;
            while !DONE.load(core::sync::atomic::Ordering::Relaxed) {
                sched::yield_now();
                mine += 1;
            }
            let ms = (pit::uptime_ms() - start).max(1);
            let switches = n as u64 + mine as u64;
            println!(
                "{} switches in {} ms: {} ns per switch (int + scheduler + iret; QEMU timing is meaningless)",
                switches,
                ms,
                ms * 1_000_000 / switches.max(1)
            );
        }
        Some("wake") => {
            let Some(_g) = claim(&THREAD_TEST, "thread bench/wake") else { return };
            // Ping-pong through two wait queues: each round trip is two wakeups + two blocks.
            use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
            static PING: sched::WaitQueue = sched::WaitQueue::new();
            static PONG: sched::WaitQueue = sched::WaitQueue::new();
            static TURN: AtomicU32 = AtomicU32::new(0); // odd: pong's move, even: ours
            let n = args.next().and_then(parse_num).unwrap_or(5000).max(1);
            TURN.store(0, Relaxed);
            if let Err(e) = sched::spawn("pong", move || {
                for i in 1..=n {
                    while TURN.load(Relaxed) != 2 * i - 1 {
                        PING.wait(Some(pit::TICK_HZ));
                    }
                    TURN.store(2 * i, Relaxed);
                    PONG.wake_all();
                }
            }) {
                return println!("thread: {}", e);
            }
            let start = pit::uptime_ms();
            let mut timeouts = 0;
            for i in 1..=n {
                TURN.store(2 * i - 1, Relaxed);
                PING.wake_all();
                while TURN.load(Relaxed) != 2 * i {
                    if !PONG.wait(Some(pit::TICK_HZ)) {
                        timeouts += 1;
                    }
                }
            }
            let ms = (pit::uptime_ms() - start).max(1);
            println!(
                "{} round trips in {} ms: {} ns each (2 wakeups + 2 blocks), {} timeouts (want 0)",
                n,
                ms,
                ms * 1_000_000 / n as u64,
                timeouts
            );
        }
        Some("sleep") => {
            let ms = args.next().and_then(parse_num).unwrap_or(1000);
            let t0 = pit::ticks();
            pit::sleep_ms(ms);
            let ticks = pit::ticks().wrapping_sub(t0);
            println!("slept {} ticks ({} ms) for {} ms requested", ticks, ticks * 1000 / pit::TICK_HZ, ms);
        }
        Some("overflow") => {
            match sched::spawn("overflow", || {
                bg_println(format_args!("overflow: recursing on a {} KiB thread stack...", sched::STACK_SIZE / 1024));
                let n = recurse(0);
                println!("{}", n); // unreachable
            }) {
                Ok(id) => println!("started thread {}", id),
                Err(e) => println!("thread: {}", e),
            }
        }
        Some("fault") => {
            match sched::spawn("fault", || {
                sched::sleep_ticks(10); // let the shell print its line first
                unsafe { asm!("mov {0}, [0]", out(reg) _, options(nostack)) };
            }) {
                Ok(id) => println!("started thread {}", id),
                Err(e) => println!("thread: {}", e),
            }
        }
        _ => {
            println!("thread spin <secs> [n]  n busy threads for secs (the shell stays responsive)");
            println!("thread bench [n]        context switch cost (2 threads yielding n times each)");
            println!("thread wake [n]         wait queue round trips between 2 threads");
            println!("thread sleep <ms>       sleep and report the ticks it took");
            println!("thread overflow         stack overflow in a thread (the thread is killed)");
            println!("thread fault            null pointer read in a thread (the thread is killed)");
        }
    }
}

fn stress(args: &mut Args) {
    match args.next() {
        Some("cpu") => {
            let secs = args.next().and_then(parse_num).unwrap_or(60) as u64;
            println!("busy CPU for {} s (no hlt, no network polling); Ctrl-C stops", secs);
            let data = alloc::vec![0x5Au8; 64 * 1024];
            let start = pit::uptime_ms();
            let mut rounds = 0u32;
            let mut crc = 0;
            while pit::uptime_ms() - start < secs * 1000 {
                sc520::watchdog_feed();
                crc = crate::crc::crc32(&data);
                rounds += 1;
                if rounds % 64 == 0 {
                    print!("\r  {} s, {} MiB checksummed", (pit::uptime_ms() - start) / 1000, rounds / 16);
                }
                if crate::console::try_read() == Some(0x03) {
                    println!("\n^C");
                    break;
                }
            }
            println!("\ndone: {} rounds, still alive (crc {:08x})", rounds, crc);
        }
        Some("net") => {
            let Some(url) = args.next() else { return println!("usage: stress net <url> [count]") };
            let count = args.next().and_then(parse_num).unwrap_or(10);
            let url = match crate::net::fetch::parse_url(url) {
                Ok(u) => u,
                Err(e) => return println!("stress: {}", e),
            };
            for i in 1..=count {
                let start = pit::uptime_ms();
                let mut crc = crate::crc::Crc32::new();
                match crate::net::fetch::get(&url, |_| Ok(()), |d| {
                    crc.update(d);
                    Ok(())
                }) {
                    Ok(n) => {
                        let ms = (pit::uptime_ms() - start).max(1);
                        println!("  {}/{}: {} bytes in {} ms ({} KiB/s), crc {:08x}", i, count, n, ms, n * 1000 / 1024 / ms, crc.finish());
                    }
                    Err(e) => {
                        println!("  {}/{}: {}", i, count, e);
                        if e == "interrupted" {
                            break;
                        }
                    }
                }
            }
            println!("done, still alive");
        }
        Some("mem") => {
            let mut passes = 1;
            let mut down = false;
            for a in args {
                match a {
                    "down" => down = true,
                    n => passes = parse_num(n).unwrap_or(1),
                }
            }
            stress_mem(passes, down)
        }
        _ => println!("usage: stress cpu <secs> | stress net <url> [count] | stress mem [passes] [down]"),
    }
}

/// Memory test over (almost) all free RAM: takes every free frame but a small reserve, writes
/// a pattern to all of them, then reads it back. Patterns: each word's own address (catches
/// address lines that alias), its complement, and alternating bits. Reports bad addresses.
fn stress_mem(passes: u32, down: bool) {
    let Some(_g) = claim(&BIG_MEMORY, "stress mem (or install)") else { return };
    const RESERVE: usize = 256; // 1 MiB of frames left for everything else
    const PATTERNS: [&str; 4] = ["address", "~address", "0x55555555", "0xaaaaaaaa"];
    fn value(pattern: usize, addr: u32) -> u32 {
        match pattern {
            0 => addr,
            1 => !addr,
            2 => 0x5555_5555,
            _ => 0xAAAA_AAAA,
        }
    }

    let free = frame::stats().1;
    let want = free.saturating_sub(RESERVE);
    let mut frames: Vec<u32> = Vec::new();
    if frames.try_reserve_exact(want).is_err() {
        return println!("stress mem: no heap for the frame list");
    }
    while frames.len() < want {
        match frame::alloc() {
            Some(f) => frames.push(f),
            None => break,
        }
    }
    frames.sort_unstable();
    let (lo, hi) = (frames.first().copied().unwrap_or(0), frames.last().map_or(0, |f| f + mm::PAGE_SIZE));
    if down {
        frames.reverse(); // sweep from the top of memory down
    }
    println!(
        "testing {} KiB in {} frames, {:#010x}..{:#010x} {} (RAM ends at {:#010x}); Ctrl-C stops",
        frames.len() * 4,
        frames.len(),
        lo,
        hi,
        if down { "downwards" } else { "upwards" },
        frame::ram_end()
    );

    let words = mm::PAGE_SIZE as usize / 4;
    let mut errors = 0u32;
    let sweep_start = pit::uptime_ms();
    'outer: for pass in 1..=passes {
        for (pi, name) in PATTERNS.iter().enumerate() {
            let start = pit::uptime_ms();
            print!("  pass {}/{} {:<10} write", pass, passes, name);
            let detail = ((pass.min(15) as u8) << 4) | pi as u8;
            for (n, &f) in frames.iter().enumerate() {
                crate::breadcrumb::set(crate::breadcrumb::Tag::StressMemWrite, detail, f, pit::uptime_ms() - sweep_start);
                let p = f as *mut u32;
                for w in 0..words {
                    unsafe { p.add(w).write_volatile(value(pi, f + 4 * w as u32)) };
                }
                if n % 256 == 0 {
                    sc520::watchdog_feed();
                    if crate::console::try_read() == Some(0x03) {
                        println!(" ^C");
                        crate::breadcrumb::clear();
                        break 'outer;
                    }
                }
            }
            print!(", verify");
            for (n, &f) in frames.iter().enumerate() {
                crate::breadcrumb::set(crate::breadcrumb::Tag::StressMemVerify, detail, f, pit::uptime_ms() - sweep_start);
                let p = f as *const u32;
                for w in 0..words {
                    let addr = f + 4 * w as u32;
                    let got = unsafe { p.add(w).read_volatile() };
                    let want = value(pi, addr);
                    if got != want {
                        errors += 1;
                        if errors <= 20 {
                            print!("\n    BAD {:#010x}: wrote {:08x} read {:08x} (bits {:08x})", addr, want, got, want ^ got);
                        }
                    }
                }
                if n % 256 == 0 {
                    sc520::watchdog_feed();
                }
            }
            let ms = pit::uptime_ms() - start;
            println!(" ({}.{} s)", ms / 1000, ms % 1000 / 100);
        }
    }
    crate::breadcrumb::clear();
    for &f in &frames {
        frame::free(f);
    }
    if errors == 0 {
        println!("done: no errors, still alive");
    } else {
        println!("done: {} bad word(s){}", errors, if errors > 20 { " (first 20 shown)" } else { "" });
    }
}


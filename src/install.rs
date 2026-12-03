//! `install [url] [-y]`: put a new disk image (from `tools/mkimage.sh`) on the CF card over
//! the network, so the card never has to leave the board.
//!
//! 1. Download the whole image into free RAM (it must fit) and check it: size as announced,
//!    MBR signature, an active FAT partition with a FAT boot sector where the table says.
//! 2. Show size + CRC-32 and ask for confirmation (unless `-y`).
//! 3. Compare the card chunk by chunk and write only chunks that differ (fast for kernel
//!    updates, and spares the flash), then flush and read everything back to verify.
//! 4. Remount the file system. Reboot to run the new kernel.
//!
//! The watchdog is fed throughout. If the card ends up unbootable anyway, netboot (comBIOS
//! `boot f0`) and install again.

use crate::arch::pit;
use crate::crc::Crc32;
use crate::drivers::ata::{self, SECTOR};
use crate::drivers::sc520;
use crate::mm::{PAGE_SIZE, frame};
use crate::net::fetch;
use crate::{config, fs, print, println};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

const PAGE: usize = PAGE_SIZE as usize;
/// Frames to leave free for everything else while an image sits in RAM.
const RESERVE_FRAMES: usize = 512; // 2 MiB
/// Sectors compared/written per step (32 KiB).
const CHUNK_SECTORS: usize = 64;

/// A byte buffer held in free physical frames (identity mapped), not the 4 MiB heap.
struct RamImage {
    pages: Vec<u32>,
    len: usize,
}

impl RamImage {
    fn new() -> Self {
        RamImage { pages: Vec::new(), len: 0 }
    }

    fn capacity_left() -> usize {
        frame::stats().1.saturating_sub(RESERVE_FRAMES) * PAGE
    }

    fn push(&mut self, mut data: &[u8]) -> Result<(), String> {
        while !data.is_empty() {
            let off = self.len % PAGE;
            if self.len == self.pages.len() * PAGE {
                if frame::stats().1 <= RESERVE_FRAMES {
                    return Err(format!("out of memory after {} KiB", self.len / 1024));
                }
                self.pages.push(frame::alloc().ok_or("out of memory")?);
            }
            let page = *self.pages.last().unwrap();
            let n = (PAGE - off).min(data.len());
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), (page as usize + off) as *mut u8, n) };
            self.len += n;
            data = &data[n..];
        }
        Ok(())
    }

    /// Copy bytes from `offset` into `buf`; anything past the end reads as zero.
    fn read(&self, offset: usize, buf: &mut [u8]) {
        let mut done = 0;
        while done < buf.len() {
            let pos = offset + done;
            if pos >= self.len {
                buf[done..].fill(0);
                return;
            }
            let (page, off) = (self.pages[pos / PAGE], pos % PAGE);
            let n = (PAGE - off).min(buf.len() - done).min(self.len - pos);
            unsafe { core::ptr::copy_nonoverlapping((page as usize + off) as *const u8, buf[done..].as_mut_ptr(), n) };
            done += n;
        }
    }

    fn crc32(&self) -> u32 {
        let mut c = Crc32::new();
        for (i, &page) in self.pages.iter().enumerate() {
            let n = (self.len - i * PAGE).min(PAGE);
            c.update(unsafe { core::slice::from_raw_parts(page as *const u8, n) });
        }
        c.finish()
    }
}

impl Drop for RamImage {
    fn drop(&mut self) {
        for &p in &self.pages {
            frame::free(p);
        }
    }
}

/// Is this a bootable image we made? Returns the FAT partition's start sector.
fn check_image(img: &RamImage, disk_sectors: u32) -> Result<u32, String> {
    if img.len < 2 * SECTOR {
        return Err(format!("only {} bytes: not a disk image", img.len));
    }
    let sectors = img.len.div_ceil(SECTOR);
    if sectors as u64 > disk_sectors as u64 {
        return Err(format!("image is {} sectors but the card has only {}", sectors, disk_sectors));
    }
    let mut mbr = [0u8; SECTOR];
    img.read(0, &mut mbr);
    if mbr[510..512] != [0x55, 0xAA] {
        return Err(String::from("no MBR signature (55 AA) in sector 0"));
    }
    let part = (0..4)
        .map(|i| &mbr[446 + 16 * i..462 + 16 * i])
        .find(|e| e[0] == 0x80 && matches!(e[4], 0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E))
        .ok_or("no active FAT partition in the MBR")?;
    let start = u32::from_le_bytes([part[8], part[9], part[10], part[11]]);
    if (start as usize + 1) * SECTOR > img.len {
        return Err(format!("FAT partition starts at sector {}, past the end of the image", start));
    }
    let mut bs = [0u8; SECTOR];
    img.read(start as usize * SECTOR, &mut bs);
    if !matches!(bs[0], 0xEB | 0xE9) || u16::from_le_bytes([bs[11], bs[12]]) != SECTOR as u16 || bs[510..512] != [0x55, 0xAA] {
        return Err(format!("no FAT boot sector at sector {}", start));
    }
    Ok(start)
}

fn confirm(question: &str) -> bool {
    print!("{} [y/N] ", question);
    let answer = crate::console::read_byte();
    let yes = matches!(answer, b'y' | b'Y');
    println!("{}", if yes { "y" } else { "n" });
    yes
}

fn mib(bytes: u64) -> String {
    format!("{}.{} MiB", bytes >> 20, (bytes & 0xFFFFF) * 10 >> 20)
}

pub fn run(url_arg: Option<&str>, assume_yes: bool) {
    let url_string = match url_arg.map(String::from).or_else(|| config::get("install_url")) {
        Some(u) => u,
        None => return println!("usage: install <http://pc-ip:port/disk.img> [-y]  (or set install_url= in ANKYLO.CFG)"),
    };
    let url = match fetch::parse_url(&url_string) {
        Ok(u) => u,
        Err(e) => return println!("install: {}", e),
    };
    let Some((disk_name, disk_sectors, disk_model)) =
        ata::DRIVES.lock().first().map(|d| (d.name, d.sectors, d.model.clone()))
    else {
        return println!("install: no disk");
    };

    // 1. Download.
    println!("downloading {} ...", url_string);
    let mut img = RamImage::new();
    let start = pit::uptime_ms();
    let mut next_report = 1u64 << 20;
    let announced = core::cell::Cell::new(None);
    let result = fetch::get(
        &url,
        |resp| {
            announced.set(resp.length);
            match resp.length {
                Some(len) if len as usize > RamImage::capacity_left() => Err(format!(
                    "image is {} but only {} of RAM is free",
                    mib(len),
                    mib(RamImage::capacity_left() as u64)
                )),
                Some(len) if len > disk_sectors as u64 * SECTOR as u64 => {
                    Err(format!("image is {} but the card is only {}", mib(len), mib(disk_sectors as u64 * 512)))
                }
                _ => Ok(()),
            }
        },
        |data| {
            img.push(data)?;
            crate::breadcrumb::set(crate::breadcrumb::Tag::InstallDownload, 0, *img.pages.last().unwrap_or(&0), pit::uptime_ms() - start);
            if img.len as u64 >= next_report {
                match announced.get() {
                    Some(total) => print!("\r  {} / {}", mib(img.len as u64), mib(total)),
                    None => print!("\r  {}", mib(img.len as u64)),
                }
                next_report += 1 << 20;
            }
            Ok(())
        },
    );
    crate::breadcrumb::clear();
    let ms = (pit::uptime_ms() - start).max(1);
    println!();
    if let Err(e) = result {
        return println!("install: download failed: {}", e);
    }
    println!("  {} in {}.{} s ({} KiB/s)", mib(img.len as u64), ms / 1000, ms % 1000 / 100, img.len as u64 * 1000 / 1024 / ms);

    // 2. Check and confirm.
    let part_start = match check_image(&img, disk_sectors) {
        Ok(s) => s,
        Err(e) => return println!("install: not installing: {}", e),
    };
    let crc = img.crc32();
    println!("image ok: {} bytes, crc32 {:08x}, FAT partition at sector {}", img.len, crc, part_start);
    if !assume_yes && !confirm(&format!("write it to {} ({})? This replaces what's on the card", disk_name, disk_model)) {
        return println!("cancelled; nothing written");
    }

    // 3. Write what differs, then verify.
    let sectors = img.len.div_ceil(SECTOR);
    let mut want = vec![0u8; CHUNK_SECTORS * SECTOR];
    let mut have = vec![0u8; CHUNK_SECTORS * SECTOR];
    let mut written = 0usize;
    let start = pit::uptime_ms();
    {
        let drives = ata::DRIVES.lock();
        let drive = &drives[0];
        let mut lba = 0;
        while lba < sectors {
            sc520::watchdog_feed();
            let n = CHUNK_SECTORS.min(sectors - lba);
            let (want, have) = (&mut want[..n * SECTOR], &mut have[..n * SECTOR]);
            img.read(lba * SECTOR, want);
            let same = drive.read(lba as u32, have).is_ok() && want == have;
            if !same {
                if let Err(e) = drive.write(lba as u32, want) {
                    println!("\ninstall: WRITE FAILED at sector {}: {}", lba, e);
                    println!("the card is probably unbootable now: netboot (comBIOS `boot f0`) and install again");
                    return;
                }
                written += n;
            }
            lba += n;
            if lba % 2048 == 0 || lba == sectors {
                print!("\r  writing: {} / {} checked, {} changed", mib(lba as u64 * 512), mib(sectors as u64 * 512), mib(written as u64 * 512));
            }
        }
        println!();
        if let Err(e) = drive.flush() {
            println!("install: cache flush failed: {}", e);
        }

        print!("  verifying...");
        let mut bad = 0;
        let mut lba = 0;
        while lba < sectors {
            sc520::watchdog_feed();
            let n = CHUNK_SECTORS.min(sectors - lba);
            let (want, have) = (&mut want[..n * SECTOR], &mut have[..n * SECTOR]);
            img.read(lba * SECTOR, want);
            if drive.read(lba as u32, have).is_err() || want != have {
                bad += 1;
            }
            lba += n;
        }
        let ms = pit::uptime_ms() - start;
        if bad > 0 {
            println!(" {} chunk(s) DIFFER after writing! The card may be failing.", bad);
            return;
        }
        println!(" ok ({} written, {}.{} s)", mib(written as u64 * 512), ms / 1000, ms % 1000 / 100);
    }
    drop(img);

    // 4. Remount so ls/cat see the new contents (the old mount has stale cached sectors).
    *fs::FS.lock() = None;
    match fs::mount() {
        Some(desc) => println!("fs: mounted {}", desc),
        None => println!("fs: no FAT file system found after install?!"),
    }
    println!("installed. Type 'reboot' to run it.");
}

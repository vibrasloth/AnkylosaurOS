//! Disks, MBR partitions and the mounted (read-only) file system.

pub mod fat;

use crate::drivers::ata::{self, AtaError, SECTOR};
use alloc::vec;
use alloc::vec::Vec;
use fat::Fat;
use crate::sync::Mutex;

#[derive(Debug)]
pub enum FsError {
    NoDisk,
    Io(AtaError),
    NotFat,
    NotFound,
    NotADirectory,
    IsADirectory,
    TooBig,
    Corrupt,
    NotMounted,
}

impl core::fmt::Display for FsError {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self {
            FsError::NoDisk => write!(f, "no disk"),
            FsError::Io(e) => write!(f, "I/O error: {}", e),
            FsError::NotFat => write!(f, "not a FAT file system"),
            FsError::NotFound => write!(f, "no such file or directory"),
            FsError::NotADirectory => write!(f, "not a directory"),
            FsError::IsADirectory => write!(f, "is a directory"),
            FsError::TooBig => write!(f, "file too big (4 MiB limit, or not enough free heap)"),
            FsError::Corrupt => write!(f, "file system looks corrupt"),
            FsError::NotMounted => write!(f, "no file system mounted"),
        }
    }
}

#[derive(Clone, Copy)]
pub struct Partition {
    pub index: usize, // 1-4
    pub bootable: bool,
    pub kind: u8,
    pub start: u32,
    pub sectors: u32,
}

impl Partition {
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            0x01 => "FAT12",
            0x04 | 0x06 | 0x0E => "FAT16",
            0x0B | 0x0C => "FAT32",
            0x05 | 0x0F => "extended",
            0x07 => "NTFS/exFAT",
            0x83 => "Linux",
            0xA5 => "FreeBSD",
            0xA6 => "OpenBSD",
            0xA9 => "NetBSD",
            _ => "other",
        }
    }

    fn is_fat(&self) -> bool {
        matches!(self.kind, 0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E)
    }
}

/// The four primary MBR partitions of `drive` (None if there's no valid MBR).
pub fn partitions(drive: usize) -> Result<Option<Vec<Partition>>, FsError> {
    let mut mbr = vec![0u8; SECTOR];
    {
        let drives = ata::DRIVES.lock();
        drives.get(drive).ok_or(FsError::NoDisk)?.read(0, &mut mbr).map_err(FsError::Io)?;
    }
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Ok(None);
    }
    // A FAT boot sector also ends in 55 AA. If sector 0 starts with a jump and has a BPB with
    // 512-byte sectors, it's a partitionless ("superfloppy") volume, not an MBR.
    if matches!(mbr[0], 0xEB | 0xE9) && u16::from_le_bytes([mbr[11], mbr[12]]) == SECTOR as u16 {
        return Ok(None);
    }
    let parts = (0..4)
        .filter_map(|i| {
            let e = &mbr[446 + 16 * i..446 + 16 * (i + 1)];
            let p = Partition {
                index: i + 1,
                bootable: e[0] == 0x80,
                kind: e[4],
                start: u32::from_le_bytes([e[8], e[9], e[10], e[11]]),
                sectors: u32::from_le_bytes([e[12], e[13], e[14], e[15]]),
            };
            (p.kind != 0 && p.sectors != 0).then_some(p)
        })
        .collect();
    Ok(Some(parts))
}

pub struct Mounted {
    pub drive: usize,
    pub partition: Option<usize>,
    pub fat: Fat,
}

pub static FS: Mutex<Option<Mounted>> = Mutex::new(None);

/// Mount the first FAT partition on the first drive that has one (or a partitionless FAT
/// "superfloppy"). Returns a description for the boot log.
pub fn mount() -> Option<alloc::string::String> {
    let n = ata::DRIVES.lock().len();
    for drive in 0..n {
        let Ok(parts) = partitions(drive) else { continue };
        let mut candidates: Vec<(Option<usize>, u32)> = match &parts {
            Some(p) => p.iter().filter(|p| p.is_fat()).map(|p| (Some(p.index), p.start)).collect(),
            None => Vec::new(),
        };
        candidates.push((None, 0)); // fall back to a partitionless volume
        for (index, start) in candidates {
            if let Ok(fat) = Fat::mount(drive, start) {
                let name = ata::DRIVES.lock()[drive].name;
                let desc = alloc::format!(
                    "{}{} {:?}, label '{}', {}-byte clusters, {} MiB",
                    name,
                    index.map_or(alloc::string::String::new(), |i| alloc::format!("{}", i)),
                    fat.kind,
                    fat.label,
                    fat.cluster_size,
                    (fat.clusters as u64 * fat.cluster_size as u64) >> 20
                );
                *FS.lock() = Some(Mounted { drive, partition: index, fat });
                return Some(desc);
            }
        }
    }
    None
}

pub fn read_file(path: &str) -> Result<Vec<u8>, FsError> {
    FS.lock().as_mut().ok_or(FsError::NotMounted)?.fat.read_file(path)
}

pub fn list(path: &str) -> Result<Vec<fat::DirEntry>, FsError> {
    FS.lock().as_mut().ok_or(FsError::NotMounted)?.fat.list(path)
}

//! Read-only FAT12/16/32 with long file names.

use super::FsError;
use crate::drivers::ata::{self, SECTOR};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FatKind {
    Fat12,
    Fat16,
    Fat32,
}

#[derive(Clone, Debug)]
pub struct DirEntry {
    pub name: String,  // long name if present, else 8.3
    pub short: String, // 8.3 name
    pub is_dir: bool,
    pub size: u32,
    pub cluster: u32,
}

#[derive(Clone, Copy)]
enum Dir {
    Root,
    Cluster(u32),
}

pub struct Fat {
    drive: usize,
    pub start_lba: u32,
    pub kind: FatKind,
    pub label: String,
    pub cluster_size: u32,
    pub clusters: u32,
    sectors_per_cluster: u32,
    fat_lba: u32,
    root_lba: u32, // FAT12/16 fixed root directory
    root_sectors: u32,
    data_lba: u32,
    root_cluster: u32, // FAT32
    fat_cache: Option<(u32, Vec<u8>)>,
}

fn le16(b: &[u8], o: usize) -> u32 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u32
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn read(drive: usize, lba: u32, buf: &mut [u8]) -> Result<(), FsError> {
    let drives = ata::DRIVES.lock();
    let d = drives.get(drive).ok_or(FsError::NoDisk)?;
    d.read(lba, buf).map_err(FsError::Io)
}

/// Checksum of an 8.3 name, stored in each of its long-name entries.
fn sfn_checksum(name: &[u8]) -> u8 {
    name.iter().fold(0u8, |sum, &b| sum.rotate_right(1).wrapping_add(b))
}

fn short_name(e: &[u8]) -> String {
    let lower_base = e[12] & 0x08 != 0;
    let lower_ext = e[12] & 0x10 != 0;
    let mut s = String::new();
    for (i, &b) in e[0..8].iter().enumerate() {
        let b = if i == 0 && b == 0x05 { 0xE5 } else { b };
        if b != b' ' {
            s.push(if lower_base { b.to_ascii_lowercase() } else { b } as char);
        }
    }
    if e[8..11].iter().any(|&b| b != b' ') {
        s.push('.');
        for &b in e[8..11].iter().filter(|&&b| b != b' ') {
            s.push(if lower_ext { b.to_ascii_lowercase() } else { b } as char);
        }
    }
    s
}

impl Fat {
    /// Mount the FAT file system starting at `start_lba` on `drive`.
    pub fn mount(drive: usize, start_lba: u32) -> Result<Fat, FsError> {
        let mut bs = vec![0u8; SECTOR];
        read(drive, start_lba, &mut bs)?;
        if bs[510] != 0x55 || bs[511] != 0xAA || le16(&bs, 11) != SECTOR as u32 {
            return Err(FsError::NotFat);
        }
        let spc = bs[13] as u32;
        let reserved = le16(&bs, 14);
        let nfats = bs[16] as u32;
        let root_entries = le16(&bs, 17);
        let total = if le16(&bs, 19) != 0 { le16(&bs, 19) } else { le32(&bs, 32) };
        let fat_size = if le16(&bs, 22) != 0 { le16(&bs, 22) } else { le32(&bs, 36) };
        if spc == 0 || !spc.is_power_of_two() || nfats == 0 || fat_size == 0 {
            return Err(FsError::NotFat);
        }
        let root_sectors = (root_entries * 32).div_ceil(SECTOR as u32);
        let data_start = reserved + nfats * fat_size + root_sectors;
        let clusters = total.saturating_sub(data_start) / spc;
        let kind = match clusters {
            0..4085 => FatKind::Fat12,
            4085..65525 => FatKind::Fat16,
            _ => FatKind::Fat32,
        };
        let label_off = if kind == FatKind::Fat32 { 71 } else { 43 };
        let label = String::from(core::str::from_utf8(&bs[label_off..label_off + 11]).unwrap_or("").trim());

        Ok(Fat {
            drive,
            start_lba,
            kind,
            label,
            cluster_size: spc * SECTOR as u32,
            clusters,
            sectors_per_cluster: spc,
            fat_lba: start_lba + reserved,
            root_lba: start_lba + reserved + nfats * fat_size,
            root_sectors,
            data_lba: start_lba + data_start,
            root_cluster: if kind == FatKind::Fat32 { le32(&bs, 44) } else { 0 },
            fat_cache: None,
        })
    }

    fn fat_byte(&mut self, offset: u32) -> Result<u8, FsError> {
        let lba = self.fat_lba + offset / SECTOR as u32;
        if self.fat_cache.as_ref().is_none_or(|(l, _)| *l != lba) {
            let mut buf = vec![0u8; SECTOR];
            read(self.drive, lba, &mut buf)?;
            self.fat_cache = Some((lba, buf));
        }
        Ok(self.fat_cache.as_ref().unwrap().1[(offset % SECTOR as u32) as usize])
    }

    /// Next cluster in a chain, or None at end of chain (or on a bad/free entry).
    fn next_cluster(&mut self, c: u32) -> Result<Option<u32>, FsError> {
        let (value, eoc) = match self.kind {
            FatKind::Fat12 => {
                let off = c + c / 2; // 1.5 bytes per entry; may straddle sectors
                let v = self.fat_byte(off)? as u32 | (self.fat_byte(off + 1)? as u32) << 8;
                (if c & 1 == 1 { v >> 4 } else { v & 0xFFF }, 0xFF7)
            }
            FatKind::Fat16 => {
                let off = c * 2;
                (self.fat_byte(off)? as u32 | (self.fat_byte(off + 1)? as u32) << 8, 0xFFF7)
            }
            FatKind::Fat32 => {
                let off = c * 4;
                let mut v = 0;
                for i in 0..4 {
                    v |= (self.fat_byte(off + i)? as u32) << (8 * i);
                }
                (v & 0x0FFF_FFFF, 0x0FFF_FFF7)
            }
        };
        Ok((value >= 2 && value < eoc && value < self.clusters + 2).then_some(value))
    }

    fn read_cluster(&self, c: u32, buf: &mut [u8]) -> Result<(), FsError> {
        if c < 2 || c >= self.clusters + 2 {
            return Err(FsError::Corrupt);
        }
        read(self.drive, self.data_lba + (c - 2) * self.sectors_per_cluster, buf)
    }

    /// Raw bytes of a directory.
    fn dir_bytes(&mut self, dir: Dir) -> Result<Vec<u8>, FsError> {
        match dir {
            Dir::Root if self.kind != FatKind::Fat32 => {
                let mut buf = vec![0u8; self.root_sectors as usize * SECTOR];
                read(self.drive, self.root_lba, &mut buf)?;
                Ok(buf)
            }
            Dir::Root => self.chain_bytes(self.root_cluster, u32::MAX),
            Dir::Cluster(c) => self.chain_bytes(c, u32::MAX),
        }
    }

    /// Read a cluster chain (up to `limit` bytes, capped at 4 MiB).
    fn chain_bytes(&mut self, first: u32, limit: u32) -> Result<Vec<u8>, FsError> {
        let limit = limit.min(4 << 20) as usize;
        let mut out = Vec::new();
        if limit < (4 << 20) {
            // Known size (a file): allocate it all at once. Growing cluster by cluster would
            // double the Vec's capacity and briefly need ~3x the file size of heap. Fail
            // gracefully rather than panic if the heap can't take it.
            let want = limit.div_ceil(self.cluster_size as usize) * self.cluster_size as usize;
            out.try_reserve_exact(want).map_err(|_| FsError::TooBig)?;
        }
        let mut c = Some(first);
        let mut hops = 0;
        while let Some(cl) = c {
            if out.len() >= limit {
                break;
            }
            hops += 1;
            if hops > self.clusters + 1 {
                return Err(FsError::Corrupt); // cycle in the FAT
            }
            let at = out.len();
            out.resize(at + self.cluster_size as usize, 0);
            self.read_cluster(cl, &mut out[at..])?;
            c = self.next_cluster(cl)?;
        }
        out.truncate(limit);
        Ok(out)
    }

    fn parse_dir(bytes: &[u8]) -> Vec<DirEntry> {
        let mut entries = Vec::new();
        let mut lfn: Vec<(u8, [u16; 13])> = Vec::new(); // (sequence, chars)
        let mut lfn_sum = 0u8;
        for e in bytes.chunks_exact(32) {
            match e[0] {
                0x00 => break, // end of directory
                0xE5 => {
                    lfn.clear();
                    continue;
                }
                _ => {}
            }
            let attr = e[11];
            if attr == 0x0F {
                let mut chars = [0u16; 13];
                for (i, off) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30].into_iter().enumerate() {
                    chars[i] = u16::from_le_bytes([e[off], e[off + 1]]);
                }
                if e[0] & 0x40 != 0 {
                    lfn.clear(); // last (first stored) entry of a new long name
                }
                lfn_sum = e[13];
                lfn.push((e[0] & 0x1F, chars));
                continue;
            }
            if attr & 0x08 != 0 {
                lfn.clear(); // volume label
                continue;
            }
            let short = short_name(e);
            let mut name = short.clone();
            if !lfn.is_empty() && lfn_sum == sfn_checksum(&e[0..11]) {
                lfn.sort_by_key(|(seq, _)| *seq);
                let units: Vec<u16> = lfn
                    .iter()
                    .flat_map(|(_, c)| c.iter().copied())
                    .take_while(|&u| u != 0x0000 && u != 0xFFFF)
                    .collect();
                name = char::decode_utf16(units).map(|r| r.unwrap_or('?')).collect();
            }
            lfn.clear();
            if short == "." || short == ".." {
                continue;
            }
            let cluster = le16(e, 20) << 16 | le16(e, 26);
            entries.push(DirEntry { name, short, is_dir: attr & 0x10 != 0, size: le32(e, 28), cluster });
        }
        entries
    }

    fn list_dir(&mut self, dir: Dir) -> Result<Vec<DirEntry>, FsError> {
        let bytes = self.dir_bytes(dir)?;
        Ok(Self::parse_dir(&bytes))
    }

    /// Resolve a path ("/", "/docs", "docs/readme.md"); names match long or 8.3, any case.
    fn resolve(&mut self, path: &str) -> Result<Option<DirEntry>, FsError> {
        let mut current: Option<DirEntry> = None; // None = root
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let dir = match &current {
                None => Dir::Root,
                Some(e) if e.is_dir => {
                    if e.cluster == 0 { Dir::Root } else { Dir::Cluster(e.cluster) }
                }
                Some(_) => return Err(FsError::NotADirectory),
            };
            let found = self
                .list_dir(dir)?
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case(part) || e.short.eq_ignore_ascii_case(part))
                .ok_or(FsError::NotFound)?;
            current = Some(found);
        }
        Ok(current)
    }

    pub fn list(&mut self, path: &str) -> Result<Vec<DirEntry>, FsError> {
        match self.resolve(path)? {
            None => self.list_dir(Dir::Root),
            Some(e) if e.is_dir => self.list_dir(if e.cluster == 0 { Dir::Root } else { Dir::Cluster(e.cluster) }),
            Some(e) => Ok(vec![e]),
        }
    }

    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>, FsError> {
        match self.resolve(path)? {
            None => Err(FsError::IsADirectory),
            Some(e) if e.is_dir => Err(FsError::IsADirectory),
            Some(e) if e.size == 0 => Ok(Vec::new()),
            Some(e) if e.size > 4 << 20 => Err(FsError::TooBig),
            Some(e) => self.chain_bytes(e.cluster, e.size),
        }
    }
}

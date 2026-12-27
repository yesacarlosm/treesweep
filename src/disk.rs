//! Folder sizes, and how much deleting them would really free.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rayon::prelude::*;

#[derive(Debug, Default)]
pub struct Usage {
    /// Space the files appear to use.
    pub listed: u64,
    /// Space deleting them frees: shared copies and outside hard links do not count.
    pub freed: u64,
    pub newest: Option<SystemTime>,
}

/// Sizes that can still be added to others, because shared hard links are kept apart.
#[derive(Default)]
pub struct Tally {
    usage: Usage,
    /// (device, inode) to (links on disk, links seen, size, private size).
    links: HashMap<(u64, u64), (u64, u64, u64, u64)>,
}

impl Tally {
    pub fn merge(mut self, mut other: Self) -> Self {
        // Moving the smaller map keeps adding up many folders cheap.
        if self.links.len() < other.links.len() {
            std::mem::swap(&mut self.links, &mut other.links);
        }
        self.usage.listed += other.usage.listed;
        self.usage.freed += other.usage.freed;
        self.usage.newest = self.usage.newest.max(other.usage.newest);
        for (key, value) in other.links {
            self.links
                .entry(key)
                .and_modify(|e| e.1 += value.1)
                .or_insert(value);
        }
        self
    }

    pub fn usage(&self) -> Usage {
        let mut usage = Usage {
            listed: self.usage.listed,
            freed: self.usage.freed,
            newest: self.usage.newest,
        };
        for (on_disk, seen, size, private) in self.links.values() {
            usage.listed += size;
            if seen >= on_disk {
                usage.freed += private;
            }
        }
        usage
    }

    fn add(&mut self, folder: Option<&File>, name: &OsStr, meta: &Metadata) {
        if name == ".DS_Store" {
            return;
        }
        self.usage.newest = self.usage.newest.max(meta.modified().ok());
        if !meta.is_file() {
            return;
        }
        let size = meta.blocks() * 512;
        let private = || match folder {
            Some(folder) if size > 0 => private_size(folder, name).unwrap_or(size).min(size),
            _ => size,
        };
        if meta.nlink() > 1 {
            self.links
                .entry((meta.dev(), meta.ino()))
                .or_insert_with(|| (meta.nlink(), 0, size, private()))
                .1 += 1;
        } else {
            self.usage.listed += size;
            self.usage.freed += private();
        }
    }
}

/// Measures folders, leaving out the ones in `skip`.
pub fn measure(paths: &[PathBuf], skip: &HashSet<PathBuf>) -> Tally {
    paths
        .par_iter()
        .map(|p| walk(p, skip))
        .reduce(Tally::default, Tally::merge)
}

fn walk(dir: &Path, skip: &HashSet<PathBuf>) -> Tally {
    let mut tally = Tally::default();
    if skip.contains(dir) {
        return tally;
    }
    if let Ok(meta) = dir.symlink_metadata() {
        tally.add(None, dir.file_name().unwrap_or_default(), &meta);
        if !meta.is_dir() {
            return tally;
        }
    }
    // Asking relative to the open folder is much faster than by full path.
    let folder = File::open(dir).ok();
    let mut folders = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => folders.push(entry.path()),
            Ok(meta) => tally.add(folder.as_ref(), &entry.file_name(), &meta),
            Err(_) => {}
        }
    }
    drop(folder);
    folders
        .par_iter()
        .map(|p| walk(p, skip))
        .reduce(Tally::default, Tally::merge)
        .merge(tally)
}

/// Bytes only this file holds. APFS copies share their data until one changes.
#[cfg(target_os = "macos")]
fn private_size(folder: &File, name: &OsStr) -> Option<u64> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x8;
    const FSOPT_NOFOLLOW: u32 = 0x1;
    const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x20;
    let c_name = std::ffi::CString::new(name.as_bytes()).ok()?;
    let mut request = libc::attrlist {
        bitmapcount: 5,
        reserved: 0,
        commonattr: 0,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: ATTR_CMNEXT_PRIVATESIZE,
    };
    let mut reply = [0u8; 32];
    // SAFETY: every pointer is valid for the call, `folder` stays open during
    // it, and the kernel writes at most `reply.len()` bytes.
    let status = unsafe {
        libc::getattrlistat(
            folder.as_raw_fd(),
            c_name.as_ptr(),
            (&raw mut request).cast(),
            reply.as_mut_ptr().cast(),
            reply.len(),
            libc::c_ulong::from(FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED),
        )
    };
    let length = u32::from_ne_bytes(reply[..4].try_into().ok()?);
    if status != 0 || length < 12 {
        return None;
    }
    u64::try_from(i64::from_ne_bytes(reply[4..12].try_into().ok()?)).ok()
}

#[cfg(not(target_os = "macos"))]
fn private_size(_: &File, _: &OsStr) -> Option<u64> {
    None
}

/// Free space on the disk that holds `path`.
pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `stats` is only read after statvfs reports that it filled it in.
    let stats = unsafe {
        if libc::statvfs(c_path.as_ptr(), stats.as_mut_ptr()) != 0 {
            return None;
        }
        stats.assume_init()
    };
    #[allow(
        clippy::unnecessary_cast,
        reason = "the field widths differ between macOS and Linux"
    )]
    Some(stats.f_bavail as u64 * stats.f_frsize as u64)
}

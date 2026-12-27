//! Folder sizes, and how much deleting them would really free.

use std::collections::HashMap;
use std::fs::Metadata;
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

#[derive(Default)]
struct Tally {
    usage: Usage,
    /// (device, inode) to (links on disk, links seen, size, private size).
    links: HashMap<(u64, u64), (u64, u64, u64, u64)>,
}

impl Tally {
    fn merge(mut self, other: Self) -> Self {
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

    fn add(&mut self, path: &Path, meta: &Metadata) {
        if path.file_name().is_some_and(|n| n == ".DS_Store") {
            return;
        }
        self.usage.newest = self.usage.newest.max(meta.modified().ok());
        if !meta.is_file() {
            return;
        }
        let size = meta.blocks() * 512;
        let private = if size == 0 {
            0
        } else {
            private_size(path).unwrap_or(size).min(size)
        };
        if meta.nlink() > 1 {
            self.links
                .entry((meta.dev(), meta.ino()))
                .or_insert((meta.nlink(), 0, size, private))
                .1 += 1;
        } else {
            self.usage.listed += size;
            self.usage.freed += private;
        }
    }
}

pub fn measure(paths: &[PathBuf]) -> Usage {
    let tally = paths
        .par_iter()
        .map(|p| walk(p))
        .reduce(Tally::default, Tally::merge);
    let mut usage = tally.usage;
    for (on_disk, seen, size, private) in tally.links.into_values() {
        usage.listed += size;
        if seen >= on_disk {
            usage.freed += private;
        }
    }
    usage
}

fn walk(dir: &Path) -> Tally {
    let mut tally = Tally::default();
    if let Ok(meta) = dir.symlink_metadata() {
        tally.add(dir, &meta);
        if !meta.is_dir() {
            return tally;
        }
    }
    let mut folders = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        match entry.metadata() {
            Ok(meta) if meta.is_dir() => folders.push(path),
            Ok(meta) => tally.add(&path, &meta),
            Err(_) => {}
        }
    }
    folders
        .par_iter()
        .map(|p| walk(p))
        .reduce(Tally::default, Tally::merge)
        .merge(tally)
}

/// Bytes only this file holds. APFS copies share their data until one changes.
#[cfg(target_os = "macos")]
fn private_size(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x8;
    const FSOPT_NOFOLLOW: u32 = 0x1;
    const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x20;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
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
    // SAFETY: every pointer is valid for the call, and the kernel writes at
    // most `reply.len()` bytes.
    let status = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            (&raw mut request).cast(),
            reply.as_mut_ptr().cast(),
            reply.len(),
            FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED,
        )
    };
    let length = u32::from_ne_bytes(reply[..4].try_into().ok()?);
    if status != 0 || length < 12 {
        return None;
    }
    u64::try_from(i64::from_ne_bytes(reply[4..12].try_into().ok()?)).ok()
}

#[cfg(not(target_os = "macos"))]
fn private_size(_: &Path) -> Option<u64> {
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

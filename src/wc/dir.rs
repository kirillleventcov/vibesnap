//! Directory access relative to an open root, without following symlinks, and
//! what the file system's timestamps can be trusted for.

use crate::error::Result;
use crate::store::odb::{MODE_EXEC, MODE_FILE, MODE_LINK};
use rustix::fd::OwnedFd;
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;
use std::ffi::{CStr, CString};
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// What identifies a version of a file or directory without reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileStat {
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub size: u64,
    pub ino: u64,
}

// The integer types of `Stat` differ between platforms.
#[allow(clippy::unnecessary_cast)]
impl FileStat {
    pub fn new(st: &Stat) -> FileStat {
        FileStat {
            mtime_ns: st.st_mtime as i64 * 1_000_000_000 + st.st_mtime_nsec as i64,
            ctime_ns: st.st_ctime as i64 * 1_000_000_000 + st.st_ctime_nsec as i64,
            size: st.st_size as u64,
            ino: st.st_ino as u64,
        }
    }

    pub fn of(meta: &Metadata) -> FileStat {
        FileStat {
            mtime_ns: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
            ctime_ns: meta.ctime() * 1_000_000_000 + meta.ctime_nsec(),
            size: meta.len(),
            ino: meta.ino(),
        }
    }
}

/// The git mode of a file, or None for anything that is not recorded.
#[allow(clippy::unnecessary_cast)]
pub fn mode_of(st: &Stat) -> Option<u32> {
    git_mode(FileType::from_raw_mode(st.st_mode as _), st.st_mode as u32)
}

pub fn mode_of_meta(meta: &Metadata) -> Option<u32> {
    git_mode(FileType::from_raw_mode(meta.mode() as _), meta.mode())
}

fn git_mode(kind: FileType, mode: u32) -> Option<u32> {
    match kind {
        FileType::Symlink => Some(MODE_LINK),
        FileType::RegularFile if mode & 0o111 != 0 => Some(MODE_EXEC),
        FileType::RegularFile => Some(MODE_FILE),
        _ => None,
    }
}

/// Opening for `stat` only needs no read permission and is cheaper.
#[cfg(target_os = "linux")]
const PEEK: OFlags = OFlags::PATH;
#[cfg(not(target_os = "linux"))]
const PEEK: OFlags = OFlags::RDONLY;

pub struct Dir(OwnedFd);

impl Dir {
    pub fn root(path: &Path) -> std::io::Result<Dir> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        Ok(Dir(rustix::fs::openat(CWD, path, flags, Mode::empty())?))
    }

    fn open(&self, rel: &str, how: OFlags) -> rustix::io::Result<Dir> {
        let rel = if rel.is_empty() { "." } else { rel };
        let flags = how | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        rustix::fs::openat(&self.0, rel, flags, Mode::empty()).map(Dir)
    }

    /// Opens a directory below this one to `stat` what is in it.
    pub fn peek(&self, rel: &str) -> rustix::io::Result<Dir> {
        self.open(rel, PEEK)
    }

    /// Like `peek`, but does not follow links anywhere on the way: `peek` only
    /// rules them out for the directory itself.
    pub fn walk(&self, rel: &str) -> rustix::io::Result<Dir> {
        let mut parts = rel.split('/');
        let mut dir = self.peek(parts.next().unwrap_or_default())?;
        for part in parts {
            dir = dir.peek(part)?;
        }
        Ok(dir)
    }

    /// Opens a directory below this one to list it too.
    pub fn read(&self, rel: &str) -> rustix::io::Result<Dir> {
        self.open(rel, OFlags::RDONLY)
    }

    pub fn stat(&self) -> rustix::io::Result<Stat> {
        rustix::fs::fstat(&self.0)
    }

    pub fn stat_at(&self, name: &CStr) -> rustix::io::Result<Stat> {
        rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)
    }

    /// The `stat` of what `name` leads to if it is a symlink.
    pub fn target_at(&self, name: &CStr) -> rustix::io::Result<Stat> {
        rustix::fs::statat(&self.0, name, AtFlags::empty())
    }

    /// Names and types of the entries, in no particular order.
    pub fn entries(&self) -> rustix::io::Result<Vec<(CString, FileType)>> {
        let mut out = Vec::new();
        for entry in rustix::fs::Dir::read_from(&self.0)? {
            let entry = entry?;
            let name = entry.file_name();
            if name != c"." && name != c".." {
                out.push((name.to_owned(), entry.file_type()));
            }
        }
        Ok(out)
    }
}

/// True if the error means the directory is not there any more, or is something
/// else now, rather than that it cannot be read.
pub fn is_gone(e: Errno) -> bool {
    matches!(e, Errno::NOENT | Errno::NOTDIR | Errno::LOOP)
}

/// A lower bound for the timestamps of whatever changes from now on. A file or
/// directory touched at or after it may change again without its timestamps
/// showing it, so what was read from it must be read again next time (the "racy
/// git" rule).
#[derive(Debug, Clone, Copy)]
pub struct Stamp(i64);

impl Stamp {
    pub fn is_racy(&self, stat: &FileStat) -> bool {
        // Some file systems only keep whole seconds.
        let coarse = |ns: i64| ns % 1_000_000_000 == 0 && ns + 1_000_000_000 > self.0;
        // Nothing can set a ctime back, so it decides. File systems without a
        // real one at least have the mtime; one far in the future was set by hand.
        let soon = self.0 + 3600 * 1_000_000_000;
        stat.ctime_ns >= self.0
            || coarse(stat.ctime_ns)
            || (stat.mtime_ns >= self.0 && stat.mtime_ns < soon)
    }
}

/// What the file system under a project guarantees.
#[derive(Debug, Clone, Copy)]
pub struct FsTraits {
    /// The directory's device. Mounts below it may behave differently.
    dev: u64,
    /// A known local file system: adding, removing or renaming an entry always
    /// changes the directory's own timestamps, and they come from this machine's
    /// clock. Network and FUSE file systems promise neither.
    pub local: bool,
}

impl FsTraits {
    #[allow(clippy::unnecessary_cast)]
    pub fn of(dir: &Dir) -> Result<FsTraits> {
        Ok(FsTraits {
            dev: dir.stat().map_err(std::io::Error::from)?.st_dev as u64,
            local: is_local(&dir.0) && std::env::var_os("VIBESNAP_DISTRUST_FS").is_none(),
        })
    }

    /// Whether a directory is on the file system these are the traits of.
    #[allow(clippy::unnecessary_cast)]
    pub fn same_device(&self, st: &Stat) -> bool {
        st.st_dev as u64 == self.dev
    }

    pub fn stamp(&self, vibe: &Path) -> Result<Stamp> {
        #[cfg(target_os = "linux")]
        if self.local {
            // The clock the kernel stamps files with.
            let now = rustix::time::clock_gettime(rustix::time::ClockId::RealtimeCoarse);
            return Ok(Stamp(now.tv_sec * 1_000_000_000 + now.tv_nsec));
        }
        // Let the file system say what time it is.
        let path = vibe.join("stamp");
        std::fs::write(&path, b"s")?;
        Ok(Stamp(
            FileStat::of(&std::fs::symlink_metadata(&path)?).mtime_ns,
        ))
    }
}

#[cfg(target_os = "linux")]
fn is_local(fd: &OwnedFd) -> bool {
    const KNOWN: [u64; 9] = [
        0xEF53,      // ext2, ext3, ext4
        0x9123_683E, // btrfs
        0x5846_5342, // xfs
        0x0102_1994, // tmpfs
        0x8584_58F6, // ramfs
        0xF2F5_2010, // f2fs
        0x2FC1_2FC1, // zfs
        0xCA45_1A4E, // bcachefs
        0x794C_7630, // overlayfs
    ];
    #[allow(clippy::unnecessary_cast)]
    rustix::fs::fstatfs(fd).is_ok_and(|s| KNOWN.contains(&(s.f_type as u64 & 0xFFFF_FFFF)))
}

#[cfg(target_vendor = "apple")]
fn is_local(fd: &OwnedFd) -> bool {
    rustix::fs::fstatfs(fd).is_ok_and(|s| {
        let name: Vec<u8> = s
            .f_fstypename
            .iter()
            .map(|&c| c as u8)
            .take_while(|&c| c != 0)
            .collect();
        name == b"apfs" || name == b"hfs"
    })
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn is_local(_: &OwnedFd) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn racy_rule() {
        let stamp = Stamp(100_000_000_500);
        let stat = |mtime_ns, ctime_ns| FileStat {
            mtime_ns,
            ctime_ns,
            size: 1,
            ino: 1,
        };
        assert!(!stamp.is_racy(&stat(5, 99_999_999_999)));
        assert!(stamp.is_racy(&stat(5, 100_000_000_500)));
        assert!(stamp.is_racy(&stat(100_000_000_900, 5)));
        // Whole seconds only: anything in this second may still change.
        assert!(stamp.is_racy(&stat(100_000_000_000, 100_000_000_000)));
        assert!(!stamp.is_racy(&stat(99_000_000_000, 99_000_000_000)));
        // Set by hand to a date in the future.
        assert!(!stamp.is_racy(&stat(i64::MAX, 5)));
    }

    #[test]
    fn files_written_after_a_stamp_are_racy() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Dir::root(tmp.path()).unwrap();
        let traits = FsTraits::of(&root).unwrap();
        for i in 0..200 {
            let stamp = traits.stamp(tmp.path()).unwrap();
            std::fs::write(tmp.path().join("f"), format!("{i}")).unwrap();
            let stat = FileStat::new(&root.stat_at(c"f").unwrap());
            assert!(stamp.is_racy(&stat), "{stamp:?} {stat:?}");
        }
    }
}

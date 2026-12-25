//! Writes many objects at once as a single git pack (pack v2 with an idx v2).
//! A first snapshot or a large event would otherwise create one file per
//! object: slow to write, and at least a disk block each. Objects are stored
//! whole; `git repack` finds deltas between them later.

use crate::error::{Result, git_err, msg};
use crate::fsutil::tmp_path;
use gix::ObjectId;
use gix::objs::Kind;
use gix::odb::pack::data::entry::Header;
use gix::odb::pack::{Bundle, cache, data, index};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use zlib_rs::{Deflate, DeflateFlush, Status};

/// Noticeably smaller than the level 1 used for loose objects, and still fast.
const LEVEL: i32 = 3;
const HEADER_LEN: u64 = 12;
/// Packs and their indexes end with a checksum.
const TRAILER: u64 = 20;
const SHA1: gix::hash::Kind = gix::hash::Kind::Sha1;
/// Each thread collects this much before it writes.
const CHUNK: usize = 1 << 20;

struct IdxEntry {
    oid: ObjectId,
    crc: u32,
    offset: u64,
}

/// A pack being written. Threads add objects through their own `PackBuffer`.
pub struct PackWriter {
    dir: PathBuf,
    tmp: PathBuf,
    file: File,
    end: AtomicU64,
    seen: Mutex<HashSet<ObjectId>>,
    entries: Mutex<Vec<IdxEntry>>,
    done: bool,
}

impl PackWriter {
    /// Starts a pack in `objects`, the object directory of a git repository.
    pub fn create(objects: &Path) -> Result<PackWriter> {
        let dir = objects.join("pack");
        fs::create_dir_all(&dir)?;
        let tmp = tmp_path(&dir, "tmp_pack_");
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        Ok(PackWriter {
            dir,
            tmp,
            file,
            end: AtomicU64::new(HEADER_LEN),
            seen: Mutex::default(),
            entries: Mutex::default(),
            done: false,
        })
    }

    pub fn buffer(&self) -> PackBuffer<'_> {
        PackBuffer {
            pack: self,
            deflate: Compressor::new(LEVEL),
            bytes: Vec::new(),
            entries: Vec::new(),
        }
    }

    /// Completes the pack and its index and moves them into place. Every buffer
    /// must have been flushed. An empty pack is discarded.
    ///
    /// Without `sync` a power cut may still undo it, which `Odb::repair`
    /// cleans up. Sync before deleting other copies of the objects.
    pub fn finish(mut self, sync: bool) -> Result<()> {
        let mut entries = std::mem::take(&mut *self.entries.lock().unwrap());
        if entries.is_empty() {
            return Ok(());
        }
        let count = u32::try_from(entries.len()).map_err(|_| msg("too many objects for a pack"))?;
        let mut header = [0u8; HEADER_LEN as usize];
        header[..4].copy_from_slice(b"PACK");
        header[4..8].copy_from_slice(&2u32.to_be_bytes());
        header[8..].copy_from_slice(&count.to_be_bytes());
        self.file.write_all_at(&header, 0)?;

        let end = *self.end.get_mut();
        let checksum = hash_file(&self.file, end)?;
        self.file.write_all_at(checksum.as_slice(), end)?;
        self.file
            .set_permissions(fs::Permissions::from_mode(0o444))?;

        entries.sort_unstable_by_key(|e| e.oid);
        let idx = index_bytes(&entries, checksum)?;
        let idx_tmp = tmp_path(&self.dir, "tmp_idx_");
        fs::write(&idx_tmp, idx)?;
        fs::set_permissions(&idx_tmp, fs::Permissions::from_mode(0o444))?;
        if sync {
            self.file.sync_all()?;
            fs::File::open(&idx_tmp)?.sync_all()?;
        }

        // Readers look for the idx, so the pack has to be in place first.
        let name = self.dir.join(format!("pack-{checksum}"));
        fs::rename(&self.tmp, name.with_extension("pack"))?;
        self.done = true;
        fs::rename(&idx_tmp, name.with_extension("idx"))?;
        if sync {
            fs::File::open(&self.dir)?.sync_all()?;
        }
        Ok(())
    }
}

impl Drop for PackWriter {
    fn drop(&mut self) {
        if !self.done {
            let _ = fs::remove_file(&self.tmp);
        }
    }
}

/// Whether a pack or index holds what the checksum at its end says. With
/// `expected`, that has to be the checksum as well.
pub fn is_sound(path: &Path, expected: Option<ObjectId>) -> std::io::Result<bool> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    if len < TRAILER {
        return Ok(false);
    }
    let mut trailer = [0u8; TRAILER as usize];
    file.read_exact_at(&mut trailer, len - TRAILER)?;
    let trailer = ObjectId::from_bytes_or_panic(&trailer);
    if expected.is_some_and(|e| e != trailer) {
        return Ok(false);
    }
    let actual = hash_file(&file, len - TRAILER).map_err(std::io::Error::other)?;
    Ok(actual == trailer)
}

/// Copies every object that can still be read from a damaged pack to `out`.
/// Returns how many there were, and how many of them could be read.
///
/// The index has a checksum for each object in the pack. An object is only
/// unpacked if its bytes are right, and those of all it is a delta of.
pub fn salvage(idx: &Path, out: &PackWriter) -> Result<(usize, usize)> {
    let index = index::File::at(idx, SHA1).map_err(git_err)?;
    let total = index.num_objects() as usize;
    let path = idx.with_extension("pack");
    let Ok(pack) = data::File::at(&path, SHA1) else {
        return Ok((total, 0)); // not even a header
    };
    let end = fs::metadata(&path)?.len().saturating_sub(TRAILER);
    let mut entries: Vec<IdxEntry> = index
        .iter()
        .map(|e| IdxEntry {
            oid: e.oid,
            crc: e.crc32.unwrap_or_default(),
            offset: e.pack_offset,
        })
        .collect();
    entries.sort_unstable_by_key(|e| e.offset);
    // What each intact entry is a delta of, by offset.
    let mut bases: HashMap<u64, Option<u64>> = HashMap::new();
    for (i, e) in entries.iter().enumerate() {
        let next = entries.get(i + 1).map_or(end, |n| n.offset);
        if next <= e.offset {
            continue;
        }
        let Some(bytes) = pack.entry_slice(e.offset..next) else {
            continue; // cut off
        };
        if crc32fast::hash(bytes) != e.crc {
            continue;
        }
        let Ok(entry) = data::Entry::from_bytes(bytes, e.offset, SHA1) else {
            continue;
        };
        let base = match entry.header {
            Header::OfsDelta { base_distance } => entry.checked_base_pack_offset(base_distance),
            Header::RefDelta { base_id } => {
                index.lookup(base_id).map(|i| index.pack_offset_at_index(i))
            }
            _ => {
                bases.insert(e.offset, None);
                continue;
            }
        };
        if base.is_some() {
            bases.insert(e.offset, base);
        }
    }
    let intact = |mut offset: u64| {
        // Delta chains are short; the limit is for loops, which only a broken
        // index could have.
        for _ in 0..10_000 {
            match bases.get(&offset) {
                None => return false,
                Some(None) => return true,
                Some(Some(base)) => offset = *base,
            }
        }
        false
    };
    let bundle = Bundle { pack, index };
    let mut buffer = out.buffer();
    let (mut saved, mut data, mut inflate) = (0, Vec::new(), Default::default());
    for e in entries.iter().filter(|e| intact(e.offset)) {
        let found = bundle.find(&e.oid, &mut data, &mut inflate, &mut cache::Never);
        if let Ok(Some((object, _))) = found
            && gix::objs::compute_hash(SHA1, object.kind, object.data).is_ok_and(|id| id == e.oid)
        {
            buffer.add(object.kind, e.oid, object.data)?;
            saved += 1;
        }
    }
    buffer.flush()?;
    Ok((total, saved))
}

/// Reuses one zlib state: setting it up costs more than compressing a small
/// object.
pub struct Compressor(Deflate);

impl Compressor {
    pub fn new(level: i32) -> Compressor {
        Compressor(Deflate::new(level, true, 15))
    }

    /// Appends the zlib stream of `parts`, one after the other, to `out`.
    pub fn compress(&mut self, parts: &[&[u8]], out: &mut Vec<u8>) -> Result<()> {
        self.0.reset();
        for (i, part) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            let mut read = 0;
            loop {
                // Usually enough in one go; more for incompressible data.
                let room = (part.len() - read) / 2 + 256;
                let at = out.len();
                out.resize(at + room, 0);
                let (before_in, before_out) = (self.0.total_in(), self.0.total_out());
                let flush = if last {
                    DeflateFlush::Finish
                } else {
                    DeflateFlush::NoFlush
                };
                let status = self
                    .0
                    .compress(&part[read..], &mut out[at..], flush)
                    .map_err(|e| msg(format!("could not compress an object: {}", e.as_str())))?;
                read += (self.0.total_in() - before_in) as usize;
                out.truncate(at + (self.0.total_out() - before_out) as usize);
                let done = if last {
                    matches!(status, Status::StreamEnd)
                } else {
                    read == part.len()
                };
                if done {
                    break;
                }
            }
        }
        Ok(())
    }
}

/// One thread's share of a pack.
pub struct PackBuffer<'a> {
    pack: &'a PackWriter,
    deflate: Compressor,
    bytes: Vec<u8>,
    entries: Vec<IdxEntry>,
}

impl PackBuffer<'_> {
    /// Adds an object, unless this pack already has it.
    pub fn add(&mut self, kind: Kind, oid: ObjectId, data: &[u8]) -> Result<()> {
        if !self.pack.seen.lock().unwrap().insert(oid) {
            return Ok(());
        }
        let start = self.bytes.len();
        entry_header(kind, data.len() as u64, &mut self.bytes);
        self.deflate.compress(&[data], &mut self.bytes)?;
        self.entries.push(IdxEntry {
            oid,
            crc: crc32fast::hash(&self.bytes[start..]),
            offset: start as u64,
        });
        if self.bytes.len() >= CHUNK {
            self.flush()?;
        }
        Ok(())
    }

    /// Writes what is buffered. Call it once after the last `add`.
    pub fn flush(&mut self) -> Result<()> {
        if self.bytes.is_empty() {
            return Ok(());
        }
        let len = self.bytes.len() as u64;
        let base = self.pack.end.fetch_add(len, Ordering::Relaxed);
        self.pack.file.write_all_at(&self.bytes, base)?;
        self.bytes.clear();
        let mut all = self.pack.entries.lock().unwrap();
        all.extend(self.entries.drain(..).map(|e| IdxEntry {
            offset: base + e.offset,
            ..e
        }));
        Ok(())
    }
}

/// Type and size of a pack entry: 4 bits of size, then 7 per continuation byte.
fn entry_header(kind: Kind, size: u64, out: &mut Vec<u8>) {
    let kind = match kind {
        Kind::Commit => 1u8,
        Kind::Tree => 2,
        Kind::Blob => 3,
        Kind::Tag => 4,
    };
    let mut byte = (kind << 4) | (size & 0x0f) as u8;
    let mut rest = size >> 4;
    while rest > 0 {
        out.push(byte | 0x80);
        byte = (rest & 0x7f) as u8;
        rest >>= 7;
    }
    out.push(byte);
}

fn hash_file(file: &File, len: u64) -> Result<ObjectId> {
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    let mut buf = vec![0u8; CHUNK];
    let mut at = 0;
    while at < len {
        let n = buf.len().min((len - at) as usize);
        file.read_exact_at(&mut buf[..n], at)?;
        hasher.update(&buf[..n]);
        at += n as u64;
    }
    hasher.try_finalize().map_err(git_err)
}

/// An idx v2: fan-out, IDs, CRCs, offsets (large ones in a table of their own),
/// then the checksums of the pack and of the index. `entries` are sorted by ID.
fn index_bytes(entries: &[IdxEntry], pack_checksum: ObjectId) -> Result<Vec<u8>> {
    const LARGE: u64 = 1 << 31;
    let mut out = Vec::with_capacity(8 + 1024 + entries.len() * 28 + 40);
    out.extend_from_slice(b"\xfftOc");
    out.extend_from_slice(&2u32.to_be_bytes());
    let mut fanout = [0u32; 256];
    for e in entries {
        fanout[e.oid.as_slice()[0] as usize] += 1;
    }
    let mut total = 0;
    for n in fanout {
        total += n;
        out.extend_from_slice(&total.to_be_bytes());
    }
    for e in entries {
        out.extend_from_slice(e.oid.as_slice());
    }
    for e in entries {
        out.extend_from_slice(&e.crc.to_be_bytes());
    }
    let mut large = Vec::new();
    for e in entries {
        let value = if e.offset < LARGE {
            e.offset as u32
        } else {
            large.push(e.offset);
            LARGE as u32 | (large.len() - 1) as u32
        };
        out.extend_from_slice(&value.to_be_bytes());
    }
    for offset in large {
        out.extend_from_slice(&offset.to_be_bytes());
    }
    out.extend_from_slice(pack_checksum.as_slice());
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(&out);
    let own = hasher.try_finalize().map_err(git_err)?;
    out.extend_from_slice(own.as_slice());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_headers_match_git() {
        let header = |kind, size| {
            let mut out = Vec::new();
            entry_header(kind, size, &mut out);
            out
        };
        assert_eq!(header(Kind::Blob, 0), [0x30]);
        assert_eq!(header(Kind::Blob, 15), [0x3f]);
        assert_eq!(header(Kind::Tree, 16), [0xa0, 0x01]);
        assert_eq!(header(Kind::Commit, 0x1234), [0x94, 0xa3, 0x02]);
    }
}

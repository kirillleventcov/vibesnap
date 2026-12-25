//! What the last scan saw, one row per directory: the directory's own stat, the
//! stat of every recorded file in it, and what it needs to notice that the set
//! of recorded files changed. It describes the tree of the last indexed event:
//! exactly the files of that tree have an entry here. Blob IDs are not repeated;
//! they come from the tree.

use super::dir::FileStat;
use super::rules::IGNORE_FILES;
use crate::error::{Result, msg};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::CStr;

/// The stats of a directory's ignore files, in the order of `IGNORE_FILES`.
pub type IgnoreStats = [Option<FileStat>; IGNORE_FILES.len()];

/// Equal to no real stat: marks something that must be looked at again.
pub const UNKNOWN: FileStat = FileStat {
    mtime_ns: -1,
    ctime_ns: -1,
    size: 0,
    ino: 0,
};

/// The stat for which a file's recorded content is right. None: read the file.
/// Where it is an `Option<LastSeen>`, None means the file is not recorded.
pub type LastSeen = Option<FileStat>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownFile {
    pub name: String,
    pub stat: LastSeen,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DirState {
    /// The directory's stat when it was listed. While it stays the same, nothing
    /// was added or removed. None: list it again.
    pub listed: Option<FileStat>,
    /// A repository of its own: nothing in it is recorded.
    pub nested: bool,
    pub ignores: IgnoreStats,
    /// Files left out because of their size. They may shrink.
    pub oversized: Vec<String>,
    /// Sorted by name.
    pub files: Vec<KnownFile>,
}

const LISTED: u8 = 1;
const NESTED: u8 = 2;
const FIRST_IGNORE: u8 = 4;

const READ_AGAIN: u8 = 0;
const SAME_TIMES: u8 = 1;
const TWO_TIMES: u8 = 2;

impl DirState {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.files.len() * 32);
        let mut flags = 0;
        if self.listed.is_some() {
            flags |= LISTED;
        }
        if self.nested {
            flags |= NESTED;
        }
        for (i, stat) in self.ignores.iter().enumerate() {
            if stat.is_some() {
                flags |= FIRST_IGNORE << i;
            }
        }
        out.push(flags);
        for stat in self.listed.iter().chain(self.ignores.iter().flatten()) {
            put_stat(&mut out, stat, 0);
        }
        put_varint(&mut out, self.oversized.len() as u64);
        for name in &self.oversized {
            put_name(&mut out, name);
        }
        let mut ino = 0;
        for file in &self.files {
            match &file.stat {
                None => {
                    out.push(READ_AGAIN);
                    put_name(&mut out, &file.name);
                }
                Some(stat) => {
                    let one = stat.mtime_ns == stat.ctime_ns;
                    out.push(if one { SAME_TIMES } else { TWO_TIMES });
                    put_name(&mut out, &file.name);
                    out.extend_from_slice(&stat.mtime_ns.to_le_bytes());
                    if !one {
                        out.extend_from_slice(&stat.ctime_ns.to_le_bytes());
                    }
                    put_varint(&mut out, stat.size);
                    put_varint(&mut out, zigzag(stat.ino.wrapping_sub(ino) as i64));
                    ino = stat.ino;
                }
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<DirState> {
        let view = DirView::new(bytes)?;
        let mut files = Vec::new();
        for file in view.files() {
            let file = file?;
            files.push(KnownFile {
                name: text(file.name)?.to_string(),
                stat: file.stat,
            });
        }
        Ok(DirState {
            listed: view.listed,
            nested: view.nested,
            ignores: view.ignores,
            oversized: view
                .oversized
                .iter()
                .map(|n| Ok(text(n)?.to_string()))
                .collect::<Result<_>>()?,
            files,
        })
    }

    /// Notes one file, or that it is gone.
    pub fn set_file(&mut self, name: &str, known: Option<LastSeen>) {
        let at = self.files.binary_search_by(|f| f.name.as_str().cmp(name));
        match (at, known) {
            (Ok(i), Some(stat)) => self.files[i].stat = stat,
            (Ok(i), None) => {
                self.files.remove(i);
            }
            (Err(i), Some(stat)) => self.files.insert(
                i,
                KnownFile {
                    name: name.to_string(),
                    stat,
                },
            ),
            (Err(_), None) => {}
        }
    }
}

/// An encoded `DirState`, read in place. Scans look at every file of every
/// directory, so they avoid copying names.
pub struct DirView<'a> {
    pub listed: Option<FileStat>,
    pub nested: bool,
    pub ignores: IgnoreStats,
    pub oversized: Vec<&'a CStr>,
    files: &'a [u8],
}

pub struct FileView<'a> {
    pub name: &'a CStr,
    pub stat: Option<FileStat>,
}

impl<'a> DirView<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<DirView<'a>> {
        let mut r = Reader(bytes);
        let flags = r.byte()?;
        let listed = if flags & LISTED != 0 {
            Some(r.stat(0)?)
        } else {
            None
        };
        let mut ignores = IgnoreStats::default();
        for (i, slot) in ignores.iter_mut().enumerate() {
            if flags & (FIRST_IGNORE << i) != 0 {
                *slot = Some(r.stat(0)?);
            }
        }
        let count = r.varint()?;
        let oversized = (0..count).map(|_| r.name()).collect::<Result<_>>()?;
        Ok(DirView {
            listed,
            nested: flags & NESTED != 0,
            ignores,
            oversized,
            files: r.0,
        })
    }

    pub fn files(&self) -> impl Iterator<Item = Result<FileView<'a>>> + use<'a> {
        let mut r = Reader(self.files);
        let mut ino = 0;
        std::iter::from_fn(move || {
            if r.0.is_empty() {
                return None;
            }
            let mut next = || {
                let kind = r.byte()?;
                let name = r.name()?;
                let stat = match kind {
                    READ_AGAIN => None,
                    SAME_TIMES | TWO_TIMES => {
                        let mtime_ns = r.time()?;
                        let ctime_ns = if kind == TWO_TIMES {
                            r.time()?
                        } else {
                            mtime_ns
                        };
                        let size = r.varint()?;
                        ino = u64::wrapping_add(ino, unzigzag(r.varint()?) as u64);
                        Some(FileStat {
                            mtime_ns,
                            ctime_ns,
                            size,
                            ino,
                        })
                    }
                    _ => return Err(damaged()),
                };
                Ok(FileView { name, stat })
            };
            let file = next();
            if file.is_err() {
                r.0 = &[];
            }
            Some(file)
        })
    }
}

fn damaged() -> crate::AppError {
    msg("the scan cache is damaged")
}

pub fn text(name: &CStr) -> Result<&str> {
    name.to_str().map_err(|_| damaged())
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    out.extend_from_slice(name.as_bytes());
    out.push(0);
}

fn put_stat(out: &mut Vec<u8>, stat: &FileStat, base_ino: u64) {
    out.extend_from_slice(&stat.mtime_ns.to_le_bytes());
    out.extend_from_slice(&stat.ctime_ns.to_le_bytes());
    put_varint(out, stat.size);
    put_varint(out, stat.ino.wrapping_sub(base_ino));
}

fn put_varint(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn zigzag(n: i64) -> u64 {
    ((n << 1) ^ (n >> 63)) as u64
}

fn unzigzag(n: u64) -> i64 {
    (n >> 1) as i64 ^ -((n & 1) as i64)
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Result<u8> {
        let (&first, rest) = self.0.split_first().ok_or_else(damaged)?;
        self.0 = rest;
        Ok(first)
    }

    fn time(&mut self) -> Result<i64> {
        let (bytes, rest) = self.0.split_first_chunk::<8>().ok_or_else(damaged)?;
        self.0 = rest;
        Ok(i64::from_le_bytes(*bytes))
    }

    fn varint(&mut self) -> Result<u64> {
        let mut n = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            n |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(n);
            }
        }
        Err(damaged())
    }

    fn name(&mut self) -> Result<&'a CStr> {
        let name = CStr::from_bytes_until_nul(self.0).map_err(|_| damaged())?;
        self.0 = &self.0[name.to_bytes_with_nul().len()..];
        Ok(name)
    }

    fn stat(&mut self, base_ino: u64) -> Result<FileStat> {
        Ok(FileStat {
            mtime_ns: self.time()?,
            ctime_ns: self.time()?,
            size: self.varint()?,
            ino: self.varint()?.wrapping_add(base_ino),
        })
    }
}

/// A change to the cache, written in the same transaction as the event it
/// belongs to.
#[derive(Debug, Clone)]
pub enum CacheUpdate {
    /// Forget everything: the next scan reads all files.
    Clear,
    /// Replaces a directory's row with an encoded `DirState`; None removes it.
    Dir(String, Option<Vec<u8>>),
    /// Removes the rows of a directory that is gone and of all below it.
    Below(String),
    /// Notes one file (the inner None: read it again), or that it is gone.
    File(String, Option<LastSeen>),
    /// The rules the rows were made with.
    Rules(String),
}

const RULES_KEY: &str = "scan_rules";

/// Every row, sorted by path.
pub fn load(conn: &Connection) -> Result<Vec<(String, Vec<u8>)>> {
    let mut stmt = conn.prepare_cached("SELECT path, state FROM dirs ORDER BY path")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn rules(conn: &Connection) -> Result<Option<String>> {
    crate::store::index::get_meta(conn, RULES_KEY)
}

fn load_dir(conn: &Connection, dir: &str) -> Result<Option<DirState>> {
    let row: Option<Vec<u8>> = conn
        .prepare_cached("SELECT state FROM dirs WHERE path = ?1")?
        .query_row([dir], |r| r.get(0))
        .optional()?;
    row.map(|bytes| DirState::decode(&bytes)).transpose()
}

/// Splits a path into directory and name.
pub fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// What is known about one file: None if it is not recorded.
pub fn file(conn: &Connection, path: &str) -> Result<Option<LastSeen>> {
    let (dir, name) = split(path);
    let row: Option<Vec<u8>> = conn
        .prepare_cached("SELECT state FROM dirs WHERE path = ?1")?
        .query_row([dir], |r| r.get(0))
        .optional()?;
    let Some(bytes) = row else {
        return Ok(None);
    };
    for file in DirView::new(&bytes)?.files() {
        let file = file?;
        if file.name.to_bytes() == name.as_bytes() {
            return Ok(Some(file.stat));
        }
    }
    Ok(None)
}

/// Whether nothing is known, not even what is recorded.
pub fn is_empty(conn: &Connection) -> Result<bool> {
    Ok(!conn
        .prepare_cached("SELECT 1 FROM dirs WHERE path = ''")?
        .exists([])?)
}

pub fn count_files(conn: &Connection) -> Result<usize> {
    let mut count = 0;
    for (_, bytes) in load(conn)? {
        count += DirView::new(&bytes)?.files().count();
    }
    Ok(count)
}

pub fn apply(conn: &Connection, updates: &[CacheUpdate]) -> Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let mut dirs: BTreeMap<&str, Option<&[u8]>> = BTreeMap::new();
    let mut single: BTreeMap<&str, Vec<(&str, Option<LastSeen>)>> = BTreeMap::new();
    for update in updates {
        match update {
            CacheUpdate::Clear => {
                conn.execute("DELETE FROM dirs", [])?;
            }
            CacheUpdate::Dir(path, state) => {
                dirs.insert(path, state.as_deref());
            }
            CacheUpdate::Below(path) => {
                // '0' is the character after '/'.
                conn.execute(
                    "DELETE FROM dirs WHERE path = ?1 OR (path > ?1 || '/' AND path < ?1 || '0')",
                    [path],
                )?;
            }
            CacheUpdate::File(path, known) => {
                let (dir, name) = split(path);
                single.entry(dir).or_default().push((name, *known));
            }
            CacheUpdate::Rules(rules) => crate::store::index::set_meta(conn, RULES_KEY, rules)?,
        }
    }
    let mut put =
        conn.prepare_cached("INSERT OR REPLACE INTO dirs (path, state) VALUES (?1, ?2)")?;
    let mut delete = conn.prepare_cached("DELETE FROM dirs WHERE path = ?1")?;
    for (path, state) in &dirs {
        match state {
            Some(state) => put.execute(params![path, state])?,
            None => delete.execute([path])?,
        };
    }
    // Without a row for the root the cache is empty, and stays so until a scan
    // has read everything: a few rows would look like the whole tree.
    let mut exists = conn.prepare_cached("SELECT 1 FROM dirs WHERE path = ?1")?;
    if (!single.is_empty() || !dirs.is_empty()) && !exists.exists([""])? {
        return Ok(());
    }
    let mut parents: BTreeSet<&str> = BTreeSet::new();
    for (dir, files) in single {
        let mut state = load_dir(conn, dir)?.unwrap_or_default();
        for (name, known) in files {
            state.set_file(name, known);
        }
        put.execute(params![dir, state.encode()])?;
        parents.insert(dir);
    }
    parents.extend(dirs.iter().filter(|(_, s)| s.is_some()).map(|(p, _)| *p));
    // Every directory's parent has a row too, if only one that says "list me".
    let mut checked: BTreeSet<&str> = BTreeSet::new();
    for dir in parents {
        let mut dir = dir;
        while !dir.is_empty() {
            dir = split(dir).0;
            if !checked.insert(dir) {
                break;
            }
            if !exists.exists([dir])? {
                put.execute(params![dir, DirState::default().encode()])?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(n: i64) -> FileStat {
        FileStat {
            mtime_ns: 1_700_000_000_000_000_000 + n,
            ctime_ns: 1_700_000_000_000_000_000 + n / 2 * 2,
            size: (n * 1000) as u64,
            ino: 5_000_000_000 - n as u64 * 3,
        }
    }

    fn sample() -> DirState {
        DirState {
            listed: Some(stat(7)),
            nested: false,
            ignores: [None, Some(UNKNOWN), Some(stat(3))],
            oversized: vec!["big.bin".into(), "größer".into()],
            files: (0..5)
                .map(|i| KnownFile {
                    name: format!("file{i}.rs"),
                    stat: (i != 2).then(|| stat(i)),
                })
                .collect(),
        }
    }

    #[test]
    fn round_trips() {
        for state in [
            sample(),
            DirState::default(),
            DirState {
                nested: true,
                listed: Some(stat(1)),
                ..Default::default()
            },
        ] {
            let bytes = state.encode();
            assert_eq!(DirState::decode(&bytes).unwrap(), state);
        }
    }

    #[test]
    fn damage_is_an_error_not_a_panic() {
        let bytes = sample().encode();
        for cut in 0..bytes.len() {
            let _ = DirState::decode(&bytes[..cut]);
        }
        assert!(DirState::decode(&[]).is_err());
        assert!(DirState::decode(&[LISTED, 1, 2]).is_err());
    }

    #[test]
    fn single_files_update_their_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = crate::store::index::connect(tmp.path()).unwrap();
        let update = [CacheUpdate::File("a/b/c.rs".into(), Some(Some(stat(1))))];
        // An empty cache stays empty.
        apply(&conn, &update).unwrap();
        assert!(load(&conn).unwrap().is_empty());
        assert!(is_empty(&conn).unwrap());

        let root = CacheUpdate::Dir(String::new(), Some(sample().encode()));
        apply(&conn, &[root]).unwrap();
        apply(&conn, &update).unwrap();
        let paths: Vec<String> = load(&conn).unwrap().into_iter().map(|r| r.0).collect();
        assert_eq!(paths, ["", "a", "a/b"]);
        assert!(!is_empty(&conn).unwrap());
        assert_eq!(file(&conn, "a/b/c.rs").unwrap(), Some(Some(stat(1))));
        assert_eq!(file(&conn, "a/b/d.rs").unwrap(), None);
        assert_eq!(file(&conn, "file2.rs").unwrap(), Some(None));
        assert_eq!(count_files(&conn).unwrap(), 6);

        apply(&conn, &[CacheUpdate::File("a-b/x".into(), Some(None))]).unwrap();
        apply(&conn, &[CacheUpdate::Below("a".into())]).unwrap();
        let paths: Vec<String> = load(&conn).unwrap().into_iter().map(|r| r.0).collect();
        assert_eq!(paths, ["", "a-b"]);

        apply(&conn, &[CacheUpdate::File("file1.rs".into(), None)]).unwrap();
        assert_eq!(file(&conn, "file1.rs").unwrap(), None);
        apply(&conn, &[CacheUpdate::Clear]).unwrap();
        assert!(load(&conn).unwrap().is_empty());
    }
}

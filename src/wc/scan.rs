//! Finding what changed in the working tree without reading it all.
//!
//! The cache (`state`) remembers every directory and file as last seen. A scan
//! first checks each known directory on several threads: its own stat, then the
//! stat of each recorded file in it. A directory whose stat is unchanged has the
//! same entries as before, so it need not be listed, nor its ignored files
//! looked at. Only directories that did change are listed again, and only files
//! whose stat changed are read.

use super::dir::{self, Dir, FileStat, FsTraits, Stamp, mode_of};
use super::rules::{Chain, IGNORE_FILES, Level, Oracle, Rules, git_configs, is_off_limits};
use super::state::{self, CacheUpdate, DirState, DirView, IgnoreStats, KnownFile, UNKNOWN};
use crate::error::Result;
use crate::store::ledger::{self, EventMeta, FileChange};
use crate::store::lock::WriteLock;
use crate::store::odb::{self, Entry, MODE_EXEC, MODE_FILE, MODE_LINK, PACK_ABOVE, join};
use crate::store::{Store, index, maintain};
use crate::threads;
use gix::ObjectId;
use gix::bstr::ByteSlice;
use rustix::fs::{FileType, Stat};
use std::collections::{BTreeMap, HashSet};
use std::ffi::CStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Instant;

/// Up to this many files are read on the calling thread.
const FEW: usize = 32;

/// The stat of one path, None if nothing is there. Does not look through links:
/// what is behind one is recorded as the link only.
pub fn look_up(root: &Dir, rel: &str) -> std::io::Result<Option<Stat>> {
    let (dir, name) = state::split(rel);
    match root.walk(dir).and_then(|dir| dir.stat_at(&cstring(name))) {
        Ok(st) => Ok(Some(st)),
        Err(e) if dir::is_gone(e) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Stores what a file holds now.
pub fn store_file(store: &Store, odb: &odb::Odb, rel: &str, mode: u32) -> Result<Entry> {
    let content = read_recorded(&store.root.join(rel), mode == MODE_LINK)?;
    let oid = odb.write_blob(&content)?;
    Ok(Entry { oid, mode })
}

/// Reads the bytes vibesnap stores for a path: file content, or a symlink's target.
pub fn read_recorded(path: &Path, is_link: bool) -> std::io::Result<Vec<u8>> {
    if is_link {
        Ok(fs::read_link(path)?.as_os_str().as_bytes().to_vec())
    } else {
        fs::read(path)
    }
}

/// What a scan found.
pub struct ScanResult {
    /// The tree the changes are relative to: the last indexed event's.
    pub base: ObjectId,
    pub changes: Vec<FileChange>,
    /// What to write to the cache once `changes` are recorded.
    pub cache: Vec<CacheUpdate>,
    pub files: usize,
    /// Files that could not be read; their recorded state may be stale.
    pub unreadable: Vec<String>,
}

/// How a scan works.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanMode {
    /// Store new content, not just hash it.
    pub write: bool,
    /// List every directory, even if it looks unchanged. For commands that are
    /// about to overwrite files.
    pub thorough: bool,
}

/// Compares the working tree with the last indexed event. Paths in `skip` are
/// left out entirely (their change belongs to a pending tool call).
pub fn scan(store: &Store, skip: &HashSet<String>, mode: ScanMode) -> Result<ScanResult> {
    let trace = Trace::new();
    let (base, known, rules_before) = {
        // The cache rows and the event they describe have to be from one moment.
        let tx = store.db.unchecked_transaction()?;
        let base = index::head(&tx)?.map_or_else(odb::empty_tree, |h| h.tree);
        (base, state::load(&tx)?, state::rules(&tx)?)
    };
    let root = Dir::root(&store.root)?;
    let mut scan = Scan {
        store,
        skip,
        mode,
        base,
        rules_before,
        tree: Tree {
            path: store.root.clone(),
            traits: FsTraits::of(&root)?,
            root,
            rules: Rules::load(&store.config, store.git()),
            known,
        },
        trace,
    };
    scan.trace.step("loaded");
    match scan.run() {
        // Perhaps rows that cannot be decoded: start over from the ledger.
        Err(_) if !scan.tree.known.is_empty() => {
            scan.tree.known.clear();
            let mut result = scan.run()?;
            result.cache.insert(0, CacheUpdate::Clear);
            Ok(result)
        }
        result => result,
    }
}

/// Prints how long each step took when `VIBESNAP_TRACE` is set.
struct Trace(Option<Instant>);

impl Trace {
    fn new() -> Trace {
        Trace(std::env::var_os("VIBESNAP_TRACE").map(|_| Instant::now()))
    }

    fn step(&self, what: &str) {
        if let Some(start) = self.0 {
            eprintln!("trace: {what} {:?}", start.elapsed());
        }
    }
}

struct Scan<'a> {
    store: &'a Store,
    skip: &'a HashSet<String>,
    mode: ScanMode,
    /// The git tree the cache describes.
    base: ObjectId,
    rules_before: Option<String>,
    tree: Tree,
    trace: Trace,
}

/// The working tree and what is known about it, for all threads.
struct Tree {
    path: PathBuf,
    root: Dir,
    traits: FsTraits,
    rules: Rules,
    /// Encoded `DirState`s, sorted by path. Empty: nothing is known, and the
    /// working tree is compared with `Scan::base` itself.
    known: Vec<(String, Vec<u8>)>,
}

/// What a look at a known directory showed.
enum Check {
    /// Nothing was added or removed. Holds the files whose stat is new, and how
    /// many files there are.
    Same(Vec<Found>, usize),
    List,
    Gone,
    Unreadable,
}

/// A recordable file as it is now.
struct Found {
    name: String,
    stat: FileStat,
    mode: u32,
}

/// A file whose content has to be read.
struct Candidate {
    /// Index of its directory in `Plan::dirs`.
    dir: usize,
    path: String,
    found: Found,
    known: bool,
}

/// The work left after looking at all directories.
#[derive(Default)]
struct Plan {
    /// Directories whose row changes. The files in `read` are still missing.
    dirs: Vec<(String, DirState)>,
    gone_dirs: Vec<String>,
    read: Vec<Candidate>,
    removed: Vec<String>,
    unreadable: Vec<String>,
    files: usize,
}

const IGNORE_NAMES: [&CStr; IGNORE_FILES.len()] = [c".vibeignore", c".ignore", c".gitignore"];

/// The directories above `path`, nearest first, ending with the root ("").
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    let mut rest = (!path.is_empty()).then_some(path);
    std::iter::from_fn(move || {
        let dir = state::split(rest?).0;
        rest = (!dir.is_empty()).then_some(dir);
        Some(dir)
    })
}

impl Tree {
    /// Looks at a known directory and the files recorded in it.
    fn check(&self, path: &str, bytes: &[u8]) -> Result<Check> {
        let known = DirView::new(bytes)?;
        let dir = match self.root.peek(path) {
            Ok(dir) => dir,
            Err(e) if dir::is_gone(e) => return Ok(Check::Gone),
            Err(_) => return Ok(Check::Unreadable),
        };
        let Ok(stat) = dir.stat() else {
            return Ok(Check::Unreadable);
        };
        if known.listed != Some(FileStat::new(&stat)) || !self.traits.same_device(&stat) {
            return Ok(Check::List);
        }
        for (stat, name) in known.ignores.iter().zip(IGNORE_NAMES) {
            if let Some(stat) = stat
                && !dir
                    .target_at(name)
                    .is_ok_and(|s| FileStat::new(&s) == *stat)
            {
                return Ok(Check::List);
            }
        }
        for name in &known.oversized {
            let still = dir
                .stat_at(name)
                .is_ok_and(|s| mode_of(&s).is_some_and(|mode| self.too_large(&s, mode)));
            if !still {
                return Ok(Check::List);
            }
        }
        let mut count = 0;
        let mut changed = Vec::new();
        for file in known.files() {
            let file = file?;
            count += 1;
            let st = match dir.stat_at(file.name) {
                Ok(st) => st,
                Err(e) if dir::is_gone(e) => return Ok(Check::List),
                Err(_) => return Ok(Check::Unreadable),
            };
            let stat = FileStat::new(&st);
            if file.stat == Some(stat) {
                continue;
            }
            match mode_of(&st).filter(|&mode| !self.too_large(&st, mode)) {
                Some(mode) => changed.push(Found {
                    name: state::text(file.name)?.to_string(),
                    stat,
                    mode,
                }),
                None => return Ok(Check::List),
            }
        }
        Ok(Check::Same(changed, count))
    }

    fn too_large(&self, st: &Stat, mode: u32) -> bool {
        mode != MODE_LINK && FileStat::new(st).size > self.rules.max_size
    }

    fn known_index(&self, path: &str) -> Option<usize> {
        self.known
            .binary_search_by(|(p, _)| p.as_str().cmp(path))
            .ok()
    }
}

impl Scan<'_> {
    fn run(&self) -> Result<ScanResult> {
        let tree = &self.tree;
        let stamp = tree.traits.stamp(&self.store.vibe)?;
        let same_rules = self.rules_before.as_ref() == Some(&self.tree.rules.fingerprint);
        let list_all = self.tree.known.is_empty()
            || self.mode.thorough
            || !same_rules
            || !self.tree.traits.local;
        let (checks, jobs) = if list_all {
            let root = Job {
                path: String::new(),
                up: None,
                secret: None,
                deep: true,
            };
            (None, vec![root])
        } else {
            let checks = threads::map(&tree.known, 48, |(path, bytes)| tree.check(path, bytes))?
                .into_iter()
                .collect::<Result<Vec<_>>>()?;
            self.trace.step("checked");
            let jobs = self.jobs(&checks);
            (Some(checks), jobs)
        };
        let walk = Walk::new(tree, stamp).run(jobs);
        self.trace.step("listed");
        let plan = self.plan(checks, walk)?;
        let mut result = self.finish(plan, stamp)?;
        if !same_rules {
            let rules = self.tree.rules.fingerprint.clone();
            result.cache.push(CacheUpdate::Rules(rules));
        }
        self.trace.step("compared");
        Ok(result)
    }

    /// The directories to list, with the ignore files that apply to them.
    fn jobs(&self, checks: &[Check]) -> Vec<Job> {
        let mut jobs = Vec::new();
        let mut oracle = None;
        for ((path, _), check) in self.tree.known.iter().zip(checks) {
            if !matches!(check, Check::List) {
                continue;
            }
            // Below a directory that is gone, the path may lead somewhere else.
            let lost = ancestors(path).any(|dir| {
                self.tree
                    .known_index(dir)
                    .is_none_or(|i| matches!(checks[i], Check::Gone | Check::Unreadable))
            });
            if lost {
                continue;
            }
            let mut up = None;
            if !path.is_empty() {
                let oracle = oracle.get_or_insert_with(|| new_oracle(self.store));
                match oracle.chain_of(state::split(path).0) {
                    Some(chain) => up = chain,
                    // Left out by now: something changed further up, and the
                    // listing of that directory settles it.
                    None => continue,
                }
            }
            jobs.push(Job {
                secret: self.tree.rules.secrets.of_dir(path),
                path: path.clone(),
                up,
                deep: false,
            });
        }
        jobs
    }

    /// Works out which files to read and which are gone.
    fn plan(&self, checks: Option<Vec<Check>>, walk: WalkResult) -> Result<Plan> {
        let mut plan = Plan::default();
        let WalkResult {
            mut listed,
            unreadable,
        } = walk;
        // A directory can be listed twice: for itself, and by the deep listing
        // after an ignore file further up changed, which goes first.
        listed.sort_by(|a, b| a.path.cmp(&b.path).then(b.deep.cmp(&a.deep)));
        listed.dedup_by(|b, a| a.path == b.path);
        let find = |path: &str| listed.binary_search_by(|l| l.path.as_str().cmp(path)).ok();

        // Go through known and listed directories together. Parents sort before
        // what is in them, so it is settled by then whether they still count: a
        // directory may have been listed although one further up is ignored now.
        let mut checks = checks.map(|c| c.into_iter());
        let mut alive = vec![false; self.tree.known.len()];
        let mut counts = vec![false; listed.len()];
        let mut known = self.tree.known.iter().enumerate().peekable();
        let mut next = 0;
        loop {
            let new = listed.get(next).map(|l| l.path.as_str());
            let old = known.next_if(|(_, (path, _))| new.is_none_or(|new| path.as_str() <= new));
            let Some(path) = old.map(|(_, (path, _))| path.as_str()).or(new) else {
                break;
            };
            let here = (new == Some(path)).then_some(next);
            next += usize::from(here.is_some());
            let (parent, name) = state::split(path);
            let reached = path.is_empty()
                || match find(parent) {
                    Some(p) => {
                        let up = &listed[p];
                        counts[p] && up.subdirs.contains(name) && (!up.deep || here.is_some())
                    }
                    None => self.tree.known_index(parent).is_some_and(|p| alive[p]),
                };
            if let Some(here) = here {
                counts[here] = reached;
            }
            let Some((i, (_, bytes))) = old else { continue };
            let check = checks.as_mut().and_then(Iterator::next);
            let hidden = matches!(check, Some(Check::Unreadable))
                || unreadable.contains(path)
                || (!unreadable.is_empty() && ancestors(path).any(|d| unreadable.contains(d)));
            if hidden {
                // What is in there stays as recorded.
                alive[i] = true;
                let known = DirState::decode(bytes)?;
                plan.files += known.files.len();
                let files = known.files.iter().map(|f| join(path, &f.name));
                plan.unreadable.extend(files);
                continue;
            }
            match check {
                _ if reached && here.is_some() => alive[i] = true, // compared below
                Some(Check::Same(changed, count)) if reached => {
                    alive[i] = true;
                    plan.files += count;
                    if !changed.is_empty() {
                        self.reread(&mut plan, path, bytes, changed)?;
                    }
                }
                _ => self.lose(&mut plan, path, bytes)?,
            }
        }
        for (l, counts) in listed.into_iter().zip(counts) {
            if !counts {
                continue;
            }
            let known = match self.tree.known_index(&l.path) {
                Some(i) if alive[i] => DirState::decode(&self.tree.known[i].1)?,
                _ => DirState::default(),
            };
            self.compare(&mut plan, l, known);
        }
        for path in unreadable {
            if self.tree.known_index(&path).is_none() {
                // Try again next time.
                plan.dirs.push((path.clone(), DirState::default()));
            }
            plan.unreadable.push(path);
        }
        Ok(plan)
    }

    /// Everything recorded in a directory that is not there any more.
    fn lose(&self, plan: &mut Plan, path: &str, bytes: &[u8]) -> Result<()> {
        let mut state = DirState::default();
        for file in DirState::decode(bytes)?.files {
            self.missing(plan, &mut state, path, file);
        }
        if state.files.is_empty() {
            plan.gone_dirs.push(path.to_string());
        } else {
            plan.dirs.push((path.to_string(), state));
        }
        Ok(())
    }

    fn missing(&self, plan: &mut Plan, state: &mut DirState, dir: &str, file: KnownFile) {
        let path = join(dir, &file.name);
        if self.skip.contains(&path) {
            state.files.push(KnownFile { stat: None, ..file });
        } else {
            plan.removed.push(path);
        }
    }

    /// Some files of a directory have a new stat.
    fn reread(&self, plan: &mut Plan, path: &str, bytes: &[u8], changed: Vec<Found>) -> Result<()> {
        let mut state = DirState::decode(bytes)?;
        let dir = plan.dirs.len();
        let before = plan.read.len();
        for found in changed {
            let full = join(path, &found.name);
            if !self.skip.contains(&full) {
                state.set_file(&found.name, None);
                plan.read.push(Candidate {
                    dir,
                    path: full,
                    found,
                    known: true,
                });
            }
        }
        if plan.read.len() > before {
            plan.dirs.push((path.to_string(), state));
        }
        Ok(())
    }

    /// Compares a listed directory with what was known about it.
    fn compare(&self, plan: &mut Plan, listed: Listed, known: DirState) {
        let Listed {
            path,
            mut state,
            files,
            ..
        } = listed;
        plan.files += files.len();
        let dir = plan.dirs.len();
        let mut known = known.files.into_iter().peekable();
        for found in files {
            while let Some(gone) = known.next_if(|k| k.name < found.name) {
                self.missing(plan, &mut state, &path, gone);
            }
            let old = known.next_if(|k| k.name == found.name);
            let full = join(&path, &found.name);
            if self.skip.contains(&full) {
                match old {
                    Some(old) => state.files.push(old),
                    None => state.listed = None,
                }
                continue;
            }
            match old {
                Some(old) if old.stat == Some(found.stat) => state.files.push(old),
                old => plan.read.push(Candidate {
                    dir,
                    path: full,
                    found,
                    known: old.is_some(),
                }),
            }
        }
        for gone in known {
            self.missing(plan, &mut state, &path, gone);
        }
        plan.dirs.push((path, state));
    }

    /// Reads the files that need it, and puts together the changes and the new
    /// cache rows.
    fn finish(&self, plan: Plan, stamp: Stamp) -> Result<ScanResult> {
        let Plan {
            mut dirs,
            gone_dirs,
            read,
            removed,
            mut unreadable,
            files,
        } = plan;
        let entries = self.read_files(&read)?;
        self.trace.step("read");
        // With nothing known, look at the whole recorded tree. Otherwise only
        // look up the paths in question.
        let all = if self.tree.known.is_empty() && self.base != odb::empty_tree() {
            Some(self.store.odb()?.flatten(self.base)?)
        } else {
            None
        };
        let before = |path: &str| -> Result<Option<Entry>> {
            match &all {
                Some(all) => Ok(all.get(path).copied()),
                None if self.base == odb::empty_tree() => Ok(None),
                None => self.store.odb()?.entry_at(self.base, path),
            }
        };
        let mut changes = Vec::new();
        let mut seen = HashSet::new();
        for (file, entry) in read.into_iter().zip(entries) {
            let state = &mut dirs[file.dir].1;
            let before = before(&file.path)?;
            let keep = |stat| {
                state.files.push(KnownFile {
                    name: file.found.name,
                    stat,
                })
            };
            if all.is_some() {
                seen.insert(file.path.clone());
            }
            match entry {
                Some(entry) => {
                    keep((!stamp.is_racy(&file.found.stat)).then_some(file.found.stat));
                    if before != Some(entry) {
                        changes.push(FileChange {
                            path: file.path,
                            before,
                            after: Some(entry),
                        });
                    }
                }
                None => {
                    if file.known || before.is_some() {
                        keep(None);
                    } else {
                        state.listed = None;
                    }
                    unreadable.push(file.path);
                }
            }
        }
        for path in removed {
            if let Some(entry) = before(&path)? {
                changes.push(FileChange {
                    path,
                    before: Some(entry),
                    after: None,
                });
            }
        }

        let mut cache = Vec::new();
        for path in gone_dirs {
            cache.push(CacheUpdate::Dir(path, None));
        }
        for (path, mut state) in dirs {
            state.files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            let bytes = state.encode();
            let same = self
                .tree
                .known_index(&path)
                .is_some_and(|i| self.tree.known[i].1 == bytes);
            if !same {
                cache.push(CacheUpdate::Dir(path, Some(bytes)));
            }
        }
        let closed: HashSet<String> = unreadable.iter().cloned().collect();
        for (path, entry) in all.into_iter().flatten() {
            if seen.contains(&path) {
                continue;
            }
            let hidden = !closed.is_empty() && ancestors(&path).any(|dir| closed.contains(dir));
            if hidden || self.skip.contains(&path) {
                cache.push(CacheUpdate::File(path.clone(), Some(None)));
                if hidden {
                    unreadable.push(path);
                }
            } else {
                changes.push(FileChange {
                    path,
                    before: Some(entry),
                    after: None,
                });
            }
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(ScanResult {
            base: self.base,
            changes,
            cache,
            files,
            unreadable,
        })
    }

    /// Reads and hashes files, and stores what is new. None: unreadable.
    fn read_files(&self, files: &[Candidate]) -> Result<Vec<Option<Entry>>> {
        let root = self.tree.path.as_path();
        let content = |file: &Candidate| {
            read_recorded(&root.join(&file.path), file.found.mode == MODE_LINK).ok()
        };
        let entry = |file: &Candidate, oid| Entry {
            oid,
            mode: file.found.mode,
        };
        if files.len() <= FEW {
            return files
                .iter()
                .map(|file| match content(file) {
                    Some(data) if self.mode.write => {
                        Ok(Some(entry(file, self.store.odb()?.write_blob(&data)?)))
                    }
                    Some(data) => Ok(Some(entry(file, odb::blob_id(&data)?))),
                    None => Ok(None),
                })
                .collect();
        }
        let write = self.mode.write;
        let git_index = self.git_index(files);
        let store = self.store.odb()?;
        let handle = store.handle();
        let pack = match write && files.len() > PACK_ABOVE {
            true => Some(store.new_pack()?),
            false => None,
        };
        let entries = threads::map_with(
            files,
            16,
            || Ok((handle.open(), pack.as_ref().map(|p| p.buffer()))),
            |(odb, buffer), file| {
                // Files git already hashed need not be read.
                if let Some(index) = &git_index
                    && let Some(known) = index.entry(file)
                    && odb.seems_stored(known.oid)
                {
                    return Ok(Some(known));
                }
                let Some(data) = content(file) else {
                    return Ok(None);
                };
                let oid = odb::blob_id(&data)?;
                if write && !odb.seems_stored(oid) {
                    match buffer {
                        Some(buffer) => buffer.add(gix::objs::Kind::Blob, oid, &data)?,
                        None => odb.write_loose(gix::objs::Kind::Blob, &data, oid)?,
                    }
                }
                Ok(Some(entry(file, oid)))
            },
            |(_, buffer)| buffer.map_or(Ok(()), |mut b| b.flush()),
        )?
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
        if let Some(pack) = pack {
            pack.finish(false)?;
            store.packed()?;
            maintain::note_quick_pack(self.store)?;
        }
        Ok(entries)
    }

    /// The project's git index, if its blob IDs equal the bytes on disk.
    /// Line-ending conversion, clean filters (git-lfs) and other attributes make
    /// git store something else, and then every file is read. Errs on the side
    /// of reading: that is only slower.
    fn git_index(&self, files: &[Candidate]) -> Option<GitIndex> {
        const ATTRIBUTES: &str = ".gitattributes";
        let git = self.store.git().filter(|g| g.sha1)?;
        let attributes = files.iter().any(|f| f.found.name == ATTRIBUTES)
            || self
                .tree
                .known
                .iter()
                .any(|(_, bytes)| bytes.contains_str(ATTRIBUTES))
            || git.common_dir.join("info").join("attributes").exists();
        if attributes || git_configs(Some(git)).iter().any(|p| may_convert(p)) {
            return None;
        }
        let path = git.index_file();
        let mtime_ns = FileStat::of(&fs::metadata(&path).ok()?).mtime_ns;
        let file = gix::index::File::at(&path, gix::hash::Kind::Sha1, true, Default::default());
        let file = file.ok()?;
        let tracked = file
            .entries()
            .iter()
            .any(|e| e.path(&file).ends_with(ATTRIBUTES.as_bytes()));
        (!tracked).then_some(GitIndex { file, mtime_ns })
    }
}

/// True if a git configuration file might make git store something other than
/// the bytes on disk.
fn may_convert(config: &Path) -> bool {
    let text = fs::read_to_string(config)
        .unwrap_or_default()
        .to_lowercase();
    // Filter drivers (git-lfs adds one globally) only apply through attributes,
    // which are checked separately. Includes could set anything: be careful.
    text.contains("[include")
        || text.lines().any(|line| {
            let line: String = line
                .split(['#', ';'])
                .next()
                .unwrap_or("")
                .replace([' ', '\t'], "");
            (line.starts_with("autocrlf=") && !line.ends_with("=false"))
                || line.starts_with("eol=")
                || line.starts_with("attributesfile=")
        })
}

struct GitIndex {
    file: gix::index::File,
    mtime_ns: i64,
}

impl GitIndex {
    /// The blob git has for a file, if git would consider the file unchanged.
    fn entry(&self, file: &Candidate) -> Option<Entry> {
        use gix::index::entry::{Mode, Stage};
        let entry = self
            .file
            .entry_by_path_and_stage(file.path.as_bytes().as_bstr(), Stage::Unconflicted)?;
        let mode = match entry.mode {
            Mode::FILE => MODE_FILE,
            Mode::FILE_EXECUTABLE => MODE_EXEC,
            Mode::SYMLINK => MODE_LINK,
            _ => return None,
        };
        let ns = |secs: u32, nsecs: u32| i64::from(secs) * 1_000_000_000 + i64::from(nsecs);
        let (now, then) = (&file.found.stat, &entry.stat);
        let mtime_ns = ns(then.mtime.secs, then.mtime.nsecs);
        // Not older than the index itself: racily clean in git's own terms.
        let clean = mtime_ns < self.mtime_ns
            && mtime_ns == now.mtime_ns
            && ns(then.ctime.secs, then.ctime.nsecs) == now.ctime_ns
            && then.size == now.size as u32
            && then.ino == now.ino as u32
            && mode == file.found.mode;
        clean.then_some(Entry {
            oid: entry.id,
            mode,
        })
    }
}

/// A directory to list.
struct Job {
    path: String,
    /// The ignore files of the directories above.
    up: Chain,
    /// What the secret patterns say about the directory.
    secret: Option<bool>,
    /// List everything below it, not only directories that are new.
    deep: bool,
}

/// A directory as listed now.
struct Listed {
    path: String,
    /// Without `files`: those are compared first.
    state: DirState,
    /// Sorted by name.
    files: Vec<Found>,
    subdirs: HashSet<String>,
    deep: bool,
}

#[derive(Default)]
struct WalkResult {
    listed: Vec<Listed>,
    unreadable: HashSet<String>,
}

/// Lists directories on several threads. Each works depth first on its own
/// stack and gives away half of it when another thread has run out.
struct Walk<'a> {
    tree: &'a Tree,
    stamp: Stamp,
    shared: Mutex<Shared>,
    wake: Condvar,
    waiting: AtomicUsize,
}

#[derive(Default)]
struct Shared {
    jobs: Vec<Job>,
    /// Threads with a job. When there are none left, the walk is over.
    busy: usize,
}

impl<'a> Walk<'a> {
    fn new(tree: &'a Tree, stamp: Stamp) -> Walk<'a> {
        Walk {
            tree,
            stamp,
            shared: Mutex::default(),
            wake: Condvar::new(),
            waiting: AtomicUsize::new(0),
        }
    }

    fn run(self, mut jobs: Vec<Job>) -> WalkResult {
        let mut out = WalkResult::default();
        while let Some(job) = jobs.pop() {
            self.list(job, &mut jobs, &mut out);
            if jobs.len() >= 8 && threads::count() > 1 {
                break;
            }
        }
        if jobs.is_empty() {
            return out;
        }
        self.shared.lock().unwrap().jobs = jobs;
        std::thread::scope(|scope| {
            let others: Vec<_> = (1..threads::count())
                .map(|_| scope.spawn(|| self.work()))
                .collect();
            let own = self.work();
            let parts = others
                .into_iter()
                .map(|t| t.join().expect("walker thread"))
                .chain([own]);
            for part in parts {
                out.listed.extend(part.listed);
                out.unreadable.extend(part.unreadable);
            }
        });
        out
    }

    fn work(&self) -> WalkResult {
        let mut out = WalkResult::default();
        let mut stack = Vec::new();
        let mut busy = false;
        loop {
            let job = match stack.pop() {
                Some(job) => job,
                None => match self.take(busy) {
                    Some(job) => job,
                    None => return out,
                },
            };
            busy = true;
            self.list(job, &mut stack, &mut out);
            if stack.len() > 1 && self.waiting.load(Ordering::Relaxed) > 0 {
                let half = stack.len() / 2;
                self.shared.lock().unwrap().jobs.extend(stack.drain(..half));
                self.wake.notify_all();
            }
        }
    }

    fn take(&self, was_busy: bool) -> Option<Job> {
        let mut shared = self.shared.lock().unwrap();
        shared.busy -= usize::from(was_busy);
        loop {
            if let Some(job) = shared.jobs.pop() {
                shared.busy += 1;
                return Some(job);
            }
            if shared.busy == 0 {
                self.wake.notify_all();
                return None;
            }
            self.waiting.fetch_add(1, Ordering::Relaxed);
            shared = self.wake.wait(shared).unwrap();
            self.waiting.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn list(&self, job: Job, next: &mut Vec<Job>, out: &mut WalkResult) {
        match self.try_list(&job, next) {
            Ok(listed) => out.listed.push(listed),
            Err(e) if dir::is_gone(e) => {}
            Err(_) => {
                out.unreadable.insert(job.path);
            }
        }
    }

    fn try_list(&self, job: &Job, next: &mut Vec<Job>) -> rustix::io::Result<Listed> {
        let tree = self.tree;
        let rel = job.path.as_str();
        let dir = tree.root.read(rel)?;
        // Before the entries, so that a later change shows.
        let st = dir.stat()?;
        let stat = FileStat::new(&st);
        let entries = dir.entries()?;
        let settled = tree.traits.same_device(&st) && !self.stamp.is_racy(&stat);
        let mut listed = Listed {
            path: job.path.clone(),
            state: DirState {
                listed: settled.then_some(stat),
                ..Default::default()
            },
            files: Vec::new(),
            subdirs: HashSet::new(),
            deep: job.deep,
        };
        if !rel.is_empty() && entries.iter().any(|(name, _)| name.as_c_str() == c".git") {
            listed.state.nested = true;
            return Ok(listed);
        }

        let mut present = Vec::new();
        let mut ignores = IgnoreStats::default();
        for (i, name) in IGNORE_NAMES.into_iter().enumerate() {
            if !entries.iter().any(|(n, _)| n.as_c_str() == name) {
                continue;
            }
            // UNKNOWN: look again next time. Also for a link to nowhere, whose
            // target may appear.
            let stat = dir.target_at(name).map(|st| FileStat::new(&st));
            ignores[i] = Some(match stat {
                Ok(stat) if !self.stamp.is_racy(&stat) => stat,
                _ => UNKNOWN,
            });
            present.push(i);
        }
        listed.state.ignores = ignores;
        // Other ignore rules than last time: everything below may differ.
        let known = tree.known_index(rel).map(|i| &tree.known[i].1);
        listed.deep |= !known
            .and_then(|bytes| DirView::new(bytes).ok())
            .is_some_and(|known| known.ignores == ignores && !ignores.contains(&Some(UNKNOWN)));
        let chain = Level::read(&tree.path.join(rel), rel, &present, job.up.clone());

        for (name, kind) in entries {
            let Ok(name) = name.into_string() else {
                continue;
            };
            let path = join(rel, &name);
            if is_off_limits(&path, &name) {
                continue;
            }
            let mut st = None;
            let kind = match kind {
                FileType::Unknown => {
                    let Ok(found) = dir.stat_at(&cstring(&name)) else {
                        listed.state.listed = None;
                        continue;
                    };
                    let kind = FileType::from_raw_mode(found.st_mode as _);
                    st = Some(found);
                    kind
                }
                kind => kind,
            };
            match kind {
                FileType::Directory => {
                    if tree.rules.ignored(&chain, &path, true) {
                        continue;
                    }
                    if listed.deep || tree.known_index(&path).is_none() {
                        next.push(Job {
                            secret: tree.rules.secrets.verdict(&path, true, job.secret),
                            path,
                            up: chain.clone(),
                            deep: listed.deep,
                        });
                    }
                    listed.subdirs.insert(name);
                }
                FileType::RegularFile | FileType::Symlink => {
                    let secret = tree.rules.secrets.verdict(&path, false, job.secret);
                    if secret == Some(true) || tree.rules.ignored(&chain, &path, false) {
                        continue;
                    }
                    let st = match st.map_or_else(|| dir.stat_at(&cstring(&name)), Ok) {
                        Ok(st) => st,
                        Err(e) if dir::is_gone(e) => {
                            listed.state.listed = None;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    match mode_of(&st) {
                        Some(mode) if tree.too_large(&st, mode) => {
                            listed.state.oversized.push(name);
                        }
                        Some(mode) => listed.files.push(Found {
                            name,
                            stat: FileStat::new(&st),
                            mode,
                        }),
                        // It just became something else.
                        None => listed.state.listed = None,
                    }
                }
                _ => {}
            }
        }
        listed.state.oversized.sort_unstable();
        listed.files.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(listed)
    }
}

fn cstring(name: &str) -> std::ffi::CString {
    std::ffi::CString::new(name).unwrap_or_default()
}

/// Records whatever changed since the last event as one event.
pub fn reconcile(store: &mut Store, lock: &WriteLock, meta: &EventMeta) -> Result<Option<i64>> {
    reconcile_as(store, lock, meta, false)
}

/// `reconcile`, optionally listing every directory.
pub fn reconcile_as(
    store: &mut Store,
    lock: &WriteLock,
    meta: &EventMeta,
    thorough: bool,
) -> Result<Option<i64>> {
    ledger::catch_up(store, lock)?;
    let skip = open_intent_paths(store)?;
    let mode = ScanMode {
        write: true,
        thorough,
    };
    let result = scan(store, &skip, mode)?;
    ledger::record(store, lock, meta, &result.changes, &result.cache)
}

/// Records everything, including files with an edit in flight, before a
/// command overwrites the working tree. Pending intents are dropped: what they
/// guarded is now recorded, and their PostToolUse simply records the result.
/// Returns the files that could not be read, which must not be overwritten.
pub fn reconcile_before_write(store: &mut Store, lock: &WriteLock) -> Result<HashSet<String>> {
    ledger::catch_up(store, lock)?;
    let mode = ScanMode {
        write: true,
        thorough: true,
    };
    let result = scan(store, &HashSet::new(), mode)?;
    let meta = EventMeta::cause("external", "external");
    ledger::record(store, lock, &meta, &result.changes, &result.cache)?;
    store.db.execute("DELETE FROM intents", [])?;
    Ok(result.unreadable.into_iter().collect())
}

/// Paths an edit tool is about to change. Intents older than ten minutes are
/// treated as abandoned (the tool was denied or the session died).
pub fn open_intent_paths(store: &Store) -> Result<HashSet<String>> {
    let cutoff = crate::fsutil::now_ns() - 600 * 1_000_000_000;
    let mut stmt = store
        .db
        .prepare_cached("SELECT path FROM intents WHERE opened_ns > ?1")?;
    let rows = stmt.query_map([cutoff], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Reads specific paths (relative to the root) and returns their changes against
/// the ledger, without scanning. Excluded paths are skipped; a path that no
/// longer exists is a deletion.
pub fn read_paths(
    store: &mut Store,
    lock: &WriteLock,
    paths: &[String],
) -> Result<(Vec<FileChange>, Vec<CacheUpdate>)> {
    let base = ledger::tip(store, lock)?.tree;
    let store = &*store;
    let root = Dir::root(&store.root)?;
    let stamp = FsTraits::of(&root)?.stamp(&store.vibe)?;
    let mut oracle = new_oracle(store);
    let odb = store.odb()?;
    let mut done = BTreeMap::new();
    for rel in paths {
        if done.contains_key(rel) {
            continue;
        }
        // The ignore rules already let through what is recorded.
        let known = state::file(&store.db, rel)?.is_some();
        let excluded = match known {
            true => oracle.is_withheld(rel),
            false => oracle.is_excluded(rel),
        };
        if excluded {
            continue;
        }
        // The next scan tries again what cannot be read now.
        let Ok(found) = look_up(&root, rel) else {
            continue;
        };
        let now = match found {
            Some(st) => {
                let Some(mode) = mode_of(&st) else { continue };
                let Ok(entry) = store_file(store, odb, rel, mode) else {
                    continue;
                };
                Some((FileStat::new(&st), entry))
            }
            None => None,
        };
        done.insert(rel.clone(), now);
    }
    let mut changes = Vec::new();
    let mut cache = Vec::new();
    for (path, now) in done {
        let before = odb.entry_at(base, &path)?;
        let after = now.map(|(_, entry)| entry);
        if before.is_some() || after.is_some() {
            let stat = now.map(|(stat, _)| (!stamp.is_racy(&stat)).then_some(stat));
            cache.push(CacheUpdate::File(path.clone(), stat));
        }
        if before != after {
            changes.push(FileChange {
                path,
                before,
                after,
            });
        }
    }
    Ok((changes, cache))
}

pub fn new_oracle(store: &Store) -> Oracle {
    Oracle::new(&store.root, &store.config, store.git())
}

/// Counts the files a scan of `root` would record, giving up above `max`.
pub fn count_files(root: &Path, config: &crate::config::Config, max: usize) -> usize {
    let git = crate::store::GitInfo::detect(root);
    let rules = Rules::load(config, git.as_ref());
    let Ok(top) = Dir::root(root) else {
        return 0;
    };
    let mut count = 0;
    let mut stack: Vec<(String, Chain)> = vec![(String::new(), None)];
    while let Some((rel, up)) = stack.pop() {
        let Ok(entries) = top.read(&rel).and_then(|dir| dir.entries()) else {
            continue;
        };
        if !rel.is_empty() && entries.iter().any(|(name, _)| name.as_c_str() == c".git") {
            continue;
        }
        let present: Vec<usize> = (0..IGNORE_NAMES.len())
            .filter(|&i| entries.iter().any(|(n, _)| n.as_c_str() == IGNORE_NAMES[i]))
            .collect();
        let chain = Level::read(&root.join(&rel), &rel, &present, up);
        for (name, kind) in entries {
            let Ok(name) = name.into_string() else {
                continue;
            };
            let path = join(&rel, &name);
            let is_dir = kind == FileType::Directory;
            if is_off_limits(&path, &name) || rules.ignored(&chain, &path, is_dir) {
                continue;
            }
            if is_dir {
                stack.push((path, chain.clone()));
            } else {
                count += 1;
                if count > max {
                    return count;
                }
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_up() {
        let up = |p| ancestors(p).collect::<Vec<_>>();
        assert_eq!(up("a/b/c"), ["a/b", "a", ""]);
        assert_eq!(up("a"), [""]);
        assert!(up("").is_empty());
    }
}

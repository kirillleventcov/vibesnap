//! The git object database in `.vibe`: blobs, trees, commits and refs, read and
//! written through gitoxide without opening a full repository.

use super::pack::{Compressor, PackWriter, is_sound, salvage};
use crate::error::{Result, git_err, msg};
use crate::fsutil::tmp_path;
use crate::paths::in_scope;
use gix::ObjectId;
use gix::objs::{Exists, Find, FindHeader, Kind};
use gix::odb::pack;
use gix::refs::transaction::{Change, PreviousValue, RefEdit, RefLog};
use std::cell::{OnceCell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

pub const LEDGER_REF: &str = "refs/vibesnap/ledger";
pub const LABELS_PREFIX: &str = "refs/vibesnap/labels/";

/// With more new objects than this, write one pack instead of loose files.
pub const PACK_ABOVE: usize = 64;

/// Loose objects are packed soon enough, so write them fast, like git does.
const LOOSE_LEVEL: i32 = 1;

const SHA1: gix::hash::Kind = gix::hash::Kind::Sha1;

/// Where damaged files go, in `.vibe`.
pub const DAMAGED_DIR: &str = "damaged";

/// What is wrong with the files of the object database.
#[derive(Debug, Default)]
pub struct Damage {
    /// Files that hold something else than their name says.
    pub broken: Vec<PathBuf>,
    /// Files that could not be read, which may be for the moment.
    pub unreadable: Vec<(PathBuf, std::io::Error)>,
}

impl Damage {
    fn note(&mut self, path: PathBuf, sound: std::io::Result<bool>) {
        match sound {
            Ok(true) => {}
            Ok(false) => self.broken.push(path),
            // Gone since the directory was listed.
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => self.unreadable.push((path, e)),
        }
    }
}

/// What a repair did.
#[derive(Debug, Default)]
pub struct Repair {
    /// Damaged files taken out of use.
    pub files: usize,
    /// Objects in damaged packs, and how many of them could be saved.
    pub objects: usize,
    pub saved: usize,
}

/// A file in a tree: its blob and git mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub oid: ObjectId,
    pub mode: u32,
}

pub const MODE_FILE: u32 = 0o100644;
pub const MODE_EXEC: u32 = 0o100755;
pub const MODE_LINK: u32 = 0o120000;
const MODE_TREE: u32 = 0o040000;

pub fn empty_tree() -> ObjectId {
    ObjectId::empty_tree(SHA1)
}

pub fn parse_oid(hex: &str) -> Result<ObjectId> {
    ObjectId::from_hex(hex.as_bytes()).map_err(|e| msg(format!("bad object id {hex}: {e}")))
}

fn object_id(kind: Kind, data: &[u8]) -> Result<ObjectId> {
    gix::objs::compute_hash(SHA1, kind, data).map_err(git_err)
}

pub fn blob_id(data: &[u8]) -> Result<ObjectId> {
    object_id(Kind::Blob, data)
}

/// One entry of a tree object.
#[derive(Debug, Clone)]
pub struct TreeEntry {
    pub name: String,
    pub mode: u32,
    pub oid: ObjectId,
}

impl TreeEntry {
    fn is_tree(&self) -> bool {
        is_tree_mode(self.mode)
    }

    fn file(&self) -> Option<Entry> {
        is_file_mode(self.mode).then(|| Entry {
            oid: self.oid,
            mode: normalize_mode(self.mode),
        })
    }
}

fn is_tree_mode(mode: u32) -> bool {
    mode & 0o170000 == MODE_TREE
}

fn is_file_mode(mode: u32) -> bool {
    matches!(mode, MODE_FILE | MODE_EXEC | MODE_LINK) || mode == 0o100664
}

fn normalize_mode(mode: u32) -> u32 {
    if mode == 0o100664 { MODE_FILE } else { mode }
}

pub struct CommitInfo {
    pub tree: ObjectId,
    pub parents: Vec<ObjectId>,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct TreeEdit {
    pub path: String,
    /// None removes the file.
    pub entry: Option<Entry>,
}

#[derive(Debug, Clone)]
pub struct TreeChange {
    pub path: String,
    pub before: Option<Entry>,
    pub after: Option<Entry>,
}

/// The object database and refs of `.vibe`.
pub struct Odb {
    vibe: PathBuf,
    /// Looks again for new packs when an object is missing, because `git repack`
    /// may move objects while a command runs.
    read: gix::odb::Handle,
    /// Never looks again. It answers "is this stored already?", where the usual
    /// answer is no and a wrong no only costs a second copy.
    probe: RefCell<gix::odb::Handle>,
    loose: gix::odb::loose::Store,
    /// Indexes of the packs in `.vibe` itself, not those borrowed from `.git`.
    own_packs: RefCell<Option<Rc<Vec<pack::index::File>>>>,
    borrows: bool,
    refs: OnceCell<gix::refs::file::Store>,
    trees: RefCell<HashMap<ObjectId, Rc<Vec<TreeEntry>>>>,
    deflate: RefCell<Option<Compressor>>,
}

fn open_handle(objects: &Path) -> Result<gix::odb::Handle> {
    Ok(cached(gix::odb::at(objects, SHA1)?))
}

/// Keeps the bases of deltas around, so reading a chain is not quadratic.
fn cached(mut handle: gix::odb::Handle) -> gix::odb::Handle {
    handle.set_pack_cache(|| {
        Box::new(pack::cache::lru::StaticLinkedList::<64>::new(
            16 * 1024 * 1024,
        ))
    });
    handle
}

/// Lets other threads open their own view of the database. The views share the
/// opened packs.
#[derive(Clone)]
pub struct OdbHandle {
    vibe: PathBuf,
    store: gix::parallel::OwnShared<gix::odb::Store>,
}

impl OdbHandle {
    pub fn open(&self) -> Odb {
        Odb::with_handle(self.vibe.clone(), cached(self.store.to_handle().into()))
    }
}

impl Odb {
    pub fn open(vibe: &Path) -> Result<Odb> {
        let read = open_handle(&vibe.join("objects"))?;
        Ok(Odb::with_handle(vibe.to_path_buf(), read))
    }

    fn with_handle(vibe: PathBuf, read: gix::odb::Handle) -> Odb {
        let objects = vibe.join("objects");
        let mut probe = read.clone();
        probe.refresh_never();
        Odb {
            borrows: objects.join("info").join("alternates").exists(),
            loose: gix::odb::loose::Store::at(objects, SHA1),
            read,
            probe: RefCell::new(probe),
            own_packs: RefCell::default(),
            refs: OnceCell::new(),
            trees: RefCell::default(),
            deflate: RefCell::default(),
            vibe,
        }
    }

    /// For opening views on other threads.
    pub fn handle(&self) -> OdbHandle {
        OdbHandle {
            vibe: self.vibe.clone(),
            store: self.read.store(),
        }
    }

    fn objects_dir(&self) -> PathBuf {
        self.vibe.join("objects")
    }

    /// Starts a pack for many objects. Call `packed` once it is finished.
    pub fn new_pack(&self) -> Result<PackWriter> {
        PackWriter::create(&self.objects_dir())
    }

    /// Notices packs added since the store was opened.
    pub fn packed(&self) -> Result<()> {
        *self.own_packs.borrow_mut() = None;
        let mut probe = open_handle(&self.objects_dir())?;
        probe.refresh_never();
        *self.probe.borrow_mut() = probe;
        Ok(())
    }

    // Objects

    fn find(&self, oid: ObjectId, buf: &mut Vec<u8>) -> Result<Kind> {
        if let Ok(Some(data)) = self.read.try_find(&oid, buf) {
            return Ok(data.kind);
        }
        // `vs maintain` or `vs gc` may have moved it to a new pack just now.
        let fresh = open_handle(&self.objects_dir())?;
        match fresh.try_find(&oid, buf) {
            Ok(Some(data)) => Ok(data.kind),
            Ok(None) => Err(git_err(format!("missing object {oid}"))),
            Err(e) => Err(git_err(format!("unreadable object {oid}: {e}"))),
        }
    }

    fn find_kind(&self, oid: ObjectId, want: Kind) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        let kind = self.find(oid, &mut buf)?;
        if kind != want {
            return Err(git_err(format!("object {oid} is a {kind}, not a {want}")));
        }
        Ok(buf)
    }

    /// Whether the object can be read, from `.vibe` or borrowed from `.git`.
    pub fn has_object(&self, oid: ObjectId) -> bool {
        self.probe.borrow().exists(&oid) || self.read.exists(&oid)
    }

    /// Like `has_object`, but does not look for packs that appeared since the
    /// store was opened. For checking many objects that may be missing.
    pub fn seems_stored(&self, oid: ObjectId) -> bool {
        self.probe.borrow().exists(&oid)
    }

    /// Whether `.vibe` itself holds the object, so git pruning it from `.git`
    /// would not matter.
    pub fn owns(&self, oid: ObjectId) -> bool {
        if self.loose.contains(&oid) {
            return true;
        }
        self.own_packs().iter().any(|p| p.lookup(oid).is_some())
    }

    fn own_packs(&self) -> Rc<Vec<pack::index::File>> {
        let mut packs = self.own_packs.borrow_mut();
        let packs = packs.get_or_insert_with(|| {
            let open = |path| pack::index::File::at(path, SHA1).ok();
            let files = self.pack_indexes().filter_map(open).collect();
            Rc::new(files)
        });
        packs.clone()
    }

    fn write(&self, kind: Kind, data: &[u8]) -> Result<ObjectId> {
        let oid = object_id(kind, data)?;
        if !self.seems_stored(oid) {
            self.write_loose(kind, data, oid)?;
        }
        Ok(oid)
    }

    /// Writes one object file: zlib of `<kind> <size>\0<data>`, moved into place.
    pub fn write_loose(&self, kind: Kind, data: &[u8], oid: ObjectId) -> Result<()> {
        let mut deflate = self.deflate.borrow_mut();
        let deflate = deflate.get_or_insert_with(|| Compressor::new(LOOSE_LEVEL));
        let mut packed = Vec::with_capacity(data.len() / 2 + 128);
        let header = format!("{kind} {}\0", data.len());
        deflate.compress(&[header.as_bytes(), data], &mut packed)?;

        let path = self.loose_path(oid);
        let shard = path.parent().unwrap_or(&self.vibe);
        let tmp = tmp_path(shard, "tmp_obj_");
        let create = || {
            fs::File::options()
                .write(true)
                .create_new(true)
                .mode(0o444)
                .open(&tmp)
        };
        let mut file = match create() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(shard)?;
                create()?
            }
            file => file?,
        };
        let done = file
            .write_all(&packed)
            .and_then(|()| fs::rename(&tmp, &path));
        if done.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        Ok(done?)
    }

    /// Stores a blob unless `.vibe`, or `.git` through alternates, has it.
    pub fn write_blob(&self, data: &[u8]) -> Result<ObjectId> {
        self.write(Kind::Blob, data)
    }

    pub fn read_blob(&self, oid: ObjectId) -> Result<Vec<u8>> {
        self.find_kind(oid, Kind::Blob)
    }

    /// The size of an object, without reading it whole.
    pub fn size_of(&self, oid: ObjectId) -> Option<u64> {
        let size = |odb: &gix::odb::Handle| Some(odb.try_header(&oid).ok()??.size);
        size(&self.read).or_else(|| size(&open_handle(&self.objects_dir()).ok()?))
    }

    pub fn read_commit(&self, oid: ObjectId) -> Result<CommitInfo> {
        let data = self.find_kind(oid, Kind::Commit)?;
        let commit = gix::objs::CommitRef::from_bytes(&data, SHA1).map_err(git_err)?;
        Ok(CommitInfo {
            tree: commit.tree(),
            parents: commit.parents().collect(),
            message: commit.message.to_string(),
        })
    }

    pub fn write_commit(
        &self,
        tree: ObjectId,
        parents: &[ObjectId],
        message: &str,
        time_secs: i64,
    ) -> Result<ObjectId> {
        let mut data = format!("tree {tree}\n");
        for parent in parents {
            data.push_str(&format!("parent {parent}\n"));
        }
        for role in ["author", "committer"] {
            data.push_str(&format!(
                "{role} vibesnap <vibesnap@localhost> {time_secs} +0000\n"
            ));
        }
        data.push('\n');
        data.push_str(message);
        // Its time and sequence number make it unique: no need to look for it.
        let oid = object_id(Kind::Commit, data.as_bytes())?;
        self.write_loose(Kind::Commit, data.as_bytes(), oid)?;
        Ok(oid)
    }

    // Trees

    /// The entries of a tree, sorted the way git stores them.
    pub fn tree(&self, oid: ObjectId) -> Result<Rc<Vec<TreeEntry>>> {
        if oid == empty_tree() {
            return Ok(Rc::default());
        }
        if let Some(tree) = self.trees.borrow().get(&oid) {
            return Ok(tree.clone());
        }
        let data = self.find_kind(oid, Kind::Tree)?;
        let mut entries = Vec::new();
        for entry in gix::objs::TreeRefIter::from_bytes(&data, SHA1) {
            let entry = entry.map_err(git_err)?;
            entries.push(TreeEntry {
                name: entry.filename.to_string(),
                mode: entry.mode.value() as u32,
                oid: entry.oid.to_owned(),
            });
        }
        // Git keeps them in order; some old tools did not.
        if !entries.is_sorted_by(|a, b| cmp_entries(a, b).is_lt()) {
            entries.sort_by(cmp_entries);
        }
        let entries = Rc::new(entries);
        let mut cache = self.trees.borrow_mut();
        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(oid, entries.clone());
        Ok(entries)
    }

    fn child(&self, tree: ObjectId, name: &str) -> Result<Option<TreeEntry>> {
        let entries = self.tree(tree)?;
        // Directories sort as if their name ended in a slash.
        let at = |is_tree: bool| {
            let key = (name.as_bytes(), is_tree);
            entries.binary_search_by(|e| cmp_names((e.name.as_bytes(), e.is_tree()), key))
        };
        let found = at(false).or_else(|_| at(true));
        Ok(found.ok().map(|i| entries[i].clone()))
    }

    /// Whatever is at `path`: a file or a directory.
    fn lookup(&self, tree: ObjectId, path: &str) -> Result<Option<TreeEntry>> {
        let mut dir = tree;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            match self.child(dir, part)? {
                Some(e) if parts.peek().is_none() => return Ok(Some(e)),
                Some(e) if e.is_tree() => dir = e.oid,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// The entry at `path` in `tree`, if it is a file.
    pub fn entry_at(&self, tree: ObjectId, path: &str) -> Result<Option<Entry>> {
        Ok(self.lookup(tree, path)?.and_then(|e| e.file()))
    }

    /// True if `path` is a file or a directory in `tree`.
    /// Whether `path` is a directory in `tree`.
    pub fn is_dir_at(&self, tree: ObjectId, path: &str) -> Result<bool> {
        Ok(self.lookup(tree, path)?.is_some_and(|e| e.is_tree()))
    }

    pub fn exists_at(&self, tree: ObjectId, path: &str) -> Result<bool> {
        Ok(path.is_empty() || self.lookup(tree, path)?.is_some())
    }

    /// Applies `edits` to `base` and writes the trees on the changed paths. Those
    /// always end up in `.vibe` itself, even when `.git` has an identical tree:
    /// if git later pruned it, the ledger tip would become unreadable and no
    /// event could be recorded.
    pub fn edit_tree(&self, base: ObjectId, mut edits: Vec<TreeEdit>) -> Result<ObjectId> {
        // Removals first, so replacing a file by a directory (or the reverse)
        // works whichever way round the edits came.
        edits.sort_by(|a, b| {
            cmp_paths(&a.path, &b.path).then(a.entry.is_some().cmp(&b.entry.is_some()))
        });
        let mut written = Vec::new();
        let base = (base != empty_tree()).then_some(base);
        let tree = self.edit_level(base, &edits, 0, &mut written)?;
        let mut new = Vec::new();
        for (oid, data) in written {
            if !self.owns(oid) {
                new.push((oid, data));
            }
        }
        self.write_all(Kind::Tree, new)?;
        Ok(tree.unwrap_or_else(empty_tree))
    }

    /// Edits one directory: `edits` all lie in it, `at` bytes into their paths.
    /// Returns None if nothing is left in it.
    fn edit_level(
        &self,
        base: Option<ObjectId>,
        edits: &[TreeEdit],
        at: usize,
        written: &mut Vec<(ObjectId, Vec<u8>)>,
    ) -> Result<Option<ObjectId>> {
        let mut old: Vec<TreeEntry> = match base {
            Some(oid) => self.tree(oid)?.to_vec(),
            None => Vec::new(),
        };
        old.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let mut entries: Vec<TreeEntry> = Vec::with_capacity(old.len() + edits.len().min(256));
        let mut old = old.into_iter().peekable();
        let mut i = 0;
        while i < edits.len() {
            let name = component(&edits[i].path, at);
            let len = edits[i..]
                .iter()
                .take_while(|e| component(&e.path, at) == name)
                .count();
            let group = &edits[i..i + len];
            i += len;
            while let Some(e) = old.next_if(|e| e.name.as_str() < name) {
                entries.push(e);
            }
            let mut current = old
                .next_if(|e| e.name.as_str() == name)
                .map(|e| (e.mode, e.oid));
            // Shorter paths sort first, so edits of the entry itself lead.
            let own = group
                .iter()
                .take_while(|e| e.path.len() == at + name.len())
                .count();
            for edit in &group[..own] {
                match edit.entry {
                    Some(entry) => current = Some((entry.mode, entry.oid)),
                    None => current = current.filter(|(mode, _)| is_tree_mode(*mode)),
                }
            }
            let below = &group[own..];
            if !below.is_empty() {
                let tree = current
                    .filter(|(mode, _)| is_tree_mode(*mode))
                    .map(|(_, oid)| oid);
                if tree.is_some() || below.iter().any(|e| e.entry.is_some()) {
                    current = self
                        .edit_level(tree, below, at + name.len() + 1, written)?
                        .map(|oid| (MODE_TREE, oid));
                }
            }
            if let Some((mode, oid)) = current {
                entries.push(TreeEntry {
                    name: name.to_string(),
                    mode,
                    oid,
                });
            }
        }
        entries.extend(old);
        if entries.is_empty() {
            return Ok(None);
        }
        entries.sort_by(cmp_entries);
        let mut data = Vec::with_capacity(entries.iter().map(|e| e.name.len() + 28).sum());
        for e in &entries {
            write!(data, "{:o} {}\0", e.mode, e.name)?;
            data.extend_from_slice(e.oid.as_slice());
        }
        let oid = object_id(Kind::Tree, &data)?;
        if Some(oid) != base {
            written.push((oid, data));
            self.trees.borrow_mut().insert(oid, Rc::new(entries));
        }
        Ok(Some(oid))
    }

    /// Writes objects known to be missing: loose if few, else as a pack.
    fn write_all(&self, kind: Kind, objects: Vec<(ObjectId, Vec<u8>)>) -> Result<()> {
        if objects.len() <= PACK_ABOVE {
            for (oid, data) in objects {
                self.write_loose(kind, &data, oid)?;
            }
            return Ok(());
        }
        let pack = self.new_pack()?;
        crate::threads::map_with(
            &objects,
            PACK_ABOVE,
            || Ok(pack.buffer()),
            |buffer, (oid, data)| buffer.add(kind, *oid, data),
            |mut buffer| buffer.flush(),
        )?
        .into_iter()
        .collect::<Result<()>>()?;
        pack.finish(false)?;
        self.packed()
    }

    /// Copies every object of `tree` that is only available through `.git` into
    /// the store, so that git pruning them does not matter.
    pub fn copy_borrowed(&self, tree: ObjectId) -> Result<()> {
        if !self.borrows {
            return Ok(());
        }
        let mut stack = vec![tree];
        let mut seen = HashSet::new();
        let mut borrowed = Vec::new();
        while let Some(dir) = stack.pop() {
            if dir == empty_tree() || !seen.insert(dir) {
                continue;
            }
            if !self.owns(dir) {
                borrowed.push(dir);
            }
            for e in self.tree(dir)?.iter() {
                if e.is_tree() {
                    stack.push(e.oid);
                } else if is_file_mode(e.mode) && seen.insert(e.oid) && !self.owns(e.oid) {
                    borrowed.push(e.oid);
                }
            }
        }
        if borrowed.len() <= PACK_ABOVE {
            let mut buf = Vec::new();
            for oid in borrowed {
                let kind = self.find(oid, &mut buf)?;
                self.write_loose(kind, &buf, oid)?;
            }
            return Ok(());
        }
        let pack = self.new_pack()?;
        let handle = self.handle();
        crate::threads::map_with(
            &borrowed,
            PACK_ABOVE,
            || Ok((handle.open(), pack.buffer(), Vec::new())),
            |(odb, buffer, buf), &oid| {
                let kind = odb.find(oid, buf)?;
                buffer.add(kind, oid, buf)
            },
            |(_, mut buffer, _)| buffer.flush(),
        )?
        .into_iter()
        .collect::<Result<()>>()?;
        pack.finish(false)?;
        self.packed()
    }

    /// Checks that every tree in `tree` can be read. `seen` holds those that can.
    pub fn check_trees(&self, tree: ObjectId, seen: &mut HashSet<ObjectId>) -> Result<()> {
        if seen.contains(&tree) {
            return Ok(());
        }
        for e in self.tree(tree)?.iter().filter(|e| e.is_tree()) {
            self.check_trees(e.oid, seen)?;
        }
        seen.insert(tree);
        Ok(())
    }

    /// The loose objects in `.vibe` itself.
    fn loose_objects(&self) -> Vec<ObjectId> {
        self.loose.iter().filter_map(|oid| oid.ok()).collect()
    }

    /// Whether a loose object holds what its name says.
    fn is_sound(&self, oid: ObjectId) -> bool {
        let mut buf = Vec::new();
        match self.loose.try_find(&oid, &mut buf) {
            Ok(Some(object)) => object_id(object.kind, object.data).is_ok_and(|id| id == oid),
            _ => false,
        }
    }

    /// Looks for damage, which is what a power cut can leave behind: the files
    /// are not synced to disk one by one.
    pub fn inspect(&self) -> Damage {
        let mut damage = Damage::default();
        for oid in self.loose_objects() {
            let path = self.loose_path(oid);
            // `vs maintain` may delete files that it packed at any time.
            let sound = fs::read(&path).map(|_| self.is_sound(oid) || !path.exists());
            damage.note(path, sound);
        }
        for idx in self.pack_indexes() {
            let pack = idx.with_extension("pack");
            let index = match fs::File::open(&idx) {
                Ok(_) => pack::index::File::at(&idx, SHA1).ok(),
                Err(e) => {
                    damage.note(idx, Err(e));
                    continue;
                }
            };
            let sums = index.map(|i| (i.index_checksum(), i.pack_checksum()));
            let sound = match sums {
                Some((own, _)) => is_sound(&idx, Some(own)),
                None => Ok(false),
            };
            damage.note(idx.clone(), sound);
            match is_sound(&pack, sums.map(|(_, pack)| pack)) {
                Err(e) if e.kind() == ErrorKind::NotFound && idx.exists() => {
                    damage.note(idx, Ok(false));
                }
                sound => damage.note(pack, sound),
            }
        }
        damage
    }

    /// Gets damaged files out of the way: while they exist, nothing writes
    /// their objects again. First saves what can still be read from damaged
    /// packs. `index_pack` writes a new index for a pack. Nothing with content
    /// is deleted, only moved to `.vibe/damaged`.
    pub fn repair(&self, index_pack: impl Fn(&Path) -> bool) -> Result<Repair> {
        let damage = self.inspect();
        if let Some((path, e)) = damage.unreadable.first() {
            // No access, or a disk error. It says nothing about the content.
            return Err(msg(format!("cannot read {}: {e}", path.display())));
        }
        let mut repair = Repair::default();
        let mut packs: BTreeMap<PathBuf, (bool, bool)> = BTreeMap::new();
        for path in damage.broken {
            let of_pack = packs.entry(path.with_extension(""));
            match path.extension().and_then(|e| e.to_str()) {
                Some("idx") => of_pack.or_default().0 = true,
                Some("pack") => of_pack.or_default().1 = true,
                _ => {
                    self.set_aside(&path)?;
                    repair.files += 1;
                }
            }
        }
        for (stem, (bad_idx, bad_pack)) in packs {
            let (idx, pack) = (stem.with_extension("idx"), stem.with_extension("pack"));
            if !bad_idx {
                let saved = self.new_pack()?;
                let (total, count) = salvage(&idx, &saved)?;
                saved.finish(true)?;
                repair.objects += total;
                repair.saved += count;
            }
            // Without its index nobody looks at the pack.
            self.set_aside(&idx)?;
            repair.files += 1;
            if bad_pack || !index_pack(&pack) {
                self.set_aside(&pack)?;
                repair.files += 1;
            }
        }
        self.packed()?;
        Ok(repair)
    }

    fn set_aside(&self, path: &Path) -> Result<()> {
        let done = match fs::metadata(path) {
            Ok(meta) if meta.len() == 0 => fs::remove_file(path),
            Ok(_) => {
                let dir = self.objects_dir().with_file_name(DAMAGED_DIR);
                fs::create_dir_all(&dir)?;
                fs::rename(path, dir.join(path.file_name().unwrap_or_default()))
            }
            Err(e) => Err(e),
        };
        match done {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    fn pack_indexes(&self) -> impl Iterator<Item = PathBuf> + use<> {
        fs::read_dir(self.objects_dir().join("pack"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "idx"))
    }

    fn loose_path(&self, oid: ObjectId) -> PathBuf {
        let hex = oid.to_string();
        self.objects_dir().join(&hex[..2]).join(&hex[2..])
    }

    /// Merges loose objects and packs into one new pack: every pack, or else
    /// small ones until each is at least twice the size of the next. `make`
    /// gets the names of the packs and returns the ID of the new one.
    ///
    /// `git repack` cannot be used for this. It goes by what `.git` has too, and
    /// would drop trees that `.vibe` has to own.
    pub fn repack(
        &self,
        all: bool,
        make: impl FnOnce(&str) -> Result<Option<String>>,
    ) -> Result<bool> {
        let loose = self.loose_objects();
        let own = self.own_packs();
        let mut packs: Vec<&pack::index::File> = own.iter().collect();
        packs.sort_by_key(|p| p.num_objects());
        if !all {
            let mut size = loose.len() as u64;
            packs.retain(|p| {
                let objects = u64::from(p.num_objects());
                let small = objects < size * 2;
                size += if small { objects } else { 0 };
                small
            });
        }
        if packs.is_empty() && loose.is_empty() {
            return Ok(true);
        }
        let names: String = packs
            .iter()
            .filter_map(|p| p.path().file_stem()?.to_str())
            .map(|stem| format!("{stem}.pack\n"))
            .collect();
        let Some(id) = make(&names)? else {
            return Ok(false);
        };
        let path = self
            .objects_dir()
            .join("pack")
            .join(format!("pack-{}.idx", id.trim()));
        let new = pack::index::File::at(&path, SHA1).map_err(git_err)?;
        // Delete only what is in the new pack.
        for old in packs.iter().filter(|p| p.path() != path) {
            if old.iter().all(|e| new.lookup(e.oid).is_some()) {
                for extension in ["idx", "pack", "rev", "bitmap"] {
                    let _ = fs::remove_file(old.path().with_extension(extension));
                }
            }
        }
        for oid in loose {
            if new.lookup(oid).is_some() {
                let _ = fs::remove_file(self.loose_path(oid));
            }
        }
        self.packed()?;
        Ok(true)
    }

    /// Moves the loose objects into a pack, for when there is no git to do it
    /// better. Returns how many.
    pub fn pack_loose(&self) -> Result<usize> {
        let objects = self.loose_objects();
        if objects.is_empty() {
            return Ok(0);
        }
        let pack = self.new_pack()?;
        let mut buffer = pack.buffer();
        let mut packed = Vec::new();
        let mut buf = Vec::new();
        for oid in objects {
            if let Ok(Some(object)) = self.loose.try_find(&oid, &mut buf)
                && object_id(object.kind, object.data)? == oid
            {
                buffer.add(object.kind, oid, object.data)?;
                packed.push(oid);
            }
        }
        buffer.flush()?;
        drop(buffer);
        // The files below may be on disk already, so this has to be too.
        pack.finish(true)?;
        self.packed()?;
        for oid in &packed {
            let _ = fs::remove_file(self.loose_path(*oid));
        }
        Ok(packed.len())
    }

    /// Every file in `tree`, by path. Submodule entries are skipped.
    pub fn flatten(&self, tree: ObjectId) -> Result<BTreeMap<String, Entry>> {
        self.flatten_scoped(tree, &[])
    }

    /// Like `flatten`, but only descends into directories on the way to `scope`.
    pub fn flatten_scoped(
        &self,
        tree: ObjectId,
        scope: &[String],
    ) -> Result<BTreeMap<String, Entry>> {
        let mut out = BTreeMap::new();
        self.flatten_into(tree, "", scope, &mut out)?;
        Ok(out)
    }

    fn flatten_into(
        &self,
        tree: ObjectId,
        prefix: &str,
        scope: &[String],
        out: &mut BTreeMap<String, Entry>,
    ) -> Result<()> {
        for e in self.tree(tree)?.iter() {
            let path = join(prefix, &e.name);
            if e.is_tree() {
                if scope_allows_dir(&path, scope) {
                    self.flatten_into(e.oid, &path, scope, out)?;
                }
            } else if let Some(entry) = e.file()
                && in_scope(&path, scope)
            {
                out.insert(path, entry);
            }
        }
        Ok(())
    }

    /// How many files `tree` has under `scope`.
    pub fn count_files(&self, tree: ObjectId, scope: &[String]) -> Result<usize> {
        self.count_in(tree, "", scope)
    }

    fn count_in(&self, tree: ObjectId, prefix: &str, scope: &[String]) -> Result<usize> {
        let mut count = 0;
        for e in self.tree(tree)?.iter() {
            if e.is_tree() {
                let path = join(prefix, &e.name);
                if scope_allows_dir(&path, scope) {
                    count += self.count_in(e.oid, &path, scope)?;
                }
            } else if e.file().is_some()
                && (scope.is_empty() || in_scope(&join(prefix, &e.name), scope))
            {
                count += 1;
            }
        }
        Ok(count)
    }

    /// The files under `scope` that differ between two trees, by path. Subtrees
    /// with equal IDs are skipped without being read, so the cost follows the
    /// size of the change.
    pub fn diff_trees(
        &self,
        a: ObjectId,
        b: ObjectId,
        scope: &[String],
    ) -> Result<Vec<TreeChange>> {
        let mut out = Vec::new();
        self.diff_into(Some(a), Some(b), "", scope, &mut out)?;
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    fn diff_into(
        &self,
        a: Option<ObjectId>,
        b: Option<ObjectId>,
        prefix: &str,
        scope: &[String],
        out: &mut Vec<TreeChange>,
    ) -> Result<()> {
        if a == b {
            return Ok(());
        }
        let read = |t: Option<ObjectId>| t.map_or_else(|| Ok(Rc::default()), |t| self.tree(t));
        let (left, right) = (read(a)?, read(b)?);
        // Git's order puts a directory after a file of the same name, so merge
        // on names alone, through sorted references.
        let by_name = |tree: &'_ Rc<Vec<TreeEntry>>| -> Vec<usize> {
            let mut order: Vec<usize> = (0..tree.len()).collect();
            order.sort_by(|&x, &y| tree[x].name.cmp(&tree[y].name));
            order
        };
        let (lo, ro) = (by_name(&left), by_name(&right));
        let (mut i, mut j) = (0, 0);
        while i < lo.len() || j < ro.len() {
            let l = lo.get(i).map(|&n| &left[n]);
            let r = ro.get(j).map(|&n| &right[n]);
            let order = match (l, r) {
                (Some(l), Some(r)) => l.name.cmp(&r.name),
                (Some(_), None) => Ordering::Less,
                _ => Ordering::Greater,
            };
            let l = l.filter(|_| order.is_le());
            let r = r.filter(|_| order.is_ge());
            i += usize::from(l.is_some());
            j += usize::from(r.is_some());
            if let (Some(l), Some(r)) = (l, r)
                && l.oid == r.oid
                && l.mode == r.mode
            {
                continue;
            }
            let Some(name) = l.or(r).map(|e| &e.name) else {
                break;
            };
            let path = join(prefix, name);
            let subtree = |e: Option<&TreeEntry>| e.filter(|e| e.is_tree()).map(|e| e.oid);
            let (lt, rt) = (subtree(l), subtree(r));
            if (lt.is_some() || rt.is_some()) && scope_allows_dir(&path, scope) {
                self.diff_into(lt, rt, &path, scope, out)?;
            }
            let (before, after) = (l.and_then(TreeEntry::file), r.and_then(TreeEntry::file));
            if before != after && in_scope(&path, scope) {
                out.push(TreeChange {
                    path,
                    before,
                    after,
                });
            }
        }
        Ok(())
    }

    // Refs

    fn refs(&self) -> &gix::refs::file::Store {
        self.refs.get_or_init(|| {
            gix::refs::file::Store::at_opts(
                self.vibe.clone(),
                SHA1,
                gix::refs::store::init::Options {
                    write_reflog: gix::refs::store::WriteReflog::Disable,
                    ..Default::default()
                },
            )
        })
    }

    pub fn read_ref(&self, name: &str) -> Result<Option<ObjectId>> {
        // The usual case: a loose ref holding an ID.
        if let Ok(text) = fs::read(self.vibe.join(name))
            && let Ok(oid) = ObjectId::from_hex(text.trim_ascii_end())
        {
            return Ok(Some(oid));
        }
        // Packed, symbolic or missing.
        match self.refs().try_find(name).map_err(git_err)? {
            Some(r) => Ok(r.target.try_id().map(ToOwned::to_owned)),
            None => Ok(None),
        }
    }

    /// Moves `name` to `new` only if it still points at `expected` (None: must
    /// not exist).
    pub fn update_ref(&self, name: &str, new: ObjectId, expected: Option<ObjectId>) -> Result<()> {
        let lock = RefLock::take(&self.vibe.join(name))?;
        let current = self.read_ref(name)?;
        if current != expected {
            let show = |o: Option<ObjectId>| o.map_or("nothing".into(), |o| o.to_string());
            return Err(git_err(format!(
                "{name} moved: expected {}, found {}",
                show(expected),
                show(current)
            )));
        }
        lock.commit(new)
    }

    pub fn force_ref(&self, name: &str, new: ObjectId) -> Result<()> {
        RefLock::take(&self.vibe.join(name))?.commit(new)
    }

    pub fn delete_ref(&self, name: &str) -> Result<()> {
        let edit = RefEdit {
            change: Change::Delete {
                expected: PreviousValue::Any,
                log: RefLog::AndReference,
            },
            name: name.try_into().map_err(git_err)?,
            deref: false,
        };
        let fail = gix::lock::acquire::Fail::AfterDurationWithBackoff(Duration::from_millis(100));
        self.refs()
            .transaction()
            .prepare([edit], fail, fail)
            .map_err(git_err)?
            .commit(None)
            .map_err(git_err)?;
        Ok(())
    }

    /// All refs under `prefix`, as (name without prefix, target).
    pub fn list_refs(&self, prefix: &str) -> Result<Vec<(String, ObjectId)>> {
        let platform = self.refs().iter().map_err(git_err)?;
        let prefix_path: &gix::path::RelativePath = prefix.try_into().map_err(git_err)?;
        let mut out = Vec::new();
        for r in platform.prefixed(prefix_path)? {
            let r = r.map_err(git_err)?;
            let name = r.name.as_bstr().to_string();
            if let (Some(id), Some(short)) = (r.target.try_id(), name.strip_prefix(prefix)) {
                out.push((short.to_string(), id.to_owned()));
            }
        }
        Ok(out)
    }
}

/// `<ref>.lock`, the way git locks a ref, so git and vibesnap can share it.
struct RefLock {
    path: PathBuf,
    lock: PathBuf,
    file: fs::File,
    held: bool,
}

impl RefLock {
    fn take(path: &Path) -> Result<RefLock> {
        let mut lock = path.as_os_str().to_owned();
        lock.push(".lock");
        let lock = PathBuf::from(lock);
        let mut tries = 0;
        loop {
            match fs::File::create_new(&lock) {
                Ok(file) => {
                    return Ok(RefLock {
                        path: path.to_path_buf(),
                        lock,
                        file,
                        held: true,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && tries == 0 => {
                    fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 100 => {
                    // Writers of vibesnap refs hold the store's writer lock, so
                    // an old lock file was left behind by a crash.
                    let old = fs::metadata(&lock)
                        .and_then(|m| m.modified())
                        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() >= 10));
                    if old {
                        let _ = fs::remove_file(&lock);
                    } else {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                Err(e) => return Err(git_err(format!("could not lock {}: {e}", path.display()))),
            }
            tries += 1;
        }
    }

    fn commit(mut self, target: ObjectId) -> Result<()> {
        self.file.write_all(format!("{target}\n").as_bytes())?;
        fs::rename(&self.lock, &self.path)?;
        self.held = false;
        Ok(())
    }
}

impl Drop for RefLock {
    fn drop(&mut self) {
        if self.held {
            let _ = fs::remove_file(&self.lock);
        }
    }
}

pub fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

/// The path component of `path` that starts at byte `at`.
fn component(path: &str, at: usize) -> &str {
    let rest = &path[at..];
    rest.split_once('/').map_or(rest, |(name, _)| name)
}

/// Orders paths by component, so everything below a directory is contiguous
/// (plain byte order puts `a-b` between `a` and `a/b`).
pub fn cmp_paths(a: &str, b: &str) -> Ordering {
    let key = |b: u8| if b == b'/' { 0 } else { b };
    a.bytes().map(key).cmp(b.bytes().map(key))
}

/// Git's order for tree entries: a directory sorts as if its name ended in `/`.
fn cmp_entries(a: &TreeEntry, b: &TreeEntry) -> Ordering {
    cmp_names(
        (a.name.as_bytes(), a.is_tree()),
        (b.name.as_bytes(), b.is_tree()),
    )
}

/// Git's order of the names in a tree, each with whether it is a directory.
fn cmp_names((a, a_dir): (&[u8], bool), (b, b_dir): (&[u8], bool)) -> Ordering {
    let common = a.len().min(b.len());
    let next = |name: &[u8], dir: bool| match name.get(common) {
        Some(byte) => Some(*byte),
        None => dir.then_some(b'/'),
    };
    a[..common]
        .cmp(&b[..common])
        .then_with(|| next(a, a_dir).cmp(&next(b, b_dir)))
        .then_with(|| a.len().cmp(&b.len()))
}

fn scope_allows_dir(dir: &str, scope: &[String]) -> bool {
    scope.is_empty()
        || scope.iter().any(|p| {
            in_scope(dir, std::slice::from_ref(p))
                || (p.starts_with(dir) && p.as_bytes().get(dir.len()) == Some(&b'/'))
        })
}

/// Parses `Key: value` trailer lines from the end of a commit message.
pub fn parse_trailers(message: &str) -> BTreeMap<String, String> {
    message
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(": ")?;
            key.starts_with("Vibesnap-")
                .then(|| (key.to_string(), value.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Odb) {
        let dir = tempfile::tempdir().unwrap();
        gix::init_bare(dir.path()).unwrap();
        let odb = Odb::open(dir.path()).unwrap();
        (dir, odb)
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "git {args:?}: {text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    fn put(odb: &Odb, path: &str, content: &str) -> TreeEdit {
        TreeEdit {
            path: path.into(),
            entry: Some(Entry {
                oid: odb.write_blob(content.as_bytes()).unwrap(),
                mode: MODE_FILE,
            }),
        }
    }

    fn remove(path: &str) -> TreeEdit {
        TreeEdit {
            path: path.into(),
            entry: None,
        }
    }

    fn names(odb: &Odb, tree: ObjectId) -> Vec<String> {
        odb.flatten(tree).unwrap().into_keys().collect()
    }

    #[test]
    fn edits_trees_like_git() {
        let (dir, odb) = store();
        // Names that sort differently as files, as directories and as paths.
        let paths = [
            "a", "a-b", "a.b/x", "a0", "b/c/d", "b/c.d", "b-c/z", "b.c", "zz/y/x/w",
        ];
        let edits = paths.iter().map(|p| put(&odb, p, p)).collect();
        let tree = odb.edit_tree(empty_tree(), edits).unwrap();
        let mut sorted = paths.map(String::from);
        sorted.sort();
        assert_eq!(names(&odb, tree), sorted);
        for p in paths {
            let e = odb.entry_at(tree, p).unwrap().unwrap();
            assert_eq!(odb.read_blob(e.oid).unwrap(), p.as_bytes());
        }
        assert!(odb.exists_at(tree, "b/c").unwrap());
        assert!(odb.entry_at(tree, "b/c").unwrap().is_none());

        // A file becomes a directory, a directory becomes a file, and a
        // directory loses its last file.
        let edits = vec![
            put(&odb, "a/inner", "1"),
            remove("a"),
            put(&odb, "b", "2"),
            remove("b/c/d"),
            remove("b/c.d"),
            remove("zz/y/x/w"),
            remove("not/there"),
        ];
        let next = odb.edit_tree(tree, edits).unwrap();
        assert_eq!(
            names(&odb, next),
            ["a-b", "a.b/x", "a/inner", "a0", "b", "b-c/z", "b.c"]
        );
        let commit = odb.write_commit(next, &[], "m\n", 1).unwrap();
        odb.update_ref(LEDGER_REF, commit, None).unwrap();
        git(dir.path(), &["fsck", "--strict", "--no-dangling"]);

        let changes = odb.diff_trees(tree, next, &[]).unwrap();
        let changed: Vec<&str> = changes.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(changed, ["a", "a/inner", "b", "b/c.d", "b/c/d", "zz/y/x/w"]);
        let scoped = odb.diff_trees(tree, next, &["b/c".into()]).unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].path, "b/c/d");

        let all_gone = names(&odb, next).iter().map(|p| remove(p)).collect();
        assert_eq!(odb.edit_tree(next, all_gone).unwrap(), empty_tree());
    }

    #[test]
    fn many_objects_make_a_valid_pack() {
        let (dir, odb) = store();
        let pack = odb.new_pack().unwrap();
        let mut buffer = pack.buffer();
        let mut edits = Vec::new();
        for i in 0..500 {
            // Compressible, incompressible-ish, empty and duplicate contents.
            let content = match i % 4 {
                0 => format!("line {i}\n").repeat(i),
                1 => (0..i * 7)
                    .map(|n| char::from(33 + ((n * n * 31 + i * 17) % 90) as u8))
                    .collect(),
                2 => String::new(),
                _ => "same".into(),
            };
            let oid = blob_id(content.as_bytes()).unwrap();
            buffer.add(Kind::Blob, oid, content.as_bytes()).unwrap();
            edits.push(TreeEdit {
                path: format!("d{}/f{i}", i % 100),
                entry: Some(Entry {
                    oid,
                    mode: MODE_FILE,
                }),
            });
        }
        buffer.flush().unwrap();
        drop(buffer);
        pack.finish(false).unwrap();
        odb.packed().unwrap();
        let some = edits[4].entry.unwrap().oid;
        assert!(odb.owns(some));
        assert!(odb.seems_stored(some));

        // 101 trees go into a second pack.
        let tree = odb.edit_tree(empty_tree(), edits).unwrap();
        assert!(odb.owns(tree));
        let commit = odb.write_commit(tree, &[], "m\n", 1).unwrap();
        odb.update_ref(LEDGER_REF, commit, None).unwrap();
        git(dir.path(), &["fsck", "--strict", "--full"]);
        let packs: Vec<PathBuf> = fs::read_dir(dir.path().join("objects/pack"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(packs.len(), 4, "two packs with their indexes: {packs:?}");
        for p in packs.iter().filter(|p| p.extension().unwrap() == "idx") {
            git(dir.path(), &["verify-pack", p.to_str().unwrap()]);
        }
    }

    #[test]
    fn refs_are_compare_and_swap() {
        let (dir, odb) = store();
        let one = odb.write_commit(empty_tree(), &[], "1\n", 1).unwrap();
        let two = odb.write_commit(empty_tree(), &[one], "2\n", 2).unwrap();
        assert_eq!(odb.read_ref(LEDGER_REF).unwrap(), None);
        odb.update_ref(LEDGER_REF, one, None).unwrap();
        assert!(odb.update_ref(LEDGER_REF, two, None).is_err());
        assert!(odb.update_ref(LEDGER_REF, two, Some(two)).is_err());
        odb.update_ref(LEDGER_REF, two, Some(one)).unwrap();
        assert_eq!(odb.read_ref(LEDGER_REF).unwrap(), Some(two));

        // Also after someone runs `git pack-refs`.
        odb.force_ref("refs/vibesnap/labels/x", one).unwrap();
        git(dir.path(), &["pack-refs", "--all"]);
        assert_eq!(odb.read_ref(LEDGER_REF).unwrap(), Some(two));
        assert_eq!(
            odb.list_refs(LABELS_PREFIX).unwrap(),
            [("x".to_string(), one)]
        );
        odb.update_ref(LEDGER_REF, one, Some(two)).unwrap();
        assert_eq!(odb.read_ref(LEDGER_REF).unwrap(), Some(one));
        odb.delete_ref("refs/vibesnap/labels/x").unwrap();
        assert!(odb.list_refs(LABELS_PREFIX).unwrap().is_empty());
    }
}

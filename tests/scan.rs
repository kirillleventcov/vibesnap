//! The scan cache against the file system: whatever happens to the tree, a scan
//! that trusts the cache must find what one that trusts nothing finds.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use vibesnap::store::ledger::{self, EventMeta};
use vibesnap::store::{Store, index, lock};
use vibesnap::wc::scan::{ScanMode, read_paths, reconcile, scan};
use vibesnap::wc::state;

/// A small, reproducible random number generator (splitmix64).
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

const DIRS: &[&str] = &["", "a", "a/b", "a/b/c", "a-b", "d", "d/e", "logs"];
const FILES: &[&str] = &["x.rs", "y.txt", "z.log", "keep.log", ".env", "b", "e"];
const RULES: &[&str] = &[
    "*.log\n",
    "*.log\n!keep.log\n",
    "b/\n",
    "/d\n",
    "x.rs\n",
    "logs/\n",
    "",
];

fn remove(path: &Path) {
    if path.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        let _ = fs::remove_dir_all(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

fn step(root: &Path, outside: &Path, r: &mut Random) -> String {
    let dir: PathBuf = root.join(r.pick(DIRS));
    let file = dir.join(r.pick(FILES));
    let what = r.below(14);
    let _ = match what {
        0..=2 => fs::create_dir_all(&dir).and_then(|()| {
            let text = format!("{}\n", r.below(1000)).repeat(1 + r.below(3));
            fs::write(&file, text)
        }),
        // The same size, so only the times tell.
        3 => fs::read(&file).and_then(|mut data| {
            data.iter_mut().for_each(|b| *b = b.wrapping_add(1));
            fs::write(&file, data)
        }),
        4 => {
            remove(&file);
            Ok(())
        }
        5 if dir != root => {
            remove(&dir);
            Ok(())
        }
        6 => {
            let to = root.join(r.pick(DIRS));
            if dir != root && to != root {
                remove(&to);
                let _ = fs::create_dir_all(to.parent().unwrap());
                fs::rename(&dir, &to)
            } else {
                Ok(())
            }
        }
        7 => {
            let name = r.pick(&[".gitignore", ".ignore", ".vibeignore"]);
            let ignore = dir.join(name);
            match r.below(3) {
                0 => fs::remove_file(&ignore),
                _ => fs::write(&ignore, r.pick(RULES)),
            }
        }
        8 => match dir.join(".git").symlink_metadata() {
            _ if dir == root => Ok(()),
            Ok(_) => fs::remove_dir_all(dir.join(".git")),
            Err(_) => fs::create_dir(dir.join(".git")),
        },
        // Not through a link, which could lead to the project itself.
        9 if file.symlink_metadata().is_ok_and(|m| m.is_file()) => {
            let mode = *r.pick(&[0o644, 0o755]);
            fs::set_permissions(&file, fs::Permissions::from_mode(mode))
        }
        10 => {
            remove(&file);
            symlink(r.pick(&["x.rs", "nowhere", "a", ".."]), &file)
        }
        // A directory becomes a link to one that looks the same.
        11 if dir != root && dir.is_dir() => {
            let moved = outside.join(format!("m{}", r.next()));
            fs::rename(&dir, &moved).and_then(|()| symlink(&moved, &dir))
        }
        12 => {
            let size = r.pick(&[10, 5 * 1024 * 1024 + 1]);
            fs::write(&file, vec![b'x'; *size])
        }
        // Shared ignore rules that change behind a link.
        13 => {
            let _ = fs::write(outside.join("rules"), r.pick(RULES));
            symlink(outside.join("rules"), dir.join(".gitignore"))
        }
        _ => Ok(()),
    };
    format!("{what} {} {}", dir.display(), file.display())
}

fn paths(result: &vibesnap::wc::scan::ScanResult) -> Vec<String> {
    let show = |c: &vibesnap::store::ledger::FileChange| {
        format!("{} {} -> {}", c.path, c.before.is_some(), c.after.is_some())
    };
    result.changes.iter().map(show).collect()
}

/// The cache has exactly the files of the recorded tree.
fn assert_same_files(store: &Store, tree: gix::ObjectId, context: &str) {
    let mut known = Vec::new();
    for (dir, bytes) in state::load(&store.db).unwrap() {
        for f in state::DirState::decode(&bytes).unwrap().files {
            known.push(match dir.as_str() {
                "" => f.name,
                dir => format!("{dir}/{}", f.name),
            });
        }
    }
    known.sort();
    let recorded = store.odb().unwrap().flatten(tree).unwrap();
    assert_eq!(known, recorded.into_keys().collect::<Vec<_>>(), "{context}");
}

#[test]
fn the_cache_never_hides_a_change() {
    let seeds: u64 = std::env::var("SCAN_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(40);
    let first: u64 = std::env::var("SCAN_FIRST")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    for seed in first..first + seeds {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("p");
        let outside = tmp.path().canonicalize().unwrap().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let mut store = Store::init(&root).unwrap();
        let mut r = Random(seed);
        let mut history = Vec::new();
        for round in 0..30 {
            for _ in 0..1 + r.below(4) {
                history.push(step(&root, &outside, &mut r));
            }
            if r.below(4) == 0 {
                // Let the clock tick, so that the cache starts to trust things.
                std::thread::sleep(std::time::Duration::from_millis(12));
            }
            let lock = lock::lock(&store.vibe).unwrap();
            if r.below(3) == 0 {
                // An edit hook, which looks at single files and updates the
                // cache for them.
                let files: Vec<String> = (0..1 + r.below(3))
                    .map(|_| match (*r.pick(DIRS), *r.pick(FILES)) {
                        ("", file) => file.to_string(),
                        (dir, file) => format!("{dir}/{file}"),
                    })
                    .collect();
                history.push(format!("hook {files:?}"));
                let (changes, cache) = read_paths(&mut store, &lock, &files).unwrap();
                let meta = EventMeta::cause("edit", "agent");
                ledger::record(&mut store, &lock, &meta, &changes, &cache).unwrap();
                let tree = index::head(&store.db).unwrap().unwrap().tree;
                let log = history.join("\n");
                assert_same_files(&store, tree, &format!("hook, seed {seed}\n{log}"));
            }
            let meta = EventMeta::cause("snap", "user");
            reconcile(&mut store, &lock, &meta).unwrap();

            let context = |what: &str| {
                let log = history.join("\n");
                format!("{what}, seed {seed}, round {round}\n{log}")
            };
            let look = |store: &Store, thorough| {
                let mode = ScanMode {
                    write: false,
                    thorough,
                };
                scan(store, &Default::default(), mode).unwrap()
            };
            let fast = look(&store, false);
            assert!(
                fast.changes.is_empty(),
                "{}: {:?}",
                context("fast"),
                paths(&fast)
            );
            let thorough = look(&store, true);
            assert!(
                thorough.changes.is_empty(),
                "{}: {:?}",
                context("thorough"),
                paths(&thorough)
            );

            assert_same_files(&store, fast.base, &context("cached files"));

            // Without any cache.
            let rows = state::load(&store.db).unwrap();
            store.db.execute("DELETE FROM dirs", []).unwrap();
            let cold = look(&store, false);
            assert!(
                cold.changes.is_empty(),
                "{}: {:?}",
                context("cold"),
                paths(&cold)
            );
            assert_eq!(cold.files, fast.files, "{}", context("count"));
            for (path, bytes) in rows {
                store
                    .db
                    .execute("INSERT INTO dirs VALUES (?1, ?2)", (path, bytes))
                    .unwrap();
            }
        }
    }
}

//! Upkeep in the background. Hooks have to be quick, so they leave behind loose
//! objects and a growing SQLite WAL. Now and then one of them starts
//! `vs maintain`, a separate process that folds the WAL into the database and
//! packs the objects. It never drops history: that is what `vs gc` is for.

use super::{Store, index, ledger};
use crate::error::Result;
use std::fs::{self, File, TryLockError};
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

/// Start when the WAL has this many bytes, which is after some twenty edits.
/// Every process reads the WAL when it opens the index, so it must not get long.
const WAL_LIMIT: u64 = 512 * 1024;

/// Pack after this many events.
const PACK_EVERY: i64 = 200;

const PACKED_AT: &str = "packed_at_seq";

/// Set while there is a pack written in a hurry, without deltas.
const QUICK_PACK: &str = "quick_pack";

/// Starts `vs maintain` if it is due. Never fails and never waits.
pub fn start_if_due(store: &Store) {
    if !store.config.auto_maintain {
        return;
    }
    let wal = fs::metadata(store.vibe.join("index.db-wal"));
    if !wal.is_ok_and(|m| m.len() >= WAL_LIMIT) {
        return;
    }
    // One is running, or did not finish: try again later.
    if !matches!(lock(store), Ok(Some(_))) {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    use std::os::unix::process::CommandExt;
    let _ = Command::new(exe)
        .arg("maintain")
        .current_dir(&store.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Ctrl-C in the terminal is not meant for it.
        .process_group(0)
        .spawn();
}

/// The lock that keeps `vs maintain` and `vs gc` apart. None: taken.
fn lock(store: &Store) -> Result<Option<File>> {
    let file = open_lock(store)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Waits for the maintenance lock.
pub fn wait_for_lock(store: &Store) -> Result<File> {
    let file = open_lock(store)?;
    file.lock()?;
    Ok(file)
}

fn open_lock(store: &Store) -> Result<File> {
    Ok(File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(store.vibe.join("maintain.lock"))?)
}

/// What `vs maintain` does.
pub fn run(store: &Store) -> Result<()> {
    let Some(_lock) = lock(store)? else {
        return Ok(());
    };
    // SAFETY: changes the priority of this process only.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
    checkpoint(store)?;
    let last = index::last_seq(&store.db)?;
    let packed_at = index::get_meta(&store.db, PACKED_AT)?.and_then(|s| s.parse().ok());
    let quick = index::get_meta(&store.db, QUICK_PACK)?.is_some_and(|v| v != "0");
    if quick || last - packed_at.unwrap_or(0) >= PACK_EVERY {
        // First, so that a pack written meanwhile gets its turn later.
        index::set_meta(&store.db, QUICK_PACK, "0")?;
        pack(store, quick)?;
        index::set_meta(&store.db, PACKED_AT, &last.to_string())?;
    }
    Ok(())
}

/// Notes that a pack was written without looking for deltas.
pub fn note_quick_pack(store: &Store) -> Result<()> {
    index::set_meta(&store.db, QUICK_PACK, "1")
}

/// Copies the WAL into the database without blocking anyone. The write after it
/// makes the WAL start over, which costs an fsync that no hook then pays for.
fn checkpoint(store: &Store) -> Result<()> {
    store
        .db
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()))?;
    index::set_meta(
        &store.db,
        "maintained_ns",
        &crate::fsutil::now_ns().to_string(),
    )
}

/// `git` on the store's object database, whatever repository we are called from.
fn git(store: &Store) -> Command {
    let mut command = Command::new("git");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
    ] {
        command.env_remove(var);
    }
    // Bitmaps and reverse indexes only help servers and very large packs.
    command
        .arg("--git-dir")
        .arg(&store.vibe)
        .args(["-c", "repack.writeBitmaps=false"])
        .args(["-c", "pack.writeReverseIndex=false"])
        .args(["-c", "core.multiPackIndex=false"])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Packs loose objects and merges small packs. With `all`, merges every pack
/// and looks for deltas again, which git does not do for objects it finds in one
/// pack. Keeps every object, reachable or not.
pub fn pack(store: &Store, all: bool) -> Result<()> {
    let odb = store.odb()?;
    let packed = odb.repack(all, |packs| {
        let mut command = git(store);
        command
            .args(["pack-objects", "--stdin-packs", "--unpacked", "-q"])
            .args(["--delta-base-offset", "--threads=2"])
            .args(all.then_some("--no-reuse-delta"))
            .arg(store.vibe.join("objects/pack/pack"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let Ok(mut child) = command.spawn() else {
            return Ok(None);
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(packs.as_bytes());
        }
        let out = child.wait_with_output()?;
        let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((out.status.success() && !id.is_empty()).then_some(id))
    })?;
    if !packed {
        odb.pack_loose()?;
    }
    Ok(())
}

/// Writes a new index for a pack that lost its own. Returns false if git could
/// not do it.
pub fn index_pack(store: &Store, pack: &Path) -> bool {
    let run = git(store).arg("index-pack").arg(pack).output();
    run.is_ok_and(|o| o.status.success())
}

/// Drops what neither the ledger nor a label reaches and packs the rest into
/// one pack, including objects so far borrowed from `.git` (no `--local`), so
/// the store no longer depends on git keeping them. Unreachable loose objects
/// younger than an hour stay: they may belong to an edit in progress.
///
/// Reuses the deltas there are, so `pack` everything first. Returns what went
/// wrong if git could not do it.
pub fn repack_all(store: &Store) -> Result<Option<String>> {
    // Content noted before an edit that is still in progress is not reachable
    // yet, and may be in a pack already.
    let odb = store.odb()?;
    let pending: Vec<Vec<u8>> = store
        .db
        .prepare("SELECT pre_oid FROM intents WHERE pre_oid IS NOT NULL")?
        .query_map([], |r| r.get::<_, Vec<u8>>(0))?
        .filter_map(|oid| gix::ObjectId::try_from(oid.ok()?.as_slice()).ok())
        .filter_map(|oid| odb.read_blob(oid).ok())
        .collect();
    let run = |args: &[&str]| -> Option<String> {
        let out = match git(store).args(args).stderr(Stdio::piped()).output() {
            Ok(out) if out.status.success() => return None,
            Ok(out) => out,
            Err(e) => return Some(format!("could not run git: {e}")),
        };
        let text = String::from_utf8_lossy(&out.stderr);
        Some(text.lines().next().unwrap_or("git failed").to_string())
    };
    let problem =
        run(&["repack", "-a", "-d", "-q"]).or_else(|| run(&["prune", "--expire=1.hour.ago"]));
    if problem.is_none() {
        let last = index::last_seq(&store.db)?;
        index::set_meta(&store.db, PACKED_AT, &last.to_string())?;
        index::set_meta(&store.db, QUICK_PACK, "0")?;
    } else {
        odb.pack_loose()?;
    }
    odb.packed()?;
    for content in pending {
        odb.write_blob(&content)?;
    }
    // VACUUM rewrites the database through the WAL, so truncate after it.
    let _ = store.db.execute_batch("VACUUM;");
    ledger::checkpoint(&store.db);
    Ok(problem)
}

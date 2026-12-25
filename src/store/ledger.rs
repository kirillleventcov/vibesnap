//! Events: one commit per change on `refs/vibesnap/ledger`, mirrored in SQLite.

use super::Store;
use super::index::{self, BULK_ABOVE, Event, PathRow};
use super::lock::WriteLock;
use super::odb::{self, Entry, LEDGER_REF, Odb, TreeEdit};
use crate::error::{AppError, Result, msg};
use crate::fsutil::{boot_id, now_ns};
use crate::text::line_counts;
use crate::wc::state::{self, CacheUpdate};
use gix::ObjectId;
use rusqlite::{Connection, params};
use std::collections::{BTreeMap, HashSet};

/// Who and what caused an event.
#[derive(Debug, Clone, Default)]
pub struct EventMeta {
    /// edit, write, notebook, bash, external, snap, restore, undo, baseline, import
    pub cause: String,
    /// agent, user or external
    pub actor: String,
    pub session_id: Option<String>,
    pub turn: Option<i64>,
    pub prompt_id: Option<String>,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub tool: Option<String>,
    pub tool_use_id: Option<String>,
    pub note: Option<String>,
    pub ambiguous: Option<String>,
    /// When it happened, if that was before it is recorded.
    pub at_ns: Option<i64>,
}

impl EventMeta {
    pub fn cause(cause: &str, actor: &str) -> EventMeta {
        EventMeta {
            cause: cause.into(),
            actor: actor.into(),
            ..Default::default()
        }
    }
}

/// One path's change, as the caller observed it.
#[derive(Debug, Clone)]
pub struct FileChange {
    pub path: String,
    pub before: Option<Entry>,
    pub after: Option<Entry>,
}

/// Marks the parentless commit `vs gc` puts at the start of a pruned ledger.
const BOUNDARY_TRAILER: &str = "Vibesnap-Boundary";

fn is_boundary(info: &odb::CommitInfo) -> bool {
    odb::parse_trailers(&info.message).contains_key(BOUNDARY_TRAILER)
}

/// The recorded state events build on.
#[derive(Debug, Clone, Copy)]
pub struct Tip {
    /// None before the first event.
    pub commit: Option<ObjectId>,
    pub tree: ObjectId,
    pub seq: i64,
}

/// The ledger's tip, after bringing the index up to it.
pub fn tip(store: &mut Store, lock: &WriteLock) -> Result<Tip> {
    catch_up(store, lock)?;
    Ok(match index::head(&store.db)? {
        Some(head) => Tip {
            commit: Some(head.commit),
            tree: head.tree,
            seq: head.seq,
        },
        None => Tip {
            commit: None,
            tree: odb::empty_tree(),
            seq: 0,
        },
    })
}

/// Records `changes` as one event, unless they amount to nothing. Writes objects,
/// then moves the ledger ref (compare-and-swap), then commits the index rows and
/// the `cache` updates in one SQLite transaction, which also closes the intent
/// of the tool call in `meta`. Returns the event's sequence number.
pub fn record(
    store: &mut Store,
    lock: &WriteLock,
    meta: &EventMeta,
    changes: &[FileChange],
    cache: &[CacheUpdate],
) -> Result<Option<i64>> {
    let tip = tip(store, lock)?;
    let mut changes: Vec<&FileChange> = changes.iter().filter(|c| c.before != c.after).collect();
    let (displaced, forget) = displaced(store.odb()?, tip.tree, &changes)?;
    if !displaced.is_empty() {
        changes.extend(&displaced);
        changes.sort_by(|a, b| a.path.cmp(&b.path));
    }
    let tree = if changes.is_empty() {
        tip.tree
    } else {
        let edits = changes.iter().map(|c| TreeEdit {
            path: c.path.clone(),
            entry: c.after,
        });
        store.odb()?.edit_tree(tip.tree, edits.collect())?
    };
    let close_intent = |conn: &Connection| -> Result<()> {
        if let Some(id) = &meta.tool_use_id {
            conn.prepare_cached("DELETE FROM intents WHERE tool_use_id = ?1")?
                .execute([id])?;
        }
        Ok(())
    };
    if tree == tip.tree && tip.commit.is_some() {
        if !cache.is_empty() || meta.tool_use_id.is_some() {
            let tx = index::write_tx(&mut store.db)?;
            state::apply(&tx, cache)?;
            close_intent(&tx)?;
            tx.commit()?;
        }
        return Ok(None);
    }

    let odb = store.odb()?;
    let seq = tip.seq + 1;
    let mut ts_ns = now_ns();
    if let Some(at_ns) = meta.at_ns {
        // Time never runs backwards in the ledger.
        let last = index::event(&store.db, tip.seq)?.map_or(0, |e| e.ts_ns);
        ts_ns = at_ns.clamp(last.min(ts_ns), ts_ns);
    }
    let message = commit_message(seq, ts_ns, meta, &changes);
    let parents: Vec<ObjectId> = tip.commit.into_iter().collect();
    let commit = odb.write_commit(tree, &parents, &message, ts_ns / 1_000_000_000)?;
    odb.update_ref(LEDGER_REF, commit, tip.commit)?;

    let bulk = changes.len() > BULK_ABOVE;
    let rows: Vec<PathRow> = if bulk {
        Vec::new()
    } else {
        changes.iter().map(|c| path_row(odb, seq, c)).collect()
    };
    let tx = index::write_tx(&mut store.db)?;
    index::insert_event(
        &tx,
        &Event {
            seq,
            commit_oid: commit,
            ts_ns,
            before_tree: tip.commit.map(|_| tip.tree),
            after_tree: tree,
            cause: meta.cause.clone(),
            actor: meta.actor.clone(),
            session_id: meta.session_id.clone(),
            turn: meta.turn,
            prompt_id: meta.prompt_id.clone(),
            agent_id: meta.agent_id.clone(),
            agent_type: meta.agent_type.clone(),
            tool: meta.tool.clone(),
            tool_use_id: meta.tool_use_id.clone(),
            lane: "main",
            note: meta.note.clone(),
            ambiguous: meta.ambiguous.clone(),
            files: changes.len(),
            bulk: bulk.then(|| changes[0].path.clone()),
        },
    )?;
    for row in &rows {
        index::insert_path(&tx, row)?;
    }
    state::apply(&tx, &forget)?;
    state::apply(&tx, cache)?;
    close_intent(&tx)?;
    tx.commit()?;
    Ok(Some(seq))
}

/// Files that are gone because something else took their place, where `changes`
/// does not say so: a new file where a directory was, or a file in a directory
/// where a file was. A scan notices both, but hooks look at single paths.
fn displaced(
    odb: &Odb,
    base: ObjectId,
    changes: &[&FileChange],
) -> Result<(Vec<FileChange>, Vec<CacheUpdate>)> {
    let mut gone: BTreeMap<String, Entry> = BTreeMap::new();
    let mut forget = Vec::new();
    if base == odb::empty_tree() {
        return Ok((Vec::new(), forget));
    }
    let mut checked: HashSet<&str> = HashSet::new();
    for change in changes {
        if change.before.is_some() || change.after.is_none() {
            continue;
        }
        let path = change.path.as_str();
        if odb.is_dir_at(base, path)? {
            forget.push(CacheUpdate::Below(path.to_string()));
            gone.extend(odb.flatten_scoped(base, std::slice::from_ref(&change.path))?);
        }
        let mut dir = state::split(path).0;
        while !dir.is_empty() && checked.insert(dir) {
            if let Some(entry) = odb.entry_at(base, dir)? {
                forget.push(CacheUpdate::File(dir.to_string(), None));
                gone.insert(dir.to_string(), entry);
            }
            dir = state::split(dir).0;
        }
    }
    if !gone.is_empty() {
        for change in changes {
            gone.remove(&change.path);
        }
    }
    let gone = gone.into_iter().map(|(path, entry)| FileChange {
        path,
        before: Some(entry),
        after: None,
    });
    Ok((gone.collect(), forget))
}

fn path_row(odb: &Odb, seq: i64, change: &FileChange) -> PathRow {
    let counts = counts_for(odb, change);
    PathRow {
        seq,
        path: change.path.clone(),
        before: change.before,
        after: change.after,
        added: counts.map(|c| c.0),
        removed: counts.map(|c| c.1),
    }
}

fn counts_for(odb: &Odb, change: &FileChange) -> Option<(i64, i64)> {
    const LIMIT: u64 = 1024 * 1024;
    if let (Some(a), Some(b)) = (change.before, change.after)
        && a.oid == b.oid
    {
        return Some((0, 0)); // only the mode changed
    }
    let read = |e: Option<Entry>| -> Option<Vec<u8>> {
        match e {
            None => Some(Vec::new()),
            Some(e) if e.mode == odb::MODE_LINK || odb.size_of(e.oid)? > LIMIT => None,
            Some(e) => odb.read_blob(e.oid).ok(),
        }
    };
    line_counts(&read(change.before)?, &read(change.after)?)
}

fn commit_message(seq: i64, ts_ns: i64, meta: &EventMeta, changes: &[&FileChange]) -> String {
    let subject = match changes.len() {
        0 => meta.cause.clone(),
        1 => format!("{} {}", meta.cause, changes[0].path),
        n => format!("{} {} and {} more", meta.cause, changes[0].path, n - 1),
    };
    let trailers = [
        ("Seq", Some(seq.to_string())),
        ("Ts", Some(ts_ns.to_string())),
        ("Cause", Some(meta.cause.clone())),
        ("Actor", Some(meta.actor.clone())),
        ("Session", meta.session_id.clone()),
        ("Turn", meta.turn.map(|t| t.to_string())),
        ("Prompt", meta.prompt_id.clone()),
        ("Agent-Id", meta.agent_id.clone()),
        ("Agent-Type", meta.agent_type.clone()),
        ("Tool", meta.tool.clone()),
        ("Tool-Use", meta.tool_use_id.clone()),
        ("Ambiguous", meta.ambiguous.clone()),
        ("Note", meta.note.as_ref().map(|n| n.replace('\n', "\\n"))),
    ];
    // A path may hold a line break; it must not start a trailer of its own.
    let mut message = format!("{}\n\n", subject.replace('\n', " "));
    for (key, value) in trailers {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            message.push_str(&format!("Vibesnap-{key}: {}\n", value.replace('\n', " ")));
        }
    }
    message
}

/// Brings the index up to the ledger tip if a crash happened between moving the
/// ref and committing the index rows.
pub fn catch_up(store: &mut Store, _lock: &WriteLock) -> Result<()> {
    let odb = store.odb()?;
    let tip = odb.read_ref(LEDGER_REF)?;
    let head = index::head(&store.db)?;
    let indexed = head.map(|h| h.commit);
    if tip == indexed {
        return Ok(());
    }
    let Some(tip) = tip else {
        return Err(AppError::Git(format!("{LEDGER_REF} is gone")));
    };
    let mut missing = Vec::new();
    let mut cursor = Some(tip);
    while let Some(commit) = cursor.filter(|c| Some(*c) != indexed) {
        let info = odb.read_commit(commit)?;
        cursor = info.parents.first().copied();
        if is_boundary(&info) {
            cursor = None;
        } else {
            missing.push((commit, info));
        }
        if cursor.is_none() && indexed.is_some() {
            // The indexed tip is not an ancestor: the ledger was rewritten elsewhere.
            return reindex(store);
        }
    }
    missing.reverse();
    let rows: Vec<(Event, Vec<FileChange>)> = missing
        .into_iter()
        .map(|(commit, info)| event_from_commit(odb, commit, &info))
        .collect::<Result<_>>()?;
    // The scan cache missed these events too. Have the next scan read the files
    // they touched.
    let mut cache = BTreeMap::new();
    for c in rows.iter().flat_map(|(_, changes)| changes) {
        cache.insert(c.path.clone(), c.after.map(|_| None));
    }
    let cache: Vec<CacheUpdate> = cache
        .into_iter()
        .map(|(path, known)| CacheUpdate::File(path, known))
        .collect();
    let rows = with_path_rows(odb, rows);
    let tx = index::write_tx(&mut store.db)?;
    insert_all(&tx, &rows)?;
    state::apply(&tx, &cache)?;
    tx.commit()?;
    Ok(())
}

fn with_path_rows(odb: &Odb, events: Vec<(Event, Vec<FileChange>)>) -> Vec<(Event, Vec<PathRow>)> {
    events
        .into_iter()
        .map(|(event, changes)| {
            let rows = match event.bulk {
                Some(_) => Vec::new(),
                None => changes
                    .iter()
                    .map(|c| path_row(odb, event.seq, c))
                    .collect(),
            };
            (event, rows)
        })
        .collect()
}

fn insert_all(conn: &Connection, events: &[(Event, Vec<PathRow>)]) -> Result<()> {
    for (event, rows) in events {
        index::insert_event(conn, event)?;
        for row in rows {
            index::insert_path(conn, row)?;
        }
    }
    Ok(())
}

/// Folds the WAL back into the database and truncates it, after large writes.
pub fn checkpoint(db: &Connection) {
    let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
}

fn event_from_commit(
    odb: &Odb,
    commit: ObjectId,
    info: &odb::CommitInfo,
) -> Result<(Event, Vec<FileChange>)> {
    let t = odb::parse_trailers(&info.message);
    let get = |k: &str| t.get(&format!("Vibesnap-{k}")).cloned();
    let before_tree = match info.parents.first() {
        Some(p) => Some(odb.read_commit(*p)?.tree),
        None => None,
    };
    let seq: i64 = get("Seq")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| msg(format!("ledger commit {commit} has no sequence number")))?;
    let before = before_tree.unwrap_or_else(odb::empty_tree);
    let changes: Vec<FileChange> = odb
        .diff_trees(before, info.tree, &[])?
        .into_iter()
        .map(|c| FileChange {
            path: c.path,
            before: c.before,
            after: c.after,
        })
        .collect();
    let event = Event {
        seq,
        commit_oid: commit,
        ts_ns: get("Ts").and_then(|s| s.parse().ok()).unwrap_or_default(),
        before_tree,
        after_tree: info.tree,
        cause: get("Cause").unwrap_or_else(|| "unknown".into()),
        actor: get("Actor").unwrap_or_else(|| "unknown".into()),
        session_id: get("Session"),
        turn: get("Turn").and_then(|s| s.parse().ok()),
        prompt_id: get("Prompt"),
        agent_id: get("Agent-Id"),
        agent_type: get("Agent-Type"),
        tool: get("Tool"),
        tool_use_id: get("Tool-Use"),
        lane: "main",
        note: get("Note").map(|n| n.replace("\\n", "\n")),
        ambiguous: get("Ambiguous"),
        files: changes.len(),
        bulk: (changes.len() > BULK_ABOVE).then(|| changes[0].path.clone()),
    };
    Ok((event, changes))
}

/// Rebuilds events, paths and turn spans from the ledger. The next scan reads
/// every file.
pub fn reindex(store: &mut Store) -> Result<()> {
    let odb = store.odb()?;
    let mut commits = Vec::new();
    let mut cursor = odb.read_ref(LEDGER_REF)?;
    while let Some(commit) = cursor {
        let info = odb.read_commit(commit)?;
        cursor = info.parents.first().copied();
        if !is_boundary(&info) {
            commits.push((commit, info));
        }
    }
    commits.reverse();
    let rows = commits
        .iter()
        .map(|(c, info)| event_from_commit(odb, *c, info))
        .collect::<Result<_>>()?;
    let rows = with_path_rows(odb, rows);

    let tx = index::write_tx(&mut store.db)?;
    tx.execute_batch(
        "DELETE FROM events; DELETE FROM event_paths; DELETE FROM spans WHERE kind = 'turn';",
    )?;
    insert_all(&tx, &rows)?;
    // Turn spans: the events of each turn number, starting just before its first event.
    tx.execute(
        "INSERT OR REPLACE INTO spans (id, kind, session_id, number, start_seq, end_seq, start_ns, end_ns)
         SELECT 'turn-' || turn, 'turn', MAX(session_id), turn, MIN(seq) - 1, MAX(seq), MIN(ts_ns), MAX(ts_ns)
         FROM events WHERE turn IS NOT NULL GROUP BY turn",
        [],
    )?;
    state::apply(&tx, &[CacheUpdate::Clear])?;
    tx.commit()?;
    checkpoint(&store.db);
    Ok(())
}

const BOOT: &str = "boot";

/// Notes that everything was written since the system started.
pub fn note_boot(store: &Store) -> Result<()> {
    match boot_id() {
        Some(boot) => index::set_meta(&store.db, BOOT, &boot),
        None => Ok(()),
    }
}

/// After a reboot, which may have been a power cut, looks for damaged objects
/// once and repairs the ledger if there are any.
pub fn check_after_reboot(store: &mut Store, lock: &WriteLock) -> Result<Option<String>> {
    if boot_id().is_none() || index::get_meta(&store.db, BOOT)? == boot_id() {
        return Ok(None);
    }
    let repaired = recover(store, lock)?;
    note_boot(store)?;
    Ok(repaired)
}

/// Repairs the store after damage, which a power cut can cause: objects are not
/// synced to disk one by one. Damaged files are set aside, saving what can still
/// be read from them. If the newest events were lost, goes back to the newest
/// one that is still whole; the next scan records what came after it as one
/// change. If older ones were lost, history starts after them. Says what it did,
/// or returns None if nothing was wrong.
pub fn recover(store: &mut Store, _lock: &WriteLock) -> Result<Option<String>> {
    let repair = store
        .odb()?
        .repair(|pack| super::maintain::index_pack(store, pack))?;
    let mut done = Vec::new();
    if repair.files > 0 {
        // Forget packs that are open already.
        store.odb = Default::default();
        let mut what = format!("took {} damaged files out of use", repair.files);
        if repair.objects > 0 {
            let (saved, objects) = (repair.saved, repair.objects);
            what += &format!(" and saved {saved} of the {objects} objects in them");
        }
        done.push(what);
    }
    let mut whole = HashSet::new();
    let odb = store.odb()?;
    let tip = odb.read_ref(LEDGER_REF).unwrap_or_default();
    if !tip.is_some_and(|tip| read_whole(odb, tip, &mut whole).is_ok()) {
        let seqs: Vec<i64> = store
            .db
            .prepare("SELECT seq FROM events ORDER BY seq DESC")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        if tip.is_some() || !seqs.is_empty() {
            done.push(go_back(store, tip, seqs, &mut whole)?);
        }
    }
    if let Some(what) = drop_lost_history(store, &mut whole)? {
        done.push(what);
    }
    let odb = store.odb()?;
    if let Some(tip) = odb.read_ref(LEDGER_REF)? {
        let files = odb.flatten(odb.read_commit(tip)?.tree)?;
        let lost = files.values().filter(|e| !odb.has_object(e.oid)).count();
        if lost > 0 {
            done.push(format!("the contents of {lost} files were missing"));
        }
    }
    if done.is_empty() {
        return Ok(None);
    }
    // What was lost is written again when the files are read again.
    let tx = index::write_tx(&mut store.db)?;
    state::apply(&tx, &[CacheUpdate::Clear])?;
    tx.commit()?;
    Ok(Some(done.join("; ")))
}

/// Reads a commit if it and all its trees are there. `whole` holds the trees
/// that are known to be.
fn read_whole(
    odb: &Odb,
    commit: ObjectId,
    whole: &mut HashSet<ObjectId>,
) -> Result<odb::CommitInfo> {
    let info = odb.read_commit(commit)?;
    odb.check_trees(info.tree, whole)?;
    Ok(info)
}

/// Makes the newest event in `seqs` that is still whole the tip of the ledger.
/// The index has every event's commit, so it can tell where to go back to.
fn go_back(
    store: &mut Store,
    tip: Option<ObjectId>,
    seqs: Vec<i64>,
    whole: &mut HashSet<ObjectId>,
) -> Result<String> {
    let odb = store.odb()?;
    let mut seq = 0;
    for candidate in seqs {
        if let Some(event) = index::event(&store.db, candidate)?
            && read_whole(odb, event.commit_oid, whole).is_ok()
        {
            odb.force_ref(LEDGER_REF, event.commit_oid)?;
            seq = candidate;
            break;
        }
    }
    if seq == 0 && tip.is_some() {
        odb.delete_ref(LEDGER_REF)?;
    }
    let tx = index::write_tx(&mut store.db)?;
    let lost = tx.execute("DELETE FROM events WHERE seq > ?1", [seq])?;
    tx.execute("DELETE FROM event_paths WHERE seq > ?1", [seq])?;
    tx.execute(
        "UPDATE spans SET start_seq = MIN(start_seq, ?1), end_seq = MIN(end_seq, ?1)",
        [seq],
    )?;
    tx.execute("DELETE FROM intents WHERE pre_seq > ?1", [seq])?;
    tx.commit()?;
    Ok(format!(
        "went back to e:{seq}, because the {lost} events after it were damaged"
    ))
}

/// Walks from the tip to where history starts. Returns the commits of the events
/// on the way, newest first, and whether something before them is missing.
fn walk(odb: &Odb, whole: &mut HashSet<ObjectId>) -> Result<(Vec<Link>, bool)> {
    let mut links = Vec::new();
    let mut cursor = odb.read_ref(LEDGER_REF)?;
    while let Some(commit) = cursor {
        let Ok(info) = read_whole(odb, commit, whole) else {
            return Ok((links, true));
        };
        if is_boundary(&info) {
            break;
        }
        cursor = info.parents.first().copied();
        links.push(Link {
            tree: info.tree,
            message: info.message,
        });
    }
    Ok((links, false))
}

/// An event's commit, without its place in history.
pub struct Link {
    pub tree: ObjectId,
    pub message: String,
}

impl Link {
    fn number(&self, key: &str) -> i64 {
        let trailers = odb::parse_trailers(&self.message);
        let value = trailers.get(&format!("Vibesnap-{key}"));
        value.and_then(|v| v.parse().ok()).unwrap_or_default()
    }
}

/// Where the part of history that can still be read starts, if some was lost.
pub fn lost_before(store: &Store) -> Result<Option<i64>> {
    let (links, lost) = walk(store.odb()?, &mut HashSet::new())?;
    Ok(lost.then(|| links.last().map_or(0, |link| link.number("Seq"))))
}

/// If events in the middle of history were lost, makes it start after them.
fn drop_lost_history(store: &mut Store, whole: &mut HashSet<ObjectId>) -> Result<Option<String>> {
    let odb = store.odb()?;
    let (mut links, lost) = walk(odb, whole)?;
    if !lost {
        return Ok(None);
    }
    // What the oldest of them changed is not known any more, only its result.
    let Some(first) = links.pop() else {
        return Ok(None);
    };
    let seq = first.number("Seq");
    let tip = if links.is_empty() {
        let meta = EventMeta::cause("baseline", "user");
        let ts_ns = first.number("Ts");
        let message = commit_message(seq, ts_ns, &meta, &[]);
        odb.write_commit(first.tree, &[], &message, ts_ns / 1_000_000_000)?
    } else {
        links.reverse();
        let commits = rebase(odb, Some(first.tree), &links)?;
        *commits.last().expect("there is at least one event")
    };
    odb.force_ref(LEDGER_REF, tip)?;
    reindex(store)?;
    Ok(Some(format!(
        "history before e:{seq} was damaged and is gone"
    )))
}

/// Writes `events` (oldest first) as a history of their own. It starts from a
/// boundary commit that holds the state before the first of them, so that this
/// one can still be diffed and undone. Returns the new commits.
pub fn rebase(odb: &Odb, before: Option<ObjectId>, events: &[Link]) -> Result<Vec<ObjectId>> {
    let mut parent = None;
    if let (Some(before), Some(first)) = (before, events.first()) {
        let seq = first.number("Seq");
        let message = format!("history before e:{seq} was pruned\n\n{BOUNDARY_TRAILER}: true\n");
        let seconds = first.number("Ts") / 1_000_000_000;
        parent = Some(odb.write_commit(before, &[], &message, seconds)?);
    }
    let mut commits = Vec::with_capacity(events.len());
    for event in events {
        let parents: Vec<ObjectId> = parent.into_iter().collect();
        let seconds = event.number("Ts") / 1_000_000_000;
        let commit = odb.write_commit(event.tree, &parents, &event.message, seconds)?;
        commits.push(commit);
        parent = Some(commit);
    }
    Ok(commits)
}

/// The files under `scope` that an event changed, by path.
pub fn paths_of(store: &Store, event: &Event, scope: &[String]) -> Result<Vec<PathRow>> {
    if event.bulk.is_none() {
        let mut rows = index::path_rows(&store.db, "seq = ?1", [event.seq])?;
        rows.retain(|r| crate::paths::in_scope(&r.path, scope));
        return Ok(rows);
    }
    let changes = store
        .odb()?
        .diff_trees(event.before(), event.after_tree, scope)?;
    Ok(changes
        .into_iter()
        .map(|c| PathRow {
            seq: event.seq,
            path: c.path,
            before: c.before,
            after: c.after,
            added: None,
            removed: None,
        })
        .collect())
}

/// Every change to `path` itself in `from < seq <= to`, oldest first.
pub fn path_history(store: &Store, path: &str, from: i64, to: i64) -> Result<Vec<PathRow>> {
    let range = params![path, from, to];
    let mut rows = index::path_rows(&store.db, "path = ?1 AND seq > ?2 AND seq <= ?3", range)?;
    for event in bulk_events(store, from, to)? {
        let of_path = paths_of(store, &event, &[path.to_string()])?;
        rows.extend(of_path.into_iter().filter(|r| r.path == path));
    }
    rows.sort_by_key(|r| r.seq);
    Ok(rows)
}

/// The events in `from < seq <= to` whose files are not in the index.
pub fn bulk_events(store: &Store, from: i64, to: i64) -> Result<Vec<Event>> {
    let range = "bulk IS NOT NULL AND seq > ?1 AND seq <= ?2";
    index::events_where(&store.db, range, [from, to])
}

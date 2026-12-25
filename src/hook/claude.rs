//! Claude Code hook payloads mapped onto events.
//!
//! Rule: reconcile before, attribute after. Before an agent acts, whatever
//! changed since the last event is recorded as `external`; the agent's own
//! event then holds only its own changes.

use super::{drain_inbox, enqueue, log_error};
use crate::error::{AppError, Result, msg};
use crate::fsutil::now_ns;
use crate::paths::resolve_from;
use crate::store::index;
use crate::store::ledger::{self, EventMeta};
use crate::store::lock::{self, WriteLock};
use crate::store::odb::{Entry, MODE_FILE, parse_oid};
use crate::store::{Store, maintain};
use crate::wc::dir::{Dir, FileStat, mode_of};
use crate::wc::scan::{self, new_oracle, read_paths, reconcile, reconcile_as};
use crate::wc::state::{self, CacheUpdate};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

const EDIT_TOOLS: &[&str] = &["Edit", "MultiEdit", "Write", "NotebookEdit"];
const LOCK_WAIT: Duration = Duration::from_millis(50);
const LATE: &str = "recorded late while the store was busy; may include other changes";

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

pub fn handle(input: &str) -> Result<Option<String>> {
    let trace = std::env::var_os("VIBESNAP_TRACE").is_some();
    let t0 = std::time::Instant::now();
    let payload: Value =
        serde_json::from_str(input).map_err(|e| msg(format!("bad hook payload: {e}")))?;
    let event = str_of(&payload, "hook_event_name")
        .unwrap_or_default()
        .to_string();
    let cwd = str_of(&payload, "cwd")
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| msg("no working directory"))?;
    let root = match Store::discover(&cwd) {
        Some(root) => root,
        None if event == "SessionStart" => match auto_init_root(&cwd) {
            Some(root) => {
                Store::init(&root)?;
                root
            }
            None => return Ok(None),
        },
        None => return Ok(None),
    };
    let mut store = Store::open(&root)?;
    let result = (|| -> Result<Option<String>> {
        if str_of(&payload, "hook_event_name") == Some("Stop") {
            // Apply queued edits first so they land inside the turn being closed;
            // if the store stays busy, close the turn anyway.
            let lock = lock::try_lock_for(&store.vibe, LOCK_WAIT)?;
            if let Some(lock) = &lock
                && let Err(e) = drain_inbox(&mut store, lock)
            {
                log_error(&store, &event, &e);
            }
            return apply(&mut store, lock.as_ref(), &payload, None);
        }
        if needs_lock(&payload) {
            match lock::try_lock_for(&store.vibe, LOCK_WAIT)? {
                Some(lock) => {
                    let record = |store: &mut Store| {
                        drain_inbox(store, &lock)?;
                        apply(store, Some(&lock), &payload, None)
                    };
                    let result = record(&mut store);
                    // Objects can be missing after a power cut. Repair the
                    // ledger rather than fail on every event from now on.
                    if let Err(AppError::Git(_)) = &result
                        && let Some(what) = ledger::recover(&mut store, &lock)?
                    {
                        log_error(&store, &event, &format!("repaired the ledger: {what}"));
                        return record(&mut store);
                    }
                    result
                }
                None => {
                    let left = left_behind(&store, &payload).unwrap_or_default();
                    enqueue(&store, "claude", &payload, left)?;
                    Ok(None)
                }
            }
        } else {
            apply(&mut store, None, &payload, None)
        }
    })();
    maintain::start_if_due(&store);
    if trace {
        eprintln!("trace: hook done {:?}", t0.elapsed());
    }
    match result {
        Ok(output) => Ok(output),
        Err(e) => {
            log_error(&store, &event, &e);
            Ok(None)
        }
    }
}

fn tool_name(payload: &Value) -> &str {
    str_of(payload, "tool_name").unwrap_or_default()
}

fn needs_lock(payload: &Value) -> bool {
    match str_of(payload, "hook_event_name").unwrap_or_default() {
        "SessionStart" => str_of(payload, "source") != Some("compact"),
        "UserPromptSubmit" => true,
        "PreToolUse" => tool_name(payload) == "Bash",
        "PostToolUse" => tool_name(payload) == "Bash" || EDIT_TOOLS.contains(&tool_name(payload)),
        _ => false,
    }
}

/// The git top level above `cwd`, if a store may be created there.
fn auto_init_root(cwd: &Path) -> Option<PathBuf> {
    let config = crate::config::Config::load();
    if !config.auto_init {
        return None;
    }
    let top = cwd
        .ancestors()
        .find(|d| d.join(".git").exists())?
        .to_path_buf();
    let max = config.auto_init_max_files;
    if scan::count_files(&top, &config, max) > max {
        return None;
    }
    Some(top)
}

/// Turn number and id for the current turn of a session.
fn current_turn(store: &Store, payload: &Value) -> Result<Option<(String, i64)>> {
    if let Some(prompt) = str_of(payload, "prompt_id")
        && let Some(span) = index::span(&store.db, prompt)?
    {
        return Ok(Some((span.id, span.number.unwrap_or_default())));
    }
    let session = str_of(payload, "session_id");
    Ok(store
        .db
        .query_row(
            "SELECT id, number FROM spans WHERE kind = 'turn' AND (?1 IS NULL OR session_id = ?1)
             ORDER BY start_seq DESC, start_ns DESC LIMIT 1",
            [session],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?.unwrap_or_default(),
                ))
            },
        )
        .optional()?)
}

fn meta_for(store: &Store, payload: &Value, cause: &str, actor: &str) -> Result<EventMeta> {
    let agent = actor == "agent";
    Ok(EventMeta {
        cause: cause.into(),
        actor: actor.into(),
        session_id: str_of(payload, "session_id").map(String::from),
        turn: current_turn(store, payload)?.map(|(_, n)| n),
        prompt_id: str_of(payload, "prompt_id").map(String::from),
        agent_id: if agent {
            str_of(payload, "agent_id").map(String::from)
        } else {
            None
        },
        agent_type: if agent {
            str_of(payload, "agent_type").map(String::from)
        } else {
            None
        },
        tool: if agent {
            str_of(payload, "tool_name").map(String::from)
        } else {
            None
        },
        tool_use_id: if agent {
            str_of(payload, "tool_use_id").map(String::from)
        } else {
            None
        },
        note: None,
        ambiguous: None,
        at_ns: None,
    })
}

fn tool_path(store: &Store, payload: &Value) -> Option<String> {
    let input = payload.get("tool_input")?;
    let path = str_of(input, "file_path").or_else(|| str_of(input, "notebook_path"))?;
    let cwd = str_of(payload, "cwd")
        .map(PathBuf::from)
        .unwrap_or_else(|| store.root.clone());
    resolve_from(&store.root, &cwd, Path::new(path))
        .ok()
        .filter(|p| !p.is_empty())
}

fn cause_of(tool: &str) -> &'static str {
    match tool {
        "Write" => "write",
        "NotebookEdit" => "notebook",
        "Bash" => "bash",
        _ => "edit",
    }
}

fn require(lock: Option<&WriteLock>) -> Result<&WriteLock> {
    lock.ok_or_else(|| msg("internal: writer lock not held"))
}

/// Handles one payload. `lock` is held for the events that write to the ledger.
/// `late` is set for one that had to be queued.
pub fn apply(
    store: &mut Store,
    lock: Option<&WriteLock>,
    payload: &Value,
    late: Option<&Late>,
) -> Result<Option<String>> {
    let event = str_of(payload, "hook_event_name").unwrap_or_default();
    let session = str_of(payload, "session_id").map(String::from);
    match event {
        "SessionStart" => {
            if str_of(payload, "source") == Some("compact") {
                let (lines, _) = crate::cli::recap_text(store, false, 40)?;
                if lines.is_empty() {
                    return Ok(None);
                }
                let context = format!(
                    "vibesnap recap of this session's file changes (query more with `vs log`, `vs diff turn-N`):\n{}",
                    lines.join("\n")
                );
                return Ok(Some(
                    json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": context}})
                        .to_string(),
                ));
            }
            let lock = require(lock)?;
            if let Some(what) = ledger::check_after_reboot(store, lock)? {
                log_error(store, event, &format!("repaired the ledger: {what}"));
            }
            // A session starts from a full look at the tree, in case something
            // got past the scan cache.
            let external = EventMeta::cause("external", "external");
            reconcile_as(store, lock, &external, true)?;
            open_session(store, session.as_deref())?;
            Ok(None)
        }
        "UserPromptSubmit" => {
            let lock = require(lock)?;
            let last = index::last_seq(&store.db)?;
            store.db.execute(
                "UPDATE spans SET end_seq = ?1, end_ns = ?2 WHERE kind = 'turn' AND end_seq IS NULL AND (?3 IS NULL OR session_id = ?3)",
                params![last, now_ns(), session],
            )?;
            // This session's tool calls are over; other sessions' may not be.
            store
                .db
                .execute("DELETE FROM intents WHERE session_id IS ?1", [&session])?;
            reconcile(store, lock, &EventMeta::cause("external", "external"))?;
            open_session(store, session.as_deref())?;
            let last = index::last_seq(&store.db)?;
            let number: i64 = store.db.query_row(
                "SELECT COALESCE(MAX(number), 0) + 1 FROM spans WHERE kind = 'turn'",
                [],
                |r| r.get(0),
            )?;
            let id = str_of(payload, "prompt_id")
                .map(String::from)
                .unwrap_or_else(|| format!("{}:{number}", session.as_deref().unwrap_or("session")));
            store.db.execute(
                "INSERT OR IGNORE INTO spans (id, kind, parent, session_id, number, start_seq, start_ns)
                 VALUES (?1, 'turn', ?2, ?2, ?3, ?4, ?5)",
                params![id, session, number, last, now_ns()],
            )?;
            Ok(None)
        }
        "PreToolUse" => {
            let tool = tool_name(payload);
            if tool == "Bash" && late.is_some() {
                // Applied late, this scan would record the command's own
                // changes as external. Skip it and flag the command instead.
                if let Some(id) = str_of(payload, "tool_use_id") {
                    index::set_meta(&store.db, &format!("unseparated:{id}"), "1")?;
                }
            } else if tool == "Bash" {
                reconcile(
                    store,
                    require(lock)?,
                    &EventMeta::cause("external", "external"),
                )?;
            } else if EDIT_TOOLS.contains(&tool)
                && let (Some(rel), Some(id)) =
                    (tool_path(store, payload), str_of(payload, "tool_use_id"))
            {
                open_intent(
                    store,
                    &rel,
                    id,
                    str_of(payload, "agent_id"),
                    session.as_deref(),
                )?;
            }
            Ok(None)
        }
        "PostToolUse" => {
            let tool = tool_name(payload);
            if EDIT_TOOLS.contains(&tool) {
                let lock = require(lock)?;
                if let Some(rel) = tool_path(store, payload) {
                    record_edit(store, lock, payload, &rel, late)?;
                }
            } else if tool == "Bash" {
                record_bash(store, require(lock)?, payload, late.is_some())?;
            }
            Ok(None)
        }
        "PostToolUseFailure" => {
            if let Some(id) = str_of(payload, "tool_use_id") {
                store
                    .db
                    .execute("DELETE FROM intents WHERE tool_use_id = ?1", [id])?;
            }
            Ok(None)
        }
        "SubagentStart" => {
            let Some(agent_id) = str_of(payload, "agent_id") else {
                return Ok(None);
            };
            let parent = current_turn(store, payload)?.map(|(id, _)| id);
            let last = index::last_seq(&store.db)?;
            store.db.execute(
                "INSERT OR REPLACE INTO spans (id, kind, parent, session_id, agent_type, start_seq, start_ns)
                 VALUES (?1, 'agent', ?2, ?3, ?4, ?5, ?6)",
                params![agent_id, parent, session, str_of(payload, "agent_type"), last, now_ns()],
            )?;
            Ok(None)
        }
        "SubagentStop" => {
            let Some(agent_id) = str_of(payload, "agent_id") else {
                return Ok(None);
            };
            let summary: Option<String> =
                str_of(payload, "last_assistant_message").map(|s| s.chars().take(4000).collect());
            let last = index::last_seq(&store.db)?;
            let updated = store.db.execute(
                "UPDATE spans SET end_seq = ?1, end_ns = ?2, summary = ?3 WHERE id = ?4 AND kind = 'agent'",
                params![last, now_ns(), summary, agent_id],
            )?;
            if updated == 0 {
                // Started before the hooks were installed: record what we know.
                let parent = current_turn(store, payload)?.map(|(id, _)| id);
                store.db.execute(
                    "INSERT OR IGNORE INTO spans (id, kind, parent, session_id, agent_type, start_seq, end_seq, end_ns, summary)
                     VALUES (?1, 'agent', ?2, ?3, ?4, ?5, ?5, ?6, ?7)",
                    params![agent_id, parent, session, str_of(payload, "agent_type"), last, now_ns(), summary],
                )?;
            }
            Ok(None)
        }
        "Stop" => {
            let turn = current_turn(store, payload)?;
            let last = index::last_seq(&store.db)?;
            if let Some((id, _)) = &turn {
                store.db.execute(
                    "UPDATE spans SET end_seq = ?1, end_ns = ?2 WHERE id = ?3",
                    params![last, now_ns(), id],
                )?;
            }
            store
                .db
                .execute("DELETE FROM intents WHERE session_id IS ?1", [&session])?;
            let Some((_, turn)) = turn.filter(|_| late.is_none()) else {
                return Ok(None);
            };
            let Some(offer) = crate::commit::offer(store, turn)? else {
                return Ok(None);
            };
            let ask_agent = store.config.commit_offer == "ask-agent"
                && payload.get("stop_hook_active").and_then(Value::as_bool) != Some(true);
            if ask_agent {
                Ok(Some(
                    json!({"decision": "block", "reason": format!("{offer} Ask the user whether to commit; if yes, run `vs commit turn -m \"<message>\"`.")})
                        .to_string(),
                ))
            } else {
                Ok(Some(json!({"systemMessage": offer}).to_string()))
            }
        }
        _ => Ok(None),
    }
}

fn open_session(store: &Store, session: Option<&str>) -> Result<()> {
    let Some(session) = session else {
        return Ok(());
    };
    let last = index::last_seq(&store.db)?;
    store.db.execute(
        "INSERT OR IGNORE INTO spans (id, kind, session_id, start_seq, start_ns) VALUES (?1, 'session', ?1, ?2, ?3)",
        params![session, last, now_ns()],
    )?;
    Ok(())
}

/// Notes the file's content before an edit tool runs, so that a change made to
/// it in the meantime by someone else is not blamed on the agent.
fn open_intent(
    store: &Store,
    rel: &str,
    tool_use_id: &str,
    agent_id: Option<&str>,
    session: Option<&str>,
) -> Result<()> {
    let root = Dir::root(&store.root)?;
    let Ok(now) = scan::look_up(&root, rel) else {
        return Ok(()); // the tool cannot get there either
    };
    let (known, head, unsure) = {
        let tx = store.db.unchecked_transaction()?;
        let known = state::file(&tx, rel)?;
        let unsure = known.is_none() && state::is_empty(&tx)?;
        (known, index::head(&tx)?, unsure)
    };
    let clean = match (&known, &now) {
        (Some(Some(stat)), Some(now)) => *stat == FileStat::new(now),
        (None, None) => !unsure,
        _ => false,
    };
    let mut changed = None;
    if !clean {
        let mut oracle = new_oracle(store);
        let left_out = match known {
            Some(_) => oracle.is_withheld(rel),
            None => oracle.is_excluded(rel),
        };
        if left_out {
            return Ok(()); // never recorded, so not even noted
        }
        let odb = store.odb()?;
        let now = match now.as_ref().and_then(mode_of) {
            Some(mode) => Some(scan::store_file(store, odb, rel, mode)?),
            None => None,
        };
        let recorded = match head {
            Some(head) => odb.entry_at(head.tree, rel)?,
            None => None,
        };
        changed = (now != recorded).then_some(now);
    }
    let pre = changed.flatten();
    store.db.execute(
        "INSERT OR REPLACE INTO intents (tool_use_id, path, opened_ns, pre_seq, pre_changed, pre_oid, pre_mode, agent_id, session_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            tool_use_id,
            rel,
            now_ns(),
            head.map_or(0, |h| h.seq),
            changed.is_some(),
            pre.as_ref().map(|e| e.oid.as_slice()),
            pre.map(|e| e.mode),
            agent_id,
            session
        ],
    )?;
    Ok(())
}

/// If the file already differed from the ledger when the tool call began, returns
/// the change that someone else made to it, and when the call began.
fn change_before_edit(
    store: &mut Store,
    lock: &WriteLock,
    tool_use_id: &str,
    rel: &str,
) -> Result<Option<(ledger::FileChange, i64)>> {
    let intent = store
        .db
        .query_row(
            "SELECT opened_ns, pre_seq, pre_changed, pre_oid, pre_mode FROM intents WHERE tool_use_id = ?1",
            [tool_use_id],
            |r| {
                let mode: Option<u32> = r.get(4)?;
                let noted = index::oid_at(r, 3)?.map(|oid| Entry {
                    oid,
                    mode: mode.unwrap_or(MODE_FILE),
                });
                let opened_ns: i64 = r.get(0)?;
                let changed: bool = r.get(2)?;
                Ok((opened_ns, r.get::<_, i64>(1)?, changed.then_some(noted)))
            },
        )
        .optional()?;
    let Some((opened_ns, seq, noted)) = intent else {
        return Ok(None);
    };
    let tip = ledger::tip(store, lock)?;
    if noted.is_none() && seq == tip.seq {
        return Ok(None);
    }
    let odb = store.odb()?;
    let pre = match noted {
        // `vs gc` may have dropped it as unreachable in the meantime.
        Some(Some(entry)) if !odb.has_object(entry.oid) => return Ok(None),
        Some(noted) => noted,
        // It was as recorded then. A queued edit from before this one may have
        // been recorded since.
        None => match index::event(&store.db, seq)? {
            Some(event) => odb.entry_at(event.after_tree, rel)?,
            None => return Ok(None),
        },
    };
    let recorded = odb.entry_at(tip.tree, rel)?;
    if pre == recorded || moved_on(store, rel, opened_ns, recorded)? {
        return Ok(None);
    }
    let change = ledger::FileChange {
        path: rel.to_string(),
        before: recorded,
        after: pre,
    };
    Ok(Some((change, opened_ns)))
}

/// Whether what is recorded for a file has changed since a point in time. Then
/// the ledger is ahead of anything noted at that time.
fn moved_on(store: &Store, rel: &str, since_ns: i64, recorded: Option<Entry>) -> Result<bool> {
    let seq: Option<i64> = store
        .db
        .query_row(
            "SELECT seq FROM events WHERE ts_ns <= ?1 ORDER BY seq DESC LIMIT 1",
            [since_ns],
            |r| r.get(0),
        )
        .optional()?;
    match seq.map(|seq| index::event(&store.db, seq)).transpose()? {
        Some(Some(then)) => Ok(store.odb()?.entry_at(then.after_tree, rel)? != recorded),
        _ => Ok(true),
    }
}

/// An event that is recorded some time after it happened, because the store was
/// busy.
pub struct Late {
    /// When it was queued.
    pub queued_ns: i64,
    /// What the edit left in its file, if that was noted.
    pub left: Option<Left>,
}

/// A file right after an edit. By the time a queued edit is recorded, someone
/// else may have changed the file again.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum Left {
    File { blob: String, mode: u32 },
    Gone,
}

/// Notes what an edit left behind, before it is queued. The blob needs no lock.
fn left_behind(store: &Store, payload: &Value) -> Result<Option<Left>> {
    if str_of(payload, "hook_event_name") != Some("PostToolUse")
        || !EDIT_TOOLS.contains(&tool_name(payload))
    {
        return Ok(None);
    }
    let Some(rel) = tool_path(store, payload) else {
        return Ok(None);
    };
    if new_oracle(store).is_excluded(&rel) {
        return Ok(None);
    }
    let Some(st) = scan::look_up(&Dir::root(&store.root)?, &rel)? else {
        return Ok(Some(Left::Gone));
    };
    let Some(mode) = mode_of(&st) else {
        return Ok(None);
    };
    let entry = scan::store_file(store, store.odb()?, &rel, mode)?;
    Ok(Some(Left::File {
        blob: entry.oid.to_string(),
        mode,
    }))
}

/// The change a queued edit made, going by what it left behind. None if that is
/// not known, or if the ledger has something newer for the file already.
fn change_by_late_edit(
    store: &mut Store,
    lock: &WriteLock,
    rel: &str,
    late: &Late,
) -> Result<Option<ledger::FileChange>> {
    let after = match &late.left {
        None => return Ok(None),
        Some(Left::Gone) => None,
        Some(Left::File { blob, mode }) => Some(Entry {
            oid: parse_oid(blob)?,
            mode: *mode,
        }),
    };
    let tip = ledger::tip(store, lock)?;
    let odb = store.odb()?;
    // `vs gc` may have dropped it as unreachable in the meantime.
    if after.is_some_and(|e| !odb.has_object(e.oid)) {
        return Ok(None);
    }
    let before = odb.entry_at(tip.tree, rel)?;
    if moved_on(store, rel, late.queued_ns, before)? {
        return Ok(None);
    }
    Ok(Some(ledger::FileChange {
        path: rel.to_string(),
        before,
        after,
    }))
}

fn record_edit(
    store: &mut Store,
    lock: &WriteLock,
    payload: &Value,
    rel: &str,
    late: Option<&Late>,
) -> Result<()> {
    // Not known to be right, so the next scan has to read the file.
    let read_again = |change: &ledger::FileChange| {
        CacheUpdate::File(change.path.clone(), change.after.map(|_| None))
    };
    let known = match late {
        Some(late) => change_by_late_edit(store, lock, rel, late)?.is_some(),
        None => true,
    };
    if known
        && let Some(id) = str_of(payload, "tool_use_id")
        && let Some((change, opened_ns)) = change_before_edit(store, lock, id, rel)?
    {
        let cache = read_again(&change);
        let mut meta = meta_for(store, payload, "external", "external")?;
        meta.at_ns = late.map(|_| opened_ns);
        meta.note = Some("changed before the agent's edit".into());
        ledger::record(store, lock, &meta, &[change], &[cache])?;
    }
    let mut meta = meta_for(store, payload, cause_of(tool_name(payload)), "agent")?;
    let late_change = match late {
        Some(late) => change_by_late_edit(store, lock, rel, late)?,
        None => None,
    };
    let (changes, cache) = match late_change {
        Some(change) => {
            meta.at_ns = late.map(|late| late.queued_ns);
            let cache = read_again(&change);
            (vec![change], vec![cache])
        }
        None => {
            if late.is_some() {
                meta.ambiguous = Some(LATE.into());
            }
            read_paths(store, lock, &[rel.to_string()])?
        }
    };
    ledger::record(store, lock, &meta, &changes, &cache)?;
    Ok(())
}

fn record_bash(store: &mut Store, lock: &WriteLock, payload: &Value, queued: bool) -> Result<()> {
    let mut meta = meta_for(store, payload, "bash", "agent")?;
    let unseparated = match str_of(payload, "tool_use_id") {
        Some(id) => {
            store.db.execute(
                "DELETE FROM meta WHERE key = ?1",
                [format!("unseparated:{id}")],
            )? > 0
        }
        None => false,
    };
    if queued || unseparated {
        meta.ambiguous = Some(LATE.into());
    }
    let diff = payload
        .get("tool_response")
        .and_then(|r| r.get("bashEditDiff"));
    let listed: Option<Vec<String>> = diff.and_then(|d| {
        let flag = |k: &str| d.get(k).and_then(Value::as_bool).unwrap_or(false);
        if flag("unavailable") || flag("skipped") {
            return None;
        }
        let files = d.get("changedFiles")?.as_array()?;
        if files.is_empty() || files.len() >= 200 {
            return None;
        }
        let cwd = str_of(payload, "cwd")
            .map(PathBuf::from)
            .unwrap_or_else(|| store.root.clone());
        Some(
            files
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|p| resolve_from(&store.root, &cwd, Path::new(p)).ok())
                .filter(|p| !p.is_empty())
                .collect(),
        )
    });
    if meta.ambiguous.is_none()
        && diff.and_then(|d| d.get("shared")).and_then(Value::as_bool) == Some(true)
    {
        meta.ambiguous = Some("concurrent shell commands".into());
    }
    match listed {
        Some(paths) => {
            let (changes, cache) = read_paths(store, lock, &paths)?;
            ledger::record(store, lock, &meta, &changes, &cache)?;
        }
        None => {
            reconcile(store, lock, &meta)?;
        }
    }
    Ok(())
}

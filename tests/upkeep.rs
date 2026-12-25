//! The store itself: packing in the background, repair, upgrades, and events
//! too large to list.

mod common;

use common::Project;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// `git` on the store, which has to be a valid repository for it.
fn store_git(p: &Project, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("--git-dir")
        .arg(p.path(".vibe"))
        // HEAD is the ledger, so that `git log` shows it.
        .args(["-c", "fsck.badHeadTarget=ignore"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn loose_objects(p: &Project) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for shard in fs::read_dir(p.path(".vibe/objects")).unwrap() {
        let shard = shard.unwrap();
        if shard.file_name().len() == 2 {
            out.extend(
                fs::read_dir(shard.path())
                    .unwrap()
                    .map(|f| f.unwrap().path()),
            );
        }
    }
    out
}

/// The objects in the store itself, without those borrowed from `.git`.
fn own_objects(p: &Project) -> Vec<String> {
    let alternates = p.path(".vibe/objects/info/alternates");
    let borrowed = fs::read(&alternates).unwrap();
    fs::remove_file(&alternates).unwrap();
    let all = store_git(p, &["cat-file", "--batch-all-objects", "--batch-check"]);
    fs::write(&alternates, borrowed).unwrap();
    all.lines().map(String::from).collect()
}

fn edit_lines(p: &Project, path: &str, n: usize) {
    for i in 0..n {
        p.edit("Edit", path, &format!("e{i}"), None, || {
            p.write(path, &format!("line {i}\n{}", "same\n".repeat(20)))
        });
    }
}

#[test]
fn maintenance_packs_the_store_and_loses_nothing() {
    let p = Project::git();
    p.configure("auto_maintain = false");
    let p = p.init();
    p.prompt("p1");
    edit_lines(&p, "src/a.rs", 5);
    let db = rusqlite::Connection::open(p.path(".vibe/index.db")).unwrap();
    // As if the last packing was long ago.
    db.execute(
        "INSERT OR REPLACE INTO meta VALUES ('packed_at_seq', '-1000')",
        [],
    )
    .unwrap();
    drop(db);
    assert!(!loose_objects(&p).is_empty());
    let own = own_objects(&p);
    p.ok(".", &["maintain"]);
    assert_eq!(loose_objects(&p), Vec::<PathBuf>::new());
    assert_eq!(
        own_objects(&p),
        own,
        "keeps what it had and borrows the same"
    );
    store_git(&p, &["fsck", "--full", "--strict"]);
    assert_eq!(p.log(&[]).len(), 6);
    assert_eq!(
        p.ok(".", &["show", "src/a.rs@@-2"]),
        format!("line 2\n{}", "same\n".repeat(20))
    );
    // Recording goes on in the packed store.
    edit_lines(&p, "src/b.rs", 2);
    assert_eq!(p.log(&[]).len(), 8);
    p.ok(".", &["doctor"]);
}

#[test]
fn maintenance_starts_by_itself_and_can_be_turned_off() {
    let run = |config: &str| {
        let p = Project::git();
        p.configure(config);
        let p = p.init();
        p.prompt("p1");
        edit_lines(&p, "src/a.rs", 40);
        p
    };
    let wal = |p: &Project| fs::metadata(p.path(".vibe/index.db-wal")).unwrap().len();
    let limit = 600 * 1024;
    let p = run("");
    let start = std::time::Instant::now();
    while wal(&p) > limit && start.elapsed().as_secs() < 20 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(wal(&p) <= limit, "{}", wal(&p));
    assert!(p.exists(".vibe/maintain.lock"));
    assert_eq!(p.log(&[]).len(), 41);
    let p = run("auto_maintain = false\n");
    assert!(wal(&p) > limit, "{}", wal(&p));
    assert!(!p.exists(".vibe/maintain.lock"));
}

#[test]
fn large_events_are_kept_whole_but_not_listed() {
    let p = Project::git().init();
    p.prompt("p1");
    let files = 450;
    p.hook(
        json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_use_id": "b1",
                  "tool_input": {"command": "generate"}}),
    );
    for i in 0..files {
        p.write(&format!("gen/d{}/f{i}.txt", i % 7), &format!("file {i}\n"));
    }
    p.hook(
        json!({"hook_event_name": "PostToolUse", "tool_name": "Bash", "tool_use_id": "b1",
                  "tool_input": {"command": "generate"}, "tool_response": {}}),
    );
    let big = p.log(&[])[0].clone();
    assert_eq!(big["files"].as_array().unwrap().len(), files);
    let seq = big["seq"].as_i64().unwrap();
    let text = p.ok(".", &["log"]);
    assert!(text.contains(&format!("and {} more", files - 1)), "{text}");

    // Found by path, blamed, and listed with an author like any other.
    let found = p.log(&["--", "gen/d3/f3.txt"]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["seq"], seq);
    assert_eq!(p.log(&["--", "src"]).len(), 1);
    let blame = p.ok(".", &["blame", "gen/d3/f3.txt"]);
    assert!(blame.contains(&format!("e:{seq}")), "{blame}");
    let diff = p.json(".", &["diff", "@-1", "--stat"]);
    let rows = diff["files"].as_array().unwrap();
    assert_eq!(rows.len(), files);
    assert!(rows.iter().all(|r| r["events"] == json!([seq])), "{rows:?}");

    // A later edit of one of the files, then undo of the large event.
    p.edit("Edit", "gen/d3/f3.txt", "t2", None, || {
        p.write("gen/d3/f3.txt", "edited\n")
    });
    let out = p.run(".", &["undo", &format!("e:{seq}")]);
    assert_eq!(out.status.code(), Some(3), "the edited file is in conflict");
    p.ok(".", &["undo", &format!("e:{}", seq + 1)]);
    assert_eq!(p.read("gen/d3/f3.txt"), "file 3\n");
    p.ok(".", &["undo", &format!("e:{seq}")]);
    assert!(!p.exists("gen"));

    // The same after the index is rebuilt.
    p.ok(".", &["reindex"]);
    assert_eq!(p.log(&["--", "gen/d3/f3.txt"]).len(), 4);
}

#[test]
fn edits_of_secrets_leave_no_trace() {
    let p = Project::git();
    p.write(".env", "TOKEN=before\n");
    p.write("conf/app.local", "KEY=before\n");
    p.write(".gitignore", "*.local\n");
    let p = p.init();
    p.prompt("p1");
    for (i, path) in [".env", "conf/app.local"].iter().enumerate() {
        p.edit("Edit", path, &format!("t{i}"), None, || {
            p.write(path, "TOKEN=after\n")
        });
    }
    p.hook(json!({"hook_event_name": "Stop"}));
    assert_eq!(p.log(&[]).len(), 1);
    // Not even as an unreachable object.
    let all = store_git(&p, &["cat-file", "--batch-all-objects", "--batch"]);
    assert!(!all.contains("TOKEN=") && !all.contains("KEY="), "{all}");
}

fn damage(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    // What a power cut leaves behind: the name, but not the bytes.
    fs::write(path, b"").unwrap();
}

#[test]
fn a_ledger_damaged_by_a_power_cut_repairs_itself() {
    let p = Project::git().init();
    p.prompt("p1");
    edit_lines(&p, "src/a.rs", 3);
    let whole = p.log(&[]);
    let before = loose_objects(&p);
    p.edit("Edit", "src/a.rs", "t9", None, || {
        p.write("src/a.rs", "lost\n")
    });
    for object in loose_objects(&p) {
        if !before.contains(&object) {
            damage(&object);
        }
    }
    let out = p.run(".", &["doctor"]);
    assert_ne!(out.status.code(), Some(0));

    // The next hook goes back to the last whole event and records from there.
    p.edit("Edit", "src/a.rs", "t10", None, || {
        p.write("src/a.rs", "new\n")
    });
    let log = p.log(&[]);
    assert_eq!(log[log.len() - whole.len()..], whole[..]);
    assert!(log.len() > whole.len());
    assert_eq!(p.ok(".", &["show", "src/a.rs@@"]), "new\n");
    store_git(&p, &["fsck", "--full"]);
    // Something was lost, so it is not kept quiet; all else is fine.
    let doctor = p.run(".", &["doctor"]).stdout;
    let doctor = String::from_utf8_lossy(&doctor);
    assert!(doctor.contains("repaired the ledger"), "{doctor}");
    assert_eq!(doctor.matches("FAIL").count(), 1, "{doctor}");
}

#[test]
fn a_damaged_pack_is_replaced() {
    let p = Project::bare();
    for i in 0..200 {
        p.write(&format!("d{}/f{i}", i % 9), &format!("file {i}\n"));
    }
    let p = p.init();
    let packs = fs::read_dir(p.path(".vibe/objects/pack")).unwrap();
    let pack = packs
        .map(|f| f.unwrap().path())
        .find(|f| f.extension().is_some_and(|x| x == "pack"))
        .unwrap();
    damage(&pack);
    // Everything there is looks as if from before a reboot.
    let db = rusqlite::Connection::open(p.path(".vibe/index.db")).unwrap();
    let changed = db.execute("UPDATE meta SET value = 'x' WHERE key = 'boot'", []);
    assert_eq!(changed.unwrap(), 1);
    drop(db);
    p.hook(json!({"hook_event_name": "SessionStart"}));
    p.prompt("p1");
    p.edit("Edit", "d1/f1", "t1", None, || p.write("d1/f1", "new\n"));
    p.hook(json!({"hook_event_name": "Stop"}));
    p.ok(".", &["status"]);
    store_git(&p, &["fsck", "--full"]);
    assert_eq!(p.log(&[]).len(), 2, "no events were lost");
    for i in 0..200 {
        let path = format!("d{}/f{i}", i % 9);
        assert_eq!(p.ok(".", &["show", &format!("{path}@@")]), p.read(&path));
    }
}

#[test]
fn gc_keeps_what_an_edit_in_progress_noted() {
    let p = Project::git().init();
    p.prompt("p1");
    // Someone changes the file between the last event and the agent's edit.
    p.write("src/main.rs", "changed by hand\n");
    let payload = |event: &str| {
        json!({"hook_event_name": event, "tool_name": "Edit", "tool_use_id": "t1",
               "tool_input": {"file_path": p.path("src/main.rs")}, "tool_response": {}})
    };
    p.hook(payload("PreToolUse"));
    p.ok(".", &["gc"]);
    p.write("src/main.rs", "changed by the agent\n");
    p.hook(payload("PostToolUse"));
    let log = p.log(&[]);
    assert_eq!(
        (&log[0]["actor"], &log[1]["actor"]),
        (&json!("agent"), &json!("external"))
    );
    assert_eq!(p.ok(".", &["show", "src/main.rs@@-1"]), "changed by hand\n");
}

#[test]
fn blame_copes_with_old_line_endings() {
    let p = Project::git();
    p.write("old.txt", "one\rtwo\rthree\r");
    let p = p.init();
    p.prompt("p1");
    p.edit("Edit", "old.txt", "t1", None, || {
        p.write("old.txt", "one\rTWO\rthree\r")
    });
    p.edit("Edit", "old.txt", "t2", Some(("a1", "fixer")), || {
        p.write("old.txt", "one\rTWO\rthree\rfour\r")
    });
    let log = p.log(&["--stat"]);
    assert_eq!(log[0]["files"][0]["add"], 1, "{log:?}");
    p.ok(".", &["blame", "old.txt"]);
    p.ok(".", &["overlaps", "--since", "@-2"]);
    p.ok(".", &["gc", "--keep", "0d"]);
    p.ok(".", &["blame", "old.txt"]);
}

fn packs(p: &Project) -> Vec<PathBuf> {
    let files = fs::read_dir(p.path(".vibe/objects/pack")).unwrap();
    files
        .map(|f| f.unwrap().path())
        .filter(|f| f.extension().is_some_and(|x| x == "pack"))
        .collect()
}

fn doctor(p: &Project) -> String {
    String::from_utf8(p.run(".", &["doctor"]).stdout).unwrap()
}

/// Three versions of each file, in one pack.
fn packed_history() -> Project {
    let p = Project::bare();
    for version in 1..=3 {
        for i in 0..100 {
            let text = format!("file {i}, version {version}\n").repeat(20);
            p.write(&format!("d{}/f{i}", i % 9), &text);
        }
        p.ok(".", if version == 1 { &["init"] } else { &["snap"] });
    }
    p.ok(".", &["gc"]);
    assert_eq!(packs(&p).len(), 1);
    p
}

#[test]
fn a_flipped_bit_costs_only_what_it_hit() {
    use std::os::unix::fs::PermissionsExt;
    let p = packed_history();
    let pack = packs(&p).remove(0);
    let mut bytes = fs::read(&pack).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x10;
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o644)).unwrap();
    fs::write(&pack, &bytes).unwrap();

    assert!(doctor(&p).contains("run vs reindex"), "{}", doctor(&p));
    let said = p.ok(".", &["reindex"]);
    assert!(said.contains("saved"), "{said}");
    let readable = |event: i64| {
        let args = |i: i64| format!("d{}/f{i}@e:{event}", i % 9);
        let ok = |i: &i64| p.run(".", &["show", &args(*i)]).status.success();
        (0..100).filter(ok).count()
    };
    // The files as they are now are complete, whatever was hit.
    assert_eq!(readable(3), 100);
    // Delta chains can take a few others along.
    let oldest = p.log(&[]).last().unwrap()["seq"].as_i64().unwrap();
    for event in oldest..3 {
        assert!(readable(event) >= 80, "e:{event}: {}", readable(event));
    }
    assert!(!doctor(&p).contains("FAIL"), "{}", doctor(&p));
    // The damaged pack is still there for whoever wants to try harder.
    let name = pack.file_name().unwrap();
    assert_eq!(fs::read(p.path(".vibe/damaged").join(name)).unwrap(), bytes);
}

#[test]
fn a_pack_that_cannot_be_opened_is_left_alone() {
    use std::os::unix::fs::PermissionsExt;
    let p = packed_history();
    let pack = packs(&p).remove(0);
    let log = p.log(&[]);
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&pack).is_ok() {
        return; // running as root
    }
    assert!(!p.run(".", &["reindex"]).status.success());
    p.prompt("p1");
    assert!(doctor(&p).contains("cannot read"), "{}", doctor(&p));
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(p.log(&[]), log);
    p.ok(".", &["show", "d1/f1@e:1"]);
}

#[test]
fn a_lost_pack_index_is_written_again() {
    let p = packed_history();
    let pack = packs(&p).remove(0);
    damage(&pack.with_extension("idx"));
    p.ok(".", &["reindex"]);
    assert_eq!(p.log(&[]).len(), 3);
    p.ok(".", &["show", "d1/f1@e:1"]);
    assert!(!doctor(&p).contains("FAIL"), "{}", doctor(&p));
}

#[test]
fn missing_contents_are_stored_again() {
    let p = Project::bare();
    p.write("a.txt", "a\n");
    let p = p.init();
    // As if the file never reached the disk.
    let blob = store_git(&p, &["rev-parse", "HEAD:a.txt"]);
    let (shard, name) = blob.trim().split_at(2);
    fs::remove_file(p.path(&format!(".vibe/objects/{shard}/{name}"))).unwrap();
    let db = rusqlite::Connection::open(p.path(".vibe/index.db")).unwrap();
    db.execute("UPDATE meta SET value = 'x' WHERE key = 'boot'", [])
        .unwrap();
    drop(db);
    p.hook(json!({"hook_event_name": "SessionStart"}));
    assert_eq!(p.ok(".", &["show", "a.txt@e:1"]), "a\n");
    assert_eq!(p.log(&[]).len(), 1);
}

#[test]
fn history_starts_after_events_that_were_lost() {
    let p = packed_history();
    for i in 4..=6 {
        p.write("new.txt", &format!("{i}\n"));
        p.ok(".", &["snap"]);
    }
    // Everything up to e:3 is in this pack, the rest is loose. The trees of
    // the later events need some of it, unless they were written again.
    for i in 0..100 {
        p.write(&format!("d{}/f{i}", i % 9), "rewritten\n");
    }
    p.ok(".", &["snap"]);
    p.write("new.txt", "last\n");
    p.ok(".", &["snap"]);
    let old = packs(&p)
        .into_iter()
        .min_by_key(|f| fs::metadata(f).unwrap().modified().unwrap());
    damage(&old.unwrap());

    let before = p.log(&[]);
    assert!(doctor(&p).contains("FAIL"), "{}", doctor(&p));
    let said = p.ok(".", &["reindex"]);
    assert!(said.contains("history before e:7"), "{said}");
    let after = p.log(&[]);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["seq"], before[0]["seq"]);
    assert_eq!(after[0]["files"], before[0]["files"]);
    // It can be undone, so what it was before is known.
    p.ok(".", &["undo", "e:8", "--dry-run"]);
    assert!(!doctor(&p).contains("FAIL"), "{}", doctor(&p));
    // All of it works again.
    p.ok(".", &["reindex"]);
    let gc = p.json(".", &["gc"]);
    assert_eq!(gc["repacked"], true, "{gc}");
    p.write("other.txt", "and on\n");
    p.ok(".", &["snap"]);
    assert_eq!(p.log(&[]).len(), 2);
    p.ok(".", &["undo", "e:8"]);
    assert_eq!(p.read("new.txt"), "6\n");
}

#[test]
fn gc_does_not_block_hooks_while_it_waits() {
    let p = Project::git().init();
    p.prompt("p1");
    let maintenance = fs::File::create(p.path(".vibe/maintain.lock")).unwrap();
    maintenance.lock().unwrap();
    let mut gc = p
        .command(".", &["gc", "--json"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert!(gc.try_wait().unwrap().is_none());
    edit_lines(&p, "src/a.rs", 1);
    let queued = fs::read_dir(p.path(".vibe/inbox")).map_or(0, |dir| dir.count());
    assert_eq!(queued, 0);
    drop(maintenance);
    assert!(gc.wait().unwrap().success());
    assert_eq!(p.log(&[])[0]["actor"], "agent");
}

#[test]
fn a_reset_store_can_be_made_again() {
    let p = Project::git().init();
    p.write(
        ".vibe/objects/pack/tmp_pack_1",
        "from a git that is still running",
    );
    p.ok(".", &["reset", "--confirm"]);
    let left = fs::read_dir(p.root()).unwrap();
    let left = left.filter(|f| {
        let name = f.as_ref().unwrap().file_name();
        name.to_string_lossy().starts_with(".vibe")
    });
    assert_eq!(left.count(), 0);
    p.ok(".", &["init"]);
    assert_eq!(p.log(&[]).len(), 1);

    fs::remove_file(p.path(".vibe/version")).unwrap();
    let out = p.run(".", &["init"]);
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.contains("not a complete store"), "{said}");
}

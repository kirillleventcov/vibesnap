//! Writing a recorded state into the working tree: only files that differ are
//! written (by temp file and rename, keeping mtimes of the rest), and files the
//! state does not have are deleted when the state describes the whole tree.

use super::rules::Oracle;
use crate::fsutil::{remove_empty_parents, symlink_atomic, write_atomic};
use crate::paths::is_safe_path;
use crate::store::Store;
use crate::store::odb::{Entry, MODE_EXEC, MODE_LINK, TreeChange};
use serde::Serialize;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[derive(Debug, Default, Serialize)]
pub struct Applied {
    pub written: Vec<String>,
    pub deleted: Vec<String>,
    pub unchanged: usize,
    pub skipped: Vec<Skipped>,
}

#[derive(Debug, Serialize)]
pub struct Skipped {
    pub path: String,
    pub reason: String,
}

/// Decides whether a path may be written or deleted, before anything changes:
/// deciding as you go would let deleting a `.gitignore` early unprotect the
/// files it ignores.
pub fn blocked(
    root: &Path,
    oracle: &mut Oracle,
    protected: &HashSet<String>,
    path: &str,
) -> Option<String> {
    if !is_safe_path(path) {
        return Some("unsafe path".into());
    }
    if protected.contains(path) {
        return Some(
            "could not be read when the current state was recorded; left untouched".into(),
        );
    }
    if parent_is_symlink(root, path) {
        return Some("a parent directory is a symlink; left untouched".into());
    }
    if fs::symlink_metadata(root.join(path)).is_ok() && oracle.is_excluded(path) {
        return Some("ignored, a secret or too large; left untouched".into());
    }
    None
}

/// True if any directory between the root and `path` is a symlink. Recorded
/// paths never go through one (the walker does not follow them), so writing
/// through one could only land somewhere unrecorded, possibly inside `.git`.
fn parent_is_symlink(root: &Path, path: &str) -> bool {
    let mut dir = root.to_path_buf();
    let parts: Vec<&str> = path.split('/').collect();
    for part in &parts[..parts.len().saturating_sub(1)] {
        dir.push(part);
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Makes `changes` in the working tree, whose recorded state right now is their
/// `before` (the caller records it first). `protected` are files that could not
/// be read then.
pub fn apply(
    store: &Store,
    oracle: &mut Oracle,
    protected: &HashSet<String>,
    changes: &[TreeChange],
) -> Applied {
    let mut out = Applied::default();
    let root = &store.root;
    let mut allowed = Vec::new();
    for change in changes {
        match blocked(root, oracle, protected, &change.path) {
            Some(reason) => out.skip(&change.path, reason),
            None => allowed.push(change),
        }
    }
    // Deletions first: a file may be in the way of a directory.
    for change in allowed.iter().filter(|c| c.after.is_none()) {
        let abs = root.join(&change.path);
        match fs::remove_file(&abs) {
            Ok(()) => {
                remove_empty_parents(root, &abs);
                out.deleted.push(change.path.clone());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => out.skip(&change.path, format!("could not delete: {e}")),
        }
    }
    for change in allowed {
        let Some(entry) = change.after else { continue };
        let abs = root.join(&change.path);
        let existing = fs::symlink_metadata(&abs).ok();
        match write_entry(store, &abs, entry, existing.as_ref()) {
            Ok(()) => out.written.push(change.path.clone()),
            Err(reason) => out.skip(&change.path, reason),
        }
    }
    out
}

impl Applied {
    fn skip(&mut self, path: &str, reason: String) {
        self.skipped.push(Skipped {
            path: path.to_string(),
            reason,
        });
    }
}

pub fn write_entry(
    store: &Store,
    abs: &Path,
    entry: Entry,
    existing: Option<&fs::Metadata>,
) -> std::result::Result<(), String> {
    if existing.is_some_and(|m| m.is_dir()) {
        return Err("a directory is in the way".into());
    }
    let content = store
        .odb()
        .and_then(|odb| odb.read_blob(entry.oid))
        .map_err(|e| e.to_string())?;
    let parent = abs.parent().ok_or("no parent directory")?;
    ensure_parent_inside(&store.root, parent)?;
    fs::create_dir_all(parent).map_err(|e| format!("could not create directory: {e}"))?;
    if entry.mode == MODE_LINK {
        return symlink_atomic(Path::new(OsStr::from_bytes(&content)), abs)
            .map_err(|e| format!("could not link: {e}"));
    }
    let base = existing
        .filter(|m| m.is_file())
        .map(|m| m.permissions().mode() & 0o7777)
        .unwrap_or(0o644);
    let mode = if entry.mode == MODE_EXEC {
        base | ((base & 0o444) >> 2) | 0o100
    } else {
        base & !0o111
    };
    write_atomic(abs, &content, Some(fs::Permissions::from_mode(mode)))
        .map_err(|e| format!("could not write: {e}"))
}

/// Refuses to write through a symlinked directory, or into `.git` or `.vibe`.
fn ensure_parent_inside(root: &Path, parent: &Path) -> std::result::Result<(), String> {
    let mut existing = parent;
    while !existing.exists() {
        existing = existing.parent().ok_or("no existing parent directory")?;
    }
    let canonical = existing
        .canonicalize()
        .map_err(|e| format!("could not resolve parent: {e}"))?;
    match canonical.strip_prefix(root) {
        Ok(rel) if !crate::paths::is_reserved(&crate::paths::to_slash(rel)) => {}
        Ok(_) => return Err("parent directory is inside .git or .vibe".into()),
        Err(_) => return Err("parent directory leads outside the project".into()),
    }
    let rel = parent
        .strip_prefix(root)
        .map_err(|_| "outside the project")?;
    if !rel.as_os_str().is_empty()
        && parent_is_symlink(root, &format!("{}/x", crate::paths::to_slash(rel)))
    {
        return Err("a parent directory is a symlink".into());
    }
    Ok(())
}

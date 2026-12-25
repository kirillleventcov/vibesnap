//! What is never recorded: `.vibe`, `.git`, nested repositories, ignored files,
//! likely secrets and files above the size cap. The scanner and the check for a
//! single path use the same rules.
//!
//! Precedence, strongest first: `.vibeignore`, `.ignore`, `.gitignore` (each
//! with files in deeper directories winning), `.git/info/exclude`, then the
//! user's global excludes file. As in git, a file below an ignored directory
//! cannot be re-included.

use crate::config::Config;
use crate::paths::is_reserved;
use crate::store::GitInfo;
use gix::bstr::ByteSlice;
use gix::glob::pattern::Case;
use gix::glob::{Pattern, wildmatch};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Never recorded even when not ignored: they usually hold credentials.
pub const DEFAULT_SECRET_PATTERNS: &[&str] = &[".env", ".env.*", "*.pem", "*.key"];

/// Strongest first.
pub const IGNORE_FILES: [&str; 3] = [".vibeignore", ".ignore", ".gitignore"];

/// Claude Code's own worktrees are checkouts of this project, not part of it.
const WORKTREES: &str = ".claude/worktrees";

/// The patterns of one ignore file, in order.
#[derive(Debug, Default)]
struct Patterns(Vec<Pattern>);

impl Patterns {
    fn parse(content: &[u8]) -> Patterns {
        let content = content.strip_prefix(b"\xef\xbb\xbf").unwrap_or(content);
        Patterns(content.lines().filter_map(parse_line).collect())
    }

    fn read(path: &Path) -> Patterns {
        fs::read(path)
            .map(|c| Patterns::parse(&c))
            .unwrap_or_default()
    }

    /// Whether the last pattern that matches ignores (true) or re-includes
    /// (false) `path`, which is relative to the directory of the file.
    fn verdict(&self, path: &str, is_dir: bool) -> Option<bool> {
        if self.0.is_empty() {
            return None;
        }
        let basename = path.rfind('/').map(|i| i + 1);
        self.0
            .iter()
            .rev()
            .find(|p| {
                p.matches_repo_relative_path(
                    path.as_bytes().as_bstr(),
                    basename,
                    Some(is_dir),
                    Case::Sensitive,
                    wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
                )
            })
            .map(|p| !p.is_negative())
    }
}

fn parse_line(line: &[u8]) -> Option<Pattern> {
    if line.first() == Some(&b'#') {
        return None;
    }
    // Trailing spaces do not count unless escaped.
    let mut end = line.len();
    while end > 0
        && line[end - 1] == b' '
        && line[..end - 1]
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count()
            % 2
            == 0
    {
        end -= 1;
    }
    Pattern::from_bytes(&line[..end])
}

/// The ignore files of one directory, linked to those of the directories above.
/// Directories without ignore files have no level of their own.
#[derive(Debug)]
pub struct Level {
    /// Length of the directory's path including the trailing slash.
    base: usize,
    files: [Option<Patterns>; IGNORE_FILES.len()],
    up: Chain,
}

pub type Chain = Option<Arc<Level>>;

impl Level {
    /// Reads the ignore files at `present` (indexes into `IGNORE_FILES`) in the
    /// directory `rel`, whose absolute path is `abs`.
    pub fn read(abs: &Path, rel: &str, present: &[usize], up: Chain) -> Chain {
        if present.is_empty() {
            return up;
        }
        let mut files: [Option<Patterns>; IGNORE_FILES.len()] = Default::default();
        for &i in present {
            files[i] = Some(Patterns::read(&abs.join(IGNORE_FILES[i])));
        }
        Some(Arc::new(Level {
            base: if rel.is_empty() { 0 } else { rel.len() + 1 },
            files,
            up,
        }))
    }
}

/// Patterns for files that usually hold credentials.
pub struct Secrets(Patterns);

impl Secrets {
    pub fn new(config: &Config) -> Secrets {
        let patterns = DEFAULT_SECRET_PATTERNS
            .iter()
            .copied()
            .chain(config.secret_patterns.iter().map(String::as_str))
            .filter_map(|p| parse_line(p.as_bytes()));
        Secrets(Patterns(patterns.collect()))
    }

    /// What the patterns say about one path. If nothing, what they say about
    /// its directory (`dir`) counts.
    pub fn verdict(&self, path: &str, is_dir: bool, dir: Option<bool>) -> Option<bool> {
        self.0.verdict(path, is_dir).or(dir)
    }

    /// What the patterns say about a directory, given all of its path.
    pub fn of_dir(&self, path: &str) -> Option<bool> {
        let ends = path.match_indices('/').map(|(i, _)| i);
        ends.chain((!path.is_empty()).then_some(path.len()))
            .fold(None, |verdict, end| {
                self.verdict(&path[..end], true, verdict)
            })
    }

    pub fn is_secret(&self, path: &str) -> bool {
        let dir = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        self.verdict(path, false, self.of_dir(dir)) == Some(true)
    }
}

/// The rules that apply to the whole project.
pub struct Rules {
    exclude: Patterns,
    global: Patterns,
    pub secrets: Secrets,
    pub max_size: u64,
    /// Changes when any of the above does. What an earlier scan left out is
    /// only still right while this is the same.
    pub fingerprint: String,
}

impl Rules {
    pub fn load(config: &Config, git: Option<&GitInfo>) -> Rules {
        let exclude = git.and_then(|g| fs::read(g.exclude_file()).ok());
        let exclude = exclude.unwrap_or_default();
        let global = global_excludes_file(git).and_then(|p| fs::read(p).ok());
        let global = global.unwrap_or_default();
        let mut key = format!("1 {}\n", config.max_file_size).into_bytes();
        for pattern in &config.secret_patterns {
            key.extend_from_slice(pattern.as_bytes());
            key.push(b'\n');
        }
        for part in [&exclude, &global] {
            key.push(0);
            key.extend_from_slice(part);
        }
        Rules {
            exclude: Patterns::parse(&exclude),
            global: Patterns::parse(&global),
            secrets: Secrets::new(config),
            max_size: config.max_file_size,
            fingerprint: crate::store::odb::blob_id(&key)
                .map(|id| id.to_string())
                .unwrap_or_default(),
        }
    }

    /// Whether ignore rules leave out `path`, given that the directory it is in
    /// is not ignored. `chain` holds the ignore files from that directory up.
    pub fn ignored(&self, chain: &Chain, path: &str, is_dir: bool) -> bool {
        for kind in 0..IGNORE_FILES.len() {
            let mut level = chain.as_deref();
            while let Some(l) = level {
                if let Some(patterns) = &l.files[kind]
                    && let Some(verdict) = patterns.verdict(&path[l.base..], is_dir)
                {
                    return verdict;
                }
                level = l.up.as_deref();
            }
        }
        self.exclude
            .verdict(path, is_dir)
            .or_else(|| self.global.verdict(path, is_dir))
            .unwrap_or(false)
    }
}

/// True for directories a scan never enters, whatever the ignore rules say.
pub fn is_off_limits(path: &str, name: &str) -> bool {
    name == ".vibe" || name == ".git" || path == WORKTREES
}

/// Answers "is this one path recorded?" without walking the tree, for hooks.
/// Reads ignore files only when asked, and each at most once.
pub struct Oracle {
    root: PathBuf,
    config: Config,
    git: Option<GitInfo>,
    secrets: Secrets,
    rules: Option<Rules>,
    /// For each directory: its ignore files, or None if it is left out itself.
    dirs: HashMap<String, Option<Chain>>,
}

impl Oracle {
    pub fn new(root: &Path, config: &Config, git: Option<&GitInfo>) -> Oracle {
        Oracle {
            root: root.to_path_buf(),
            config: config.clone(),
            git: git.cloned(),
            secrets: Secrets::new(config),
            rules: None,
            dirs: HashMap::new(),
        }
    }

    pub fn rules(&mut self) -> &Rules {
        self.rules
            .get_or_insert_with(|| Rules::load(&self.config, self.git.as_ref()))
    }

    /// The ignore files that apply in the directory `rel`, or None if it is not
    /// recorded: ignored, reserved, or inside another repository.
    pub fn chain_of(&mut self, rel: &str) -> Option<Chain> {
        if let Some(known) = self.dirs.get(rel) {
            return known.clone();
        }
        let chain = self.find_chain(rel);
        self.dirs.insert(rel.to_string(), chain.clone());
        chain
    }

    fn find_chain(&mut self, rel: &str) -> Option<Chain> {
        let abs = self.root.join(rel);
        let mut up = None;
        if !rel.is_empty() {
            let (parent, name) = rel.rsplit_once('/').unwrap_or(("", rel));
            up = self.chain_of(parent)?;
            if is_off_limits(rel, name)
                || abs.join(".git").symlink_metadata().is_ok()
                || self.rules().ignored(&up, rel, true)
            {
                return None;
            }
        }
        let present: Vec<usize> = (0..IGNORE_FILES.len())
            .filter(|&i| abs.join(IGNORE_FILES[i]).is_file())
            .collect();
        Some(Level::read(&abs, rel, &present, up))
    }

    /// True if `rel` (a file path relative to the root) must not be recorded.
    pub fn is_excluded(&mut self, rel: &str) -> bool {
        if rel.is_empty() || is_reserved(rel) {
            return true;
        }
        let dir = rel.rsplit_once('/').map_or("", |(dir, _)| dir);
        let Some(chain) = self.chain_of(dir) else {
            return true;
        };
        self.rules().ignored(&chain, rel, false) || self.is_withheld(rel)
    }

    /// True if `rel` is a likely secret or too large, ignore rules aside.
    pub fn is_withheld(&self, rel: &str) -> bool {
        if self.secrets.is_secret(rel) {
            return true;
        }
        let max = self.config.max_file_size;
        fs::symlink_metadata(self.root.join(rel)).is_ok_and(|m| m.is_file() && m.len() > max)
    }
}

/// The git configuration files that apply to the project, strongest first.
pub fn git_configs(git: Option<&GitInfo>) -> Vec<PathBuf> {
    let mut configs = Vec::new();
    if let Some(git) = git {
        configs.push(git.git_dir.join("config.worktree"));
        configs.push(git.common_dir.join("config"));
    }
    match env_path("GIT_CONFIG_GLOBAL") {
        Some(path) => configs.push(path),
        None => {
            configs.extend(dirs::home_dir().map(|h| h.join(".gitconfig")));
            configs.extend(user_git_dir().map(|d| d.join("config")));
        }
    }
    configs.push(env_path("GIT_CONFIG_SYSTEM").unwrap_or_else(|| "/etc/gitconfig".into()));
    configs
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `$XDG_CONFIG_HOME/git` or `~/.config/git`.
fn user_git_dir() -> Option<PathBuf> {
    env_path("XDG_CONFIG_HOME")
        .or_else(|| Some(dirs::home_dir()?.join(".config")))
        .map(|dir| dir.join("git"))
}

/// The user's global excludes file: `core.excludesFile` from the first git
/// configuration that sets it, or git's default.
fn global_excludes_file(git: Option<&GitInfo>) -> Option<PathBuf> {
    for config in git_configs(git) {
        let Ok(text) = fs::read_to_string(config) else {
            continue;
        };
        if let Some(value) = excludes_file_in(&text) {
            return Some(match (value.strip_prefix("~/"), dirs::home_dir()) {
                (Some(rest), Some(home)) => home.join(rest),
                _ => PathBuf::from(value),
            });
        }
    }
    Some(user_git_dir()?.join("ignore"))
}

/// `core.excludesFile` in a git configuration file. The last one wins.
fn excludes_file_in(text: &str) -> Option<String> {
    let mut in_core = false;
    let mut found = None;
    for line in text.lines() {
        let mut line = line.trim();
        if let Some(rest) = line.strip_prefix('[') {
            let (section, rest) = rest.split_once(']').unwrap_or((rest, ""));
            in_core = section.trim().eq_ignore_ascii_case("core");
            line = rest.trim();
        }
        if in_core
            && let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("excludesfile")
        {
            let value = value.trim();
            let value = match value.strip_prefix('"').and_then(|v| v.split_once('"')) {
                Some((quoted, _)) => quoted.replace("\\\\", "\\"),
                None => value
                    .split(['#', ';'])
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            };
            found = Some(value).filter(|v| !v.is_empty());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_global_excludes_file() {
        let find = |text| excludes_file_in(text);
        assert_eq!(find("[user]\n\tname = x\n"), None);
        assert_eq!(
            find("[core]\n\tpager = less\n\texcludesFile = ~/.ignore # mine\n"),
            Some("~/.ignore".into())
        );
        assert_eq!(
            find("[Core] ExcludesFile=\"/a b/#c\"\n[diff]\nexcludesfile = no\n"),
            Some("/a b/#c".into())
        );
    }

    /// Compares the rules with `git check-ignore` on a tree of awkward cases.
    #[test]
    fn agrees_with_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, text: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let git = |args: &[&str], input: &str| -> String {
            use std::io::Write;
            let mut child = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .env("HOME", &root)
                .env_remove("XDG_CONFIG_HOME")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input.as_bytes()).unwrap();
            drop(stdin);
            String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
        };
        git(&["init", "-q"], "");
        write(
            ".gitignore",
            "# comment\n\\#hash\n*.log\n!keep.log\nbuild/\n/top\nnode_modules\ndocs/*.txt\n\
             a/**/z\n**/deep/x\nfoo/**\ntrail \nspace\\ \n*.py[co]\n\\!bang\nq?.c\n[ab].h\n\
             /anchored/*.md\nsub/dir/\ncr.txt\r\n!/build/keep\n",
        );
        write("src/.gitignore", "!*.log\n/only-here\nlocal/\n");
        write("src/inner/.gitignore", "*.log\n");
        write(".git/info/exclude", "excluded\n*.swp\n");
        let paths = [
            "x.log",
            "keep.log",
            "src/x.log",
            "src/inner/x.log",
            "build/x",
            "build/keep",
            "src/build/x",
            "top",
            "src/top",
            "node_modules/p/i.js",
            "src/node_modules/i.js",
            "docs/a.txt",
            "docs/n/a.txt",
            "a/z",
            "a/b/z",
            "a/b/c/z",
            "p/deep/x",
            "deep/x",
            "foo/a",
            "foo/b/c",
            "foo2/a",
            "trail",
            "space ",
            "m.pyc",
            "m.py",
            "#hash",
            "!bang",
            "q1.c",
            "q12.c",
            "a.h",
            "c.h",
            "anchored/r.md",
            "src/anchored/r.md",
            "sub/dir/f",
            "src/sub/dir/f",
            "cr.txt",
            "excluded",
            "src/excluded",
            "v.swp",
            "src/only-here",
            "src/inner/only-here",
            "src/local/f",
            "local/f",
            "src/ünï.log",
            "plain",
        ];
        for p in paths {
            if !root.join(p).is_dir() {
                write(p, "x");
            }
        }
        let ignored = git(
            &["-c", "core.quotePath=false", "check-ignore", "--stdin"],
            &paths.join("\n"),
        );
        let ignored: Vec<&str> = ignored.lines().collect();
        let info = GitInfo::detect(&root);
        let mut oracle = Oracle::new(&root, &Config::default(), info.as_ref());
        for p in paths {
            // The user's own global excludes could match these too, but only
            // git was told to look elsewhere: skip nothing, names are unusual.
            assert_eq!(oracle.is_excluded(p), ignored.contains(&p), "{p}");
        }
        assert!(oracle.is_excluded(".vibe/index.db"));
        assert!(oracle.is_excluded(".claude/worktrees/w/a.rs"));
        assert!(oracle.is_excluded("conf/.env"));
        assert!(oracle.is_excluded("server.key"));
        assert!(!oracle.is_excluded("server.keys"));
    }

    #[test]
    fn stronger_ignore_files_win_over_deeper_ones() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join(".vibeignore"), "*.gen\n!wanted.log\n").unwrap();
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        fs::write(root.join("sub/.gitignore"), "!*.gen\n*.log\n").unwrap();
        let mut oracle = Oracle::new(root, &Config::default(), None);
        assert!(oracle.is_excluded("sub/a.gen"));
        assert!(!oracle.is_excluded("sub/wanted.log"));
        assert!(oracle.is_excluded("sub/other.log"));
    }

    #[test]
    fn secret_patterns_apply_to_directories_and_can_be_lifted() {
        let config = Config {
            secret_patterns: vec!["vault".into(), "!.env.example".into()],
            ..Default::default()
        };
        let secrets = Secrets::new(&config);
        assert!(secrets.is_secret("a/vault/b/c.txt"));
        assert!(secrets.is_secret(".env.local"));
        assert!(!secrets.is_secret("app/.env.example"));
        assert!(!secrets.is_secret("app/main.rs"));
        let same = Rules::load(&config, None).fingerprint;
        assert_eq!(Rules::load(&config, None).fingerprint, same);
        assert_ne!(same, Rules::load(&Config::default(), None).fingerprint);
    }
}

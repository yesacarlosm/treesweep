//! Thin wrappers over the `git` and `gh` commands.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

fn command(dir: &Path) -> Command {
    let mut c = Command::new("git");
    // Inherited variables would point every call at the wrong repository.
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        c.env_remove(var);
    }
    c.arg("--no-optional-locks").arg("-C").arg(dir);
    c
}

pub fn run<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Vec<u8>> {
    let out = command(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("cannot run git")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

fn text(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&run(dir, args)?).trim().to_owned())
}

fn to_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
}

fn split_nul(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split(|b| *b == 0).filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Default)]
pub struct Worktree {
    pub path: PathBuf,
    pub head: String,
    pub branch: Option<String>,
    pub bare: bool,
    pub locked: bool,
    pub prunable: bool,
}

/// Every worktree git has on record; the main checkout comes first.
pub fn worktrees(dir: &Path) -> Result<Vec<Worktree>> {
    let out = run(dir, &["worktree", "list", "--porcelain", "-z"])?;
    let mut all: Vec<Worktree> = Vec::new();
    for line in split_nul(&out) {
        let (key, value) = match line.iter().position(|b| *b == b' ') {
            Some(i) => (&line[..i], &line[i + 1..]),
            None => (line, &[][..]),
        };
        if key == b"worktree" {
            all.push(Worktree {
                path: to_path(value),
                ..Worktree::default()
            });
            continue;
        }
        let Some(current) = all.last_mut() else {
            continue;
        };
        let value = String::from_utf8_lossy(value).into_owned();
        match key {
            b"HEAD" => current.head = value,
            b"branch" => {
                current.branch = Some(
                    value
                        .strip_prefix("refs/heads/")
                        .unwrap_or(&value)
                        .to_owned(),
                );
            }
            b"bare" => current.bare = true,
            b"locked" => current.locked = true,
            b"prunable" => current.prunable = true,
            _ => {}
        }
    }
    Ok(all)
}

pub fn common_dir(dir: &Path) -> Result<PathBuf> {
    let out = text(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(PathBuf::from(out).canonicalize()?)
}

pub fn git_dir(dir: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(text(
        dir,
        &["rev-parse", "--absolute-git-dir"],
    )?))
}

/// Changed or new files, relative to `dir`.
pub fn changes(dir: &Path) -> Result<Vec<PathBuf>> {
    let out = run(
        dir,
        &[
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ],
    )?;
    // Each entry is two status letters, a space and the path.
    Ok(split_nul(&out)
        .filter_map(|e| e.get(3..))
        .map(to_path)
        .collect())
}

/// Commits reachable from HEAD that no branch, tag or remote also holds.
pub fn commits_only_here(dir: &Path) -> Result<u64> {
    let out = text(
        dir,
        &[
            "rev-list",
            "--count",
            "HEAD",
            "--not",
            "--branches",
            "--tags",
            "--remotes",
        ],
    )?;
    out.parse().context("unexpected git output")
}

/// Whether the remote's default branch already holds HEAD, so nothing here is left to merge.
///
/// Uses what was last fetched. Without a known default branch the answer is no.
pub fn nothing_to_merge(dir: &Path) -> bool {
    let default = text(
        dir,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    );
    let names = match &default {
        Ok(name) => vec![name.as_str()],
        // Only a clone sets origin/HEAD.
        Err(_) => vec!["refs/remotes/origin/main", "refs/remotes/origin/master"],
    };
    names
        .iter()
        .any(|name| run(dir, &["merge-base", "--is-ancestor", "HEAD", name]).is_ok())
}

/// A rebase, merge or similar that has not finished.
pub fn unfinished(dir: &Path) -> Result<bool> {
    let git = git_dir(dir)?;
    let marks = [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
    ];
    Ok(marks.iter().any(|m| git.join(m).exists()))
}

pub fn head(dir: &Path) -> Result<String> {
    text(dir, &["rev-parse", "HEAD"])
}

pub fn head_time(dir: &Path) -> Option<u64> {
    text(dir, &["log", "-1", "--format=%ct"]).ok()?.parse().ok()
}

/// Ignored files and folders, relative to `dir`.
pub fn ignored(dir: &Path) -> Result<Vec<PathBuf>> {
    let out = run(
        dir,
        &[
            "ls-files",
            "-o",
            "-i",
            "--exclude-standard",
            "--directory",
            "-z",
        ],
    )?;
    Ok(split_nul(&out).map(to_path).collect())
}

/// Keeps the paths git ignores and that hold no tracked file.
pub fn disposable(dir: &Path, paths: &[PathBuf]) -> Result<HashSet<PathBuf>> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    let mut child = command(dir)
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let input: Vec<u8> = paths
        .iter()
        .flat_map(|p| p.as_os_str().as_bytes().iter().copied().chain([0]))
        .collect();
    // Written from a thread so a long list cannot fill both pipes and hang.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output()?;
    let _ = writer.join();
    // Exit code 1 only means that nothing is ignored.
    if !matches!(out.status.code(), Some(0 | 1)) {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let mut keep: HashSet<PathBuf> = split_nul(&out.stdout).map(to_path).collect();
    if keep.is_empty() {
        return Ok(keep);
    }
    let mut args: Vec<std::ffi::OsString> = ["--literal-pathspecs", "ls-files", "-z", "--"]
        .iter()
        .map(Into::into)
        .collect();
    args.extend(keep.iter().map(|p| p.clone().into_os_string()));
    let tracked: Vec<PathBuf> = split_nul(&run(dir, &args)?)
        .map(|p| dir.join(to_path(p)))
        .collect();
    keep.retain(|p| !tracked.iter().any(|t| t.starts_with(p)));
    Ok(keep)
}

/// What GitHub says about a worktree's branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pr {
    Merged,
    /// Merged, but the last commit differs from the local one.
    MergedOther,
    Open,
    Closed,
    None,
    Unknown,
}

impl Pr {
    pub fn label(self) -> &'static str {
        match self {
            Self::Merged => "PR merged",
            Self::MergedOther => "PR merged, commits differ",
            Self::Open => "PR open",
            Self::Closed => "PR closed, not merged",
            Self::None => "no PR",
            Self::Unknown => "PR unknown",
        }
    }
}

/// Access tokens of the other GitHub accounts that `gh` is signed in to.
///
/// They are only passed back to `gh`, and never shown or saved.
fn other_accounts() -> &'static [String] {
    #[derive(serde::Deserialize)]
    struct Status {
        hosts: std::collections::HashMap<String, Vec<Account>>,
    }
    #[derive(serde::Deserialize)]
    struct Account {
        login: String,
        active: bool,
    }
    const HOST: &str = "github.com";
    static TOKENS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let gh = |args: &[&str]| {
        let out = Command::new("gh")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    };
    TOKENS.get_or_init(|| {
        let status = gh(&["auth", "status", "--hostname", HOST, "--json", "hosts"])
            .and_then(|json| serde_json::from_slice::<Status>(&json).ok());
        let accounts = status.and_then(|mut s| s.hosts.remove(HOST));
        accounts
            .unwrap_or_default()
            .iter()
            .filter(|a| !a.active)
            .filter_map(|a| gh(&["auth", "token", "--hostname", HOST, "--user", &a.login]))
            .filter_map(|token| Some(String::from_utf8(token).ok()?.trim().to_owned()))
            .filter(|token| !token.is_empty())
            .collect()
    })
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    state: String,
    head_ref_oid: String,
}

/// The branch's pull requests, asked as the active account or as the one `token` belongs to.
fn pull_requests(dir: &Path, branch: &str, token: Option<&str>) -> Option<Vec<Row>> {
    let mut gh = Command::new("gh");
    if let Some(token) = token {
        gh.env("GH_TOKEN", token);
    }
    let out = gh
        .args([
            "pr",
            "list",
            "--state",
            "all",
            "--limit",
            "20",
            "--json",
            "state,headRefOid",
            "--head",
            branch,
        ])
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

pub fn pull_request(dir: &Path, branch: &str, head: &str) -> Pr {
    // A private repository may only be visible to an account that is not the active one.
    let answer = pull_requests(dir, branch, None).or_else(|| {
        other_accounts()
            .iter()
            .find_map(|token| pull_requests(dir, branch, Some(token)))
    });
    let Some(rows) = answer else {
        return Pr::Unknown;
    };
    if rows.iter().any(|r| r.state == "OPEN") {
        return Pr::Open;
    }
    let merged: Vec<&Row> = rows.iter().filter(|r| r.state == "MERGED").collect();
    let holds_head = |r: &&Row| {
        r.head_ref_oid == head
            || run(
                dir,
                &["merge-base", "--is-ancestor", head, r.head_ref_oid.as_str()],
            )
            .is_ok()
    };
    match (
        merged.iter().any(holds_head),
        merged.is_empty(),
        rows.is_empty(),
    ) {
        (true, ..) => Pr::Merged,
        (_, false, _) => Pr::MergedOther,
        (_, _, false) => Pr::Closed,
        _ => Pr::None,
    }
}

//! Finds what could be deleted and decides what is safe.

use std::collections::{BTreeMap, HashSet};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use rayon::prelude::*;
use serde::Serialize;

use crate::config::{Config, resolve};
use crate::disk::measure;
use crate::git::{self, Pr, Worktree};
use crate::procs::Procs;

const LOCKFILES: [&str; 6] = [
    "pnpm-lock.yaml",
    "package-lock.json",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "npm-shrinkwrap.json",
];
const JS_CACHES: [&str; 5] = [".next", ".turbo", ".vite", ".parcel-cache", ".svelte-kit"];
const PYTHON_CACHES: [&str; 4] = ["__pycache__", ".pytest_cache", ".ruff_cache", ".mypy_cache"];
const CARGO_PROGRAMS: [&str; 3] = ["cargo", "rustc", "rustdoc"];
const JS_PROGRAMS: [&str; 8] = [
    "node", "bun", "deno", "next", "esbuild", "turbo", "vite", "npm",
];
/// Generated content that is never the reason to keep a worktree.
const GENERATED: [&str; 14] = [
    "node_modules",
    "target",
    ".venv",
    "venv",
    ".sst",
    ".open-next",
    "dist",
    "build",
    "out",
    "coverage",
    ".DS_Store",
    "next-env.d.ts",
    "sst-env.d.ts",
    ".wrangler",
];
const DISCOVERY_DEPTH: usize = 9;
/// Smaller caches and empty `node_modules` only add noise to the list.
const SMALLEST: u64 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Worktree,
    /// A worktree folder whose repository is gone.
    Leftover,
    /// Records in git for worktree folders that are gone.
    StaleRecords,
    Rust,
    NodeModules,
    Cache,
}

impl Kind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Worktree => "Worktrees",
            Self::Leftover => "Leftover worktree folders (repository missing or moved)",
            Self::StaleRecords => "Git records of worktrees that no longer exist",
            Self::Rust => "Rust builds",
            Self::NodeModules => "node_modules",
            Self::Cache => "Build caches",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub kind: Kind,
    pub name: String,
    pub paths: Vec<PathBuf>,
    /// The checkout this belongs to; for worktrees, the worktree itself.
    pub checkout: PathBuf,
    pub tool: Option<String>,
    pub branch: Option<String>,
    pub days_idle: Option<u64>,
    #[serde(skip)]
    pub last_active: Option<SystemTime>,
    pub listed_bytes: u64,
    pub freed_bytes: u64,
    pub notes: Vec<String>,
    /// The main reason this is not suggested, short enough to start a row.
    pub caution: Option<String>,
    /// Why this cannot be deleted now.
    pub blocked: Option<String>,
    /// Suggested for deletion.
    pub ticked: bool,
    /// Uncommitted files that deleting would lose.
    pub changes: usize,
    #[serde(skip)]
    pub head: String,
}

impl Item {
    pub fn new(kind: Kind, name: String, paths: Vec<PathBuf>, checkout: PathBuf) -> Self {
        Self {
            kind,
            name,
            paths,
            checkout,
            tool: None,
            branch: None,
            days_idle: None,
            last_active: None,
            listed_bytes: 0,
            freed_bytes: 0,
            notes: Vec::new(),
            caution: None,
            blocked: None,
            ticked: false,
            changes: 0,
            head: String::new(),
        }
    }

    fn idle_since(&mut self, last: Option<SystemTime>) {
        self.last_active = last;
        self.days_idle = last.map(|t| {
            SystemTime::now()
                .duration_since(t)
                .unwrap_or_default()
                .as_secs()
                / 86_400
        });
    }

    fn is_old(&self, days: u64) -> bool {
        self.days_idle.is_some_and(|d| d >= days)
    }

    /// Deleting needs a second, typed confirmation.
    pub fn risky(&self) -> bool {
        self.changes > 0 || self.kind == Kind::Leftover
    }
}

/// Which parts of the scan to run.
#[derive(Debug, Clone, Copy)]
pub struct Scope {
    pub worktrees: bool,
    pub rust: bool,
    pub javascript_and_caches: bool,
    pub pull_requests: bool,
}

#[derive(Debug)]
pub struct Report {
    pub items: Vec<Item>,
    pub warnings: Vec<String>,
}

struct Checkout {
    label: String,
    main: PathBuf,
    record: Worktree,
    is_main: bool,
}

pub fn scan(config: &Config, scope: Scope) -> Result<Report> {
    let mut warnings = Vec::new();
    let mut found = Discovery::default();
    let roots: Vec<PathBuf> = config
        .folders
        .iter()
        .filter_map(|f| {
            let real = resolve(f);
            if real.is_none() {
                warnings.push(format!("{} does not exist, skipped", f.display()));
            }
            real
        })
        .collect();
    let agent_roots: Vec<PathBuf> = config
        .agent_folders
        .iter()
        .filter_map(|f| resolve(f))
        .collect();
    if roots.is_empty() && agent_roots.is_empty() {
        bail!(
            "nothing to scan; run `treesweep config add <folder>` with the folder that holds your repositories"
        );
    }
    for root in roots.iter().chain(&agent_roots) {
        discover(root, 0, &mut found);
    }

    let mut items = Vec::new();
    let mut checkouts = Vec::new();
    let mut seen = HashSet::new();
    for start in found.repositories.iter().chain(&found.linked) {
        let listed = git::common_dir(start).and_then(|c| Ok((c, git::worktrees(start)?)));
        let (common, records) = match listed {
            Ok(x) => x,
            Err(e) => {
                warnings.push(format!("{}: {e}", start.display()));
                continue;
            }
        };
        if !seen.insert(common.clone()) {
            continue;
        }
        let Some(main) = records.first().cloned() else {
            continue;
        };
        let label = file_name(&main.path);
        let stale = records
            .iter()
            .skip(1)
            .filter(|w| w.prunable && !w.locked)
            .count();
        if stale > 0 && scope.worktrees {
            let mut item = Item::new(
                Kind::StaleRecords,
                format!("{label} ({stale})"),
                Vec::new(),
                main.path.clone(),
            );
            item.ticked = true;
            items.push(item);
        }
        for (i, mut record) in records.into_iter().enumerate() {
            let Ok(real) = record.path.canonicalize() else {
                continue;
            };
            record.path = real;
            let is_main = i == 0;
            // The main checkout of a repository outside the chosen folders is off limits.
            let chosen = roots.iter().any(|r| record.path.starts_with(r));
            if record.bare || (is_main && !chosen) {
                continue;
            }
            checkouts.push(Checkout {
                label: label.clone(),
                main: main.path.clone(),
                record,
                is_main,
            });
        }
    }

    let procs = Procs::snapshot()?;
    let results: Vec<Result<Vec<Item>>> = checkouts
        .par_iter()
        .map(|c| scan_checkout(c, config, scope, &procs))
        .collect();
    for (checkout, result) in checkouts.iter().zip(results) {
        match result {
            Ok(more) => items.extend(more),
            Err(e) => warnings.push(format!("{}: {e}", checkout.record.path.display())),
        }
    }
    if scope.worktrees {
        items.par_extend(found.leftovers.par_iter().map(|p| leftover(p, &procs)));
    }
    items.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then(b.freed_bytes.cmp(&a.freed_bytes))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(Report { items, warnings })
}

#[derive(Default)]
struct Discovery {
    repositories: Vec<PathBuf>,
    linked: Vec<PathBuf>,
    leftovers: Vec<PathBuf>,
}

fn discover(dir: &Path, depth: usize, found: &mut Discovery) {
    let dot_git = dir.join(".git");
    if dot_git.is_dir() {
        found.repositories.push(dir.to_path_buf());
    } else if let Some(target) = linked_git_dir(dir) {
        if target.is_dir() {
            found.linked.push(dir.to_path_buf());
        } else {
            found.leftovers.push(dir.to_path_buf());
        }
        return;
    }
    if depth >= DISCOVERY_DEPTH {
        return;
    }
    for (path, name) in subfolders(dir) {
        if name != ".git" && !is_heavy(&name) {
            discover(&path, depth + 1, found);
        }
    }
}

/// Where a linked worktree's `.git` file points. Submodules are not worktrees.
pub fn linked_git_dir(dir: &Path) -> Option<PathBuf> {
    let file = dir.join(".git");
    if !file.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(file).ok()?;
    let target = dir.join(text.strip_prefix("gitdir:")?.trim());
    (target.parent()?.file_name()? == "worktrees").then_some(target)
}

fn leftover(path: &Path, procs: &Procs) -> Item {
    let paths = vec![path.to_path_buf()];
    let mut item = Item::new(
        Kind::Leftover,
        path.display().to_string(),
        paths,
        path.to_path_buf(),
    );
    let usage = measure(&item.paths);
    item.tool = Some(tool(path, None));
    item.listed_bytes = usage.listed;
    item.freed_bytes = usage.freed;
    item.idle_since(usage.newest);
    item.caution = Some("UNCHECKED".into());
    item.notes.push("cannot check for unsaved work".into());
    let mut walk = Walk::default();
    walk.visit(path, path);
    item.blocked = in_use(path, procs).or_else(|| holds_other(&walk));
    item
}

fn scan_checkout(
    checkout: &Checkout,
    config: &Config,
    scope: Scope,
    procs: &Procs,
) -> Result<Vec<Item>> {
    let root = &checkout.record.path;
    let mut walk = Walk::default();
    let newest_source = walk.visit(root, root);
    let mut items = artifacts(checkout, &walk, config, scope, procs)?;
    if scope.worktrees && !checkout.is_main {
        let newest_build = items.iter().filter_map(|i| i.last_active).max();
        items.insert(
            0,
            worktree(
                checkout,
                &walk,
                newest_source.max(newest_build),
                config,
                scope,
                procs,
            )?,
        );
    }
    Ok(items)
}

fn worktree(
    checkout: &Checkout,
    walk: &Walk,
    newest_file: Option<SystemTime>,
    config: &Config,
    scope: Scope,
    procs: &Procs,
) -> Result<Item> {
    let record = &checkout.record;
    let root = &record.path;
    let name = format!("{}/{}", checkout.label, file_name(root));
    let mut item = Item::new(Kind::Worktree, name, vec![root.clone()], root.clone());
    item.tool = Some(tool(root, record.branch.as_deref()));
    item.branch.clone_from(&record.branch);
    item.head.clone_from(&record.head);
    item.changes = git::changes(root)?;
    let usage = measure(&item.paths);
    item.listed_bytes = usage.listed;
    item.freed_bytes = usage.freed;

    let git_dir = git::git_dir(root)?;
    let modified = |p: PathBuf| p.metadata().and_then(|m| m.modified()).ok();
    let commit = git::head_time(root).map(|s| UNIX_EPOCH + Duration::from_secs(s));
    let last = [
        newest_file,
        modified(git_dir.join("HEAD")),
        modified(git_dir.join("logs/HEAD")),
        commit,
    ];
    item.idle_since(last.into_iter().flatten().max());

    let pr = match &record.branch {
        Some(branch) if scope.pull_requests => git::pull_request(root, branch, &record.head),
        Some(_) => Pr::Unknown,
        None => Pr::None,
    };
    item.notes.push(pr.label().to_owned());
    let private = files_only_here(root, &checkout.main)?;
    if let Some(first) = private.first() {
        item.notes.push(format!(
            "{} only here, e.g. {}",
            plural(private.len(), "ignored file"),
            first.display()
        ));
    }
    // Losing work matters most, so it comes before the other reasons.
    item.caution = if item.changes > 0 {
        Some(format!("{} UNCOMMITTED", item.changes))
    } else if !private.is_empty() {
        Some("LOCAL FILES".into())
    } else if pr != Pr::Merged {
        Some(
            if pr == Pr::Unknown {
                "PR UNKNOWN"
            } else {
                "NOT MERGED"
            }
            .into(),
        )
    } else if !item.is_old(config.days.worktrees) {
        Some("RECENT".into())
    } else {
        None
    };
    item.blocked = worktree_block(root, record, procs)?.or_else(|| holds_other(walk));
    item.ticked = item.blocked.is_none() && item.caution.is_none();
    Ok(item)
}

/// Reasons never to delete a worktree, checked when listing and again before deleting.
pub fn worktree_block(root: &Path, record: &Worktree, procs: &Procs) -> Result<Option<String>> {
    if let Some(reason) = in_use(root, procs) {
        return Ok(Some(reason));
    }
    if record.locked {
        return Ok(Some("locked in git".into()));
    }
    if git::unfinished(root)? {
        return Ok(Some("a rebase or merge is unfinished".into()));
    }
    if record.branch.is_none() {
        let count = git::commits_only_here(root)?;
        if count > 0 {
            let commits = plural(usize::try_from(count).unwrap_or(usize::MAX), "commit");
            return Ok(Some(format!(
                "{commits} exist only here; create a branch first"
            )));
        }
    }
    Ok(None)
}

pub fn in_use(root: &Path, procs: &Procs) -> Option<String> {
    let program = procs.inside(root)?;
    let tool = tool(root, None);
    if procs.named_inside(&[&tool.to_lowercase()], root).is_some() {
        return Some(format!("{tool} session open; archive or close it first"));
    }
    Some(format!("open in {program}"))
}

fn holds_other(walk: &Walk) -> Option<String> {
    let nested = walk.nested.first()?;
    Some(format!("holds another checkout: {}", nested.display()))
}

/// Ignored files, such as `.env`, that differ from or are missing in the main checkout.
fn files_only_here(root: &Path, main: &Path) -> Result<Vec<PathBuf>> {
    fn collect(root: &Path, main: &Path, rel: &Path, out: &mut Vec<PathBuf>) {
        let name = rel.file_name().unwrap_or_default().to_string_lossy();
        if GENERATED.contains(&name.as_ref())
            || JS_CACHES.contains(&name.as_ref())
            || PYTHON_CACHES.contains(&name.as_ref())
            || name.ends_with(".tsbuildinfo")
            || name.ends_with(".pyc")
        {
            return;
        }
        let path = root.join(rel);
        let Ok(meta) = path.symlink_metadata() else {
            return;
        };
        if meta.is_dir() {
            for entry in std::fs::read_dir(&path).into_iter().flatten().flatten() {
                collect(root, main, &rel.join(entry.file_name()), out);
            }
        } else if meta.is_file() && !same_content(&path, &main.join(rel)) {
            out.push(rel.to_path_buf());
        }
    }
    let mut out = Vec::new();
    for rel in git::ignored(root)? {
        collect(root, main, &rel, &mut out);
    }
    Ok(out)
}

fn same_content(a: &Path, b: &Path) -> bool {
    let size = |p: &Path| p.metadata().ok().filter(Metadata::is_file).map(|m| m.len());
    match (size(a), size(b)) {
        (Some(x), Some(y)) if x == y => {
            matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y)
        }
        _ => false,
    }
}

/// One pass over a checkout's own files.
#[derive(Default)]
struct Walk {
    candidates: Vec<(Kind, PathBuf)>,
    nested: Vec<PathBuf>,
    /// Newest source file under each folder that has a `package.json`.
    packages: BTreeMap<PathBuf, Option<SystemTime>>,
}

impl Walk {
    fn visit(&mut self, dir: &Path, root: &Path) -> Option<SystemTime> {
        let mut newest = None;
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == ".DS_Store" {
                continue;
            }
            if !meta.is_dir() {
                newest = newest.max(meta.modified().ok());
            } else if path.join(".git").exists() {
                self.nested.push(path);
            } else if let Some(kind) = artifact_kind(&path, root) {
                self.candidates.push((kind, path));
            } else if !is_heavy(&name) {
                newest = newest.max(self.visit(&path, root));
            }
        }
        if dir.join("package.json").is_file() {
            self.packages.insert(dir.to_path_buf(), newest);
        }
        newest
    }
}

/// Recognizes a generated folder by its name and by what sits next to it.
pub fn artifact_kind(path: &Path, root: &Path) -> Option<Kind> {
    let name = path.file_name()?.to_str()?;
    let parent = path.parent()?;
    if name == "target" {
        let made_by_cargo =
            path.join("CACHEDIR.TAG").is_file() || path.join(".rustc_info.json").is_file();
        return (made_by_cargo && parent.join("Cargo.toml").is_file()).then_some(Kind::Rust);
    }
    if name == "node_modules" {
        return parent
            .join("package.json")
            .is_file()
            .then_some(Kind::NodeModules);
    }
    if PYTHON_CACHES.contains(&name) {
        return Some(Kind::Cache);
    }
    let in_package = || up_to(parent, root).any(|d| d.join("package.json").is_file());
    (JS_CACHES.contains(&name) && in_package()).then_some(Kind::Cache)
}

fn artifacts(
    checkout: &Checkout,
    walk: &Walk,
    config: &Config,
    scope: Scope,
    procs: &Procs,
) -> Result<Vec<Item>> {
    let root = &checkout.record.path;
    let wanted: Vec<&(Kind, PathBuf)> = walk
        .candidates
        .iter()
        .filter(|(kind, _)| {
            if *kind == Kind::Rust {
                scope.rust
            } else {
                scope.javascript_and_caches
            }
        })
        .collect();
    let paths: Vec<PathBuf> = wanted.iter().map(|(_, p)| p.clone()).collect();
    let safe = git::disposable(root, &paths)?;

    // A workspace installs one node_modules per package, so they are one row.
    let mut groups: BTreeMap<(Kind, PathBuf), Vec<PathBuf>> = BTreeMap::new();
    for (kind, path) in wanted.into_iter().filter(|(_, p)| safe.contains(p)) {
        let parent = path.parent().unwrap_or(root);
        let key = match kind {
            Kind::NodeModules => {
                lockfile_folder(parent, root).unwrap_or_else(|| parent.to_path_buf())
            }
            Kind::Cache if is_python_cache(path) => root.clone(),
            _ => path.clone(),
        };
        groups.entry((*kind, key)).or_default().push(path.clone());
    }

    let base = if checkout.is_main {
        checkout.label.clone()
    } else {
        format!("{}/{}", checkout.label, file_name(root))
    };
    let build = |((kind, key), paths): ((Kind, PathBuf), Vec<PathBuf>)| {
        let rel = key.strip_prefix(root).unwrap_or(&key);
        let mut name = base.clone();
        if !rel.as_os_str().is_empty() {
            name = format!("{name}/{}", rel.display());
        }
        if kind == Kind::Cache && is_python_cache(&paths[0]) {
            name.push_str(" (Python)");
        } else if kind == Kind::NodeModules && paths.len() > 1 {
            name = format!("{name} ({} folders)", paths.len());
        }
        let mut item = Item::new(kind, name, paths, root.clone());
        let usage = measure(&item.paths);
        item.listed_bytes = usage.listed;
        item.freed_bytes = usage.freed;
        let (last, days, rebuildable) = match kind {
            Kind::NodeModules => {
                let source = walk.packages.get(&key).copied().flatten();
                (
                    usage.newest.max(source),
                    config.days.node_modules,
                    lockfile_folder(&key, root).is_some(),
                )
            }
            Kind::Rust => (usage.newest, config.days.rust, true),
            _ => (usage.newest, config.days.caches, true),
        };
        if !rebuildable {
            item.notes.push("no lockfile, versions may change".into());
        }
        item.idle_since(last);
        item.blocked = artifact_block(&item, procs);
        item.caution = if !item.is_old(days) {
            Some("RECENT".into())
        } else if !rebuildable {
            Some("NO LOCKFILE".into())
        } else {
            None
        };
        item.ticked = item.blocked.is_none() && item.caution.is_none();
        item
    };
    let mut items: Vec<Item> = groups.into_par_iter().map(build).collect();
    items.retain(|i| i.kind == Kind::Rust || i.listed_bytes >= SMALLEST);
    Ok(items)
}

/// Whether a build or dev server is using a generated folder.
pub fn artifact_block(item: &Item, procs: &Procs) -> Option<String> {
    let busy = match item.kind {
        Kind::Rust => procs.named_inside(&CARGO_PROGRAMS, &item.checkout),
        // Node programs have nothing to do with Python caches.
        Kind::Cache if item.paths.iter().any(|p| is_python_cache(p)) => None,
        _ => item
            .paths
            .iter()
            .filter_map(|p| p.parent())
            .find_map(|p| procs.named_inside(&JS_PROGRAMS, p)),
    };
    if let Some(program) = busy {
        return Some(format!("in use by {program}"));
    }
    item.paths
        .iter()
        .any(|p| procs.mentions(p))
        .then(|| "in use by a running program".into())
}

fn is_python_cache(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| PYTHON_CACHES.contains(&n))
}

fn up_to<'a>(dir: &'a Path, root: &'a Path) -> impl Iterator<Item = &'a Path> {
    dir.ancestors().take_while(move |d| d.starts_with(root))
}

fn lockfile_folder(dir: &Path, root: &Path) -> Option<PathBuf> {
    up_to(dir, root)
        .find(|d| LOCKFILES.iter().any(|l| d.join(l).is_file()))
        .map(Path::to_path_buf)
}

fn is_heavy(name: &str) -> bool {
    ["node_modules", ".venv", "venv", ".sst", ".open-next"].contains(&name)
        || JS_CACHES.contains(&name)
}

fn subfolders(dir: &Path) -> Vec<(PathBuf, String)> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            // Build output can hold thousands of folders and never a repository.
            e.file_name() != "target" || !e.path().join("CACHEDIR.TAG").is_file()
        })
        .map(|e| (e.path(), e.file_name().to_string_lossy().into_owned()))
        .collect()
}

/// Best guess at which tool made a worktree.
///
/// Tools keep them in `.<tool>/worktrees/`, so the folder already gives the name.
fn tool(path: &Path, branch: Option<&str>) -> String {
    let parts: Vec<_> = path.iter().map(|p| p.to_string_lossy()).collect();
    if parts.windows(2).any(|p| p == ["opencode", "worktree"]) {
        return "OpenCode".to_owned();
    }
    let hidden = parts
        .windows(2)
        .filter(|p| p[1] == "worktrees")
        .find_map(|p| p[0].strip_prefix('.'));
    if let Some(name) = hidden {
        let mut letters = name.chars();
        return letters
            .next()
            .map(|c| c.to_uppercase().chain(letters).collect())
            .unwrap_or_default();
    }
    [
        ("Codex", "codex/"),
        ("OpenCode", "opencode/"),
        ("Cursor", "cursor/"),
    ]
    .iter()
    .find(|(_, prefix)| branch.is_some_and(|b| b.starts_with(prefix)))
    .map_or("manual", |(name, _)| name)
    .to_owned()
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    )
}

pub fn plural(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_should_come_from_the_folder_that_holds_the_worktree() {
        let name = |path: &str, branch| tool(Path::new(path), branch);
        assert_eq!(name("/code/app/.codex/worktrees/one", None), "Codex");
        assert_eq!(
            name("/home/.local/share/opencode/worktree/id/one", None),
            "OpenCode"
        );
        assert_eq!(name("/code/app/.worktrees/one", None), "manual");
        assert_eq!(name("/code/one", Some("cursor/one")), "Cursor");
    }
}

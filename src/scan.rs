//! Finds what could be deleted and decides what is safe.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use rayon::prelude::*;
use serde::Serialize;

use crate::config::{Config, resolve};
use crate::disk::{Tally, measure};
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
/// Files that pin the exact versions a Python environment was made from.
const PYTHON_LOCKFILES: [&str; 4] = ["uv.lock", "poetry.lock", "Pipfile.lock", "pdm.lock"];
const PYTHON_PROGRAMS: [&str; 6] = ["python", "Python", "uv", "pytest", "jupyter", "ipython"];
const JS_CACHES: [&str; 5] = [".next", ".turbo", ".vite", ".parcel-cache", ".svelte-kit"];
const PYTHON_CACHES: [&str; 4] = ["__pycache__", ".pytest_cache", ".ruff_cache", ".mypy_cache"];
const CARGO_PROGRAMS: [&str; 3] = ["cargo", "rustc", "rustdoc"];
const SWIFT_PROGRAMS: [&str; 2] = ["swift", "xcodebuild"];
const JS_PROGRAMS: [&str; 9] = [
    "sst", "node", "bun", "deno", "next", "esbuild", "turbo", "vite", "npm",
];
/// Build output with names that people also use for their own files.
const OUTPUTS: [&str; 5] = ["dist", "build", "out", "coverage", ".sst"];
/// Files that show a folder is a project whose output can be built again.
const PROJECT_FILES: [&str; 10] = [
    "package.json",
    "Cargo.toml",
    "pyproject.toml",
    "setup.py",
    "go.mod",
    "Package.swift",
    "build.gradle",
    "build.gradle.kts",
    "CMakeLists.txt",
    "Makefile",
];
/// Files that show where a JavaScript or Python project starts.
const PACKAGE_FILES: [&str; 5] = [
    "package.json",
    "pyproject.toml",
    "requirements.txt",
    "setup.py",
    "Pipfile",
];
/// Generated content that is never the reason to keep a worktree.
const GENERATED: [&str; 9] = [
    "node_modules",
    ".venv",
    "venv",
    ".sst",
    ".open-next",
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
    Swift,
    NodeModules,
    /// A Python virtual environment.
    Venv,
    Cache,
    /// `dist`, `build` and similar: usually generated, but not surely.
    Output,
    /// Downloads a package tool shares between projects.
    PackageCache,
}

impl Kind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Worktree => "Worktrees",
            Self::Leftover => "Leftover worktree folders (repository missing or moved)",
            Self::StaleRecords => "Git records of worktrees that no longer exist",
            Self::Rust => "Rust builds",
            Self::NodeModules => "node_modules",
            Self::Venv => "Python environments",
            Self::PackageCache => "Shared package caches",
            Self::Cache => "Build caches",
            Self::Swift => "Swift builds",
            Self::Output => "Build output (check first)",
        }
    }

    /// One word for the start of a row.
    pub fn word(self) -> &'static str {
        match self {
            Self::Worktree => "worktree",
            Self::Leftover => "leftover",
            Self::StaleRecords => "records",
            Self::Rust => "rust",
            Self::Swift => "swift",
            Self::NodeModules => "modules",
            Self::Venv => "venv",
            Self::PackageCache => "packages",
            Self::Cache => "cache",
            Self::Output => "output",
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
    /// The tool that cleans this decides what goes, so what it frees is not known before.
    pub partial: bool,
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
    #[serde(skip)]
    pub unsaved: Unsaved,
}

/// A file's path, last change and size, to notice edits made while the list is open.
type Stamp = (PathBuf, Option<SystemTime>, u64);

/// Files that deleting a worktree would lose.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unsaved {
    /// Not committed.
    pub changes: Vec<Stamp>,
    /// Ignored by git, and different from or missing in the main checkout.
    pub local: Vec<Stamp>,
    /// Output folders that nothing shows how to make again.
    pub outputs: Vec<Stamp>,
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
            partial: false,
            notes: Vec::new(),
            caution: None,
            blocked: None,
            ticked: false,
            changes: 0,
            head: String::new(),
            unsaved: Unsaved::default(),
        }
    }

    pub fn idle_since(&mut self, last: Option<SystemTime>) {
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
    /// Every other generated folder.
    pub other_builds: bool,
    pub pull_requests: bool,
}

impl Scope {
    fn includes(self, build: Kind) -> bool {
        if build == Kind::Rust {
            self.rust
        } else {
            self.other_builds
        }
    }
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

/// Scans everything, calling `progress` with how many checkouts are done and how many there are.
pub fn scan(
    config: &Config,
    scope: Scope,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<Report> {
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
    let done = AtomicUsize::new(0);
    progress(0, checkouts.len());
    let results: Vec<Result<Vec<Item>>> = checkouts
        .par_iter()
        .map(|c| {
            let result = scan_checkout(c, config, scope, &procs);
            progress(done.fetch_add(1, Ordering::Relaxed) + 1, checkouts.len());
            result
        })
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
    found.loose.sort();
    found.loose.dedup();
    let loose = found.loose.par_iter();
    items.par_extend(
        loose
            .filter_map(|p| loose_item(p, &roots, config, &procs))
            .filter(|i| scope.includes(i.kind)),
    );
    arrange(&mut items);
    for item in &mut items {
        let texts = item.notes.iter_mut().chain(&mut item.blocked);
        for text in texts.chain([&mut item.name]) {
            *text = printable(text);
        }
    }
    for warning in &mut warnings {
        *warning = printable(warning);
    }
    Ok(Report { items, warnings })
}

/// Puts each worktree first, followed by the folders inside it, and then the rest by kind.
fn arrange(items: &mut [Item]) {
    items.sort_by(|a, b| {
        b.freed_bytes
            .cmp(&a.freed_bytes)
            .then_with(|| a.name.cmp(&b.name))
    });
    let worktrees: HashMap<PathBuf, usize> = items
        .iter()
        .filter(|i| i.kind == Kind::Worktree)
        .enumerate()
        .map(|(position, i)| (i.checkout.clone(), position))
        .collect();
    // The sort keeps the order of equal keys, so sizes still decide within a group.
    items.sort_by_key(|i| match worktrees.get(&i.checkout) {
        Some(position) => (Kind::Worktree, *position, i.kind != Kind::Worktree),
        None => (i.kind, 0, false),
    });
}

#[derive(Default)]
struct Discovery {
    repositories: Vec<PathBuf>,
    linked: Vec<PathBuf>,
    leftovers: Vec<PathBuf>,
    /// Rust builds, Swift builds and Python environments of projects that are not in git.
    loose: Vec<PathBuf>,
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
    let builds = ["target", ".build", ".venv", "venv"].map(|name| dir.join(name));
    found
        .loose
        .extend(builds.into_iter().filter(|p| loose_build(p).is_some()));
    for (path, name) in subfolders(dir) {
        if name != ".git" && !is_heavy(&name) {
            discover(&path, depth + 1, found);
        }
    }
}

/// Recognizes a Rust build, Swift build or Python environment in a project outside git.
///
/// Git cannot say here what is safe to delete, so the tool's own signature has to.
pub fn loose_build(path: &Path) -> Option<Kind> {
    const SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
    let project = path.parent()?;
    if !path.symlink_metadata().ok()?.is_dir()
        || project.ancestors().any(|d| d.join(".git").exists())
    {
        return None;
    }
    let signed =
        || std::fs::read(path.join("CACHEDIR.TAG")).is_ok_and(|tag| tag.starts_with(SIGNATURE));
    artifact_kind(path, project).filter(|kind| match kind {
        Kind::Rust | Kind::Swift => signed(),
        Kind::Venv => python_lockfile(project),
        _ => false,
    })
}

fn loose_item(path: &Path, roots: &[PathBuf], config: &Config, procs: &Procs) -> Option<Item> {
    let kind = loose_build(path)?;
    let name = roots
        .iter()
        .find_map(|r| path.strip_prefix(r).ok())
        .unwrap_or(path);
    let project = path.parent()?.to_path_buf();
    let mut item = Item::new(
        kind,
        name.display().to_string(),
        vec![path.to_path_buf()],
        project,
    );
    let usage = measure(&item.paths, &HashSet::new()).usage();
    item.listed_bytes = usage.listed;
    item.freed_bytes = usage.freed;
    let (last, days) = if kind == Kind::Venv {
        // Using an environment changes nothing in it, but working on the project does.
        let mut walk = Walk::default();
        let source = walk.visit(&item.checkout, &item.checkout);
        (usage.newest.max(source), config.days.node_modules)
    } else {
        (usage.newest, config.days.rust)
    };
    item.idle_since(last);
    item.notes.push("project not in git".into());
    item.blocked = artifact_block(&item, procs).or_else(|| {
        let inside = (kind == Kind::Venv)
            .then(|| checkout_inside(path))
            .flatten()?;
        Some(format!("holds another checkout: {}", inside.display()))
    });
    if !item.is_old(days) {
        item.caution = Some("RECENT".into());
    }
    item.ticked = item.blocked.is_none() && item.caution.is_none();
    Some(item)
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
    let usage = measure(&item.paths, &HashSet::new()).usage();
    item.tool = Some(tool(path, None));
    item.listed_bytes = usage.listed;
    item.freed_bytes = usage.freed;
    item.idle_since(usage.newest);
    item.caution = Some("UNCHECKED".into());
    item.notes.push("cannot check for unsaved work".into());
    item.blocked = in_use(path, procs).or_else(|| nested_checkout(path, HashSet::new()));
    item
}

fn scan_checkout(
    checkout: &Checkout,
    config: &Config,
    scope: Scope,
    procs: &Procs,
) -> Result<Vec<Item>> {
    let root = &checkout.record.path;
    let (walk, newest_source) = Walk::of(root)?;
    let (mut items, built) = artifacts(checkout, &walk, config, scope, procs)?;
    if scope.worktrees && !checkout.is_main {
        let newest = newest_source.max(built.tally.usage().newest);
        let mut item = worktree(checkout, &walk, built, newest, config, scope, procs)?;
        if !items.is_empty() {
            item.notes
                .push(format!("includes {}", plural(items.len(), "build folder")));
        }
        items.push(item);
    }
    Ok(items)
}

fn worktree(
    checkout: &Checkout,
    walk: &Walk,
    built: Measured,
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
    item.unsaved = unsaved(root, &checkout.main, walk)?;
    item.changes = item.unsaved.changes.len();
    let usage = measure(&item.paths, &built.paths)
        .merge(built.tally)
        .usage();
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
    let empty = pr == Pr::None && git::nothing_to_merge(root);
    item.notes.push(pr.label().to_owned());
    if empty {
        item.notes.push("no commits of its own".into());
    }
    let private = &item.unsaved.local;
    if let Some((first, ..)) = private.first() {
        item.notes.push(format!(
            "{} only here, e.g. {}",
            plural(private.len(), "ignored file"),
            first.display()
        ));
    }
    let outputs = &item.unsaved.outputs;
    if !outputs.is_empty() {
        let names: Vec<String> = outputs
            .iter()
            .map(|(p, ..)| p.strip_prefix(root).unwrap_or(p).display().to_string())
            .collect();
        item.notes
            .push(format!("check first: {}", names.join(", ")));
    }
    // Losing work matters most, so it comes before the other reasons.
    item.caution = if item.changes > 0 {
        Some(format!("{} UNCOMMITTED", item.changes))
    } else if !private.is_empty() {
        Some("LOCAL FILES".into())
    } else if !item.unsaved.outputs.is_empty() {
        Some("CHECK FIRST".into())
    } else if let Some(reason) = unmerged(pr, empty) {
        Some(reason.into())
    } else if !item.is_old(config.days.worktrees) {
        Some("RECENT".into())
    } else {
        None
    };
    item.blocked = worktree_block(root, record, procs)?.or_else(|| holds_other(walk));
    item.ticked = item.blocked.is_none() && item.caution.is_none();
    Ok(item)
}

/// Why the worktree's commits may still be needed. `empty` means it has none of its own.
pub fn unmerged(pr: Pr, empty: bool) -> Option<&'static str> {
    match pr {
        Pr::Merged => None,
        Pr::None if empty => None,
        Pr::Unknown => Some("PR UNKNOWN"),
        Pr::None | Pr::MergedOther | Pr::Open | Pr::Closed => Some("NOT MERGED"),
    }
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

pub fn holds_other(walk: &Walk) -> Option<String> {
    let nested = walk.nested.first()?;
    Some(format!("holds another checkout: {}", nested.display()))
}

/// Everything deleting this worktree would lose, checked when listing and again before deleting.
pub fn unsaved(root: &Path, main: &Path, walk: &Walk) -> Result<Unsaved> {
    let stamp = |rel: PathBuf| {
        let meta = root.join(&rel).symlink_metadata().ok();
        let modified = meta.as_ref().and_then(|m| m.modified().ok());
        (rel, modified, meta.map_or(0, |m| m.len()))
    };
    let changes = git::changes(root)?.into_iter().map(stamp).collect();
    let local = files_only_here(root, main)?
        .into_iter()
        .map(stamp)
        .collect();
    let outputs = walk
        .candidates
        .iter()
        .filter(|(kind, path)| *kind == Kind::Output && !rebuild(path).1 && holds_file(path))
        .map(|(_, path)| {
            let usage = measure(std::slice::from_ref(path), &HashSet::new()).usage();
            (path.clone(), usage.newest, usage.listed)
        })
        .collect();
    Ok(Unsaved {
        changes,
        local,
        outputs,
    })
}

/// Why a folder must stay when another checkout is somewhere inside it.
fn nested_checkout(root: &Path, ignored: HashSet<PathBuf>) -> Option<String> {
    let mut walk = Walk {
        ignored,
        ..Walk::default()
    };
    walk.visit(root, root);
    holds_other(&walk)
}

/// Whether there is any file inside, however deep.
fn holds_file(dir: &Path) -> bool {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .into_iter()
        .any(|e| match e.file_type().is_ok_and(|t| t.is_dir()) {
            true => holds_file(&e.path()),
            false => e.file_name() != ".DS_Store",
        })
}

/// The folders git ignores as a whole, which means that they hold no tracked file.
fn ignored_folders(root: &Path) -> Result<HashSet<PathBuf>> {
    let ignored = git::ignored(root)?;
    Ok(ignored.into_iter().map(|p| root.join(p)).collect())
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
        // Output is only left out where a project can build it again.
        let generated = match artifact_kind(&path, root) {
            Some(Kind::Output) => path.parent().is_some_and(is_project),
            other => other.is_some(),
        };
        if generated {
            return;
        }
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
pub struct Walk {
    ignored: HashSet<PathBuf>,
    candidates: Vec<(Kind, PathBuf)>,
    nested: Vec<PathBuf>,
    /// Newest source file under each folder that holds a JavaScript or Python project.
    packages: BTreeMap<PathBuf, Option<SystemTime>>,
}

impl Walk {
    /// Looks through a checkout, and gives the newest change to its own files.
    pub fn of(root: &Path) -> Result<(Self, Option<SystemTime>)> {
        let mut walk = Self {
            ignored: ignored_folders(root)?,
            ..Self::default()
        };
        let newest = walk.visit(root, root);
        Ok((walk, newest))
    }

    fn visit(&mut self, dir: &Path, root: &Path) -> Option<SystemTime> {
        let mut newest = None;
        let mut package = false;
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == ".DS_Store" {
                continue;
            }
            if !meta.is_dir() {
                package |= PACKAGE_FILES.contains(&name.as_str())
                    || PYTHON_LOCKFILES.contains(&name.as_str());
                newest = newest.max(meta.modified().ok());
            } else if path.join(".git").exists() {
                self.nested.push(path);
            } else if let Some(kind) = self.candidate(&path, root) {
                match may_hold_checkout(kind)
                    .then(|| checkout_inside(&path))
                    .flatten()
                {
                    Some(checkout) => self.nested.push(checkout),
                    None => self.candidates.push((kind, path)),
                }
            } else if !is_heavy(&name) {
                newest = newest.max(self.visit(&path, root));
            }
        }
        if package {
            self.packages.insert(dir.to_path_buf(), newest);
        }
        newest
    }

    /// Source folders can be called `build` too, so output also has to be ignored.
    fn candidate(&self, path: &Path, root: &Path) -> Option<Kind> {
        let ignored = || up_to(path, root).any(|d| self.ignored.contains(d));
        artifact_kind(path, root).filter(|k| *k != Kind::Output || ignored())
    }
}

/// Whether people may keep a repository of their own in this kind of folder.
///
/// Python clones the packages installed from git for editing into the environment itself.
pub fn may_hold_checkout(kind: Kind) -> bool {
    matches!(kind, Kind::Output | Kind::Venv)
}

/// Finds a repository or worktree anywhere inside a folder.
pub fn checkout_inside(dir: &Path) -> Option<PathBuf> {
    if dir.join(".git").exists() {
        return Some(dir.to_path_buf());
    }
    subfolders(dir)
        .iter()
        .find_map(|(path, _)| checkout_inside(path))
}

fn is_project(dir: &Path) -> bool {
    PROJECT_FILES.iter().any(|f| dir.join(f).is_file())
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
    if name == ".build" {
        let made_by_swift =
            path.join("CACHEDIR.TAG").is_file() || path.join("workspace-state.json").is_file();
        return (made_by_swift && parent.join("Package.swift").is_file()).then_some(Kind::Swift);
    }
    if OUTPUTS.contains(&name) {
        return Some(Kind::Output);
    }
    if name == "node_modules" {
        return parent
            .join("package.json")
            .is_file()
            .then_some(Kind::NodeModules);
    }
    if name == ".venv" || name == "venv" {
        return path.join("pyvenv.cfg").is_file().then_some(Kind::Venv);
    }
    if PYTHON_CACHES.contains(&name) {
        return Some(Kind::Cache);
    }
    let in_package = || up_to(parent, root).any(|d| d.join("package.json").is_file());
    (JS_CACHES.contains(&name) && in_package()).then_some(Kind::Cache)
}

/// Generated folders already measured, so a worktree does not measure them again.
struct Measured {
    paths: HashSet<PathBuf>,
    tally: Tally,
}

fn artifacts(
    checkout: &Checkout,
    walk: &Walk,
    config: &Config,
    scope: Scope,
    procs: &Procs,
) -> Result<(Vec<Item>, Measured)> {
    let root = &checkout.record.path;
    let wanted: Vec<&(Kind, PathBuf)> = walk
        .candidates
        .iter()
        .filter(|(kind, _)| scope.includes(*kind))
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
        let tally = measure(&item.paths, &HashSet::new());
        let usage = tally.usage();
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
            Kind::Venv => {
                let project = key.parent().unwrap_or(root);
                let source = walk.packages.get(project).copied().flatten();
                (
                    usage.newest.max(source),
                    config.days.node_modules,
                    python_lockfile(project),
                )
            }
            Kind::Rust | Kind::Swift => (usage.newest, config.days.rust, true),
            _ => (usage.newest, config.days.caches, true),
        };
        if !rebuildable {
            item.notes.push("no lockfile, versions may change".into());
        }
        item.idle_since(last);
        item.blocked = artifact_block(&item, procs);
        if kind == Kind::Output {
            item.notes.push(rebuild(&key).0);
        }
        item.caution = if kind == Kind::Output {
            Some("CHECK FIRST".into())
        } else if !item.is_old(days) {
            Some("RECENT".into())
        } else if !rebuildable {
            Some("NO LOCKFILE".into())
        } else {
            None
        };
        item.ticked = item.blocked.is_none() && item.caution.is_none();
        (item, tally)
    };
    let (mut items, tallies): (Vec<Item>, Vec<Tally>) = groups.into_par_iter().map(build).unzip();
    let measured = Measured {
        paths: items.iter().flat_map(|i| i.paths.clone()).collect(),
        tally: tallies.into_iter().fold(Tally::default(), Tally::merge),
    };
    // Inside a worktree, even a small folder to check must be seen before both are deleted.
    let to_check = |i: &Item| {
        !checkout.is_main
            && i.kind == Kind::Output
            && i.paths.iter().any(|p| !rebuild(p).1 && holds_file(p))
    };
    items.retain(|i| i.kind == Kind::Rust || i.listed_bytes >= SMALLEST || to_check(i));
    Ok((items, measured))
}

/// How an output folder can be made again, and whether the project has a command for it.
fn rebuild(path: &Path) -> (String, bool) {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(".sst") => return ("may hold SST deployment records".into(), false),
        Some("coverage") => return ("usually a test report".into(), false),
        _ => {}
    }
    let command = path
        .parent()
        .and_then(|p| std::fs::read(p.join("package.json")).ok())
        .and_then(|text| serde_json::from_slice::<serde_json::Value>(&text).ok())
        .and_then(|json| Some(json.get("scripts")?.get("build")?.as_str()?.to_owned()));
    match command {
        Some(command) => {
            let short = console::truncate_str(&command, 40, "…");
            (format!("rebuilt by: {short}"), true)
        }
        None => ("no build command found".into(), false),
    }
}

/// Whether a build or dev server is using a generated folder.
pub fn artifact_block(item: &Item, procs: &Procs) -> Option<String> {
    let busy = match item.kind {
        Kind::Rust => procs.named_inside(&CARGO_PROGRAMS, &item.checkout),
        Kind::Swift => procs.named_inside(&SWIFT_PROGRAMS, &item.checkout),
        Kind::Venv => item.paths.iter().filter_map(|p| p.parent()).find_map(|p| {
            // Python on macOS hides which environment it runs from, but not the script.
            let mentioned = || procs.mentions(p).then_some("a running program");
            procs.named_inside(&PYTHON_PROGRAMS, p).or_else(mentioned)
        }),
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

fn python_lockfile(dir: &Path) -> bool {
    PYTHON_LOCKFILES.iter().any(|l| dir.join(l).is_file())
}

fn is_heavy(name: &str) -> bool {
    [
        "node_modules",
        ".venv",
        "venv",
        ".sst",
        ".open-next",
        ".build",
    ]
    .contains(&name)
        || JS_CACHES.contains(&name)
}

pub fn subfolders(dir: &Path) -> Vec<(PathBuf, String)> {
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

/// Replaces characters that could change how the terminal shows a row.
///
/// Names and build commands come from the repositories themselves, so a hostile one could
/// otherwise hide a warning or make one item look like another.
pub fn printable(text: &str) -> String {
    let reorders = |c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    text.chars()
        .map(|c| {
            if c.is_control() || reorders(c) {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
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

//! Which running programs would lose their files if pnpm cleaned its store.
//!
//! pnpm can run programs, Node itself included, straight from the `links` folder of its store.
//! Its cleanup deletes every package there that no registered project links to, running or not.
//! This follows the same rules as pnpm to tell which ones those are.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

use anyhow::Result;

use crate::procs::{Procs, running_files};
use crate::scan::subfolders;

/// Why the store must stay, if a running program would lose its files.
pub fn would_break(store: &Path, procs: &Procs) -> Result<Option<String>> {
    let links = store.join("links");
    let mut running: Vec<(Option<u32>, PathBuf)> = running_files()?
        .into_iter()
        .filter_map(|(process, file)| {
            Some((Some(process), package(file.strip_prefix(&links).ok()?)?))
        })
        .collect();
    for rest in procs.after(&links) {
        let path = rest.split_whitespace().next().unwrap_or_default();
        running.extend(package(Path::new(path)).map(|p| (None, p)));
    }
    if running.is_empty() {
        return Ok(None);
    }
    let projects = projects(store);
    if projects.is_empty() {
        // pnpm deletes no package at all when it knows no project.
        return Ok(None);
    }
    let mut needed = Needed {
        links,
        packages: HashSet::new(),
        visited: HashSet::new(),
    };
    for project in &projects {
        needed.add_project(project);
    }
    let lost = running.iter().find(|(_, p)| !needed.packages.contains(p));
    Ok(lost.map(|(process, package)| {
        let process = process.map_or_else(String::new, |p| format!(" (process {p})"));
        format!(
            "{} is running{process} and would be deleted; restart what uses it first",
            title(package)
        )
    }))
}

/// The scope, name, version and hash that a path inside `links` starts with.
fn package(inside: &Path) -> Option<PathBuf> {
    let parts: Vec<Component> = inside.components().take(5).collect();
    let folder = parts.get(4)?.as_os_str() == "node_modules";
    folder.then(|| parts[..4].iter().collect())
}

/// Such as `node 24.1.0` or `@scope/name 1.0.0`.
fn title(package: &Path) -> String {
    let parts: Vec<_> = package.iter().map(|p| p.to_string_lossy()).collect();
    match parts.as_slice() {
        [scope, name, version, _] if scope == "@" => format!("{name} {version}"),
        [scope, name, version, _] => format!("{scope}/{name} {version}"),
        _ => package.display().to_string(),
    }
}

/// The projects pnpm knows, which it keeps as links to their folders.
fn projects(store: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(store.join("projects"));
    entries
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_symlink()))
        .filter_map(|e| e.path().canonicalize().ok())
        .collect()
}

/// The packages that projects link to, directly or through other packages.
struct Needed {
    links: PathBuf,
    packages: HashSet<PathBuf>,
    visited: HashSet<PathBuf>,
}

impl Needed {
    fn add_project(&mut self, dir: &Path) {
        for (path, name) in subfolders(dir) {
            if name == "node_modules" {
                self.add_links(&path);
            } else if !name.starts_with('.') {
                self.add_project(&path);
            }
        }
    }

    fn add_links(&mut self, dir: &Path) {
        let real = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        if !self.visited.insert(real) {
            return;
        }
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && entry.file_name() != ".pnpm" {
                self.add_links(&path);
            } else if kind.is_symlink()
                && let Ok(target) = std::fs::read_link(&path)
                && let Some(found) = flat(&dir.join(target))
                    .strip_prefix(&self.links)
                    .ok()
                    .and_then(package)
            {
                self.packages.insert(found.clone());
                self.add_links(&self.links.join(found).join("node_modules"));
            }
        }
    }
}

/// Resolves `..` in the text of a path only, as pnpm does.
fn flat(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

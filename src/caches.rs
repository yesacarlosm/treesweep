//! Downloads that package tools keep and share between projects.
//!
//! Only each tool's own cleanup command deletes them, because the tool knows what is still needed.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::home;
use crate::disk::measure;
use crate::pnpm;
use crate::procs::{Procs, is_open, running_files};
use crate::scan::{Item, Kind, Report, printable, subfolders};

struct Cache {
    name: &'static str,
    /// Command that prints the folder.
    locate: &'static [&'static str],
    /// The part of that folder this is about.
    part: &'static str,
    clean: &'static [&'static str],
    /// The command keeps what projects still use, so what it frees is not known before.
    partial: bool,
}

/// How long after its last change an `npx` package may still be installing.
const INSTALLING: Duration = Duration::from_secs(600);
const NPX: &str = "npx packages";
const CACHES: [Cache; 5] = [
    Cache {
        name: "uv",
        locate: &["uv", "cache", "dir"],
        part: "",
        clean: &["uv", "cache", "prune"],
        partial: true,
    },
    Cache {
        name: "pnpm",
        locate: &["pnpm", "store", "path"],
        part: "",
        clean: &["pnpm", "store", "prune"],
        partial: true,
    },
    Cache {
        name: "npm",
        locate: &["npm", "config", "get", "cache"],
        part: "_cacache",
        clean: &["npm", "cache", "clean", "--force"],
        partial: false,
    },
    Cache {
        name: NPX,
        locate: &["npm", "config", "get", "cache"],
        part: "_npx",
        clean: &["npm", "cache", "npx", "rm"],
        partial: false,
    },
    Cache {
        name: "Bun",
        locate: &["bun", "pm", "cache"],
        part: "",
        clean: &["bun", "pm", "cache", "rm"],
        partial: false,
    },
];

/// Every shared cache on this computer. None is ever suggested, because all projects use them.
pub fn list() -> Result<Report> {
    let procs = Procs::snapshot()?;
    let mut items: Vec<Item> = CACHES.iter().filter_map(|c| item(c, &procs)).collect();
    items.sort_by_key(|i| std::cmp::Reverse(i.listed_bytes));
    Ok(Report {
        items,
        warnings: Vec::new(),
    })
}

fn item(cache: &Cache, procs: &Procs) -> Option<Item> {
    let folder = cache.folder()?;
    let mut paths = vec![folder.clone()];
    let mut skipped = 0;
    if cache.name == NPX {
        let all = packages(&folder);
        paths = unused(&all, procs).ok()?;
        skipped = all.len() - paths.len();
    }
    let usage = measure(&paths, &HashSet::new()).usage();
    if usage.listed == 0 {
        return None;
    }
    let mut item = Item::new(Kind::PackageCache, cache.name.into(), paths, folder);
    item.listed_bytes = usage.listed;
    item.partial = cache.partial;
    item.freed_bytes = if cache.partial { 0 } else { usage.freed };
    item.idle_since(usage.newest);
    item.caution = Some("SHARED".into());
    item.notes.push(format!("runs: {}", cache.clean.join(" ")));
    item.notes.push(
        if cache.partial {
            "removes only what nothing uses"
        } else {
            "downloaded again when needed"
        }
        .into(),
    );
    if skipped > 0 {
        item.notes.push(format!("{skipped} in use, kept"));
    }
    item.blocked = cache.busy(&item.checkout, procs);
    for text in item.notes.iter_mut().chain(&mut item.blocked) {
        *text = printable(text);
    }
    Some(item)
}

/// Runs the tool's own cleanup, after checking again that nothing is using the cache.
pub fn clean(item: &Item, procs: &Procs) -> Result<()> {
    let cache = CACHES
        .iter()
        .find(|c| c.name == item.name)
        .context("unknown cache")?;
    if let Some(reason) = cache.busy(&item.checkout, procs) {
        bail!("{reason}");
    }
    if cache.folder().as_ref() != Some(&item.checkout) {
        bail!("the cache moved since the list was made");
    }
    let mut command = tool(cache.clean)?;
    if cache.name == NPX {
        // Without names npm would refuse, or with --force also delete packages in use.
        let unused = unused(&item.paths, procs)?;
        if unused.is_empty() {
            bail!("every package is in use now");
        }
        command.args(unused.iter().filter_map(|p| p.file_name()));
    }
    let out = command
        .output()
        .with_context(|| format!("cannot run {}", cache.clean[0]))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        bail!("{} failed: {}", cache.clean.join(" "), why.trim());
    }
    Ok(())
}

impl Cache {
    fn folder(&self) -> Option<PathBuf> {
        let out = tool(self.locate).ok()?.output().ok()?;
        let text = String::from_utf8(out.stdout).ok()?;
        let folder = Path::new(text.trim());
        if !out.status.success() || !folder.is_absolute() {
            return None;
        }
        let folder = folder.join(self.part).canonicalize().ok()?;
        folder.is_dir().then_some(folder)
    }

    fn busy(&self, folder: &Path, procs: &Procs) -> Option<String> {
        // Installing for `npx` reads npm's downloads.
        let npx = folder.with_file_name("_npx");
        if self.name == "npm" && packages(&npx).iter().any(|p| just_changed(p)) {
            return Some("npx installed something just now; try again in 10 minutes".into());
        }
        let reason = match self.clean[0] {
            "uv" => uv_busy(folder, procs),
            "bun" => bun_busy(folder, procs),
            // Servers started with these can stay open: they do not read the cache.
            "pnpm" if procs.installing(&["pnpm", "pnpm.cjs", "pnpm.mjs"]) => {
                Ok(Some("pnpm is installing; try again when it ends".into()))
            }
            "pnpm" => pnpm::would_break(folder, procs),
            _ if procs.installing(&["npm", "npm-cli.js"]) => {
                Ok(Some("npm is installing; try again when it ends".into()))
            }
            _ => Ok(None),
        };
        // Not knowing what is in use has to protect the cache too.
        reason.unwrap_or_else(|e| Some(format!("cannot tell whether it is in use: {e:#}")))
    }
}

/// A tool's command, run from the home folder so no project's settings change what it does.
fn tool(words: &[&str]) -> Result<Command> {
    let (program, args) = words.split_first().context("empty command")?;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(home().context("HOME is not set")?)
        // If a program starts using the cache right now, uv gives up instead of waiting minutes.
        .env("UV_LOCK_TIMEOUT", "10")
        .stdin(Stdio::null());
    Ok(command)
}

/// The packages `npx` keeps, each in a folder named with a hexadecimal code.
fn packages(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| {
            let name = e.file_name();
            name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
        })
        .map(|e| e.path())
        .collect()
}

/// Whether `npx` may still be installing this package. Nothing runs from it until that ends.
fn just_changed(package: &Path) -> bool {
    ["", "node_modules", "package.json", "package-lock.json"]
        .iter()
        .filter_map(|part| package.join(part).metadata().ok()?.modified().ok())
        // A time in the future also counts as just now.
        .any(|t| t.elapsed().map_or(true, |age| age < INSTALLING))
}

/// The packages that `npx` or `bunx` was asked for when it made this folder.
fn package_names(folder: &Path) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct Package {
        #[serde(default)]
        dependencies: std::collections::HashMap<String, serde_json::Value>,
    }
    std::fs::read(folder.join("package.json"))
        .ok()
        .and_then(|text| serde_json::from_slice::<Package>(&text).ok())
        .map(|p| p.dependencies.into_keys().collect())
        .unwrap_or_default()
}

/// Why uv's cache must stay. uv keeps a lock file open in the cache that each program uses.
fn uv_busy(folder: &Path, procs: &Procs) -> Result<Option<String>> {
    let lock = folder.join(".lock");
    let locked = if lock.exists() {
        is_open(&lock)?
    } else {
        // Older versions have no lock, so any running uv could be using it.
        procs.running(&["uv", "uvx"])
    };
    let used = locked
        || procs.mentions(folder)
        || procs.inside(folder).is_some()
        || running_files()?.iter().any(|(_, f)| f.starts_with(folder));
    Ok(used.then(|| "a program that uv started is using it; close it first".into()))
}

/// Why Bun's cache must stay. Cleaning it also deletes the packages that `bunx` runs.
fn bun_busy(folder: &Path, procs: &Procs) -> Result<Option<String>> {
    if procs.installing(&["bun"]) || procs.running(&["bunx"]) {
        return Ok(Some("bun is installing; try again when it ends".into()));
    }
    let programs = running_files()?;
    let mut packages = Vec::new();
    for (path, name) in subfolders(folder) {
        if name.starts_with(".bunx-") {
            // Packages with a scope are one level deeper.
            for (inner, name) in subfolders(&path) {
                if name.starts_with('@') {
                    packages.extend(subfolders(&inner));
                } else {
                    packages.push((inner, name));
                }
            }
        }
    }
    for (path, name) in packages {
        if just_changed(&path)
            || procs.mentions(&path)
            || procs.inside(&path).is_some()
            || package_names(&path).iter().any(|n| procs.names_package(n))
            || programs.iter().any(|(_, f)| f.starts_with(&path))
        {
            return Ok(Some(format!(
                "{name} may be running from it with bunx; close it first"
            )));
        }
    }
    let used = programs.iter().any(|(_, f)| f.starts_with(folder)) || procs.mentions(folder);
    Ok(used.then(|| "a running program is using it; close it first".into()))
}

/// Leaves out packages that a running program was started from.
fn unused(packages: &[PathBuf], procs: &Procs) -> Result<Vec<PathBuf>> {
    let programs = running_files()?;
    let free = |p: &&PathBuf| {
        // Command lines may name the folder through a link, so only its last part is compared.
        let short = Path::new("_npx").join(p.file_name().unwrap_or_default());
        p.is_dir()
            && !just_changed(p)
            && !procs.mentions(&short)
            && procs.inside(p).is_none()
            && !package_names(p).iter().any(|n| procs.names_package(n))
            && !programs.iter().any(|(_, f)| f.starts_with(p))
    };
    Ok(packages.iter().filter(free).cloned().collect())
}

//! What to scan and how old "old" is.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Age limits, in days without activity.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Days {
    pub worktrees: u64,
    pub rust: u64,
    pub caches: u64,
    pub node_modules: u64,
}

impl Default for Days {
    fn default() -> Self {
        Self {
            worktrees: 2,
            rust: 2,
            caches: 2,
            node_modules: 14,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Folders that hold your repositories.
    pub folders: Vec<PathBuf>,
    /// Folders where coding agents keep worktrees outside the repository.
    pub agent_folders: Vec<PathBuf>,
    /// Ask GitHub once a day whether a newer version is out.
    pub update_check: bool,
    pub days: Days,
}

impl Default for Config {
    fn default() -> Self {
        let agent_folders = [
            "~/.codex/worktrees",
            "~/.local/share/opencode/worktree",
            "~/.cursor/worktrees",
        ];
        Self {
            folders: Vec::new(),
            agent_folders: agent_folders.iter().map(PathBuf::from).collect(),
            update_check: true,
            days: Days::default(),
        }
    }
}

impl Config {
    /// Reads the saved settings, or `None` when setup has not run yet.
    pub fn load() -> Result<Option<Self>> {
        let file = path()?;
        match std::fs::read_to_string(&file) {
            Ok(text) => toml::from_str(&text)
                .map(Some)
                .with_context(|| format!("{} is not valid", file.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", file.display())),
        }
    }

    pub fn save(&self) -> Result<()> {
        let file = path()?;
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&file, toml::to_string_pretty(self)?)
            .with_context(|| format!("cannot write {}", file.display()))
    }

    /// Adds a folder to scan. Returns false when it was already there.
    pub fn add(&mut self, input: &str) -> Result<bool> {
        let folder = existing_folder(input)?;
        if self
            .folders
            .iter()
            .any(|f| resolve(f).is_some_and(|f| f == folder))
        {
            return Ok(false);
        }
        self.folders.push(folder);
        Ok(true)
    }

    /// Removes a folder from either list. Returns false when it was not there.
    pub fn remove(&mut self, input: &str) -> bool {
        let wanted = absolute(Path::new(input));
        let keep = |f: &PathBuf| {
            let f = absolute(f);
            f != wanted
                && !(f.canonicalize().is_ok()
                    && f.canonicalize().ok() == wanted.canonicalize().ok())
        };
        let before = self.folders.len() + self.agent_folders.len();
        self.folders.retain(keep);
        self.agent_folders.retain(keep);
        before != self.folders.len() + self.agent_folders.len()
    }
}

/// `TREESWEEP_CONFIG`, or `~/.config/treesweep/config.toml`.
pub fn path() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("TREESWEEP_CONFIG") {
        return Ok(PathBuf::from(p));
    }
    Ok(home()
        .context("HOME is not set")?
        .join(".config/treesweep/config.toml"))
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

fn absolute(path: &Path) -> PathBuf {
    let expanded = match (path.strip_prefix("~"), home()) {
        (Ok(rest), Some(home)) => home.join(rest),
        _ => path.to_path_buf(),
    };
    std::path::absolute(&expanded).unwrap_or(expanded)
}

/// The real location of a configured folder, or `None` when it does not exist.
pub fn resolve(path: &Path) -> Option<PathBuf> {
    absolute(path).canonicalize().ok().filter(|p| p.is_dir())
}

fn existing_folder(input: &str) -> Result<PathBuf> {
    let input = input.trim();
    if input.is_empty() {
        bail!("no folder given");
    }
    let Some(folder) = resolve(Path::new(input)) else {
        bail!("{input} is not a folder");
    };
    if folder == Path::new("/") {
        bail!("the whole disk is too much to scan; pick the folder that holds your repositories");
    }
    Ok(folder)
}

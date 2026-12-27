//! Deletes one item, after checking again that it is still safe.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::caches;
use crate::disk::measure;
use crate::git;
use crate::procs::Procs;
use crate::scan::{
    Item, Kind, Walk, artifact_block, artifact_kind, checkout_inside, holds_other, in_use,
    linked_git_dir, loose_build, may_hold_checkout, unsaved, worktree_block,
};

pub fn remove(item: &Item) -> Result<()> {
    // Time passes between listing and confirming, so nothing from the list is trusted.
    let procs = Procs::snapshot()?;
    match item.kind {
        Kind::Worktree => remove_worktree(item, &procs),
        Kind::Leftover => remove_leftover(&item.checkout, &procs),
        Kind::StaleRecords => git::run(&item.checkout, &["worktree", "prune"]).map(drop),
        Kind::PackageCache => caches::clean(item, &procs),
        Kind::Rust | Kind::Swift | Kind::NodeModules | Kind::Venv | Kind::Cache | Kind::Output => {
            remove_artifact(item, &procs)
        }
    }
}

fn remove_worktree(item: &Item, procs: &Procs) -> Result<()> {
    let root = &item.checkout;
    let records = git::worktrees(root)?;
    let main = records
        .first()
        .context("git lists no worktrees")?
        .path
        .clone();
    let record = records
        .iter()
        .skip(1)
        .find(|w| w.path.canonicalize().is_ok_and(|p| p == *root))
        .context("git no longer lists this worktree")?;
    if let Some(reason) = worktree_block(root, record, procs)? {
        bail!("{reason}");
    }
    let (walk, _) = Walk::of(root)?;
    if let Some(reason) = holds_other(&walk) {
        bail!("{reason}");
    }
    if unsaved(root, &main, &walk)? != item.unsaved || git::head(root)? != item.head {
        bail!("it changed since the list was made; run treesweep again");
    }
    let mut args = vec!["worktree".into(), "remove".into()];
    if item.changes > 0 {
        args.push("--force".into());
    }
    args.push(record.path.clone().into_os_string());
    git::run(&main, &args).map(drop)
}

fn remove_leftover(root: &Path, procs: &Procs) -> Result<()> {
    if let Some(reason) = in_use(root, procs) {
        bail!("{reason}");
    }
    match linked_git_dir(root) {
        Some(target) if !target.exists() => {}
        _ => bail!("its repository is back; run treesweep again"),
    }
    std::fs::remove_dir_all(root).context("cannot delete it completely")
}

fn remove_artifact(item: &Item, procs: &Procs) -> Result<()> {
    if let Some(reason) = artifact_block(item, procs) {
        bail!("{reason}");
    }
    let loose = |p: &PathBuf| loose_build(p) == Some(item.kind);
    let safe = if item.paths.iter().all(loose) {
        item.paths.iter().cloned().collect()
    } else {
        git::disposable(&item.checkout, &item.paths)?
    };
    for path in &item.paths {
        let is_folder = path.symlink_metadata().is_ok_and(|m| m.is_dir());
        if !is_folder
            || !safe.contains(path)
            || artifact_kind(path, &item.checkout) != Some(item.kind)
        {
            bail!("{} changed since the list was made", path.display());
        }
        // These may hold someone's own files, so any newer content or checkout stops it.
        if may_hold_checkout(item.kind)
            && let Some(checkout) = checkout_inside(path)
        {
            bail!("it holds another checkout: {}", checkout.display());
        }
        if item.kind == Kind::Output
            && (measure(&item.paths, &HashSet::new()).usage().newest != item.last_active)
        {
            bail!("{} changed since the list was made", path.display());
        }
    }
    for path in &item.paths {
        std::fs::remove_dir_all(path)
            .with_context(|| format!("cannot delete all of {}", path.display()))?;
    }
    Ok(())
}

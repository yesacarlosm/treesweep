//! Safety rules, checked against real throwaway repositories.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use crate::config::{Config, Days};
use crate::remove::remove;
use crate::scan::{Item, Kind, Scope, scan};

struct Lab {
    _dir: TempDir,
    root: PathBuf,
    repo: PathBuf,
}

impl Lab {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("code/app");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        write(
            &repo.join(".gitignore"),
            "target/\nnode_modules/\n.env\n.next/\n.worktrees/\n",
        );
        write(&repo.join("Cargo.toml"), "[package]\n");
        write(&repo.join("package.json"), "{}");
        commit(&repo, "first");
        Self {
            _dir: dir,
            root,
            repo,
        }
    }

    fn worktree(&self, name: &str) -> PathBuf {
        let path = self.repo.join(".worktrees").join(name);
        git(
            &self.repo,
            &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
        );
        path
    }

    fn items(&self) -> Vec<Item> {
        let config = Config {
            folders: vec![self.root.join("code")],
            agent_folders: vec![],
            days: Days {
                worktrees: 0,
                rust: 0,
                caches: 0,
                node_modules: 0,
            },
        };
        let scope = Scope {
            worktrees: true,
            rust: true,
            javascript_and_caches: true,
            pull_requests: false,
        };
        let report = scan(&config, scope).unwrap();
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
        report.items
    }

    fn find(&self, kind: Kind, path: &Path) -> Option<Item> {
        self.items()
            .into_iter()
            .find(|i| i.kind == kind && i.paths.iter().any(|p| p == path))
    }
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "-C",
        ])
        .arg(dir)
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?} failed");
}

fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn cargo_target(checkout: &Path) -> PathBuf {
    let target = checkout.join("target");
    write(&target.join("CACHEDIR.TAG"), "x");
    write(&target.join("debug/app"), "binary");
    target
}

#[test]
fn main_checkout_should_never_be_offered() {
    let lab = Lab::new();
    lab.worktree("one");
    assert!(lab.items().iter().all(|i| !i.paths.contains(&lab.repo)));
}

#[test]
fn removing_a_worktree_should_keep_its_branch() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    remove(&lab.find(Kind::Worktree, &path).unwrap()).unwrap();
    assert!(!path.exists());
    git(
        &lab.repo,
        &["rev-parse", "--verify", "-q", "refs/heads/one"],
    );
}

#[test]
fn worktree_without_a_merged_pr_should_not_be_ticked() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    assert!(!lab.find(Kind::Worktree, &path).unwrap().ticked);
}

#[test]
fn uncommitted_files_should_need_a_second_confirmation() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    write(&path.join("new.txt"), "work");
    let item = lab.find(Kind::Worktree, &path).unwrap();
    assert_eq!((item.changes, item.risky(), item.ticked), (1, true, false));
}

#[test]
fn worktree_changed_after_listing_should_be_kept() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    let item = lab.find(Kind::Worktree, &path).unwrap();
    write(&path.join("new.txt"), "work");
    assert!(remove(&item).is_err());
    assert!(path.join("new.txt").exists());
}

#[test]
fn commits_without_a_branch_should_block_deletion() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    git(&path, &["checkout", "-q", "--detach"]);
    commit(&path, "only here");
    let item = lab.find(Kind::Worktree, &path).unwrap();
    assert!(item.blocked.as_ref().unwrap().contains("only here"));
    assert!(remove(&item).is_err());
    assert!(path.exists());
}

#[test]
fn locked_worktree_should_be_blocked() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    git(&lab.repo, &["worktree", "lock", path.to_str().unwrap()]);
    assert!(lab.find(Kind::Worktree, &path).unwrap().blocked.is_some());
}

#[test]
fn worktree_in_use_should_be_blocked() {
    let lab = Lab::new();
    let path = lab.worktree("café");
    let mut program = Command::new("sleep")
        .arg("30")
        .current_dir(&path)
        .spawn()
        .unwrap();
    let blocked = lab.find(Kind::Worktree, &path).unwrap().blocked;
    program.kill().unwrap();
    program.wait().unwrap();
    assert_eq!(blocked.as_deref(), Some("open in sleep"));
}

#[test]
fn worktree_holding_another_checkout_should_be_blocked() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    let inner = path.join(".worktrees/inner");
    git(
        &lab.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "inner",
            inner.to_str().unwrap(),
        ],
    );
    assert!(
        lab.find(Kind::Worktree, &path)
            .unwrap()
            .blocked
            .unwrap()
            .contains("another checkout")
    );
}

#[test]
fn local_env_file_should_be_reported_only_when_it_differs() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    write(&lab.repo.join(".env"), "A=1");
    write(&path.join(".env"), "A=1");
    let notes = |lab: &Lab| lab.find(Kind::Worktree, &path).unwrap().notes.join(" ");
    assert!(!notes(&lab).contains(".env"));
    write(&path.join(".env"), "A=2");
    assert!(notes(&lab).contains(".env"));
}

#[test]
fn rust_build_should_be_removed_without_touching_source() {
    let lab = Lab::new();
    let target = cargo_target(&lab.repo);
    let item = lab.find(Kind::Rust, &target).unwrap();
    assert!(item.ticked);
    remove(&item).unwrap();
    assert!(!target.exists());
    assert!(lab.repo.join("Cargo.toml").exists());
}

#[test]
fn target_holding_a_tracked_file_should_not_be_offered() {
    let lab = Lab::new();
    let target = cargo_target(&lab.repo);
    git(&lab.repo, &["add", "-f", "target/debug/app"]);
    assert!(lab.find(Kind::Rust, &target).is_none());
}

#[test]
fn target_git_does_not_ignore_should_not_be_offered() {
    let lab = Lab::new();
    let target = cargo_target(&lab.repo);
    write(&lab.repo.join(".gitignore"), "");
    assert!(lab.find(Kind::Rust, &target).is_none());
}

#[test]
fn target_not_made_by_cargo_should_not_be_offered() {
    let lab = Lab::new();
    write(&lab.repo.join("target/notes.txt"), "mine");
    assert!(lab.find(Kind::Rust, &lab.repo.join("target")).is_none());
}

#[test]
fn linked_node_modules_should_not_be_offered() {
    let lab = Lab::new();
    let real = lab.root.join("shared");
    write(&real.join("a.js"), "x");
    std::os::unix::fs::symlink(&real, lab.repo.join("node_modules")).unwrap();
    assert!(
        lab.find(Kind::NodeModules, &lab.repo.join("node_modules"))
            .is_none()
    );
}

#[test]
fn node_modules_should_be_ticked_only_with_a_lockfile() {
    let lab = Lab::new();
    let modules = lab.repo.join("node_modules");
    write(&modules.join("a/index.js"), &"x".repeat(2_000_000));
    assert!(!lab.find(Kind::NodeModules, &modules).unwrap().ticked);
    write(&lab.repo.join("pnpm-lock.yaml"), "x");
    assert!(lab.find(Kind::NodeModules, &modules).unwrap().ticked);
}

#[test]
fn leftover_folder_should_be_found_but_not_ticked() {
    let lab = Lab::new();
    let path = lab.root.join("code/orphan");
    write(
        &path.join(".git"),
        "gitdir: /nowhere/.git/worktrees/orphan\n",
    );
    let item = lab.find(Kind::Leftover, &path).unwrap();
    assert_eq!((item.ticked, item.risky()), (false, true));
    remove(&item).unwrap();
    assert!(!path.exists());
}

#[test]
fn records_of_missing_worktrees_should_be_pruned() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    fs::remove_dir_all(&path).unwrap();
    let find = || {
        lab.items()
            .into_iter()
            .find(|i| i.kind == Kind::StaleRecords)
    };
    remove(&find().unwrap()).unwrap();
    assert!(find().is_none());
}

#[test]
fn hard_links_kept_elsewhere_should_not_count_as_freed() {
    let lab = Lab::new();
    let store = lab.root.join("store.bin");
    fs::write(&store, vec![7u8; 2_000_000]).unwrap();
    let modules = lab.repo.join("node_modules");
    fs::create_dir_all(&modules).unwrap();
    fs::hard_link(&store, modules.join("a.bin")).unwrap();
    let item = lab.find(Kind::NodeModules, &modules).unwrap();
    assert!(item.listed_bytes >= 2_000_000);
    assert_eq!(item.freed_bytes, 0);
}

#[test]
fn python_caches_should_not_be_held_by_a_node_program() {
    let lab = Lab::new();
    write(&lab.repo.join(".gitignore"), "__pycache__/\n");
    let cache = lab.repo.join("__pycache__");
    write(&cache.join("a.pyc"), &"x".repeat(2_000_000));
    let node = lab.root.join("node");
    fs::copy("/bin/sleep", &node).unwrap();
    let mut program = Command::new(&node)
        .arg("30")
        .current_dir(&lab.repo)
        .spawn()
        .unwrap();
    let blocked = lab.find(Kind::Cache, &cache).unwrap().blocked;
    program.kill().unwrap();
    program.wait().unwrap();
    assert_eq!(blocked, None);
}

#[test]
fn everything_not_suggested_should_say_why() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    write(&path.join("new.txt"), "work");
    lab.worktree("two");
    cargo_target(&lab.repo);
    write(&lab.repo.join("node_modules/a.js"), &"x".repeat(2_000_000));
    let items = lab.items();
    let caution = |kind, name: &str| {
        let item = items
            .iter()
            .find(|i| i.kind == kind && i.name.contains(name));
        item.unwrap().caution.clone()
    };
    assert_eq!(
        caution(Kind::Worktree, "one").as_deref(),
        Some("1 UNCOMMITTED")
    );
    assert_eq!(
        caution(Kind::Worktree, "two").as_deref(),
        Some("PR UNKNOWN")
    );
    assert_eq!(
        caution(Kind::NodeModules, "app").as_deref(),
        Some("NO LOCKFILE")
    );
    assert_eq!(caution(Kind::Rust, "app"), None);
}

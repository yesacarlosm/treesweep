//! Safety rules, checked against real throwaway repositories.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use tempfile::TempDir;

use crate::config::{Config, Days};
use crate::git::{Pr, nothing_to_merge};
use crate::remove::remove;
use crate::scan::{Item, Kind, Scope, scan, unmerged};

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

    /// A worktree with no branch, and so no pull request, on a commit that `origin` has.
    fn empty_worktree(&self, name: &str) -> PathBuf {
        git(
            &self.repo,
            &["update-ref", "refs/remotes/origin/main", "main"],
        );
        let path = self.worktree(name);
        git(&path, &["checkout", "-q", "--detach"]);
        path
    }

    fn items(&self) -> Vec<Item> {
        self.items_idle_for(0)
    }

    fn items_idle_for(&self, worktree_days: u64) -> Vec<Item> {
        let config = Config {
            folders: vec![self.root.join("code")],
            agent_folders: vec![],
            update_check: false,
            days: Days {
                worktrees: worktree_days,
                rust: 0,
                caches: 0,
                node_modules: 0,
            },
        };
        let scope = Scope {
            worktrees: true,
            rust: true,
            other_builds: true,
            pull_requests: false,
        };
        let report = scan(&config, scope, &|_, _| {}).unwrap();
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
fn only_a_missing_pr_should_be_excused_by_having_no_commits() {
    assert_eq!(unmerged(Pr::None, true), None);
    assert_eq!(unmerged(Pr::None, false), Some("NOT MERGED"));
    assert_eq!(unmerged(Pr::Merged, false), None);
    for pr in [Pr::Open, Pr::Closed, Pr::MergedOther] {
        assert_eq!(unmerged(pr, true), Some("NOT MERGED"));
    }
    assert_eq!(unmerged(Pr::Unknown, true), Some("PR UNKNOWN"));
}

#[test]
fn worktree_without_commits_of_its_own_should_be_ticked() {
    let lab = Lab::new();
    let path = lab.empty_worktree("one");
    let item = lab.find(Kind::Worktree, &path).unwrap();
    assert_eq!((item.ticked, item.caution.as_deref()), (true, None));
    assert!(item.notes.contains(&"no commits of its own".to_owned()));
    remove(&item).unwrap();
    assert!(!path.exists());
}

#[test]
fn worktree_with_a_commit_of_its_own_should_not_be_ticked() {
    let lab = Lab::new();
    let path = lab.empty_worktree("one");
    git(&path, &["checkout", "-q", "one"]);
    commit(&path, "work");
    // The branch keeps the commit, so the worktree is not blocked.
    git(&path, &["checkout", "-q", "--detach"]);
    let item = lab.find(Kind::Worktree, &path).unwrap();
    assert_eq!(item.blocked, None);
    assert_eq!(
        (item.ticked, item.caution.as_deref()),
        (false, Some("NOT MERGED"))
    );
}

#[test]
fn nothing_to_merge_should_follow_the_default_branch_of_origin() {
    let lab = Lab::new();
    assert!(!nothing_to_merge(&lab.repo));
    let path = lab.empty_worktree("one");
    assert!(nothing_to_merge(&path));
    commit(&path, "work");
    assert!(!nothing_to_merge(&path));
    git(&path, &["update-ref", "refs/remotes/origin/dev", "HEAD"]);
    assert!(!nothing_to_merge(&path));
    git(
        &path,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/dev",
        ],
    );
    assert!(nothing_to_merge(&path));
}

#[test]
fn recent_worktree_without_commits_should_not_be_ticked() {
    let lab = Lab::new();
    let path = lab.empty_worktree("one");
    let items = lab.items_idle_for(2);
    let item = items.iter().find(|i| i.paths.contains(&path)).unwrap();
    assert_eq!(
        (item.ticked, item.caution.as_deref()),
        (false, Some("RECENT"))
    );
}

#[test]
fn worktree_without_commits_should_still_be_kept_while_in_use() {
    let lab = Lab::new();
    let path = lab.empty_worktree("one");
    let mut program = Command::new("sleep")
        .arg("30")
        .current_dir(&path)
        .spawn()
        .unwrap();
    let item = lab.find(Kind::Worktree, &path).unwrap();
    program.kill().unwrap();
    program.wait().unwrap();
    assert_eq!(
        (item.ticked, item.blocked.as_deref()),
        (false, Some("open in sleep"))
    );
}

#[test]
fn worktree_without_commits_should_not_be_ticked_with_local_work() {
    let lab = Lab::new();
    let path = lab.empty_worktree("one");
    let found = || {
        let item = lab.find(Kind::Worktree, &path).unwrap();
        (item.ticked, item.caution)
    };
    write(&path.join(".env"), "A=1");
    assert_eq!(found(), (false, Some("LOCAL FILES".into())));
    write(&path.join("new.txt"), "work");
    assert_eq!(found(), (false, Some("1 UNCOMMITTED".into())));
}

#[test]
fn commit_made_after_listing_should_keep_the_worktree() {
    let lab = Lab::new();
    let path = lab.empty_worktree("one");
    git(&path, &["checkout", "-q", "one"]);
    let item = lab.find(Kind::Worktree, &path).unwrap();
    commit(&path, "work");
    assert!(remove(&item).is_err());
    assert!(path.exists());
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
    let program = start_copy(&node, &lab.repo);
    let blocked = lab.find(Kind::Cache, &cache).unwrap().blocked;
    stop(program);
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

#[test]
fn worktree_size_should_count_its_builds_once() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    let target = cargo_target(&path);
    fs::write(target.join("debug/big"), vec![7u8; 5_000_000]).unwrap();
    let build = lab.find(Kind::Rust, &target).unwrap().listed_bytes;
    let whole = lab.find(Kind::Worktree, &path).unwrap().listed_bytes;
    assert!(
        whole > build && whole < build + 1_000_000,
        "{whole} vs {build}"
    );
}

#[test]
fn hard_links_between_a_build_and_its_worktree_should_count_as_freed() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    let target = cargo_target(&path);
    fs::write(target.join("big"), vec![7u8; 5_000_000]).unwrap();
    fs::hard_link(target.join("big"), path.join("copy")).unwrap();
    assert!(lab.find(Kind::Rust, &target).unwrap().freed_bytes < 1_000_000);
    assert!(lab.find(Kind::Worktree, &path).unwrap().freed_bytes >= 5_000_000);
}

/// A worktree whose repository ignores the usual output folders.
fn lab_with_output() -> (Lab, PathBuf) {
    let lab = Lab::new();
    write(
        &lab.repo.join(".gitignore"),
        "dist/\nbuild/\n.build/\nnotes/\n.env\n.worktrees/\n",
    );
    commit(&lab.repo, "ignore output");
    let path = lab.worktree("one");
    (lab, path)
}

fn big(path: &Path) {
    write(path, &"x".repeat(2_000_000));
}

#[test]
fn output_should_be_listed_with_a_warning_but_not_ticked() {
    let (lab, _) = lab_with_output();
    write(
        &lab.repo.join("package.json"),
        r#"{"scripts":{"build":"vite build"}}"#,
    );
    big(&lab.repo.join("dist/app.js"));
    let item = lab.find(Kind::Output, &lab.repo.join("dist")).unwrap();
    assert_eq!(
        (item.ticked, item.caution.as_deref()),
        (false, Some("CHECK FIRST"))
    );
    assert_eq!(item.notes, ["rebuilt by: vite build"]);
    remove(&item).unwrap();
    assert!(!lab.repo.join("dist").exists() && lab.repo.join("package.json").exists());
}

#[test]
fn output_with_tracked_files_should_not_be_offered() {
    let (lab, _) = lab_with_output();
    big(&lab.repo.join("build/source.rs"));
    git(&lab.repo, &["add", "-f", "build/source.rs"]);
    assert!(lab.find(Kind::Output, &lab.repo.join("build")).is_none());
}

#[test]
fn output_git_does_not_ignore_should_not_be_offered() {
    let (lab, _) = lab_with_output();
    big(&lab.repo.join("out/report"));
    assert!(lab.find(Kind::Output, &lab.repo.join("out")).is_none());
}

#[test]
fn output_holding_a_repository_should_not_be_offered() {
    let (lab, path) = lab_with_output();
    for checkout in [&lab.repo, &path] {
        let inner = checkout.join("build/deep/other");
        fs::create_dir_all(&inner).unwrap();
        git(&inner, &["init", "-q"]);
        big(&checkout.join("build/file"));
        assert!(lab.find(Kind::Output, &checkout.join("build")).is_none());
    }
    let blocked = lab.find(Kind::Worktree, &path).unwrap().blocked;
    assert!(blocked.unwrap().contains("another checkout"));
}

#[test]
fn output_changed_after_listing_should_be_kept() {
    let (lab, _) = lab_with_output();
    big(&lab.repo.join("dist/app.js"));
    let item = lab.find(Kind::Output, &lab.repo.join("dist")).unwrap();
    write(&lab.repo.join("dist/mine.txt"), "work");
    assert!(remove(&item).is_err());
    assert!(lab.repo.join("dist/mine.txt").exists());
}

#[test]
fn output_outside_a_project_should_count_as_local_files() {
    let (lab, path) = lab_with_output();
    write(&path.join("dist/app.js"), "built");
    let caution = |lab: &Lab| lab.find(Kind::Worktree, &path).unwrap().caution;
    assert_ne!(caution(&lab).as_deref(), Some("LOCAL FILES"));
    write(&path.join("papers/build/thesis.pdf"), "mine");
    assert_eq!(caution(&lab).as_deref(), Some("LOCAL FILES"));
}

#[test]
fn swift_build_should_be_ticked_only_when_swift_made_it() {
    let (lab, _) = lab_with_output();
    let build = lab.repo.join(".build");
    big(&build.join("app"));
    write(&lab.repo.join("Package.swift"), "");
    assert!(lab.find(Kind::Swift, &build).is_none());
    write(&build.join("workspace-state.json"), "{}");
    let item = lab.find(Kind::Swift, &build).unwrap();
    assert!(item.ticked);
    remove(&item).unwrap();
    assert!(!build.exists());
}

#[test]
fn swapping_one_uncommitted_file_for_another_should_keep_the_worktree() {
    let (lab, path) = lab_with_output();
    write(&path.join("a.txt"), "a");
    let item = lab.find(Kind::Worktree, &path).unwrap();
    fs::rename(path.join("a.txt"), path.join("b.txt")).unwrap();
    assert!(remove(&item).is_err());
    assert!(path.join("b.txt").exists());
}

#[test]
fn local_file_edited_after_listing_should_keep_the_worktree() {
    let (lab, path) = lab_with_output();
    let item = lab.find(Kind::Worktree, &path).unwrap();
    write(&path.join(".env"), "SECRET=1");
    assert!(remove(&item).is_err());
    assert!(path.join(".env").exists());
}

#[test]
fn checkout_added_after_listing_should_keep_the_worktree() {
    let (lab, path) = lab_with_output();
    let item = lab.find(Kind::Worktree, &path).unwrap();
    let inner = path.join("notes/inner");
    fs::create_dir_all(&inner).unwrap();
    git(&inner, &["init", "-q"]);
    assert!(
        remove(&item)
            .unwrap_err()
            .to_string()
            .contains("another checkout")
    );
    assert!(inner.exists());
}

#[test]
fn folders_should_follow_their_worktree() {
    let lab = Lab::new();
    let path = lab.worktree("one");
    cargo_target(&path);
    cargo_target(&lab.repo);
    let order: Vec<_> = lab
        .items()
        .iter()
        .map(|i| (i.kind, i.checkout == path))
        .collect();
    let expected = [
        (Kind::Worktree, true),
        (Kind::Rust, true),
        (Kind::Rust, false),
    ];
    assert_eq!(order, expected);
}

const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";

/// A Swift project beside the repository, outside git.
fn loose_swift(lab: &Lab) -> PathBuf {
    let project = lab.root.join("code/loose/app");
    write(&project.join("Package.swift"), "");
    let build = project.join(".build");
    write(&build.join("CACHEDIR.TAG"), TAG);
    // Swift keeps its downloaded libraries here as repositories.
    fs::create_dir_all(build.join("checkouts/library/.git")).unwrap();
    big(&build.join("app"));
    build
}

#[test]
fn builds_outside_git_should_be_removed_without_touching_source() {
    let lab = Lab::new();
    let swift = loose_swift(&lab);
    let rust = lab.root.join("code/loose/tool/target");
    write(&rust.with_file_name("Cargo.toml"), "[package]");
    write(&rust.join("CACHEDIR.TAG"), TAG);
    for (kind, path) in [(Kind::Swift, &swift), (Kind::Rust, &rust)] {
        let item = lab.find(kind, path).unwrap();
        assert!(item.ticked);
        remove(&item).unwrap();
        assert!(!path.exists());
    }
    assert!(swift.with_file_name("Package.swift").exists());
    assert!(rust.with_file_name("Cargo.toml").exists());
}

#[test]
fn build_outside_git_should_need_the_tools_signature() {
    let lab = Lab::new();
    let build = loose_swift(&lab);
    let item = lab.find(Kind::Swift, &build).unwrap();
    write(&build.join("CACHEDIR.TAG"), "something else");
    assert!(lab.find(Kind::Swift, &build).is_none());
    assert!(remove(&item).is_err());
    assert!(build.exists());
}

#[test]
fn build_outside_git_should_need_its_project_file() {
    let lab = Lab::new();
    let build = loose_swift(&lab);
    fs::remove_file(build.with_file_name("Package.swift")).unwrap();
    assert!(lab.find(Kind::Swift, &build).is_none());
}

#[test]
fn signed_build_inside_a_repository_should_still_follow_git() {
    let lab = Lab::new();
    let target = cargo_target(&lab.repo);
    write(&target.join("CACHEDIR.TAG"), TAG);
    write(&lab.repo.join(".gitignore"), "");
    assert!(lab.find(Kind::Rust, &target).is_none());
}

#[test]
fn text_from_a_repository_should_not_reach_the_terminal_as_codes() {
    let (lab, path) = lab_with_output();
    write(
        &lab.repo.join("package.json"),
        r#"{"scripts":{"build":"x\u001b[2K\u001b[1A\u202e"}}"#,
    );
    big(&lab.repo.join("dist/app.js"));
    let odd = lab.repo.join(".worktrees/bad\u{1b}[2Kname\nnext");
    git(
        &lab.repo,
        &["worktree", "add", "-q", "-b", "odd", odd.to_str().unwrap()],
    );
    write(&path.join(".env"), "A=1");
    let items = lab.items();
    assert_eq!(items.iter().filter(|i| i.kind == Kind::Worktree).count(), 2);
    for item in &items {
        let text = format!(
            "{}{}{}",
            item.name,
            item.notes.join(""),
            item.blocked.as_deref().unwrap_or_default()
        );
        assert!(
            !text.contains(|c: char| c.is_control() || c == '\u{202e}'),
            "{text:?}"
        );
    }
    // Only what is shown changes: the real folder is still the one deleted.
    remove(&lab.find(Kind::Worktree, &odd).unwrap()).unwrap();
    assert!(!odd.exists() && path.exists());
}

#[test]
fn worktree_with_output_nothing_rebuilds_should_say_check_first() {
    let (lab, path) = lab_with_output();
    write(&path.join("dist/mine"), "a small file");
    let item = lab.find(Kind::Worktree, &path).unwrap();
    assert_eq!(item.caution.as_deref(), Some("CHECK FIRST"));
    assert!(!item.ticked);
    assert!(item.notes.contains(&"check first: dist".to_owned()));
    // Small folders are normally left out, but not when a worktree would take them along.
    assert!(lab.find(Kind::Output, &path.join("dist")).is_some());
    let package = r#"{"scripts":{"build":"vite build"}}"#;
    write(&path.join("package.json"), package);
    commit(&path, "add a build command");
    let item = lab.find(Kind::Worktree, &path).unwrap();
    assert_ne!(item.caution.as_deref(), Some("CHECK FIRST"));
}

#[test]
fn empty_output_should_not_need_a_check() {
    let (lab, path) = lab_with_output();
    fs::create_dir_all(path.join("dist/deep")).unwrap();
    let item = lab.find(Kind::Worktree, &path).unwrap();
    assert_ne!(item.caution.as_deref(), Some("CHECK FIRST"));
}

#[test]
fn output_added_or_changed_after_listing_should_keep_the_worktree() {
    let (lab, path) = lab_with_output();
    let before = lab.find(Kind::Worktree, &path).unwrap();
    write(&path.join("dist/mine"), "a");
    assert!(remove(&before).is_err());
    let listed = lab.find(Kind::Worktree, &path).unwrap();
    write(&path.join("dist/more"), "b");
    assert!(remove(&listed).is_err());
    remove(&lab.find(Kind::Worktree, &path).unwrap()).unwrap();
    assert!(!path.exists());
}

fn venv(project: &Path) -> PathBuf {
    let venv = project.join(".venv");
    write(&venv.join("pyvenv.cfg"), "home = /usr/bin\n");
    big(&venv.join("lib/package.py"));
    venv
}

#[test]
fn python_environment_should_be_ticked_only_with_a_lockfile() {
    let lab = Lab::new();
    write(&lab.repo.join(".gitignore"), ".venv/\n");
    let path = venv(&lab.repo.join("api"));
    write(&lab.repo.join("api/requirements.txt"), "six");
    let item = lab.find(Kind::Venv, &path).unwrap();
    assert_eq!(
        (item.ticked, item.caution.as_deref()),
        (false, Some("NO LOCKFILE"))
    );
    write(&lab.repo.join("api/uv.lock"), "");
    let item = lab.find(Kind::Venv, &path).unwrap();
    assert!(item.ticked);
    remove(&item).unwrap();
    assert!(!path.exists() && lab.repo.join("api/uv.lock").exists());
}

#[test]
fn folder_called_venv_should_not_be_offered_without_its_signature() {
    let lab = Lab::new();
    write(&lab.repo.join(".gitignore"), "venv/\n");
    write(&lab.repo.join("uv.lock"), "");
    big(&lab.repo.join("venv/notes"));
    assert!(lab.find(Kind::Venv, &lab.repo.join("venv")).is_none());
}

#[test]
fn python_environment_outside_git_should_need_a_lockfile() {
    let lab = Lab::new();
    let project = lab.root.join("code/loose/api");
    let path = venv(&project);
    assert!(lab.find(Kind::Venv, &path).is_none());
    write(&project.join("uv.lock"), "");
    let item = lab.find(Kind::Venv, &path).unwrap();
    assert!(item.ticked);
    fs::remove_file(project.join("uv.lock")).unwrap();
    assert!(remove(&item).is_err());
    write(&project.join("uv.lock"), "");
    remove(&item).unwrap();
    assert!(!path.exists() && project.join("uv.lock").exists());
}

#[test]
fn recent_work_should_keep_a_python_environment() {
    let lab = Lab::new();
    write(&lab.repo.join(".gitignore"), ".venv/\n");
    write(&lab.repo.join("uv.lock"), "");
    let path = venv(&lab.repo);
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 86_400);
    for inside in ["pyvenv.cfg", "lib/package.py", "lib", ""] {
        let file = fs::File::open(path.join(inside)).unwrap();
        file.set_modified(old).unwrap();
    }
    write(&lab.repo.join("pyproject.toml"), "");
    assert_eq!(lab.find(Kind::Venv, &path).unwrap().days_idle, Some(0));
}

#[test]
fn python_environment_in_use_should_be_blocked() {
    let lab = Lab::new();
    write(&lab.repo.join(".gitignore"), ".venv/\n");
    let path = venv(&lab.repo);
    let program = start_copy(&path.join("bin/python"), Path::new("/"));
    let blocked = lab.find(Kind::Venv, &path).unwrap().blocked;
    stop(program);
    assert!(blocked.is_some());
}

/// Starts a program under another name and place, which waits until it is stopped.
///
/// It copies `bash` because on some systems `sleep` only works under its own name.
/// macOS stops such copies unless they are signed again.
fn start_copy(to: &Path, dir: &Path) -> Child {
    fs::create_dir_all(to.parent().unwrap()).unwrap();
    // Only the content: signing can fail on the attributes that macOS copies along.
    let _ = fs::remove_file(to);
    fs::write(to, fs::read("/bin/bash").unwrap()).unwrap();
    fs::set_permissions(to, fs::Permissions::from_mode(0o755)).unwrap();
    if cfg!(target_os = "macos") {
        let mut sign = Command::new("codesign");
        let out = sign.args(["-f", "-s", "-"]).arg(to).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    Command::new(to)
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .current_dir(dir)
        .spawn()
        .unwrap()
}

/// Stops it, after checking that it was really running until now.
fn stop(mut program: Child) {
    assert!(program.try_wait().unwrap().is_none(), "it stopped early");
    program.kill().unwrap();
    program.wait().unwrap();
}

#[test]
fn python_environment_holding_a_repository_should_be_kept() {
    let lab = Lab::new();
    write(&lab.repo.join(".gitignore"), ".venv/\n.worktrees/\n");
    write(&lab.repo.join("uv.lock"), "");
    commit(&lab.repo, "python");
    let worktree = lab.worktree("one");
    let loose = lab.root.join("code/loose/api");
    write(&loose.join("uv.lock"), "");
    for project in [&lab.repo, &worktree, &loose] {
        let path = venv(project);
        let before = lab.find(Kind::Venv, &path).unwrap();
        let clone = path.join("src/dep");
        fs::create_dir_all(&clone).unwrap();
        git(&clone, &["init", "-q"]);
        let now = lab.find(Kind::Venv, &path);
        assert!(now.is_none_or(|i| i.blocked.is_some()));
        assert!(remove(&before).is_err());
        assert!(clone.exists());
    }
    let blocked = lab.find(Kind::Worktree, &worktree).unwrap().blocked;
    assert!(blocked.unwrap().contains("another checkout"));
}

#[test]
fn python_environment_of_a_script_running_from_elsewhere_should_be_blocked() {
    let lab = Lab::new();
    write(&lab.repo.join(".gitignore"), ".venv/\n");
    write(&lab.repo.join("uv.lock"), "");
    let path = venv(&lab.repo);
    // Like a background service: only its script is in the project.
    let script = lab.repo.join("app.sh");
    write(&script, "sleep 60 & wait\n");
    let mut program = Command::new("sh")
        .arg(&script)
        .current_dir("/")
        .process_group(0)
        .spawn()
        .unwrap();
    let blocked = lab.find(Kind::Venv, &path).unwrap().blocked;
    let group = format!("-{}", program.id());
    Command::new("kill").args(["--", &group]).status().unwrap();
    program.wait().unwrap();
    assert!(blocked.is_some());
}

#[test]
fn lockfile_of_another_project_should_not_count_for_a_python_environment() {
    let lab = Lab::new();
    write(&lab.repo.join(".gitignore"), ".venv/\n");
    write(&lab.repo.join("uv.lock"), "");
    let path = venv(&lab.repo.join("tools"));
    let item = lab.find(Kind::Venv, &path).unwrap();
    assert_eq!(item.caution.as_deref(), Some("NO LOCKFILE"));
}

#[test]
fn output_inside_an_ignored_folder_should_need_a_check() {
    let (lab, path) = lab_with_output();
    write(&path.join("notes/package.json"), "{}");
    write(&lab.repo.join("notes/package.json"), "{}");
    write(&path.join("notes/dist/mine"), "work");
    let item = lab.find(Kind::Worktree, &path).unwrap();
    assert_eq!(item.caution.as_deref(), Some("CHECK FIRST"));
}

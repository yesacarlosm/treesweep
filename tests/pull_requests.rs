//! Runs the real program with a stand-in for `gh`, to check what each answer
//! from GitHub leads to.

#![allow(clippy::unwrap_used, reason = "a failed step should fail the test")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

struct Lab {
    _dir: TempDir,
    root: PathBuf,
    worktree: PathBuf,
}

impl Lab {
    /// A repository with one worktree that has one commit of its own.
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("code/app");
        let worktree = root.join("code/feature");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "first");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                worktree.to_str().unwrap(),
            ],
        );
        commit(&worktree, "work");
        let lab = Self {
            _dir: dir,
            root,
            worktree,
        };
        lab.set_days(0);
        lab
    }

    fn set_days(&self, days: u64) {
        let text = format!(
            "folders = [{:?}]\nagent_folders = []\n[days]\nworktrees = {days}\n",
            self.root.join("code")
        );
        fs::write(self.root.join("config.toml"), text).unwrap();
    }

    /// Lists with a `gh` that prints `answer`, or that fails when there is none.
    fn list(&self, answer: Option<&str>) -> serde_json::Value {
        fs::write(self.root.join("answer"), answer.unwrap_or_default()).unwrap();
        // It only answers for the right branch, so a wrong question fails the test.
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *'--state all'*'--head feature') ;; *) exit 9;; esac\n{}\n",
            if answer.is_some() {
                format!("cat '{}'", self.root.join("answer").display())
            } else {
                "exit 1".into()
            }
        );
        self.list_with(&script)
    }

    /// Lists with this script as `gh`.
    fn list_with(&self, script: &str) -> serde_json::Value {
        let bin = self.root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let gh = bin.join("gh");
        fs::write(&gh, script).unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let out = Command::new(env!("CARGO_BIN_EXE_treesweep"))
            .args(["list", "--json"])
            .env("PATH", path)
            .env_remove("GH_TOKEN")
            .env("TREESWEEP_CONFIG", self.root.join("config.toml"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let items: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
        items.into_iter().find(|i| i["kind"] == "worktree").unwrap()
    }

    fn head(&self) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.worktree)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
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
        ])
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?} failed");
}

fn commit(dir: &Path, message: &str) {
    git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
}

fn pr(state: &str, head: &str) -> String {
    format!(r#"{{"state":"{state}","headRefOid":"{head}"}}"#)
}

/// Whether it is suggested, and the reason when it is not.
fn verdict(item: &serde_json::Value) -> (bool, Option<&str>) {
    (item["ticked"].as_bool().unwrap(), item["caution"].as_str())
}

#[test]
fn merged_should_be_suggested() {
    let lab = Lab::new();
    let item = lab.list(Some(&format!("[{}]", pr("MERGED", &lab.head()))));
    assert_eq!(verdict(&item), (true, None));
}

#[test]
fn merged_with_newer_commits_on_github_should_be_suggested() {
    let lab = Lab::new();
    commit(&lab.worktree, "added on GitHub");
    let merged = lab.head();
    git(&lab.worktree, &["reset", "-q", "--hard", "HEAD~1"]);
    let item = lab.list(Some(&format!("[{}]", pr("MERGED", &merged))));
    assert_eq!(verdict(&item), (true, None));
}

#[test]
fn merged_with_a_later_local_commit_should_not_be_suggested() {
    let lab = Lab::new();
    let merged = lab.head();
    commit(&lab.worktree, "after the merge");
    let item = lab.list(Some(&format!("[{}]", pr("MERGED", &merged))));
    assert_eq!(verdict(&item), (false, Some("NOT MERGED")));
}

#[test]
fn merged_commit_missing_here_should_not_be_suggested() {
    let lab = Lab::new();
    let item = lab.list(Some(&format!("[{}]", pr("MERGED", &"a".repeat(40)))));
    assert_eq!(verdict(&item), (false, Some("NOT MERGED")));
}

#[test]
fn merged_with_uncommitted_files_should_not_be_suggested() {
    let lab = Lab::new();
    fs::write(lab.worktree.join("new.txt"), "work").unwrap();
    let item = lab.list(Some(&format!("[{}]", pr("MERGED", &lab.head()))));
    assert_eq!(verdict(&item), (false, Some("1 UNCOMMITTED")));
}

#[test]
fn merged_but_recent_should_not_be_suggested() {
    let lab = Lab::new();
    lab.set_days(2);
    let item = lab.list(Some(&format!("[{}]", pr("MERGED", &lab.head()))));
    assert_eq!(verdict(&item), (false, Some("RECENT")));
}

#[test]
fn a_new_open_pull_request_should_win_over_a_merged_one() {
    let lab = Lab::new();
    let head = lab.head();
    let item = lab.list(Some(&format!(
        "[{},{}]",
        pr("OPEN", &head),
        pr("MERGED", &head)
    )));
    assert_eq!(verdict(&item), (false, Some("NOT MERGED")));
}

#[test]
fn closed_or_missing_pull_request_should_not_be_suggested() {
    let lab = Lab::new();
    let closed = format!("[{}]", pr("CLOSED", &lab.head()));
    for answer in [closed.as_str(), "[]"] {
        assert_eq!(
            verdict(&lab.list(Some(answer))),
            (false, Some("NOT MERGED")),
            "{answer}"
        );
    }
}

#[test]
fn branch_without_commits_should_be_suggested_only_when_it_has_no_pull_request() {
    let lab = Lab::new();
    // As if the default branch on GitHub already held the worktree's commit.
    git(
        &lab.worktree,
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    assert_eq!(verdict(&lab.list(Some("[]"))), (true, None));
    for state in ["OPEN", "CLOSED"] {
        let item = lab.list(Some(&format!("[{}]", pr(state, &lab.head()))));
        assert_eq!(verdict(&item), (false, Some("NOT MERGED")), "{state}");
    }
    assert_eq!(verdict(&lab.list(None)), (false, Some("PR UNKNOWN")));
    commit(&lab.worktree, "work");
    assert_eq!(verdict(&lab.list(Some("[]"))), (false, Some("NOT MERGED")));
}

#[test]
fn unusable_answer_should_not_be_suggested() {
    let lab = Lab::new();
    for answer in [None, Some(""), Some("not json")] {
        assert_eq!(
            verdict(&lab.list(answer)),
            (false, Some("PR UNKNOWN")),
            "{answer:?}"
        );
    }
}

#[test]
fn repository_only_another_account_can_see_should_be_asked_with_that_account() {
    let lab = Lab::new();
    let answer = format!("[{}]", pr("MERGED", &lab.head()));
    // The active account is refused, and so is any token but the second account's.
    let script = |login: &str| {
        format!(
            r#"#!/bin/sh
case "$*" in
  'auth status '*) echo '{{"hosts":{{"github.com":[{{"login":"work","active":true}},{{"login":"home","active":false}}]}}}}' ;;
  'auth token '*'--user {login}') echo secret-token ;;
  'pr list '*) [ "$GH_TOKEN" = secret-token ] && echo '{answer}' ;;
  *) exit 9 ;;
esac
"#
        )
    };
    let item = lab.list_with(&script("home"));
    assert_eq!(verdict(&item), (true, None));
    assert!(!item.to_string().contains("secret-token"));
    let item = lab.list_with(&script("someone-else"));
    assert_eq!(verdict(&item), (false, Some("PR UNKNOWN")));
}

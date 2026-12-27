//! Runs the real program with stand-ins for the package tools.

#![allow(clippy::unwrap_used, reason = "a failed step should fail the test")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use tempfile::TempDir;

struct Lab {
    _dir: TempDir,
    root: PathBuf,
}

impl Lab {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::write(root.join("config.toml"), "folders = []\n").unwrap();
        let lab = Self { _dir: dir, root };
        for tool in ["uv", "pnpm", "npm", "bun"] {
            lab.tool(tool, "exit 1");
        }
        lab
    }

    fn tool(&self, name: &str, script: &str) {
        let path = self.root.join("bin").join(name);
        write(&path, &format!("#!/bin/sh\n{script}\n"));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn list(&self) -> Vec<serde_json::Value> {
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let out = Command::new(env!("CARGO_BIN_EXE_treesweep"))
            .args(["list", "--caches", "--json"])
            .env("PATH", path)
            .env("HOME", &self.root)
            .env("TREESWEEP_CONFIG", self.root.join("config.toml"))
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{error}");
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[test]
fn caches_should_be_listed_but_never_suggested() {
    let lab = Lab::new();
    let store = lab.root.join("store");
    write(&store.join("file"), &"x".repeat(50_000));
    lab.tool("pnpm", &format!("echo '{}'", store.display()));
    let items = lab.list();
    assert_eq!(items.len(), 1, "tools that fail are left out: {items:?}");
    assert_eq!(items[0]["name"], "pnpm");
    assert_eq!(items[0]["ticked"], false);
    assert_eq!(items[0]["caution"], "SHARED");
    // What pruning frees is not known before, so no number is promised.
    assert_eq!(items[0]["partial"], true);
    assert_eq!(items[0]["freed_bytes"], 0);
    assert!(items[0]["listed_bytes"].as_u64().unwrap() >= 50_000);
}

#[test]
fn an_answer_that_is_not_a_folder_should_be_ignored() {
    let lab = Lab::new();
    for answer in ["", "undefined", "relative/path", "/does/not/exist"] {
        lab.tool("pnpm", &format!("echo '{answer}'"));
        assert!(lab.list().is_empty(), "{answer:?}");
    }
}

/// Copies `bash`, because on some systems `sleep` only works under its own name.
/// macOS stops such copies unless they are signed again.
fn copy_program(to: &Path) {
    // Only the content: signing can fail on the attributes that macOS copies along.
    let _ = fs::remove_file(to);
    fs::write(to, fs::read("/bin/bash").unwrap()).unwrap();
    fs::set_permissions(to, fs::Permissions::from_mode(0o755)).unwrap();
    if cfg!(target_os = "macos") {
        let mut sign = Command::new("codesign");
        let out = sign.args(["-f", "-s", "-"]).arg(to).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

fn make_old(path: &Path) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3_600);
    fs::File::open(path).unwrap().set_modified(old).unwrap();
}

#[test]
fn npx_package_still_installing_should_protect_npm_too() {
    let lab = Lab::new();
    let npm = lab.root.join("npm");
    write(&npm.join("_cacache/file"), &"x".repeat(9_000));
    let package = npm.join("_npx/aaaa1111");
    write(&package.join("file"), &"x".repeat(9_000));
    lab.tool("npm", &format!("echo '{}'", npm.display()));
    let items = lab.list();
    assert_eq!(items.len(), 1, "{items:?}");
    assert!(items[0]["blocked"].is_string());
    make_old(&package);
    let items = lab.list();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i["blocked"].is_null()), "{items:?}");
}

#[test]
fn npx_packages_in_use_should_be_left_out() {
    let lab = Lab::new();
    let npm = lab.root.join("npm");
    for key in ["aaaa1111", "bbbb2222", "cccc3333"] {
        write(&npm.join("_npx").join(key).join("file"), &"x".repeat(9_000));
    }
    lab.tool("npm", &format!("echo '{}'", npm.display()));
    // One is named on a command line. The other is a program started without its folder.
    let named = npm.join("_npx/bbbb2222/server");
    copy_program(&named);
    let hidden = npm.join("_npx/cccc3333/server");
    copy_program(&hidden);
    for key in ["aaaa1111", "bbbb2222", "cccc3333"] {
        make_old(&npm.join("_npx").join(key));
    }
    let start = |program: &Path, shown: &str| {
        Command::new(program)
            .arg0(shown)
            .args(["-c", "read -r line"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut running = [
        start(&named, named.to_str().unwrap()),
        start(&hidden, "server"),
    ];
    let items = lab.list();
    for program in &mut running {
        assert!(program.try_wait().unwrap().is_none(), "it stopped early");
        program.kill().unwrap();
        program.wait().unwrap();
    }
    let npx = items.iter().find(|i| i["name"] == "npx packages").unwrap();
    let kept = npm.join("_npx/aaaa1111");
    assert_eq!(npx["paths"], serde_json::json!([kept]));
    assert!(npx["notes"].to_string().contains("2 in use, kept"));
}

/// Starts a copied program that shows only `shown` as its command line, and waits.
fn start(program: &Path, shown: &str) -> Child {
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    copy_program(program);
    Command::new(program)
        .arg0(shown)
        .args(["-c", "read -r line"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap()
}

fn stop(mut program: Child) {
    assert!(program.try_wait().unwrap().is_none(), "it stopped early");
    program.kill().unwrap();
    program.wait().unwrap();
}

/// Why the only listed cache is kept, if it is.
fn blocked(lab: &Lab) -> Option<String> {
    let items = lab.list();
    assert_eq!(items.len(), 1, "{items:?}");
    items[0]["blocked"].as_str().map(str::to_owned)
}

#[test]
fn uv_cache_should_be_kept_only_when_that_same_cache_is_in_use() {
    let lab = Lab::new();
    let cache = lab.root.join("uv-cache");
    write(&cache.join("file"), &"x".repeat(9_000));
    lab.tool("uv", &format!("echo '{}'", cache.display()));
    let other = start(&lab.root.join("elsewhere/uv"), "uv");
    // Without a lock file there is no telling which cache it uses.
    assert!(blocked(&lab).is_some());
    write(&cache.join(".lock"), "");
    assert_eq!(blocked(&lab), None);
    let held = fs::File::open(cache.join(".lock")).unwrap();
    assert!(blocked(&lab).is_some());
    drop(held);
    stop(other);
    let tool = start(&cache.join("archive-v0/a/bin/python"), "python");
    assert!(blocked(&lab).is_some());
    stop(tool);
}

#[test]
fn bun_cache_should_be_kept_only_for_programs_that_cleaning_would_break() {
    let lab = Lab::new();
    let cache = lab.root.join("bun-cache");
    write(&cache.join("file"), &"x".repeat(9_000));
    lab.tool("bun", &format!("echo '{}'", cache.display()));
    let server = start(&lab.root.join("elsewhere/bun"), "bun");
    assert_eq!(blocked(&lab), None);
    stop(server);
    for name in ["treesweep-test-tool", "@scope/treesweep-scoped-tool"] {
        let package = cache.join(".bunx-501").join(format!("{name}@1"));
        write(
            &package.join("package.json"),
            &format!(r#"{{"dependencies":{{"{name}":"1"}}}}"#),
        );
        assert!(blocked(&lab).is_some(), "it may still be installing");
        make_old(&package.join("package.json"));
        make_old(&package);
        assert_eq!(blocked(&lab), None);
        // Only the name is left once a program changes its title.
        let short = name.rsplit('/').next().unwrap();
        let tool = start(&lab.root.join("elsewhere/node"), short);
        assert!(blocked(&lab).unwrap().contains(short));
        stop(tool);
    }
}

#[test]
fn npx_package_with_a_hidden_folder_should_be_left_out() {
    let lab = Lab::new();
    let npm = lab.root.join("npm");
    let package = npm.join("_npx/aaaa1111");
    let text = r#"{"dependencies":{"treesweep-npx-tool":"^1"}}"#;
    write(&package.join("package.json"), text);
    write(&package.join("file"), &"x".repeat(9_000));
    make_old(&package.join("package.json"));
    make_old(&package);
    lab.tool("npm", &format!("echo '{}'", npm.display()));
    assert_eq!(blocked(&lab), None);
    let tool = start(&lab.root.join("elsewhere/node"), "treesweep-npx-tool");
    assert!(lab.list().is_empty());
    stop(tool);
}

#[test]
fn pnpm_store_should_be_kept_when_a_running_program_would_be_deleted() {
    use std::os::unix::fs::symlink;
    let lab = Lab::new();
    let store = lab.root.join("store/v11");
    lab.tool("pnpm", &format!("echo '{}'", store.display()));
    let links = store.join("links");
    let old = links.join("@/node/1.2.3/aa/node_modules");
    let running = start(&old.join("node/bin/node"), "node");
    // pnpm deletes nothing here until it knows a project.
    assert_eq!(blocked(&lab), None);

    let project = lab.root.join("project");
    let modules = project.join("packages/one/node_modules");
    fs::create_dir_all(&modules).unwrap();
    fs::create_dir_all(store.join("projects")).unwrap();
    symlink(&project, store.join("projects/one")).unwrap();
    let reason = blocked(&lab).unwrap();
    assert!(reason.contains("node 1.2.3 is running"), "{reason}");
    assert!(reason.contains(&running.id().to_string()), "{reason}");

    // Needed through another package, with the relative links that pnpm makes.
    let tool = links.join("@scope/tool/2.0.0/bb/node_modules");
    fs::create_dir_all(tool.join("@scope/tool")).unwrap();
    symlink(
        "../../../../../@/node/1.2.3/aa/node_modules/node",
        tool.join("node"),
    )
    .unwrap();
    assert!(blocked(&lab).is_some());
    symlink(tool.join("@scope/tool"), modules.join("tool")).unwrap();
    assert_eq!(blocked(&lab), None);
    stop(running);
}

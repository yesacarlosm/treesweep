//! Which running programs are using a folder.

use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

pub struct Procs {
    /// Program name and working directory.
    cwds: Vec<(String, PathBuf)>,
    commands: Vec<String>,
}

impl Procs {
    pub fn snapshot() -> Result<Self> {
        let out = Command::new("lsof")
            .args(["-a", "-d", "cwd", "-Fcn"])
            .output()
            .context("cannot run lsof, which shows the folders in use")?;
        let mut cwds = Vec::new();
        let mut name = String::new();
        for line in out.stdout.split(|b| *b == b'\n') {
            match line.split_first() {
                Some((b'c', rest)) => name = String::from_utf8_lossy(rest).into_owned(),
                Some((b'n', rest)) => cwds.push((name.clone(), unescape(rest))),
                _ => {}
            }
        }
        // This program always has a working directory, so nothing means failure.
        if cwds.is_empty() {
            bail!("lsof listed no programs, so folders in use cannot be protected");
        }
        let out = Command::new("ps")
            .args(["-axww", "-o", "command="])
            .output()
            .context("cannot run ps")?;
        if !out.status.success() {
            bail!("ps failed, so running builds cannot be protected");
        }
        let commands = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        Ok(Self { cwds, commands })
    }

    /// Name of a program working inside `dir`.
    pub fn inside(&self, dir: &Path) -> Option<&str> {
        self.cwds
            .iter()
            .find(|(_, cwd)| cwd.starts_with(dir))
            .map(|(name, _)| name.as_str())
    }

    /// Name of a program with one of these names working inside `dir`.
    pub fn named_inside(&self, names: &[&str], dir: &Path) -> Option<&str> {
        self.cwds
            .iter()
            .find(|(name, cwd)| names.iter().any(|n| name.starts_with(n)) && cwd.starts_with(dir))
            .map(|(name, _)| name.as_str())
    }

    /// Whether one of these programs is running, on its own or through `node`.
    pub fn running(&self, programs: &[&str]) -> bool {
        self.commands
            .iter()
            .any(|c| arguments(c, programs).is_some())
    }

    /// Whether one of these package tools is installing something.
    pub fn installing(&self, programs: &[&str]) -> bool {
        const WORDS: [&str; 7] = ["install", "i", "ci", "add", "update", "up", "dlx"];
        self.commands.iter().any(|c| {
            arguments(c, programs).is_some_and(|mut rest| rest.any(|a| WORDS.contains(&a)))
        })
    }

    /// Whether a running command line names this package.
    ///
    /// Some programs replace their command line with just their name, which hides their folder.
    pub fn names_package(&self, package: &str) -> bool {
        let short = package.rsplit('/').next().unwrap_or(package);
        let same = |word: &str| {
            let versioned = word
                .strip_prefix(package)
                .is_some_and(|r| r.starts_with('@'));
            word == package || versioned || word.rsplit('/').next() == Some(short)
        };
        self.commands.iter().any(|c| c.split_whitespace().any(same))
    }

    /// The text after `folder` in every running command line that mentions it.
    pub fn after(&self, folder: &Path) -> Vec<&str> {
        let needle = format!("{}/", folder.display());
        self.commands
            .iter()
            .flat_map(|c| c.split(needle.as_str()).skip(1))
            .collect()
    }

    /// Whether a running command line mentions something inside `dir`.
    pub fn mentions(&self, dir: &Path) -> bool {
        let needle = format!("{}/", dir.display());
        self.commands.iter().any(|c| c.contains(&needle))
    }
}

/// The program files and libraries in use, with the number of the process using each.
pub fn running_files() -> Result<Vec<(u32, PathBuf)>> {
    let out = Command::new("lsof")
        .args(["-nP", "-a", "-d", "txt", "-Fpn"])
        .output()
        .context("cannot run lsof, which shows the programs in use")?;
    let mut files = Vec::new();
    let mut process = 0;
    for line in out.stdout.split(|b| *b == b'\n') {
        match line.split_first() {
            Some((b'p', rest)) => {
                process = String::from_utf8_lossy(rest).parse().unwrap_or_default();
            }
            Some((b'n', rest)) => files.push((process, unescape(rest))),
            _ => {}
        }
    }
    if files.is_empty() {
        bail!("lsof listed no programs, so packages in use cannot be protected");
    }
    Ok(files)
}

/// Whether a program has this file open.
pub fn is_open(file: &Path) -> Result<bool> {
    let out = Command::new("lsof")
        .args(["-nP", "-t", "--"])
        .arg(file)
        .output()
        .context("cannot run lsof, which shows the files in use")?;
    Ok(!out.stdout.trim_ascii().is_empty())
}

/// What follows the program's name, when a command line runs one of these programs.
fn arguments<'a>(
    command: &'a str,
    programs: &[&str],
) -> Option<impl Iterator<Item = &'a str> + use<'a>> {
    let mut words = command.split_whitespace();
    let named = |word: &str| programs.contains(&word.rsplit('/').next().unwrap_or(word));
    let first = words.next()?;
    if named(first) || (first.ends_with("node") && named(words.next()?)) {
        return Some(words);
    }
    None
}

/// lsof prints unusual bytes as `\xNN`.
fn unescape(raw: &[u8]) -> PathBuf {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = (raw[i..].starts_with(b"\\x"))
            .then(|| raw.get(i + 2..i + 4))
            .flatten()
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        if let Some(byte) = hex {
            out.push(byte);
            i += 4;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    PathBuf::from(std::ffi::OsString::from_vec(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_tools_should_be_recognized_by_program_and_not_by_mention() {
        let procs = |command: &str| Procs {
            cwds: Vec::new(),
            commands: vec![command.to_owned()],
        };
        let npm = ["npm", "npm-cli.js"];
        assert!(procs("npm install left-pad").installing(&npm));
        assert!(procs("/opt/bin/node /opt/bin/npm ci").installing(&npm));
        assert!(!procs("npm exec some-server").installing(&npm));
        assert!(!procs("vim npm install").installing(&npm));
        assert!(procs("/home/me/.local/bin/uv run x").running(&["uv"]));
        assert!(!procs("grep uv").running(&["uv"]));
    }

    #[test]
    fn package_should_be_recognized_when_its_folder_is_hidden() {
        let procs = |command: &str| Procs {
            cwds: Vec::new(),
            commands: vec![command.to_owned()],
        };
        assert!(procs("http-server").names_package("http-server"));
        assert!(procs("npm exec http-server@14 -p 1").names_package("http-server"));
        assert!(procs("npm exec @a/server@2").names_package("@a/server"));
        assert!(procs("node /x/.bin/server").names_package("@a/server"));
        assert!(!procs("http-server-extra").names_package("http-server"));
    }

    #[test]
    fn unescape_should_decode_accented_folder_names() {
        assert_eq!(unescape(b"/a/caf\\xc3\\xa9"), PathBuf::from("/a/café"));
    }
}

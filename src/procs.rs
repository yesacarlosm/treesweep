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

    /// Whether a running command line mentions something inside `dir`.
    pub fn mentions(&self, dir: &Path) -> bool {
        let needle = format!("{}/", dir.display());
        self.commands.iter().any(|c| c.contains(&needle))
    }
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
    fn unescape_should_decode_accented_folder_names() {
        assert_eq!(unescape(b"/a/caf\\xc3\\xa9"), PathBuf::from("/a/café"));
    }
}

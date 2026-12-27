//! Says when a newer version is out. It never installs anything.

use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::config;

const LATEST: &str = "https://github.com/yesacarlosm/treesweep/releases/latest";
const DAY: Duration = Duration::from_secs(86_400);

type Version = (u64, u64, u64);

/// Asks in the background, so the list never waits for it.
pub fn check() -> JoinHandle<Option<String>> {
    std::thread::spawn(|| {
        let saved = config::path().ok()?.with_file_name("latest-version");
        notice(latest(&saved)?, parse(env!("CARGO_PKG_VERSION"))?)
    })
}

fn notice(latest: Version, current: Version) -> Option<String> {
    // Only numbers are shown, so nothing from the network reaches the terminal as it is.
    let text = |(a, b, c)| format!("{a}.{b}.{c}");
    (latest > current).then(|| {
        format!(
            "treesweep {} is out (you have {}): {LATEST}",
            text(latest),
            text(current)
        )
    })
}

/// The newest version, asking GitHub at most once a day.
fn latest(saved: &Path) -> Option<Version> {
    let fresh = saved
        .metadata()
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < DAY));
    if !fresh {
        let found = ask().unwrap_or_default();
        // Saved even when there is no answer, so being offline costs one try a day.
        let _ = std::fs::write(saved, found);
    }
    parse(std::fs::read_to_string(saved).ok()?.trim())
}

/// The page of the latest release redirects to an address that ends in its version.
fn ask() -> Option<String> {
    let out = Command::new("curl")
        .args(["-sS", "--proto", "=https", "--max-time", "3"])
        .args(["-o", "/dev/null", "-w", "%{redirect_url}", LATEST])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let address = String::from_utf8(out.stdout).ok()?;
    let version = address.rsplit_once("/tag/v")?.1.to_owned();
    parse(&version).map(|_| version)
}

fn parse(text: &str) -> Option<Version> {
    let mut parts = text.split('.').map(str::parse);
    let version = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    parts.next().is_none().then_some(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_newer_version_should_be_announced() {
        assert!(notice((1, 10, 0), (1, 9, 9)).is_some_and(|n| n.contains("1.10.0 is out")));
        assert!(notice((1, 2, 0), (1, 2, 0)).is_none());
        assert!(notice((1, 1, 9), (1, 2, 0)).is_none());
    }

    #[test]
    fn anything_but_three_numbers_should_be_ignored() {
        assert_eq!(parse("1.2.3"), Some((1, 2, 3)));
        for text in ["", "1.2", "1.2.3.4", "1.2.3-beta", "1.2.\u{1b}[2K"] {
            assert_eq!(parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_saved_answer_should_be_used_for_a_day() -> std::io::Result<()> {
        let dir = tempfile::TempDir::new()?;
        let saved = dir.path().join("latest-version");
        std::fs::write(&saved, "9.8.7")?;
        assert_eq!(latest(&saved), Some((9, 8, 7)));
        Ok(())
    }
}

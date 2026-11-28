//! Asks GitHub for the latest lmdeck release and compares it with this build.
//!
//! The answer is cached under the cache dir for a few hours: a star, a slow
//! network is not worth re-querying every time the deck opens. Errors are
//! silenced — being offline must never break the UI.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::paths::Paths;
use crate::util::now_secs;

/// Latest-release answer is reused for this long.
pub const TTL: Duration = Duration::from_secs(6 * 3600);
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct CacheFile {
    #[serde(default)]
    latest: Option<String>,
    #[serde(default)]
    checked_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Release {
    tag_name: String,
}

fn cache_file(paths: &Paths) -> PathBuf {
    paths.cache_dir.join("self-update.json")
}

fn load_cache(paths: &Paths) -> CacheFile {
    fs::read_to_string(cache_file(paths)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn store_cache(paths: &Paths, latest: &str) {
    let cache = CacheFile { latest: Some(latest.to_string()), checked_at: now_secs() };
    let _ = fs::write(cache_file(paths), serde_json::to_string_pretty(&cache).unwrap_or_default());
}

fn repo_path() -> Result<String> {
    let repo = env!("CARGO_PKG_REPOSITORY");
    let path = repo.strip_prefix("https://github.com/").unwrap_or(repo);
    if !path.contains('/') {
        anyhow::bail!("unknown repository {repo}");
    }
    Ok(path.trim_end_matches('/').trim_end_matches(".git").to_string())
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(3))
        .timeout(FETCH_TIMEOUT)
        .user_agent(concat!("lmdeck/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// The release API, authenticated when `GH_TOKEN`/`GITHUB_TOKEN` is set: the
/// anonymous quota is 60 requests an hour per IP.
fn fetch_api() -> Result<String> {
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo_path()?);
    let mut req = agent().get(&url);
    let token = std::env::var("GH_TOKEN").ok().or_else(|| std::env::var("GITHUB_TOKEN").ok());
    if let Some(token) = token.filter(|t| !t.trim().is_empty()) {
        req = req.set("Authorization", &format!("Bearer {token}"));
    }
    let resp = req.call().map_err(|e| anyhow!("{e}"))?;
    let r: Release = resp.into_json()?;
    Ok(r.tag_name.trim_start_matches('v').to_string())
}

/// The release page's redirect (`/releases/latest` → `/releases/tag/vX.Y.Z`),
/// which is not subject to the API's anonymous rate limit.
fn fetch_redirect() -> Result<String> {
    let url = format!("https://github.com/{}/releases/latest", repo_path()?);
    let resp = agent().get(&url).call().map_err(|e| anyhow!("{e}"))?;
    let final_url = resp.get_url().to_string();
    let tag = final_url.rsplit('/').next().unwrap_or_default();
    if !tag.starts_with('v') {
        anyhow::bail!("unexpected release page {final_url}");
    }
    Ok(tag.trim_start_matches('v').to_string())
}

fn fetch_latest() -> Result<String> {
    fetch_api().or_else(|api| fetch_redirect().map_err(|page| anyhow!("GitHub API: {api:#}; release page: {page:#}")))
}

/// `major.minor.patch`, ignoring pre-release/build suffixes; `None` on garbage.
fn base(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.trim().trim_start_matches('v').split('-').next().unwrap_or("");
    let mut parts = v.split('.');
    let mut p = |_i: usize| -> Option<u64> { parts.next().and_then(|s| s.parse().ok()) };
    Some((p(0)?, p(1).unwrap_or(0), p(2).unwrap_or(0)))
}

/// Whether the release version `latest` is newer than this build's `current`.
pub fn newer_than(latest: &str, current: &str) -> bool {
    match (base(latest), base(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// The latest release, when it is newer than `current`. Reads the cache when
/// it is fresh (`fetch` only refreshes a stale one); failures come back as
/// `None`. Never blocks more than the fetch timeout.
pub fn latest_if_newer(paths: &Paths, current: &str, fetch: bool) -> Option<String> {
    let cache = load_cache(paths);
    let cache_fresh = cache.checked_at > 0 && now_secs().saturating_sub(cache.checked_at) < TTL.as_secs();
    let latest = if cache_fresh {
        cache.latest?
    } else {
        if !fetch {
            return None;
        }
        let l = fetch_latest().ok()?;
        store_cache(paths, &l);
        l
    };
    if newer_than(&latest, current) {
        Some(latest)
    } else {
        None
    }
}

/// The latest release tag, fetched now (`lmdeck update` must not answer from
/// the six-hour cache). The cache is refreshed for the UI's checks.
pub fn latest(paths: &Paths) -> Result<String> {
    let l = fetch_latest()?;
    store_cache(paths, &l);
    Ok(l)
}

/// How this binary was installed; decides what `lmdeck update` runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// The Homebrew tap's formula (or a hand-written one).
    Brew,
    /// `cargo install`.
    Cargo,
    /// The release tarball through `install.sh` (or a manual copy).
    Installer,
}

impl Channel {
    pub fn label(self) -> &'static str {
        match self {
            Channel::Brew => "Homebrew",
            Channel::Cargo => "cargo",
            Channel::Installer => "release installer",
        }
    }
}

/// Which channel `exe` came from, from where it lives: a Homebrew Cellar, a
/// cargo bin directory, or anywhere else (the installer's `--dir`).
pub fn channel(exe: &Path) -> Channel {
    let text = exe.to_string_lossy();
    if text.contains("/Cellar/lmdeck/") || text.starts_with("/opt/homebrew/") || text.starts_with("/home/linuxbrew/") {
        return Channel::Brew;
    }
    let cargo_bin = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::home_dir().join(".cargo"))
        .join("bin");
    if text.contains("/.cargo/bin/") || exe.parent() == Some(cargo_bin.as_path()) {
        return Channel::Cargo;
    }
    Channel::Installer
}

fn repo() -> String {
    env!("CARGO_PKG_REPOSITORY").trim_end_matches('/').trim_end_matches(".git").to_string()
}

/// Whether `program` is on `PATH`.
fn have(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

fn run(argv: &[&str]) -> Result<()> {
    let status =
        Command::new(argv[0]).args(&argv[1..]).status().with_context(|| format!("running {}", argv.join(" ")))?;
    if !status.success() {
        bail!("{} failed ({status})", argv.join(" "));
    }
    Ok(())
}

/// Single-quotes `s` for `sh -c`.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn writable(dir: &Path) -> bool {
    let probe = dir.join(".lmdeck-write-test");
    let ok = fs::write(&probe, b"").is_ok();
    let _ = fs::remove_file(&probe);
    ok
}

/// The directory the release installer should write to: where `exe` lives
/// when writable, else `~/.local/bin`.
fn installer_dir(exe: &Path) -> Result<PathBuf> {
    let mut candidates: Vec<PathBuf> = exe.parent().map(Path::to_path_buf).into_iter().collect();
    candidates.push(crate::paths::home_dir().join(".local/bin"));
    candidates
        .into_iter()
        .find(|d| d.is_dir() && writable(d))
        .ok_or_else(|| anyhow!("no writable install directory (next to {} or ~/.local/bin)", exe.display()))
}

fn install_script(latest: &str, dir: &Path) -> Result<()> {
    let url = format!("{}/releases/latest/download/install.sh", repo());
    let script = format!(
        "curl --proto '=https' --tlsv1.2 -fsSL {} | sh -s -- --version {} --dir {}",
        shell_quote(&url),
        shell_quote(latest),
        shell_quote(&dir.display().to_string())
    );
    run(&["sh", "-c", &script])
}

/// Replaces this build with release `latest` through the channel it came from.
/// The channel's own tools run with this process's stdio, so their progress
/// (a cargo build, brew's output, the installer's checksums) is visible.
pub fn install(channel: Channel, latest: &str, exe: &Path) -> Result<()> {
    match channel {
        Channel::Brew => {
            if !have("brew") {
                bail!("this lmdeck came from Homebrew, but `brew` is not on PATH");
            }
            run(&["brew", "upgrade", "lmdeck"])
        }
        Channel::Cargo if have("cargo") => {
            run(&["cargo", "install", "--locked", "--force", "lmdeck", "--version", latest])
        }
        Channel::Cargo | Channel::Installer => install_script(latest, &installer_dir(exe)?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_cache_is_served_without_fetching() {
        // A fresh cache answers with no network: pretend the release exists.
        let d = tempfile::tempdir().unwrap();
        let paths =
            Paths { config_dir: d.path().join("c"), cache_dir: d.path().join("k"), state_dir: d.path().join("s") };
        fs::create_dir_all(&paths.cache_dir).unwrap();
        fs::write(cache_file(&paths), format!(r#"{{"latest":"99.0.0","checked_at":{}}}"#, now_secs())).unwrap();
        assert_eq!(latest_if_newer(&paths, "0.1.5", true), Some("99.0.0".to_string()));
        // A stale cache is not served without fetching.
        fs::write(cache_file(&paths), r#"{"latest":"99.0.0","checked_at":0}"#).unwrap();
        assert_eq!(latest_if_newer(&paths, "0.1.5", false), None);
    }

    #[test]
    fn the_channel_comes_from_the_binary_path() {
        assert_eq!(channel(Path::new("/opt/homebrew/Cellar/lmdeck/0.3.0/bin/lmdeck")), Channel::Brew);
        assert_eq!(channel(Path::new("/home/u/.cargo/bin/lmdeck")), Channel::Cargo);
        assert_eq!(channel(Path::new("/tmp/lmdeck/bin/lmdeck")), Channel::Installer);
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn base_version_ignores_suffixes() {
        assert_eq!(base("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(base("1.2.3-rc.1"), Some((1, 2, 3)));
        assert_eq!(base("1.2"), Some((1, 2, 0)));
        assert_eq!(base("bogus"), None);
    }

    #[test]
    fn newer_than_compares_numerically() {
        assert!(newer_than("0.2.0", "0.1.5"));
        assert!(newer_than("0.1.6", "0.1.5"));
        assert!(!newer_than("0.1.5", "0.1.5"));
        assert!(!newer_than("0.1.4", "0.1.5"));
        assert!(!newer_than("garbage", "0.1.5"));
        assert!(!newer_than("0.1.6", "garbage"));
    }
}

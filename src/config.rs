//! `~/.config/lmdeck/config.toml`.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

use crate::paths::{expand, Paths};

/// User configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Config {
    /// File format version (`schema = 1`; see [`crate::schema`]).
    #[serde(default = "crate::schema::current")]
    pub schema: u32,
    /// Set when config.toml was skipped (a newer schema): defaults are in use.
    #[serde(skip)]
    pub skipped: Option<String>,
    /// Where model weights live. Recipe `model.path` values are relative to it.
    #[serde(default = "default_models_dir")]
    pub models_dir: String,
    /// Interface servers bind to.
    #[serde(default = "default_host")]
    pub host: String,
    /// Colour theme for the TUI and the web dashboard (`lmdeck theme list`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Optional per-engine binary / directory overrides.
    #[serde(default)]
    pub engines: EngineOverrides,
    /// Recipe repositories.
    #[serde(default)]
    pub sources: Vec<SourceEntry>,
    /// Checking wrapped recipes' `[source]` repos for new commits.
    #[serde(default, skip_serializing_if = "UpdateChecks::is_default")]
    pub updates: UpdateChecks,
    /// `[node]`: this machine's name and fast-link address as peers see them.
    #[serde(default, skip_serializing_if = "NodeConfig::is_default")]
    pub node: NodeConfig,
    /// `[serve]`: what other machines may ask this one's `lmdeck serve` to do.
    #[serde(default, skip_serializing_if = "ServeConfig::is_default")]
    pub serve: ServeConfig,
    /// `[weights]`: sharing this machine's weights with peers over NFS.
    #[serde(default, skip_serializing_if = "WeightsConfig::is_default")]
    pub weights: WeightsConfig,
    /// `[index]`: the recipe index that `lmdeck browse` and `lmdeck add <name>` read.
    #[serde(default, skip_serializing_if = "IndexConfig::is_default")]
    pub index: IndexConfig,
    /// `[harness]`: which agent harnesses (opencode, omp, grok, pi, hermes)
    /// lmdeck points at served models.
    #[serde(default, skip_serializing_if = "HarnessConfig::is_default")]
    pub harness: HarnessConfig,
    /// `[safeagents]`: put a safeagents tool-call guard in front of every
    /// served model and point the harnesses at it.
    #[serde(default, skip_serializing_if = "SafeagentsConfig::is_default")]
    pub safeagents: SafeagentsConfig,
    /// `[setup]`: first-run wizard bookkeeping.
    #[serde(default, skip_serializing_if = "SetupConfig::is_default")]
    pub setup: SetupConfig,
    /// `[stats]`: local usage statistics (opt-in).
    #[serde(default, skip_serializing_if = "StatsConfig::is_default")]
    pub stats: StatsConfig,
}

/// `[stats]` in config.toml.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StatsConfig {
    /// Record tokens per model, hour and day while a front-end samples
    /// telemetry. Off unless the wizard (or the user) turns it on.
    #[serde(default)]
    pub record: bool,
}

impl StatsConfig {
    pub fn is_default(&self) -> bool {
        !self.record
    }
}

/// `[setup]` in config.toml.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SetupConfig {
    /// Set once the first-run setup wizard has run, so it doesn't ask again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
}

impl SetupConfig {
    pub fn is_default(&self) -> bool {
        !self.done
    }
}

/// `[index]` in config.toml.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IndexConfig {
    /// Where index.toml lives (default: the lmdeck repo's `main`). A GitHub
    /// file URL, `github:owner/repo/path@ref`, any https URL, or a local path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// How long the cached copy is used before it is fetched again.
    #[serde(default = "default_ttl_hours")]
    pub ttl_hours: f64,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// For a non-GitHub url: an environment variable holding a Bearer token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
}

impl Default for IndexConfig {
    fn default() -> Self {
        IndexConfig { url: None, ttl_hours: default_ttl_hours(), timeout_secs: default_timeout_secs(), token_env: None }
    }
}

impl IndexConfig {
    pub fn is_default(&self) -> bool {
        *self == IndexConfig::default()
    }
}

/// `[node]` in config.toml (all optional; detection fills the rest).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NodeConfig {
    /// This machine's name in topologies and `weights on:` badges (default: the hostname).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl NodeConfig {
    pub fn is_default(&self) -> bool {
        *self == NodeConfig::default()
    }
}
/// `[serve]` in config.toml.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ServeConfig {
    /// Accept whole recipes from a controller (`POST /api/run`). A recipe is a
    /// command line, so this is off by default; starting recipes this machine
    /// already has by name never needs it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accept_recipes: bool,
    /// Name of an environment variable holding the API token (so a fixed
    /// token survives restarts without living in this file). `--token` /
    /// `LMDECK_TOKEN` win over it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    /// The first port lmdeck counts serving models from (default 8000).
    /// Recipes without an explicit `[engine] port` get consecutive ports
    /// starting here — your deck first, then sources. Built-ins keep their
    /// own ports.
    #[serde(default = "default_port_start", skip_serializing_if = "is_default_port_start")]
    pub port_start: u16,
}

impl Default for ServeConfig {
    fn default() -> Self {
        ServeConfig { accept_recipes: false, token_env: None, port_start: default_port_start() }
    }
}

fn default_port_start() -> u16 {
    8000
}

fn is_default_port_start(v: &u16) -> bool {
    *v == 8000
}

impl ServeConfig {
    pub fn is_default(&self) -> bool {
        *self == ServeConfig::default()
    }
}

/// `[weights]` in config.toml.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WeightsConfig {
    /// Let lmdeck add the read-only `/etc/exports` line and run `exportfs -ra`
    /// itself (with `sudo -n`, so a password prompt fails instead of hanging).
    /// Off by default: lmdeck prints the two commands for you to run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_export: bool,
    /// The directory exported to peers (default: the Hugging Face home, the
    /// parent of `hub/`, which is what containers mount at /root/.cache/huggingface).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nfs_path: Option<String>,
}

impl WeightsConfig {
    pub fn is_default(&self) -> bool {
        *self == WeightsConfig::default()
    }
}

/// `[updates]`: how lmdeck looks for new commits upstream of wrapped recipes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UpdateChecks {
    /// `false` turns the checks off (also `LMDECK_NO_UPDATE_CHECK=1`).
    #[serde(default = "yes")]
    pub check: bool,
    /// How long a result is reused before the remote is asked again.
    #[serde(default = "default_ttl_hours")]
    pub ttl_hours: f64,
    /// Per-repo limit for one `git ls-remote`.
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn yes() -> bool {
    true
}

fn default_ttl_hours() -> f64 {
    6.0
}

fn default_timeout_secs() -> u64 {
    5
}

impl Default for UpdateChecks {
    fn default() -> Self {
        UpdateChecks { check: true, ttl_hours: default_ttl_hours(), timeout_secs: default_timeout_secs() }
    }
}

impl UpdateChecks {
    pub fn is_default(&self) -> bool {
        *self == UpdateChecks::default()
    }
}

/// `[harness]` in config.toml: which harnesses get provider entries for
/// served models. See [`crate::harness`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct HarnessConfig {
    /// Harness ids (see `crate::harness::KNOWN`). Empty with `asked` means
    /// the user chose none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sync: Vec<String>,
    /// Set once the first-run prompt has run, so it doesn't ask again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub asked: bool,
    /// Hosts whose running models are included in the sync (from
    /// hosts.toml). `None` means every configured host; an empty list means
    /// local models only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosts: Option<Vec<String>>,
    /// Also mirror opencode.json to `~/.local/share/opencode-export/` — the
    /// copy the Mac's 30 s pull job fetches. Off by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub opencode_export: bool,
    /// This machine is the hub: after every start or stop it pushes every
    /// host's running models to every host in hosts.toml, and its serve
    /// polls for changes made elsewhere (see `crate::hub`). Off by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hub: bool,
}

impl HarnessConfig {
    pub fn is_default(&self) -> bool {
        *self == HarnessConfig::default()
    }
}

/// `[safeagents]` in config.toml: lmdeck starts one
/// [safeagents](https://github.com/huggingface/safeagents) proxy per served
/// model and writes the proxies' loopback URLs into the harness configs. See
/// [`crate::safeagents`]. Off by default.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SafeagentsConfig {
    /// Point the harnesses at a per-lane safeagents proxy instead of the model
    /// server, and keep those proxies running alongside the servers.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enabled: bool,
    /// Report flagged tool calls without changing responses (`--log-only`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub log_only: bool,
    /// Findings at or above this severity are blocked (`--block-severity`):
    /// low, medium, high or critical.
    #[serde(default = "default_block_severity")]
    pub block_severity: String,
    /// Hosts tool calls may reach even when the conversation never mentions
    /// them (`--allow-host`, one per entry).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_hosts: Vec<String>,
    /// The proxies listen on loopback ports from here (default 10000). Every
    /// served model gets its own port, derived from its upstream.
    #[serde(default = "default_proxy_port_base")]
    pub port_base: u16,
    /// Optional decision model for milder findings (`--judge-url`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_url: Option<String>,
    /// Model name sent to the judge (`--judge-model`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_model: Option<String>,
}

fn default_block_severity() -> String {
    "high".into()
}

fn default_proxy_port_base() -> u16 {
    crate::safeagents::DEFAULT_PORT_BASE
}

impl Default for SafeagentsConfig {
    fn default() -> Self {
        SafeagentsConfig {
            enabled: false,
            log_only: false,
            block_severity: default_block_severity(),
            allow_hosts: Vec::new(),
            port_base: default_proxy_port_base(),
            judge_url: None,
            judge_model: None,
        }
    }
}

impl SafeagentsConfig {
    pub fn is_default(&self) -> bool {
        *self == SafeagentsConfig::default()
    }

    /// The proxy options for `safeagents start`, shared by the status view and
    /// the spawn path. Rejects a severity safeagents doesn't know.
    pub fn options(&self) -> Result<Vec<String>> {
        const SEVERITIES: [&str; 4] = ["low", "medium", "high", "critical"];
        let severity = self.block_severity.trim().to_lowercase();
        if !SEVERITIES.contains(&severity.as_str()) {
            anyhow::bail!("block_severity is low, medium, high or critical (got '{}')", self.block_severity);
        }
        let mut opts = vec![];
        if self.log_only {
            opts.push("--log-only".to_string());
        }
        opts.push("--block-severity".to_string());
        opts.push(severity);
        for host in &self.allow_hosts {
            opts.push("--allow-host".to_string());
            opts.push(host.clone());
        }
        if let Some(url) = &self.judge_url {
            opts.push("--judge-url".to_string());
            opts.push(url.clone());
            if let Some(model) = &self.judge_model {
                opts.push("--judge-model".to_string());
                opts.push(model.clone());
            }
        }
        Ok(opts)
    }
}

/// Explicit locations for engines that are not on `$PATH`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EngineOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llama_server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vllm: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub python: Option<String>,
    /// A TabbyAPI checkout (the directory holding `main.py`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tabbyapi_dir: Option<String>,
    /// The `lmdeploy` CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lmdeploy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lms: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mlx_server: Option<String>,
    /// TensorFold binary (`tensorfold`, or the release archive's `tensorfold-native`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tensorfold: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker: Option<String>,
    /// LM Studio's server port (default 1234).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lmstudio_port: Option<u16>,
}

/// A named recipe repository, e.g. `{ name = "mine", spec = "github:me/recipes" }`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceEntry {
    pub name: String,
    pub spec: String,
}

pub(crate) fn default_models_dir() -> String {
    "~/models".into()
}

fn default_host() -> String {
    "0.0.0.0".into()
}

impl Default for Config {
    fn default() -> Self {
        Config {
            schema: crate::schema::CURRENT,
            skipped: None,
            models_dir: default_models_dir(),
            host: default_host(),
            theme: None,
            engines: EngineOverrides::default(),
            // No default source: the lmswitch community repo (jvr0x/ai-models)
            // is YAML, which lmdeck no longer reads.
            sources: vec![],
            updates: UpdateChecks::default(),
            node: NodeConfig::default(),
            setup: SetupConfig::default(),
            serve: ServeConfig::default(),
            weights: WeightsConfig::default(),
            index: IndexConfig::default(),
            harness: HarnessConfig::default(),
            safeagents: SafeagentsConfig::default(),
            stats: StatsConfig::default(),
        }
    }
}

impl Config {
    /// Loads the config, or the defaults when no file exists yet.
    pub fn load(paths: &Paths) -> Result<Self> {
        let file = paths.config_file();
        if !file.exists() {
            return Ok(Config::default());
        }
        let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        match Self::parse(&text) {
            Err(e) if crate::schema::is_unsupported(&e) => {
                // A config from a newer lmdeck: don't guess at it, run on defaults.
                Ok(Config { skipped: Some(format!("{}: {e:#}", file.display())), ..Config::default() })
            }
            r => r.with_context(|| format!("parsing {}", file.display())),
        }
    }

    /// Parses config TOML (a newer `schema` is an [`crate::schema::Unsupported`] error).
    pub fn parse(text: &str) -> Result<Self> {
        let v: toml::Value = toml::from_str(text)?;
        let v = crate::schema::check("config", v)?;
        Ok(v.try_into()?)
    }

    /// Writes the config (creating the config dir).
    pub fn save(&self, paths: &Paths) -> Result<PathBuf> {
        fs::create_dir_all(&paths.config_dir)?;
        let file = paths.config_file();
        let body =
            format!("# lmdeck configuration — https://github.com/javierbits/lmdeck\n{}", toml::to_string_pretty(self)?);
        fs::write(&file, body).with_context(|| format!("writing {}", file.display()))?;
        Ok(file)
    }

    /// The expanded models directory. `LMDECK_MODELS_DIR` overrides the file.
    pub fn models_dir(&self) -> PathBuf {
        match std::env::var("LMDECK_MODELS_DIR") {
            Ok(v) if !v.trim().is_empty() => expand(&v),
            _ => expand(&self.models_dir),
        }
    }

    /// Saves `theme = "<slug>"` (or removes it, for `None`) without touching
    /// the rest of the file: comments and other settings stay as they are.
    pub fn save_theme(paths: &Paths, theme: Option<&str>) -> Result<PathBuf> {
        let file = paths.config_file();
        if !file.exists() {
            let cfg = Config { theme: theme.map(str::to_string), ..Config::default() };
            return cfg.save(paths);
        }
        let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        let out = set_top_level(&text, "theme", theme.map(|t| toml::Value::String(t.into()).to_string()).as_deref());
        Self::parse(&out).context("updated config would not parse")?;
        let tmp = file.with_extension("toml.tmp");
        fs::write(&tmp, out).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &file)?;
        Ok(file)
    }

    /// Saves `[safeagents]` (replacing any existing one) without touching the
    /// rest of the file: comments and other settings stay as they are.
    pub fn save_safeagents(paths: &Paths, sa: &SafeagentsConfig) -> Result<PathBuf> {
        let quoted = |s: &str| toml::Value::String(s.to_string()).to_string();
        let mut body = format!("enabled = {}\n", sa.enabled);
        if sa.log_only {
            body.push_str("log_only = true\n");
        }
        if sa.block_severity != default_block_severity() {
            body.push_str(&format!("block_severity = {}\n", quoted(&sa.block_severity)));
        }
        if !sa.allow_hosts.is_empty() {
            let list: Vec<String> = sa.allow_hosts.iter().map(|s| quoted(s)).collect();
            body.push_str(&format!("allow_hosts = [{}]\n", list.join(", ")));
        }
        if sa.port_base != default_proxy_port_base() {
            body.push_str(&format!("port_base = {}\n", sa.port_base));
        }
        if let Some(url) = &sa.judge_url {
            body.push_str(&format!("judge_url = {}\n", quoted(url)));
        }
        if let Some(model) = &sa.judge_model {
            body.push_str(&format!("judge_model = {}\n", quoted(model)));
        }
        Self::save_table(paths, "safeagents", &body)
    }

    /// Saves `[setup]` (replacing any existing one) without touching the
    /// rest of the file: comments and other settings stay as they are.
    pub fn save_harness(paths: &Paths, harness: &HarnessConfig) -> Result<PathBuf> {
        let mut body = format!("asked = {}\n", harness.asked);
        if let Some(hosts) = &harness.hosts {
            let list: Vec<String> = hosts.iter().map(|s| format!("\"{s}\"")).collect();
            body.push_str(&format!("hosts = [{}]\n", list.join(", ")));
        }
        if harness.opencode_export {
            body.push_str("opencode_export = true\n");
        }
        if harness.hub {
            body.push_str("hub = true\n");
        }
        if !harness.sync.is_empty() {
            let list: Vec<String> = harness.sync.iter().map(|s| format!("\"{s}\"")).collect();
            body.push_str(&format!("sync = [{}]\n", list.join(", ")));
        }
        Self::save_table(paths, "harness", &body)
    }

    /// Saves `[setup]` (replacing any existing one) without touching the rest
    /// of the file: comments and other settings stay as they are.
    pub fn save_setup(paths: &Paths, done: bool) -> Result<PathBuf> {
        Self::save_table(paths, "setup", &format!("done = {done}\n"))
    }

    /// Saves `[stats]` (replacing any existing one) without touching the rest
    /// of the file.
    pub fn save_stats(paths: &Paths, record: bool) -> Result<PathBuf> {
        Self::save_table(paths, "stats", &format!("record = {record}\n"))
    }

    /// Replaces the `[name]` table in config.toml with `body`, leaving the
    /// rest of the file (comments, other tables) as it is.
    ///
    /// Refuses to write when the file declares a newer schema: a
    /// `[name]`-only rewrite ignores tables a newer lmdeck added, so writing
    /// would drop them. Skip-and-warn beats silently losing data.
    fn save_table(paths: &Paths, name: &str, body: &str) -> Result<PathBuf> {
        let file = paths.config_file();
        let text = fs::read_to_string(&file).unwrap_or_default();
        let newer = toml::from_str::<toml::Value>(&text)
            .ok()
            .and_then(|v| crate::schema::declared(&v).ok())
            .is_some_and(|n| n > crate::schema::CURRENT);
        if newer {
            anyhow::bail!("updated config would not parse: {}", Config::load(paths)?.skipped.unwrap_or_default());
        }
        let mut kept = String::new();
        let mut skipping = false;
        for line in text.lines() {
            if line.trim() == format!("[{name}]") {
                skipping = true;
                continue;
            }
            if skipping {
                if line.trim_start().starts_with('[') {
                    skipping = false;
                } else {
                    continue;
                }
            }
            kept.push_str(line);
            kept.push('\n');
        }
        let trimmed = kept.trim_end_matches('\n');
        let mut out = if trimmed.is_empty() {
            "# lmdeck configuration — https://github.com/javierbits/lmdeck\n".to_string()
        } else {
            format!("{trimmed}\n\n")
        };
        out.push_str(&format!("[{name}]\n{body}"));
        fs::create_dir_all(&paths.config_dir)?;
        let tmp = file.with_extension("toml.tmp");
        fs::write(&tmp, out).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &file)?;
        Ok(file)
    }

    /// This machine's name as other hosts see it: `[node] name`, else the hostname.
    pub fn node_name(&self) -> String {
        self.node.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(crate::util::hostname)
    }

    pub fn source(&self, name: &str) -> Option<&SourceEntry> {
        self.sources.iter().find(|s| s.name == name)
    }
}

/// Sets (or, with `None`, removes) a top-level `key = value` line in TOML
/// text. Top-level keys must come before the first `[table]`, so a new line
/// goes just above it.
pub fn set_top_level(text: &str, key: &str, value: Option<&str>) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let header = lines.iter().position(|l| l.trim_start().starts_with('['));
    let top = header.unwrap_or(lines.len());
    let is_key = |l: &str| {
        let l = l.trim_start();
        l.strip_prefix(key).is_some_and(|rest| rest.trim_start().starts_with('='))
    };
    let new = value.map(|v| format!("{key} = {v}"));
    match (lines[..top].iter().position(|l| is_key(l)), new) {
        (Some(i), Some(n)) => lines[i] = n,
        (Some(i), None) => {
            lines.remove(i);
        }
        (None, Some(n)) => {
            // Above the first table, after any blank lines that precede it.
            let mut at = top;
            while at > 0 && lines[at - 1].trim().is_empty() {
                at -= 1;
            }
            lines.insert(at, n);
            if header.is_some() && at == top {
                lines.insert(at + 1, String::new());
            }
        }
        (None, None) => {}
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_have_no_sources() {
        let c = Config::default();
        assert_eq!(c.models_dir, "~/models");
        assert!(c.sources.is_empty());
    }

    #[test]
    fn parses_partial_config_and_roundtrips() {
        let c = Config::parse("models_dir = \"/data/models\"\n[engines]\ntabbyapi_dir = \"~/tabbyAPI\"\n").unwrap();
        assert_eq!(c.models_dir, "/data/models");
        assert_eq!(c.host, "0.0.0.0");
        assert!(c.sources.is_empty());
        assert_eq!(c.engines.tabbyapi_dir.as_deref(), Some("~/tabbyAPI"));
        let back = Config::parse(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn harness_table_replaces_and_preserves_comments() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths { config_dir: d.path().into(), cache_dir: d.path().join("c"), state_dir: d.path().join("s") };
        // no file yet: created with just the table
        Config::save_harness(&paths, &HarnessConfig { sync: vec!["omp".into()], asked: true, ..Default::default() })
            .unwrap();
        let c = Config::load(&paths).unwrap();
        assert!(c.harness.asked && c.harness.sync == vec!["omp"]);
        Config::save_harness(&paths, &HarnessConfig { sync: vec!["omp".into()], asked: true, ..Default::default() })
            .unwrap();
        fs::write(
            paths.config_file(),
            "# my notes\nmodels_dir = \"/data\" # keep\n\n[harness]\nasked = true\nsync = [\"old\"]\n\n[engines]\n# tabby\ntabbyapi_dir = \"~/t\"\n",
        )
        .unwrap();
        Config::save_harness(
            &paths,
            &HarnessConfig {
                sync: vec!["opencode".into(), "pi".into()],
                hosts: Some(vec!["spark2".into()]),
                opencode_export: true,
                asked: true,
                hub: true,
            },
        )
        .unwrap();
        let text = fs::read_to_string(paths.config_file()).unwrap();
        assert!(text.starts_with("# my notes\nmodels_dir = \"/data\" # keep"), "{text}");
        assert!(text.contains("[engines]\n# tabby\ntabbyapi_dir = \"~/t\""), "{text}");
        assert!(!text.contains("old"), "{text}");
        let c = Config::load(&paths).unwrap();
        assert_eq!(c.harness.sync, vec!["opencode", "pi"]);
        assert_eq!(c.harness.hosts, Some(vec!["spark2".into()]));
        assert!(c.harness.opencode_export);
        assert!(c.harness.asked);
        assert!(c.harness.hub);
        assert_eq!(c.engines.tabbyapi_dir.as_deref(), Some("~/t"));
    }

    #[test]
    fn safeagents_table_round_trips_and_is_off_by_default() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths { config_dir: d.path().into(), cache_dir: d.path().join("c"), state_dir: d.path().join("s") };
        assert!(Config::default().safeagents.is_default());
        assert!(Config::load(&paths).unwrap().safeagents.is_default());
        let sa = SafeagentsConfig {
            enabled: true,
            log_only: true,
            block_severity: "medium".into(),
            allow_hosts: vec!["10.100.132.2".into()],
            port_base: 10_500,
            judge_url: Some("http://127.0.0.1:8157/v1".into()),
            judge_model: Some("javi0.4-2b".into()),
        };
        Config::save_safeagents(&paths, &sa).unwrap();
        let loaded = Config::load(&paths).unwrap();
        assert_eq!(loaded.safeagents, sa);
        // Off is written explicitly so toggling back leaves a readable table.
        Config::save_safeagents(&paths, &SafeagentsConfig::default()).unwrap();
        let text = fs::read_to_string(paths.config_file()).unwrap();
        assert!(text.contains("[safeagents]\nenabled = false\n"), "{text}");
        assert!(Config::load(&paths).unwrap().safeagents.is_default());
    }

    #[test]
    fn table_writes_refuse_a_newer_schema() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths { config_dir: d.path().into(), cache_dir: d.path().join("c"), state_dir: d.path().join("s") };
        let future =
            "schema = 4\nmin_lmdeck = \"3.0.0\"\nmodels_dir = \"/x\"\n\n[telemetry]\nendpoint = \"http://t\"\n";
        fs::write(paths.config_file(), future).unwrap();
        let e = Config::save_setup(&paths, true).unwrap_err().to_string();
        assert!(e.contains("needs lmdeck >= 3.0.0 / schema 4"), "{e}");
        assert_eq!(
            fs::read_to_string(paths.config_file()).unwrap(),
            future,
            "the table a newer lmdeck owns is not dropped"
        );
        // A malformed file is not a schema problem: the write still lands.
        fs::write(paths.config_file(), "models_dir = \"/m\"\n").unwrap();
        Config::save_setup(&paths, true).unwrap();
        assert!(Config::load(&paths).unwrap().setup.done);
    }

    #[test]
    fn rejects_garbage() {
        assert!(Config::parse("models_dir = [").is_err());
    }

    #[test]
    fn schema_missing_current_and_newer() {
        assert_eq!(Config::parse("models_dir = \"/m\"\n").unwrap().schema, 1);
        assert!(toml::to_string(&Config::default()).unwrap().starts_with("schema = 1\n"));
        let d = tempfile::tempdir().unwrap();
        let paths = Paths { config_dir: d.path().into(), cache_dir: d.path().join("c"), state_dir: d.path().join("s") };
        fs::write(paths.config_file(), "schema = 3\nmin_lmdeck = \"2.0.0\"\nmodels_dir = \"/x\"\n").unwrap();
        let c = Config::load(&paths).unwrap();
        assert_eq!(c.models_dir, "~/models", "a newer config is skipped, defaults used");
        assert!(c.skipped.as_deref().unwrap().contains("needs lmdeck >= 2.0.0 / schema 3"), "{:?}", c.skipped);
        // …and never overwritten.
        assert!(Config::save_theme(&paths, Some("nord")).is_err());
        assert!(fs::read_to_string(paths.config_file()).unwrap().starts_with("schema = 3"));
    }

    #[test]
    fn theme_edits_keep_the_rest_of_the_file() {
        let text = "# my notes\nmodels_dir = \"/data\" # keep\n\n[engines]\n# tabby\ntabbyapi_dir = \"~/t\"\n";
        let a = set_top_level(text, "theme", Some("\"nord\""));
        assert_eq!(
            a,
            "# my notes\nmodels_dir = \"/data\" # keep\ntheme = \"nord\"\n\n[engines]\n# tabby\ntabbyapi_dir = \"~/t\"\n"
        );
        assert_eq!(Config::parse(&a).unwrap().theme.as_deref(), Some("nord"));
        let b = set_top_level(&a, "theme", Some("\"rose-pine\""));
        assert_eq!(b.matches("theme =").count(), 1);
        assert_eq!(Config::parse(&b).unwrap().theme.as_deref(), Some("rose-pine"));
        let c = set_top_level(&b, "theme", None);
        assert_eq!(c, text);
        // A `theme` key inside a table is not the top-level one.
        let t = set_top_level("[x]\ntheme = 1\n", "theme", Some("\"omp\""));
        assert_eq!(t, "theme = \"omp\"\n\n[x]\ntheme = 1\n");
        assert_eq!(set_top_level("", "theme", Some("\"omp\"")), "theme = \"omp\"\n");
    }

    #[test]
    fn save_theme_persists_and_creates_the_file() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path();
        let paths = Paths { config_dir: dir.join("cfg"), cache_dir: dir.join("cache"), state_dir: dir.join("state") };
        Config::save_theme(&paths, Some("kanagawa")).unwrap();
        assert_eq!(Config::load(&paths).unwrap().theme.as_deref(), Some("kanagawa"));
        assert!(Config::load(&paths).unwrap().sources.is_empty());
        fs::write(paths.config_file(), "# hand-written\nmodels_dir = \"/m\"\n").unwrap();
        Config::save_theme(&paths, Some("white")).unwrap();
        let text = fs::read_to_string(paths.config_file()).unwrap();
        assert!(text.starts_with("# hand-written\n"), "{text}");
        assert_eq!(Config::load(&paths).unwrap().theme.as_deref(), Some("white"));
        Config::save_theme(&paths, None).unwrap();
        assert_eq!(Config::load(&paths).unwrap().theme, None);
    }
}

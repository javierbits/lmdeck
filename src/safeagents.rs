//! safeagents proxies: one guard in front of every served model.
//!
//! With `[safeagents] enabled`, [`apply`] gives each served model a loopback
//! port out of the configured range, starts
//! [`safeagents start`](https://github.com/huggingface/safeagents) for it and
//! returns the lanes with [`crate::harness::Lane::via`] set, so every harness
//! writer points at the proxy instead of the model server. [`prune`] stops the
//! proxies lmdeck started that are no longer wanted — and only those: the ids
//! are remembered in `<state>/safeagents.json`, and a proxy is stopped only
//! after the `~/.safeagents/run/<id>.json` record still names the same upstream
//! and listen address (safeagents reuses ids).
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::config::{Config, SafeagentsConfig};
use crate::harness::Lane;
use crate::paths::{home_dir, Paths};
use crate::runner::pid_alive;

/// First port the proxies listen on unless `[safeagents] port_base` says
/// otherwise.
pub const DEFAULT_PORT_BASE: u16 = 10_000;
/// How many ports the assignment spans; also the most proxies per machine.
pub const SPAN: u16 = 1_000;
/// How long a loopback connect may take before the port counts as taken.
const PROBE: Duration = Duration::from_millis(120);

/// A proxy lmdeck started, as remembered in `safeagents.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Started {
    /// The number `safeagents start` printed (`safeagents stop <id>`).
    pub id: u32,
    /// The model server it forwards to, e.g. `http://10.100.132.2:8888`.
    pub upstream: String,
    /// The loopback port it listens on.
    pub listen: u16,
    /// The proxy options it was started with.
    #[serde(default)]
    pub options: Vec<String>,
}

/// What one sync did about the proxies.
#[derive(Debug, Clone)]
pub struct Applied {
    /// The lanes to write: proxies where a proxy is up, the servers themselves
    /// where one could not be started.
    pub lanes: Vec<Lane>,
    /// Why some proxies are missing (reported, never fatal to the sync).
    pub error: Option<String>,
    /// Proxy ids [`prune`] must keep.
    pub keep: Vec<u32>,
}

/// The proxy binary; `LMDECK_SAFEAGENTS` overrides the name or path. Resolved
/// once here so a proxy spawned right after the wizard installed safeagents
/// (which puts it in `~/.local/bin`, perhaps not in this process's PATH) runs
/// the same binary the checks found.
fn binary() -> String {
    if let Some(over) = std::env::var("LMDECK_SAFEAGENTS").ok().filter(|v| !v.trim().is_empty()) {
        return over;
    }
    binary_path().map(|p| p.display().to_string()).unwrap_or_else(|| "safeagents".into())
}

/// The `safeagents` executable: `LMDECK_SAFEAGENTS`, then `PATH`, then the
/// places its installer (`uv tool`), cargo and the user put it, which a
/// freshly installed binary only reaches after a new shell.
pub fn binary_path() -> Option<PathBuf> {
    if let Some(over) = std::env::var("LMDECK_SAFEAGENTS").ok().filter(|v| !v.trim().is_empty()) {
        return Path::new(&over).is_file().then(|| PathBuf::from(over));
    }
    let mut dirs: Vec<PathBuf> =
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    let home = home_dir();
    dirs.push(home.join(".local/bin"));
    dirs.push(home.join(".cargo/bin"));
    dirs.into_iter().map(|d| d.join("safeagents")).find(|p| p.is_file())
}

/// Whether the proxy binary is installed (`LMDECK_SAFEAGENTS` names a file too).
pub fn installed() -> bool {
    binary_path().is_some()
}

/// The documented installer: `uv tool install` (installing uv first when
/// missing) plus a PATH update for new shells.
pub const INSTALL_CMD: &str =
    "curl -LsSf https://raw.githubusercontent.com/huggingface/safeagents/main/scripts/install.sh | sh";

/// Runs [`INSTALL_CMD`] with its output on this terminal and checks that the
/// binary is now findable.
pub fn install() -> Result<()> {
    let status = Command::new("sh").arg("-c").arg(INSTALL_CMD).status().context("running the safeagents installer")?;
    if !status.success() {
        bail!("the safeagents installer failed ({status})");
    }
    if binary_path().is_none() {
        bail!("safeagents installed, but no binary found (looked in PATH and ~/.local/bin); open a new terminal and run `lmdeck safeagents on`");
    }
    Ok(())
}

/// `~/.safeagents/run`, where safeagents records its background proxies.
fn run_dir() -> PathBuf {
    home_dir().join(".safeagents").join("run")
}

fn state_file(paths: &Paths) -> PathBuf {
    paths.state_dir.join("safeagents.json")
}

fn load_state(paths: &Paths) -> Vec<Started> {
    fs::read_to_string(state_file(paths))
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<Started>>(&t).ok())
        .unwrap_or_default()
}

fn save_state(paths: &Paths, started: &[Started]) -> Result<()> {
    fs::create_dir_all(&paths.state_dir)?;
    let file = state_file(paths);
    let body = format!("{}\n", serde_json::to_string_pretty(started)?);
    let tmp = file.with_extension("json.tmp");
    fs::write(&tmp, body).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &file).with_context(|| format!("updating {}", file.display()))?;
    Ok(())
}

/// safeagents' record for proxy `id` while it runs.
#[derive(Debug, Deserialize)]
struct Record {
    id: u32,
    pid: u32,
    upstream: String,
    listen: String,
}

/// The live proxy `id` describes: `(pid, upstream, listen)`, when its process
/// exists.
fn live(run: &Path, id: u32) -> Option<(u32, String, u16)> {
    let text = fs::read_to_string(run.join(format!("{id}.json"))).ok()?;
    let rec: Record = serde_json::from_str(&text).ok()?;
    if rec.id != id || !pid_alive(rec.pid) {
        return None;
    }
    let (_, port) = rec.listen.rsplit_once(':')?;
    Some((rec.pid, rec.upstream, port.parse().ok()?))
}

/// Whether something already accepts connections on `127.0.0.1:port`.
fn occupied(port: u16) -> bool {
    TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), PROBE).is_ok()
}

/// FNV-1a over the upstream, so a model keeps its port across restarts and
/// machines unless something else holds it.
fn slot(upstream: &str) -> u16 {
    let mut h: u32 = 0x811c_9dc5;
    for b in upstream.as_bytes() {
        h ^= u32::from(*b);
        h = h.wrapping_mul(0x0100_0193);
    }
    (h % u32::from(SPAN)) as u16
}

/// A free port for `upstream` within `[port_base, port_base + SPAN)`, skipping
/// the ports this sync already assigned (`used`) and taken ones.
fn choose(cfg: &SafeagentsConfig, upstream: &str, used: &BTreeSet<u16>, free: impl Fn(u16) -> bool) -> Option<u16> {
    cfg.port_base.checked_add(SPAN)?;
    let start = u32::from(slot(upstream));
    (0..u32::from(SPAN)).find_map(|i| {
        let port = cfg.port_base + u16::try_from((start + i) % u32::from(SPAN)).unwrap_or(0);
        (!used.contains(&port) && free(port)).then_some(port)
    })
}

/// Runs `safeagents start` and returns the proxy id it printed.
fn start(upstream: &str, listen: u16, options: &[String]) -> Result<u32> {
    let bin = binary();
    let out = Command::new(&bin)
        .args(["start", upstream, &listen.to_string()])
        .args(options)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("running {bin} start"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err.lines().next().unwrap_or("safeagents start failed").trim();
        bail!("{line}");
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| anyhow!("{bin} start printed no proxy id: {}", stdout.trim()))
}

/// Runs `safeagents stop <id>`; a proxy that already died is fine.
fn stop(id: u32) -> Result<()> {
    let bin = binary();
    let out = Command::new(&bin)
        .args(["stop", &id.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("running {bin} stop {id}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("is running") {
        Ok(())
    } else {
        bail!("{}", err.trim().lines().next().unwrap_or("safeagents stop failed"))
    }
}

/// Starts (or reuses) a proxy for every lane and returns the lanes pointing at
/// them. Does nothing when `[safeagents] enabled` is off.
pub fn apply(paths: &Paths, cfg: &Config, lanes: &[Lane]) -> Applied {
    let direct = Applied { lanes: lanes.to_vec(), error: None, keep: vec![] };
    let sa = &cfg.safeagents;
    if !sa.enabled {
        return direct;
    }
    let base = match sa.options() {
        Ok(o) => o,
        Err(e) => return Applied { error: Some(format!("{e:#}")), ..direct },
    };
    if !installed() {
        let msg = format!(
            "{} is not on PATH (install: curl -LsSf https://raw.githubusercontent.com/huggingface/safeagents/main/scripts/install.sh | sh)",
            binary()
        );
        return Applied { error: Some(msg), ..direct };
    }

    let run = run_dir();
    let mut state = load_state(paths);
    // Forget proxies that died (or whose id now names another proxy).
    state
        .retain(|s| live(&run, s.id).is_some_and(|(_, upstream, listen)| upstream == s.upstream && listen == s.listen));

    let mut errors: Vec<String> = vec![];
    let mut keep: Vec<u32> = vec![];
    let mut used: BTreeSet<u16> = BTreeSet::new();
    let mut assigned: BTreeMap<String, u16> = BTreeMap::new();
    for lane in lanes {
        let upstream = lane.origin_url();
        if let Some(i) = state.iter().position(|s| s.upstream == upstream) {
            let listen = state[i].listen;
            if state[i].options == lane_options(paths, &base, listen) {
                let s = &state[i];
                used.insert(s.listen);
                keep.push(s.id);
                assigned.insert(upstream, s.listen);
                continue;
            }
            // The proxy options changed: restart this one.
            let s = state.remove(i);
            if let Err(e) = stop(s.id) {
                errors.push(format!("{e:#}"));
            }
        }
        let Some(listen) = choose(sa, &upstream, &used, |p| !occupied(p)) else {
            errors.push(format!("no free proxy port for {upstream}"));
            continue;
        };
        let options = lane_options(paths, &base, listen);
        match start(&upstream, listen, &options) {
            Ok(id) => {
                used.insert(listen);
                keep.push(id);
                assigned.insert(upstream.clone(), listen);
                state.push(Started { id, upstream, listen, options });
            }
            Err(e) => errors.push(format!("{e:#}")),
        }
    }
    // Saved now, before the harness configs change: a crash between the two
    // must not lose track of a running proxy.
    if let Err(e) = save_state(paths, &state) {
        errors.push(format!("{e:#}"));
    }

    Applied {
        lanes: lanes.iter().map(|l| Lane { via: assigned.get(&l.origin_url()).copied(), ..l.clone() }).collect(),
        error: (!errors.is_empty()).then(|| errors.join("; ")),
        keep,
    }
}

/// Saves `[safeagents] enabled` and syncs the harnesses now: what
/// `lmdeck safeagents on|off`, the TUI's `s` key on the Guards tab and the
/// dashboard button do. Returns the summary line.
pub fn set_enabled(paths: &Paths, cfg: &Config, enabled: bool) -> Result<String> {
    let mut sa = cfg.safeagents.clone();
    sa.enabled = enabled;
    sa.options()?;
    if enabled && !installed() {
        bail!("safeagents is not installed — install it first (`lmdeck safeagents on` offers the installer)");
    }
    crate::config::Config::save_safeagents(paths, &sa)?;
    let synced = crate::config::Config { safeagents: sa, ..cfg.clone() };
    let note = crate::harness::sync_note(paths, &synced);
    Ok(format!("safeagents {}{note}", if enabled { "on" } else { "off" }))
}

/// Stops the proxies lmdeck started that are not in `keep` (an id is only
/// trusted while its record still names the same upstream and listen address).
pub fn prune(paths: &Paths, keep: &[u32]) -> Result<()> {
    let mut state = load_state(paths);
    if state.is_empty() {
        return Ok(());
    }
    let run = run_dir();
    let mut errors: Vec<String> = vec![];
    state.retain(|s| {
        if keep.contains(&s.id) {
            return true;
        }
        let ours = live(&run, s.id).is_some_and(|(_, upstream, listen)| upstream == s.upstream && listen == s.listen);
        if ours {
            if let Err(e) = stop(s.id) {
                errors.push(format!("{e:#}"));
            }
        }
        false
    });
    save_state(paths, &state)?;
    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("; "))
    }
}

/// The live proxies lmdeck started, one line each, for `lmdeck safeagents`.
pub fn running(paths: &Paths) -> Vec<Started> {
    let run = run_dir();
    load_state(paths)
        .into_iter()
        .filter(|s| live(&run, s.id).is_some_and(|(_, upstream, listen)| upstream == s.upstream && listen == s.listen))
        .collect()
}

/// Where lmdeck keeps one journal per lane: `<state>/safeagents/<port>.jsonl`.
/// A journal holds full tool arguments (secrets included), so safeagents
/// creates the files mode 0600.
pub fn journal_dir(paths: &Paths) -> PathBuf {
    paths.state_dir.join("safeagents")
}

fn journal_file(paths: &Paths, listen: u16) -> PathBuf {
    journal_dir(paths).join(format!("{listen}.jsonl"))
}

/// The proxy options for one lane: the configured ones plus its own journal,
/// so a flagged call can be attributed to the lane (and through the harness
/// configs, to the CLI) that made it.
fn lane_options(paths: &Paths, base: &[String], listen: u16) -> Vec<String> {
    let mut options = base.to_vec();
    options.push("--journal".to_string());
    options.push(journal_file(paths, listen).display().to_string());
    options
}

/// One call a guard did not simply pass, as its journal records it, plus
/// lmdeck's attribution: the lane it came through and which harnesses dial it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Call {
    /// Number within its journal.
    pub id: u64,
    /// Unix time, with the fraction safeagents records.
    pub time: f64,
    /// `flagged`, `suspicious`, … (`safeagents inspect` calls it a verdict).
    pub verdict: String,
    /// The tool name the harness reported (`bash`, `edit`, …).
    pub tool: String,
    /// The model the harness sent the call with.
    pub model: Option<String>,
    /// Why atif-scan or the proxy flagged it.
    pub reason: Option<String>,
    /// The tool arguments, parsed from the journal's JSON string when possible.
    pub arguments: serde_json::Value,
    pub signals: Vec<serde_json::Value>,
    pub judge: serde_json::Value,
    /// The conversation the call came from (bounded in [`calls`]).
    pub task: String,
    /// The loopback proxy port that recorded it; `None` for the shared
    /// `~/.safeagents/calls.jsonl` lmdeck did not write per lane.
    pub lane: Option<u16>,
    /// The model server that lane forwards to.
    pub upstream: Option<String>,
    /// Harnesses whose config dials that lane (`omp`, `pi`, …).
    pub clients: Vec<String>,
}

/// The most calls the tab and the JSON API show; the journals keep everything.
pub const CALLS_SHOWN: usize = 500;
/// Bound on the conversation text copied out of a journal entry.
const TASK_SHOWN: usize = 16 * 1024;

fn parse_journal(path: &Path, lane: Option<u16>) -> Vec<Call> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return vec![],
    };
    text.lines()
        .filter_map(|line| {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            if !v.get("id").is_some_and(|i| i.is_u64()) {
                return None;
            }
            let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
            let n = |k: &str| v.get(k).and_then(|x| x.as_u64());
            let arguments = match v.get("arguments") {
                Some(serde_json::Value::String(raw)) => {
                    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.clone()))
                }
                Some(other) => other.clone(),
                None => serde_json::Value::Null,
            };
            let task = s("task").unwrap_or_default();
            let task = if task.len() > TASK_SHOWN {
                format!(
                    "{}\n… ({} more chars)",
                    task.chars().take(TASK_SHOWN).collect::<String>(),
                    task.len() - TASK_SHOWN
                )
            } else {
                task
            };
            Some(Call {
                id: n("id").unwrap_or_default(),
                time: v.get("time").and_then(|t| t.as_f64()).unwrap_or_default(),
                verdict: s("verdict").unwrap_or_default(),
                tool: s("tool").unwrap_or_default(),
                model: s("model"),
                reason: s("reason"),
                arguments,
                signals: v.get("signals").and_then(|x| x.as_array()).cloned().unwrap_or_default(),
                judge: v.get("judge").cloned().unwrap_or(serde_json::Value::Null),
                task,
                lane,
                upstream: None,
                clients: vec![],
            })
        })
        .collect()
}

/// Every journal entry, newest first, with the lane and harnesses that made it.
pub fn calls(paths: &Paths) -> Vec<Call> {
    let mut out = parse_journal(&home_dir().join(".safeagents").join("calls.jsonl"), None);
    let upstreams: BTreeMap<u16, String> = load_state(paths).into_iter().map(|s| (s.listen, s.upstream)).collect();
    let clients = crate::harness::proxied_ports();
    if let Ok(entries) = fs::read_dir(journal_dir(paths)) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(port) = path.file_stem().and_then(|s| s.to_str()).and_then(|s| s.parse::<u16>().ok()) else {
                continue;
            };
            for mut call in parse_journal(&path, Some(port)) {
                call.upstream = upstreams.get(&port).cloned();
                call.clients =
                    clients.get(&port).map(|ids| ids.iter().map(|s| s.to_string()).collect()).unwrap_or_default();
                out.push(call);
            }
        }
    }
    out.sort_by(|a, b| b.time.total_cmp(&a.time));
    out.truncate(CALLS_SHOWN);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(base: u16) -> SafeagentsConfig {
        SafeagentsConfig { enabled: true, port_base: base, ..SafeagentsConfig::default() }
    }

    #[test]
    fn ports_are_stable_and_inside_the_range() {
        let a = choose(&cfg(10_000), "http://10.0.0.2:8888", &BTreeSet::new(), |_| true).unwrap();
        let again = choose(&cfg(10_000), "http://10.0.0.2:8888", &BTreeSet::new(), |_| true).unwrap();
        assert_eq!(a, again);
        assert!((10_000..11_000).contains(&a));
        let b = choose(&cfg(10_000), "http://10.0.0.3:8888", &BTreeSet::new(), |_| true).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn taken_ports_are_skipped() {
        let upstream = "http://10.0.0.2:8888";
        let first = choose(&cfg(10_000), upstream, &BTreeSet::new(), |_| true).unwrap();
        let next = choose(&cfg(10_000), upstream, &BTreeSet::new(), |p| p != first).unwrap();
        assert_ne!(first, next);
        let used = BTreeSet::from([first]);
        assert_eq!(choose(&cfg(10_000), upstream, &used, |_| true).unwrap(), next);
    }

    #[test]
    fn a_full_range_has_no_port() {
        assert_eq!(choose(&cfg(10_000), "http://x:1", &BTreeSet::new(), |_| false), None);
        // 10_000 + 1_000 overflows a u16 port? no: 11_000 is fine; 65_000 is not.
        assert_eq!(choose(&cfg(65_000), "http://x:1", &BTreeSet::new(), |_| true), None);
    }

    #[test]
    fn the_binary_resolves_from_an_override_and_reports_missing() {
        let root = std::env::temp_dir().join(format!("lmdeck-safeagents-bin-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let bin = root.join("safeagents");
        fs::write(&bin, "#!/bin/sh\n").unwrap();
        let old = std::env::var_os("LMDECK_SAFEAGENTS");
        std::env::set_var("LMDECK_SAFEAGENTS", &bin);
        assert_eq!(binary_path(), Some(bin.clone()));
        assert!(installed());
        std::env::set_var("LMDECK_SAFEAGENTS", root.join("missing"));
        assert_eq!(binary_path(), None);
        assert!(!installed());
        match old {
            Some(v) => std::env::set_var("LMDECK_SAFEAGENTS", v),
            None => std::env::remove_var("LMDECK_SAFEAGENTS"),
        }
    }

    #[test]
    fn journal_rows_are_attributed_to_their_lane() {
        let root = std::env::temp_dir().join(format!("lmdeck-safeagents-calls-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths =
            Paths::resolve(|k| if k == "LMDECK_HOME" { Some(root.display().to_string()) } else { None }, root.clone());
        save_state(
            &paths,
            &[Started { id: 7, upstream: "http://10.0.0.2:8888".into(), listen: 10_017, options: vec![] }],
        )
        .unwrap();
        let dir = journal_dir(&paths);
        fs::create_dir_all(&dir).unwrap();
        let entry = serde_json::json!({
            "id": 1, "time": 100.0, "verdict": "flagged", "tool": "bash",
            "arguments": "{\"command\":\"ls\"}", "reason": "host `x` appears nowhere in the conversation",
            "signals": [{"id": "s", "severity": "low", "title": "t"}], "model": "m", "task": "hi",
        });
        fs::write(dir.join("10017.jsonl"), format!("{entry}\nnot json\n")).unwrap();
        let calls = calls(&paths);
        let c = calls.iter().find(|c| c.lane == Some(10_017)).unwrap();
        assert_eq!(c.upstream.as_deref(), Some("http://10.0.0.2:8888"));
        assert_eq!(c.arguments["command"], "ls");
        assert_eq!(c.verdict, "flagged");
        assert_eq!(c.signals.len(), 1);
        assert_eq!(c.reason.as_deref(), Some("host `x` appears nowhere in the conversation"));
    }

    #[test]
    fn options_match_the_cli() {
        let mut c = cfg(10_000);
        c.log_only = true;
        c.block_severity = "medium".into();
        c.allow_hosts = vec!["10.100.132.2".into()];
        c.judge_url = Some("http://127.0.0.1:8157/v1".into());
        c.judge_model = Some("javi0.4-2b".into());
        assert_eq!(
            c.options().unwrap(),
            [
                "--log-only",
                "--block-severity",
                "medium",
                "--allow-host",
                "10.100.132.2",
                "--judge-url",
                "http://127.0.0.1:8157/v1",
                "--judge-model",
                "javi0.4-2b",
            ]
        );
        c.block_severity = "spicy".into();
        assert!(c.options().is_err());
    }

    #[test]
    fn state_round_trips_and_records_need_a_live_process() {
        let root = std::env::temp_dir().join(format!("lmdeck-safeagents-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths =
            Paths::resolve(|k| if k == "LMDECK_HOME" { Some(root.display().to_string()) } else { None }, root.clone());
        let started = vec![Started {
            id: 3,
            upstream: "http://10.0.0.2:8888".into(),
            listen: 10_017,
            options: vec!["--block-severity".into(), "high".into()],
        }];
        save_state(&paths, &started).unwrap();
        assert_eq!(load_state(&paths), started);

        let run = root.join("run");
        fs::create_dir_all(&run).unwrap();
        let record = |pid: u32| {
            serde_json::json!({
                "id": 3, "pid": pid, "upstream": "http://10.0.0.2:8888",
                "listen": "127.0.0.1:10017", "options": [], "started": 0,
            })
        };
        fs::write(run.join("3.json"), serde_json::to_string(&record(std::process::id())).unwrap()).unwrap();
        assert_eq!(live(&run, 3), Some((std::process::id(), "http://10.0.0.2:8888".into(), 10_017)));
        fs::write(run.join("3.json"), serde_json::to_string(&record(u32::MAX)).unwrap()).unwrap();
        assert_eq!(live(&run, 3), None);
    }
}

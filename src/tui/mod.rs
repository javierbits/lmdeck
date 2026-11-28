//! `lmdeck tui`: a full-screen dashboard (ratatui + crossterm).
//!
//! A worker thread takes snapshots (status probes, disk scans) so the UI
//! thread only draws and handles keys; actions run on their own threads
//! because a stop can wait out a 20 s grace period.

pub mod app;
pub mod guardsview;
pub mod hostsview;
pub mod statsview;
pub mod theme;
pub mod topoview;
pub mod view;

use anyhow::Result;
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event, MouseButton, MouseEventKind};
use crossterm::execute;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::compat::Level;
use crate::deck::{tail_lines, Deck, Snapshot};
use crate::hosts::{snapshot_once, Sampler};
pub use app::{Action, App, Mode, RunOnRow, Tab};

/// How often the Topology tab's fabric picture is rebuilt (it pings links).
const TOPO_EVERY: Duration = Duration::from_secs(30);

/// Plans `reference` on this machine and every hosts.toml entry: one picker
/// row each, with the weights home, link, load estimate and fit.
pub fn plan_rows(deck: &Deck, reference: &str) -> Vec<RunOnRow> {
    let node = deck.cfg.node_name();
    let cat = deck.catalog();
    let recipe = match crate::deck::resolve(&cat, reference) {
        Ok(r) => r.recipe.clone(),
        Err(e) => {
            return vec![RunOnRow {
                host: crate::hosts::LOCAL.into(),
                label: node,
                mode: "error".into(),
                summary: String::new(),
                notes: vec![format!("{e:#}")],
                ok: false,
            }]
        }
    };
    let mut keys = vec![crate::hosts::LOCAL.to_string()];
    if let Ok(f) = crate::hosts::HostsFile::load(&deck.paths) {
        keys.extend(f.hosts.iter().map(|h| h.name.clone()));
    }
    keys.into_iter()
        .map(|host| {
            let label = if host == crate::hosts::LOCAL { format!("⌂ {node} (this machine)") } else { host.clone() };
            match crate::placement::plan(&deck.paths, &deck.cfg, &recipe, &host, false) {
                Ok(p) => {
                    let mut parts = vec![match (&p.mode[..], &p.home) {
                        ("local", _) => "weights here".to_string(),
                        ("nfs", Some(h)) => {
                            let h = if h == crate::hosts::LOCAL { node.clone() } else { h.clone() };
                            format!("weights on {h} → NFS ro")
                        }
                        ("none", Some(h)) => {
                            let h = if h == crate::hosts::LOCAL { node.clone() } else { h.clone() };
                            format!("weights on {h} · its scripts fetch them")
                        }
                        _ => "weights nowhere yet".to_string(),
                    }];
                    if let Some(l) = &p.link {
                        parts.push(l.kind.as_str().to_string());
                    }
                    if let Some(e) = &p.estimate {
                        parts.push(format!("load {}", crate::placement::human_secs(e.secs)));
                    }
                    if let (Some(need), Some(have)) = (p.need_gb, p.run_mem_gb) {
                        parts.push(format!("{need:.0}/{have:.0} GB"));
                    }
                    RunOnRow {
                        host,
                        label,
                        mode: p.mode.clone(),
                        summary: parts.join(" · "),
                        notes: p.warnings,
                        ok: true,
                    }
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    let first = msg.lines().next().unwrap_or("").to_string();
                    RunOnRow {
                        host,
                        label,
                        mode: "error".into(),
                        summary: String::new(),
                        notes: vec![first],
                        ok: false,
                    }
                }
            }
        })
        .collect()
}

/// Logs of a server on `host` (this machine reads its own log file).
fn host_logs(deck: &Deck, host: &str, name: &str) -> std::result::Result<Vec<String>, String> {
    if host == crate::hosts::LOCAL {
        return Ok(tail_lines(&deck.log_for(name), 500));
    }
    let c = crate::remote::Client::named(&deck.paths, host).map_err(|e| format!("{e:#}"))?;
    c.logs(name, 500).map_err(|e| format!("{e:#}"))
}

/// Where the selected recipe's log is when its run is on another host: a
/// start placed there (see [`Deck::remote_log`]), or a run the sampler sees
/// there while this machine has no log of it.
fn placed_log(deck: &Deck, r: &crate::deck::RecipeView) -> Option<(String, String)> {
    if !r.nodes.is_empty() {
        return None;
    }
    deck.remote_log(&r.name).or_else(|| {
        let host = r.placed_on.as_ref().filter(|h| h.as_str() != crate::hosts::LOCAL)?;
        (!deck.log_for(&r.name).exists()).then(|| (host.clone(), r.name.clone()))
    })
}

fn stop_on(deck: &Deck, host: &str, name: &str) -> Result<String> {
    if host == crate::hosts::LOCAL {
        return deck.stop(name);
    }
    let c = crate::remote::Client::named(&deck.paths, host)?;
    let stopped = c.action("stop", name, false)?;
    Ok(format!("{stopped}{}", crate::harness::sync_note(&deck.paths, &deck.cfg)))
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// An explicit theme (`--theme` / `LMDECK_THEME`); else the config's.
    pub theme: Option<String>,
    pub nerd: bool,
    pub all: bool,
    /// Open with the theme picker up (for `--render-*` screenshots).
    pub picker: bool,
    /// For `--render-*`: select this recipe (deck) and/or host (hosts tab).
    pub select: Option<String>,
    pub host: Option<String>,
    /// For `--render-*`: open the run-on picker for the selected recipe.
    pub run_on: bool,
}

/// The toast text for an available lmdeck update.
fn update_toast(v: &str) -> String {
    format!("update available: v{v} — run lmdeck update")
}

enum Msg {
    Snapshot(Box<Snapshot>),
    Done {
        name: String,
        result: std::result::Result<String, String>,
    },
    Topology(Box<crate::topology::Topology>),
    Plans {
        reference: String,
        rows: Vec<app::RunOnRow>,
    },
    RemoteLogs {
        host: String,
        name: String,
        lines: std::result::Result<Vec<String>, String>,
    },
    /// The latest lmdeck release, when newer than this build.
    Update(Option<String>),
    /// The Guards tab's journal rows.
    Guards(Vec<crate::safeagents::Call>),
}

enum Work {
    Refresh { inventory: bool },
}

type Job = Box<dyn FnOnce(&Deck) -> Result<String> + Send>;

const REFRESH: Duration = Duration::from_secs(2);
const LOG_POLL: Duration = Duration::from_millis(400);
/// How often the Guards tab re-reads the journals.
const GUARDS_EVERY: Duration = Duration::from_secs(3);

fn initial_app(opts: &Options, deck: &Deck) -> Result<App> {
    let mut app = App { nerd: opts.nerd, show_all: opts.all, ..App::default() };
    let p = crate::theme::resolve(opts.theme.as_deref(), deck.cfg.theme.as_deref())?;
    app.theme = theme::by_name(p.slug).unwrap_or(0);
    app.safeagents = deck.cfg.safeagents.enabled;
    app.safeagents_log_only = deck.cfg.safeagents.log_only;
    app.guards = crate::safeagents::calls(&deck.paths);
    if opts.picker {
        app.open_theme_picker();
    }
    Ok(app)
}

pub fn run(deck: Deck, opts: Options) -> Result<()> {
    let deck = Arc::new(deck);
    let (msg_tx, msg_rx) = mpsc::channel::<Msg>();
    let (work_tx, work_rx) = mpsc::channel::<Work>();
    {
        let deck = deck.clone();
        let tx = msg_tx.clone();
        std::thread::spawn(move || loop {
            let inventory = match work_rx.recv_timeout(REFRESH) {
                Ok(Work::Refresh { inventory }) => inventory,
                Err(RecvTimeoutError::Timeout) => false,
                Err(RecvTimeoutError::Disconnected) => break,
            };
            // Coalesce a burst of refresh requests into one snapshot.
            let inventory = work_rx.try_iter().fold(inventory, |acc, Work::Refresh { inventory }| acc | inventory);
            if tx.send(Msg::Snapshot(Box::new(deck.snapshot(inventory)))).is_err() {
                break;
            }
        });
    }
    let _ = work_tx.send(Work::Refresh { inventory: false });
    // New commits upstream of wrapped recipes (cache only; checks run off-thread).
    crate::updates::spawn_background(deck.paths.clone(), deck.cfg.clone());
    // A newer lmdeck release (cached; the check runs off-thread).
    {
        let (paths, tx) = (deck.paths.clone(), msg_tx.clone());
        std::thread::spawn(move || {
            let l = crate::selfupdate::latest_if_newer(&paths, env!("CARGO_PKG_VERSION"), true);
            let _ = tx.send(Msg::Update(l));
        });
    }
    // Telemetry for this machine and every hosts.toml entry, on its own thread.
    let sampler = Sampler::spawn(deck.paths.clone(), true);
    // The fabric picture (CX7 links, management paths) for the Topology tab.
    {
        let (paths, cfg, tx) = (deck.paths.clone(), deck.cfg.clone(), msg_tx.clone());
        std::thread::spawn(move || loop {
            let views = snapshot_once(&paths, true);
            let t = crate::topology::build(&paths, &cfg, &views, true);
            if tx.send(Msg::Topology(Box::new(t))).is_err() {
                break;
            }
            std::thread::sleep(TOPO_EVERY);
        });
    }
    // The Guards tab's journal rows: a few small files, but off the UI thread.
    {
        let (paths, tx) = (deck.paths.clone(), msg_tx.clone());
        std::thread::spawn(move || loop {
            if tx.send(Msg::Guards(crate::safeagents::calls(&paths))).is_err() {
                break;
            }
            std::thread::sleep(GUARDS_EVERY);
        });
    }

    let mut app = initial_app(&opts, &deck)?;
    let mut terminal = ratatui::init();
    if let Err(e) = execute!(std::io::stdout(), EnableMouseCapture) {
        ratatui::restore();
        return Err(e.into());
    }
    // ratatui's hook restores raw mode and the screen; this also releases the
    // mouse before it runs.
    let restore_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
        restore_hook(info);
    }));
    let result = (|| -> Result<()> {
        let mut last_log = Instant::now() - LOG_POLL;
        let mut last_hosts = Instant::now() - LOG_POLL;
        let mut remote_inflight = false;
        let mut last_remote = Instant::now() - REFRESH;
        while !app.quit {
            if last_hosts.elapsed() >= LOG_POLL {
                last_hosts = Instant::now();
                let hosts = sampler.hosts();
                let stamp = |v: &[crate::hosts::HostView]| v.iter().map(|h| h.last_seen).collect::<Vec<_>>();
                if stamp(&hosts) != stamp(&app.hosts) || hosts.len() != app.hosts.len() {
                    app.set_hosts(hosts);
                }
            }
            for m in msg_rx.try_iter() {
                match m {
                    Msg::Snapshot(s) => app.set_snapshot(*s),
                    Msg::Done { name, result } => {
                        app.busy.retain(|n| *n != name);
                        if name == "safeagents" && result.is_err() {
                            // The toggle failed: the config kept its old value.
                            app.safeagents = !app.safeagents;
                        }
                        match result {
                            Ok(t) => app.notify(t, Level::Ok),
                            Err(e) => app.notify(e, Level::Fail),
                        }
                    }
                    Msg::Update(v) => {
                        app.update_available = v.clone();
                        if let Some(v) = v {
                            app.notify(update_toast(&v), Level::Ok);
                        }
                    }
                    Msg::Topology(t) => app.topology = Some(*t),
                    Msg::Guards(calls) => {
                        app.guards = calls;
                        app.guards_cursor = app.guards_cursor.min(app.guards.len().saturating_sub(1));
                    }
                    Msg::Plans { reference, rows } => app.set_plans(&reference, rows),
                    Msg::RemoteLogs { host, name, lines } => {
                        remote_inflight = false;
                        if app.log_from.as_ref() == Some(&(host.clone(), name.clone())) {
                            match lines {
                                Ok(l) => app.logs = l,
                                Err(e) => app.logs = vec![format!("✗ logs from {host}: {e}")],
                            }
                            app.log_path = None;
                        }
                    }
                }
            }
            // The Hosts tab's pick, else the selected recipe's run when it lives on another host.
            let from = app.remote_log.clone().or_else(|| app.selected().and_then(|r| placed_log(&deck, r)));
            if from != app.log_from {
                if from.is_some() {
                    app.logs.clear();
                    app.log_path = None;
                    (remote_inflight, last_remote) = (false, Instant::now() - REFRESH);
                }
                app.log_from = from.clone();
            }
            if let Some((host, name)) = from {
                // Another host's log: fetched off-thread, one request at a time.
                if !remote_inflight && last_remote.elapsed() >= REFRESH {
                    (remote_inflight, last_remote) = (true, Instant::now());
                    let (deck, tx) = (deck.clone(), msg_tx.clone());
                    std::thread::spawn(move || {
                        let lines = host_logs(&deck, &host, &name);
                        let _ = tx.send(Msg::RemoteLogs { host, name, lines });
                    });
                }
            } else if last_log.elapsed() >= LOG_POLL {
                last_log = Instant::now();
                match app.selected().map(|r| r.name.clone()) {
                    Some(name) => {
                        let path = deck.log_for(&name);
                        app.logs = tail_lines(&path, 500);
                        app.log_path = Some(path);
                    }
                    None => {
                        app.logs.clear();
                        app.log_path = None;
                    }
                }
            }
            terminal.draw(|f| view::draw(f, &app))?;
            if !event::poll(Duration::from_millis(100))? {
                continue;
            }
            let k = match event::read()? {
                Event::Key(k) => k,
                Event::Mouse(m) => {
                    handle_mouse(&mut app, m);
                    continue;
                }
                _ => continue,
            };
            let action = app.on_key(k);
            let (name, job): (String, Job) = match action {
                Action::None | Action::Quit => continue,
                Action::Refresh => {
                    app.notify("re-probing engines…", Level::Ok);
                    let _ = work_tx.send(Work::Refresh { inventory: true });
                    continue;
                }
                Action::ToggleGuard => {
                    let on = !app.safeagents;
                    app.safeagents = on;
                    app.notify(format!("safeagents guard {}…", if on { "on" } else { "off" }), Level::Ok);
                    spawn_job(&deck, &msg_tx, &work_tx, "safeagents".into(), move |d| {
                        crate::safeagents::set_enabled(&d.paths, &d.cfg, on)
                    });
                    continue;
                }
                Action::SaveTheme(slug) => {
                    let title = app.theme().title;
                    match crate::config::Config::save_theme(&deck.paths, Some(&slug)) {
                        Ok(_) if opts.theme.is_some() => app.notify(
                            format!("theme: {title} · saved (--theme / LMDECK_THEME still wins at start)"),
                            Level::Warn,
                        ),
                        Ok(_) => app.notify(format!("theme: {title} · saved"), Level::Ok),
                        Err(e) => app.notify(format!("theme: {title} · not saved: {e:#}"), Level::Fail),
                    }
                    continue;
                }
                Action::PlanRunOn(reference) => {
                    let (deck, tx) = (deck.clone(), msg_tx.clone());
                    std::thread::spawn(move || {
                        let rows = plan_rows(&deck, &reference);
                        let _ = tx.send(Msg::Plans { reference, rows });
                    });
                    continue;
                }
                Action::LogsOn { .. } => {
                    last_remote = Instant::now() - REFRESH;
                    continue;
                }
                Action::StartOn { reference, host, only } => {
                    let name = app.selected().map(|r| r.name.clone()).unwrap_or_else(|| reference.clone());
                    app.notify(format!("starting {name} on {host}…"), Level::Ok);
                    spawn_job(&deck, &msg_tx, &work_tx, name, move |d| {
                        crate::placement::start_on(d, &reference, &host, only, false, false)
                    });
                    continue;
                }
                Action::StopOn { host, name } => {
                    app.notify(format!("stopping {name} on {host}…"), Level::Ok);
                    spawn_job(&deck, &msg_tx, &work_tx, name.clone(), move |d| stop_on(d, &host, &name));
                    continue;
                }
                Action::Start(r) => (r.clone(), Box::new(move |d| crate::placement::start_auto(d, &r, false, false))),
                Action::Switch(r) => (r.clone(), Box::new(move |d| crate::placement::start_auto(d, &r, true, false))),
                Action::Stop(r) => (r.clone(), Box::new(move |d| d.stop(&r))),
                Action::Pull(r) => (r.clone(), Box::new(move |d| d.pull(&r, false))),
                Action::Update(r) => (r.clone(), Box::new(move |d| d.pull(&r, true))),
            };
            let name = app.selected().map(|r| r.name.clone()).unwrap_or(name);
            spawn_job(&deck, &msg_tx, &work_tx, name, job);
        }
        Ok(())
    })();
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

/// Runs an action on its own thread; reports back and asks for a refresh.
fn spawn_job(
    deck: &Arc<Deck>,
    tx: &mpsc::Sender<Msg>,
    work: &mpsc::Sender<Work>,
    name: String,
    job: impl FnOnce(&Deck) -> Result<String> + Send + 'static,
) {
    let (deck, tx, work) = (deck.clone(), tx.clone(), work.clone());
    std::thread::spawn(move || {
        let result = job(&deck).map_err(|e| format!("{e:#}"));
        let _ = tx.send(Msg::Done { name, result });
        let _ = work.send(Work::Refresh { inventory: false });
    });
}

/// The inner rect of the logs pane in the current body area, if any.
fn logs_inner(app: &App) -> Option<Rect> {
    let (w, h) = crossterm::terminal::size().unwrap_or((0, 0));
    if w == 0 || h == 0 {
        return None;
    }
    let area = Rect::new(0, 0, w, h);
    let [_, body, _] = Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(area);
    view::logs_text_area(app, body)
}

/// Handles a mouse event: scrolls, or selects/copies the logs pane.
fn handle_mouse(app: &mut App, m: crossterm::event::MouseEvent) {
    match m.kind {
        MouseEventKind::ScrollUp => app.scroll(true),
        MouseEventKind::ScrollDown => app.scroll(false),
        MouseEventKind::Down(MouseButton::Left) if app.mode == Mode::Normal => {
            let Some(inner) = logs_inner(app) else {
                app.clear_selection();
                return;
            };
            if inner.contains(ratatui::layout::Position::new(m.column, m.row)) {
                app.start_selection(inner, m.column, m.row);
            } else {
                app.clear_selection();
            }
        }
        MouseEventKind::Drag(MouseButton::Left) if app.mode == Mode::Normal => {
            if let Some(inner) = logs_inner(app) {
                app.extend_selection(inner, m.column, m.row);
            }
        }
        MouseEventKind::Up(MouseButton::Left) if app.mode == Mode::Normal => {
            if let Some(inner) = logs_inner(app) {
                if let Some(text) = app.selected_log_text(inner.height as usize) {
                    copy_to_clipboard(&text);
                    let n = text.lines().count();
                    app.notify(format!("copied {n} line{} to clipboard", if n == 1 { "" } else { "s" }), Level::Ok);
                }
            }
        }
        _ => {}
    }
}

/// Writes `text` to the terminal's clipboard as an OSC 52 sequence.
fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(osc52(text).as_bytes());
    let _ = out.flush();
}

/// The OSC 52 escape sequence that puts `text` on the terminal's clipboard.
fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes()))
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let a = chunk[0] as u32;
        let b = chunk.get(1).copied().unwrap_or(0) as u32;
        let c = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (a << 16) | (b << 8) | c;
        out.push(T[(n >> 18) as usize & 0x3f] as char);
        out.push(T[(n >> 12) as usize & 0x3f] as char);
        out.push(if chunk.len() > 1 { T[(n >> 6) as usize & 0x3f] as char } else { '=' });
        out.push(if chunk.len() > 2 { T[n as usize & 0x3f] as char } else { '=' });
    }
    out
}

/// Renders one frame of `app` off-screen.
pub fn render(app: &App, width: u16, height: u16) -> Buffer {
    let mut term = ratatui::Terminal::new(TestBackend::new(width, height)).expect("test backend");
    term.draw(|f| view::draw(f, app)).expect("draw");
    term.backend().buffer().clone()
}

/// One frame of the live deck, for screenshots (`lmdeck tui --render-html`).
pub fn render_snapshot(deck: &Deck, opts: &Options, width: u16, height: u16, tab: Tab) -> Result<Buffer> {
    let mut app = initial_app(opts, deck)?;
    app.tab = tab;
    app.update_available = crate::selfupdate::latest_if_newer(&deck.paths, env!("CARGO_PKG_VERSION"), false);
    if let Some(v) = &app.update_available {
        app.notify(update_toast(v), Level::Ok);
    }
    app.set_snapshot(deck.snapshot(false));
    let views = snapshot_once(&deck.paths, true);
    app.set_hosts(views.clone());
    if let Some(want) = &opts.select {
        if let Some(i) = app.visible().iter().position(|r| r.name == *want || r.reference == *want) {
            app.cursor = i;
        }
    }
    if let Some(want) = &opts.host {
        if let Some(i) = app.hosts.iter().position(|h| h.name == *want) {
            app.host_cursor = i;
        }
    }
    if tab == Tab::Topology {
        app.topology = Some(crate::topology::build(&deck.paths, &deck.cfg, &views, true));
    }
    if opts.run_on {
        if let Some(r) = app.selected() {
            let (reference, name) = (r.reference.clone(), r.name.clone());
            let rows = plan_rows(deck, &reference);
            app.run_on = Some(app::RunOn { reference: reference.clone(), name, rows: vec![], cursor: 0 });
            app.mode = Mode::RunOn;
            app.set_plans(&reference, rows);
        }
    }
    if let Some(name) = app.selected().map(|r| r.name.clone()) {
        let path = deck.log_for(&name);
        app.logs = tail_lines(&path, 500);
        app.log_path = Some(path);
    }
    Ok(render(&app, width, height))
}

/// Plain text of a buffer (one line per row, trailing spaces trimmed).
pub fn buffer_text(buf: &Buffer) -> String {
    let a = buf.area;
    let mut out = String::new();
    for y in 0..a.height {
        let mut line = String::new();
        for x in 0..a.width {
            line.push_str(buf[(x, y)].symbol());
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn css(c: Color, default: &str) -> String {
    match c {
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Reset => default.to_string(),
        other => {
            let (r, g, b) = match other {
                Color::Black => (0, 0, 0),
                Color::Red => (205, 49, 49),
                Color::Green => (13, 188, 121),
                Color::Yellow => (229, 229, 16),
                Color::Blue => (36, 114, 200),
                Color::Magenta => (188, 63, 188),
                Color::Cyan => (17, 168, 205),
                Color::Gray => (204, 204, 204),
                Color::DarkGray => (118, 118, 118),
                _ => (229, 229, 229),
            };
            format!("#{r:02x}{g:02x}{b:02x}")
        }
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Escapes a run of cells, pinning symbols the monospace font may lack (they
/// fall back to a proportional font) to exactly their cell width.
fn pinned(run: &str) -> String {
    use unicode_width::UnicodeWidthChar;
    let mut out = String::new();
    for ch in run.chars() {
        let plain = ch.is_ascii() || ('\u{2500}'..='\u{259f}').contains(&ch) || ('\u{a0}'..='\u{17f}').contains(&ch);
        let esc = html_escape(&ch.to_string());
        if plain {
            out.push_str(&esc);
        } else {
            let w = ch.width().unwrap_or(1).max(1);
            out.push_str(&format!("<i style=\"width:{w}ch\">{esc}</i>"));
        }
    }
    out
}

/// A buffer as a standalone HTML page (monospace grid, true colours), used to
/// turn TUI frames into screenshots with a headless browser.
pub fn buffer_html(buf: &Buffer, title: &str) -> String {
    let a = buf.area;
    let mut body = String::new();
    for y in 0..a.height {
        let mut run_style: Option<(String, String, bool, bool)> = None;
        let mut run = String::new();
        let flush = |body: &mut String, st: &Option<(String, String, bool, bool)>, run: &mut String| {
            if let Some((fg, bg, bold, ul)) = st {
                body.push_str(&format!(
                    "<span style=\"color:{fg};background:{bg}{}{}\">{}</span>",
                    if *bold { ";font-weight:700" } else { "" },
                    if *ul { ";text-decoration:underline" } else { "" },
                    pinned(run)
                ));
            }
            run.clear();
        };
        for x in 0..a.width {
            let c = &buf[(x, y)];
            let st = (
                css(c.fg, "#d4d4d4"),
                css(c.bg, "#18181e"),
                c.modifier.contains(Modifier::BOLD),
                c.modifier.contains(Modifier::UNDERLINED),
            );
            if run_style.as_ref() != Some(&st) {
                flush(&mut body, &run_style, &mut run);
                run_style = Some(st);
            }
            run.push_str(c.symbol());
        }
        flush(&mut body, &run_style, &mut run);
        body.push('\n');
    }
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{}</title><style>\
         html,body{{margin:0;background:#0d0d10}}\
         pre{{margin:0;padding:18px;font:14px/16px 'DejaVu Sans Mono','JetBrains Mono',monospace;\
         display:inline-block;border-radius:10px}}\
         i{{display:inline-block;font-style:normal;overflow:hidden;vertical-align:top;text-align:center}}</style></head><body><pre>{body}</pre></body></html>",
        html_escape(title)
    )
}

#[cfg(test)]
mod tests;

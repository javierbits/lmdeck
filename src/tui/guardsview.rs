//! Guards tab: the tool calls safeagents kept because it did not simply pass
//! them, with lmdeck's attribution — which model, which lane (model server)
//! and which harnesses dial that lane — plus the full arguments and the end of
//! the conversation it came from. Reads only [`crate::safeagents::Call`]s
//! refreshed off-thread; drawing never touches the journals.

use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Cell, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;

use crate::safeagents::Call;
use crate::tui::app::App;
use crate::tui::view::{panel, title};
use crate::usage;
use crate::util::{human_duration, now_secs};

/// How many trailing conversation lines the detail pane shows.
const TASK_TAIL: usize = 14;

pub fn draw_guards(f: &mut Frame, app: &App, area: Rect) {
    let t = app.theme();
    if app.guards.is_empty() {
        let msg = if app.safeagents {
            "no flagged calls yet — safeagents journals only the calls it did not simply pass"
        } else {
            "safeagents is off — `lmdeck safeagents on` puts a guard in front of every served model"
        };
        f.render_widget(Paragraph::new(Span::styled(msg, Style::new().fg(t.muted))).alignment(Alignment::Center), area);
        return;
    }
    if area.width < 70 {
        f.render_widget(
            Paragraph::new(Span::styled("the guard journal needs a wider terminal", Style::new().fg(t.muted)))
                .alignment(Alignment::Center),
            area,
        );
        return;
    }
    let [list, detail] = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(area);
    draw_list(f, app, list);
    draw_detail(f, app, detail);
}

fn verdict_color(verdict: &str, t: &crate::tui::theme::Theme) -> Color {
    match verdict {
        "blocked" => t.err,
        "flagged" | "suspicious" => t.warn,
        _ => t.info,
    }
}

fn clock(time: f64) -> String {
    let secs = time.max(0.0) as u64;
    let (day, hour, minute) = usage::local_parts(secs);
    format!("{} {hour:02}:{minute:02}", &usage::date_key(day)[5..])
}

fn lane_label(c: &Call) -> String {
    match (&c.upstream, c.lane) {
        (Some(up), Some(port)) => format!("{port} → {}", up.trim_start_matches("http://")),
        (None, Some(port)) => format!(":{port}"),
        _ => "shared journal".to_string(),
    }
}

fn draw_list(f: &mut Frame, app: &App, area: Rect) {
    let t = app.theme();
    let now = now_secs();
    let rows: Vec<Row> = app
        .guards
        .iter()
        .map(|c| {
            let age = human_duration(now.saturating_sub(c.time.max(0.0) as u64));
            Row::new(vec![
                Cell::from(Span::styled(clock(c.time), Style::new().fg(t.dim))),
                Cell::from(Span::styled(
                    c.verdict.to_uppercase(),
                    Style::new().fg(verdict_color(&c.verdict, t)).add_modifier(Modifier::BOLD),
                )),
                Cell::from(Span::styled(
                    if c.tool.is_empty() { "-".to_string() } else { c.tool.clone() },
                    Style::new().fg(t.fg),
                )),
                Cell::from(Span::styled(short_model(c), Style::new().fg(t.muted))),
                Cell::from(Span::styled(age, Style::new().fg(t.dim))),
            ])
        })
        .collect();
    let block = panel(
        title(
            "⚑",
            "Guards",
            Some(format!(
                "{} call(s) · {} · {}",
                app.guards.len(),
                if app.safeagents { "guarding" } else { "off" },
                "safeagents"
            )),
            t,
        ),
        t,
        true,
    );
    let table = Table::new(
        rows,
        [
            Constraint::Length(12),
            Constraint::Length(10),
            Constraint::Length(7),
            Constraint::Min(10),
            Constraint::Length(7),
        ],
    )
    .header(Row::new(vec!["when", "verdict", "tool", "model · lane", "age"]).style(Style::new().fg(t.dim)))
    .block(block)
    .column_spacing(1)
    .row_highlight_style(Style::new().bg(t.selected_bg).add_modifier(Modifier::BOLD))
    .highlight_symbol("▸ ");
    let mut state = TableState::default();
    if !app.guards.is_empty() {
        state.select(Some(app.guards_cursor.min(app.guards.len() - 1)));
    }
    f.render_stateful_widget(table, area, &mut state);
}

fn short_model(c: &Call) -> String {
    let model = c.model.as_deref().unwrap_or("-");
    let model = if model.chars().count() > 26 {
        format!("{}…", model.chars().take(25).collect::<String>())
    } else {
        model.to_string()
    };
    format!("{model} · {}", lane_label(c))
}

fn draw_detail(f: &mut Frame, app: &App, area: Rect) {
    let t = app.theme();
    let Some(c) = app.guards.get(app.guards_cursor) else { return };
    let label = format!("#{} · {}", c.id, clock(c.time));
    let block = panel(title("⌘", "Call", Some(label), t), t, true);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let kv = |k: &str, v: String| {
        Line::from(vec![
            Span::styled(format!("{k:<10}"), Style::new().fg(t.dim)),
            Span::styled(v, Style::new().fg(t.fg)),
        ])
    };
    let mut lines: Vec<Line> = vec![
        kv("verdict", c.verdict.to_uppercase()),
        kv("tool", if c.tool.is_empty() { "-".to_string() } else { c.tool.clone() }),
        kv("model", c.model.clone().unwrap_or_else(|| "-".to_string())),
        kv("lane", lane_label(c)),
        kv(
            "dialed by",
            if c.clients.is_empty() {
                "no harness config points here (a hand-run proxy?)".to_string()
            } else {
                c.clients.join(", ")
            },
        ),
    ];
    if let Some(reason) = &c.reason {
        lines.push(kv("reason", reason.clone()));
    }
    for s in &c.signals {
        let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("signal");
        let severity = s.get("severity").and_then(|v| v.as_str()).unwrap_or("");
        let title_ = s.get("title").and_then(|v| v.as_str()).unwrap_or("");
        lines.push(kv("signal", format!("{id} ({severity}) {title_}")));
    }
    if !c.judge.is_null() {
        let judge = serde_json::to_string(&c.judge).unwrap_or_default();
        lines.push(kv("judge", judge.chars().take(200).collect()));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled("arguments", Style::new().fg(t.accent).add_modifier(Modifier::BOLD))));
    let args = match &c.arguments {
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    for line in args.lines().take(TASK_TAIL * 3) {
        lines.push(Line::from(Span::styled(line.to_string(), Style::new().fg(t.muted))));
    }
    let task: Vec<&str> = c.task.lines().filter(|l| !l.trim().is_empty()).collect();
    if !task.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "conversation (end)",
            Style::new().fg(t.accent).add_modifier(Modifier::BOLD),
        )));
        for line in task.iter().rev().take(TASK_TAIL).rev() {
            lines.push(Line::from(Span::styled(line.chars().take(200).collect::<String>(), Style::new().fg(t.dim))));
        }
    }
    f.render_widget(Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }), inner);
}

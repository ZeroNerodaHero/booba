use std::path::Path;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect, Size};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::merge::MergeStrategy;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};
use ratatui_image::sliced::{SignedPosition, SlicedImage};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::{App, Pane, nz};
use super::pictures::{Picture, Pictures};
use super::settings::{FIELDS, Field, Settings};
use crate::proto::{AgentView, ClientMsg, Kind, Msg, ObjectiveView, Role, Status, now_ms};

/// What a click on a bar chip or popup row does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Click {
    Focus(Pane),
    Objective(u32),
    Settings,
    Help,
    SettingsRow(usize),
    SettingsChange(usize, i16),
    /// Inside a popup: keeps the click from reaching the pane underneath.
    Nothing,
}

pub struct Areas {
    pub main: Rect,
    pub term: Rect,
    pub tasks: Rect,
    pub objectives: Rect,
    pub center: Rect,
    pub meta: Rect,
    pub status: Rect,
    pub keys: Option<Rect>,
}

impl Areas {
    pub fn rect(&self, pane: Pane) -> Rect {
        match pane {
            Pane::Terminal => self.term,
            Pane::Tasks => self.tasks,
            Pane::Objectives => self.objectives,
            Pane::Center => self.center,
            Pane::Meta => self.meta,
        }
    }
}

pub fn layout(area: Rect, s: &Settings) -> Areas {
    let bars = if s.key_bar { 2 } else { 1 };
    let [main, bottom] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(bars)]).areas(area);
    let (status, keys) = if s.key_bar {
        let [status, keys] = Layout::vertical([Constraint::Length(1); 2]).areas(bottom);
        (status, Some(keys))
    } else {
        (bottom, None)
    };
    let center_width = 100 - s.side_width - s.objectives_width - s.master_width;
    let mut widths = [
        s.side_width,
        s.objectives_width,
        center_width,
        s.master_width,
    ];
    if s.master_left {
        widths.reverse();
    }
    let mut columns: [Rect; 4] = Layout::horizontal(widths.map(Constraint::Fill))
        .spacing(-1)
        .areas(main);
    if s.master_left {
        columns.reverse();
    }
    let [side, objectives, center, meta] = columns;
    let (term_h, tasks_h) = (s.term_height, 100 - s.term_height);
    let heights = if s.term_bottom {
        [tasks_h, term_h]
    } else {
        [term_h, tasks_h]
    };
    let [upper, lower] = Layout::vertical(heights.map(Constraint::Fill))
        .spacing(-1)
        .areas(side);
    let (term, tasks) = if s.term_bottom {
        (lower, upper)
    } else {
        (upper, lower)
    };
    Areas {
        main,
        term,
        tasks,
        objectives,
        center,
        meta,
        status,
        keys,
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    app.area = f.area();
    app.hits.clear();
    if f.area().width < 60 || f.area().height < 12 {
        f.render_widget(Paragraph::new("booba needs at least 60x12"), f.area());
        return;
    }
    let areas = layout(f.area(), &app.settings);
    let panes: Vec<(Pane, Rect)> = if app.zoomed {
        vec![(app.focus, areas.main)]
    } else {
        let mut panes: Vec<_> = [
            Pane::Terminal,
            Pane::Tasks,
            Pane::Objectives,
            Pane::Center,
            Pane::Meta,
        ]
        .into_iter()
        .filter(|&p| p != app.focus)
        .collect();
        panes.push(app.focus);
        panes.into_iter().map(|p| (p, areas.rect(p))).collect()
    };

    // Borders first (focused pane last so its heavy green edges win), then titles, so a shared
    // edge never paints over a neighbour's title.
    for &(pane, rect) in &panes {
        let block = Block::bordered().merge_borders(MergeStrategy::Exact);
        let block = if pane == app.focus {
            block
                .border_type(BorderType::Thick)
                .border_style(Style::new().fg(Color::Green))
        } else {
            block.border_style(Style::new().fg(Color::DarkGray))
        };
        f.render_widget(block, rect);
    }
    for &(pane, rect) in &panes {
        let inner = rect.inner(Margin::new(1, 1));
        let focused = pane == app.focus;
        match pane {
            Pane::Terminal => draw_terminal(f, app, inner, focused),
            Pane::Tasks => draw_tasks(f, app, inner, focused),
            Pane::Objectives => draw_objectives(f, app, inner, focused),
            Pane::Center => draw_center(f, app, inner, focused),
            Pane::Meta => draw_meta(f, app, inner, focused),
        }
        if !focused {
            f.buffer_mut()
                .set_style(inner, Style::new().add_modifier(Modifier::DIM));
        }
    }
    for &(pane, rect) in &panes {
        let title = pane_title(app, pane, pane == app.focus);
        let area = Rect {
            x: rect.x + 2,
            y: rect.y,
            width: rect.width.saturating_sub(4),
            height: 1,
        };
        f.render_widget(title, area);
    }

    draw_status(f, app, areas.status);
    if let Some(keys) = areas.keys {
        draw_keybar(f, app, keys);
    }
    if let Some(sel) = app.settings_open {
        draw_settings(f, app, sel, areas.main);
    }
    if app.help {
        draw_help(f, app);
    }
}

/// What an agent or objective is up to, in the person's words.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Doing {
    Working,
    NeedsYou,
    Idle,
    Done,
    Error,
}

impl Doing {
    fn label(self) -> &'static str {
        match self {
            Doing::Working => "working",
            Doing::NeedsYou => "needs you",
            Doing::Idle => "idle",
            Doing::Done => "done",
            Doing::Error => "error",
        }
    }

    fn color(self) -> Color {
        match self {
            Doing::Working => Color::Yellow,
            Doing::NeedsYou => Color::Magenta,
            Doing::Idle => Color::DarkGray,
            Doing::Done => Color::Green,
            Doing::Error => Color::Red,
        }
    }
}

/// With when it started, for states worth a clock.
fn agent_state(a: &AgentView) -> (Doing, Option<i64>) {
    let doing = match a.status {
        Status::Run => Doing::Working,
        Status::Ask => Doing::NeedsYou,
        // A master that ended its turn is waiting for an answer.
        Status::Idle if a.role == Role::Master => Doing::NeedsYou,
        Status::Idle => Doing::Idle,
        Status::Done => Doing::Done,
        Status::Error => Doing::Error,
    };
    let clock = matches!(doing, Doing::Working | Doing::NeedsYou);
    (doing, clock.then_some(a.since))
}

/// An approval anywhere under the objective comes first, then anything still working, then its master.
fn objective_state(app: &App, o: &ObjectiveView) -> (Doing, Option<i64>) {
    let team: Vec<&AgentView> = app
        .agents
        .iter()
        .filter(|a| a.id == o.master || a.parent.as_deref() == Some(o.master.as_str()))
        .collect();
    for status in [Status::Ask, Status::Run] {
        if let Some(a) = team
            .iter()
            .filter(|a| a.status == status)
            .min_by_key(|a| a.since)
        {
            return agent_state(a);
        }
    }
    match team.iter().find(|a| a.id == o.master) {
        Some(master) => agent_state(master),
        None if o.done => (Doing::Done, None),
        None => (Doing::Working, None),
    }
}

/// Fixed width, so states line up down a list.
const STATE_WIDTH: usize = 13;

fn state_spans((doing, since): (Doing, Option<i64>)) -> [Span<'static>; 2] {
    let clock = since.map(elapsed).unwrap_or_default();
    [
        Span::styled(
            format!("{:<9}", doing.label()),
            Style::new().fg(doing.color()),
        ),
        Span::styled(format!(" {clock:>3}"), Style::new().fg(Color::DarkGray)),
    ]
}

fn elapsed(since_ms: i64) -> String {
    let s = ((now_ms() - since_ms).max(0) / 1000) as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        _ => format!("{}h", s / 3600),
    }
}

fn pane_title(app: &App, pane: Pane, focused: bool) -> Line<'static> {
    let name_style = if focused {
        Style::new().fg(Color::Green).add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    let dim = Style::new().fg(Color::DarkGray);
    let sep = Span::styled(" · ", dim);
    let mut spans = vec![Span::raw(" ")];
    match pane {
        Pane::Terminal => match app.current_term() {
            Some(t) => {
                spans.push(Span::styled(format!("term:{}", t.view.name), name_style));
                spans.push(sep.clone());
                spans.push(Span::styled(t.view.program.clone(), dim));
                spans.push(sep.clone());
                if t.view.agent_write {
                    spans.push(Span::styled("agents rw", Style::new().fg(Color::Yellow)));
                } else {
                    spans.push(Span::styled("agents ro", dim));
                }
                if app.terms.len() > 1 {
                    spans.push(sep.clone());
                    spans.push(Span::styled(
                        format!("{}/{}", app.term + 1, app.terms.len()),
                        dim,
                    ));
                }
                let scrolled = t.parser.screen().scrollback();
                if scrolled > 0 {
                    spans.push(sep.clone());
                    spans.push(Span::styled(
                        format!("scroll +{scrolled}"),
                        Style::new().fg(Color::Cyan),
                    ));
                }
                if t.view.exited {
                    spans.push(sep.clone());
                    spans.push(Span::styled("exited", Style::new().fg(Color::Red)));
                }
            }
            None => spans.push(Span::styled("term", name_style)),
        },
        Pane::Tasks => {
            spans.push(Span::styled("tasks", name_style));
            if let Some(i) = app.picked() {
                spans.push(sep.clone());
                spans.push(Span::styled(app.objectives[i].title.clone(), dim));
            }
        }
        Pane::Objectives => spans.push(Span::styled("objectives", name_style)),
        Pane::Center => match app.center.as_deref().and_then(|id| app.agent(id)) {
            Some(agent) => {
                let kind = if agent.role == Role::Worker {
                    "task"
                } else {
                    "master"
                };
                spans.push(Span::styled(format!("{kind}:{}", agent.label), name_style));
                if agent.role == Role::Worker
                    && let Some(master) = app.master_of(&agent.id)
                {
                    spans.push(sep.clone());
                    spans.push(Span::styled(format!("under {master}"), dim));
                }
                if agent.role == Role::Master
                    && let Some(folder) = folder_label(&app.root, &agent.cwd)
                {
                    spans.push(sep.clone());
                    spans.push(Span::styled(folder, dim));
                }
                let (doing, since) = agent_state(agent);
                spans.push(sep.clone());
                spans.push(Span::styled(doing.label(), Style::new().fg(doing.color())));
                if let Some(since) = since {
                    spans.push(Span::styled(format!(" {}", elapsed(since)), dim));
                }
                if agent.queued > 0 {
                    spans.push(sep.clone());
                    spans.push(Span::styled(format!("{} queued", agent.queued), dim));
                }
            }
            None => spans.push(Span::styled("master", name_style)),
        },
        Pane::Meta => {
            spans.push(Span::styled("meta", name_style));
            spans.push(sep.clone());
            spans.push(Span::styled("prompt master", dim));
            if let Some(meta) = app.agent("meta")
                && meta.status != Status::Idle
            {
                let doing = agent_state(meta).0;
                spans.push(sep.clone());
                spans.push(Span::styled(doing.label(), Style::new().fg(doing.color())));
            }
        }
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

/// Where an agent works, when that isn't the workspace itself.
fn folder_label(root: &str, cwd: &str) -> Option<String> {
    if cwd.is_empty() || cwd == root {
        return None;
    }
    if let Some(inside) = cwd
        .strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('/'))
    {
        return Some(inside.to_string());
    }
    let home = std::env::var("HOME").unwrap_or_default();
    Some(match cwd.strip_prefix(home.as_str()) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => cwd.to_string(),
    })
}

fn to_color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn draw_terminal(f: &mut Frame, app: &mut App, inner: Rect, focused: bool) {
    let Some(t) = app.terms.get_mut(app.term) else {
        let hint = Paragraph::new(vec![
            Line::styled("no shared terminal", Style::new().fg(Color::DarkGray)),
            Line::styled(
                "C-b : then  term <name> [command]",
                Style::new().fg(Color::DarkGray),
            ),
        ]);
        f.render_widget(hint, inner);
        return;
    };
    if !t.view.exited
        && (t.view.rows, t.view.cols) != (inner.height, inner.width)
        && inner.height > 0
        && inner.width > 0
    {
        t.view.rows = inner.height;
        t.view.cols = inner.width;
        t.parser.set_size(nz(inner.height), nz(inner.width));
        let name = t.view.name.clone();
        app.send(ClientMsg::TermResize {
            name,
            rows: inner.height,
            cols: inner.width,
        });
    }
    let Some(t) = app.terms.get(app.term) else {
        return;
    };
    let screen = t.parser.screen();
    let buf = f.buffer_mut();
    for row in 0..inner.height {
        for col in 0..inner.width {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let mut style = Style::new()
                .fg(to_color(cell.fgcolor()))
                .bg(to_color(cell.bgcolor()));
            for (on, modifier) in [
                (cell.bold(), Modifier::BOLD),
                (cell.dim(), Modifier::DIM),
                (cell.italic(), Modifier::ITALIC),
                (cell.underline(), Modifier::UNDERLINED),
                (cell.inverse(), Modifier::REVERSED),
            ] {
                if on {
                    style = style.add_modifier(modifier);
                }
            }
            let out = &mut buf[(inner.x + col, inner.y + row)];
            out.set_symbol(if cell.has_contents() {
                cell.contents()
            } else {
                " "
            });
            out.set_style(style);
        }
    }
    if focused && !screen.hide_cursor() && screen.scrollback() == 0 {
        let (row, col) = screen.cursor_position();
        if row < inner.height && col < inner.width {
            f.set_cursor_position((inner.x + col, inner.y + row));
        }
    }
}

/// The first of `len` rows to show so that row `sel` stays in view when `fits` rows fit.
fn scroll_to(offset: usize, sel: Option<usize>, len: usize, fits: usize) -> usize {
    let offset = match sel {
        Some(sel) if sel < offset => sel,
        Some(sel) if sel >= offset + fits => sel + 1 - fits,
        _ => offset,
    };
    offset.min(len.saturating_sub(fits))
}

fn draw_tasks(f: &mut Frame, app: &mut App, inner: Rect, focused: bool) {
    let rows = app.task_rows();
    let dim = Style::new().fg(Color::DarkGray);
    if rows.is_empty() {
        let lines = if app.picked().is_some() {
            vec![
                Line::styled("no tasks yet", dim),
                Line::styled("its master's subagents show up here", dim),
            ]
        } else {
            vec![Line::styled("pick an objective to see its tasks", dim)]
        };
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
        return;
    }
    let height = inner.height as usize;
    let sel = rows.iter().position(|id| *id == app.tasks_sel);
    app.tasks_offset = scroll_to(app.tasks_offset, sel, rows.len(), height);
    let room = (inner.width as usize).saturating_sub(STATE_WIDTH + 1);
    for (i, id) in rows.iter().enumerate().skip(app.tasks_offset).take(height) {
        let Some(agent) = app.agent(id) else {
            continue;
        };
        let (doing, since) = agent_state(agent);
        let label = truncate(&agent.label, room);
        let pad = room.saturating_sub(label.width());
        let label_style = if app.center.as_deref() == Some(id.as_str()) {
            Style::new().add_modifier(Modifier::BOLD)
        } else if doing == Doing::Done {
            dim
        } else {
            Style::new()
        };
        let mut spans = vec![
            Span::styled(label, label_style),
            Span::raw(" ".repeat(pad + 1)),
        ];
        spans.extend(state_spans((doing, since)));
        let mut line = Line::from(spans);
        if focused && *id == app.tasks_sel {
            line = line.style(Style::new().add_modifier(Modifier::REVERSED));
        }
        let y = inner.y + (i - app.tasks_offset) as u16;
        f.render_widget(
            line,
            Rect {
                y,
                height: 1,
                ..inner
            },
        );
    }
}

/// Screen rows per objective: its title, then what it's doing.
pub const OBJECTIVE_ROWS: usize = 2;

fn draw_objectives(f: &mut Frame, app: &mut App, inner: Rect, focused: bool) {
    let dim = Style::new().fg(Color::DarkGray);
    if app.objectives.is_empty() {
        let lines = vec![
            Line::styled("no objectives yet", dim),
            Line::styled("tell meta what you want", dim),
        ];
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
        return;
    }
    let fits = (inner.height as usize / OBJECTIVE_ROWS).max(1);
    let picked = app.picked();
    app.objectives_offset = scroll_to(app.objectives_offset, picked, app.objectives.len(), fits);
    let width = inner.width as usize;
    for (i, o) in app
        .objectives
        .iter()
        .enumerate()
        .skip(app.objectives_offset)
        .take(fits)
    {
        let (doing, since) = objective_state(app, o);
        let title_style = if picked == Some(i) {
            Style::new().add_modifier(Modifier::BOLD)
        } else if doing == Doing::Done {
            dim
        } else {
            Style::new()
        };
        let mut status = vec![
            Span::raw("  "),
            Span::styled(doing.label(), Style::new().fg(doing.color())),
        ];
        if let Some(since) = since {
            status.push(Span::styled(format!(" {}", elapsed(since)), dim));
        }
        if let Some(folder) = app
            .agent(&o.master)
            .and_then(|m| folder_label(&app.root, &m.cwd))
        {
            status.push(Span::styled(format!(" · {folder}"), dim));
        }
        let lines = [
            Line::styled(
                truncate(&format!("{} {}", o.number, o.title), width),
                title_style,
            ),
            Line::from(status),
        ];
        let top = inner.y + ((i - app.objectives_offset) * OBJECTIVE_ROWS) as u16;
        for (row, mut line) in lines.into_iter().enumerate() {
            let y = top + row as u16;
            if y >= inner.bottom() {
                break;
            }
            if focused && picked == Some(i) {
                line = line.patch_style(Style::new().add_modifier(Modifier::REVERSED));
            }
            f.render_widget(
                line,
                Rect {
                    y,
                    height: 1,
                    ..inner
                },
            );
        }
    }
}

fn draw_center(f: &mut Frame, app: &mut App, inner: Rect, focused: bool) {
    let Some(id) = app.center.clone().filter(|id| app.agent(id).is_some()) else {
        let side = if app.settings.master_left {
            "left"
        } else {
            "right"
        };
        let dim = Style::new().fg(Color::DarkGray);
        let lines = vec![
            Line::styled(
                "No objectives yet.",
                Style::new().add_modifier(Modifier::BOLD),
            ),
            Line::default(),
            Line::styled(
                format!(
                    "Tell meta what you want in the {side} pane. It starts a master agent for \
                     each objective, and the objective you pick shows its master here."
                ),
                dim,
            ),
        ];
        f.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: true }),
            inner.inner(Margin::new(1, 1)),
        );
        return;
    };
    let Some(agent) = app.agent(&id) else { return };
    let hint = (agent.role == Role::Worker).then(|| {
        let master = app.master_of(&id).unwrap_or_default();
        let n = app.objective_number(&master).unwrap_or(0);
        format!("read-only: subagents take orders from {master} (C-b {n})")
    });
    let placeholder = format!("talk to {}", agent.label);
    draw_conversation(f, app, &id, inner, focused, &placeholder, hint);
}

fn draw_meta(f: &mut Frame, app: &mut App, inner: Rect, focused: bool) {
    draw_conversation(
        f,
        app,
        "meta",
        inner,
        focused,
        "tell meta what you want",
        None,
    );
}

fn draw_conversation(
    f: &mut Frame,
    app: &mut App,
    id: &str,
    area: Rect,
    focused: bool,
    placeholder: &str,
    hint: Option<String>,
) {
    if area.height < 2 {
        return;
    }
    let attachments = app.attachments.get(id).map_or(&[][..], Vec::as_slice);
    let room = ((area.width as usize).saturating_sub(2) / attachments.len().max(1))
        .saturating_sub(10)
        .clamp(8, 36);
    let chips: Vec<String> = attachments
        .iter()
        .map(|a| format!("[image: {}]", truncate(&a.label(), room)))
        .collect();
    let rows = [
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(u16::from(!chips.is_empty())),
        Constraint::Length(1),
    ];
    let [chat, _, attached, prompt] = Layout::vertical(rows).areas(area);
    if !chips.is_empty() {
        let mut spans = vec![Span::raw("  ")];
        for chip in chips {
            spans.push(Span::styled(
                chip,
                Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw(" "));
        }
        f.render_widget(Line::from(spans), attached);
    }
    let pictures = app
        .settings
        .inline_images
        .then_some((&mut app.pictures, (chat.height * 3 / 5).max(6)));
    let (lines, placed) = render_log(
        app.logs.get(id).map_or(&[][..], Vec::as_slice),
        chat.width as usize,
        pictures,
    );
    let height = chat.height as usize;
    let scroll = app.scrolls.entry(id.to_string()).or_default();
    *scroll = (*scroll).min(lines.len().saturating_sub(height));
    let end = lines.len() - *scroll;
    let start = end.saturating_sub(height);
    for (i, line) in lines[start..end].iter().enumerate() {
        f.render_widget(
            line.clone(),
            Rect {
                y: chat.y + i as u16,
                height: 1,
                ..chat
            },
        );
    }
    for p in placed
        .iter()
        .filter(|p| p.line < end && p.line + p.size.height as usize > start)
    {
        let top = p.line as i16 - start as i16;
        let note = |f: &mut Frame, text: &str| {
            let y = chat.y + top.max(0) as u16;
            let line = Line::styled(
                format!("{:indent$}{text}", "", indent = IMAGE_INDENT as usize),
                Style::new().fg(Color::DarkGray),
            );
            f.render_widget(
                line,
                Rect {
                    y,
                    height: 1,
                    ..chat
                },
            );
        };
        match app.pictures.get(Path::new(&p.path), p.size) {
            Picture::Ready(protocol) => f.render_widget(
                SlicedImage::new(
                    protocol,
                    SignedPosition {
                        x: IMAGE_INDENT as i16,
                        y: top,
                    },
                ),
                chat,
            ),
            Picture::Loading => note(f, "loading image…"),
            Picture::Failed(e) => note(f, &format!("can't show this image: {e}")),
        }
    }

    let width = prompt.width as usize;
    let input = app.inputs.get(id).cloned().unwrap_or_default();
    let empty = app.input_is_empty(id);
    let approval = app.agent(id).and_then(|a| a.approval.clone());
    let line = match (approval, hint) {
        (Some(approval), _) if empty => {
            let keys = "  y allow · n deny";
            let room = width.saturating_sub("approve? ".width() + keys.width());
            Line::from(vec![
                Span::styled(
                    "approve? ",
                    Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    truncate(&approval.summary, room),
                    Style::new().add_modifier(Modifier::BOLD),
                ),
                Span::styled(keys, Style::new().fg(Color::DarkGray)),
            ])
        }
        (_, Some(hint)) => Line::styled(truncate(&hint, width), Style::new().fg(Color::DarkGray)),
        _ if empty && !focused => Line::from(vec![
            Span::styled("❯ ", Style::new().fg(Color::DarkGray)),
            Span::styled(
                truncate(placeholder, width.saturating_sub(2)),
                Style::new().fg(Color::DarkGray),
            ),
        ]),
        _ => {
            let visible = tail(&input.replace('\n', "⏎"), width.saturating_sub(3));
            if focused && 2 + visible.width() < width {
                f.set_cursor_position((prompt.x + 2 + visible.width() as u16, prompt.y));
            }
            Line::from(vec![
                Span::styled(
                    "❯ ",
                    Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
                ),
                Span::raw(visible),
            ])
        }
    };
    f.render_widget(line, prompt);
}

fn group(kind: Kind) -> u8 {
    match kind {
        Kind::You | Kind::From => 0,
        Kind::Agent => 1,
        Kind::Tool | Kind::Note | Kind::Error => 2,
    }
}

const IMAGE_INDENT: u16 = 2;

/// Rows of the rendered log that an image covers.
struct Placement {
    line: usize,
    path: String,
    size: Size,
}

/// `pictures` comes with the most rows one image may take; without it images stay as their captions.
fn render_log(
    log: &[Msg],
    width: usize,
    mut pictures: Option<(&mut Pictures, u16)>,
) -> (Vec<Line<'static>>, Vec<Placement>) {
    let mut out = Vec::new();
    let mut placed = Vec::new();
    for (i, msg) in log.iter().enumerate() {
        if i > 0 && (group(msg.kind) != group(log[i - 1].kind) || msg.kind == Kind::Agent) {
            out.push(Line::default());
        }
        let (prefix, prefix_style, text_style) = match msg.kind {
            Kind::You => (
                "❯ ",
                Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD),
                Style::new().add_modifier(Modifier::BOLD),
            ),
            Kind::From => ("» ", Style::new().fg(Color::Blue), Style::new()),
            Kind::Agent => ("", Style::new(), Style::new()),
            Kind::Tool => (
                "• ",
                Style::new().fg(Color::DarkGray),
                Style::new().fg(Color::DarkGray),
            ),
            Kind::Note => (
                "↳ ",
                Style::new().fg(Color::Cyan),
                Style::new().fg(Color::Cyan),
            ),
            Kind::Error => (
                "✗ ",
                Style::new().fg(Color::Red),
                Style::new().fg(Color::Red),
            ),
        };
        let indent = prefix.width();
        for (j, chunk) in wrap(&msg.text, width.saturating_sub(indent).max(1))
            .into_iter()
            .enumerate()
        {
            let lead = if j == 0 {
                prefix.to_string()
            } else {
                " ".repeat(indent)
            };
            out.push(Line::from(vec![
                Span::styled(lead, prefix_style),
                Span::styled(chunk, text_style),
            ]));
        }
        let Some((pictures, max_rows)) = pictures.as_mut() else {
            continue;
        };
        let max = Size::new((width as u16).saturating_sub(IMAGE_INDENT), *max_rows);
        for path in &msg.images {
            match pictures.size(Path::new(path), max) {
                Ok(size) => {
                    placed.push(Placement {
                        line: out.len(),
                        path: path.clone(),
                        size,
                    });
                    out.resize(out.len() + size.height as usize, Line::default());
                }
                Err(e) => out.push(Line::styled(
                    format!("  can't show this image: {e}"),
                    Style::new().fg(Color::DarkGray),
                )),
            }
        }
    }
    (out, placed)
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        let mut used = 0;
        for word in para.split(' ') {
            let w = word.width();
            if used > 0 && used + 1 + w > width {
                out.push(std::mem::take(&mut line));
                used = 0;
            }
            if used > 0 {
                line.push(' ');
                used += 1;
            }
            if w > width {
                for ch in word.chars() {
                    let cw = ch.width().unwrap_or(0);
                    if used + cw > width {
                        out.push(std::mem::take(&mut line));
                        used = 0;
                    }
                    line.push(ch);
                    used += cw;
                }
            } else {
                line.push_str(word);
                used += w;
            }
        }
        out.push(line);
    }
    out
}

fn truncate(s: &str, room: usize) -> String {
    if s.width() <= room {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w + 1 > room {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn tail(s: &str, room: usize) -> String {
    let mut used = 0;
    let mut chars: Vec<char> = Vec::new();
    for ch in s.chars().rev() {
        let w = ch.width().unwrap_or(0);
        if used + w > room {
            break;
        }
        chars.push(ch);
        used += w;
    }
    chars.into_iter().rev().collect()
}

/// Draws `text` at `x` (clipped at `limit`), advances `x`, and returns the cells it covered.
fn put(f: &mut Frame, x: &mut u16, y: u16, limit: u16, text: &str, style: Style) -> Rect {
    let width = (text.width() as u16).min(limit.saturating_sub(*x));
    let rect = Rect {
        x: *x,
        y,
        width,
        height: 1,
    };
    f.render_widget(Span::styled(text.to_string(), style), rect);
    *x += width;
    rect
}

fn draw_status(f: &mut Frame, app: &mut App, area: Rect) {
    let bar = Style::new().bg(Color::Green).fg(Color::Black);
    if let Some(command) = &app.command {
        let style = Style::new().bg(Color::Yellow).fg(Color::Black);
        let visible = tail(command, (area.width as usize).saturating_sub(3));
        f.render_widget(Paragraph::new(format!(":{visible}")).style(style), area);
        f.set_cursor_position((area.x + 1 + visible.width() as u16, area.y));
        return;
    }
    if let Some((msg, _)) = &app.flash {
        let style = Style::new().bg(Color::Yellow).fg(Color::Black);
        f.render_widget(Paragraph::new(format!(" {msg}")).style(style), area);
        return;
    }
    f.render_widget(Block::new().style(bar), area);

    let term = match app.current_term() {
        Some(t) => format!(
            "\"term:{} agents:{}\" ",
            t.view.name,
            if t.view.agent_write { "rw" } else { "ro" }
        ),
        None => String::new(),
    };
    let clock = chrono::Local::now().format("%H:%M %d-%b-%y");
    let keys = if app.settings.key_bar {
        ""
    } else if app.in_app {
        "⌘H keys  "
    } else {
        "C-b ? keys  "
    };
    let mut right = Vec::new();
    let waiting = app.agents.iter().filter(|a| a.approval.is_some()).count();
    if waiting > 0 {
        let badge = Style::new()
            .bg(Color::Magenta)
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD);
        right.push(Span::styled(
            format!(" {waiting} to approve: C-b y/n "),
            badge,
        ));
        right.push(Span::styled(" ", bar));
    }
    right.push(Span::styled(
        format!("{term}claude:{}  {keys}{clock} ", app.model),
        bar,
    ));
    let right = Line::from(right);
    let limit = area.right().saturating_sub(right.width() as u16 + 1);
    f.render_widget(right.right_aligned(), area);

    let mut x = area.x;
    if app.prefix {
        put(
            f,
            &mut x,
            area.y,
            limit,
            " ^B ",
            Style::new()
                .bg(Color::Yellow)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        );
    }
    put(f, &mut x, area.y, limit, "[booba] ", bar);
    let meta_flag = if app.agent("meta").is_some_and(|a| a.status == Status::Ask) {
        "!"
    } else {
        ""
    };
    let hit = put(f, &mut x, area.y, limit, &format!("0:meta{meta_flag}"), bar);
    app.hits.push((hit, Click::Focus(Pane::Meta)));
    let center_master = app.center.as_deref().and_then(|id| app.master_of(id));
    let chips: Vec<(u32, String, bool)> = app
        .objectives
        .iter()
        .map(|o| {
            let current = center_master.as_deref() == Some(o.master.as_str());
            let waiting = objective_state(app, o).0 == Doing::NeedsYou;
            let flags = format!(
                "{}{}",
                if current { "*" } else { "" },
                if waiting { "!" } else { "" }
            );
            (o.number, format!("{}:{}{flags}", o.number, o.slug), current)
        })
        .collect();
    for (number, label, current) in chips {
        put(f, &mut x, area.y, limit, " ", bar);
        let style = if current {
            bar.add_modifier(Modifier::BOLD)
        } else {
            bar
        };
        let hit = put(f, &mut x, area.y, limit, &label, style);
        app.hits.push((hit, Click::Objective(number)));
    }
}

/// The hints the key bar shows for what the person is doing right now.
fn hints(app: &App) -> Vec<(String, String)> {
    let h = |k: &str, d: &str| (k.to_string(), d.to_string());
    if app.settings_open.is_some() {
        return vec![
            h("↑↓", "choose"),
            h("←→", "change"),
            h("r", "reset"),
            h("esc", "close"),
            h("drag", "pane borders to resize"),
        ];
    }
    if app.help {
        return vec![h("any key", "closes this")];
    }
    if app.prefix {
        return vec![
            h("h j k l", "move"),
            h("o", "next pane"),
            h("z", "zoom"),
            h("m", "flip sides"),
            h("s", "settings"),
            h("0", "meta"),
            h("1-9", "objective"),
            h("t", "terminal"),
            h("w", "agents rw"),
            h("x", "stop agent"),
            h("y/n", "approve"),
            h(":", "command"),
            h("d", "detach"),
            h("?", "help"),
        ];
    }
    let mut out = vec![if app.settings.shift_arrows {
        h("shift+arrows", "switch pane")
    } else {
        h("C-b arrows", "switch pane")
    }];
    match app.focus {
        Pane::Terminal => match app.current_term() {
            Some(t) => {
                out.push(h("keys", "go to the shell"));
                out.push(h(
                    "C-b w",
                    if t.view.agent_write {
                        "make agents read-only"
                    } else {
                        "let agents type"
                    },
                ));
                out.push(h("C-b t", "next terminal"));
                out.push(h("C-b :", "term <name> [cmd]"));
            }
            None => out.push(h("C-b :", "term <name> [cmd] opens a shared terminal")),
        },
        Pane::Tasks => {
            out.push(h("j/k", "select"));
            out.push(h("enter", "open"));
        }
        Pane::Objectives => {
            out.push(h("j/k", "pick"));
            out.push(h("enter", "talk to its master"));
        }
        Pane::Center | Pane::Meta => {
            let id = if app.focus == Pane::Meta {
                Some("meta".to_string())
            } else {
                app.center.clone()
            };
            match id.as_deref().and_then(|id| app.agent(id)) {
                Some(agent) if agent.role == Role::Worker => {
                    out.push(h("read-only", "subagents take orders from their master"))
                }
                Some(agent) => {
                    if agent.approval.is_some() && app.input_is_empty(&agent.id) {
                        out.push(h("y/n", "allow / deny"));
                    }
                    out.push(h("enter", "send"));
                    out.push(h("alt-enter", "newline"));
                    out.push(h("ctrl-v", "paste image"));
                    out.push(h("pgup/pgdn", "scroll"));
                }
                None => {}
            }
        }
    }
    out.push(h("C-b z", "zoom"));
    out.push(h("C-b d", "detach"));
    out
}

fn draw_keybar(f: &mut Frame, app: &mut App, area: Rect) {
    let (y, limit) = (area.y, area.right());
    let key = Style::new().add_modifier(Modifier::BOLD);
    let dim = Style::new().fg(Color::DarkGray);
    let mut x = area.x;

    let center = match app.center.as_deref().and_then(|id| app.agent(id)) {
        Some(agent) if agent.role == Role::Worker => "task",
        _ => "master",
    };
    let mut side = [(Pane::Terminal, "term"), (Pane::Tasks, "tasks")];
    if app.settings.term_bottom {
        side.reverse();
    }
    let (objectives, middle, meta) = (
        [(Pane::Objectives, "objectives")],
        [(Pane::Center, center)],
        [(Pane::Meta, "meta")],
    );
    let mut columns = [&side[..], &objectives, &middle, &meta];
    if app.settings.master_left {
        columns.reverse();
    }
    for (pane, name) in columns.concat() {
        let style = if pane == app.focus {
            Style::new()
                .bg(Color::Green)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().bg(Color::DarkGray).fg(Color::White)
        };
        let hit = put(f, &mut x, y, limit, &format!(" {name} "), style);
        app.hits.push((hit, Click::Focus(pane)));
        put(f, &mut x, y, limit, " ", Style::new());
    }

    let right = [
        (
            "C-b s",
            "settings",
            Click::Settings,
            app.settings_open.is_some(),
        ),
        (
            if app.in_app { "⌘H" } else { "C-b ?" },
            "keys",
            Click::Help,
            app.help,
        ),
    ];
    let right_width: u16 = right
        .iter()
        .map(|(k, d, ..)| (k.width() + d.width() + 3) as u16)
        .sum();
    let hint_limit = limit.saturating_sub(right_width);
    x += 1;
    if app.prefix {
        put(
            f,
            &mut x,
            y,
            hint_limit,
            " C-b ",
            Style::new()
                .bg(Color::Yellow)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        );
        x += 1;
    }
    for (k, d) in hints(app) {
        if x + (k.width() + d.width() + 3) as u16 > hint_limit {
            break;
        }
        put(f, &mut x, y, hint_limit, &k, key);
        put(f, &mut x, y, hint_limit, &format!(" {d}  "), dim);
    }

    let mut x = hint_limit;
    for (k, d, click, open) in right {
        let start = x;
        let (k_style, d_style) = if open {
            (
                key.add_modifier(Modifier::REVERSED),
                Style::new().add_modifier(Modifier::REVERSED),
            )
        } else {
            (key, dim)
        };
        put(f, &mut x, y, limit, k, k_style);
        put(f, &mut x, y, limit, &format!(" {d}"), d_style);
        app.hits.push((
            Rect {
                x: start,
                y,
                width: x - start,
                height: 1,
            },
            click,
        ));
        put(f, &mut x, y, limit, "  ", Style::new());
    }
}

fn popup(outer: Rect, width: u16, height: u16) -> Rect {
    let (width, height) = (
        width.min(outer.width.saturating_sub(2)),
        height.min(outer.height.saturating_sub(2)),
    );
    Rect {
        x: outer.x + (outer.width - width) / 2,
        y: outer.y + (outer.height - height) / 2,
        width,
        height,
    }
}

fn draw_settings(f: &mut Frame, app: &mut App, sel: usize, main: Rect) {
    let dim = Style::new().fg(Color::DarkGray);
    let about = FIELDS[sel].about();
    let area = popup(main, 64, FIELDS.len() as u16 + 10);
    f.render_widget(Clear, area);
    let block = Block::bordered()
        .border_style(Style::new().fg(Color::Yellow))
        .title(" settings ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    app.hits.push((area, Click::Nothing));

    let label_width = 24;
    for (i, field) in FIELDS.iter().enumerate() {
        let y = inner.y + 1 + i as u16;
        if y >= inner.bottom() {
            break;
        }
        let row = Rect {
            y,
            height: 1,
            ..inner
        };
        let selected = i == sel;
        if selected {
            f.render_widget(
                Block::new().style(Style::new().add_modifier(Modifier::REVERSED)),
                row,
            );
        }
        let base = if selected {
            Style::new().add_modifier(Modifier::REVERSED)
        } else {
            Style::new()
        };
        let mut x = inner.x;
        let label = put(
            f,
            &mut x,
            y,
            row.right(),
            &format!("  {:<width$}", field.label(), width = label_width),
            base,
        );
        app.hits.push((label, Click::SettingsRow(i)));
        let mut value = field.value(&app.settings);
        if *field == Field::Images && app.settings.inline_images {
            value = format!("{value} ({})", app.pictures.protocol());
        }
        let less = put(f, &mut x, y, row.right(), "◂ ", base.patch(dim));
        let value = put(
            f,
            &mut x,
            y,
            row.right(),
            &value,
            base.add_modifier(Modifier::BOLD),
        );
        let more = put(f, &mut x, y, row.right(), " ▸", base.patch(dim));
        app.hits.push((less, Click::SettingsChange(i, -1)));
        app.hits.push((value, Click::SettingsChange(i, 0)));
        app.hits.push((more, Click::SettingsChange(i, 1)));
    }

    let mut lines = vec![Line::default()];
    for chunk in wrap(about, inner.width.saturating_sub(4) as usize) {
        lines.push(Line::from(format!("  {chunk}")));
    }
    lines.push(Line::default());
    lines.push(Line::styled(
        "  ↑↓ choose · ←→ change · r reset · esc close",
        dim,
    ));
    lines.push(Line::styled(
        "  drag a pane border with the mouse to resize it",
        dim,
    ));
    lines.push(Line::styled(
        format!("  saved to {}", Settings::display_path()),
        dim,
    ));
    let top = inner.y + 1 + FIELDS.len() as u16;
    let text = Rect {
        y: top,
        height: inner.bottom().saturating_sub(top),
        ..inner
    };
    f.render_widget(Paragraph::new(lines), text);
}

fn draw_help(f: &mut Frame, app: &mut App) {
    let mut rows: Vec<(&str, String)> = vec![
        (
            "anywhere",
            "shift+arrows move between panes (see settings)".into(),
        ),
        (
            "",
            format!("{} shows these keys", if app.in_app { "⌘H" } else { "F1" }),
        ),
        ("prefix", "Ctrl-b, then:".into()),
        ("  h j k l / ←↓↑→", "move between panes".into()),
        ("  o", "next pane".into()),
        ("  z", "zoom the focused pane".into()),
        ("  m", "flip the prompt master left / right".into()),
        ("  s", "settings: layout, widths, key bar".into()),
        ("  0", "meta pane".into()),
        ("  1-9", "objective N: its master and its tasks".into()),
        ("  t", "next shared terminal".into()),
        ("  w", "let agents type into this terminal".into()),
        ("  x", "interrupt the agent you're looking at".into()),
        ("  y / n", "allow / deny the oldest approval".into()),
        (
            "  :",
            "term, close, rw, ro, stop, image, kill-server".into(),
        ),
        ("  d", "detach (agents keep running)".into()),
        ("  ?", "this help".into()),
        ("", String::new()),
        (
            "terminal",
            "keys go to the shell (C-b C-b sends C-b)".into(),
        ),
        (
            "objectives",
            "j/k picks one, showing its master and tasks".into(),
        ),
        (
            "tasks",
            "its subagents: j/k shows one, Enter focuses".into(),
        ),
        (
            "center/meta",
            "Enter send, Alt-Enter newline, PgUp/PgDn".into(),
        ),
        (
            "images",
            "Ctrl-v pastes one, or drop a file on the window".into(),
        ),
        (
            "",
            format!(
                "drawn inline with {} (C-b s to turn off)",
                app.pictures.protocol()
            ),
        ),
        ("mouse", "click panes and bar chips, drag borders".into()),
        ("", String::new()),
    ];
    if app.in_app {
        rows.extend([
            ("window", "⌘O open a folder, ⌘N new window".into()),
            ("", "⌘W closes it, agents keep running".into()),
            ("", "⌘= ⌘- ⌘0 text size, ⌃⌘F full screen".into()),
            ("", "⌥-drag selects text, ⌘C copies it".into()),
            ("", String::new()),
        ]);
    }
    rows.push((
        "logs",
        app.session_dir
            .replace(&std::env::var("HOME").unwrap_or_default(), "~"),
    ));
    let lines: Vec<Line> = rows
        .into_iter()
        .map(|(k, v)| {
            Line::from(vec![
                Span::styled(format!("{k:<18}"), Style::new().fg(Color::Yellow)),
                Span::raw(v),
            ])
        })
        .collect();
    let area = popup(f.area(), 74, lines.len() as u16 + 2);
    f.render_widget(Clear, area);
    let block = Block::bordered()
        .border_style(Style::new().fg(Color::Yellow))
        .title(" keys ");
    f.render_widget(Paragraph::new(lines).block(block), area);
    app.hits.push((area, Click::Help));
}

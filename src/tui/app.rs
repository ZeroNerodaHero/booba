use std::collections::HashMap;
use std::io::Write;
use std::num::NonZeroU16;
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use super::images::{self, Attachment};
use super::pictures::Pictures;
use super::settings::{FIELDS, Field, Settings};
use super::ui::{self, Click};
use crate::paths::Paths;
use crate::proto::{
    AgentView, ClientMsg, Msg, ObjectiveView, Role, ServerMsg, TermView, write_line,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pane {
    Terminal,
    Tasks,
    Objectives,
    Center,
}

const ORDER: [Pane; 4] = [Pane::Terminal, Pane::Tasks, Pane::Objectives, Pane::Center];

#[derive(Clone, Copy)]
enum Dir {
    Left,
    Right,
    Up,
    Down,
}

/// Text the person is selecting with the mouse, within one pane.
#[derive(Clone, Copy)]
pub struct Selection {
    pub pane: Pane,
    pub area: Rect,
    pub anchor: Position,
    pub head: Position,
}

impl Selection {
    /// Both ends in reading order.
    pub fn ends(&self) -> (Position, Position) {
        let (a, h) = (self.anchor, self.head);
        if (a.y, a.x) <= (h.y, h.x) {
            (a, h)
        } else {
            (h, a)
        }
    }

    /// Past the top or bottom of the pane selects to its first or last cell.
    fn extend_to(&mut self, x: u16, y: u16) {
        let r = self.area;
        self.head = if y < r.y {
            Position::new(r.x, r.y)
        } else if y >= r.bottom() {
            Position::new(r.right() - 1, r.bottom() - 1)
        } else {
            Position::new(x.clamp(r.x, r.right() - 1), y)
        };
    }
}

/// A pane border the person is dragging with the mouse.
#[derive(Clone, Copy)]
enum Drag {
    /// The right edge of this pane's column.
    Width(Pane),
    TermSplit,
}

pub fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

pub struct ClientTerm {
    pub view: TermView,
    pub parser: vt100::Parser,
}

impl ClientTerm {
    fn new(view: TermView) -> Self {
        let parser = vt100::Parser::new(nz(view.rows), nz(view.cols), 5000);
        ClientTerm { view, parser }
    }

    fn update(&mut self, view: TermView) {
        if self.view.exited && !view.exited {
            self.parser = vt100::Parser::new(nz(view.rows), nz(view.cols), 5000);
        } else {
            let (rows, cols) = self.parser.screen().size();
            if (rows.get(), cols.get()) != (view.rows, view.cols) {
                self.parser.set_size(nz(view.rows), nz(view.cols));
            }
        }
        self.view = view;
    }
}

pub struct App {
    out: UnixStream,
    pub session_dir: String,
    pub root: String,
    pub model: String,
    pub agents: Vec<AgentView>,
    pub logs: HashMap<String, Vec<Msg>>,
    pub objectives: Vec<ObjectiveView>,
    pub terms: Vec<ClientTerm>,
    pub term: usize,
    /// The agent the center pane talks to: meta, a master, or a worker to watch.
    pub center: String,
    pub tasks_sel: String,
    pub tasks_offset: usize,
    pub objectives_offset: usize,
    pub focus: Pane,
    pub settings: Settings,
    /// Selected row while the settings popup is open.
    pub settings_open: Option<usize>,
    pub zoomed: bool,
    pub prefix: bool,
    pub help: bool,
    /// Running in booba.app's window rather than a terminal.
    pub in_app: bool,
    pub inputs: HashMap<String, String>,
    pub attachments: HashMap<String, Vec<Attachment>>,
    pub pictures: Pictures,
    pub scrolls: HashMap<String, usize>,
    pub command: Option<String>,
    pub flash: Option<(String, Instant)>,
    pub area: Rect,
    /// Clickable regions from the last frame in drawing order, so later ones sit on top.
    pub hits: Vec<(Rect, Click)>,
    drag: Option<Drag>,
    pub selection: Option<Selection>,
    /// Where the shared terminal and the conversation were drawn last frame.
    pub term_area: Rect,
    pub chat: ui::Chat,
    pub quit: bool,
    pub exit_reason: Option<String>,
    pub dirty: bool,
    opening: Option<String>,
}

impl App {
    pub fn new(out: UnixStream, paths: &Paths, pictures: Pictures) -> Self {
        App {
            out,
            session_dir: paths.dir.display().to_string(),
            root: paths.root.display().to_string(),
            model: String::new(),
            agents: Vec::new(),
            logs: HashMap::new(),
            objectives: Vec::new(),
            terms: Vec::new(),
            term: 0,
            center: "meta".into(),
            tasks_sel: "meta".into(),
            tasks_offset: 0,
            objectives_offset: 0,
            focus: Pane::Center,
            settings: Settings::load(),
            settings_open: None,
            zoomed: false,
            prefix: false,
            help: false,
            in_app: std::env::var("TERM_PROGRAM").is_ok_and(|p| p == "booba"),
            inputs: HashMap::new(),
            attachments: HashMap::new(),
            pictures,
            scrolls: HashMap::new(),
            command: None,
            flash: None,
            area: Rect::default(),
            hits: Vec::new(),
            drag: None,
            selection: None,
            term_area: Rect::default(),
            chat: ui::Chat::default(),
            quit: false,
            exit_reason: None,
            dirty: true,
            opening: None,
        }
    }

    pub fn send(&mut self, msg: ClientMsg) {
        if write_line(&mut self.out, &msg).is_err() {
            self.exit_reason
                .get_or_insert_with(|| "lost the connection to the booba daemon".into());
            self.quit = true;
        }
    }

    pub fn flash(&mut self, msg: impl Into<String>) {
        self.flash = Some((msg.into(), Instant::now() + Duration::from_millis(3500)));
        self.dirty = true;
    }

    pub fn tick(&mut self) {
        if self
            .flash
            .as_ref()
            .is_some_and(|(_, until)| Instant::now() >= *until)
        {
            self.flash = None;
            self.dirty = true;
        }
    }

    pub fn on_server(&mut self, msg: ServerMsg) {
        self.dirty = true;
        match msg {
            ServerMsg::Hello {
                version,
                root,
                model,
                agents,
                logs,
                objectives,
                terms,
            } => {
                let mine = env!("CARGO_PKG_VERSION");
                if version != mine {
                    let running = if version.is_empty() {
                        "an older booba".to_string()
                    } else {
                        format!("booba {version}")
                    };
                    let text = format!(
                        "this session runs on {running}, not {mine}: :kill-server when agents are idle restarts it"
                    );
                    self.flash = Some((text, Instant::now() + Duration::from_secs(15)));
                }
                self.root = root;
                self.model = model;
                self.agents = agents;
                self.logs = logs.into_iter().collect();
                self.objectives = objectives;
                self.terms = terms.into_iter().map(ClientTerm::new).collect();
                self.term = self.term.min(self.terms.len().saturating_sub(1));
                if self.agent(&self.center).is_none() {
                    self.set_center("meta".into());
                }
                self.focus = Pane::Center;
            }
            ServerMsg::Agent { agent } => match self.agents.iter_mut().find(|a| a.id == agent.id) {
                Some(existing) => *existing = agent,
                None => self.agents.push(agent),
            },
            ServerMsg::Msg { agent, msg } => {
                if let Some(scroll) = self.scrolls.get_mut(&agent)
                    && *scroll > 0
                {
                    *scroll += 1;
                }
                self.logs.entry(agent).or_default().push(msg);
            }
            ServerMsg::Objective { objective } => match self
                .objectives
                .iter_mut()
                .find(|o| o.number == objective.number)
            {
                Some(existing) => *existing = objective,
                None => self.objectives.push(objective),
            },
            ServerMsg::Term { term } => {
                match self.terms.iter().position(|t| t.view.name == term.name) {
                    Some(i) => self.terms[i].update(term),
                    None => {
                        let name = term.name.clone();
                        self.terms.push(ClientTerm::new(term));
                        if self.opening.as_deref() == Some(name.as_str()) || self.terms.len() == 1 {
                            self.term = self.terms.len() - 1;
                            self.opening = None;
                        } else {
                            self.flash(format!("terminal {name} opened: C-b t switches to it"));
                        }
                    }
                }
            }
            ServerMsg::TermGone { name } => {
                self.terms.retain(|t| t.view.name != name);
                self.term = self.term.min(self.terms.len().saturating_sub(1));
            }
            ServerMsg::TermData { name, data } => {
                if let Some(t) = self.terms.iter_mut().find(|t| t.view.name == name)
                    && let Ok(bytes) = B64.decode(data)
                {
                    t.parser.process(&bytes);
                }
            }
            ServerMsg::TermScreen { name, data } => {
                if let Some(t) = self.terms.iter_mut().find(|t| t.view.name == name)
                    && let Ok(bytes) = B64.decode(data)
                {
                    t.parser = vt100::Parser::new(nz(t.view.rows), nz(t.view.cols), 5000);
                    t.parser.process(&bytes);
                }
            }
            ServerMsg::Notice { text } => self.flash(text),
        }
    }

    pub fn agent(&self, id: &str) -> Option<&AgentView> {
        self.agents.iter().find(|a| a.id == id)
    }

    pub fn master_of(&self, id: &str) -> Option<String> {
        let mut cur = self.agent(id)?;
        loop {
            match cur.role {
                Role::Master => return Some(cur.id.clone()),
                Role::Meta => return None,
                Role::Worker => cur = self.agent(cur.parent.as_deref()?)?,
            }
        }
    }

    pub fn objective_number(&self, master: &str) -> Option<u32> {
        self.objectives
            .iter()
            .find(|o| o.master == master)
            .map(|o| o.number)
    }

    pub fn current_term(&self) -> Option<&ClientTerm> {
        self.terms.get(self.term)
    }

    /// The objective whose master, or one of its workers, is in the center.
    pub fn picked(&self) -> Option<usize> {
        let master = self.master_of(&self.center)?;
        self.objectives.iter().position(|o| o.master == master)
    }

    /// The objectives list leads with meta, then one row per objective.
    pub fn picked_row(&self) -> usize {
        self.picked().map_or(0, |i| i + 1)
    }

    fn row_lead(&self, row: usize) -> Option<String> {
        match row {
            0 => Some("meta".into()),
            _ => self.objectives.get(row - 1).map(|o| o.master.clone()),
        }
    }

    /// The picked objective's workers.
    pub fn task_rows(&self) -> Vec<String> {
        let Some(o) = self.picked().map(|i| &self.objectives[i]) else {
            return Vec::new();
        };
        self.agents
            .iter()
            .filter(|a| a.parent.as_deref() == Some(o.master.as_str()))
            .map(|a| a.id.clone())
            .collect()
    }

    /// (agent, request id) of the approval that has waited longest.
    pub fn oldest_approval(&self) -> Option<(String, String)> {
        self.agents
            .iter()
            .filter_map(|a| {
                a.approval
                    .as_ref()
                    .map(|ap| (a.since, a.id.clone(), ap.request_id.clone()))
            })
            .min_by_key(|(since, ..)| *since)
            .map(|(_, id, request_id)| (id, request_id))
    }

    /// The conversation the person can type into right now, if any.
    fn input_target(&self) -> Option<String> {
        let open = self
            .agent(&self.center)
            .is_some_and(|a| a.role != Role::Worker);
        (self.focus == Pane::Center && open).then(|| self.center.clone())
    }

    pub fn input_is_empty(&self, id: &str) -> bool {
        self.inputs.get(id).is_none_or(String::is_empty)
            && self.attachments.get(id).is_none_or(Vec::is_empty)
    }

    fn focus_pane(&mut self, pane: Pane) {
        if pane != self.focus {
            self.zoomed = false;
        }
        self.focus = pane;
    }

    fn set_center(&mut self, id: String) {
        self.tasks_sel = id.clone();
        self.center = id;
    }

    /// Objective 0 is meta.
    fn show_objective(&mut self, n: u32) {
        let lead = match n {
            0 => Some("meta".to_string()),
            _ => self
                .objectives
                .iter()
                .find(|o| o.number == n)
                .map(|o| o.master.clone()),
        };
        match lead {
            Some(id) => {
                self.set_center(id);
                self.focus_pane(Pane::Center);
            }
            None => self.flash(format!("no objective #{n}")),
        }
    }

    fn toggle_settings(&mut self) {
        self.help = false;
        self.settings_open = if self.settings_open.is_some() {
            None
        } else {
            Some(0)
        };
    }

    fn change_setting(&mut self, field: Field, step: i16) {
        field.change(&mut self.settings, step);
        self.settings.save();
    }

    fn detach(&mut self) {
        self.exit_reason = Some("detached; agents keep running. Run booba to attach again.".into());
        self.quit = true;
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        self.dirty = true;
        // booba.app sends F1 for ⌘H, so it works whatever is half-typed.
        if key.code == KeyCode::F(1) {
            self.prefix = false;
            self.settings_open = None;
            self.help = !self.help;
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let ctrl_b = ctrl && key.code == KeyCode::Char('b');
        if self.command.is_some() {
            if self.help {
                self.help = false;
            } else {
                self.command_key(key);
            }
            return;
        }
        if self.prefix {
            self.prefix = false;
            self.on_prefix_key(key, ctrl_b);
            return;
        }
        if ctrl_b {
            self.prefix = true;
            return;
        }
        if self.settings_open.is_some() {
            self.settings_key(key);
            return;
        }
        if self.help {
            self.help = false;
            return;
        }
        if self.settings.shift_arrows && key.modifiers == KeyModifiers::SHIFT {
            let dir = match key.code {
                KeyCode::Left => Some(Dir::Left),
                KeyCode::Right => Some(Dir::Right),
                KeyCode::Up => Some(Dir::Up),
                KeyCode::Down => Some(Dir::Down),
                _ => None,
            };
            if let Some(dir) = dir {
                self.move_focus(dir);
                return;
            }
        }
        match self.focus {
            Pane::Terminal => self.terminal_key(key),
            Pane::Tasks => self.tasks_key(key),
            Pane::Objectives => self.objectives_key(key),
            Pane::Center => self.conversation_key(&self.center.clone(), key),
        }
    }

    fn on_prefix_key(&mut self, key: KeyEvent, ctrl_b: bool) {
        if ctrl_b {
            if self.focus == Pane::Terminal
                && let Some(name) = self.current_term().map(|t| t.view.name.clone())
            {
                self.term_send(&name, &[0x02]);
            }
            return;
        }
        match key.code {
            KeyCode::Char('h') | KeyCode::Left => self.move_focus(Dir::Left),
            KeyCode::Char('l') | KeyCode::Right => self.move_focus(Dir::Right),
            KeyCode::Char('k') | KeyCode::Up => self.move_focus(Dir::Up),
            KeyCode::Char('j') | KeyCode::Down => self.move_focus(Dir::Down),
            KeyCode::Char('o') => {
                let i = ORDER.iter().position(|&p| p == self.focus).unwrap_or(0);
                self.focus_pane(ORDER[(i + 1) % ORDER.len()]);
            }
            KeyCode::Char('z') => self.zoomed = !self.zoomed,
            KeyCode::Char('s') => self.toggle_settings(),
            KeyCode::Char('c') => self.show_objective(0),
            KeyCode::Char(c @ '0'..='9') => self.show_objective(c as u32 - '0' as u32),
            KeyCode::Char('t') => {
                if self.terms.len() > 1 {
                    self.term = (self.term + 1) % self.terms.len();
                }
                self.focus_pane(Pane::Terminal);
            }
            KeyCode::Char('w') => {
                if let Some(t) = self.current_term() {
                    let (name, allow) = (t.view.name.clone(), !t.view.agent_write);
                    self.send(ClientMsg::TermWrite {
                        name: name.clone(),
                        allow,
                    });
                    self.flash(if allow {
                        format!("agents can now type into {name}")
                    } else {
                        format!("agents are read-only on {name}")
                    });
                }
            }
            KeyCode::Char('x') => {
                let agent = self.center.clone();
                self.send(ClientMsg::Interrupt { agent });
            }
            KeyCode::Char(c @ ('y' | 'n')) => match self.oldest_approval() {
                Some((agent, request_id)) => {
                    let allow = c == 'y';
                    self.flash(format!(
                        "{} {agent}",
                        if allow { "allowed" } else { "denied" }
                    ));
                    self.send(ClientMsg::Approve {
                        agent,
                        request_id,
                        allow,
                    });
                }
                None => self.flash("nothing is waiting for approval"),
            },
            KeyCode::Char(':') => self.command = Some(String::new()),
            KeyCode::Char('d') | KeyCode::Char('q') => self.detach(),
            KeyCode::Char('?') => {
                self.settings_open = None;
                self.help = !self.help;
            }
            _ => {}
        }
    }

    fn settings_key(&mut self, key: KeyEvent) {
        let Some(sel) = self.settings_open else {
            return;
        };
        let field = FIELDS[sel];
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.settings_open = Some(sel.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => {
                self.settings_open = Some((sel + 1).min(FIELDS.len() - 1))
            }
            KeyCode::Left | KeyCode::Char('h') => self.change_setting(field, -1),
            KeyCode::Right | KeyCode::Char('l') => self.change_setting(field, 1),
            KeyCode::Enter | KeyCode::Char(' ') => self.change_setting(field, 0),
            KeyCode::Char('r') => {
                self.settings = Settings::default();
                self.settings.save();
                self.flash("settings reset");
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('s') => self.settings_open = None,
            _ => {}
        }
    }

    fn command_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(command) = self.command.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.command = None,
            KeyCode::Enter => {
                let line = self.command.take().unwrap_or_default();
                self.run_command(line.trim());
            }
            KeyCode::Backspace => {
                if command.pop().is_none() {
                    self.command = None;
                }
            }
            KeyCode::Char('u') if ctrl => command.clear(),
            KeyCode::Char(c) if !ctrl => command.push(c),
            _ => {}
        }
    }

    fn run_command(&mut self, line: &str) {
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some((&verb, rest)) = words.split_first() else {
            return;
        };
        let current_term = self.current_term().map(|t| t.view.name.clone());
        match verb {
            "term" | "terminal" => {
                let Some(name) = rest.first() else { return self.flash("usage: term <name> [command...]") };
                let command = (rest.len() > 1).then(|| rest[1..].join(" "));
                self.opening = Some(name.to_string());
                self.send(ClientMsg::TermOpen { name: name.to_string(), command });
                self.focus_pane(Pane::Terminal);
            }
            "close" => {
                if let Some(name) = rest.first().map(|s| s.to_string()).or(current_term) {
                    self.send(ClientMsg::TermClose { name });
                }
            }
            "rw" | "ro" => {
                if let Some(name) = current_term {
                    self.send(ClientMsg::TermWrite { name, allow: verb == "rw" });
                }
            }
            "stop" | "interrupt" => {
                let agent = rest.first().map_or_else(|| self.center.clone(), |s| s.to_string());
                self.send(ClientMsg::Interrupt { agent });
            }
            "image" | "img" => {
                let Some(target) = self.input_target() else { return self.flash("focus meta or a master first, then :image <path>") };
                if rest.is_empty() {
                    return self.flash("usage: image <path>");
                }
                let result = images::from_path(&images::expand(&rest.join(" ")));
                self.attach(&target, result);
            }
            "settings" => self.toggle_settings(),
            "kill-server" => {
                self.exit_reason = Some("stopped the booba daemon, its agents and terminals".into());
                self.send(ClientMsg::KillServer);
            }
            "detach" | "q" | "quit" => self.detach(),
            "help" => self.help = true,
            _ => self.flash(format!("unknown command {verb}: try term, close, rw, ro, stop, image, settings, kill-server, detach")),
        }
    }

    fn terminal_key(&mut self, key: KeyEvent) {
        let Some(t) = self.current_term() else { return };
        let Some(bytes) = key_bytes(key, t.parser.screen().application_cursor()) else {
            return;
        };
        let name = t.view.name.clone();
        self.term_send(&name, &bytes);
    }

    fn term_send(&mut self, name: &str, bytes: &[u8]) {
        if let Some(t) = self.terms.iter_mut().find(|t| t.view.name == name) {
            t.parser.screen_mut().set_scrollback(0);
        }
        self.send(ClientMsg::TermInput {
            name: name.to_string(),
            data: B64.encode(bytes),
        });
    }

    fn tasks_key(&mut self, key: KeyEvent) {
        let rows = self.task_rows();
        if rows.is_empty() {
            return;
        }
        let i = rows.iter().position(|id| *id == self.tasks_sel);
        let next = match key.code {
            KeyCode::Up | KeyCode::Char('k') => i.map_or(0, |i| i.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => i.map_or(0, |i| (i + 1).min(rows.len() - 1)),
            KeyCode::Enter => {
                self.focus_pane(Pane::Center);
                return;
            }
            _ => return,
        };
        self.set_center(rows[next].clone());
    }

    fn objectives_key(&mut self, key: KeyEvent) {
        let row = self.picked_row();
        let next = match key.code {
            KeyCode::Up | KeyCode::Char('k') => row.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => (row + 1).min(self.objectives.len()),
            KeyCode::Enter => return self.focus_pane(Pane::Center),
            _ => return,
        };
        if let Some(lead) = self.row_lead(next) {
            self.set_center(lead);
        }
    }

    fn conversation_key(&mut self, id: &str, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(agent) = self.agent(id).cloned() else {
            return;
        };
        if let Some(approval) = &agent.approval
            && self.input_is_empty(id)
            && let KeyCode::Char(c @ ('y' | 'n')) = key.code
        {
            self.send(ClientMsg::Approve {
                agent: id.to_string(),
                request_id: approval.request_id.clone(),
                allow: c == 'y',
            });
            return;
        }
        match key.code {
            KeyCode::PageUp => {
                *self.scrolls.entry(id.to_string()).or_default() += 5;
                return;
            }
            KeyCode::PageDown => {
                let scroll = self.scrolls.entry(id.to_string()).or_default();
                *scroll = scroll.saturating_sub(5);
                return;
            }
            _ => {}
        }
        if agent.role == Role::Worker {
            let master = self.master_of(id).unwrap_or_default();
            let n = self.objective_number(&master).unwrap_or(0);
            self.flash(format!(
                "subagents take orders from their master: C-b {n} jumps to {master}"
            ));
            return;
        }
        if ctrl && key.code == KeyCode::Char('v') {
            let result = images::from_clipboard();
            self.attach(id, result);
            return;
        }
        let input = self.inputs.entry(id.to_string()).or_default();
        match key.code {
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => input.push('\n'),
            KeyCode::Enter => {
                let text = std::mem::take(input);
                let images: Vec<_> = self
                    .attachments
                    .remove(id)
                    .unwrap_or_default()
                    .iter()
                    .map(Attachment::wire)
                    .collect();
                if !text.trim().is_empty() || !images.is_empty() {
                    self.scrolls.insert(id.to_string(), 0);
                    self.send(ClientMsg::Prompt {
                        agent: id.to_string(),
                        text,
                        images,
                    });
                }
            }
            KeyCode::Backspace => {
                if input.pop().is_none()
                    && let Some(attached) = self.attachments.get_mut(id)
                {
                    attached.pop();
                }
            }
            KeyCode::Char('u') if ctrl => {
                input.clear();
                self.attachments.remove(id);
            }
            KeyCode::Char('w') if ctrl => {
                let trimmed = input.trim_end().len();
                let cut = input[..trimmed].rfind(' ').map_or(0, |i| i + 1);
                input.truncate(cut);
            }
            KeyCode::Char(c) if !ctrl => input.push(c),
            _ => {}
        }
    }

    fn attach(&mut self, id: &str, result: Result<Attachment>) {
        match result {
            Ok(attachment) => {
                self.flash(format!(
                    "attached {}: Enter sends it, Backspace on an empty line removes it",
                    attachment.label()
                ));
                self.attachments
                    .entry(id.to_string())
                    .or_default()
                    .push(attachment);
            }
            Err(e) => self.flash(format!("{e:#}")),
        }
    }

    fn move_focus(&mut self, dir: Dir) {
        let areas = ui::layout(self.area, &self.settings);
        let cur = areas.rect(self.focus);
        let (cx, cy) = (cur.x + cur.width / 2, cur.y + cur.height / 2);
        let best = ORDER
            .iter()
            .copied()
            .filter(|&p| p != self.focus)
            .filter_map(|p| {
                let r = areas.rect(p);
                let (ahead, overlap, off_axis) = match dir {
                    Dir::Left => (
                        r.right() <= cur.left() + 1,
                        r.top() < cur.bottom() && cur.top() < r.bottom(),
                        (r.y + r.height / 2).abs_diff(cy),
                    ),
                    Dir::Right => (
                        r.left() + 1 >= cur.right(),
                        r.top() < cur.bottom() && cur.top() < r.bottom(),
                        (r.y + r.height / 2).abs_diff(cy),
                    ),
                    Dir::Up => (
                        r.bottom() <= cur.top() + 1,
                        r.left() < cur.right() && cur.left() < r.right(),
                        (r.x + r.width / 2).abs_diff(cx),
                    ),
                    Dir::Down => (
                        r.top() + 1 >= cur.bottom(),
                        r.left() < cur.right() && cur.left() < r.right(),
                        (r.x + r.width / 2).abs_diff(cx),
                    ),
                };
                (ahead && overlap).then_some((off_axis, p))
            })
            .min_by_key(|(score, _)| *score);
        if let Some((_, pane)) = best {
            self.focus_pane(pane);
        }
    }

    fn pane_at(&self, x: u16, y: u16) -> Option<Pane> {
        let areas = ui::layout(self.area, &self.settings);
        ORDER
            .into_iter()
            .find(|&p| areas.rect(p).contains(Position { x, y }))
    }

    fn border_at(&self, x: u16, y: u16) -> Option<Drag> {
        let a = ui::layout(self.area, &self.settings);
        if !a.main.contains(Position { x, y }) {
            return None;
        }
        for pane in [Pane::Terminal, Pane::Objectives] {
            if x + 1 == a.rect(pane).right() {
                return Some(Drag::Width(pane));
            }
        }
        let split = a.term.y.max(a.tasks.y);
        (y == split && x > a.term.x && x + 1 < a.term.right()).then_some(Drag::TermSplit)
    }

    fn drag_to(&mut self, drag: Drag, x: u16, y: u16) {
        let a = ui::layout(self.area, &self.settings);
        let pct = |part: u16, whole: u16| {
            ((part as u32 * 100 + whole as u32 / 2) / whole.max(1) as u32) as u16
        };
        let s = &mut self.settings;
        match drag {
            Drag::Width(pane) => {
                let width = pct((x + 1).saturating_sub(a.rect(pane).x), a.main.width);
                if pane == Pane::Objectives {
                    s.set_objectives_width(width);
                } else {
                    s.set_side_width(width);
                }
            }
            Drag::TermSplit => {
                let top = a.term.y.min(a.tasks.y);
                let upper = pct(
                    y.saturating_sub(top) + 1,
                    a.term.height + a.tasks.height - 1,
                );
                s.set_term_height(if s.term_bottom { 100 - upper } else { upper });
            }
        }
    }

    pub fn on_mouse(&mut self, mouse: MouseEvent) {
        let (x, y) = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.dirty = true;
                if let Some(&(_, click)) = self
                    .hits
                    .iter()
                    .rev()
                    .find(|(r, _)| r.contains(Position { x, y }))
                {
                    self.click(click);
                    return;
                }
                if !self.zoomed {
                    if let Some(drag) = self.border_at(x, y) {
                        self.drag = Some(drag);
                        return;
                    }
                    let Some(pane) = self.pane_at(x, y) else {
                        return;
                    };
                    self.focus_pane(pane);
                    let top = ui::layout(self.area, &self.settings).rect(pane).y + 1;
                    let row = y.saturating_sub(top) as usize;
                    match pane {
                        Pane::Tasks => {
                            if let Some(id) =
                                self.task_rows().into_iter().nth(row + self.tasks_offset)
                            {
                                self.set_center(id);
                            }
                        }
                        Pane::Objectives => {
                            let index = row / ui::OBJECTIVE_ROWS + self.objectives_offset;
                            if let Some(lead) = self.row_lead(index) {
                                self.set_center(lead);
                            }
                        }
                        _ => {}
                    }
                }
                let at = Position { x, y };
                self.selection = [
                    (Pane::Terminal, self.term_area),
                    (Pane::Center, self.chat.area),
                ]
                .into_iter()
                .find(|(_, area)| area.contains(at))
                .map(|(pane, area)| Selection {
                    pane,
                    area,
                    anchor: at,
                    head: at,
                });
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(drag) = self.drag {
                    self.drag_to(drag, x, y);
                    self.dirty = true;
                } else if let Some(selection) = &mut self.selection {
                    selection.extend_to(x, y);
                    self.dirty = true;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if self.drag.take().is_some() {
                    self.settings.save();
                }
                if let Some(selection) = self.selection.take() {
                    self.dirty = true;
                    if selection.anchor != selection.head {
                        self.copy(selection);
                    }
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let pane = if self.zoomed {
                    Some(self.focus)
                } else {
                    self.pane_at(x, y)
                };
                if let Some(pane) = pane {
                    self.dirty = true;
                    self.scroll(
                        pane,
                        if mouse.kind == MouseEventKind::ScrollUp {
                            3
                        } else {
                            -3
                        },
                    );
                }
            }
            _ => {}
        }
    }

    fn click(&mut self, click: Click) {
        match click {
            Click::Focus(pane) => self.focus_pane(pane),
            Click::Objective(n) => self.show_objective(n),
            Click::Settings => self.toggle_settings(),
            Click::Help => {
                self.settings_open = None;
                self.help = !self.help;
            }
            Click::SettingsRow(i) => self.settings_open = Some(i),
            Click::SettingsChange(i, step) => {
                self.settings_open = Some(i);
                self.change_setting(FIELDS[i], step);
            }
            Click::Nothing => {}
        }
    }

    fn copy(&mut self, selection: Selection) {
        let (start, end) = selection.ends();
        let text = match selection.pane {
            Pane::Terminal => self.current_term().map_or_else(String::new, |t| {
                let screen = t.parser.screen();
                let (rows, cols) = screen.size();
                let (row, col) = (
                    |y: u16| y.saturating_sub(selection.area.y).min(rows.get() - 1),
                    |x: u16| x.saturating_sub(selection.area.x).min(cols.get() - 1),
                );
                screen.contents_between(row(start.y), col(start.x), row(end.y), col(end.x) + 1)
            }),
            _ => self.chat.text_between(start, end),
        };
        let text = text.trim_end();
        if text.is_empty() {
            return;
        }
        match copy_to_clipboard(text) {
            Ok(()) => self.flash("copied"),
            Err(e) => self.flash(format!("couldn't copy: {e:#}")),
        }
    }

    fn scroll(&mut self, pane: Pane, delta: isize) {
        let id = match pane {
            Pane::Terminal => {
                if let Some(t) = self.terms.get_mut(self.term) {
                    let current = t.parser.screen().scrollback() as isize;
                    t.parser
                        .screen_mut()
                        .set_scrollback((current + delta).max(0) as usize);
                }
                return;
            }
            Pane::Tasks | Pane::Objectives => return,
            Pane::Center => self.center.clone(),
        };
        let scroll = self.scrolls.entry(id).or_default();
        *scroll = (*scroll as isize + delta).max(0) as usize;
    }

    pub fn on_paste(&mut self, text: String) {
        self.dirty = true;
        if let Some(command) = self.command.as_mut() {
            command.push_str(&text.replace('\n', " "));
            return;
        }
        if self.focus == Pane::Terminal {
            if let Some(t) = self.current_term() {
                let payload = if t.parser.screen().bracketed_paste() {
                    format!("\x1b[200~{text}\x1b[201~")
                } else {
                    text
                };
                let name = t.view.name.clone();
                self.term_send(&name, payload.as_bytes());
            }
            return;
        }
        let Some(target) = self.input_target() else {
            return;
        };
        if let Some(paths) = images::pasted_paths(&text) {
            for path in paths {
                let result = images::from_path(&path);
                self.attach(&target, result);
            }
            return;
        }
        self.inputs
            .entry(target)
            .or_default()
            .push_str(&text.replace("\r\n", "\n").replace('\r', "\n"));
    }
}

/// pbcopy when booba runs on this Mac; otherwise OSC 52, which asks the terminal itself (even
/// across ssh) to set its clipboard.
fn copy_to_clipboard(text: &str) -> Result<()> {
    let ssh = std::env::var_os("SSH_TTY").is_some() || std::env::var_os("SSH_CONNECTION").is_some();
    if cfg!(target_os = "macos") && !ssh {
        // Without a UTF-8 locale (apps opened from Finder have none) pbcopy garbles non-ASCII text.
        let mut pbcopy = Command::new("pbcopy")
            .env("LC_ALL", "en_US.UTF-8")
            .stdin(Stdio::piped())
            .spawn()?;
        pbcopy
            .stdin
            .take()
            .context("pbcopy has no stdin")?
            .write_all(text.as_bytes())?;
        if !pbcopy.wait()?.success() {
            bail!("pbcopy failed");
        }
        return Ok(());
    }
    let mut out = std::io::stdout();
    write!(out, "\x1b]52;c;{}\x07", B64.encode(text))?;
    out.flush()?;
    Ok(())
}

fn key_bytes(key: KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let arrow = |c: u8| {
        if app_cursor {
            vec![0x1b, b'O', c]
        } else {
            vec![0x1b, b'[', c]
        }
    };
    let mut bytes = match key.code {
        KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
            c @ 'a'..='z' => vec![c as u8 - b'a' + 1],
            ' ' | '@' | '2' => vec![0],
            '[' | '3' => vec![0x1b],
            '\\' | '4' => vec![0x1c],
            ']' | '5' => vec![0x1d],
            '^' | '6' => vec![0x1e],
            '_' | '7' | '-' => vec![0x1f],
            _ => return None,
        },
        KeyCode::Char(c) => c.to_string().into_bytes(),
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => arrow(b'A'),
        KeyCode::Down => arrow(b'B'),
        KeyCode::Right => arrow(b'C'),
        KeyCode::Left => arrow(b'D'),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        _ => return None,
    };
    if alt {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

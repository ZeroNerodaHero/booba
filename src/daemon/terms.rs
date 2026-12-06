//! Shared terminals: a pty the person and agents both type into. The daemon keeps an emulator per
//! terminal so new clients get the current screen and agents can read it.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::mem::ManuallyDrop;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use super::{Daemon, Hub};
use crate::proto::{ServerMsg, TermView};

pub struct Term {
    pub id: u64,
    pub name: String,
    pub program: String,
    pub parser: vt100::Parser,
    pub agent_write: bool,
    pub exited: bool,
    pub log_path: PathBuf,
    /// Finished output lines, numbered by `line_seq`, for terminal_wait.
    pub lines: VecDeque<(u64, String)>,
    pub line_seq: u64,
    pub chunk_seq: u64,
    transcript: Transcript,
    master: Box<dyn MasterPty + Send>,
    // Never dropped: portable-pty's writer sends "\n" + EOF on drop, which would execute
    // whatever is half-typed in the shell (or on the remote end of an ssh session).
    writer: ManuallyDrop<Box<dyn Write + Send>>,
    child: Box<dyn Child + Send + Sync>,
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

impl Term {
    pub fn view(&self) -> TermView {
        let size = self.parser.screen().size();
        TermView {
            name: self.name.clone(),
            program: self.program.clone(),
            agent_write: self.agent_write,
            exited: self.exited,
            rows: size.0.get(),
            cols: size.1.get(),
            log_path: self.log_path.display().to_string(),
        }
    }

    fn write_as(&mut self, who: &str, bytes: &[u8]) {
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
        self.transcript.input(who, bytes);
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }

    pub fn screen_text(&self) -> String {
        let screen = self.parser.screen();
        let (row, col) = screen.cursor_position();
        let exited = if self.exited { ", exited" } else { "" };
        format!(
            "{} ({}{exited}), cursor at row {row} col {col}:\n{}",
            self.name,
            self.program,
            screen.contents().trim_end()
        )
    }

    fn cursor_line(&self) -> String {
        let screen = self.parser.screen();
        let row = screen.cursor_position().0 as usize;
        screen
            .rows(0, screen.size().1.get())
            .nth(row)
            .unwrap_or_default()
    }

    /// The first output line since `since` that matches, or the unfinished line under the cursor
    /// (prompts like "Password:") if output arrived since then.
    pub fn find(&self, re: &regex::Regex, since: (u64, u64)) -> Option<String> {
        if let Some((_, line)) = self
            .lines
            .iter()
            .find(|(seq, line)| *seq > since.0 && re.is_match(line))
        {
            return Some(line.clone());
        }
        let current = self.cursor_line();
        (self.chunk_seq > since.1 && re.is_match(current.trim_end())).then_some(current)
    }
}

impl Daemon {
    pub fn term_idx(&self, name: &str) -> Result<usize> {
        self.terms
            .iter()
            .position(|t| t.name == name)
            .with_context(|| format!("there is no terminal called {name}"))
    }

    pub fn open_term(
        &mut self,
        hub: &Arc<Hub>,
        name: &str,
        command: Option<&str>,
        opener: &str,
    ) -> Result<()> {
        if name.is_empty()
            || name.len() > 24
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        {
            bail!("terminal names are 1-24 letters, digits, '-', '_' or '.'");
        }
        if let Some(i) = self.terms.iter().position(|t| t.name == name) {
            if !self.terms[i].exited {
                bail!("terminal {name} is already open");
            }
            self.terms.remove(i);
        }
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("open pty")?;
        let mut cmd = CommandBuilder::new_default_prog();
        cmd.cwd(&self.paths.root);
        cmd.env("TERM", "xterm-256color");
        let child = pair.slave.spawn_command(cmd).context("start shell")?;
        drop(pair.slave);

        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let program = command
            .map(str::to_string)
            .unwrap_or_else(|| shell.rsplit('/').next().unwrap_or("sh").to_string());
        let dir = self.paths.terminals();
        fs::create_dir_all(&dir)?;
        let log_path = dir.join(format!(
            "{name}-{}.log",
            chrono::Local::now().format("%Y-%m-%d")
        ));
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let mut transcript = Transcript {
            file,
            typed: Vec::new(),
        };
        transcript.line(
            "booba",
            '#',
            &format!("open {name} ({program}) by {opener}"),
        );

        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        self.next_id += 1;
        let id = self.next_id;
        let mut term = Term {
            id,
            name: name.to_string(),
            program,
            parser: vt100::Parser::new(nz(24), nz(80), 0),
            agent_write: false,
            exited: false,
            log_path,
            lines: VecDeque::new(),
            line_seq: 0,
            chunk_seq: 0,
            transcript,
            master: pair.master,
            writer: ManuallyDrop::new(writer),
            child,
        };
        if let Some(command) = command {
            term.write_as(opener, format!("{command}\r").as_bytes());
        }
        let term_view = term.view();
        self.terms.push(term);
        self.broadcast(ServerMsg::Term { term: term_view });

        let hub = hub.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut d = hub.lock();
                        d.term_output(id, &buf[..n]);
                        drop(d);
                        hub.changed.notify_all();
                    }
                }
            }
            let mut d = hub.lock();
            d.term_exited(id);
            drop(d);
            hub.changed.notify_all();
        });
        Ok(())
    }

    fn term_output(&mut self, id: u64, chunk: &[u8]) {
        let Some(t) = self.terms.iter_mut().find(|t| t.id == id) else {
            return;
        };
        t.chunk_seq += 1;
        let mut start = 0;
        for (i, _) in chunk.iter().enumerate().filter(|&(_, &b)| b == b'\n') {
            t.parser.process(&chunk[start..=i]);
            start = i + 1;
            if let Some(line) = finished_line(&t.parser) {
                t.transcript.line("out", '|', &line);
                t.line_seq += 1;
                t.lines.push_back((t.line_seq, line));
                if t.lines.len() > 1000 {
                    t.lines.pop_front();
                }
            }
        }
        t.parser.process(&chunk[start..]);
        let name = t.name.clone();
        self.broadcast(ServerMsg::TermData {
            name,
            data: B64.encode(chunk),
        });
    }

    fn term_exited(&mut self, id: u64) {
        let Some(t) = self.terms.iter_mut().find(|t| t.id == id) else {
            return;
        };
        t.exited = true;
        t.transcript.line("booba", '#', "exited");
        let term = t.view();
        self.broadcast(ServerMsg::Term { term });
    }

    pub fn term_input(&mut self, name: &str, who: &str, bytes: &[u8]) -> Result<()> {
        let i = self.term_idx(name)?;
        let t = &mut self.terms[i];
        if t.exited {
            bail!("terminal {name} has exited");
        }
        t.write_as(who, bytes);
        Ok(())
    }

    pub fn term_resize(&mut self, name: &str, rows: u16, cols: u16) {
        let Ok(i) = self.term_idx(name) else { return };
        let t = &mut self.terms[i];
        if rows == 0 || cols == 0 {
            return;
        }
        let _ = t.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        t.parser.set_size(nz(rows), nz(cols));
        let term = t.view();
        self.broadcast(ServerMsg::Term { term });
    }

    pub fn term_set_write(&mut self, name: &str, allow: bool) {
        let Ok(i) = self.term_idx(name) else { return };
        let t = &mut self.terms[i];
        t.agent_write = allow;
        t.transcript.line(
            "booba",
            '#',
            if allow {
                "agents may type"
            } else {
                "agents read-only"
            },
        );
        let term = t.view();
        self.broadcast(ServerMsg::Term { term });
    }

    pub fn close_term(&mut self, name: &str) {
        let Ok(i) = self.term_idx(name) else { return };
        let mut t = self.terms.remove(i);
        t.kill();
        t.transcript.line("booba", '#', "closed");
        self.broadcast(ServerMsg::TermGone {
            name: name.to_string(),
        });
    }

    pub fn terminal_send(
        &mut self,
        agent: &str,
        name: &str,
        text: &str,
        enter: bool,
    ) -> Result<String> {
        let i = self.term_idx(name)?;
        let t = &self.terms[i];
        if t.exited {
            bail!("terminal {name} has exited; terminal_open can start it again");
        }
        if !t.agent_write {
            bail!(
                "terminal {name} is read-only for agents. Ask the person to allow writes (Ctrl-b w in the terminal pane)."
            );
        }
        self.sends.insert(
            (agent.to_string(), name.to_string()),
            (t.line_seq, t.chunk_seq),
        );
        let mut bytes = text.as_bytes().to_vec();
        if enter {
            bytes.push(b'\r');
        }
        self.terms[i].write_as(agent, &bytes);
        self.notice(format!("{agent} typed into {name}"));
        Ok(format!(
            "sent to {name}. Use terminal_wait or terminal_read to see the result."
        ))
    }

    pub fn terminal_list(&self) -> String {
        if self.terms.is_empty() {
            return "no shared terminals".into();
        }
        self.terms
            .iter()
            .map(|t| {
                let access = if t.agent_write {
                    "agents may type"
                } else {
                    "read-only for agents"
                };
                let exited = if t.exited { ", exited" } else { "" };
                format!("{}: {}, {access}{exited}", t.name, t.program)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn terminal_log(&self, name: &str, lines: usize) -> Result<String> {
        let t = &self.terms[self.term_idx(name)?];
        let text = fs::read_to_string(&t.log_path)?;
        let all: Vec<&str> = text.lines().collect();
        Ok(all[all.len().saturating_sub(lines)..].join("\n"))
    }
}

/// Output is logged as the line the emulator rendered when a newline arrived, not the raw byte
/// stream: shells redraw the prompt with cursor moves, so stripped raw output is garbled.
/// Full-screen apps (alternate screen) are not logged.
fn finished_line(parser: &vt100::Parser) -> Option<String> {
    let screen = parser.screen();
    if screen.alternate_screen() {
        return None;
    }
    let last = screen.cursor_position().0.checked_sub(1)?;
    let mut first = last;
    while first > 0 && screen.row_wrapped(first - 1) {
        first -= 1;
    }
    let text: String = screen
        .rows(0, screen.size().1.get())
        .skip(first as usize)
        .take((last - first + 1) as usize)
        .collect();
    Some(text.trim_end().to_string())
}

/// Append-only session log; every typed line is stamped with its author.
struct Transcript {
    file: File,
    typed: Vec<(String, String)>,
}

impl Transcript {
    fn line(&mut self, who: &str, mark: char, text: &str) {
        let stamp = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f");
        let _ = writeln!(self.file, "{stamp} {who:<10} {mark} {text}");
    }

    fn input(&mut self, who: &str, bytes: &[u8]) {
        if bytes.first() == Some(&0x1b) {
            return;
        }
        let idx = match self.typed.iter().position(|(w, _)| w == who) {
            Some(idx) => idx,
            None => {
                self.typed.push((who.to_string(), String::new()));
                self.typed.len() - 1
            }
        };
        for ch in String::from_utf8_lossy(bytes).chars() {
            match ch {
                '\r' | '\n' => {
                    let line = std::mem::take(&mut self.typed[idx].1);
                    self.line(who, '>', &line);
                }
                '\x7f' | '\x08' => {
                    self.typed[idx].1.pop();
                }
                c if c < ' ' => {
                    let line = std::mem::take(&mut self.typed[idx].1);
                    self.line(who, '>', &format!("{line}^{}", (c as u8 + b'@') as char));
                }
                c => self.typed[idx].1.push(c),
            }
        }
    }
}

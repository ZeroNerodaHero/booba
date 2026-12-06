//! One `claude -p` process per agent, speaking stream-json on stdin/stdout. Messages queue in an
//! inbox and go in one per turn; permission prompts come back as `can_use_tool` control requests
//! (`--permission-prompt-tool stdio`) and wait for the person's y/n in the TUI.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::thread;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};

use super::{Daemon, Hub, prompts, store};
use crate::proto::{AgentView, Approval, ImageData, Kind, Msg, Role, ServerMsg, Status, now_ms};

/// One user message: text plus any images the person attached.
pub struct Turn {
    pub text: String,
    pub images: Vec<ImageData>,
}

impl From<String> for Turn {
    fn from(text: String) -> Self {
        Turn {
            text,
            images: Vec::new(),
        }
    }
}

pub struct Agent {
    pub view: AgentView,
    pub session_id: String,
    pub has_session: bool,
    pub log: Vec<Msg>,
    pub inbox: VecDeque<Turn>,
    pub busy: bool,
    pub last_result: Option<String>,
    stderr: VecDeque<String>,
    proc: Option<Proc>,
    generation: u64,
    pending: Option<Pending>,
    announced: bool,
    interrupting: bool,
}

struct Proc {
    stdin: ChildStdin,
    child: Child,
}

struct Pending {
    request_id: String,
    input: Value,
    tool_use_id: Option<String>,
}

impl Agent {
    pub fn new(
        id: &str,
        label: &str,
        role: Role,
        parent: Option<&str>,
        objective: Option<u32>,
        cwd: &str,
    ) -> Self {
        Agent {
            view: AgentView {
                id: id.into(),
                label: label.into(),
                role,
                parent: parent.map(Into::into),
                objective,
                status: Status::Idle,
                since: now_ms(),
                cwd: cwd.into(),
                approval: None,
                queued: 0,
            },
            session_id: uuid::Uuid::new_v4().to_string(),
            has_session: false,
            log: Vec::new(),
            inbox: VecDeque::new(),
            busy: false,
            last_result: None,
            stderr: VecDeque::new(),
            proc: None,
            generation: 0,
            pending: None,
            announced: false,
            interrupting: false,
        }
    }

    /// Nothing in flight and nothing queued.
    pub fn settled(&self) -> bool {
        !self.busy && self.inbox.is_empty() && self.pending.is_none()
    }
}

impl Daemon {
    pub fn agent_idx(&self, id: &str) -> Option<usize> {
        self.agents.iter().position(|a| a.view.id == id)
    }

    pub fn agent(&self, id: &str) -> Result<usize> {
        self.agent_idx(id).with_context(|| {
            let ids: Vec<&str> = self.agents.iter().map(|a| a.view.id.as_str()).collect();
            format!(
                "there is no agent called {id}. Agent ids: {}",
                ids.join(", ")
            )
        })
    }

    pub fn add_agent(&mut self, agent: Agent) -> usize {
        self.agents.push(agent);
        let i = self.agents.len() - 1;
        self.publish(i);
        i
    }

    pub fn publish(&mut self, i: usize) {
        let a = &mut self.agents[i];
        a.view.queued = a.inbox.len();
        let agent = a.view.clone();
        self.broadcast(ServerMsg::Agent { agent });
        self.save();
    }

    pub fn set_status(&mut self, i: usize, status: Status) {
        let view = &mut self.agents[i].view;
        if view.status != status {
            view.status = status;
            view.since = now_ms();
        }
    }

    pub fn say(&mut self, i: usize, kind: Kind, text: impl Into<String>) {
        self.say_with_images(i, kind, text.into(), Vec::new());
    }

    fn say_with_images(&mut self, i: usize, kind: Kind, text: String, images: Vec<PathBuf>) {
        let images = images.iter().map(|p| p.display().to_string()).collect();
        let msg = Msg {
            kind,
            text,
            ts: now_ms(),
            images,
        };
        let id = self.agents[i].view.id.clone();
        store::append_log(&self.paths, &id, &msg);
        let log = &mut self.agents[i].log;
        log.push(msg.clone());
        if log.len() > 3000 {
            log.drain(..1000);
        }
        self.broadcast(ServerMsg::Msg { agent: id, msg });
    }

    /// Show `shown` in the agent's pane, queue `turn` for it, and start a turn if it is free.
    pub fn deliver(
        &mut self,
        hub: &Arc<Hub>,
        i: usize,
        kind: Kind,
        shown: String,
        turn: impl Into<Turn>,
    ) {
        self.say(i, kind, shown);
        self.queue(hub, i, turn.into());
    }

    fn queue(&mut self, hub: &Arc<Hub>, i: usize, turn: Turn) {
        self.agents[i].inbox.push_back(turn);
        self.pump(hub, i);
        self.publish(i);
    }

    pub fn prompt_from_person(
        &mut self,
        hub: &Arc<Hub>,
        id: &str,
        text: String,
        images: Vec<ImageData>,
    ) {
        let Some(i) = self.agent_idx(id) else { return };
        if self.agents[i].view.role == Role::Worker {
            self.notice("subagents take orders from their master");
            return;
        }
        let (mut shown, mut sent, mut kept, mut paths) =
            (text.clone(), text, Vec::new(), Vec::new());
        for image in images {
            match save_image(&self.paths.images(), &image, kept.len()) {
                Ok(path) => {
                    shown.push_str(&format!("\n[image: {}]", image.name));
                    // The path lets the agent hand the image to other agents.
                    sent.push_str(&format!(
                        "\n\n[Attached image {}: {}]",
                        kept.len() + 1,
                        path.display()
                    ));
                    kept.push(image);
                    paths.push(path);
                }
                Err(e) => self.notice(format!("could not attach {}: {e:#}", image.name)),
            }
        }
        self.say_with_images(i, Kind::You, shown.trim().to_string(), paths);
        self.queue(
            hub,
            i,
            Turn {
                text: sent.trim().to_string(),
                images: kept,
            },
        );
    }

    fn pump(&mut self, hub: &Arc<Hub>, i: usize) {
        let a = &self.agents[i];
        if a.busy || a.pending.is_some() || a.inbox.is_empty() {
            return;
        }
        if self.agents[i].proc.is_none()
            && let Err(e) = self.spawn_claude(hub, i)
        {
            self.say(i, Kind::Error, format!("could not start claude: {e:#}"));
            self.set_status(i, Status::Error);
            return;
        }
        let Some(turn) = self.agents[i].inbox.pop_front() else {
            return;
        };
        let mut content: Vec<Value> = turn
            .images
            .iter()
            .map(|image| json!({"type": "image", "source": {"type": "base64", "media_type": image.media_type, "data": image.data}}))
            .collect();
        if !turn.text.is_empty() {
            content.push(json!({"type": "text", "text": turn.text}));
        }
        let line = json!({"type": "user", "message": {"role": "user", "content": content}});
        if let Err(e) = self.write_stdin(i, &line) {
            self.agents[i].inbox.push_front(turn);
            self.say(i, Kind::Error, format!("claude is not taking input: {e}"));
            self.set_status(i, Status::Error);
            return;
        }
        self.agents[i].busy = true;
        self.set_status(i, Status::Run);
    }

    fn write_stdin(&mut self, i: usize, value: &Value) -> io::Result<()> {
        let proc = self.agents[i]
            .proc
            .as_mut()
            .ok_or(io::ErrorKind::BrokenPipe)?;
        let mut line = serde_json::to_vec(value)?;
        line.push(b'\n');
        proc.stdin.write_all(&line)?;
        proc.stdin.flush()
    }

    fn spawn_claude(&mut self, hub: &Arc<Hub>, i: usize) -> Result<()> {
        let prompt = prompts::system_prompt(self, i);
        let a = &self.agents[i];
        let id = a.view.id.clone();
        let mcp = json!({"mcpServers": {"booba": {
            "type": "stdio",
            "command": self.exe,
            "args": ["mcp-proxy", "--socket", self.paths.socket(), "--agent", id],
        }}});
        let mut cmd = Command::new(&self.config.claude);
        cmd.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
        ])
        .args([
            "--permission-prompt-tool",
            "stdio",
            "--permission-mode",
            &self.config.permission_mode,
        ])
        .args(["--allowedTools", "mcp__booba"])
        .arg("--append-system-prompt")
        .arg(&prompt)
        .arg("--mcp-config")
        .arg(mcp.to_string())
        .arg("--add-dir")
        .arg(self.paths.images())
        .arg("--name")
        .arg(format!("booba {id}"));
        if let Some(model) = &self.config.model {
            cmd.args(["--model", model]);
        }
        if a.has_session {
            cmd.args(["--resume", &a.session_id]);
        } else {
            cmd.args(["--session-id", &a.session_id]);
        }
        cmd.current_dir(&a.view.cwd)
            .env("BOOBA_AGENT", &id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if std::env::var_os("MCP_TOOL_TIMEOUT").is_none() {
            // agent_wait blocks for up to 30 minutes.
            cmd.env("MCP_TOOL_TIMEOUT", "1900000");
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("run {}", self.config.claude))?;
        let stdin = child.stdin.take().context("claude stdin")?;
        let stdout = child.stdout.take().context("claude stdout")?;
        let stderr = child.stderr.take().context("claude stderr")?;

        let a = &mut self.agents[i];
        a.generation += 1;
        a.announced = false;
        a.stderr.clear();
        a.proc = Some(Proc { stdin, child });
        let generation = a.generation;

        let (hub_out, id_out) = (hub.clone(), id.clone());
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(event) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let mut d = hub_out.lock();
                d.on_claude_event(&hub_out, &id_out, generation, &event);
                drop(d);
                hub_out.changed.notify_all();
            }
            let mut d = hub_out.lock();
            d.on_claude_exit(&hub_out, &id_out, generation);
            drop(d);
            hub_out.changed.notify_all();
        });
        let hub_err = hub.clone();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("[{id}] {line}");
                let mut d = hub_err.lock();
                if let Some(i) = d.agent_idx(&id)
                    && d.agents[i].generation == generation
                {
                    let tail = &mut d.agents[i].stderr;
                    tail.push_back(line);
                    if tail.len() > 20 {
                        tail.pop_front();
                    }
                }
            }
        });
        Ok(())
    }

    fn on_claude_event(&mut self, hub: &Arc<Hub>, id: &str, generation: u64, event: &Value) {
        let Some(i) = self.agent_idx(id) else { return };
        if self.agents[i].generation != generation {
            return;
        }
        let subagent = !event["parent_tool_use_id"].is_null();
        match event["type"].as_str().unwrap_or("") {
            "system" if event["subtype"] == "init" => {
                let a = &mut self.agents[i];
                if let Some(session) = event["session_id"].as_str() {
                    a.session_id = session.to_string();
                }
                a.has_session = true;
                if !std::mem::replace(&mut a.announced, true) {
                    let version = event["claude_code_version"].as_str().unwrap_or("");
                    let model = event["model"].as_str().unwrap_or("?");
                    self.say(i, Kind::Note, format!("claude {version} · {model}"));
                    let booba = event["mcp_servers"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|s| s["name"] == "booba");
                    let status = booba
                        .and_then(|s| s["status"].as_str())
                        .unwrap_or("missing");
                    if status != "connected" && status != "pending" {
                        self.say(
                            i,
                            Kind::Error,
                            format!(
                                "booba tools are unavailable to this agent (mcp server {status})"
                            ),
                        );
                    }
                }
                self.save();
            }
            "assistant" if !subagent => {
                for block in event["message"]["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some("text") => {
                            let text = block["text"].as_str().unwrap_or("").trim();
                            if !text.is_empty() {
                                self.say(i, Kind::Agent, text.to_string());
                            }
                        }
                        Some("tool_use") => {
                            let summary = tool_summary(
                                block["name"].as_str().unwrap_or("?"),
                                &block["input"],
                            );
                            self.say(i, Kind::Tool, summary);
                        }
                        _ => {}
                    }
                }
            }
            "user" if !subagent => {
                for block in event["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] != "tool_result" {
                        continue;
                    }
                    if block["is_error"] == true {
                        let text = tool_result_text(&block["content"]);
                        self.say(i, Kind::Error, clip(&text, 400));
                    }
                    let images = self.keep_result_images(i, &block["content"]);
                    if !images.is_empty() {
                        let text = if images.len() == 1 {
                            "image".to_string()
                        } else {
                            format!("{} images", images.len())
                        };
                        self.say_with_images(i, Kind::Tool, text, images);
                    }
                }
            }
            "control_request" => self.on_control_request(i, event),
            "control_cancel_request" => {
                let a = &mut self.agents[i];
                if a.pending
                    .as_ref()
                    .is_some_and(|p| Some(p.request_id.as_str()) == event["request_id"].as_str())
                {
                    a.pending = None;
                    a.view.approval = None;
                    self.set_status(i, Status::Run);
                    self.say(i, Kind::Note, "approval no longer needed");
                    self.publish(i);
                }
            }
            "result" => {
                let is_error = event["is_error"] == true;
                let result = event["result"].as_str().map(str::to_string);
                let a = &mut self.agents[i];
                a.busy = false;
                a.pending = None;
                a.view.approval = None;
                a.last_result = result
                    .clone()
                    .or_else(|| event["subtype"].as_str().map(str::to_string));
                let interrupted = std::mem::take(&mut a.interrupting);
                if is_error && !interrupted {
                    let subtype = event["subtype"].as_str().unwrap_or("error");
                    self.say(
                        i,
                        Kind::Error,
                        format!("turn ended with {subtype}: {}", result.unwrap_or_default()),
                    );
                }
                let done = match self.agents[i].view.role {
                    Role::Worker => true,
                    Role::Master => self.objectives.iter().any(|o| o.master == id && o.done),
                    Role::Meta => false,
                };
                self.set_status(i, if done { Status::Done } else { Status::Idle });
                self.pump(hub, i);
                self.publish(i);
            }
            "rate_limit_event" => {
                let info = &event["rate_limit_info"];
                if let Some(status) = info["status"].as_str()
                    && status != "allowed"
                {
                    let kind = info["rateLimitType"].as_str().unwrap_or("usage");
                    self.say(i, Kind::Note, format!("rate limit ({kind}): {status}"));
                }
            }
            _ => {}
        }
    }

    fn keep_result_images(&mut self, i: usize, content: &Value) -> Vec<PathBuf> {
        let name = self.agents[i].view.id.replace('/', "-");
        let mut kept = Vec::new();
        for item in content
            .as_array()
            .into_iter()
            .flatten()
            .filter(|b| b["type"] == "image" && b["source"]["type"] == "base64")
        {
            let image = ImageData {
                name: name.clone(),
                media_type: item["source"]["media_type"]
                    .as_str()
                    .unwrap_or("")
                    .to_string(),
                data: item["source"]["data"].as_str().unwrap_or("").to_string(),
            };
            match save_image(&self.paths.images(), &image, kept.len()) {
                Ok(path) => kept.push(path),
                Err(e) => self.say(
                    i,
                    Kind::Error,
                    format!("could not keep an image a tool returned: {e:#}"),
                ),
            }
        }
        kept
    }

    fn on_control_request(&mut self, i: usize, event: &Value) {
        let request_id = event["request_id"].as_str().unwrap_or_default().to_string();
        let request = &event["request"];
        if request["subtype"] != "can_use_tool" {
            // Hooks and SDK-hosted MCP servers are not used here; answer so claude doesn't stall.
            let reply = json!({"type": "control_response", "response": {"subtype": "error", "request_id": request_id, "error": "not supported by booba"}});
            let _ = self.write_stdin(i, &reply);
            return;
        }
        let summary = tool_summary(
            request["tool_name"].as_str().unwrap_or("?"),
            &request["input"],
        );
        let a = &mut self.agents[i];
        a.pending = Some(Pending {
            request_id: request_id.clone(),
            input: request["input"].clone(),
            tool_use_id: request["tool_use_id"].as_str().map(str::to_string),
        });
        a.view.approval = Some(Approval {
            request_id,
            summary: summary.clone(),
        });
        let id = a.view.id.clone();
        self.set_status(i, Status::Ask);
        self.say(i, Kind::Note, format!("needs approval: {summary}"));
        self.notice(format!("{id} needs approval: {summary}"));
        self.publish(i);
    }

    pub fn approve(&mut self, hub: &Arc<Hub>, id: &str, request_id: &str, allow: bool) {
        let Some(i) = self.agent_idx(id) else { return };
        let Some(pending) = self.agents[i]
            .pending
            .take_if(|p| p.request_id == request_id)
        else {
            return;
        };
        let mut response = if allow {
            json!({"behavior": "allow", "updatedInput": pending.input})
        } else {
            json!({"behavior": "deny", "message": "The person denied this in booba. Ask them or try something else."})
        };
        if let Some(tool_use_id) = pending.tool_use_id {
            response["toolUseID"] = json!(tool_use_id);
        }
        let reply = json!({"type": "control_response", "response": {"subtype": "success", "request_id": pending.request_id, "response": response}});
        self.agents[i].view.approval = None;
        if let Err(e) = self.write_stdin(i, &reply) {
            self.say(
                i,
                Kind::Error,
                format!("could not answer the approval: {e}"),
            );
        }
        self.set_status(i, Status::Run);
        self.say(i, Kind::Note, if allow { "allowed" } else { "denied" });
        self.pump(hub, i);
        self.publish(i);
    }

    pub fn interrupt(&mut self, id: &str) {
        let Some(i) = self.agent_idx(id) else { return };
        if !self.agents[i].busy {
            return;
        }
        let request = json!({"type": "control_request", "request_id": uuid::Uuid::new_v4().to_string(), "request": {"subtype": "interrupt"}});
        let dropped = self.agents[i].inbox.len();
        self.agents[i].inbox.clear();
        self.agents[i].interrupting = true;
        match self.write_stdin(i, &request) {
            Ok(()) if dropped > 0 => self.say(
                i,
                Kind::Note,
                format!("interrupted, dropped {dropped} queued message(s)"),
            ),
            Ok(()) => self.say(i, Kind::Note, "interrupted"),
            Err(e) => self.say(i, Kind::Error, format!("could not interrupt: {e}")),
        }
        self.publish(i);
    }

    fn on_claude_exit(&mut self, hub: &Arc<Hub>, id: &str, generation: u64) {
        let Some(i) = self.agent_idx(id) else { return };
        let a = &mut self.agents[i];
        if a.generation != generation {
            return;
        }
        if let Some(mut proc) = a.proc.take() {
            thread::spawn(move || {
                let _ = proc.child.wait();
            });
        }
        a.pending = None;
        a.view.approval = None;
        if std::mem::replace(&mut a.busy, false) {
            let tail: Vec<&str> = a
                .stderr
                .iter()
                .rev()
                .take(6)
                .rev()
                .map(String::as_str)
                .collect();
            let detail = if tail.is_empty() {
                "no error output".to_string()
            } else {
                tail.join("\n")
            };
            self.say(i, Kind::Error, format!("claude exited mid-turn: {detail}"));
            self.set_status(i, Status::Error);
        } else {
            self.pump(hub, i);
        }
        self.publish(i);
    }

    pub fn stop_process(&mut self, i: usize) {
        let a = &mut self.agents[i];
        a.generation += 1;
        if let Some(mut proc) = a.proc.take() {
            let _ = proc.child.kill();
            thread::spawn(move || {
                let _ = proc.child.wait();
            });
        }
        a.busy = false;
        a.pending = None;
        a.view.approval = None;
    }
}

pub fn tool_summary(name: &str, input: &Value) -> String {
    let s = |key: &str| input[key].as_str().unwrap_or("").to_string();
    match name {
        "Bash" => format!("$ {}", s("command").lines().next().unwrap_or("")),
        "Read" => format!("read {}", s("file_path")),
        "Write" => format!("write {}", s("file_path")),
        "Edit" | "MultiEdit" => format!("edit {}", s("file_path")),
        "NotebookEdit" => format!("edit {}", s("notebook_path")),
        "Grep" => format!("grep {}", s("pattern")),
        "Glob" => format!("glob {}", s("pattern")),
        "WebFetch" => format!("fetch {}", s("url")),
        "WebSearch" => format!("search {}", s("query")),
        "TodoWrite" => "update todo list".into(),
        "Task" | "Agent" => format!("subagent: {}", s("description")),
        "ToolSearch" => {
            let query = s("query");
            let tools: Vec<&str> = query
                .strip_prefix("select:")
                .unwrap_or(&query)
                .split(',')
                .map(|t| t.trim().trim_start_matches("mcp__booba__"))
                .collect();
            format!("load tools: {}", tools.join(", "))
        }
        _ => match name.strip_prefix("mcp__booba__") {
            Some(tool) => booba_tool_summary(tool, input),
            None => format!("{name} {}", clip(&input.to_string(), 80)),
        },
    }
}

fn booba_tool_summary(tool: &str, input: &Value) -> String {
    let s = |key: &str| one_line(input[key].as_str().unwrap_or(""));
    match tool {
        "objective_create" => format!("objective_create {}", s("title")),
        "worker_spawn" => format!("worker_spawn {}", clip(&s("task"), 90)),
        "agent_send" => format!("agent_send {}: {}", s("agent"), clip(&s("message"), 70)),
        "agent_wait" => {
            let ids: Vec<&str> = input["agents"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            format!("agent_wait {}", ids.join(" "))
        }
        "agent_read" | "agent_status" => format!("{tool} {}", s("agent")),
        "objective_done" => format!("objective_done {}", clip(&s("summary"), 90)),
        "terminal_open" => format!("terminal_open {} {}", s("name"), s("command")),
        "terminal_send" => format!("terminal_send {} '{}'", s("name"), clip(&s("text"), 70)),
        "terminal_wait" => format!("terminal_wait {} /{}/", s("name"), s("pattern")),
        _ => format!("{tool} {}", s("name")),
    }
}

/// Collapses whitespace and shows control characters as ^X so a summary stays on one row.
fn one_line(s: &str) -> String {
    let visible: String = s
        .chars()
        .map(|c| {
            if c.is_control() && !c.is_whitespace() {
                format!("^{}", (c as u8 ^ 0x40) as char)
            } else {
                c.to_string()
            }
        })
        .collect();
    visible.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

pub fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    match s.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &s[..cut]),
        None => s.to_string(),
    }
}

fn save_image(dir: &Path, image: &ImageData, n: usize) -> Result<PathBuf> {
    let ext = match image.media_type.as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        other => bail!("unsupported image type {other}"),
    };
    let stem = Path::new(&image.name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    let path = dir.join(format!("{}-{n}-{stem}.{ext}", now_ms()));
    fs::create_dir_all(dir)?;
    fs::write(
        &path,
        B64.decode(&image.data)
            .context("image data is not base64")?,
    )?;
    Ok(path)
}

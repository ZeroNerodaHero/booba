//! The `booba` MCP server. Each agent's claude starts `booba mcp-proxy`, which pipes stdio
//! JSON-RPC to the daemon socket, so tools run inside the daemon and know who is calling.

use std::io::{self, BufRead, BufReader};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Value, json};

use super::agents::{Agent, clip};
use super::{Daemon, Hub};
use crate::proto::{ClientMsg, Kind, ObjectiveView, Role, ServerMsg, Status, now_ms, write_line};

pub fn proxy(socket: &Path, agent: &str) -> Result<()> {
    let stream =
        UnixStream::connect(socket).with_context(|| format!("connect {}", socket.display()))?;
    let mut up = stream.try_clone()?;
    write_line(
        &mut up,
        &ClientMsg::Mcp {
            agent: agent.to_string(),
        },
    )?;
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut up);
        let _ = up.shutdown(Shutdown::Write);
    });
    let mut down = stream;
    io::copy(&mut down, &mut io::stdout().lock())?;
    Ok(())
}

pub fn serve(
    hub: &Arc<Hub>,
    agent: String,
    reader: BufReader<UnixStream>,
    stream: UnixStream,
) -> Result<()> {
    let out = Arc::new(Mutex::new(stream));
    for line in reader.lines() {
        let line = line?;
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(id) = request.get("id").cloned() else {
            continue;
        };
        if !request["method"].is_string() {
            continue;
        }
        let (hub, agent, out) = (hub.clone(), agent.clone(), out.clone());
        // Tools like agent_wait block, so every request gets its own thread.
        thread::spawn(move || {
            let reply = match respond(&hub, &agent, &request) {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err((code, message)) => {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
                }
            };
            let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
            let _ = write_line(&mut *out, &reply);
        });
    }
    Ok(())
}

fn respond(hub: &Arc<Hub>, agent: &str, request: &Value) -> Result<Value, (i64, String)> {
    let params = &request["params"];
    match request["method"].as_str().unwrap_or("") {
        "initialize" => Ok(json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "booba", "version": env!("CARGO_PKG_VERSION")},
        })),
        "ping" => Ok(json!({})),
        "tools/list" => {
            let role = role_of(hub, agent).ok_or((-32602, format!("unknown agent {agent}")))?;
            let tools: Vec<Value> = tools()
                .into_iter()
                .filter(|(roles, _)| roles.contains(&role))
                .map(|(_, tool)| tool)
                .collect();
            Ok(json!({"tools": tools}))
        }
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let (text, is_error) = match call(hub, agent, name, &params["arguments"]) {
                Ok(text) => (text, false),
                Err(e) => (format!("{e:#}"), true),
            };
            Ok(json!({"content": [{"type": "text", "text": text}], "isError": is_error}))
        }
        method => Err((-32601, format!("method not found: {method}"))),
    }
}

fn role_of(hub: &Hub, agent: &str) -> Option<Role> {
    let d = hub.lock();
    d.agent_idx(agent).map(|i| d.agents[i].view.role)
}

const META: &[Role] = &[Role::Meta];
const MASTER: &[Role] = &[Role::Master];
const LEADS: &[Role] = &[Role::Meta, Role::Master];
const ALL: &[Role] = &[Role::Meta, Role::Master, Role::Worker];

fn tools() -> Vec<(&'static [Role], Value)> {
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| json!({"name": name, "description": description, "inputSchema": {"type": "object", "properties": properties, "required": required}});
    let string = |description: &str| json!({"type": "string", "description": description});
    let integer = |description: &str| json!({"type": "integer", "description": description});
    let agent_id = string("Agent id, e.g. \"fix-auth\" or \"fix-auth/w1\".");
    let term_name = string("Terminal name, e.g. \"prod\".");
    vec![
        (
            META,
            tool(
                "objective_create",
                "Start a new objective with its own master agent, which plans the work and spawns workers. Returns the master's agent id.",
                json!({
                    "title": string("Short name, e.g. \"fix auth timeouts\". The master's id is a shortened slug of it, so use the id this returns."),
                    "brief": string("Everything the master needs: the goal, context, constraints, and what done looks like."),
                    "folder": string("The project folder this objective works in, absolute or relative to the workspace. The master and its workers run there. Default: the workspace itself."),
                }),
                &["title", "brief"],
            ),
        ),
        (
            META,
            tool(
                "objective_list",
                "List objectives with their master's status and latest report.",
                json!({}),
                &[],
            ),
        ),
        (
            MASTER,
            tool(
                "objective_done",
                "Mark your objective complete once the work is finished and checked.",
                json!({"summary": string("One or two sentences on what was done.")}),
                &["summary"],
            ),
        ),
        (
            MASTER,
            tool(
                "worker_spawn",
                "Start a worker agent on a self-contained task. Returns the worker id right away; use agent_wait to collect its report.",
                json!({
                    "task": string("Complete instructions. The worker sees nothing else, so include paths, context, and what to report back."),
                    "label": string("Two or three words for the person's task tree, e.g. \"repro timeout\"."),
                    "isolated": {"type": "boolean", "description": "Run in a new git worktree and branch so its edits can't collide with other agents. Default false."},
                }),
                &["task"],
            ),
        ),
        (
            LEADS,
            tool(
                "agent_wait",
                "Wait until the given agents finish their current work, then return each one's final report. An agent waiting on the person's approval keeps this waiting.",
                json!({
                    "agents": {"type": "array", "items": {"type": "string"}, "description": "Agent ids, e.g. [\"fix-auth/w1\", \"fix-auth/w2\"]."},
                    "timeout_seconds": integer("Stop waiting after this long and report status instead. Default 600, max 1800."),
                }),
                &["agents"],
            ),
        ),
        (
            LEADS,
            tool(
                "agent_status",
                "Status of one agent, or of every agent when agent is omitted.",
                json!({"agent": agent_id.clone()}),
                &[],
            ),
        ),
        (
            LEADS,
            tool(
                "agent_read",
                "Read an agent's recent messages and tool calls.",
                json!({"agent": agent_id.clone(), "last": integer("How many entries. Default 20.")}),
                &["agent"],
            ),
        ),
        (
            LEADS,
            tool(
                "agent_send",
                "Send a message to an agent; it is queued if the agent is busy. Meta can message masters; masters can message their own workers and meta.",
                json!({"agent": agent_id, "message": string("The message.")}),
                &["agent", "message"],
            ),
        ),
        (
            ALL,
            tool(
                "terminal_list",
                "List shared terminals. The person sees them in their terminal pane, and everything typed or printed is logged.",
                json!({}),
                &[],
            ),
        ),
        (
            LEADS,
            tool(
                "terminal_open",
                "Open a shared terminal running a shell in the workspace, optionally typing a first command such as \"ssh prod\".",
                json!({"name": term_name.clone(), "command": string("First command to type, e.g. \"ssh prod\".")}),
                &["name"],
            ),
        ),
        (
            ALL,
            tool(
                "terminal_read",
                "What is on a terminal's screen right now.",
                json!({"name": term_name.clone()}),
                &["name"],
            ),
        ),
        (
            ALL,
            tool(
                "terminal_log",
                "The last lines of a terminal's log, including who typed each command.",
                json!({"name": term_name.clone(), "lines": integer("How many lines. Default 100.")}),
                &["name"],
            ),
        ),
        (
            ALL,
            tool(
                "terminal_send",
                "Type into a shared terminal as yourself. Only works while the person allows agent writes. Presses Enter after the text unless enter is false; send control keys as escapes, e.g. \"\\u0003\" for Ctrl-C.",
                json!({"name": term_name.clone(), "text": string("Text to type."), "enter": {"type": "boolean", "description": "Press Enter after the text. Default true."}}),
                &["name", "text"],
            ),
        ),
        (
            ALL,
            tool(
                "terminal_wait",
                "Wait for output matching a regex (checked against output since your last terminal_send), then return the matching line and the screen.",
                json!({
                    "name": term_name,
                    "pattern": string("Regex, e.g. \"\\\\$ $\" for a shell prompt or \"password:\"."),
                    "timeout_seconds": integer("Default 60, max 600."),
                }),
                &["name", "pattern"],
            ),
        ),
    ]
}

fn call(hub: &Arc<Hub>, agent: &str, tool: &str, args: &Value) -> Result<String> {
    let role = role_of(hub, agent).with_context(|| format!("unknown agent {agent}"))?;
    if !tools()
        .iter()
        .any(|(roles, t)| t["name"] == tool && roles.contains(&role))
    {
        bail!("{tool} is not available to {agent}");
    }
    let text = |key: &str| {
        args[key]
            .as_str()
            .map(str::to_string)
            .with_context(|| format!("{key} is required"))
    };
    let number =
        |key: &str, default: u64, max: u64| args[key].as_u64().unwrap_or(default).clamp(1, max);
    match tool {
        "objective_create" => {
            let (title, brief) = (text("title")?, text("brief")?);
            hub.lock()
                .create_objective(hub, &title, &brief, args["folder"].as_str())
        }
        "objective_list" => Ok(hub.lock().objective_report()),
        "objective_done" => hub.lock().objective_done(agent, &text("summary")?),
        "worker_spawn" => {
            let task = text("task")?;
            let (id, worktree) = hub.lock().reserve_worker(
                agent,
                args["label"].as_str(),
                &task,
                args["isolated"] == true,
            );
            if let Some((folder, path)) = &worktree {
                let added = add_worktree(folder, path);
                let mut d = hub.lock();
                let i = d.agent(&id)?;
                match added {
                    Ok(cwd) => d.agents[i].view.cwd = cwd.display().to_string(),
                    Err(e) => {
                        d.say(i, Kind::Error, format!("{e:#}"));
                        d.set_status(i, Status::Error);
                        d.publish(i);
                        return Err(e);
                    }
                }
            }
            hub.lock().start_worker(hub, &id, agent, &task)
        }
        "agent_status" => hub.lock().status_report(args["agent"].as_str()),
        "agent_read" => hub
            .lock()
            .read_report(&text("agent")?, number("last", 20, 200) as usize),
        "agent_send" => {
            let (to, message) = (text("agent")?, text("message")?);
            hub.lock().send_from_agent(hub, agent, &to, &message)
        }
        "agent_wait" => {
            let ids: Vec<String> = args["agents"]
                .as_array()
                .context("agents is required")?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            wait_agents(
                hub,
                agent,
                &ids,
                Duration::from_secs(number("timeout_seconds", 600, 1800)),
            )
        }
        "terminal_list" => Ok(hub.lock().terminal_list()),
        "terminal_open" => {
            let name = text("name")?;
            let command = args["command"].as_str().filter(|c| !c.trim().is_empty());
            hub.lock().open_term(hub, &name, command, agent)?;
            Ok(format!(
                "Opened terminal {name}; the person can see it. Use terminal_read to look at it."
            ))
        }
        "terminal_read" => {
            let name = text("name")?;
            let d = hub.lock();
            Ok(d.terms[d.term_idx(&name)?].screen_text())
        }
        "terminal_log" => hub
            .lock()
            .terminal_log(&text("name")?, number("lines", 100, 2000) as usize),
        "terminal_send" => {
            let (name, input) = (text("name")?, text("text")?);
            hub.lock()
                .terminal_send(agent, &name, &input, args["enter"] != false)
        }
        "terminal_wait" => {
            let (name, pattern) = (text("name")?, text("pattern")?);
            wait_terminal(
                hub,
                agent,
                &name,
                &pattern,
                Duration::from_secs(number("timeout_seconds", 60, 600)),
            )
        }
        _ => bail!("unknown tool {tool}"),
    }
}

/// Checks out `folder`'s repository at `path` and returns where `folder` sits inside that checkout.
fn add_worktree(folder: &Path, path: &Path) -> Result<PathBuf> {
    let git = |args: &[&str]| -> Result<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(folder)
            .args(args)
            .output()?;
        if !output.status.success() {
            bail!(
                "git {} failed: {}",
                args[0],
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let prefix = git(&["rev-parse", "--show-prefix"])?;
    git(&[
        "worktree",
        "add",
        "-b",
        &format!("wip/{name}"),
        &path.to_string_lossy(),
        "HEAD",
    ])?;
    Ok(path.join(prefix))
}

fn wait_agents(hub: &Arc<Hub>, caller: &str, ids: &[String], timeout: Duration) -> Result<String> {
    if ids.is_empty() {
        bail!("agents is empty");
    }
    let deadline = Instant::now() + timeout;
    let mut d = hub.lock();
    let role = d.agents[d.agent(caller)?].view.role;
    for id in ids {
        let target = &d.agents[d.agent(id)?].view;
        let allowed = match role {
            Role::Meta => target.role == Role::Master,
            Role::Master => target.parent.as_deref() == Some(caller),
            Role::Worker => false,
        };
        if !allowed {
            bail!(
                "{caller} can't wait on {id}: meta waits on masters, masters wait on their own workers"
            );
        }
    }
    loop {
        let busy = ids
            .iter()
            .any(|id| d.agent_idx(id).is_some_and(|i| !d.agents[i].settled()));
        let now = Instant::now();
        if !busy || now >= deadline {
            break;
        }
        d = hub.wait(d, deadline - now);
    }
    let reports: Vec<String> = ids
        .iter()
        .map(|id| {
            let a = &d.agents[d.agent_idx(id).unwrap_or(0)];
            if a.settled() {
                format!("{id} ({}):\n{}", a.view.status.label(), a.last_result.as_deref().unwrap_or("(no report)"))
            } else {
                format!("{id}: still {} after {}s. Call agent_wait again, or agent_read to see what it is doing.", a.view.status.label(), timeout.as_secs())
            }
        })
        .collect();
    Ok(reports.join("\n\n"))
}

fn wait_terminal(
    hub: &Arc<Hub>,
    agent: &str,
    name: &str,
    pattern: &str,
    timeout: Duration,
) -> Result<String> {
    let re = Regex::new(pattern).or_else(|_| Regex::new(&regex::escape(pattern)))?;
    let deadline = Instant::now() + timeout;
    let key = (agent.to_string(), name.to_string());
    let mut d = hub.lock();
    let t = &d.terms[d.term_idx(name)?];
    let since = d
        .sends
        .get(&key)
        .copied()
        .unwrap_or((t.line_seq, t.chunk_seq));
    loop {
        let t = &d.terms[d.term_idx(name)?];
        if let Some(line) = t.find(&re, since) {
            let (mark, screen) = ((t.line_seq, t.chunk_seq), t.screen_text());
            d.sends.insert(key, mark);
            return Ok(format!("matched: {}\n\n{screen}", line.trim_end()));
        }
        if t.exited {
            return Ok(format!(
                "terminal exited before /{pattern}/ appeared.\n\n{}",
                t.screen_text()
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(format!(
                "no match for /{pattern}/ after {}s.\n\n{}",
                timeout.as_secs(),
                t.screen_text()
            ));
        }
        d = hub.wait(d, deadline - now);
    }
}

impl Daemon {
    pub fn create_objective(
        &mut self,
        hub: &Arc<Hub>,
        title: &str,
        brief: &str,
        folder: Option<&str>,
    ) -> Result<String> {
        let folder = self.resolve_folder(folder)?;
        let number = self.objectives.iter().map(|o| o.number).max().unwrap_or(0) + 1;
        let base = slugify(title);
        let mut slug = base.clone();
        let mut n = 2;
        while slug == "meta" || self.agent_idx(&slug).is_some() {
            slug = format!("{base}-{n}");
            n += 1;
        }
        let objective = ObjectiveView {
            number,
            slug: slug.clone(),
            title: title.trim().to_string(),
            master: slug.clone(),
            done: false,
        };
        self.objectives.push(objective.clone());
        self.broadcast(ServerMsg::Objective { objective });
        let i = self.add_agent(Agent::new(
            &slug,
            &slug,
            Role::Master,
            Some("meta"),
            Some(number),
            &folder.display().to_string(),
        ));
        let text = format!(
            "Objective #{number}: {}\n\nBrief from the meta agent:\n{brief}",
            title.trim()
        );
        self.deliver(hub, i, Kind::From, format!("meta: {brief}"), text);
        Ok(format!(
            "Started objective #{number} with master agent \"{slug}\" in {}. The person can talk to it directly. Follow it with agent_status or agent_read; agent_wait([\"{slug}\"]) blocks until it finishes its turn.",
            folder.display()
        ))
    }

    fn resolve_folder(&self, folder: Option<&str>) -> Result<PathBuf> {
        let Some(folder) = folder.map(str::trim).filter(|f| !f.is_empty()) else {
            return Ok(self.paths.root.clone());
        };
        let path = match (folder.strip_prefix("~/"), std::env::var_os("HOME")) {
            (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
            _ => self.paths.root.join(folder),
        };
        let path = path
            .canonicalize()
            .with_context(|| format!("folder {} doesn't exist", path.display()))?;
        if !path.is_dir() {
            bail!("{} is a file, not a folder", path.display());
        }
        Ok(path)
    }

    pub fn objective_done(&mut self, master: &str, summary: &str) -> Result<String> {
        let objective = self
            .objectives
            .iter_mut()
            .find(|o| o.master == master)
            .context("you don't own an objective")?;
        objective.done = true;
        let objective = objective.clone();
        self.broadcast(ServerMsg::Objective {
            objective: objective.clone(),
        });
        if let Some(meta) = self.agent_idx("meta") {
            self.say(
                meta,
                Kind::Note,
                format!("#{} {} done: {summary}", objective.number, objective.slug),
            );
        }
        self.save();
        Ok("Marked done. Now tell the person what changed.".into())
    }

    /// Adds the worker in its master's folder. For isolated workers it also returns that folder
    /// and the worktree path to check out, which becomes the worker's folder.
    fn reserve_worker(
        &mut self,
        master: &str,
        label: Option<&str>,
        task: &str,
        isolated: bool,
    ) -> (String, Option<(PathBuf, PathBuf)>) {
        let n = self
            .agents
            .iter()
            .filter(|a| a.view.parent.as_deref() == Some(master))
            .count()
            + 1;
        let id = format!("{master}/w{n}");
        let words = label.map(str::to_string).unwrap_or_else(|| {
            task.split_whitespace()
                .take(3)
                .collect::<Vec<_>>()
                .join(" ")
        });
        let label = format!("w{n} {}", clip(&words, 24));
        let folder = self.master_folder(master);
        let worktree = isolated.then(|| {
            (
                folder.clone(),
                self.paths.worktrees().join(format!("{master}-w{n}")),
            )
        });
        let cwd = worktree
            .as_ref()
            .map_or(&folder, |(_, path)| path)
            .display()
            .to_string();
        self.add_agent(Agent::new(
            &id,
            &label,
            Role::Worker,
            Some(master),
            None,
            &cwd,
        ));
        (id, worktree)
    }

    fn master_folder(&self, master: &str) -> PathBuf {
        self.agent_idx(master).map_or_else(
            || self.paths.root.clone(),
            |i| PathBuf::from(&self.agents[i].view.cwd),
        )
    }

    fn start_worker(
        &mut self,
        hub: &Arc<Hub>,
        id: &str,
        master: &str,
        task: &str,
    ) -> Result<String> {
        let i = self.agent(id)?;
        let cwd = self.agents[i].view.cwd.clone();
        self.deliver(
            hub,
            i,
            Kind::From,
            format!("{master}: {task}"),
            task.to_string(),
        );
        let place = if Path::new(&cwd) == self.master_folder(master) {
            String::new()
        } else {
            format!(" in worktree {cwd}")
        };
        Ok(format!(
            "Started worker {id}{place}. Collect its report with agent_wait([\"{id}\"])."
        ))
    }

    pub fn status_report(&self, target: Option<&str>) -> Result<String> {
        let indices = match target {
            Some(id) => vec![self.agent(id)?],
            None => (0..self.agents.len()).collect(),
        };
        let now = now_ms();
        let lines: Vec<String> = indices
            .into_iter()
            .map(|i| {
                let a = &self.agents[i];
                let v = &a.view;
                let role = match v.role {
                    Role::Meta => "meta",
                    Role::Master => "master",
                    Role::Worker => "worker",
                };
                let mut line = format!(
                    "{} ({role}): {} for {}s",
                    v.id,
                    v.status.label(),
                    (now - v.since).max(0) / 1000
                );
                if let Some(approval) = &v.approval {
                    line.push_str(&format!(
                        ", waiting for the person to approve: {}",
                        approval.summary
                    ));
                }
                if !a.inbox.is_empty() {
                    line.push_str(&format!(", {} message(s) queued", a.inbox.len()));
                }
                if let Some(report) = &a.last_result {
                    line.push_str(&format!("\n  last report: {}", clip(report, 300)));
                }
                line
            })
            .collect();
        Ok(lines.join("\n"))
    }

    pub fn objective_report(&self) -> String {
        if self.objectives.is_empty() {
            return "no objectives yet".into();
        }
        let lines: Vec<String> = self
            .objectives
            .iter()
            .map(|o| {
                let master = self.agent_idx(&o.master).map(|i| &self.agents[i]);
                let state = if o.done { "done" } else { master.map_or("?", |a| a.view.status.label()) };
                let workers: Vec<&Agent> = self.agents.iter().filter(|a| a.view.parent.as_deref() == Some(o.master.as_str())).collect();
                let running = workers.iter().filter(|a| !a.settled()).count();
                let report = master.and_then(|a| a.last_result.as_deref()).map_or("(none yet)".to_string(), |r| clip(r, 300));
                let folder = master.map_or("?", |a| a.view.cwd.as_str());
                format!(
                    "#{} {} (master {}): {state}, {} workers, {running} working\n  {}\n  folder: {folder}\n  last report: {report}",
                    o.number,
                    o.slug,
                    o.master,
                    workers.len(),
                    o.title
                )
            })
            .collect();
        lines.join("\n")
    }

    pub fn read_report(&self, target: &str, last: usize) -> Result<String> {
        let a = &self.agents[self.agent(target)?];
        let lines: Vec<String> = a.log[a.log.len().saturating_sub(last)..]
            .iter()
            .map(|m| {
                let who = match m.kind {
                    Kind::You => "person",
                    Kind::From => "message",
                    Kind::Agent => "agent",
                    Kind::Tool => "tool",
                    Kind::Error => "error",
                    Kind::Note => "note",
                };
                format!("[{who}] {}", clip(&m.text, 1500))
            })
            .collect();
        Ok(if lines.is_empty() {
            format!("{target} has no messages yet")
        } else {
            lines.join("\n")
        })
    }

    pub fn send_from_agent(
        &mut self,
        hub: &Arc<Hub>,
        from: &str,
        to: &str,
        message: &str,
    ) -> Result<String> {
        let i = self.agent(to)?;
        let from_role = self.agents[self.agent(from)?].view.role;
        let target = &self.agents[i].view;
        let allowed = match from_role {
            Role::Meta => target.role == Role::Master,
            Role::Master => target.id == "meta" || target.parent.as_deref() == Some(from),
            Role::Worker => false,
        };
        if !allowed {
            bail!(
                "{from} can't message {to}: meta talks to masters, masters talk to their own workers and to meta"
            );
        }
        let busy = !self.agents[i].settled();
        self.deliver(
            hub,
            i,
            Kind::From,
            format!("{from}: {message}"),
            format!("Message from {from}:\n\n{message}"),
        );
        Ok(if busy {
            format!("Queued for {to}; it will read it after its current turn.")
        } else {
            format!("Sent to {to}.")
        })
    }
}

pub fn slugify(title: &str) -> String {
    let mut slug = String::new();
    for word in title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let next = if slug.is_empty() {
            word.to_ascii_lowercase()
        } else {
            format!("{slug}-{}", word.to_ascii_lowercase())
        };
        if next.len() > 18 {
            if slug.is_empty() {
                slug = next[..18].to_string();
            }
            break;
        }
        slug = next;
    }
    if slug.is_empty() {
        "objective".to_string()
    } else {
        slug
    }
}

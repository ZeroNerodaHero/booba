//! `state.json` holds the agent tree and objectives; each agent's pane is an append-only JSONL
//! file. Claude keeps the conversations themselves, so agents resume with `--resume`.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::Daemon;
use super::agents::Agent;
use crate::paths::Paths;
use crate::proto::{Msg, ObjectiveView, Role, Status};

#[derive(Serialize, Deserialize)]
struct State {
    agents: Vec<AgentRecord>,
    objectives: Vec<ObjectiveView>,
}

#[derive(Serialize, Deserialize)]
struct AgentRecord {
    id: String,
    label: String,
    role: Role,
    parent: Option<String>,
    objective: Option<u32>,
    cwd: String,
    session_id: String,
    has_session: bool,
    status: Status,
    last_result: Option<String>,
}

pub fn load(d: &mut Daemon) -> Result<()> {
    match fs::read(d.paths.state()) {
        Ok(bytes) => {
            let state: State = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse {}", d.paths.state().display()))?;
            for r in state.agents {
                let mut agent = Agent::new(
                    &r.id,
                    &r.label,
                    r.role,
                    r.parent.as_deref(),
                    r.objective,
                    &r.cwd,
                );
                agent.session_id = r.session_id;
                agent.has_session = r.has_session;
                agent.view.status = match r.status {
                    Status::Run | Status::Ask => Status::Idle,
                    status => status,
                };
                agent.last_result = r.last_result;
                agent.log = read_log(&d.paths, &r.id, 1000);
                d.agents.push(agent);
            }
            d.objectives = state.objectives;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if d.agent_idx("meta").is_none() {
        let root = d.paths.root.display().to_string();
        d.agents
            .insert(0, Agent::new("meta", "meta", Role::Meta, None, None, &root));
    }
    Ok(())
}

pub fn save(d: &Daemon) {
    let state = State {
        agents: d
            .agents
            .iter()
            .map(|a| AgentRecord {
                id: a.view.id.clone(),
                label: a.view.label.clone(),
                role: a.view.role,
                parent: a.view.parent.clone(),
                objective: a.view.objective,
                cwd: a.view.cwd.clone(),
                session_id: a.session_id.clone(),
                has_session: a.has_session,
                status: a.view.status,
                last_result: a.last_result.clone(),
            })
            .collect(),
        objectives: d.objectives.clone(),
    };
    let path = d.paths.state();
    let tmp = path.with_extension("json.tmp");
    let written = serde_json::to_vec_pretty(&state)
        .map_err(std::io::Error::from)
        .and_then(|bytes| fs::write(&tmp, bytes));
    if let Err(e) = written.and_then(|()| fs::rename(&tmp, &path)) {
        eprintln!("could not save {}: {e}", path.display());
    }
}

fn log_path(paths: &Paths, id: &str) -> PathBuf {
    paths
        .logs()
        .join(format!("{}.jsonl", id.replace('/', "__")))
}

pub fn append_log(paths: &Paths, id: &str, msg: &Msg) {
    let path = log_path(paths, id);
    let result = fs::create_dir_all(paths.logs()).and_then(|()| {
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        let mut line = serde_json::to_vec(msg)?;
        line.push(b'\n');
        file.write_all(&line)
    });
    if let Err(e) = result {
        eprintln!("could not write {}: {e}", path.display());
    }
}

fn read_log(paths: &Paths, id: &str, max: usize) -> Vec<Msg> {
    let Ok(text) = fs::read_to_string(log_path(paths, id)) else {
        return Vec::new();
    };
    let msgs: Vec<Msg> = text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    msgs[msgs.len().saturating_sub(max)..].to_vec()
}

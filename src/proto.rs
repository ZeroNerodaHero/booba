//! Newline-delimited JSON between the daemon and its clients (TUIs and MCP proxies).

use std::io::{self, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Meta,
    Master,
    Worker,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Idle,
    Run,
    Ask,
    Done,
    Error,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Idle => "idle",
            Status::Run => "run",
            Status::Ask => "ask",
            Status::Done => "done",
            Status::Error => "err",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Approval {
    pub request_id: String,
    pub summary: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AgentView {
    pub id: String,
    pub label: String,
    pub role: Role,
    pub parent: Option<String>,
    pub objective: Option<u32>,
    pub status: Status,
    /// Unix ms when the current status began.
    pub since: i64,
    pub cwd: String,
    pub approval: Option<Approval>,
    pub queued: usize,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The person.
    You,
    /// Another agent.
    From,
    Agent,
    Tool,
    Error,
    Note,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Msg {
    pub kind: Kind,
    pub text: String,
    pub ts: i64,
    /// Image files in the session's images dir, drawn under the text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ObjectiveView {
    pub number: u32,
    pub slug: String,
    pub title: String,
    pub master: String,
    pub done: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct TermView {
    pub name: String,
    pub program: String,
    pub agent_write: bool,
    pub exited: bool,
    pub rows: u16,
    pub cols: u16,
    pub log_path: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ImageData {
    pub name: String,
    pub media_type: String,
    /// base64
    pub data: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    Attach,
    /// First line of an MCP proxy connection; raw JSON-RPC lines follow.
    Mcp {
        agent: String,
    },
    Prompt {
        agent: String,
        text: String,
        #[serde(default)]
        images: Vec<ImageData>,
    },
    Approve {
        agent: String,
        request_id: String,
        allow: bool,
    },
    Interrupt {
        agent: String,
    },
    TermOpen {
        name: String,
        command: Option<String>,
    },
    /// `data` is base64.
    TermInput {
        name: String,
        data: String,
    },
    TermResize {
        name: String,
        rows: u16,
        cols: u16,
    },
    TermWrite {
        name: String,
        allow: bool,
    },
    TermClose {
        name: String,
    },
    KillServer,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMsg {
    Hello {
        #[serde(default)]
        version: String,
        root: String,
        model: String,
        agents: Vec<AgentView>,
        logs: Vec<(String, Vec<Msg>)>,
        objectives: Vec<ObjectiveView>,
        terms: Vec<TermView>,
    },
    Agent {
        agent: AgentView,
    },
    Msg {
        agent: String,
        msg: Msg,
    },
    Objective {
        objective: ObjectiveView,
    },
    Term {
        term: TermView,
    },
    TermGone {
        name: String,
    },
    /// Raw pty output, base64.
    TermData {
        name: String,
        data: String,
    },
    /// Escape codes that redraw the whole screen, base64. Sent on attach.
    TermScreen {
        name: String,
        data: String,
    },
    Notice {
        text: String,
    },
}

pub fn write_line<T: Serialize>(w: &mut impl Write, msg: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub mod agents;
pub mod mcp;
mod prompts;
mod store;
mod terms;

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

use crate::paths::Paths;
use crate::proto::{ClientMsg, ObjectiveView, ServerMsg, write_line};
use agents::Agent;
use terms::Term;

pub struct Config {
    pub claude: String,
    pub model: Option<String>,
    pub permission_mode: String,
}

impl Config {
    fn from_env() -> Self {
        let var = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
        Config {
            claude: var("BOOBA_CLAUDE").unwrap_or_else(|| "claude".into()),
            model: var("BOOBA_MODEL"),
            permission_mode: var("BOOBA_PERMISSION_MODE").unwrap_or_else(|| "acceptEdits".into()),
        }
    }
}

pub struct Daemon {
    pub paths: Paths,
    pub exe: PathBuf,
    pub config: Config,
    pub agents: Vec<Agent>,
    pub objectives: Vec<ObjectiveView>,
    pub terms: Vec<Term>,
    /// Output position of each (agent, terminal) at the agent's last terminal_send, so
    /// terminal_wait sees output that arrived before it was called.
    pub sends: HashMap<(String, String), (u64, u64)>,
    clients: Vec<(u64, mpsc::Sender<ServerMsg>)>,
    next_id: u64,
}

/// Everything lives behind one lock. Threads that block (agent_wait, terminal_wait) wait on
/// `changed`, which is notified after every state change.
pub struct Hub {
    state: Mutex<Daemon>,
    pub changed: Condvar,
}

impl Hub {
    pub fn lock(&self) -> MutexGuard<'_, Daemon> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn wait<'a>(
        &self,
        guard: MutexGuard<'a, Daemon>,
        timeout: Duration,
    ) -> MutexGuard<'a, Daemon> {
        match self.changed.wait_timeout(guard, timeout) {
            Ok((guard, _)) => guard,
            Err(e) => e.into_inner().0,
        }
    }
}

pub fn run(paths: Paths) -> Result<()> {
    fs::create_dir_all(&paths.dir)?;
    // The socket hands out the person's shells; keep it to their user.
    fs::set_permissions(&paths.dir, fs::Permissions::from_mode(0o700))?;
    fs::create_dir_all(paths.images())?;
    let socket = paths.socket();
    if UnixStream::connect(&socket).is_ok() {
        bail!(
            "a booba daemon is already running for {}",
            paths.root.display()
        );
    }
    let _ = fs::remove_file(&socket);
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("bind {}", socket.display()))?;

    let mut daemon = Daemon {
        paths,
        exe: std::env::current_exe()?,
        config: Config::from_env(),
        agents: Vec::new(),
        objectives: Vec::new(),
        terms: Vec::new(),
        sends: HashMap::new(),
        clients: Vec::new(),
        next_id: 0,
    };
    store::load(&mut daemon)?;
    eprintln!(
        "booba daemon for {} on {} (model {}, permission mode {})",
        daemon.paths.root.display(),
        socket.display(),
        daemon.config.model.as_deref().unwrap_or("default"),
        daemon.config.permission_mode
    );
    let hub = Arc::new(Hub {
        state: Mutex::new(daemon),
        changed: Condvar::new(),
    });
    {
        let mut d = hub.lock();
        if let Err(e) = d.open_term(&hub, "local", None, "booba") {
            eprintln!("could not open the local terminal: {e:#}");
        }
    }

    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let hub = hub.clone();
        thread::spawn(move || {
            if let Err(e) = serve(&hub, stream) {
                eprintln!("connection: {e:#}");
            }
        });
    }
    Ok(())
}

fn serve(hub: &Arc<Hub>, stream: UnixStream) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    if reader.read_line(&mut first)? == 0 {
        return Ok(());
    }
    match serde_json::from_str::<ClientMsg>(&first)? {
        ClientMsg::Mcp { agent } => mcp::serve(hub, agent, reader, stream),
        ClientMsg::Attach => attach(hub, reader, stream),
        other => {
            handle(hub, other);
            Ok(())
        }
    }
}

fn attach(hub: &Arc<Hub>, reader: BufReader<UnixStream>, mut out: UnixStream) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let client = {
        let mut d = hub.lock();
        tx.send(d.hello())?;
        for t in &d.terms {
            tx.send(ServerMsg::TermScreen {
                name: t.name.clone(),
                data: B64.encode(t.parser.screen().state_formatted()),
            })?;
        }
        d.next_id += 1;
        let client = d.next_id;
        d.clients.push((client, tx));
        client
    };
    thread::spawn(move || {
        for msg in rx {
            if write_line(&mut out, &msg).is_err() {
                break;
            }
        }
        let _ = out.shutdown(Shutdown::Both);
    });
    for line in reader.lines() {
        let Ok(line) = line else { break };
        match serde_json::from_str::<ClientMsg>(&line) {
            Ok(msg) => handle(hub, msg),
            Err(e) => eprintln!("bad client message: {e}"),
        }
    }
    hub.lock().clients.retain(|(id, _)| *id != client);
    Ok(())
}

fn handle(hub: &Arc<Hub>, msg: ClientMsg) {
    let mut d = hub.lock();
    match msg {
        ClientMsg::Prompt {
            agent,
            text,
            images,
        } => d.prompt_from_person(hub, &agent, text, images),
        ClientMsg::Approve {
            agent,
            request_id,
            allow,
        } => d.approve(hub, &agent, &request_id, allow),
        ClientMsg::Interrupt { agent } => d.interrupt(&agent),
        ClientMsg::TermOpen { name, command } => {
            if let Err(e) = d.open_term(hub, &name, command.as_deref(), "you") {
                d.notice(format!("{e:#}"));
            }
        }
        ClientMsg::TermInput { name, data } => {
            if let Ok(bytes) = B64.decode(data)
                && let Err(e) = d.term_input(&name, "you", &bytes)
            {
                d.notice(format!("{e:#}"));
            }
        }
        ClientMsg::TermResize { name, rows, cols } => d.term_resize(&name, rows, cols),
        ClientMsg::TermWrite { name, allow } => d.term_set_write(&name, allow),
        ClientMsg::TermClose { name } => d.close_term(&name),
        ClientMsg::KillServer => {
            d.shutdown();
            std::process::exit(0);
        }
        ClientMsg::Attach | ClientMsg::Mcp { .. } => {}
    }
    drop(d);
    hub.changed.notify_all();
}

impl Daemon {
    pub fn broadcast(&mut self, msg: ServerMsg) {
        self.clients.retain(|(_, tx)| tx.send(msg.clone()).is_ok());
    }

    pub fn notice(&mut self, text: impl Into<String>) {
        self.broadcast(ServerMsg::Notice { text: text.into() });
    }

    pub fn save(&self) {
        store::save(self);
    }

    fn hello(&self) -> ServerMsg {
        ServerMsg::Hello {
            version: env!("CARGO_PKG_VERSION").into(),
            root: self.paths.root.display().to_string(),
            model: self
                .config
                .model
                .clone()
                .unwrap_or_else(|| "default".into()),
            agents: self.agents.iter().map(|a| a.view.clone()).collect(),
            logs: self
                .agents
                .iter()
                .map(|a| {
                    (
                        a.view.id.clone(),
                        a.log[a.log.len().saturating_sub(400)..].to_vec(),
                    )
                })
                .collect(),
            objectives: self.objectives.clone(),
            terms: self.terms.iter().map(Term::view).collect(),
        }
    }

    fn shutdown(&mut self) {
        for i in 0..self.agents.len() {
            self.stop_process(i);
        }
        for t in &mut self.terms {
            t.kill();
        }
        self.save();
        let _ = fs::remove_file(self.paths.socket());
    }
}

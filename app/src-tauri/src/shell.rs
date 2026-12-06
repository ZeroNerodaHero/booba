//! Apps opened from the Dock get launchd's bare environment, so agents wouldn't find `claude`,
//! node or anything else the person's shell profile puts on PATH. Borrow the login shell's.

use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MARKER: &str = "_BOOBA_ENV_";

pub fn login_env() -> HashMap<String, String> {
    resolve().unwrap_or_else(|| {
        let mut env: HashMap<String, String> = std::env::vars().collect();
        let home = env.get("HOME").cloned().unwrap_or_default();
        let path = env
            .get("PATH")
            .cloned()
            .unwrap_or_else(|| "/usr/bin:/bin:/usr/sbin:/sbin".into());
        env.insert(
            "PATH".into(),
            format!("{home}/.local/bin:/opt/homebrew/bin:/usr/local/bin:{path}"),
        );
        env
    })
}

fn resolve() -> Option<HashMap<String, String>> {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/zsh".into());
    let mut child = Command::new(&shell)
        .args([
            "-l",
            "-i",
            "-c",
            &format!("printf {MARKER}; /usr/bin/env -0"),
        ])
        // Lets a profile skip things like auto-starting tmux, the same way VS Code's variable does.
        .env("BOOBA_RESOLVING_ENVIRONMENT", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = String::from_utf8_lossy(&reader.join().ok()?).into_owned();
    let (_, vars) = out.split_once(MARKER)?;
    let env: HashMap<String, String> = vars
        .split('\0')
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    env.contains_key("PATH").then_some(env)
}

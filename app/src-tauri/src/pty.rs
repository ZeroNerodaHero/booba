//! Runs the booba TUI in a pty and streams its output to one window.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::thread;

use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

pub struct Session {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
}

/// Inherited variables that would make booba think it runs inside another terminal or tmux.
const FOREIGN: &[&str] = &[
    "TMUX",
    "TMUX_PANE",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "ITERM_SESSION_ID",
    "TERM_SESSION_ID",
    "KITTY_WINDOW_ID",
];

impl Session {
    pub fn start(
        program: &Path,
        folder: &Path,
        env: &HashMap<String, String>,
        size: PtySize,
        mut output: impl FnMut(Vec<u8>) + Send + 'static,
        exited: impl FnOnce() + Send + 'static,
    ) -> anyhow::Result<Session> {
        let pair = native_pty_system().openpty(size)?;
        let mut cmd = CommandBuilder::new(program);
        cmd.arg(folder);
        cmd.cwd(folder);
        cmd.env_clear();
        for (key, value) in env
            .iter()
            .filter(|(key, _)| !FOREIGN.contains(&key.as_str()))
        {
            cmd.env(key, value);
        }
        if !env.contains_key("LANG") {
            cmd.env("LANG", "en_US.UTF-8");
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "booba");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        // xterm.js advertises sixel, but its iTerm2 image support keeps full color.
        cmd.env("BOOBA_IMAGE_PROTOCOL", "iterm2");
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                output(buf[..n].to_vec());
            }
            exited();
        });
        Ok(Session {
            master: pair.master,
            writer,
            child,
        })
    }

    pub fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.writer.write_all(data)?;
        self.writer.flush()
    }

    pub fn resize(&self, size: PtySize) -> anyhow::Result<()> {
        self.master.resize(size)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

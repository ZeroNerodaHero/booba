mod daemon;
mod paths;
mod proto;
mod tui;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};

const USAGE: &str = "usage:
  booba [folder]               attach to the folder's session, starting it if needed (default: current directory)
  booba daemon [folder]        run the session daemon in the foreground
  booba kill-server [folder]   stop the daemon, its agents and terminals
  booba mcp-proxy --socket <path> --agent <id>   (started by claude, not by hand)
  booba --version

env:
  BOOBA_MODEL             claude model for every agent (default: claude's own default)
  BOOBA_PERMISSION_MODE   claude permission mode (default: acceptEdits)
  BOOBA_CLAUDE            claude binary (default: claude)
  BOOBA_HOME              state directory (default: ~/.booba)
  BOOBA_IMAGE_PROTOCOL    draw images with kitty, iterm2, sixel or halfblocks instead of asking the terminal";

fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let command = match args.first().map(String::as_str) {
        Some("daemon" | "kill-server" | "mcp-proxy") => args.remove(0),
        _ => "attach".to_string(),
    };
    let (mut root, mut socket, mut agent) = (None, None, None);
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--root" => root = it.next().map(PathBuf::from),
            "--socket" => socket = it.next().map(PathBuf::from),
            "--agent" => agent = it.next(),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("booba {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ if !arg.starts_with('-') && root.is_none() && command != "mcp-proxy" => {
                root = Some(PathBuf::from(arg))
            }
            _ => bail!("unknown argument {arg}\n\n{USAGE}"),
        }
    }
    if command == "mcp-proxy" {
        return daemon::mcp::proxy(
            &socket.context("--socket is required")?,
            &agent.context("--agent is required")?,
        );
    }
    let paths = paths::Paths::for_root(&paths::resolve_root(root)?)?;
    match command.as_str() {
        "daemon" => daemon::run(paths),
        "kill-server" => tui::kill_server(&paths),
        _ => tui::run(&paths),
    }
}

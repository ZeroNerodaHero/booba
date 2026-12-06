use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};

/// One session per workspace root. The directory name stays short because macOS caps Unix socket
/// paths at about 104 bytes.
pub struct Paths {
    pub root: PathBuf,
    pub dir: PathBuf,
}

/// `$BOOBA_HOME`, else `~/.booba`.
pub fn home() -> Result<PathBuf> {
    Ok(match std::env::var_os("BOOBA_HOME") {
        Some(home) => PathBuf::from(home),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".booba"),
    })
}

impl Paths {
    pub fn for_root(root: &Path) -> Result<Self> {
        let home = home()?;
        let name: String = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "root".into())
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .take(24)
            .collect();
        let dir = home.join("sessions").join(format!(
            "{name}-{:08x}",
            fnv1a(root.to_string_lossy().as_bytes())
        ));
        Ok(Self {
            root: root.to_path_buf(),
            dir,
        })
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join("sock")
    }

    pub fn state(&self) -> PathBuf {
        self.dir.join("state.json")
    }

    pub fn logs(&self) -> PathBuf {
        self.dir.join("agents")
    }

    pub fn terminals(&self) -> PathBuf {
        self.dir.join("terminals")
    }

    pub fn worktrees(&self) -> PathBuf {
        self.dir.join("worktrees")
    }

    pub fn images(&self) -> PathBuf {
        self.dir.join("images")
    }

    pub fn daemon_log(&self) -> PathBuf {
        self.dir.join("daemon.log")
    }
}

/// The git toplevel of the given directory (or the current one), else the directory itself.
pub fn resolve_root(arg: Option<PathBuf>) -> Result<PathBuf> {
    let base = match arg {
        Some(path) => path,
        None => std::env::current_dir()?,
    };
    let base = base
        .canonicalize()
        .with_context(|| format!("{} does not exist", base.display()))?;
    let output = Command::new("git")
        .arg("-C")
        .arg(&base)
        .args(["rev-parse", "--show-toplevel"])
        .output();
    if let Ok(output) = output
        && output.status.success()
    {
        let top = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !top.is_empty() {
            return Ok(PathBuf::from(top));
        }
    }
    Ok(base)
}

fn fnv1a(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |hash, &b| {
        (hash ^ b as u32).wrapping_mul(0x0100_0193)
    })
}

mod app;
mod images;
mod pictures;
mod settings;
mod ui;

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, stdout};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind,
};
use ratatui::crossterm::execute;

use crate::paths::Paths;
use crate::proto::{ClientMsg, ServerMsg, write_line};

pub fn run(paths: &Paths) -> Result<()> {
    let stream = connect_or_start(paths)?;
    let mut out = stream.try_clone()?;
    write_line(&mut out, &ClientMsg::Attach)?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            if let Ok(msg) = serde_json::from_str::<ServerMsg>(&line)
                && tx.send(Some(msg)).is_err()
            {
                return;
            }
        }
        let _ = tx.send(None);
    });

    let mut terminal = ratatui::init();
    let mut app = app::App::new(out, paths, pictures::Pictures::detect());
    execute!(stdout(), EnableMouseCapture, EnableBracketedPaste)?;
    let result = event_loop(&mut terminal, &mut app, &rx);
    let _ = execute!(stdout(), DisableMouseCapture, DisableBracketedPaste);
    ratatui::restore();
    if let Some(reason) = &app.exit_reason {
        println!("{reason}");
    }
    result
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut app::App,
    rx: &mpsc::Receiver<Option<ServerMsg>>,
) -> Result<()> {
    let mut last_draw = Instant::now();
    loop {
        loop {
            match rx.try_recv() {
                Ok(Some(msg)) => app.on_server(msg),
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                    app.exit_reason
                        .get_or_insert_with(|| "the booba daemon went away".into());
                    return Ok(());
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        app.tick();
        if app.pictures.poll() {
            app.dirty = true;
        }
        if app.quit {
            return Ok(());
        }
        if app.dirty || last_draw.elapsed() >= Duration::from_secs(1) {
            app.dirty = false;
            terminal.draw(|f| ui::draw(f, app))?;
            last_draw = Instant::now();
        }
        if !event::poll(Duration::from_millis(16))? {
            continue;
        }
        loop {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => app.on_key(key),
                Event::Mouse(mouse) => app.on_mouse(mouse),
                Event::Paste(text) => app.on_paste(text),
                Event::Resize(..) => app.dirty = true,
                _ => {}
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}

fn connect_or_start(paths: &Paths) -> Result<UnixStream> {
    if let Ok(stream) = UnixStream::connect(paths.socket()) {
        return Ok(stream);
    }
    fs::create_dir_all(&paths.dir)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.daemon_log())?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("daemon")
        .arg("--root")
        .arg(&paths.root)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // Like a tmux server, the daemon outlives the terminal that started it.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()?;
    for _ in 0..100 {
        thread::sleep(Duration::from_millis(50));
        if let Ok(stream) = UnixStream::connect(paths.socket()) {
            return Ok(stream);
        }
    }
    bail!(
        "the booba daemon did not start; see {}",
        paths.daemon_log().display()
    )
}

pub fn kill_server(paths: &Paths) -> Result<()> {
    let Ok(mut stream) = UnixStream::connect(paths.socket()) else {
        println!("no booba daemon is running for {}", paths.root.display());
        return Ok(());
    };
    write_line(&mut stream, &ClientMsg::KillServer)?;
    let _ = stream.read(&mut [0u8; 1]);
    println!("stopped the booba daemon for {}", paths.root.display());
    Ok(())
}

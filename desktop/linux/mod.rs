//! Graphical and terminal entry points for the same account installation.
mod control;
mod install;
mod integration;
mod inventory;
mod panel;

use crate::unix;
use anyhow::{Context, Result, ensure};
use boubou_desktop::{Kind, Row};
use boubou_runtime::{installation, models::cache::account_root};
use std::{
    cell::Cell,
    env,
    fs::File,
    io::{self, ErrorKind},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, ExitCode, Stdio},
    rc::Rc,
    thread,
    time::{Duration, Instant},
};

pub(super) fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let desktop = args.is_empty()
        && !env::args_os()
            .next()
            .is_some_and(|name| Path::new(&name).ends_with("boubou"));
    let graphical = desktop || args == ["--install"] || args == ["--panel"];
    // A panel started at login may later handle an explicit removal.
    // Show a failed action to that user without opening a window at login.
    let clicked = Rc::new(Cell::new(false));
    match start(&args, desktop, clicked.clone()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let busy = e.is::<unix::Busy>();
            eprintln!("BouBou: {e:#}");
            if graphical || clicked.get() {
                let error = if clicked.get()
                    || busy
                    || [unix::VERIFY, unix::REGULAR].contains(&e.to_string().as_str())
                {
                    e.to_string()
                } else {
                    format!("{} {e:#}", unix::FAILED)
                };
                let _ = panel::show(false, move |event| {
                    Ok(match event {
                        panel::Event::Close | panel::Event::Click(_) => None,
                        _ => Some(vec![
                            Row::new(Kind::Text, &error, ""),
                            Row::item("Done", boubou_desktop::Action::Quit),
                        ]),
                    })
                });
            }
            if busy {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn start(args: &[std::ffi::OsString], desktop: bool, clicked: Rc<Cell<bool>>) -> Result<()> {
    if args == ["--setup-check"] {
        return unix::trial();
    }
    let exe = env::current_exe()?;
    let home = unix::home()?;
    let base = home.join(".local/opt/boubou");
    let active = base.join("current/BouBou");
    if args == ["--install"]
        || args == ["--install", "--silent"]
        || desktop && !active.canonicalize().is_ok_and(|p| p == exe)
    {
        let silent = args.len() == 2;
        let restart = install::activate(&home, exe.parent().unwrap(), !silent)?;
        if !silent {
            return Err(Command::new(base.join("boubou"))
                .arg("--panel")
                .exec()
                .into());
        }
        if restart {
            start_host(&base)?;
        } else if integration::login() && !integration::start()? {
            eprintln!("Background service unavailable. Use boubou serve to start the local API.");
        }
        return Ok(());
    }

    // The previous release authenticates its own host while the installer owns the writer lock.
    if args == ["--stop"] {
        ensure!(
            active.canonicalize()? == exe,
            "BouBou changed during startup."
        );
        return control::stop();
    }
    if args == ["--uninstall"] || args == ["--uninstall", "--remove-models"] {
        return install::uninstall(args.len() == 1, &mut None);
    }
    let gate = File::open(&base)?;
    gate.try_lock_shared().map_err(|_| unix::Busy)?;
    ensure!(
        active.canonicalize()? == exe,
        "BouBou changed during startup."
    );
    if args == ["--host", "--login"] && !integration::login() {
        return Ok(());
    }
    if args == ["--host"] || args == ["--host", "--login"] {
        installation::pin_program(&exe)?;
        return match control::serve(&account_root()?, gate) {
            Err(e) if kind(&e) == Some(ErrorKind::AddrInUse) => Ok(()),
            result => result,
        };
    }
    if args == ["--refresh-shortcut"] {
        let _pin = installation::pin_reader(&exe)?;
        return integration::refresh();
    }
    let hidden = args == ["--hidden"];
    if !desktop && !hidden && args != ["--panel"] {
        // exec preserves the terminal, exit status, interrupts and argument boundaries.
        return Err(Command::new(exe.with_file_name("boubou-cli"))
            .args(args)
            .exec()
            .into());
    }
    let pin = installation::pin_reader(&exe)?;
    if hidden {
        if !integration::login() {
            return Ok(());
        }
    } else {
        integration::register(true)?;
    }
    drop(gate);
    let mut session = attach(&base)?;
    session.1 = Some(pin);
    match panel::show(hidden, move |event| {
        clicked.set(matches!(event, panel::Event::Click(_)));
        session.event(event)
    }) {
        Err(e)
            if matches!(
                kind(&e),
                Some(
                    ErrorKind::AlreadyExists
                        | ErrorKind::BrokenPipe
                        | ErrorKind::ConnectionReset
                        | ErrorKind::UnexpectedEof
                )
            ) =>
        {
            Ok(())
        }
        result => result,
    }
}

fn kind(error: &anyhow::Error) -> Option<ErrorKind> {
    error.downcast_ref::<io::Error>().map(io::Error::kind)
}

fn start_host(base: &Path) -> Result<()> {
    if !integration::login() || !integration::start()? {
        Command::new(base.join("boubou"))
            .arg("--host")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    Ok(())
}

fn attach(base: &Path) -> Result<control::Session> {
    match control::connect() {
        Ok(session) => return Ok(session),
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => {}
        Err(e) => return Err(e.into()),
    }
    start_host(base)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match control::connect() {
            Err(e) if e.kind() == ErrorKind::ConnectionRefused && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            result => return result.context("Cannot connect to BouBou."),
        }
    }
}

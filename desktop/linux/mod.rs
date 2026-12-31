//! Graphical and terminal entry points for the same account installation.
mod control;
pub(crate) use control::running;
mod install;
mod integration;
mod inventory;
mod panel;

use crate::unix;
use anyhow::{Context, Result, ensure};
use boubou_desktop::{Kind, Row, install::VERIFY};
use boubou_runtime::{installation, models::cache::account_root};
use install::Mode;
use std::{
    cell::Cell,
    env,
    ffi::OsStr,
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
    // A panel started at login may later be used for an update.
    // Show a failed action to that user without opening a window at login.
    let clicked = Rc::new(Cell::new(false));
    match start(&args, desktop, clicked.clone()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // Without a connection nothing is known against this release, so an update can wait.
            let later = e.is::<unix::Busy>()
                || args.first().is_some_and(|option| option == "--update")
                    && e.to_string() == VERIFY;
            eprintln!("BouBou: {e:#}");
            if graphical || clicked.get() {
                let error = if clicked.get() {
                    e.to_string()
                } else {
                    unix::message(&e)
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
            if later {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

// Run outside the service so stopping the host cannot kill its installer.
pub(crate) fn apply_update(file: File, payload: &str, automatic: bool) -> Result<bool> {
    install::update(
        &unix::home()?,
        &env::current_exe()?,
        file,
        payload,
        automatic,
    )
}

fn start(args: &[std::ffi::OsString], desktop: bool, clicked: Rc<Cell<bool>>) -> Result<()> {
    if args == ["--setup-check"] {
        return unix::trial();
    }
    let exe = env::current_exe()?;
    let home = unix::home()?;
    let base = home.join(".local/opt/boubou");
    let active = base.join("current/BouBou");
    let selected = active.canonicalize().is_ok_and(|p| p == exe);
    let mode = if args == ["--install"] || desktop && !selected {
        Some(Mode::Graphical)
    } else if args == ["--install", "--silent"] {
        Some(Mode::Silent)
    } else if args == ["--update"] {
        Some(Mode::Update)
    } else if args == ["--update", "--automatic"] {
        Some(Mode::Automatic)
    } else {
        None
    };
    if let Some(mode) = mode {
        let restart = install::activate(&home, exe.parent().unwrap(), mode)?;
        match mode {
            Mode::Graphical => return Err(launch(&base, ["--panel"])),
            // The launch that started this installer is waiting to continue.
            Mode::Automatic => return Ok(()),
            Mode::Silent | Mode::Update => {}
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
        return install::uninstall(args.len() == 1);
    }
    let host = args == ["--host"] || args == ["--host", "--login"];
    let hidden = args == ["--hidden"];
    let panel = desktop || hidden || args == ["--panel"];
    if (hidden || args == ["--host", "--login"]) && !integration::login() {
        return Ok(());
    }
    if (host || panel) && selected {
        // The selected release decides below, so no answer can repeat a launch forever.
        crate::updates::on_launch(host || hidden);
    }
    let gate = File::open(&base)?;
    // The service and panel may start together during an automatic update.
    // Commands still fail fast when a writer is active.
    if host || panel {
        gate.lock_shared()?;
    } else {
        gate.try_lock_shared().map_err(|_| unix::Busy)?;
    }
    if active.canonicalize()? != exe {
        ensure!(
            exe.starts_with(base.canonicalize()?.join("releases")),
            "BouBou changed during startup."
        );
        return Err(if desktop {
            launch(&base, ["--panel"])
        } else {
            launch(&base, args)
        });
    }
    if host {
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
    if !panel {
        // exec preserves the terminal, exit status, interrupts and argument boundaries.
        return Err(Command::new(exe.with_file_name("boubou-cli"))
            .args(args)
            .exec()
            .into());
    }
    let pin = installation::pin_reader(&exe)?;
    if !hidden {
        integration::register(true)?;
    }
    drop(gate);
    let mut session = attach(&base)?;
    let update = session.1.clone();
    let shown = panel::show(hidden, move |event| {
        clicked.set(matches!(event, panel::Event::Click(_)));
        session.event(event)
    });
    // The window, the connection and the pin are gone, so the installer can stop the host.
    drop(pin);
    if update.get() {
        match crate::updates::activate(&account_root()?, false, false) {
            Ok(true) => {}
            Ok(false) => return Err(unix::Busy.into()),
            Err(error) if error.is::<boubou_desktop::install::Unavailable>() => return Err(error),
            Err(_) => anyhow::bail!(VERIFY),
        }
        return Err(launch(&base, ["--panel"]));
    }
    match shown {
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

/// Continues this process in the selected release. Returns only if that fails.
fn launch(base: &Path, args: impl IntoIterator<Item: AsRef<OsStr>>) -> anyhow::Error {
    Command::new(base.join("boubou")).args(args).exec().into()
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

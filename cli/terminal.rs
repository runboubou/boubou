//! A conversation's terminal: what it prints once the gateway is ready, and the keys that answer
//! robots asking to connect without the key.

use crate::{
    listener::ink,
    progress,
    serve::{Door, Key},
    tui::{self, Tone},
};
use anyhow::{Result, ensure};
use boubou_server::host::Front;
use crossterm::terminal;
use std::{
    fs::File,
    io::{self, Read, Write},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// How long the terminal waits for a key before letting the model's session tick.
const WAITING: Duration = Duration::from_millis(20);

/// A QR code's dark and light modules: the same on every theme, as cameras expect.
const CODE_DARK: Tone = Tone(0x11, 0x11, 0x13, 30);
const CODE_LIGHT: Tone = Tone(0xff, 0xff, 0xff, 97);

/// What `boubou serve` prints once it is ready, and how it waits.
pub struct Listener;

impl Front for Listener {
    /// Tells the person where to connect, ending the startup checklist so it does not draw over
    /// this.
    fn announce(&self, door: &Door) -> Result<()> {
        let note = if door.headless() {
            door.ready()
        } else {
            "Ready. Choose how to connect below."
        };
        if !progress::finish(note) {
            eprintln!("{note}");
        }
        if door.headless() {
            return Ok(());
        }
        let ink = ink();
        // A terminal that shows colors can show the code.
        let code = match door.phone_link() {
            Some(link) if !ink.accent.is_empty() => code(tui::Paint::detect(), link)?,
            _ => Vec::new(),
        };
        let columns = terminal::size().map_or(80, |(columns, _)| columns as usize);
        for line in door.guide(&ink, columns, &code) {
            eprintln!("{line}");
        }
        Ok(())
    }

    /// Serves until `stopped` is set, calling `idle` meanwhile so the model's session stays alive.
    /// With someone at the terminal, asks about robots and programs that came without the key.
    fn wait(
        &self,
        door: &Door,
        stopped: &AtomicBool,
        idle: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        if door.headless() {
            return door.wait(stopped, idle);
        }
        let mut terminal = Some(Terminal::enter()?);
        let mut shown = None;
        while !stopped.load(Ordering::SeqCst) {
            let ask = door.question();
            if shown != ask
                && let Some((_, robot)) = shown.take()
            {
                eprintln!("\r\n  {robot} stopped asking. No decision was kept.\r");
            }
            if let Some(key) = read_key(door, WAITING, |line| eprintln!("  {line}\r"))? {
                if key == Key::Plain(b'\x03') {
                    stopped.store(true, Ordering::SeqCst);
                } else if key == Key::Menu {
                    shown = None;
                } else if let Some(choice) = key.decision()
                    && let Some(ask) = shown.take()
                {
                    // Let Ctrl+C interrupt a wait for the cache lock as usual.
                    drop(terminal.take());
                    door.settle(ask, stopped, || Ok(Some(choice)))?;
                    terminal = Some(Terminal::enter()?);
                }
                continue;
            }
            // Drain all buffered input before showing a new or resumed question.
            if shown.is_none()
                && !door.menu_open()
                && let Some(ask) = ask
            {
                if door.known(ask) {
                    door.settle(ask, stopped, || Ok(None))?;
                    continue;
                }
                eprintln!("{}\r", ask.1.question(&ink()));
                shown = Some(ask);
            }
            idle()?;
        }
        door.stop_admission();
        Ok(())
    }
}

/// The QR code of `link` as lines for a terminal, as small as a phone's camera reads from a
/// screen: the lowest error correction and two light modules around it. A cell holds two
/// modules, the upper one as the color of `▀` and the lower one as the cell's own, so the code
/// stays solid where a terminal spaces its lines.
fn code(paint: tui::Paint, link: &str) -> Result<Vec<String>> {
    let code = qrcode::QrCode::with_error_correction_level(link, qrcode::EcLevel::L)?;
    let (size, modules) = (code.width() as isize, code.to_colors());
    let tone = |x: isize, y: isize| {
        let inside = (0..size).contains(&x) && (0..size).contains(&y);
        match inside && modules[(y * size + x) as usize] == qrcode::Color::Dark {
            true => CODE_DARK,
            false => CODE_LIGHT,
        }
    };
    let cell = |x, y| format!("{}{}▀", paint.fg(tone(x, y)), paint.bg(tone(x, y + 1)));
    Ok((-2..size + 2)
        .step_by(2)
        .map(|y| (-2..size + 2).map(|x| cell(x, y)).collect())
        .collect())
}

/// Keep a single reader across questions and menu selections. Crossterm can queue a late answer
/// behind a cursor report or spin on EOF.
fn read_key(door: &Door, timeout: Duration, say: impl FnMut(&str)) -> Result<Option<Key>> {
    use std::os::fd::AsFd;
    if !terminal_input(timeout)? {
        return Ok(None);
    }
    let mut input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut keys = [0; 1024];
    let read = input.read(&mut keys)?;
    ensure!(read != 0, "The terminal closed.");
    Ok(Some(door.press(&keys[..read], say)))
}

/// Waits up to `timeout` and returns whether the terminal has input, failing once it closes.
fn terminal_input(timeout: Duration) -> Result<bool> {
    let mut input = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = timeout.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
    if unsafe { libc::poll(&mut input, 1, millis) } <= 0 {
        // Timed out, or a signal interrupted the wait; callers check their cancellation flags.
        return Ok(false);
    }
    let mut pending: libc::c_int = 0;
    ensure!(
        input.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) == 0
            && unsafe { libc::ioctl(libc::STDIN_FILENO, libc::FIONREAD, &mut pending) } == 0
            && pending > 0,
        "The terminal closed."
    );
    Ok(true)
}

/// The terminal in raw mode, so that one key answers a question, until this is dropped.
struct Terminal;

impl Terminal {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = writeln!(io::stderr());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_is_small_and_made_of_whole_cells() {
        let link = "https://192-168-100-120.abcdefghijklmnop.lan.runboubou.com:26820/#00112233445566778899aabbccddeeff";
        let lines = code(tui::Paint(tui::Colors::Basic), link).unwrap();
        // The longest link a network gives still fits 37 modules, with two light ones around.
        assert_eq!(lines.len(), 21);
        let (light, dark) = ("\x1b[97m\x1b[107m▀", "\x1b[30m\x1b[40m▀");
        assert_eq!(lines[0], light.repeat(41));
        // The corner pattern starts dark over dark, after the margin.
        assert!(lines[1].starts_with(&format!("{light}{light}{dark}")));
        assert!(lines.iter().all(|line| line.matches('▀').count() == 41));
    }

    /// Closes a real terminal under a separate process, without a controlling-terminal SIGHUP
    /// to hide a stuck reader. The child must leave through the hang-up error, not a signal.
    #[test]
    fn waiting_for_a_key_ends_when_the_terminal_closes() {
        use std::{
            io::{BufRead, BufReader},
            os::{
                fd::{AsRawFd, FromRawFd, OwnedFd},
                unix::net::UnixStream,
            },
            process::{Command, Stdio},
        };
        const TEST: &str =
            "models::terminal::tests::waiting_for_a_key_ends_when_the_terminal_closes";
        const CHILD: &str = "BOUBOU_TEST_HANGUP";
        const READY: &str = "waiting for a key";
        if std::env::var_os(CHILD).is_some() {
            eprintln!("{READY}");
            let error = loop {
                match terminal_input(WAITING) {
                    Ok(key) => assert!(!key, "A key arrived from a terminal that sent none."),
                    Err(error) => break error,
                }
            };
            assert_eq!(error.to_string(), "The terminal closed.");
            return;
        }
        let (mut master, mut slave) = (-1, -1);
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        for fd in [&master, &slave] {
            assert_eq!(
                unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        let (capture, log) = UnixStream::pair().unwrap();
        capture
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut lines = BufReader::new(capture);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .stdin(slave)
            .stdout(Stdio::null())
            .stderr(OwnedFd::from(log))
            .spawn()
            .unwrap();
        let mut output = String::new();
        let result = (|| -> io::Result<()> {
            while !output.contains(READY) {
                if lines.read_line(&mut output)? == 0 {
                    return Err(io::Error::other("child exited before reading keys"));
                }
            }
            drop(master);
            lines.read_to_string(&mut output)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().unwrap();
        assert!(
            result.is_ok() && status.success(),
            "{result:?}, {status}\n{output}"
        );
    }
}

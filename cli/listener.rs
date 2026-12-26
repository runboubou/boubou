//! `boubou serve` in a terminal: its flags, what it prints once the gateway is ready, and the
//! keys that answer robots asking to connect without the key.

use crate::{
    progress,
    serve::{self, Beside, DEFAULT_PORT, Door, Ink, Key},
    tui,
};
use anyhow::{Result, ensure};
use std::{
    fs::File,
    io::{self, Read},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

/// How long the terminal waits for a key before letting the model's session tick.
const WAITING: Duration = Duration::from_millis(20);

/// Where `boubou serve` listens.
#[derive(clap::Args)]
pub struct Listen {
    /// The port that serves the page.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// Accept connections from this computer only.
    #[arg(long)]
    local: bool,
    /// Require the printed key on every public API request, even from local apps and
    /// approved robots. Send it as a Bearer token.
    #[arg(long)]
    require_key: bool,
    /// Offer the network address with Boubou's own certificate only, which phones warn about
    /// once, and ask lan.runboubou.com for no certificate.
    #[arg(long)]
    self_signed: bool,
    /// Run as an unattended service for apps on this computer, and the network with --lan: no
    /// terminal, prompts, phone page or key-bearing links. Keeps running with stdin closed.
    #[arg(long)]
    headless: bool,
    /// With --headless, also listen on this computer's private network address. Apps there need
    /// the key over HTTPS or WSS.
    #[arg(long, requires = "headless", conflicts_with = "local")]
    lan: bool,
}

impl Listen {
    /// The gateway's options. `offline` contacts no names service, as `--offline` promises no
    /// network. `files` limits the file operations when `--apis` is present.
    pub fn options(&self, offline: bool, files: Option<Beside>) -> serve::Options {
        serve::Options {
            port: self.port,
            local: self.local,
            require_key: self.require_key,
            self_signed: self.self_signed || offline,
            headless: self.headless,
            lan: self.lan,
            files,
            ink: ink(),
        }
    }

    pub fn headless(&self) -> bool {
        self.headless
    }

    /// Keep the listener and access policy when someone copies the startup command.
    pub fn command_flags(&self, offline: bool) -> String {
        let mut flags = String::new();
        if self.port != DEFAULT_PORT {
            flags.push_str(&format!(" --port {}", self.port));
        }
        if self.local {
            flags.push_str(" --local");
        }
        if self.require_key {
            flags.push_str(" --require-key");
        }
        if self.headless {
            flags.push_str(" --headless");
        }
        if self.lan {
            flags.push_str(" --lan");
        }
        if offline {
            flags.push_str(" --offline");
        } else if self.self_signed {
            flags.push_str(" --self-signed");
        }
        flags
    }
}

/// Styles for what `serve` prints under the checklist. All empty where stderr takes no escape
/// codes, so the same lines read well in a log.
pub fn ink() -> Ink {
    if !tui::interactive(&io::stderr()) {
        return Ink::default();
    }
    Ink {
        bold: tui::BOLD,
        dim: tui::DIM,
        reset: tui::RESET,
        accent: tui::Paint::detect().fg(tui::ACCENT),
    }
}

/// Tells the person where to connect, ending the startup checklist so it does not draw over this.
pub fn announce(door: &Door) -> Result<()> {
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
    let columns = crossterm::terminal::size().map_or(80, |(columns, _)| columns as usize);
    for line in door.guide(&ink, columns, &code) {
        eprintln!("{line}");
    }
    Ok(())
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
            true => tui::CODE_DARK,
            false => tui::CODE_LIGHT,
        }
    };
    let cell = |x, y| format!("{}{}▀", paint.fg(tone(x, y)), paint.bg(tone(x, y + 1)));
    Ok((-2..size + 2)
        .step_by(2)
        .map(|y| (-2..size + 2).map(|x| cell(x, y)).collect())
        .collect())
}

/// Serves until `stopped` is set, calling `idle` meanwhile so the model's session stays alive.
/// With someone at the terminal, asks about robots and programs that came without the key.
pub fn wait(door: &Door, stopped: &AtomicBool, mut idle: impl FnMut() -> Result<()>) -> Result<()> {
    if door.headless() {
        return door.wait(stopped, idle);
    }
    let mut terminal = Some(crate::Terminal::enter()?);
    let mut shown = None;
    while !stopped.load(Ordering::SeqCst) {
        let ask = door.question();
        if shown != ask
            && let Some((_, robot)) = shown.take()
        {
            eprintln!("\r\n  {robot} stopped asking. No decision was kept.\r");
        }
        for line in door.news() {
            // Not on the line of a question, which is then shown again and needs a new answer.
            let end = if shown.take().is_some() { "\r\n" } else { "" };
            eprintln!("{end}  {line}\r");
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
                terminal = Some(crate::Terminal::enter()?);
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

/// Keep a single reader across questions and menu selections. Crossterm can queue a late answer
/// behind a cursor report or spin on EOF.
fn read_key(door: &Door, timeout: Duration, say: impl FnMut(&str)) -> Result<Option<Key>> {
    use std::os::fd::AsFd;
    if !crate::terminal_input(timeout)? {
        return Ok(None);
    }
    let mut input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut keys = [0; 1024];
    let read = input.read(&mut keys)?;
    ensure!(read != 0, "The terminal closed.");
    Ok(Some(door.press(&keys[..read], say)))
}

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

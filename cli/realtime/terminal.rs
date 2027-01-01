//! Keys are read only while the terminal is in raw mode. Always restore it on exit.
use super::models::Options;
use anyhow::{Result, bail};
use boubou_runtime::{Cancelled, models::catalog::Selection};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal,
};
use std::{
    io::{self, Write},
    time::Duration,
};

pub(super) struct Raw(bool);

impl Raw {
    pub fn enter() -> Result<Self> {
        let restore = !terminal::is_raw_mode_enabled()?;
        if restore {
            terminal::enable_raw_mode()?;
        }
        Ok(Self(restore))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if self.0 {
            let _ = terminal::disable_raw_mode();
        }
    }
}

pub(super) fn key(timeout: Duration) -> Result<Option<KeyCode>> {
    if event::poll(timeout)?
        && let Event::Key(key) = event::read()?
        && key.kind == KeyEventKind::Press
    {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if matches!(key.code, KeyCode::Char('c' | 'd')) {
                write("\r\n")?;
                bail!(Cancelled);
            }
        } else {
            return Ok(Some(key.code));
        }
    }
    Ok(None)
}

pub(super) fn write(text: &str) -> Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(text.as_bytes())?;
    Ok(out.flush()?)
}

pub(super) fn show(selection: &Selection) -> Result<()> {
    let tts = selection.tts.as_ref().unwrap();
    write(&format!(
        "STT    {}\nLLM    {}\nTTS    {} · {}\n\n",
        selection.stt.as_ref().unwrap().id(),
        selection.llm.as_ref().unwrap().id(),
        tts.id(),
        tts.voice(),
    ))
}

pub(super) fn choose(current: &Options, check: &dyn Fn() -> Result<()>) -> Result<Option<Options>> {
    let _raw = Raw::enter()?;
    let mut choice = current.clone();
    let mut row = 0;
    write("Up/down select · Left/right change · Enter starts a new session · Esc cancels\r\n")?;
    loop {
        let selection = choice.resolve()?;
        let tts = selection.tts.as_ref().unwrap();
        let rows = [
            ("STT", selection.stt.as_ref().unwrap().id()),
            ("LLM", selection.llm.as_ref().unwrap().id()),
            ("TTS", tts.id()),
            ("Voice", tts.voice()),
        ];
        for (i, (name, value)) in rows.iter().enumerate() {
            let cursor = if row == i { "›" } else { " " };
            write(&format!("\r\x1b[2K{cursor} {name:6} {value}\r\n"))?;
        }
        loop {
            check()?;
            match key(Duration::from_millis(80))? {
                Some(KeyCode::Up) => row = (row + 3) % 4,
                Some(KeyCode::Down) => row = (row + 1) % 4,
                Some(k @ (KeyCode::Left | KeyCode::Right)) => {
                    choice.cycle(row, k == KeyCode::Right)?
                }
                Some(KeyCode::Enter) => {
                    let [(_, stt), (_, llm), (_, tts), (_, voice)] = rows;
                    write(&format!(
                        "boubou realtime --stt {stt} --llm {llm} --tts {tts} --voice \"{voice}\"\r\n"
                    ))?;
                    return Ok(Some(choice));
                }
                Some(KeyCode::Esc) => {
                    return Ok(None);
                }
                _ => continue,
            }
            write("\x1b[4A")?;
            break;
        }
    }
}

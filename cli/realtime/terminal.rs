//! Keys are read only while the terminal is in raw mode. Always restore it on exit.
use super::models::Options;
use anyhow::{Result, bail};
use boubou_runtime::{Cancelled, models::catalog::Selection};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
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
        let raw = Self(restore);
        #[cfg(unix)]
        if restore {
            write("\x1b[?2004h")?;
        }
        Ok(raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if self.0 {
            #[cfg(unix)]
            let _ = write("\x1b[?2004l");
            let _ = terminal::disable_raw_mode();
        }
    }
}

pub(super) fn key(timeout: Duration) -> Result<Option<KeyCode>> {
    input(timeout, None)
}

pub(super) fn input(timeout: Duration, typing: Option<&mut String>) -> Result<Option<KeyCode>> {
    // The Unix tty reader skips even buffered input with a zero timeout.
    if event::poll(timeout.max(Duration::from_millis(1)))? {
        match (event::read()?, typing) {
            (Event::Key(key), _) if key.kind == KeyEventKind::Press => return decode(key),
            // A pasted newline or space must not submit, interrupt or unmute.
            (Event::Paste(paste), Some(text)) => {
                text.push_str(&plain(&paste));
                draft(text)?;
            }
            _ => {}
        }
    }
    Ok(None)
}

pub(super) fn plain(text: &str) -> String {
    text.replace(char::is_control, " ")
}

fn decode(key: KeyEvent) -> Result<Option<KeyCode>> {
    // Windows can report AltGr characters as Ctrl+Alt.
    if !key.modifiers.contains(KeyModifiers::CONTROL) || key.modifiers.contains(KeyModifiers::ALT) {
        return Ok(Some(key.code));
    }
    if matches!(key.code, KeyCode::Char('c' | 'C' | 'd' | 'D')) {
        write("\r\n")?;
        bail!(Cancelled);
    }
    Ok(None)
}

pub(super) fn draft(text: &str) -> Result<()> {
    let (cols, _) = terminal::size()?;
    write(&format!("\r\x1b[2K>>> {}", visible(text, cols)))
}

fn visible(text: &str, cols: u16) -> &str {
    // UTF-8 bytes bound the display width. Leave room for the prompt and cursor.
    let width = usize::from(cols.saturating_sub(5));
    &text[text.ceil_char_boundary(text.len().saturating_sub(width))..]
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
                    if let Err(error) = selection.check_capacity() {
                        write(&format!("{error}\r\n"))?;
                        return Ok(None);
                    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_keeps_the_tail_on_one_row() {
        assert_eq!(visible("abcdef", 10), "bcdef");
        assert_eq!(visible("你好", 10), "好");
        assert_eq!(visible("hi", 80), "hi");
    }

    #[test]
    fn altgr_is_printable_but_control_shortcuts_still_exit() {
        let ctrl = KeyModifiers::CONTROL;
        let at = KeyCode::Char('@');
        assert_eq!(
            decode(KeyEvent::new(at, ctrl | KeyModifiers::ALT)).unwrap(),
            Some(at)
        );
        for c in ['c', 'C', 'd', 'D'] {
            assert!(
                decode(KeyEvent::new(KeyCode::Char(c), ctrl))
                    .unwrap_err()
                    .is::<Cancelled>()
            );
        }
    }
}

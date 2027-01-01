//! The terminal is a local Realtime client. Runtime owns turn detection and history.
mod conversation;
mod microphone;
mod models;
mod terminal;

use crate::run::{self, Usage};
use anyhow::{Context, Result, ensure};
use boubou_runtime::{
    Cancelled, Runtime,
    activity::{Command, Phase, Source},
    models::catalog::Selection,
    realtime::{Session, Update},
};
use crossterm::event::KeyCode;
pub(crate) use models::Options;
use std::{
    cell::Cell,
    io::{self, IsTerminal},
    path::Path,
    time::Duration,
};

impl Options {
    pub fn execute(mut self, cache: &Path) -> Result<()> {
        ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            Usage::new("Run boubou realtime in an interactive terminal.")
        );
        #[cfg(windows)]
        ensure!(
            crossterm::ansi_support::supports_ansi(),
            "Use Windows Terminal for realtime conversations"
        );
        let check = run::interruptible()?;
        let runtime = Runtime::desktop(cache);
        let mut muted = false;
        loop {
            let selection = self.resolve()?;
            terminal::show(&selection)?;
            selection.check_capacity()?;
            if !runtime.can_open_locally(&selection) && !prepare(&runtime, &selection, &check)? {
                if let Some(options) = terminal::choose(&self, &check)? {
                    self = options;
                }
                continue;
            }
            terminal::write("Loading models...")?;
            let session = open(&runtime, selection, &check)?;
            terminal::write("\r\x1b[2K")?;
            match conversation::run(&session, &self, &mut muted, &check)? {
                Some(options) => self = options,
                None => return Ok(()),
            }
        }
    }
}

// Reuse Runtime's verified download request. A warm launch never grants network access.
fn prepare(rt: &Runtime, selection: &Selection, check: &dyn Fn() -> Result<()>) -> Result<bool> {
    let operation = rt
        .activity
        .admit(Source::Preparation, None)
        .context("Runtime is busy")?;
    let change = Cell::new(false);
    let result = rt.prepare_for(&selection.models().collect::<Vec<_>>(), &operation, &|| {
        check()?;
        if let Phase::Consent(bytes) = operation.phase() {
            let control = rt
                .activity
                .snapshot()
                .entries
                .into_iter()
                .find_map(|entry| entry.control.filter(|c| c.action == Command::Approve))
                .context("Download request expired")?;
            let _raw = terminal::Raw::enter()?;
            terminal::write(&format!(
                "Download {:.1} MB?  Enter to start · Tab for models · Esc to cancel\r\n",
                bytes as f64 / 1_000_000.
            ))?;
            loop {
                check()?;
                match terminal::key(Duration::from_millis(80))? {
                    Some(KeyCode::Enter) => {
                        ensure!(
                            rt.activity.control(control.token, Command::Approve),
                            "Download request expired"
                        );
                        break;
                    }
                    Some(KeyCode::Tab) => {
                        change.set(true);
                        return Err(Cancelled.into());
                    }
                    Some(KeyCode::Esc) => return Err(Cancelled.into()),
                    _ => {}
                }
            }
        }
        Ok(())
    });
    if change.get() {
        return Ok(false);
    }
    result?;
    Ok(true)
}

fn open(rt: &Runtime, selection: Selection, check: &dyn Fn() -> Result<()>) -> Result<Session> {
    let mut languages = selection.tts.as_ref().unwrap().languages();
    let language = languages.next().filter(|_| languages.next().is_none());
    let session = rt.open(selection, check)?;
    let update = Update::try_from(serde_json::json!({
        "reply_language": language,
        "instructions": "Keep spoken answers concise. Use plain text without Markdown."
    }))
    .map_err(|_| anyhow::anyhow!("Invalid conversation settings"))?;
    session.send(None, boubou_runtime::realtime::Command::Update(update))?;
    Ok(session)
}

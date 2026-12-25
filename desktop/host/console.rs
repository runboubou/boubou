//! Conversation with the private T1 runner for the games that the desktop app answers.

mod clock;
#[cfg(any(windows, test))]
pub(in crate::host) mod desktop_assistance;
#[cfg(any(windows, test))]
mod desktop_lifecycle;
#[cfg(any(windows, test))]
pub(in crate::host) mod desktop_setup;
mod desktop_speech;
#[cfg(any(windows, test))]
pub(in crate::host) mod desktop_state;
#[cfg(any(windows, test))]
pub(in crate::host) mod desktop_trouble;
#[cfg(windows)]
pub(in crate::host) mod game;
pub(in crate::host) mod held;
pub(in crate::host) mod key;
pub(in crate::host) mod lazy;
pub(in crate::host) mod live;
pub(in crate::host) mod mic;
pub(in crate::host) mod packets;

#[cfg(windows)]
use super::turn::device::DefaultDevice;
use super::turn::{Conversation, Holds, Output, STALL, Sink, playback, queue::Queue};
use crate::gaps;
use anyhow::{Result, bail, ensure};
#[cfg(all(test, windows))]
pub(crate) use desktop_assistance::ActionsOff;
#[cfg(windows)]
pub(crate) use desktop_assistance::{Actions, Status};
#[cfg(windows)]
pub(crate) use desktop_setup::{Action as SetupAction, Bar, Controls, Page, Setup};
#[cfg(windows)]
pub(crate) use desktop_state::State;
#[cfg(windows)]
pub(crate) use desktop_state::{SILENT, Switch, shorten};
#[cfg(windows)]
pub(crate) use desktop_trouble::{ATTENTION, Trouble, VoiceOff};
use held::Voice;
#[cfg(windows)]
pub(crate) use key::front::{
    Approvals, Approved,
    win::{approve, choose, restore},
};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

/// Who has the runner after a pass of the game link.
#[derive(Clone, Copy)]
pub(in crate::host) enum Floor {
    /// The console. No game is linked.
    Free,
    /// A game that cannot take held speech yet. Nothing else may read the runner.
    Game,
    /// A game that has just run the talk key. Nothing else may read the runner.
    Speech,
    /// The console again, on a session that has just replaced the game's.
    Back,
    /// A desktop lease remains while the game waits for readiness, or while it is quiet but
    /// still runs.
    Waiting,
    /// The desktop lease ended; release the runner.
    Release,
}

/// A game that can take the runner over, as the console loop drives it.
pub(in crate::host) trait Guest<R, S> {
    /// Watches for a game, and talks for the linked one. Its speech goes to `queue`.
    /// Runs `voice` for a game that can take held speech, and returns `Speech`.
    fn tick(
        &mut self,
        runner: &mut R,
        sink: &mut S,
        queue: &mut Queue,
        voice: &mut impl Voice,
        console: &mut Console<'_, impl Write>,
    ) -> Result<Floor>;
}

/// `None` is no game link, as when another BouBou answers games.
impl<R, S, G: Guest<R, S>> Guest<R, S> for Option<G> {
    fn tick(
        &mut self,
        runner: &mut R,
        sink: &mut S,
        queue: &mut Queue,
        voice: &mut impl Voice,
        console: &mut Console<'_, impl Write>,
    ) -> Result<Floor> {
        match self {
            Some(guest) => guest.tick(runner, sink, queue, voice, console),
            None => Ok(Floor::Free),
        }
    }
}

/// Sends each typed line once the conversation is idle and no hold is open,
/// unsent or unanswered, so lines typed during a reply or a hold wait in order.
/// Prints reply text as it arrives. What the runner heard from a held recording
/// prints on its own line, as does a notice from the voice or about a hold that came
/// to nothing. Ends once the input has closed, no hold is pending and the
/// conversation is idle. While a game is linked, only the game talks: typed lines and
/// the end of the input wait, and the talk key goes to the game.
pub(in crate::host) fn converse<R: Holds, S: Sink>(
    guest: &mut impl Guest<R, S>,
    runner: &mut R,
    sink: &mut S,
    voice: &mut impl Voice,
    input: &Receiver<io::Result<String>>,
    out: &mut impl Write,
    now: impl FnMut() -> Instant,
) -> Result<()> {
    let result = take_turns(guest, runner, sink, voice, input, out, now);
    // An error, such as Ctrl+C, also ends the reply that still plays.
    let cleared = sink.clear().map_err(playback);
    gaps::report(|| sink.take_stats());
    result.and(cleared)
}

fn take_turns<R: Holds, S: Sink>(
    guest: &mut impl Guest<R, S>,
    runner: &mut R,
    sink: &mut S,
    voice: &mut impl Voice,
    input: &Receiver<io::Result<String>>,
    out: &mut impl Write,
    mut now: impl FnMut() -> Instant,
) -> Result<()> {
    let mut talk = Conversation::new(now());
    let mut console = Console { out, open: false };
    // The game's speech, and since when none of it has played.
    let mut queue = Queue::default();
    let mut stuck = None;
    let mut closed = false;
    let mut sound = !sink.silent();
    loop {
        // First, so nothing below uses a session that has just been replaced.
        match guest.tick(runner, sink, &mut queue, voice, &mut console)? {
            Floor::Free => {}
            floor @ (Floor::Game | Floor::Speech) => {
                let at = now();
                if matches!(floor, Floor::Game) {
                    voice.discard(at);
                }
                if let Some(line) = voice.notice() {
                    console.line(line)?;
                }
                if closed {
                    sink.reopen(at).map_err(playback)?;
                    closed = false;
                }
                let played = queue.refill(sink, at)?;
                for event in queue.take_due() {
                    runner.send_event(event)?;
                }
                if played || queue.idle(sink)? {
                    stuck = None;
                }
                if let Some(line) = sound_line(&mut sound, sink) {
                    console.line(line)?;
                }
                ensure!(
                    at.saturating_duration_since(*stuck.get_or_insert(at)) < STALL,
                    "Reply playback stopped making progress. Check the output device and restart."
                );
                continue;
            }
            Floor::Back => {
                talk = Conversation::new(now());
                stuck = None;
                // Presses made while the session was being replaced are dropped too.
                voice.discard(now());
            }
            Floor::Waiting => {
                // No game can take a hold now, and the next link needs a fresh press.
                voice.discard(now());
                // The player may change the sound output before the next link.
                sink.close();
                closed = true;
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            Floor::Release => {
                voice.discard(now());
                return Ok(());
            }
        }
        // Key edges first, so a press cuts the reply before more of it is read.
        let output = voice.tick(&mut talk, runner, sink, now())?;
        console.show(output)?;
        for line in [voice.notice(), talk.notice()].into_iter().flatten() {
            console.line(line)?;
        }
        if !voice.busy() && talk.idle(sink)? {
            console.close()?;
            match input.try_recv() {
                Ok(Ok(line)) => {
                    let text = line.trim();
                    if !text.is_empty() {
                        talk.say(runner, sink, text, now())?;
                    }
                    continue;
                }
                // The error could repeat what was typed.
                Ok(Err(_)) => bail!("Cannot read typed input."),
                Err(TryRecvError::Disconnected) => return Ok(()),
                Err(TryRecvError::Empty) => {}
            }
        }
        // The runner waits briefly for an event, so this loop does not spin.
        let output = talk.poll(runner, sink, now())?;
        console.show(output)?;
        if let Some(line) = sound_line(&mut sound, sink) {
            console.line(line)?;
        }
    }
}

/// What to tell the person once the sound output has gone or come back. A change from one device
/// to another needs no words.
fn sound_line(sound: &mut bool, sink: &impl Sink) -> Option<&'static str> {
    if sink.silent() != *sound {
        return None;
    }
    *sound = !*sound;
    Some(if *sound {
        "There is a sound output now. The next reply plays on it."
    } else {
        NO_SOUND
    })
}

const NO_SOUND: &str =
    "Cannot open a Windows sound output. Replies show as text only until there is one.";

/// `text` on one line without control characters. Names and text from a game or the
/// model could otherwise carry terminal commands, or fake a line of their own.
fn plain(text: &str) -> String {
    text.replace(char::is_control, " ")
}

pub(in crate::host) struct Console<'a, W> {
    out: &'a mut W,
    /// Reply text has been printed without its closing newline.
    open: bool,
}

impl<W: Write> Console<'_, W> {
    fn show(&mut self, output: Option<Output>) -> Result<()> {
        match output {
            Some(Output::Text(text)) => {
                // A model may break its reply into lines.
                let lines: Vec<_> = text.split('\n').map(plain).collect();
                write!(self.out, "{}", lines.join("\n"))?;
                self.open = true;
            }
            Some(Output::Heard(text)) => {
                return self.line(&format!("You: {text}"));
            }
            Some(Output::Interrupted) => {
                let space = if self.open { " " } else { "" };
                writeln!(self.out, "{space}[interrupted]")?;
                self.open = false;
            }
            None => return Ok(()),
        }
        self.out.flush()?;
        Ok(())
    }

    /// Prints on its own line, even in the middle of reply text.
    fn line(&mut self, text: &str) -> Result<()> {
        self.close()?;
        writeln!(self.out, "{}", plain(text))?;
        self.out.flush()?;
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        if self.open {
            writeln!(self.out)?;
            self.out.flush()?;
            self.open = false;
        }
        Ok(())
    }
}

/// Runs `work` on another thread and calls `tick` on this one until it ends. `work` must
/// watch `stop`, which a failed `tick` sets. That error then wins over the cancellation.
pub(in crate::host) fn beside(
    stop: &AtomicBool,
    mut tick: impl FnMut() -> Result<()>,
    work: impl FnOnce() -> Result<()> + Send,
) -> Result<()> {
    thread::scope(|scope| {
        let work = scope.spawn(work);
        let mut ticked = Ok(());
        while !work.is_finished() {
            if ticked.is_ok() {
                ticked = tick();
                if ticked.is_err() {
                    stop.store(true, Ordering::Release);
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
        let worked = work
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        ticked.and(worked)
    })
}

/// Whether a game uses BouBou, even one that paused before its runner started. Setup changes
/// nothing then.
#[cfg(windows)]
pub(crate) static RESERVED: AtomicBool = AtomicBool::new(false);

/// The runner that `serve` answers games with.
#[cfg(windows)]
#[derive(Debug, PartialEq)]
pub(crate) enum Source {
    /// Installed by hand: its folder, its index and the digest of that.
    Installed(std::path::PathBuf, std::path::PathBuf, String),
    /// Prepared in this folder, which only the desktop app uses.
    Download(std::path::PathBuf, super::verify::install::Release<'static>),
}

#[cfg(windows)]
impl Source {
    /// Where the runner and its index are, and the digest of that, once the runner is complete.
    /// `None` once `stop` is set. Meanwhile the games in `group` are told to wait.
    fn prepare(
        &self,
        controls: &Controls,
        stop: &AtomicBool,
        group: &mut crate::link::desktop::DesktopGroup,
    ) -> Result<Option<(std::path::PathBuf, std::path::PathBuf, String)>> {
        use super::{adapter, exit, runner::Owner, verify::install};

        let (home, release) = match self {
            Self::Installed(root, index, pin) => {
                return Ok(Some((root.clone(), index.clone(), pin.clone())));
            }
            Self::Download(home, release) => (home.clone(), *release),
        };
        let pin = release.index_sha256;
        let shown = controls.card;
        let work = move |work: &desktop_setup::Work| {
            work.prepare(
                &home,
                pin,
                |check| {
                    let card = adapter::find(true, &check);
                    *(shown.lock()).unwrap_or_else(std::sync::PoisonError::into_inner) =
                        card.as_ref().ok().map(ToString::to_string);
                    card?.check(true)
                },
                |check, progress| install::install(&home, &release, check, progress),
                |folder| {
                    let (root, index) = (folder.join(install::RUNNER), folder.join(install::INDEX));
                    let mut owner = Owner::default();
                    owner.start(&root, &index, pin, false, true, work.cancelled.clone())?;
                    owner.connect(Duration::from_secs(300))?;
                    let replied = desktop_setup::reply(&mut owner);
                    exit::settle(replied, owner.stop())
                },
            )
        };
        let folder = desktop_setup::run(controls, stop, work, |fix| {
            group.wait(fix, |game| game::wait(game, &mut io::sink()))?;
            Ok(group.holds())
        })?;
        Ok(folder.map(|folder| {
            let (root, index) = (folder.join(install::RUNNER), folder.join(install::INDEX));
            (root, index, pin.to_owned())
        }))
    }
}

/// Answers games for this user from the desktop app, with no console. The runner starts for a
/// live game, and a game that says hello while it loads is told to wait. The player types in the
/// game or, if it was offered voice, holds Right Ctrl in it. The first press opens the microphone,
/// which closes with the runner session (#181 §3.6). Replies play on the default output device while
/// there is one. Ends when `stop` is set or the sender of `typed`, which sends no lines, is dropped.
/// Otherwise the error says why games get no answer, as when another BouBou already answers them.
/// `source` is prepared first, and `controls` are for that.
/// Meanwhile `voice_off` says why the connected game has no voice, and `state` how far the game
/// with the runner has come. `actions` gives a game that asks for it action assistance. Only
/// `approvals` gives an app in the shared folder voice, and it can change any time.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn serve(
    source: &Source,
    controls: &Controls,
    game_folders: Vec<std::path::PathBuf>,
    approvals: &std::sync::Arc<Approvals>,
    stop: std::sync::Arc<AtomicBool>,
    typed: Receiver<io::Result<String>>,
    voice_off: &'static std::sync::Mutex<Option<VoiceOff>>,
    state: &'static std::sync::Mutex<Option<State>>,
    actions: &mut Actions,
) -> Result<(), Trouble> {
    use crate::owner::MailboxWriter;

    // Held until the game's last message is out.
    let Some(_writer) = MailboxWriter::claim()? else {
        return Err(Trouble::Occupied);
    };
    use super::{
        adapter, exit,
        playback::Speaker,
        runner::{Cancelled, check_startup},
    };
    use crate::link;
    use desktop_lifecycle::{Action, Lifecycle};

    let mut group = Box::new(link::desktop::DesktopGroup::new(
        link::Mailboxes::new(game_folders),
        key::front::win::running(approvals.clone()),
    ));
    // No game holds BouBou before its runner is ready, so Setup may replace it.
    RESERVED.store(false, Ordering::Release);
    let Some((root, index, pin)) = source.prepare(controls, &stop, &mut group)? else {
        return Ok(());
    };
    let mut game = game::Games::Desktop {
        group,
        lease: None,
        stop: stop.clone(),
        actions,
        approvals: approvals.clone(),
    };
    let mut lifecycle = Lifecycle::default();
    let mut out = io::sink();
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        game.wait(&mut out)?;
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let lease = game.selected_lease();
        RESERVED.store(game.holds(), Ordering::Release);
        let action = lifecycle.observe(
            lease.map(|(folder, _)| folder),
            lease.is_some_and(|(_, eligible)| eligible),
            stop.load(Ordering::Acquire),
        );
        let Some(Action::Start { folder, attempt }) = action else {
            // The desktop holds an unused sender; Quit sets `stop`.
            thread::sleep(Duration::from_millis(100));
            continue;
        };
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let game::Games::Desktop { lease, actions, .. } = &mut game;
        *lease = Some(folder);
        let mut owner = actions.owner();
        *owner.showing() = Some(desktop_state::Showing::new(state));
        let startup = beside(
            &cancel,
            || {
                game.wait(&mut out)?;
                let lease = game.selected_lease();
                lifecycle.watch(
                    lease.map(|(folder, _)| folder),
                    lease.is_some_and(|(_, eligible)| eligible),
                    stop.load(Ordering::Acquire),
                    &cancel,
                );
                Ok(())
            },
            || {
                // An unsupported PC reads no runner file (#181 §3.2). `start` checks again,
                // because the card can change while the files are verified.
                adapter::select(true, &|| check_startup(&cancel))?;
                owner.start(&root, &index, &pin, true, true, cancel.clone())?;
                owner.connect(Duration::from_secs(300))
            },
        );
        game.wait(&mut out)?;
        let lease = game.selected_lease();
        let lost = matches!(
            lifecycle.observe(
                lease.map(|(folder, _)| folder),
                lease.is_some_and(|(_, eligible)| eligible),
                stop.load(Ordering::Acquire)
            ),
            Some(Action::Stop { .. })
        ) || cancel.load(Ordering::Acquire);
        lifecycle.completed(attempt, startup.as_ref().map(|_| ()).map_err(|_| ()));
        if lost {
            owner.stop()?;
            lifecycle.stopped(attempt);
            if let Err(error) = startup
                && !error.is::<Cancelled>()
            {
                game.runner_failed(Instant::now());
                return Err(error.into());
            }
            continue;
        }
        if let Err(error) = startup {
            if !error.is::<Cancelled>() {
                game.runner_failed(Instant::now());
            }
            return Err(error.into());
        }
        let mut speaker = DefaultDevice::new(Speaker::open);
        speaker.reopen(Instant::now()).map_err(playback)?;
        let mut speech = desktop_speech::Speech::start(voice_off, approvals.clone());
        let result = converse(
            &mut game,
            &mut owner,
            &mut speaker,
            &mut speech,
            &typed,
            &mut out,
            Instant::now,
        );
        // First, so the microphone does not stay open while the runner stops.
        drop(speech);
        if let Err(error) = &result
            && !error.is::<Cancelled>()
        {
            game.runner_failed(Instant::now());
        }
        drop(speaker);
        if stop.load(Ordering::Acquire) {
            // An orderly stop can take seconds, so the games' last messages go out first.
            let game::Games::Desktop { group, .. } = game;
            group.finish(Duration::from_secs(2));
            result.and(owner.stop())?;
            return Ok(());
        }
        lifecycle.release(attempt);
        let stopped = owner.stop();
        if stopped.is_ok() {
            lifecycle.stopped(attempt);
        }
        exit::settle(result, stopped)?;
    }
}

#[cfg(test)]
mod tests;

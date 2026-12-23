//! The live conversation shared by microphones and browsers. Liquid submits local turns;
//! the modular runner endpoints a continuous stream of gated microphone audio itself, except
//! with push to talk, where key-up ends the turn.

use crate::{
    Conversation, Output, Terminal,
    audio::{Audio, CaptureFrame, CapturedAudio, Device, Route},
    gaps::{self, Chunks, Hold},
    link::{Game, HEARD},
    modular::{Server, Session},
    next_event, progress,
    talk::{Note, Panel},
    trace,
    voice::{MAX_TURN_SAMPLES, PendingAudio, Segment, Voice},
};
use anyhow::{Result, bail, ensure};
use crossterm::event::{Event, KeyCode, KeyModifiers};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};

pub(super) enum Model<'a> {
    Liquid(&'a mut dyn Conversation, PendingAudio),
    Modular(&'a mut Server, &'a mut Session),
}

impl<'a> Model<'a> {
    pub fn liquid(chat: &'a mut dyn Conversation) -> Self {
        Self::Liquid(chat, PendingAudio::default())
    }

    fn capture(&mut self, segment: Option<Segment>) -> Result<()> {
        match self {
            Self::Liquid(_, pending) => {
                if let Some(segment) = segment {
                    let event = match &segment {
                        Segment::Start(_) => Some("input.start"),
                        Segment::End(_) => Some("input.end"),
                        Segment::Continue(_) => None,
                    };
                    let turn = pending.push(segment)?;
                    if let (Some(event), Some(turn)) = (event, turn) {
                        trace(event, format_args!("turn={turn}"));
                    }
                }
                Ok(())
            }
            Self::Modular(_, session) => session.capture(segment),
        }
    }

    fn end_at_device_change(&mut self, active: bool) -> Result<()> {
        match self {
            Self::Liquid(..) if active => self.capture(Some(Segment::End(Vec::new()))),
            Self::Liquid(..) => Ok(()),
            Self::Modular(_, session) => session.end_input(),
        }
    }

    fn interrupt(&mut self, playing: bool) -> Result<bool> {
        match self {
            Self::Liquid(chat, _) if chat.busy() || playing => chat.interrupt(),
            Self::Liquid(..) => Ok(false),
            Self::Modular(_, session) => session.interrupt(),
        }
    }

    fn pause(&mut self) -> Result<()> {
        match self {
            Self::Liquid(chat, pending) => {
                pending.clear();
                chat.interrupt()?;
                chat.end_input_without_response()
            }
            Self::Modular(_, session) => session.pause(),
        }
    }

    fn poll(&mut self) -> Result<Option<Output>> {
        match self {
            Self::Liquid(chat, _) => chat.poll(),
            Self::Modular(_, session) => session.poll(),
        }
    }

    /// The conversation item that the last speech from `poll` belongs to. Liquid has none.
    fn item(&self) -> Option<&str> {
        match self {
            Self::Liquid(..) => None,
            Self::Modular(_, session) => session.item(),
        }
    }

    /// Tells the runner where the speaker stopped. It has to know of the cancel before.
    fn stopped(&mut self, heard: Vec<Value>) -> Result<()> {
        if let Self::Modular(_, session) = self {
            for event in heard {
                session.send_event(event)?;
            }
        }
        Ok(())
    }

    /// A local turn ended. Liquid sends it once the speaker is idle. The runner answers a held
    /// turn as soon as it ends, if it heard speech, and its server VAD ends the others itself.
    fn turn_ended(&mut self, speaker_idle: bool, panel: &mut Panel) -> Result<()> {
        if let Self::Modular(_, session) = self
            && session.push_to_talk()
        {
            panel.note(Note::Sent);
        }
        self.submit(true, speaker_idle, panel)
    }

    fn submit(&mut self, allow_finish: bool, speaker_idle: bool, panel: &mut Panel) -> Result<()> {
        if let Self::Liquid(chat, pending) = self
            && speaker_idle
            && send_pending(pending, *chat, allow_finish)?
        {
            panel.note(Note::Thinking);
        }
        Ok(())
    }
}

pub(super) fn send_pending(
    pending: &mut PendingAudio,
    chat: &mut dyn Conversation,
    allow_finish: bool,
) -> Result<bool> {
    if chat.ready_for_audio()?
        && let Some((turn, pcm, end)) = pending.take(allow_finish)
    {
        chat.append_audio(&pcm)?;
        if end {
            trace("input.submit", format_args!("turn={turn}"));
            chat.finish_audio()?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// Push to talk, in manual mode: each Enter on the terminal is the next of these. A caller that
/// sees a key's press and release reports each.
enum Key {
    Down,
    Up,
}

struct Recording {
    since: Instant,
    submit_at: Option<Instant>,
    samples: usize,
}

enum Input {
    Automatic(Voice),
    Manual(Option<Recording>),
}

impl Input {
    fn new(manual: bool) -> Self {
        if manual {
            Self::Manual(None)
        } else {
            Self::Automatic(Voice::new())
        }
    }

    fn active(&self) -> bool {
        match self {
            Self::Automatic(voice) => voice.is_active(),
            Self::Manual(recording) => recording.is_some(),
        }
    }

    fn frame(&mut self, frame: CapturedAudio, panel: &mut Panel) -> Result<Option<Segment>> {
        match self {
            Self::Automatic(voice) => {
                voice.push_checked(frame.samples, frame.near_end_speech, |preroll| {
                    frame.playback.map_or(0, |r| r.echo_frames(preroll))
                })
            }
            Self::Manual(Some(recording)) if frame.captured_at >= recording.since => {
                if recording
                    .submit_at
                    .is_some_and(|end| frame.captured_at > end)
                {
                    // Frames arrive in order: only now do we have everything before Enter.
                    // A tap or a hold that captured nothing still ends; it carries no audio.
                    if recording.samples == 0 {
                        panel.note(Note::NothingRecorded);
                    }
                    *self = Self::Manual(None);
                    return Ok(Some(Segment::End(Vec::new())));
                }
                recording.samples += frame.samples.len();
                if recording.samples == MAX_TURN_SAMPLES {
                    *self = Self::Manual(None);
                    return Ok(Some(Segment::End(frame.samples)));
                }
                Ok(Some(Segment::Continue(frame.samples)))
            }
            Self::Manual(_) => Ok(None),
        }
    }

    /// Reset preroll as well as open turns. An empty manual recording can keep waiting.
    fn device_changed(&mut self) -> bool {
        match self {
            Self::Automatic(voice) => std::mem::replace(voice, Voice::new()).is_active(),
            Self::Manual(recording) => recording.take_if(|r| r.samples > 0).is_some(),
        }
    }
}

/// The device holds at most five seconds. Keep the rest in the chunks the model delivered.
const PLAYBACK_AHEAD: usize = 5 * 24_000;
/// Native playback is acknowledged per buffer. Refill before the speaker runs dry.
const PLAYBACK_CHUNK: usize = 2_400;
/// The macOS runner forgets the audio of older items too.
const ITEMS_KEPT: usize = 32;

pub(crate) struct Speaker {
    /// Speech that the device has no room for yet. `None` is the end of a reply.
    chunks: Chunks,
    /// The conversation items of the latest speech, each with its samples so far.
    items: VecDeque<(String, usize)>,
    hold: Hold,
    offset: usize,
    scheduled: usize,
    last_progress: Instant,
}

impl Speaker {
    pub(crate) fn new() -> Self {
        Self {
            chunks: Chunks::new(),
            items: VecDeque::new(),
            hold: Hold::default(),
            offset: 0,
            scheduled: 0,
            last_progress: Instant::now(),
        }
    }

    pub(crate) fn playing(&self, audio: &dyn Device) -> bool {
        self.chunks.iter().any(Option::is_some) || audio.pending_samples() > 0
    }

    pub(crate) fn push(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        if let Some(item) = item {
            if self.items.back().is_none_or(|(last, _)| last != item) {
                if self.items.len() == ITEMS_KEPT {
                    self.items.pop_front();
                }
                self.items.push_back((item.to_owned(), 0));
            }
            self.items.back_mut().expect("the item of this speech").1 += pcm.len();
        }
        self.chunks.push_back(Some(pcm));
    }

    /// The reply has no more speech. The device learns it once it has all of it.
    pub(crate) fn finish(&mut self) {
        self.chunks.push_back(None);
    }

    /// Drops what the device has no room for yet.
    pub(crate) fn forget(&mut self) {
        self.chunks.clear();
        self.items.clear();
        self.hold = Hold::default();
        self.offset = 0;
    }

    /// Stops the speech. Returns what the runner has to know about it, once it knows of the cancel:
    /// how much of each item that did not play whole was heard. No item means that all was.
    pub(crate) fn clear(
        &mut self,
        audio: &mut dyn Device,
        panel: &mut Panel,
    ) -> Result<Vec<Value>> {
        let waiting = self.chunks.iter().flatten().map(Vec::len).sum::<usize>() - self.offset;
        let items = std::mem::take(&mut self.items);
        self.forget();
        let mut unplayed = waiting + audio.clear()?;
        gaps::report(|| audio.take_stats());
        panel.silenced();
        let mut heard = Vec::new();
        for (item, samples) in items.into_iter().rev() {
            if unplayed == 0 {
                break;
            }
            let cut = samples.min(unplayed);
            unplayed -= cut;
            heard.push(json!({
                "type": "conversation.item.truncate", "event_id": HEARD, "item_id": item,
                "content_index": 0, "audio_end_ms": (samples - cut) / 24
            }));
        }
        heard.reverse();
        Ok(heard)
    }

    pub(crate) fn refill(
        &mut self,
        audio: &mut dyn Device,
        panel: &mut Panel,
        now: Instant,
    ) -> Result<()> {
        gaps::report(|| audio.take_stats());
        let pending = audio.pending_samples();
        if pending == 0 || pending < self.scheduled {
            self.last_progress = now;
        }
        ensure!(
            now - self.last_progress < Duration::from_secs(120),
            "Audio playback stopped making progress. Check the output device and restart."
        );
        self.scheduled = pending;
        while let Some(chunk) = self.chunks.front() {
            let Some(chunk) = chunk else {
                audio.finish()?;
                self.chunks.pop_front();
                self.hold = Hold::default();
                continue;
            };
            if self.scheduled >= PLAYBACK_AHEAD
                || (self.hold).keeps(&self.chunks, self.offset, self.scheduled, now)
            {
                break;
            }
            let room = (PLAYBACK_AHEAD - self.scheduled).min(PLAYBACK_CHUNK);
            let end = (self.offset + room).min(chunk.len());
            let pcm = &chunk[self.offset..end];
            audio.enqueue(pcm)?;
            panel.played(pcm);
            self.scheduled += pcm.len();
            if end == chunk.len() {
                self.chunks.pop_front();
                self.offset = 0;
            } else {
                self.offset = end;
            }
        }
        Ok(())
    }
}

/// The conversation at the microphone. With `game`, a game that links through its mailbox takes
/// the runner while it is linked; push to talk is then how the player speaks to it.
pub(super) fn microphone(
    cache: &Path,
    model: Model<'_>,
    stopped: &AtomicBool,
    manual: bool,
    route: &Route,
    language: &str,
    mut game: Option<&mut Game>,
) -> Result<()> {
    let (mut audio, captured) = {
        let _progress = progress::opening_audio();
        Audio::start(cache, !manual, route, stopped)?
    };
    if !progress::finish(&progress::ready(language)) {
        eprintln!("Ready. Speak {language}.");
    }
    let result = converse(
        model,
        &mut audio,
        &captured,
        stopped,
        manual,
        game.as_deref_mut(),
        None,
    );
    if result.is_err()
        && let Some(game) = game
    {
        game.runner_failed(Instant::now());
    }
    result
}

/// What a control source asks of the shared loop. The terminal maps Ctrl+C, Esc and Enter here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Intent {
    /// End the conversation.
    Stop,
    /// Pause listening and drop the reply, unless a linked game owns pausing.
    Pause,
    /// Resume after a pause. In manual mode, also the next push-to-talk press or release.
    Talk,
}

/// Where the loop reads intents. It polls without blocking, once per pass.
pub(crate) trait Controls {
    fn next(&mut self, panel: &mut Panel) -> Result<Option<Intent>>;
}

/// The terminal adapter: the only place the loop enters raw mode or reads keys, from stdin or
/// from the phone page's controls.
struct Keys<'a> {
    _raw: Terminal,
    door: Option<&'a crate::serve::Door>,
}

impl Controls for Keys<'_> {
    fn next(&mut self, panel: &mut Panel) -> Result<Option<Intent>> {
        let event = match self.door {
            Some(door) => door.phone_event(|line| panel.notice(line))?,
            None => next_event(Duration::ZERO)?,
        };
        Ok(event.and_then(intent))
    }
}

fn intent(event: Event) -> Option<Intent> {
    let Event::Key(key) = event else {
        return None;
    };
    match key.code {
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Some(Intent::Stop),
        KeyCode::Esc => Some(Intent::Pause),
        KeyCode::Enter => Some(Intent::Talk),
        _ => None,
    }
}

pub(super) fn converse(
    model: Model<'_>,
    audio: &mut dyn Device,
    captured: &Receiver<CaptureFrame>,
    stopped: &AtomicBool,
    manual: bool,
    game: Option<&mut Game>,
    door: Option<&crate::serve::Door>,
) -> Result<()> {
    let mut keys = Keys {
        _raw: Terminal::enter()?,
        door,
    };
    drive(model, audio, captured, stopped, manual, game, &mut keys)
}

/// The shared live loop. It never touches the terminal: `controls` supplies every intent, and
/// `stopped` ends it from anywhere.
pub(crate) fn drive(
    model: Model<'_>,
    audio: &mut dyn Device,
    captured: &Receiver<CaptureFrame>,
    stopped: &AtomicBool,
    manual: bool,
    mut owner: Option<&mut Game>,
    controls: &mut dyn Controls,
) -> Result<()> {
    let mut panel = Panel::new(manual);
    let game = owner.as_deref_mut();
    let result = take_turns(
        model, audio, captured, stopped, manual, game, controls, &mut panel,
    );
    // An error, such as a browser that left, also ends the reply that still plays.
    let cleared = audio.clear();
    gaps::report(|| audio.take_stats());
    result.and(cleared)?;
    if let Some(game) = owner {
        game.finish(None);
    }
    Ok(())
}

/// Runs the loop until it is stopped or fails. `drive` clears the audio.
#[allow(clippy::too_many_arguments)]
fn take_turns(
    mut model: Model<'_>,
    audio: &mut dyn Device,
    captured: &Receiver<CaptureFrame>,
    stopped: &AtomicBool,
    manual: bool,
    owner: Option<&mut Game>,
    controls: &mut dyn Controls,
    panel: &mut Panel,
) -> Result<()> {
    struct StopWriting<'a>(Option<&'a mut Game>);

    impl Drop for StopWriting<'_> {
        fn drop(&mut self) {
            if let Some(game) = &mut self.0 {
                game.stop_writing();
            }
        }
    }

    panel.note(Note::Intro);
    let mut input = Input::new(manual);
    let mut listening = Some(Instant::now());
    let mut speaker = Speaker::new();
    let label = match model {
        Model::Liquid(..) => "Liquid",
        Model::Modular(..) => "Qwen",
    };
    // Join before the panel can block on stderr during error cleanup.
    let mut writing = StopWriting(owner);
    let mut game = writing.0.as_deref_mut();
    while !stopped.load(Ordering::SeqCst) {
        audio.check_error()?;
        if let Model::Modular(server, _) = &mut model {
            server.check()?;
        }
        if let Some(game) = &mut game {
            let talk = match &mut model {
                Model::Modular(server, session) => Some((&mut **server, &mut **session, captured)),
                Model::Liquid(..) => None,
            };
            let held = matches!(input, Input::Manual(Some(_)));
            if game.tick(talk, manual, held, &mut speaker, audio, panel, stopped)? {
                // Frames queued before this handoff must not reach the next conversation.
                if listening.is_some() {
                    listening = Some(Instant::now());
                }
                input = Input::new(game.linked() || manual);
                // While paused, the microphone stays paused until Enter.
                if listening.is_some() {
                    panel.note(if game.linked() {
                        Note::Sent
                    } else {
                        Note::Resumed
                    });
                }
            }
        }
        let linked = game.as_ref().is_some_and(|game| game.linked());
        let configuring = game.as_deref().is_some_and(Game::configuring);
        if let Some(intent) = controls.next(panel)? {
            match intent {
                Intent::Stop => {
                    stopped.store(true, Ordering::SeqCst);
                    break;
                }
                // A linked game pauses the conversation itself.
                Intent::Pause if !linked && listening.take().is_some() => {
                    trace(
                        "pause.key",
                        format_args!("queued_samples={}", audio.pending_samples()),
                    );
                    let heard = speaker.clear(audio, panel)?;
                    model.pause()?;
                    model.stopped(heard)?;
                    input = Input::new(manual);
                    trace("pause.latched", format_args!(""));
                    panel.note(Note::Paused);
                }
                Intent::Talk if configuring => {}
                Intent::Talk => {
                    let now = Instant::now();
                    if listening.is_none() {
                        listening = Some(now);
                        trace("resume.key", format_args!(""));
                        panel.note(Note::Resumed);
                    }
                    if let Input::Manual(recording) = &input {
                        let key = if recording.is_some() {
                            Key::Up
                        } else {
                            Key::Down
                        };
                        if let (Key::Down, Some(game), Model::Modular(_, session)) =
                            (&key, &mut game, &mut model)
                        {
                            game.speech(now, session)?;
                        }
                        push_to_talk(key, now, &mut input, &mut model, &mut speaker, audio, panel)?;
                    }
                }
                Intent::Pause => {}
            }
        }
        // Bound both sides: neither a hot microphone nor a burst of output can starve keys.
        for _ in 0..64 {
            let segment = match captured.try_recv() {
                Ok(CaptureFrame::Samples(frame))
                    if listening.is_some_and(|t| frame.captured_at >= t) =>
                {
                    panel.mic(&frame.samples);
                    input.frame(frame, panel)?
                }
                Ok(CaptureFrame::Samples(_)) => None,
                Ok(CaptureFrame::Discontinuity) => {
                    let ended = input.device_changed();
                    model.end_at_device_change(ended)?;
                    if ended {
                        model.turn_ended(!speaker.playing(audio), panel)?;
                        if let Some(game) = &mut game {
                            game.spoken(Instant::now());
                        }
                    }
                    continue;
                }
                Ok(CaptureFrame::Error(error)) => bail!("Audio: {error}"),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => bail!(
                    "The audio device disconnected. Restart after checking the selected devices."
                ),
            };
            // Drain capture and surface device errors during negotiation. Even a
            // silent append counts as uncommitted input on a manual session.
            if configuring {
                continue;
            }
            if matches!(segment, Some(Segment::Start(_))) {
                begin_turn(&mut model, &mut speaker, audio, panel)?;
            }
            let end = matches!(segment, Some(Segment::End(_)));
            model.capture(segment)?;
            if end {
                model.turn_ended(!speaker.playing(audio), panel)?;
                if let Some(game) = &mut game {
                    game.spoken(Instant::now());
                }
            }
        }
        // While a game is linked, it reads the runner's events itself.
        for _ in 0..64 {
            if linked {
                break;
            }
            let Some(output) = model.poll()? else { break };
            match output {
                Output::ContextCleared => panel.note(Note::ContextCleared),
                _ if listening.is_none() => {
                    model.interrupt(false)?;
                }
                Output::Heard(text) => panel.heard(&text),
                Output::Text(text) => panel.reply(label, &text),
                Output::Audio(pcm) => speaker.push(pcm, model.item()),
                Output::SpeechStarted if speaker.playing(audio) => {
                    let heard = speaker.clear(audio, panel)?;
                    model.stopped(heard)?;
                }
                Output::Done => {
                    panel.reply_done();
                    speaker.finish();
                }
                // The rest of an interrupted reply is muted, and so is its end.
                Output::SpeechStarted | Output::Interrupted => speaker.finish(),
            }
        }
        speaker.refill(audio, panel, Instant::now())?;
        model.submit(!input.active(), !speaker.playing(audio), panel)?;
        panel.tick(audio.pending_samples());
    }
    Ok(())
}

/// Key-down cancels the reply and its playback, then records. The recording ends with the first
/// frame captured after key-up.
fn push_to_talk(
    key: Key,
    at: Instant,
    input: &mut Input,
    model: &mut Model<'_>,
    speaker: &mut Speaker,
    audio: &mut dyn Device,
    panel: &mut Panel,
) -> Result<()> {
    let Input::Manual(recording) = input else {
        return Ok(());
    };
    match (key, recording) {
        (Key::Up, Some(recording)) => {
            recording.submit_at.get_or_insert(at);
        }
        (Key::Down, recording @ None) => {
            if !begin_turn(model, speaker, audio, panel)? {
                return Ok(());
            }
            model.capture(Some(Segment::Start(Vec::new())))?;
            *recording = Some(Recording {
                since: at,
                submit_at: None,
                samples: 0,
            });
            panel.note(Note::Recording);
        }
        // A press while recording, or a release with nothing held.
        _ => {}
    }
    Ok(())
}

fn begin_turn(
    model: &mut Model<'_>,
    speaker: &mut Speaker,
    audio: &mut dyn Device,
    panel: &mut Panel,
) -> Result<bool> {
    if let Model::Liquid(_, pending) = model
        && !pending.can_start()
    {
        panel.note(Note::InputQueueFull);
        return Ok(false);
    }
    let playing = speaker.playing(audio);
    if model.interrupt(playing)? || playing {
        let heard = speaker.clear(audio, panel)?;
        model.stopped(heard)?;
        panel.note(Note::Interrupted);
    }
    panel.reply_close();
    Ok(true)
}

#[cfg(test)]
pub(crate) mod tests;

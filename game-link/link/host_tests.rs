//! One mailbox conversation on a scripted host, on every platform.
mod ownership;
mod playback;
mod recovery;
mod settings;
mod shared_folder;
mod talk_key;
mod voice;
mod welcome;

use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, Sender, channel},
};

/// Confirms each session, and answers each request with one line of speech.
#[derive(Default)]
struct Scripted {
    /// There is no conversation yet.
    loading: bool,
    /// Takes requests without answering them.
    hangs: bool,
    /// Gives the link no events yet.
    withheld: bool,
    /// The largest context budget. Like an older runner, one without it only echoes that and a token limit.
    maximum: Option<u64>,
    /// Leaves the deadlines to the host. An older runner does not.
    patient: bool,
    /// Confirms the settings that change the prompt. An older runner only echoes them.
    prompts: bool,
    /// Reads exact lines of up to 4,096 characters. An older runner does not say so.
    reads: bool,
    /// Each reply ends at its token limit.
    cuts: bool,
    /// Each reply fails without a word.
    fails: bool,
    /// Hands over this sample beside the next audio event, like a session in this process, and
    /// then the number after it.
    native: Option<i16>,
    pcm: Option<Vec<i16>>,
    playing: bool,
    no_speaker: bool,
    restarts: Vec<bool>,
    sent: Vec<Value>,
    events: VecDeque<Value>,
    played: Vec<i16>,
    /// How much had played when each reply ended.
    finished: Vec<usize>,
    silenced: usize,
    asked: usize,
    /// What the next stop tells of the reply.
    heard: Vec<Value>,
    shown: Vec<String>,
}

impl Host for Scripted {
    fn talking(&self) -> bool {
        !self.loading
    }

    fn restart(&mut self, linked: bool) -> Result<()> {
        self.restarts.push(linked);
        self.events.clear();
        Ok(())
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        match event["type"].as_str().unwrap() {
            "session.update" => {
                let mut session = event["session"].clone();
                session["id"] = json!("session");
                let mut receipt = json!({"type": "session.updated", "session": session});
                if let (Some(maximum), Some(budget)) = (self.maximum, session.get("context_budget"))
                {
                    let total = match budget.get("total_tokens") {
                        None if budget.is_object() => Some(8192),
                        total => total.and_then(Value::as_u64),
                    };
                    if let Some(total) = total.filter(|t| (257..=maximum).contains(t)) {
                        receipt["context_budget_confirmed"] =
                            json!({"total_tokens": total, "maximum_tokens": maximum});
                    } else {
                        receipt = json!({"type": "error", "error": {"type": "invalid_request_error",
                            "code": "invalid_value", "event_id": event["event_id"],
                            "param": "session.context_budget.total_tokens",
                            "minimum": 257, "maximum": maximum}});
                    }
                }
                if let (Some(maximum), Some(limit)) =
                    (self.maximum, session.get("max_output_tokens"))
                {
                    let budget = &receipt["context_budget_confirmed"]["total_tokens"];
                    let total = budget.as_u64().unwrap_or(maximum.min(8192));
                    if receipt["type"] == "session.updated" && limit.as_u64().unwrap() < total {
                        receipt["max_output_tokens_confirmed"] = json!(true);
                    } else if receipt["type"] == "session.updated" {
                        receipt = json!({"type": "error", "error": {"type": "invalid_request_error",
                            "code": "invalid_value", "event_id": event["event_id"],
                            "param": "session.max_output_tokens",
                            "minimum": 1, "maximum": total - 1}});
                    }
                }
                if self.patient {
                    receipt["host_deadlines_confirmed"] = json!(true);
                }
                if self.reads {
                    receipt["long_reply_confirmed"] = json!({"maximum_characters": 4096});
                }
                for flag in ["exact_instructions", "app_reply_length"] {
                    if self.prompts && session[flag] == true {
                        receipt[format!("{flag}_confirmed")] = json!(true);
                    }
                }
                if session["decision_turns"] == true {
                    receipt["decision_turns_confirmed"] = json!(true);
                }
                self.events.push_back(receipt);
            }
            ACCEPT => self.events.push_back(json!({
                "type":"conversation.item.created","item":{"id":event["item_id"]}
            })),
            "conversation.item.create" => self
                .events
                .push_back(json!({"type": "conversation.item.created", "item": event["item"]})),
            "response.create" if !self.hangs => {
                let response = |status| {
                    json!({"id": "reply", "status": status, "metadata": event["response"]["metadata"],
                    "status_details": {"reason": "max_output_tokens"}})
                };
                let part = |kind, delta| json!({"type": kind, "response_id": "reply", "item_id": "said", "output_index": 0, "content_index": 0, "delta": delta});
                self.events.push_back(
                    json!({"type": "response.created", "response": response("in_progress")}),
                );
                if self.fails {
                    let failed = json!({"type": "response.done", "response": response("failed")});
                    self.events.push_back(failed);
                    self.sent.push(event);
                    return Ok(());
                }
                self.events.extend([
                    part("response.output_audio_transcript.delta", "Hello."),
                    part(
                        "response.output_audio.delta",
                        &STANDARD.encode([1i16, -2].map(i16::to_le_bytes).concat()),
                    ),
                    json!({"type":"response.output_audio.done","response_id":"reply"}),
                    json!({"type": "response.done", "response": response(if self.cuts { "incomplete" } else { "completed" })}),
                ]);
            }
            _ => {}
        }
        self.sent.push(event);
        Ok(())
    }

    fn read(&mut self) -> Result<Option<Value>> {
        if self.withheld {
            return Ok(None);
        }
        let mut event = self.events.pop_front();
        if let (Some(sample), Some(event)) = (&mut self.native, &mut event)
            && event["type"] == "response.output_audio.delta"
        {
            event.as_object_mut().unwrap().remove("delta");
            self.pcm = Some(vec![*sample]);
            *sample += 1;
        }
        Ok(event)
    }

    fn take_pcm(&mut self) -> Option<Vec<i16>> {
        self.pcm.take()
    }

    fn playing(&self) -> bool {
        self.playing
    }

    fn playback_outcome(&mut self) -> DeliveryStatus {
        if self.no_speaker {
            DeliveryStatus::TextOnly
        } else {
            DeliveryStatus::Completed
        }
    }

    fn play(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        assert_eq!(item, Some("said"));
        self.played.extend(pcm);
    }

    fn finish(&mut self) {
        self.finished.push(self.played.len());
    }

    fn silence(&mut self) -> Result<Vec<Value>> {
        self.silenced += 1;
        Ok(std::mem::take(&mut self.heard))
    }

    fn asked(&mut self) {
        self.asked += 1;
    }

    fn show(&mut self, shown: Shown) {
        match shown {
            Shown::Reply(who, text) => self.shown.push(format!("{who}: {text}")),
            Shown::Note(text) => self.shown.push(text),
            Shown::ReplyDone => self.shown.push("[done]".into()),
            Shown::Input(_) => {}
        }
    }
}

struct Mailbox(PathBuf);

impl Mailbox {
    fn new() -> Self {
        let name = format!("boubou-link-host-{}", token::<6>().unwrap());
        let folder = std::env::temp_dir().join(name);
        fs::create_dir(&folder).unwrap();
        Self(folder)
    }

    fn app(&self, lines: &[Value]) {
        use std::io::Write;

        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.0.join("to_boubou.txt"))
            .unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    /// Dates the game's last write this many milliseconds from now.
    fn date(&self, ms: i64) {
        let (now, offset) = (SystemTime::now(), Duration::from_millis(ms.unsigned_abs()));
        let time = if ms < 0 { now - offset } else { now + offset };
        let path = self.0.join("to_boubou.txt");
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    fn host(&self) -> Vec<Value> {
        let file = fs::read(self.0.join("to_game.json")).unwrap_or_default();
        serde_json::from_slice(&file).unwrap_or_default()
    }
}

impl Drop for Mailbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Windows refuses to move a folder while a file in it is open, as the writer's may be.
fn move_folder(from: &Path, to: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Err(error) = fs::rename(from, to) {
        assert!(Instant::now() < deadline, "{error}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn hello(epoch: &str) -> Value {
    json!({"v": 2, "e": epoch, "s": 1, "t": "hello", "game": "example", "game_version": "1",
        "mod_version": "1", "save": "save-1", "name": "Mara", "instructions": "Speak briefly.",
        "stt": "whisper-base", "llm": "Qwen3.5-4B-Q4_K_M", "tts": "pocket-tts:english_2026-10",
        "tools": [], "voices": {}, "fallback": {"no_answer": ["What?"], "refused": ["No."]}})
}

fn first_turn(epoch: &str) -> Value {
    json!({"v": 2, "e": epoch, "s": 3, "t": "turn", "id": "g1", "gen": 1, "input": "Hi.",
        "state": {}, "offered": []})
}

fn status(epoch: &str, s: u64, ack: u64) -> Value {
    json!({"v": 2, "e": epoch, "s": s, "t": "status", "ack": ack, "gen": 0, "paused": false,
        "state": {}, "offered": [],"talk_key":{"key":157}})
}

/// Runs the loop until the game can read a message that `wanted` accepts.
fn until(
    game: &mut Game,
    host: &mut Scripted,
    mailbox: &Mailbox,
    wanted: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !host.loading && !game.linked() {
            game.activate(|_| false);
        }
        game.tick_with(host, false).unwrap();
        if let Some(found) = mailbox.host().into_iter().find(&wanted) {
            return found;
        }
        assert!(Instant::now() < deadline, "{:?}", mailbox.host());
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn waiting(mailbox: &Mailbox) -> (Game, Scripted) {
    let game = Game::new(vec![mailbox.0.clone()]).unwrap();
    let host = Scripted {
        loading: true,
        ..Scripted::default()
    };
    (game, host)
}

fn group_tick(group: &mut desktop::DesktopGroup, host: &mut Scripted, expire: bool) -> Result<()> {
    group.poll(desktop::Waiting::Loading, |game| {
        if !game.linked() {
            game.wait()?;
            game.activate(|_| false);
        }
        if expire && let Some(epoch) = &mut game.link.epoch {
            epoch.heard = Instant::now() - SILENT - Duration::from_secs(1);
        }
        game.tick_with(host, false)?;
        Ok(())
    })
}

fn selection(group: &mut desktop::DesktopGroup) -> Option<(&Path, bool)> {
    let game = group.active()?;
    Some((game.mailboxes.folders().next()?, game.eligible()))
}

/// Stops the writer at the first ready welcome, before it replaces the file and again before it
/// records the outcome.
struct Stage {
    step: Sender<()>,
    replaced: Receiver<bool>,
}

impl Stage {
    /// Lets the writer try. Returns whether the game can read the welcome now.
    fn replace(&self) -> bool {
        self.step.send(()).unwrap();
        self.replaced.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    fn record(&self) {
        self.step.send(()).unwrap();
    }
}

/// A desktop game whose ready welcome, which offers voice, is staged.
fn staged(mailbox: &Mailbox) -> (Game, Scripted, Stage) {
    let mut greeting = hello("k3h9x0qa");
    greeting["talk_key"] = json!(true);
    greeting["named_key"] = json!(true);
    staged_by(mailbox, greeting, |game, _| {
        game.activate(|_| true);
    })
}

/// The same after `activate` has opened the conversation for this hello.
fn staged_by(
    mailbox: &Mailbox,
    hello: Value,
    activate: impl FnOnce(&mut Game, &mut Scripted),
) -> (Game, Scripted, Stage) {
    let (mut game, mut host) = waiting(mailbox);
    let (step, steps) = channel::<()>();
    let (tried, replaced) = channel();
    let (holding, held) = channel();
    let mut first = true;
    game.writer = Writer::start(move |folder, contents, current| {
        if !first || !contents.contains("\"text\":true") {
            return writer::attempt(folder, contents, current);
        }
        first = false;
        holding.send(()).unwrap();
        let wait = || steps.recv_timeout(Duration::from_secs(5)).unwrap();
        let result = writer::attempt(folder, contents, &|| {
            wait();
            current()
        });
        tried.send(matches!(result, Ok(true))).unwrap();
        wait();
        result
    })
    .unwrap();
    app(mailbox, [hello]);
    until(&mut game, &mut host, mailbox, |m| m["t"] == "welcome");
    app(mailbox, [status("k3h9x0qa", 2, 1)]);
    game.tick_with(&mut host, false).unwrap();
    host.loading = false;
    activate(&mut game, &mut host);
    game.tick_with(&mut host, false).unwrap();
    let epoch = game.link.epoch.as_ref().unwrap();
    assert!(epoch.provisional_welcome.is_some());
    // Earlier writes are over now, so the file stays as it is until the first step.
    held.recv_timeout(Duration::from_secs(5)).unwrap();
    (game, host, Stage { step, replaced })
}

fn app<const N: usize>(mailbox: &Mailbox, mut lines: [Value; N]) {
    for line in &mut lines {
        line["v"] = json!(VERSION);
    }
    mailbox.app(&lines);
}

/// The `s` of the ready welcome the game can read.
fn ready(mailbox: &Mailbox) -> Option<u64> {
    let mail = mailbox.host();
    mail.iter().find(|m| m["text"] == true)?["s"].as_u64()
}

/// The first turn, with its own state.
fn turn(s: u64) -> Value {
    json!({"e": "k3h9x0qa", "s": s, "t": "turn", "id": "g1", "gen": 1, "input": "Hi.",
        "state": {"health": 92}, "offered": []})
}

/// Runs the loop until the game's `s` is acknowledged. The runner must get the turn and its state
/// once, and the game one reply.
fn answered_once(game: &mut Game, host: &mut Scripted, mailbox: &Mailbox, s: u64) {
    let say = until(game, host, mailbox, |m| {
        m["t"] == "say" && m["final"] == true
    });
    assert_eq!(
        (&say["turn"], &say["text"]),
        (&json!("g1"), &json!("Hello."))
    );
    until(game, host, mailbox, |m| m["t"] == "status" && m["ack"] == s);
    for _ in 0..5 {
        game.tick_with(host, false).unwrap();
    }
    let sent = |kind: &'static str| host.sent.iter().filter(move |event| event["type"] == kind);
    let inputs: Vec<_> = sent("conversation.item.create")
        .map(|event| event["item"]["content"][0]["text"].as_str().unwrap())
        .collect();
    let state = format!("{STATE_MARK} {{\"health\":92}}");
    assert_eq!(inputs, [state.as_str(), "Hi."]);
    assert_eq!(sent("response.create").count(), 1);
    assert_eq!(host.played, [1, -2]);
    assert_eq!(ready(mailbox), None);
}

/// As if BouBou had last looked at this mailbox so much earlier.
fn away(game: &mut Game, ms: u64) {
    let time = Duration::from_millis(ms);
    game.beat -= time;
    if let Some(epoch) = &mut game.link.epoch {
        epoch.heard -= time;
        if let Some(status) = &mut epoch.game {
            status.at -= time;
        }
    }
}

/// A desktop game that has answered its ready welcome. Also returns the welcome's `s`. The
/// game's next message is its fourth.
fn connected(mailbox: &Mailbox, voice: bool) -> (Game, Scripted, u64) {
    connected_game(mailbox, voice, "example")
}

fn connected_game(mailbox: &Mailbox, voice: bool, name: &str) -> (Game, Scripted, u64) {
    let mut greeting = hello("k3h9x0qa");
    greeting["game"] = json!(name);
    connected_by(mailbox, voice, greeting)
}

fn connected_by(mailbox: &Mailbox, voice: bool, mut greeting: Value) -> (Game, Scripted, u64) {
    let (mut game, mut host) = waiting(mailbox);
    greeting["talk_key"] = json!(true);
    greeting["named_key"] = json!(true);
    app(mailbox, [greeting]);
    game.tick_with(&mut host, false).unwrap();
    app(mailbox, [status("k3h9x0qa", 2, 1)]);
    game.tick_with(&mut host, false).unwrap();
    host.loading = false;
    game.activate(|_| voice);
    let ready = until(&mut game, &mut host, mailbox, |m| m["text"] == true);
    let s = ready["s"].as_u64().unwrap();
    app(mailbox, [status("k3h9x0qa", 3, s)]);
    let deadline = Instant::now() + Duration::from_secs(5);
    while game.connected_app().is_none() {
        game.tick_with(&mut host, false).unwrap();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    (game, host, s)
}

fn past_key_sample() -> desktop::key::Sample {
    let mut sample = desktop::key::Sample::now().unwrap();
    let past = Duration::from_millis(850);
    sample.before -= past;
    sample.after -= past;
    sample.wall -= past;
    sample
}

fn key_times(sample: desktop::key::Sample) -> (u64, Instant, Instant, u64) {
    let stamp = |ms| (sample.wall + Duration::from_millis(ms)).as_millis() as u64;
    (
        stamp(100),
        sample.before + Duration::from_millis(200),
        sample.before + Duration::from_millis(250),
        stamp(400),
    )
}

/// A negotiated desktop connection with a typed reply waiting to be interrupted.
pub(crate) struct DesktopKeyFixture {
    pub(crate) game: Game,
    host: Scripted,
    mailbox: Mailbox,
    sample: desktop::key::Sample,
    next_s: u64,
}

impl DesktopKeyFixture {
    pub(crate) fn new() -> Self {
        Self::asking(true)
    }

    fn asking(mic_state: bool) -> Self {
        let mailbox = Mailbox::new();
        let mut greeting = hello("k3h9x0qa");
        greeting["game"] = json!("projectzomboid");
        if mic_state {
            greeting["mic_state"] = json!(true);
        }
        let (mut game, mut host, _) = connected_by(&mailbox, true, greeting);
        host.hangs = true;
        app(&mailbox, [turn(4)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host
            .sent
            .iter()
            .any(|event| event["type"] == "response.create")
        {
            game.tick_with(&mut host, false).unwrap();
            assert!(Instant::now() < deadline);
        }

        let sample = past_key_sample();
        assert!(game.link.epoch.as_mut().unwrap().key_matcher.arm(sample));
        game.take_key_reset();
        Self {
            game,
            host,
            mailbox,
            sample,
            next_s: 5,
        }
    }

    pub(crate) fn base(&self) -> Instant {
        self.sample.before
    }

    pub(crate) fn key(&mut self, up_ms: u64, at_ms: u64) {
        let stamp = |offset| (self.sample.wall + Duration::from_millis(offset)).as_millis() as u64;
        app(
            &self.mailbox,
            [json!({"e": "k3h9x0qa", "s": self.next_s, "t": "key",
                "up": stamp(up_ms), "at": stamp(at_ms)})],
        );
        self.next_s += 1;
        self.game.tick_with(&mut self.host, false).unwrap();
    }

    /// Waits until the app reads this in BouBou's status, without another tick.
    pub(crate) fn reads_mic(&self, wanted: Value) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mail = self.mailbox.host();
            if let Some(status) = mail.iter().find(|m| m["t"] == "status")
                && status["mic"] == wanted
            {
                return;
            }
            assert!(Instant::now() < deadline, "{wanted}: {mail:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Ticks once, with the next heartbeat still far away.
    fn tick(&mut self) {
        self.game.beat = Instant::now() + Duration::from_secs(60);
        self.game.tick_with(&mut self.host, false).unwrap();
    }

    /// The app reports a press, and it is accepted.
    fn held(&mut self) -> u64 {
        let (_, earliest, press, _) = key_times(self.sample);
        let s = self.next_s;
        self.key(100, 400);
        let claim = self.game.claim_talk_key(Some(earliest), press, None);
        assert!(claim.is_some());
        self.game.key_accepted();
        s
    }
}

/// Open an embedded text session without requesting microphone access.
fn name_models(hello: &mut Value) -> Selection {
    hello.as_object_mut().unwrap().remove("stt");
    Selection::resolve([
        ("llm", "Qwen3.5-4B-Q4_K_M"),
        ("tts", "pocket-tts:english_2026-10"),
    ])
    .unwrap()
}

fn unrelated() -> Selection {
    Selection::resolve([("stt", "whisper-base")]).unwrap()
}

#[test]
fn samples_beside_an_event_play_once_and_never_for_another_reply() {
    let mailbox = Mailbox::new();
    let (mut game, mut host, _) = connected(&mailbox, false);
    host.native = Some(1);
    // Its reply is over, so its samples must not reach the next one.
    let stale = json!({"type": "response.output_audio.delta", "response_id": "old",
        "item_id": "said"});
    host.events.push_back(stale);
    app(&mailbox, [turn(4)]);
    until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "say" && m["final"] == true
    });
    assert_eq!(host.played, [2]);
}

#[test]
fn an_embedded_host_serves_only_its_requested_text_session() {
    use crate::{GameLink, owner::MailboxWriter};

    #[cfg(unix)]
    if crate::test_support::passed_alone() {
        return;
    }
    let (mailbox, data) = (Mailbox::new(), Mailbox::new());
    let claim = || MailboxWriter::claim_in(&data.0).unwrap();
    let mut link = GameLink::with_owner(&mailbox.0, "example", claim().unwrap()).unwrap();
    assert!(claim().is_none());
    let mut host = Scripted::default();
    let epoch = "k3h9x0qa";
    let mut greeting = hello(epoch);
    greeting["talk_key"] = json!(true);
    greeting["named_key"] = json!(true);
    let models = name_models(&mut greeting);
    app(&mailbox, [greeting]);
    assert_eq!(link.poll(None).unwrap(), None);
    app(&mailbox, [status(epoch, 2, 0)]);
    assert_eq!(link.poll(None).unwrap(), Some(models));
    assert_eq!(
        link.poll(Some((unrelated(), &mut host))).unwrap(),
        Some(models)
    );
    assert!(host.sent.is_empty());

    let mut wait = |wanted: fn(&Value) -> bool| {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            link.poll(Some((models, &mut host))).unwrap();
            if let Some(m) = mailbox.host().into_iter().find(wanted) {
                break m;
            }
            assert!(Instant::now() < until);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let ready = wait(|m| m["t"] == "welcome" && m["text"] == true);
    assert_eq!(ready["voice"], false);
    let ack = ready["s"].as_u64().unwrap();
    app(&mailbox, [status(epoch, 3, ack), turn(4)]);
    let say = wait(|m| m["t"] == "say" && m["final"] == true);
    assert_eq!(say["text"], "Hello.");
    assert_eq!(host.restarts, [true]);
    assert!(host.sent.iter().all(|e| e.get("key").is_none()));
    drop(link);
    assert!(claim().is_some());
}

#[test]
fn an_embedded_host_is_returned_when_the_next_epoch_selects_the_same_models() {
    let (mailbox, data) = (Mailbox::new(), Mailbox::new());
    let owner = crate::owner::MailboxWriter::claim_in(&data.0)
        .unwrap()
        .unwrap();
    let mut link = crate::GameLink::with_owner(&mailbox.0, "example", owner).unwrap();
    let mut host = Scripted::default();
    let mut initial = hello("k3h9x0qa");
    let models = name_models(&mut initial);
    mailbox.app(&[initial]);
    link.poll(None).unwrap();
    mailbox.app(&[status("k3h9x0qa", 2, 0)]);
    assert_eq!(link.poll(None).unwrap(), Some(models));
    assert_eq!(link.poll(Some((models, &mut host))).unwrap(), Some(models));
    let mut next = hello("m4j0y1rb");
    assert_eq!(name_models(&mut next), models);
    mailbox.app(&[next, status("m4j0y1rb", 2, 0)]);
    assert_eq!(link.poll(Some((models, &mut host))).unwrap(), None);
    assert_eq!(host.restarts, [true, false]);
    assert_eq!(link.poll(None).unwrap(), Some(models));
}

#[test]
fn a_rejected_session_returns_the_embedded_host_before_choosing_another_model() {
    let (mailbox, data) = (Mailbox::new(), Mailbox::new());
    let owner = crate::owner::MailboxWriter::claim_in(&data.0)
        .unwrap()
        .unwrap();
    let mut link = crate::GameLink::with_owner(&mailbox.0, "example", owner).unwrap();
    let mut host = Scripted {
        withheld: true,
        ..Scripted::default()
    };
    let epoch = "k3h9x0qa";
    let mut greeting = hello(epoch);
    let models = name_models(&mut greeting);
    app(&mailbox, [greeting]);
    link.poll(None).unwrap();
    app(&mailbox, [status(epoch, 2, 0)]);
    assert_eq!(link.poll(None).unwrap(), Some(models));
    link.poll(Some((models, &mut host))).unwrap();
    let rejected = &host.sent[0]["event_id"];
    assert!(rejected.is_string());
    host.events.clear();
    host.events
        .push_back(json!({"type":"error","error":{"event_id": rejected}}));
    host.withheld = false;
    assert_eq!(link.poll(Some((models, &mut host))).unwrap(), None);
    assert_eq!(host.restarts, [true, false]);
    assert_eq!(link.poll(None).unwrap(), None);
}

#[test]
fn a_game_talks_and_a_new_epoch_gets_a_fresh_conversation() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    let mut game = Game::new(vec![mailbox.0.clone()]).unwrap();
    let welcomed = |epoch: &'static str| {
        move |m: &Value| m["t"] == "welcome" && m["e"] == epoch && m["text"] == true
    };

    mailbox.app(&[hello("k3h9x0qa")]);
    let welcome = until(&mut game, &mut host, &mailbox, welcomed("k3h9x0qa"));
    assert_eq!(welcome["llm"], "Qwen3.5-4B-Q4_K_M");
    assert_eq!(welcome["tts"], "pocket-tts:english_2026-10");
    assert_eq!(welcome["voice"], false);
    assert_eq!(host.restarts, [true]);
    assert!(game.linked());

    mailbox.app(&[
        status("k3h9x0qa", 2, 1),
        json!({"v": 2, "e": "k3h9x0qa", "s": 3, "t": "turn", "id": "g1", "gen": 1, "input": "Hi.",
            "state": {}, "offered": []}),
    ]);
    let say = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "say" && m["final"] == true
    });
    assert_eq!(
        (&say["turn"], &say["text"]),
        (&json!("g1"), &json!("Hello."))
    );
    assert_eq!(host.played, [1, -2]);
    assert_eq!(host.finished, [2], "the end follows the speech");
    // The speaker also learns of an end that the link itself has no use for.
    for status in ["incomplete", "cancelled", "failed"] {
        host.events.push_back(
            json!({"type": "response.done", "response": {"id": "old", "status": status}}),
        );
    }
    game.tick_with(&mut host, false).unwrap();
    assert_eq!(host.finished, [2; 4]);
    assert_eq!(host.shown.concat().matches("Hello.").count(), 1);
    // Without voice there is no key to press.
    assert!(!host.shown.concat().contains("to talk to the game"));

    let silenced = host.silenced;
    mailbox.app(&[hello("m4j0y1rb")]);
    until(&mut game, &mut host, &mailbox, welcomed("m4j0y1rb"));
    assert_eq!(host.restarts, [true, false, true]);
    assert!(host.silenced > silenced);

    // Old messages stay out of the next game.
    let file = fs::read_to_string(mailbox.0.join("to_game.json")).unwrap();
    assert!(!file.contains("Hello."));
}

#[test]
fn an_app_in_a_given_folder_itself_is_welcomed_and_answered() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    // Without a home folder, the test stays out of the real mailboxes.
    let folders = Mailboxes::configured(
        include_str!("mailboxes.json"),
        None,
        vec![mailbox.0.clone()],
    );
    let mut game = Game::new(folders).unwrap();
    mailbox.app(&[hello("k3h9x0qa")]);
    until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "welcome" && m["text"] == true
    });
    app(&mailbox, [status("k3h9x0qa", 2, 1), turn(3)]);
    let say = until(&mut game, &mut host, &mailbox, |m| {
        m["t"] == "say" && m["final"] == true
    });
    assert_eq!(say["text"], "Hello.");
}

#[cfg(windows)]
#[test]
fn a_report_hides_the_short_name_of_the_home_folder() {
    // This account's own names. Windows may keep no short one, which then equals the long one.
    let home = dirs::home_dir().unwrap();
    let short = short(&home).unwrap();
    assert_eq!(short.canonicalize().unwrap(), home.canonicalize().unwrap());
    let user = short.file_name().unwrap().to_string_lossy();
    let text = format!(
        "{} {} {user}, {}",
        home.join("Zomboid").display(),
        short.join("Zomboid").display(),
        user.to_lowercase()
    );
    assert_eq!(
        anonymous(&text),
        "~\\Zomboid ~\\Zomboid <user>, <user>",
        "{text}"
    );

    // Names that do not depend on this account.
    let text = r"C:\Users\JOHNSM~1\Zomboid c:\\users\\johnsm~1\\mods JOHNSM~10";
    assert_eq!(
        without(text, Path::new(r"C:\Users\JOHNSM~1")),
        r"~\Zomboid c:\\users\\<user>\\mods JOHNSM~10"
    );
}

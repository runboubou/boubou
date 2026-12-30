//! Inspect the jobs at the operation boundary, including late results after cancellation.
use super::*;
use test_support::{Controller, Decoded as Finish, Job};

mod admission;
mod conversation;
mod detection;
mod input;
mod playback;
mod preview;
mod request;
mod tools;

const CONTEXT: u32 = 8192;
const STOP_NOTE: &str = "前一个请求已取消。";

macro_rules! one {
    ($events:expr, $pattern:pat => $value:expr) => {{
        let mut found = None;
        for event in ($events).iter() {
            if let $pattern = &event.kind {
                assert!(found.is_none(), "duplicate {}", stringify!($pattern));
                found = Some($value);
            }
        }
        found.expect(concat!("missing ", stringify!($pattern)))
    }};
}
use one;

fn all() -> Selection {
    Selection::resolve([
        ("stt", "whisper-base"),
        ("llm", "Qwen3.5-4B-Q4_K_M"),
        ("tts", "pocket-tts:english_2026-10"),
    ])
    .unwrap()
}

fn user(text: &str) -> Value {
    json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
}

fn record(text: &str) -> Command {
    Command::Record {
        item: Item::try_from(user(text)).unwrap(),
        after: None,
    }
}

fn reply(options: Value) -> Command {
    Command::Reply(Response::try_from(options).unwrap())
}

fn update(settings: Value) -> Command {
    Command::Update(Update::try_from(settings).unwrap())
}

fn stop(stopped: bool) -> Command {
    Command::Cancel {
        target: None,
        stopped: Some(stopped),
    }
}

fn fragment(response_id: &str, text: Option<&str>) -> Command {
    Command::Say {
        response_id: response_id.into(),
        text: text.map(Into::into),
    }
}

fn malformed(response_id: Option<&str>) -> Command {
    Command::Invalid {
        field: "text".into(),
        input: InvalidInput::Say(response_id.map(Into::into)),
    }
}

fn error(events: &[Event]) -> (&'static str, &str) {
    one!(events, Output::Refused { code, field, .. } => (*code, field.as_str()))
}

fn done(events: &[Event], expected: Status) -> String {
    one!(events, Output::Done { status, text, calls, .. } => {
        assert_eq!(*status, expected);
        if *status != Status::Completed {
            assert!(calls.is_empty());
        }
        text.clone()
    })
}

fn started(events: &[Event]) -> (String, u64) {
    one!(events, Output::Started{item_id,at_ms} => (item_id.clone(),*at_ms))
}

fn stopped(events: &[Event]) -> (String, u64) {
    one!(events, Output::Stopped{item_id,at_ms} => (item_id.clone(),*at_ms))
}

fn cleared(events: &[Event]) {
    one!(events, Output::Cleared => ())
}

fn transcription_failed(events: &[Event]) -> &'static str {
    one!(events, Output::TranscriptionFailed{code,..} => *code)
}

fn deleted(events: &[Event]) -> String {
    one!(events, Output::Deleted{item_id,..} => item_id.clone())
}

fn recorded(events: &[Event]) -> String {
    one!(events, Output::Recorded { item, .. } => item.id.clone())
}

fn committed(events: &[Event]) -> String {
    one!(events, Output::Committed { item_id, .. } => item_id.clone())
}

fn transcript(events: &[Event]) -> String {
    one!(events, Output::Transcript { item_id, .. } => item_id.clone())
}

fn updated(events: &[Event]) -> Value {
    one!(events, Output::Updated(settings) => json!(settings))
}

fn created(events: &[Event]) -> String {
    one!(events, Output::Created(info) => info.id.clone())
}

fn contents(prompt: &Prompt) -> Vec<&str> {
    prompt
        .messages
        .iter()
        .map(|i| i["content"].as_str().unwrap())
        .collect()
}

struct Driver {
    session: Session,
    controller: Controller,
}

impl Driver {
    fn with_stop_note() -> Self {
        let d = Self::new(all());
        d.update(json!({"stop_note":STOP_NOTE}));
        d
    }

    fn new(selection: Selection) -> Self {
        let (session, controller) = test_support::controlled(selection.clone());
        let driver = Self {
            session,
            controller,
        };
        let current = one!(driver.take(), Output::Opened(s) => json!(s));
        assert_eq!(current["position"], driver.session.position());
        for (key, value) in selection.fields().as_object().unwrap() {
            assert_eq!(current[key], *value);
        }
        if selection.vad.is_none() && selection.stt.is_some() {
            assert_eq!(current["vad"], crate::models::DETECTOR);
            assert_eq!(current["vad_backend"], "earshot");
        }
        driver
    }

    fn take(&self) -> Vec<Event> {
        std::iter::from_fn(|| self.session.read().unwrap()).collect()
    }

    fn send(&self, command: Command) -> Vec<Event> {
        self.session.send(None, command).unwrap();
        self.take()
    }

    fn submit(&self, id: &str, command: Command) -> Vec<Event> {
        self.session.send(Some(id.into()), command).unwrap();
        self.take()
    }

    fn append(&self, pcm: Vec<i16>) {
        self.session.send(None, Command::Append(pcm)).unwrap();
    }

    fn finish(&self, id: &Job, part: ResultPart) -> Vec<Event> {
        id.send(part);
        self.take()
    }

    fn job(&self) -> (Job, Work) {
        self.controller.next().expect("expected a model job")
    }

    fn idle(&self) {
        assert!(self.controller.next().is_none(), "unexpected model job");
    }

    fn count(&self, n: usize) -> Vec<Event> {
        let (id, Work::Count(_)) = self.job() else {
            panic!("expected count")
        };
        self.finish(&id, ResultPart::Count(Some(n)))
    }

    fn update(&self, settings: Value) -> Value {
        let mut events = self.send(update(settings));
        if events.is_empty() {
            events = self.count(12);
        }
        updated(&events)
    }

    fn insert(&self, text: &str) -> String {
        assert!(self.send(record(text)).is_empty());
        recorded(&self.count(20))
    }

    fn begin(&self, options: Value) -> (Job, Prompt) {
        let events = self.send(reply(options));
        assert!(events.is_empty(), "{events:?}");
        self.generate()
    }

    fn continuation(&self) -> (Job, Prompt) {
        self.begin(json!({"after":self.session.position()}))
    }

    fn generate(&self) -> (Job, Prompt) {
        created(&self.count(80));
        let (job, Work::Generate(prompt)) = self.job() else {
            panic!("expected generation")
        };
        (job, prompt)
    }

    /// Admit a line whose text is still being written.
    fn open(&self, after: Option<&str>) -> String {
        let mut options = json!({"say":{"stream":true}});
        if let Some(after) = after {
            options["after"] = after.into();
        } else {
            options["conversation"] = "none".into();
        }
        let id = created(&self.submit("line", reply(options)));
        self.idle();
        id
    }

    fn voice(&self) -> (Job, String) {
        let (job, Work::Speak(_, _, text)) = self.job() else {
            panic!("expected speech")
        };
        (job, text)
    }

    fn speak(&self, voice: &Job, pcm: Vec<i16>) -> Vec<Event> {
        voice.send(ResultPart::Pcm(pcm));
        self.finish(voice, ResultPart::Spoken)
    }

    fn cancel(&self) -> Vec<Event> {
        self.send(Command::Cancel {
            target: None,
            stopped: None,
        })
    }

    fn read(&self, generate: &Job, line: &str) -> (Job, String) {
        let events = self.finish(generate, ResultPart::Text(line.into()));
        let item = one!(events, Output::Announced { item_id, .. } => item_id.clone());
        self.finish(generate, ResultPart::Finished(Finish::Stop));
        let (voice, text) = self.voice();
        assert_eq!(text, line.trim());
        (voice, item)
    }
}

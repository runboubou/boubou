//! Inspect the jobs at the operation boundary. Keep old senders so a
//! worker can deliver late results even after cancellation.
use super::*;
use crate::generation::Decoded as Finish;
const CONTEXT: u32 = 8192;
use std::sync::{Arc, atomic::AtomicBool, mpsc};

mod conversation;
mod detection;
mod input;
mod tools;

type Job = Arc<AtomicBool>;

struct Driver {
    session: Session,
    work: mpsc::Receiver<jobs::Slot>,
    updates: mpsc::Sender<Update>,
    scores: mpsc::Sender<Update>,
}

fn all() -> Selection {
    Selection::resolve([
        ("stt", "whisper-base"),
        ("llm", "Qwen3.5-4B-Q4_K_M"),
        ("tts", "pocket-tts:english_2026-10"),
    ])
    .unwrap()
}

fn user(text: &str) -> Value {
    json!({"type":"conversation.item.create","item":{
        "type":"message","role":"user","content":[{"type":"input_text","text":text}]
    }})
}

fn find<'a>(events: &'a [Event], kind: &str) -> &'a Value {
    let mut found = events.iter().filter(|e| e.event["type"] == kind);
    let event = found.next().unwrap_or_else(|| panic!("missing {kind}"));
    assert!(found.next().is_none(), "duplicate {kind}");
    &event.event
}

fn done(events: &[Event], status: &str) -> Value {
    let response = &find(events, "response.done")["response"];
    assert_eq!(response["status"], status);
    response["output"].clone()
}

fn contents(prompt: &Prompt) -> Vec<&str> {
    prompt
        .messages
        .iter()
        .map(|i| i["content"].as_str().unwrap())
        .collect()
}

impl Driver {
    fn new(mode: Mode, selection: Selection) -> Self {
        let (scores, detections) = mpsc::channel();
        let (jobs, work, updates) = jobs::controlled(detections);
        let session = Session::new(selection, mode, jobs);
        let driver = Self {
            session,
            work,
            updates,
            scores,
        };
        let created = driver.take();
        let session = &find(&created, "session.created")["session"];
        for (key, value) in selection.fields().as_object().unwrap() {
            assert_eq!(session[key], *value);
        }
        if selection.vad.is_none() {
            if mode == Mode::Public && selection.stt.is_some() {
                assert_eq!(session["vad"], crate::models::DETECTOR);
                assert_eq!(session["vad_backend"], "earshot");
            } else {
                assert!(session.get("vad").is_none());
            }
        }
        driver
    }

    fn take(&self) -> Vec<Event> {
        std::iter::from_fn(|| self.session.read().unwrap()).collect()
    }

    fn send(&self, event: Value) -> Vec<Event> {
        self.session.send(event).unwrap();
        self.take()
    }

    fn finish(&self, id: &Job, part: ResultPart) -> Vec<Event> {
        let sender = if matches!(part, ResultPart::Scores(..)) {
            &self.scores
        } else {
            &self.updates
        };
        sender.send((id.clone(), part)).unwrap();
        self.take()
    }

    fn job(&self) -> (Job, Work) {
        self.work
            .try_recv()
            .expect("expected a model job")
            .lock()
            .unwrap()
            .take()
            .unwrap()
    }

    fn idle(&self) {
        assert!(self.work.try_recv().is_err(), "unexpected model job");
    }

    fn count(&self, n: usize) -> Vec<Event> {
        let (id, Work::Count(_)) = self.job() else {
            panic!("expected count")
        };
        self.finish(&id, ResultPart::Count(Some(n)))
    }

    fn update(&self, session: Value) -> Value {
        let mut events = self.send(json!({"type":"session.update","session":session}));
        if events.is_empty() {
            events = self.count(12);
        }
        find(&events, "session.updated")["session"].clone()
    }

    fn insert(&self, text: &str) -> String {
        assert!(self.send(user(text)).is_empty());
        find(&self.count(20), "conversation.item.created")["item"]["id"]
            .as_str()
            .unwrap()
            .into()
    }

    fn begin(&self, response: Value) -> (Job, Prompt) {
        assert!(
            self.send(json!({"type":"response.create","response":response}))
                .is_empty()
        );
        self.generate()
    }

    fn generate(&self) -> (Job, Prompt) {
        find(&self.count(80), "response.created");
        let (job, Work::Generate(prompt)) = self.job() else {
            panic!("expected generation")
        };
        (job, prompt)
    }

    fn cancel(&self) -> Vec<Event> {
        self.send(json!({"type":"response.cancel"}))
    }

    fn read(&self, generate: &Job, line: &str) -> (Job, Value) {
        let events = self.finish(generate, ResultPart::Text(line.into()));
        let item = find(&events, "response.output_item.added")["item"]["id"].clone();
        self.finish(generate, ResultPart::Finished(Finish::Stop));
        let (voice, Work::Speak(_, _, text)) = self.job() else {
            panic!("expected speech")
        };
        assert_eq!(text, line.trim());
        (voice, item)
    }
}

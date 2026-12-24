use super::super::{
    Conversation, FakeSink, Output, Script,
    queue::{Outcome, Queue},
};
use super::*;
use crate::gaps::HEARD;
use crate::windows::reply::Reply;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, mpsc};

/// Samples per millisecond.
const MS: usize = 24;

/// A conversation on a device that the test opens and takes away. Its clock moves only by hand.
struct Rig<O> {
    talk: Conversation,
    sink: DefaultDevice<FakeSink, O>,
    runner: Script,
    now: Instant,
    /// What each look for a device finds. A look waits until the test has sent it.
    found: mpsc::Sender<Result<FakeSink, PlaybackError>>,
}

/// Without a device yet.
fn rig() -> Rig<impl Fn() -> Result<FakeSink, PlaybackError> + Clone + Send + 'static> {
    let (found, finds) = mpsc::channel();
    let finds = Arc::new(Mutex::new(finds));
    let now = Instant::now();
    Rig {
        talk: Conversation::new(now),
        sink: DefaultDevice::new(move || finds.lock().unwrap().recv().unwrap()),
        runner: Script::default(),
        now,
        found,
    }
}

impl<O: Fn() -> Result<FakeSink, PlaybackError> + Clone + Send + 'static> Rig<O> {
    /// Opens a device and lets it play for longer than the pause between two looks.
    fn on(mut self) -> Self {
        self.found.send(Ok(FakeSink::default())).unwrap();
        self.sink.reopen(self.now).unwrap();
        self.now += LOOK;
        self
    }

    /// Lets the runner send these events, one per pass. Returns the text that showed.
    fn run(&mut self, events: impl IntoIterator<Item = Value>) -> String {
        let mut shown = String::new();
        for event in events {
            self.runner.events.push_back(Ok(event));
            let output = self
                .talk
                .poll(&mut self.runner, &mut self.sink, self.now)
                .unwrap();
            if let Some(Output::Text(text)) = output {
                shown += &text;
            }
        }
        shown
    }

    /// One pass without an event.
    fn pass(&mut self) {
        (self.talk)
            .poll(&mut self.runner, &mut self.sink, self.now)
            .unwrap();
    }

    fn lose(&mut self) {
        self.sink.device().lost = true;
        self.pass();
    }

    /// The look that runs ends like this, and the conversation learns of it.
    fn find(&mut self, device: Result<FakeSink, PlaybackError>) {
        assert!(self.sink.opening.is_some(), "it looks for a device");
        self.found.send(device).unwrap();
        while !(self.sink.opening.as_ref()).is_some_and(JoinHandle::is_finished) {
            thread::yield_now();
        }
        self.pass();
    }

    fn queue(&mut self) -> &mut Queue {
        &mut self.talk.queue
    }

    fn outcome(&mut self) -> Outcome {
        assert!(self.talk.idle(&self.sink).unwrap());
        self.queue().outcome()
    }
}

fn created(id: &str) -> Value {
    json!({"type":"response.created","response":{"id":id}})
}

/// Speech of the reply. Its item has the same name.
fn said(id: &str, ms: usize) -> Value {
    let bytes = [1, 0].repeat(ms * MS);
    json!({"type":"response.output_audio.delta","response_id":id,"item_id":id,
        "delta":STANDARD.encode(bytes)})
}

fn text(id: &str, delta: &str) -> Value {
    json!({"type":"response.output_audio_transcript.delta","response_id":id,"delta":delta})
}

fn done(id: &str) -> Value {
    json!({"type":"response.done","response":{"id":id,"status":"completed"}})
}

fn whole(id: &str, ms: usize) -> [Value; 3] {
    [created(id), said(id, ms), done(id)]
}

fn heard(id: &str, ms: usize) -> Value {
    json!({"type":"conversation.item.truncate","event_id":HEARD,"item_id":id,
        "content_index":0,"audio_end_ms":ms})
}

#[test]
fn a_loss_during_a_reply_drops_the_rest_of_it_and_the_next_one_plays() {
    // The new device comes before the reply has ended, or after.
    for early in [true, false] {
        let mut rig = rig().on();
        // More than the speaker takes at once.
        rig.run([created("a"), said("a", 7_000), text("a", "One")]);
        rig.sink.device().pending -= 700 * MS;
        rig.lose();
        assert!(!rig.sink.available());
        if early {
            rig.find(Ok(FakeSink::default()));
        }
        // The runner still writes the item, so it would ignore a position. The text goes on.
        let shown = rig.run([said("a", 1_000), text("a", ", two.")]);
        assert_eq!((&*shown, rig.runner.sent.len()), (", two.", 0));
        rig.run([done("a")]);
        assert_eq!(rig.runner.sent, [heard("a", 700)], "{early}");
        assert_eq!(rig.outcome(), Outcome::Cut);
        if !early {
            rig.find(Ok(FakeSink::default()));
        }
        assert!(rig.sink.device().played.is_empty());

        rig.run(whole("b", 500));
        assert_eq!(rig.sink.device().played, vec![1; 500 * MS]);
        rig.sink.device().pending = 0;
        assert_eq!(rig.outcome(), Outcome::Played);
        assert_eq!(rig.runner.sent.len(), 1, "it is told once");
    }
}

#[test]
fn a_loss_after_the_end_of_a_reply_tells_at_once_what_was_heard() {
    let mut rig = rig().on();
    rig.run(whole("a", 2_000));
    rig.sink.device().pending -= 700 * MS;
    rig.lose();
    assert_eq!(rig.runner.sent, [heard("a", 700)]);
    assert_eq!(rig.outcome(), Outcome::Cut);
}

#[test]
fn a_loss_while_idle_costs_nothing_even_if_a_reply_comes_before_the_new_device() {
    let mut rig = rig().on();
    rig.run(whole("a", 500));
    rig.sink.device().pending = 0;
    rig.lose();
    assert_eq!(rig.outcome(), Outcome::Played);
    // It waits here for the device that opens.
    rig.run(whole("b", 500));
    assert!(!rig.talk.idle(&rig.sink).unwrap());
    rig.find(Ok(FakeSink::default()));
    assert_eq!(rig.sink.device().played, vec![1; 500 * MS]);
    assert!(rig.runner.sent.is_empty());
}

#[test]
fn without_any_device_text_goes_on_and_a_look_starts_only_from_time_to_time() {
    let mut rig = rig().on();
    rig.lose();
    for _ in 0..3 {
        rig.find(Err(PlaybackError::OutputUnavailable));
        let mut reply = whole("a", 500).to_vec();
        reply.insert(1, text("a", "One."));
        assert_eq!(rig.run(reply), "One.");
        assert_eq!(rig.outcome(), Outcome::TextOnly);
        rig.now += LOOK - Duration::from_millis(1);
        rig.pass();
        assert!(rig.sink.opening.is_none(), "too early");
        rig.now += Duration::from_millis(1);
        rig.pass();
    }
    // Windows does not answer this one. A reply waits for it only briefly.
    rig.run(whole("b", 500));
    assert!(!rig.talk.idle(&rig.sink).unwrap());
    rig.now += LOOK;
    rig.pass();
    assert_eq!(rig.outcome(), Outcome::TextOnly);
    assert!(rig.runner.sent.is_empty());
    // It still counts once it answers.
    rig.find(Ok(FakeSink::default()));
    rig.run(whole("c", 500));
    assert_eq!(rig.sink.device().played, vec![1; 500 * MS]);
}

#[test]
fn it_is_silent_from_a_failed_look_until_one_finds_a_device() {
    let mut rig = rig().on();
    rig.lose();
    assert!(rig.sink.opening() && !rig.sink.silent(), "a new one?");
    for _ in 0..2 {
        rig.find(Err(PlaybackError::OutputUnavailable));
        assert!(rig.sink.silent());
        rig.now += LOOK;
        rig.pass();
        assert!(rig.sink.opening() && rig.sink.silent(), "it looks again");
    }
    rig.find(Ok(FakeSink::default()));
    assert!(!rig.sink.silent());
    // Too early for another look.
    rig.lose();
    assert!(!rig.sink.opening() && rig.sink.silent());
    rig.now += LOOK;
    rig.pass();
    rig.find(Ok(FakeSink::default()));
    rig.now += LOOK;
    rig.lose();
    assert!(!rig.sink.silent());
    // Windows takes too long to answer this look.
    rig.now += LOOK;
    rig.pass();
    assert!(rig.sink.silent());
    rig.sink.close();
    assert!(!rig.sink.silent(), "nobody knows while it is closed");
}

#[test]
fn a_reply_that_began_without_a_device_never_starts_in_the_middle() {
    let mut rig = rig();
    rig.pass();
    rig.find(Err(PlaybackError::OutputUnavailable));
    // The second piece still waits for more speech when the device comes.
    rig.run([created("a"), said("a", 500), said("a", 50)]);
    rig.now += LOOK;
    rig.pass();
    rig.find(Ok(FakeSink::default()));
    rig.run([said("a", 500), done("a")]);
    assert_eq!(rig.outcome(), Outcome::TextOnly);
    rig.run(whole("b", 500));
    assert_eq!(rig.sink.device().played, vec![1; 500 * MS]);
    // Nobody expected to hear the first one, so there is nothing to tell.
    assert!(rig.runner.sent.is_empty());
}

#[test]
fn a_press_after_a_loss_tells_what_was_heard_after_the_cancel() {
    let mut rig = rig().on();
    rig.run([created("a"), said("a", 2_000)]);
    rig.sink.device().pending -= 700 * MS;
    rig.lose();
    rig.run([said("a", 1_000)]);
    rig.talk.press(&mut rig.runner, &mut rig.sink).unwrap();
    assert_eq!(rig.runner.sent, [Reply::cancel_event(), heard("a", 700)]);
    rig.run([done("a")]);
    assert_eq!(rig.runner.sent.len(), 2);
}

#[test]
fn a_device_that_is_lost_again_at_once_is_not_replaced_in_a_tight_loop() {
    let mut rig = rig().on();
    rig.lose();
    rig.find(Ok(FakeSink::default()));
    rig.lose();
    assert!(rig.sink.opening.is_none());
    rig.now += LOOK;
    rig.pass();
    rig.find(Ok(FakeSink::default()));
    assert!(rig.sink.available());
}

#[test]
fn a_device_that_is_lost_between_two_looks_at_it_loses_no_speech_unnoticed() {
    /// Fails with the first write.
    struct Failing(FakeSink);

    impl Sink for Failing {
        fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
            self.0.lost = true;
            self.0.enqueue(pcm)
        }
        fn finish(&mut self) -> Result<(), PlaybackError> {
            self.0.finish()
        }
        fn take_stats(&mut self) -> Option<Stats> {
            self.0.take_stats()
        }
        fn clear(&mut self) -> Result<(), PlaybackError> {
            self.0.clear()
        }
        fn take_dropped(&mut self) -> Option<usize> {
            self.0.take_dropped()
        }
        fn pending_samples(&self) -> Result<usize, PlaybackError> {
            self.0.pending_samples()
        }
        fn check(&self) -> Result<(), PlaybackError> {
            self.0.check()
        }
    }

    let mut sink = Failing(FakeSink::default());
    let mut queue = Queue::default();
    queue.push(vec![1; 500 * MS], Some("a"));
    queue.finish();
    for _ in 0..2 {
        queue.refill(&mut sink, Instant::now()).unwrap();
    }
    assert_eq!(queue.take_due(), [heard("a", 0)]);
    assert_eq!(queue.outcome(), Outcome::Cut);
}

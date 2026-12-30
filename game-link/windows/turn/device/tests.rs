use super::super::{FakeSink, queue::Queue};
use super::*;
use crate::link::{
    DeliveryStatus::{self, *},
    Playback,
};
use std::sync::{Arc, Mutex, mpsc};

/// Samples per millisecond.
const MS: usize = 24;

/// A conversation on a device that the test opens and takes away. Its clock moves only by hand.
struct Rig<O> {
    queue: Queue,
    sink: DefaultDevice<FakeSink, O>,
    sent: Vec<Playback>,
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
        queue: Queue::default(),
        sink: DefaultDevice::new(move || finds.lock().unwrap().recv().unwrap()),
        sent: vec![],
        now,
        found,
    }
}

impl<O: Fn() -> Result<FakeSink, PlaybackError> + Clone + Send + 'static> Rig<O> {
    /// Opens a device and lets it play for longer than the pause between two looks.
    fn on(mut self) -> Self {
        self.pass();
        self.find(Ok(FakeSink::default()));
        self.now += LOOK;
        self
    }

    fn say(&mut self, item: &str, milliseconds: usize) {
        self.queue.push(item, vec![1; milliseconds * MS]);
        self.pass();
    }

    fn done(&mut self) {
        self.queue.finish();
        self.pass();
    }

    fn whole(&mut self, item: &str, milliseconds: usize) {
        self.say(item, milliseconds);
        self.done();
    }

    fn pass(&mut self) {
        self.queue.refill(&mut self.sink, self.now).unwrap();
        self.sent.extend(self.queue.take_due());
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

    fn idle(&self) {
        assert!(self.queue.idle(&self.sink).unwrap());
    }
}

fn heard(id: &str, ms: usize, status: DeliveryStatus) -> Playback {
    Playback {
        item: id.into(),
        samples: (ms * MS) as u64,
        rate: 24_000,
        status,
    }
}

#[test]
fn a_loss_during_a_reply_drops_the_rest_of_it_and_the_next_one_plays() {
    // The new device comes before the reply has ended, or after.
    for early in [true, false] {
        let mut rig = rig().on();
        // More than the speaker takes at once.
        rig.say("a", 7_000);
        assert!(rig.queue.full());
        rig.sink.device().pending -= 700 * MS;
        let tail = rig.now + Duration::from_millis(100);
        rig.sink.device().capture_after = Some(tail);
        let overlapping = Instant::now();
        rig.lose();
        let later = Instant::now() + Duration::from_millis(1);
        assert!(rig.queue.blocks_capture(overlapping));
        assert!(!rig.queue.blocks_capture(later));
        assert!(!rig.sink.available());
        assert_eq!(rig.sink.capture_after(), Some(tail));
        assert!(!rig.queue.full(), "keep reading while the device reopens");
        if early {
            rig.find(Ok(FakeSink::default()));
        }
        rig.say("a", 1_000);
        assert!(rig.sent.is_empty());
        rig.done();
        assert_eq!(rig.sent, [heard("a", 700, Failed)], "{early}");
        rig.idle();
        if !early {
            rig.find(Ok(FakeSink::default()));
        }
        assert!(rig.sink.device().played.is_empty());
        assert_eq!(rig.sink.capture_after(), Some(tail));

        rig.whole("b", 500);
        assert_eq!(rig.sink.device().played, vec![1; 500 * MS]);
        rig.sink.device().pending = 0;
        rig.pass();
        rig.idle();
        assert_eq!(
            rig.sent,
            [heard("a", 700, Failed), heard("b", 500, Completed)]
        );
    }
}

#[test]
fn a_loss_after_the_end_of_a_reply_tells_at_once_what_was_heard() {
    let mut rig = rig().on();
    rig.whole("a", 2_000);
    rig.sink.device().pending -= 700 * MS;
    rig.lose();
    assert_eq!(rig.sent, [heard("a", 700, Failed)]);
    rig.idle();
}

#[test]
fn a_loss_while_idle_costs_nothing_even_if_a_reply_comes_before_the_new_device() {
    let mut rig = rig().on();
    rig.whole("a", 500);
    rig.sink.device().pending = 0;
    rig.lose();
    rig.idle();
    // It waits here for the device that opens.
    rig.whole("b", 500);
    assert!(!rig.queue.idle(&rig.sink).unwrap());
    rig.find(Ok(FakeSink::default()));
    assert_eq!(rig.sink.device().played, vec![1; 500 * MS]);
    assert_eq!(rig.sent, [heard("a", 500, Completed)]);
}

#[test]
fn without_any_device_text_goes_on_and_a_look_starts_only_from_time_to_time() {
    let mut rig = rig().on();
    rig.lose();
    for _ in 0..3 {
        rig.find(Err(PlaybackError::OutputUnavailable));
        rig.whole("a", 500);
        rig.idle();
        assert_eq!(rig.sent.pop(), Some(heard("a", 0, TextOnly)));
        rig.now += LOOK - Duration::from_millis(1);
        rig.pass();
        assert!(rig.sink.opening.is_none(), "too early");
        rig.now += Duration::from_millis(1);
        rig.pass();
    }
    // Windows does not answer this one. A reply waits for it only briefly.
    rig.whole("b", 500);
    assert!(!rig.queue.idle(&rig.sink).unwrap());
    rig.now += LOOK;
    rig.pass();
    rig.idle();
    assert_eq!(rig.sent, [heard("b", 0, TextOnly)]);
    // It still counts once it answers.
    rig.find(Ok(FakeSink::default()));
    rig.whole("c", 500);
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
}

#[test]
fn a_reply_that_began_without_a_device_never_starts_in_the_middle() {
    let mut rig = rig();
    rig.pass();
    rig.find(Err(PlaybackError::OutputUnavailable));
    // The second piece still waits for more speech when the device comes.
    rig.say("a", 500);
    rig.say("a", 50);
    rig.now += LOOK;
    rig.pass();
    rig.find(Ok(FakeSink::default()));
    rig.whole("a", 500);
    rig.idle();
    rig.whole("b", 500);
    assert_eq!(rig.sink.device().played, vec![1; 500 * MS]);
    assert_eq!(rig.sent, [heard("a", 0, TextOnly)]);
}

#[test]
fn a_stop_while_opening_reports_only_speech_waiting_to_play() {
    for retry in [false, true] {
        let mut rig = rig();
        rig.pass();
        if retry {
            rig.find(Err(PlaybackError::OutputUnavailable));
            rig.say("text", 500);
            // Its last piece is still in the reserve when the next look starts.
            rig.say("text", 50);
            rig.now += LOOK;
            rig.done();
            assert_eq!(rig.sent.pop(), Some(heard("text", 0, TextOnly)));
        }
        rig.whole("a", 500);
        rig.say("b", 50);
        assert!(rig.sink.opening());
        let stopped = rig.queue.clear(&mut rig.sink).unwrap();
        rig.find(Ok(FakeSink::default()));
        assert_eq!(
            stopped,
            [heard("a", 0, Interrupted), heard("b", 0, Interrupted)]
        );
        assert!(rig.sink.device().played.is_empty());
        assert!(rig.sent.is_empty());
        assert!(rig.queue.clear(&mut rig.sink).unwrap().is_empty());
    }
}

#[test]
fn a_press_after_a_loss_reports_the_played_prefix_once() {
    let mut rig = rig().on();
    rig.say("a", 2_000);
    rig.sink.device().pending -= 700 * MS;
    rig.lose();
    rig.say("a", 1_000);
    assert_eq!(
        rig.queue.clear(&mut rig.sink).unwrap(),
        [heard("a", 700, Failed)]
    );
    rig.done();
    assert!(rig.sent.is_empty());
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
    queue.push("a", vec![1; 500 * MS]);
    queue.finish();
    for _ in 0..2 {
        queue.refill(&mut sink, Instant::now()).unwrap();
    }
    assert_eq!(queue.take_due(), [heard("a", 0, Failed)]);
}

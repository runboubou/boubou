use super::*;
use crate::{
    gaps::{Meter, Stats},
    voice::FRAME,
};
use std::collections::VecDeque;

#[derive(Default)]
pub(crate) struct DeviceQueue(VecDeque<i16>, Meter);

impl Device for DeviceQueue {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<()> {
        assert!(pcm.len() <= PLAYBACK_CHUNK);
        assert!(self.0.len() + pcm.len() <= PLAYBACK_AHEAD);
        self.0.extend(pcm);
        self.1.push(pcm);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.1.finish();
        Ok(())
    }

    fn take_stats(&mut self) -> Option<Stats> {
        self.1.take()
    }

    fn clear(&mut self) -> Result<usize> {
        self.1.clear();
        Ok(self.0.drain(..).count())
    }

    fn pending_samples(&self) -> usize {
        self.0.len()
    }

    fn check_error(&self) -> Result<()> {
        Ok(())
    }
}

#[test]
fn long_reply_drains_in_order_even_after_two_minutes_without_model_output() {
    let mut speaker = Speaker::new();
    let mut device = DeviceQueue::default();
    let mut panel = Panel::new(false);
    let total = 24_000 * 131;
    for range in [0..17, 17..24_000 * 70, 24_000 * 70..total] {
        speaker.push(range.map(|i| i as i16).collect(), None);
    }
    let start = Instant::now();
    let mut played = 0;
    while speaker.playing(&device) {
        let now = start + Duration::from_secs_f64(played as f64 / 24_000.0);
        speaker.refill(&mut device, &mut panel, now).unwrap();
        let count = device.0.len().min(24_123);
        assert!(count > 0);
        assert!(
            device
                .0
                .drain(..count)
                .eq((played..played + count).map(|i| i as i16))
        );
        played += count;
    }
    assert_eq!(played, total);
}

#[test]
fn interruption_drops_both_the_scheduled_audio_and_the_unscheduled_tail() {
    let mut speaker = Speaker::new();
    let mut device = DeviceQueue::default();
    let mut panel = Panel::new(false);
    speaker.push(vec![1; 24_000 * 31], None);
    speaker.push(vec![2; 300], None);
    speaker
        .refill(&mut device, &mut panel, Instant::now())
        .unwrap();
    assert_eq!(device.pending_samples(), PLAYBACK_AHEAD);
    speaker.clear(&mut device, &mut panel).unwrap();
    speaker.push(vec![3, -4], None);
    speaker.finish();
    speaker
        .refill(&mut device, &mut panel, Instant::now())
        .unwrap();
    assert_eq!(device.0, [3, -4]);
}

#[test]
fn a_stop_tells_how_much_of_each_item_was_heard() {
    const MS: usize = 24;
    // The speech of each item, how much of it all plays before the stop, and what was heard of the
    // items that did not play whole.
    type Case<'a> = (&'a [(&'a str, usize)], usize, &'a [(&'a str, usize)]);
    let cases: &[Case] = &[
        (&[("a", 2_000)], 1_000, &[("a", 1_000)]),
        (&[("a", 700), ("a", 1_300)], 1_999, &[("a", 1_999)]),
        // Two items of one reply, or of two.
        (&[("a", 1_000), ("b", 1_000)], 400, &[("a", 400), ("b", 0)]),
        (&[("a", 1_000), ("b", 1_000)], 1_000, &[("b", 0)]),
        (&[("a", 1_000), ("b", 1_000)], 1_500, &[("b", 500)]),
        // The device never got the last two seconds, or all but 100 ms of a chunk.
        (&[("a", 7_000)], 0, &[("a", 0)]),
        (
            &[("a", 4_900), ("b", 1_000)],
            4_000,
            &[("a", 4_000), ("b", 0)],
        ),
        // Too short to start before more of it comes.
        (&[("a", 100)], 0, &[("a", 0)]),
        (&[("a", 2_000)], 2_000, &[]),
        (&[], 0, &[]),
    ];
    for (speech, plays, expected) in cases {
        let mut speaker = Speaker::new();
        let mut device = DeviceQueue::default();
        let mut panel = Panel::new(false);
        let now = Instant::now();
        // An older reply that played whole.
        speaker.push(vec![1; 200 * MS], Some("old"));
        speaker.finish();
        speaker.refill(&mut device, &mut panel, now).unwrap();
        play(&mut device, 0);
        for &(item, ms) in *speech {
            speaker.push(vec![1; ms * MS], Some(item));
        }
        speaker.refill(&mut device, &mut panel, now).unwrap();
        device.0.drain(..plays * MS);
        let heard: Vec<_> = (speaker.clear(&mut device, &mut panel).unwrap().iter())
            .map(|event| {
                assert_eq!(event["type"], "conversation.item.truncate");
                assert_eq!(event["content_index"], 0);
                let item = event["item_id"].as_str().unwrap().to_owned();
                (item, event["audio_end_ms"].as_u64().unwrap() as usize)
            })
            .collect();
        let expected: Vec<_> = (expected.iter())
            .map(|&(item, ms)| (item.to_owned(), ms))
            .collect();
        assert_eq!(heard, expected, "{speech:?}");
        // Another stop has nothing to add.
        assert!(speaker.clear(&mut device, &mut panel).unwrap().is_empty());
    }
}

/// Plays what the device holds, then leaves it dry.
pub(crate) fn play(device: &mut DeviceQueue, dry_ms: usize) {
    let count = device.0.drain(..).count();
    device.1.played(count, dry_ms * 24);
}

#[test]
fn an_end_marker_reaches_the_device_after_its_reply_and_is_no_unplayed_audio() {
    let mut speaker = Speaker::new();
    let mut device = DeviceQueue::default();
    let mut panel = Panel::new(false);
    let now = Instant::now();
    speaker.finish();
    assert!(!speaker.playing(&device));
    let lines = trace::traced(|| {
        // The second reply is here before the device has room for all of the first.
        for _ in 0..2 {
            speaker.push(vec![1; PLAYBACK_AHEAD + PLAYBACK_CHUNK], None);
            speaker.finish();
        }
        for _ in 0..4 {
            speaker.refill(&mut device, &mut panel, now).unwrap();
            play(&mut device, 0);
        }
        // Nothing plays between two replies.
        play(&mut device, 1_000);
        speaker.push(vec![1; 2_880], None);
        speaker.refill(&mut device, &mut panel, now).unwrap();
        play(&mut device, 0);
        assert!(!speaker.playing(&device));
        speaker.clear(&mut device, &mut panel).unwrap();
    });
    assert_eq!(
        lines,
        [
            "playback.first ",
            "playback.reply gaps=0 gap_ms=0 longest_ms=0 low_ms=0",
            "playback.first ",
            "playback.reply gaps=0 gap_ms=0 longest_ms=0 low_ms=0",
            "playback.first ",
            "playback.reply gaps=0 gap_ms=0 longest_ms=0 low_ms=120",
        ]
    );
}

/// Speech arrives and plays in steps of 10 ms, with the speaker refilled in each.
struct Clock {
    now: Instant,
    speaker: Speaker,
    device: DeviceQueue,
    panel: Panel,
}

impl Clock {
    fn new() -> Self {
        Self {
            now: Instant::now(),
            speaker: Speaker::new(),
            device: DeviceQueue::default(),
            panel: Panel::new(false),
        }
    }

    /// `arriving` milliseconds of speech in each step. Returns what the device got to play.
    fn pass(&mut self, ms: usize, arriving: usize) -> usize {
        let mut heard = 0;
        for _ in 0..ms / 10 {
            if arriving > 0 {
                self.speaker.push(vec![1; arriving * 24], None);
            }
            (self.speaker)
                .refill(&mut self.device, &mut self.panel, self.now)
                .unwrap();
            let count = self.device.0.len().min(240);
            self.device.0.drain(..count);
            self.device.1.played(count, 240 - count);
            heard += count;
            self.now += Duration::from_millis(10);
        }
        heard / 24
    }
}

#[test]
fn a_reserve_is_held_before_a_reply_and_after_a_gap_and_only_the_gap_counts() {
    let mut clock = Clock::new();
    let lines = trace::traced(|| {
        // At half of real time, the reserve is there after 240 ms.
        assert_eq!(clock.pass(230, 5), 0);
        assert!(clock.speaker.playing(&clock.device));
        gaps::report(|| clock.device.take_stats());
        // The next 10 ms bring it, and the reply starts.
        assert_eq!(clock.pass(50, 5), 50);
        // Nothing arrives until 40 ms after the device ran dry.
        assert_eq!(clock.pass(130, 0), 90);
        // The gap lasts until there is a reserve again.
        assert_eq!(clock.pass(110, 10), 0);
        assert_eq!(clock.pass(10, 10), 10);
        clock.speaker.finish();
        assert_eq!(clock.pass(500, 0), 110);
        assert!(!clock.speaker.playing(&clock.device));
    });
    assert_eq!(
        lines,
        [
            "playback.first ",
            "playback.reply gaps=1 gap_ms=150 longest_ms=150 low_ms=0"
        ]
    );
}

#[test]
fn a_short_reply_plays_once_it_ends_and_without_an_end_after_half_a_second() {
    let mut clock = Clock::new();
    clock.pass(10, 50);
    assert_eq!(clock.pass(10, 0), 0);
    clock.speaker.finish();
    assert_eq!(clock.pass(100, 0), 50);
    assert!(!clock.speaker.playing(&clock.device));

    // Each piece of speech starts the wait again.
    assert_eq!(clock.pass(10, 50), 0);
    assert_eq!(clock.pass(480, 0), 0);
    assert_eq!(clock.pass(10, 20), 0);
    assert_eq!(clock.pass(490, 0), 0);
    assert_eq!(clock.pass(100, 0), 70);
    assert!(!clock.speaker.playing(&clock.device));
}

#[test]
fn a_stop_drops_held_speech_and_the_next_reply_waits_for_itself() {
    let mut clock = Clock::new();
    assert_eq!(clock.pass(10, 50), 0);
    assert_eq!(clock.pass(480, 0), 0);
    let lines = trace::traced(|| {
        let Clock {
            speaker,
            device,
            panel,
            ..
        } = &mut clock;
        speaker.clear(device, panel).unwrap();
    });
    assert!(lines.is_empty(), "nothing of it was heard");
    assert!(!clock.speaker.playing(&clock.device));
    assert_eq!(clock.pass(10, 50), 0);
    assert_eq!(clock.pass(490, 0), 0);
    assert_eq!(clock.pass(100, 0), 50);
}

#[test]
fn a_reply_that_waits_behind_another_follows_it_without_a_pause() {
    // The second has no end yet. It is long enough, or there is enough left of the first.
    for (first, second) in [(10, 120), (200, 10)] {
        let mut clock = Clock::new();
        clock.speaker.push(vec![1; first * 24], None);
        clock.speaker.finish();
        clock.speaker.push(vec![2; second * 24], None);
        assert_eq!(clock.pass(first + second, 0), first + second);
    }
    // Otherwise it gets a reserve of its own, after the end of the first.
    let mut clock = Clock::new();
    clock.speaker.push(vec![1; 50 * 24], None);
    clock.speaker.finish();
    assert_eq!(clock.pass(100, 5), 50);
    assert_eq!(clock.pass(130, 5), 0);
    assert_eq!(clock.pass(100, 5), 100);
}

fn frame(captured_at: Instant, sample: i16) -> CapturedAudio {
    CapturedAudio {
        samples: vec![sample; FRAME],
        captured_at,
        near_end_speech: true,
        playback: None,
    }
}

fn recording(since: Instant, submit_at: Option<Instant>) -> Input {
    Input::Manual(Some(Recording {
        since,
        submit_at,
        samples: 0,
    }))
}

#[test]
fn manual_limit_includes_the_last_frame_and_does_not_open_another_turn() {
    let now = Instant::now();
    let mut input = recording(now, None);
    let mut panel = Panel::new(true);
    for i in 0..MAX_TURN_SAMPLES / FRAME - 1 {
        let at = now + Duration::from_millis(20 * i as u64);
        assert!(matches!(
            input.frame(frame(at, 1), &mut panel).unwrap(),
            Some(Segment::Continue(_))
        ));
    }
    let at = now + Duration::from_millis(29_980);
    assert!(
        matches!(input.frame(frame(at, 2), &mut panel).unwrap(), Some(Segment::End(pcm)) if pcm == [2; FRAME])
    );
    assert!(!input.active());
    assert!(
        input
            .frame(frame(at + Duration::from_millis(20), 3), &mut panel)
            .unwrap()
            .is_none()
    );
}

#[test]
fn enter_submits_only_audio_captured_during_the_recording() {
    let start = Instant::now();
    let end = start + Duration::from_millis(40);
    let mut input = recording(start, Some(end));
    let mut panel = Panel::new(true);
    assert!(
        input
            .frame(frame(start - Duration::from_millis(20), 1), &mut panel)
            .unwrap()
            .is_none()
    );
    assert!(
        matches!(input.frame(frame(end, 2), &mut panel).unwrap(), Some(Segment::Continue(pcm)) if pcm == [2; FRAME])
    );
    assert!(
        matches!(input.frame(frame(end + Duration::from_millis(20), 3), &mut panel).unwrap(), Some(Segment::End(pcm)) if pcm.is_empty())
    );
}

#[test]
fn a_release_before_any_audio_ends_the_recording_without_audio() {
    let start = Instant::now();
    let end = start + Duration::from_millis(5);
    let mut input = recording(start, Some(end));
    let mut panel = Panel::new(true);
    assert!(
        matches!(input.frame(frame(end + Duration::from_millis(15), 1), &mut panel).unwrap(), Some(Segment::End(pcm)) if pcm.is_empty())
    );
    assert!(!input.active());
    assert!(
        input
            .frame(frame(end + Duration::from_millis(35), 2), &mut panel)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_route_change_ends_captured_speech_but_never_submits_an_empty_turn() {
    let now = Instant::now();
    let mut panel = Panel::new(false);
    for mut input in [Input::new(false), recording(now, None)] {
        assert!(!input.device_changed());
        for _ in 0..5 {
            input.frame(frame(now, 1), &mut panel).unwrap();
        }
        assert!(input.device_changed());
        assert!(!input.active());
        assert!(!input.device_changed());
    }
    let mut input = Input::new(false);
    for _ in 0..4 {
        input.frame(frame(now, 7), &mut panel).unwrap();
    }
    assert!(!input.device_changed());
    for _ in 0..4 {
        assert!(input.frame(frame(now, 3), &mut panel).unwrap().is_none());
    }
    assert!(
        matches!(input.frame(frame(now, 3), &mut panel).unwrap(), Some(Segment::Start(pcm)) if pcm == [3; 5 * FRAME])
    );
}

/// A conversation whose log the test keeps after the loop borrows it.
#[derive(Default)]
struct Log {
    appended: Vec<i16>,
    interrupted: usize,
    finished: usize,
    paused: usize,
    outputs: VecDeque<Output>,
}

struct Chat(std::rc::Rc<std::cell::RefCell<Log>>);

impl Conversation for Chat {
    fn busy(&self) -> bool {
        false
    }
    fn ready_for_audio(&mut self) -> Result<bool> {
        Ok(true)
    }
    fn append_audio(&mut self, samples: &[i16]) -> Result<()> {
        self.0.borrow_mut().appended.extend(samples);
        Ok(())
    }
    fn finish_audio(&mut self) -> Result<()> {
        let mut log = self.0.borrow_mut();
        log.finished += 1;
        log.outputs.push_back(Output::Audio(vec![1; 10]));
        log.outputs.push_back(Output::Done);
        Ok(())
    }
    fn interrupt(&mut self) -> Result<bool> {
        self.0.borrow_mut().interrupted += 1;
        Ok(false)
    }
    fn poll(&mut self) -> Result<Option<Output>> {
        Ok(self.0.borrow_mut().outputs.pop_front())
    }
    fn end_input_without_response(&mut self) -> Result<()> {
        self.0.borrow_mut().paused += 1;
        Ok(())
    }
    fn end_visit(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Keeps everything the loop played, even after it clears the device.
#[derive(Default)]
struct Speakers {
    queued: VecDeque<i16>,
    played: Vec<i16>,
    meter: Meter,
}

impl Device for Speakers {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<()> {
        self.queued.extend(pcm);
        self.played.extend(pcm);
        self.meter.push(pcm);
        Ok(())
    }
    fn finish(&mut self) -> Result<()> {
        self.meter.finish();
        Ok(())
    }
    fn take_stats(&mut self) -> Option<Stats> {
        self.meter.take()
    }
    fn clear(&mut self) -> Result<usize> {
        self.meter.clear();
        Ok(self.queued.drain(..).count())
    }
    fn pending_samples(&self) -> usize {
        self.queued.len()
    }
    fn check_error(&self) -> Result<()> {
        Ok(())
    }
}

/// Scripted controls with no terminal: each pass of the loop runs the next step.
struct Script<F: FnMut(usize) -> Option<Intent>> {
    pass: usize,
    step: F,
}

impl<F: FnMut(usize) -> Option<Intent>> Controls for Script<F> {
    fn next(&mut self, _panel: &mut Panel) -> Result<Option<Intent>> {
        self.pass += 1;
        Ok((self.step)(self.pass - 1))
    }
}

fn script(
    step: impl FnMut(usize) -> Option<Intent>,
) -> Script<impl FnMut(usize) -> Option<Intent>> {
    Script { pass: 0, step }
}

fn send(frames: &std::sync::mpsc::Sender<CaptureFrame>, captured_at: Instant, sample: i16) {
    frames
        .send(CaptureFrame::Samples(frame(captured_at, sample)))
        .unwrap();
}

/// Ends a release: the first frame captured strictly after it closes the recording.
fn after_release(frames: &std::sync::mpsc::Sender<CaptureFrame>, sample: i16) {
    std::thread::sleep(Duration::from_millis(1));
    send(frames, Instant::now(), sample);
}

#[test]
fn the_terminal_maps_only_ctrl_c_esc_and_enter() {
    use crossterm::event::KeyEvent;
    let key = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));
    let ctrl = KeyModifiers::CONTROL;
    let none = KeyModifiers::NONE;
    assert_eq!(intent(key(KeyCode::Char('c'), ctrl)), Some(Intent::Stop));
    assert_eq!(intent(key(KeyCode::Esc, none)), Some(Intent::Pause));
    assert_eq!(intent(key(KeyCode::Enter, none)), Some(Intent::Talk));
    assert_eq!(intent(key(KeyCode::Char('c'), none)), None);
    assert_eq!(intent(key(KeyCode::Char('x'), ctrl)), None);
    assert_eq!(intent(key(KeyCode::Char(' '), none)), None);
    assert_eq!(intent(Event::Resize(80, 24)), None);
}

#[test]
fn queued_echo_keeps_playing_and_a_short_interruption_gets_through() {
    use crate::audio::reference::Reference;

    let log = std::rc::Rc::new(std::cell::RefCell::new(Log::default()));
    let mut device = Speakers::default();
    device.enqueue(&[7; 480]).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut reference = Reference::new();
    // A 400 Hz reply and an independent 1 kHz voice. The residual echo is
    // slightly stronger in the first frame of the interruption.
    let tone = |i: usize, period: usize| if i % period < period / 2 { 2000 } else { -2000 };
    let speaker: Vec<i16> = (0..240).map(|i| tone(i, 60)).collect();
    let interruption: Vec<_> = (0..5 * FRAME)
        .map(|i| {
            let gain = if i < FRAME { 4 } else { 3 };
            tone(i, 16) - gain * tone(i, 40) / 10
        })
        .collect();
    let mut controls = script(|pass| {
        match pass {
            0 | 1 => {
                assert_eq!(log.borrow().interrupted, 0);
                assert!(log.borrow().appended.is_empty());
                let at = Instant::now();
                // The short interruption starts off the original five-frame boundary.
                let count = if pass == 0 { 11 } else { 5 };
                for block in 0..count {
                    reference.render(&speaker);
                    reference.render(&speaker);
                    let mut f = frame(at, 0);
                    if pass == 0 {
                        f.samples = (0..FRAME).map(|i| -tone(i, 40)).collect();
                    } else {
                        f.samples
                            .copy_from_slice(&interruption[block * FRAME..][..FRAME]);
                    }
                    f.playback = Some(Box::new(reference.clone()));
                    tx.send(CaptureFrame::Samples(f)).unwrap();
                }
            }
            _ => return Some(Intent::Stop),
        }
        None
    });
    drive(
        Model::liquid(&mut Chat(log.clone())),
        &mut device,
        &rx,
        &AtomicBool::new(false),
        false,
        None,
        &mut controls,
    )
    .unwrap();
    let log = log.borrow();
    assert_eq!(log.interrupted, 1);
    assert_eq!(log.appended, interruption, "exclude the rejected lead-in");
}

#[test]
fn a_game_is_taken_over_only_once_the_audio_devices_are_open() {
    let log = std::rc::Rc::new(std::cell::RefCell::new(Log::default()));
    // The devices do not open, because the start was cancelled.
    let end = microphone(
        Path::new(""),
        Model::liquid(&mut Chat(log)),
        &AtomicBool::new(true),
        false,
        &Route::default(),
        "English",
        || panic!("The game was taken over too early"),
    )
    .unwrap_err();
    assert!(end.is::<crate::Cancelled>(), "{end:#}");
}

#[test]
fn scripted_push_to_talk_sends_only_the_held_audio_and_plays_the_reply_without_a_terminal() {
    let log = std::rc::Rc::new(std::cell::RefCell::new(Log::default()));
    let mut chat = Chat(log.clone());
    let mut device = Speakers::default();
    let (frames, captured) = std::sync::mpsc::channel();
    let stopped = AtomicBool::new(false);
    let before_press = Instant::now();
    let mut controls = script(|pass| match pass {
        // Nothing is held yet.
        0 => {
            send(&frames, Instant::now(), 1);
            None
        }
        // Captured before the press but read after it.
        1 => {
            send(&frames, before_press, 1);
            Some(Intent::Talk)
        }
        2 => {
            send(&frames, Instant::now(), 2);
            None
        }
        3 => {
            send(&frames, Instant::now(), 3);
            None
        }
        4 => Some(Intent::Talk),
        5 => {
            after_release(&frames, 4);
            None
        }
        6..10 => None,
        _ => Some(Intent::Stop),
    });
    drive(
        Model::liquid(&mut chat),
        &mut device,
        &captured,
        &stopped,
        true,
        None,
        &mut controls,
    )
    .unwrap();

    assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());
    assert!(stopped.load(Ordering::SeqCst));
    let log = log.borrow();
    let held: Vec<i16> = [vec![2; FRAME], vec![3; FRAME]].concat();
    assert_eq!(log.appended, held);
    assert_eq!(log.finished, 1);
    assert_eq!(device.played, [1; 10]);
    assert!(device.queued.is_empty(), "stopping clears playback");
}

#[test]
fn a_pending_v2_link_does_not_record_a_push_to_talk_turn() {
    use std::fs;

    let folder = std::env::temp_dir().join(format!("boubou-link-hold-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let examples: serde_json::Value =
        serde_json::from_str(include_str!("../link/vectors/v2.json")).unwrap();
    fs::write(
        folder.join("to_boubou.txt"),
        format!("{}\n", examples["hello"]),
    )
    .unwrap();
    // Use the scripted conversation as an audio sink. No runner acknowledges the hello.
    let mut game = Game::new(
        vec![folder.clone()],
        crate::link::Ready::modular(
            "kokoro:82m",
            "kokoro:82m",
            crate::link::AppVoices::only("default"),
        ),
    )
    .unwrap();
    let log = std::rc::Rc::new(std::cell::RefCell::new(Log::default()));
    let (frames, captured) = std::sync::mpsc::channel();
    let mut controls = script(|pass| match pass {
        0 | 2 => Some(Intent::Talk),
        1 => {
            send(&frames, Instant::now(), 1);
            None
        }
        3 => {
            after_release(&frames, 2);
            None
        }
        _ => Some(Intent::Stop),
    });
    drive(
        Model::liquid(&mut Chat(log.clone())),
        &mut Speakers::default(),
        &captured,
        &AtomicBool::new(false),
        true,
        Some(&mut game),
        &mut controls,
    )
    .unwrap();
    let mail = fs::read_to_string(folder.join("to_game.json")).unwrap();
    fs::remove_dir_all(folder).unwrap();
    assert!(mail.contains("not_ready"));
    assert!(log.borrow().appended.is_empty());
    assert_eq!(log.borrow().finished, 0);
}

#[test]
fn a_scripted_pause_ignores_audio_and_replies_until_talk_resumes() {
    let log = std::rc::Rc::new(std::cell::RefCell::new(Log::default()));
    let mut chat = Chat(log.clone());
    let mut device = Speakers::default();
    let (frames, captured) = std::sync::mpsc::channel();
    let stopped = AtomicBool::new(false);
    let mut controls = script(|pass| match pass {
        0 => Some(Intent::Pause),
        // While paused: a late reply and fresh audio are both dropped.
        1 => {
            log.borrow_mut()
                .outputs
                .push_back(Output::Audio(vec![9; 10]));
            send(&frames, Instant::now(), 5);
            None
        }
        // A second pause changes nothing.
        2 => Some(Intent::Pause),
        // Resumes and, in manual mode, presses.
        3 => Some(Intent::Talk),
        4 => {
            send(&frames, Instant::now(), 6);
            None
        }
        5 => Some(Intent::Talk),
        6 => {
            after_release(&frames, 7);
            None
        }
        7..10 => None,
        _ => Some(Intent::Stop),
    });
    drive(
        Model::liquid(&mut chat),
        &mut device,
        &captured,
        &stopped,
        true,
        None,
        &mut controls,
    )
    .unwrap();

    let log = log.borrow();
    assert_eq!(log.paused, 1);
    assert_eq!(log.appended, [6; FRAME]);
    assert_eq!(log.finished, 1);
    assert_eq!(device.played, [1; 10]);
}

#[test]
fn the_shared_flag_stops_the_loop_when_the_controls_never_answer() {
    let log = std::rc::Rc::new(std::cell::RefCell::new(Log::default()));
    let mut chat = Chat(log.clone());
    let mut device = Speakers::default();
    device.queued.extend([8; 4]);
    let (_frames, captured) = std::sync::mpsc::channel();
    let stopped = AtomicBool::new(false);
    let mut controls = script(|pass| {
        if pass == 3 {
            stopped.store(true, Ordering::SeqCst);
        }
        None
    });
    drive(
        Model::liquid(&mut chat),
        &mut device,
        &captured,
        &stopped,
        false,
        None,
        &mut controls,
    )
    .unwrap();

    assert_eq!(controls.pass, 4);
    assert!(device.queued.is_empty(), "stopping clears playback");
    assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());
}

#[test]
fn a_scripted_tap_sends_nothing_and_the_next_press_starts_a_new_turn() {
    let log = std::rc::Rc::new(std::cell::RefCell::new(Log::default()));
    let mut chat = Chat(log.clone());
    let mut device = Speakers::default();
    let (frames, captured) = std::sync::mpsc::channel();
    let stopped = AtomicBool::new(false);
    let mut controls = script(|pass| match pass {
        // Press and release before any audio arrives.
        0 | 1 => Some(Intent::Talk),
        2 => {
            after_release(&frames, 1);
            None
        }
        3..6 => None,
        // This press starts a turn rather than releasing the tap.
        6 => Some(Intent::Talk),
        7 => {
            send(&frames, Instant::now(), 2);
            None
        }
        8 => Some(Intent::Talk),
        9 => {
            after_release(&frames, 3);
            None
        }
        10..14 => None,
        _ => Some(Intent::Stop),
    });
    drive(
        Model::liquid(&mut chat),
        &mut device,
        &captured,
        &stopped,
        true,
        None,
        &mut controls,
    )
    .unwrap();

    let log = log.borrow();
    assert_eq!(log.appended, [2; FRAME]);
    assert_eq!(log.finished, 1);
    assert_eq!(device.played, [1; 10]);
}

#[test]
fn the_loop_traces_one_line_for_each_reply_and_none_for_the_wait_between_them() {
    /// The device of the loop, which the script plays.
    struct Shared<'a>(
        std::rc::Rc<std::cell::RefCell<DeviceQueue>>,
        &'a std::cell::Cell<bool>,
    );
    impl Device for Shared<'_> {
        fn enqueue(&mut self, pcm: &[i16]) -> Result<()> {
            self.0.borrow_mut().enqueue(pcm)
        }
        fn finish(&mut self) -> Result<()> {
            self.0.borrow_mut().finish()
        }
        fn take_stats(&mut self) -> Option<Stats> {
            self.0.borrow_mut().take_stats()
        }
        fn clear(&mut self) -> Result<usize> {
            self.0.borrow_mut().clear()
        }
        fn pending_samples(&self) -> usize {
            self.0.borrow().pending_samples()
        }
        fn check_error(&self) -> Result<()> {
            ensure!(!self.1.get(), "The browser disconnected.");
            Ok(())
        }
    }

    let speech = || Output::Audio(vec![1; 2_880]);
    // A stop, and a browser that left while a reply played.
    for leaves in [false, true] {
        let log = std::rc::Rc::new(std::cell::RefCell::new(Log::default()));
        let device = std::rc::Rc::new(std::cell::RefCell::new(DeviceQueue::default()));
        let left = std::cell::Cell::new(false);
        let mut controls = script(|pass| {
            play(&mut device.borrow_mut(), 50);
            let outputs = &mut log.borrow_mut().outputs;
            match pass {
                0 | 1 => outputs.push_back(speech()),
                2 => outputs.extend([speech(), Output::Done]),
                // The runner heard someone while the speaker was dry, and mutes the end of this one.
                4 => outputs.push_back(speech()),
                5 => outputs.push_back(Output::SpeechStarted),
                8 => outputs.push_back(speech()),
                // Either way, the reply that still plays ends.
                10 if leaves => left.set(true),
                10 => return Some(Intent::Stop),
                _ => {}
            }
            None
        });
        let (_frames, captured) = std::sync::mpsc::channel();
        let lines = trace::traced(|| {
            let result = drive(
                Model::liquid(&mut Chat(log.clone())),
                &mut Shared(device.clone(), &left),
                &captured,
                &AtomicBool::new(false),
                false,
                None,
                &mut controls,
            );
            assert_eq!(result.is_err(), leaves);
        });
        let played: Vec<_> = lines
            .iter()
            .filter(|line| line.starts_with("playback."))
            .collect();
        assert_eq!(
            played,
            [
                "playback.first ",
                "playback.reply gaps=2 gap_ms=100 longest_ms=50 low_ms=0",
                "playback.first ",
                "playback.reply gaps=0 gap_ms=0 longest_ms=0 low_ms=120",
                "playback.first ",
                "playback.reply gaps=0 gap_ms=0 longest_ms=0 low_ms=120",
            ]
        );
    }
}

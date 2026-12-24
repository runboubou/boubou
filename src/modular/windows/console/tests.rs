use super::*;
use crate::gaps::Stats;
use crate::windows::capture::hold::{Delivery, Hold, Press, PressPermit, Recording};
use crate::windows::playback::PlaybackError;
use crate::windows::turn::device::{DefaultDevice, LOOK, only};
use crate::windows::turn::{FakeSink, Runner, Script, Talk, queue::Queue, request};
use base64::{Engine, engine::general_purpose::STANDARD};
use cpal::StreamInstant;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

fn reply(id: &str, words: &[&str], pcm: &[i16]) -> Vec<Result<Value, &'static str>> {
    let mut events = vec![json!({"type":"response.created","response":{"id":id}})];
    let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    events.push(
        json!({"type":"response.output_audio.delta","response_id":id,
        "delta":STANDARD.encode(bytes)}),
    );
    events.extend(words.iter().map(|word| {
        json!({"type":"response.output_audio_transcript.delta","response_id":id,"delta":word})
    }));
    events.push(json!({"type":"response.done","response":{"id":id,"status":"completed"}}));
    events.into_iter().map(Ok).collect()
}

/// Lines typed before the input closed.
fn typed(lines: &[&str]) -> Receiver<io::Result<String>> {
    let (send, receive) = mpsc::channel();
    for line in lines {
        send.send(Ok(line.to_string())).unwrap();
    }
    receive
}

fn instant() -> FakeSink {
    FakeSink {
        instant: true,
        ..FakeSink::default()
    }
}

/// A link that follows a script, then stays free. Its first linked pass stops the
/// speaker, as a handover does, and queues `pcm`.
#[derive(Default)]
struct Visit {
    steps: VecDeque<Result<Floor, &'static str>>,
    pcm: Option<Vec<i16>>,
}

impl Visit {
    fn new(steps: impl IntoIterator<Item = Floor>, pcm: &[i16]) -> Self {
        Self {
            steps: steps.into_iter().map(Ok).collect(),
            pcm: Some(pcm.to_vec()),
        }
    }
}

impl<R, S: Sink> Guest<R, S> for Visit {
    fn tick(
        &mut self,
        _: &mut R,
        sink: &mut S,
        queue: &mut Queue,
        _: &mut impl Voice,
        _: &mut Console<'_, impl Write>,
    ) -> Result<Floor> {
        let floor = self
            .steps
            .pop_front()
            .unwrap_or(Ok(Floor::Free))
            .map_err(anyhow::Error::msg)?;
        if matches!(floor, Floor::Game)
            && let Some(pcm) = self.pcm.take()
        {
            queue.clear(sink)?;
            queue.push(pcm, None);
            queue.finish();
        }
        Ok(floor)
    }
}

fn talk(
    runner: &mut impl Holds,
    sink: &mut impl Sink,
    input: &Receiver<io::Result<String>>,
) -> (Result<()>, String) {
    let mut out = Vec::new();
    let result = converse(
        &mut None::<Visit>,
        runner,
        sink,
        &mut None::<Held<Scripted>>,
        input,
        &mut out,
        Instant::now,
    );
    (result, String::from_utf8(out).unwrap())
}

/// A speaker that plays one sample each time the conversation looks at it.
#[derive(Clone, Default)]
struct Draining(Rc<Cell<usize>>);

impl Sink for Draining {
    fn enqueue(&mut self, pcm: &[i16]) -> Result<(), PlaybackError> {
        self.0.set(self.0.get() + pcm.len());
        Ok(())
    }

    fn finish(&mut self) -> Result<(), PlaybackError> {
        Ok(())
    }

    fn take_stats(&mut self) -> Option<Stats> {
        None
    }

    fn clear(&mut self) -> Result<(), PlaybackError> {
        self.0.set(0);
        Ok(())
    }

    fn take_dropped(&mut self) -> Option<usize> {
        None
    }

    fn pending_samples(&self) -> Result<usize, PlaybackError> {
        let pending = self.0.get();
        self.0.set(pending.saturating_sub(1));
        Ok(pending)
    }

    fn check(&self) -> Result<(), PlaybackError> {
        Ok(())
    }
}

/// Answers each `response.create` with the next reply, and records how much
/// reply audio was still queued whenever an event was sent.
struct Watched {
    script: Script,
    replies: VecDeque<Vec<Result<Value, &'static str>>>,
    speaker: Draining,
    queued_at_send: Vec<usize>,
}

impl Holds for Watched {
    fn begin_hold(
        &mut self,
        hold: &mut Hold,
        source: u64,
        started_at: Instant,
        start: StreamInstant,
        ceiling: StreamInstant,
    ) -> Result<Option<PressPermit>> {
        self.script
            .begin_hold(hold, source, started_at, start, ceiling)
    }

    fn send_recording(
        &mut self,
        recording: Recording<'_>,
        current: impl Fn() -> Option<Press>,
    ) -> Result<Delivery> {
        self.script.send_recording(recording, current)
    }
}

impl Runner for Watched {
    fn read(&mut self) -> Result<Option<Value>> {
        self.script.read()
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        self.queued_at_send.push(self.speaker.0.get());
        if event["type"] == "response.create" {
            let reply = self.replies.pop_front().unwrap_or_default();
            self.script.events.extend(reply);
        }
        self.script.send_event(event)
    }
}

#[test]
fn each_line_gets_its_spoken_reply_in_order() {
    let mut runner = Script::default();
    runner
        .events
        .extend(reply("a", &["One", ", two."], &[1; 3_000]));
    runner.events.extend(reply("b", &["Yes."], &[-1; 10]));
    let mut sink = instant();
    let (result, out) = talk(&mut runner, &mut sink, &typed(&["Count to two.", "Again."]));
    result.unwrap();
    assert_eq!(out, "One, two.\nYes.\n");
    assert_eq!(
        runner.sent,
        [request("Count to two."), request("Again.")].concat()
    );
    assert_eq!(sink.played, [vec![1; 3_000], vec![-1; 10]].concat());
}

#[test]
fn a_line_typed_during_a_reply_waits_until_it_has_played() {
    let speaker = Draining::default();
    let mut runner = Watched {
        script: Script::default(),
        replies: [
            reply("a", &["One."], &[1; 40]),
            reply("b", &["Two."], &[2; 40]),
        ]
        .into(),
        speaker: speaker.clone(),
        queued_at_send: Vec::new(),
    };
    // Both lines were typed before the first reply arrived.
    let (result, out) = talk(
        &mut runner,
        &mut speaker.clone(),
        &typed(&["First.", "Second."]),
    );
    result.unwrap();
    assert_eq!(out, "One.\nTwo.\n");
    assert_eq!(runner.queued_at_send, [0; 4]);
    assert_eq!(
        runner.script.sent,
        [request("First."), request("Second.")].concat()
    );
    assert!(runner.script.events.is_empty());
}

#[test]
fn the_end_of_input_lets_the_last_reply_finish_playing() {
    let speaker = Draining::default();
    let mut runner = Script::default();
    runner.events.extend(reply("a", &["Bye."], &[3; 100]));
    let (result, out) = talk(&mut runner, &mut speaker.clone(), &typed(&["Bye."]));
    result.unwrap();
    assert_eq!(out, "Bye.\n");
    assert_eq!(speaker.0.get(), 0);
    assert!(runner.events.is_empty());

    // Input that ends at once sends nothing.
    let mut runner = Script::default();
    let (result, out) = talk(&mut runner, &mut instant(), &typed(&[]));
    result.unwrap();
    assert_eq!(out, "");
    assert!(runner.sent.is_empty());
}

#[test]
fn replies_show_as_text_without_a_speaker() {
    let mut runner = Script::default();
    runner
        .events
        .extend(reply("a", &["One", ", two."], &[1; 3_000]));
    runner.events.extend(reply("b", &["Yes."], &[-1; 10]));
    let (result, out) = talk(
        &mut runner,
        &mut only(None),
        &typed(&["Count to two.", "Again."]),
    );
    result.unwrap();
    assert_eq!(out, "One, two.\nYes.\n");
    assert_eq!(
        runner.sent,
        [request("Count to two."), request("Again.")].concat()
    );
    assert!(runner.events.is_empty());
}

#[test]
fn blank_lines_send_nothing_and_lines_are_trimmed() {
    let mut runner = Script::default();
    runner.events.extend(reply("a", &["Hi."], &[]));
    let (result, out) = talk(&mut runner, &mut instant(), &typed(&["", "   ", " Hi\r"]));
    result.unwrap();
    assert_eq!(runner.sent, request("Hi"));
    assert_eq!(out, "Hi.\n");
}

#[test]
fn an_input_error_ends_in_fixed_words() {
    let (send, input) = mpsc::channel();
    send.send(Err(io::Error::other("private-typed-text")))
        .unwrap();
    let mut runner = Script::default();
    let (result, _) = talk(&mut runner, &mut instant(), &input);
    assert_eq!(result.unwrap_err().to_string(), "Cannot read typed input.");
    assert!(runner.sent.is_empty());
}

#[test]
fn detected_speech_marks_the_reply_interrupted() {
    let mut runner = Script::default();
    let speech = json!({"type":"input_audio_buffer.speech_started"});
    let mut events = reply("a", &["One"], &[1; 10]);
    events.insert(3, Ok(speech));
    events.insert(
        4,
        Ok(json!({"type":"response.output_audio_transcript.delta",
        "response_id":"a","delta":", two."})),
    );
    runner.events.extend(events);
    let (result, out) = talk(&mut runner, &mut FakeSink::default(), &typed(&["Count."]));
    result.unwrap();
    assert_eq!(out, "One [interrupted]\n");
}

#[test]
fn runner_errors_end_the_conversation_unchanged() {
    let mut runner = Script::default();
    runner
        .events
        .extend(reply("a", &["One"], &[1; 2_880]).into_iter().take(3));
    runner.events.push_back(Err("The T1 runner stopped."));
    let mut sink = instant();
    let lines = crate::trace::traced(|| {
        let (result, out) = talk(&mut runner, &mut sink, &typed(&["private-typed-text"]));
        assert_eq!(result.unwrap_err().to_string(), "The T1 runner stopped.");
        assert_eq!(out, "One");
    });
    // The reply it cut off still gets its line.
    let last = lines.last().unwrap();
    assert!(last.starts_with("playback.reply gaps=0 "), "{lines:?}");
}

#[test]
fn a_reply_that_never_comes_fails_after_the_stall_bound() {
    let mut runner = Script::default();
    let start = Instant::now();
    let mut ticks = 0;
    let clock = || {
        ticks += 1;
        start + Duration::from_secs(ticks)
    };
    let mut out = Vec::new();
    let error = converse(
        &mut None::<Visit>,
        &mut runner,
        &mut instant(),
        &mut None::<Held<Scripted>>,
        &typed(&["Hello."]),
        &mut out,
        clock,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "The voice reply stopped making progress. Restart the conversation."
    );
    assert!(out.is_empty());
}

/// Refuses every write, as a closed console does.
struct Closed;

impl Write for Closed {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::BrokenPipe.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_closed_console_ends_the_conversation() {
    let mut runner = Script::default();
    runner.events.extend(reply("a", &["One."], &[]));
    let result = converse(
        &mut None::<Visit>,
        &mut runner,
        &mut instant(),
        &mut None::<Held<Scripted>>,
        &typed(&["First.", "Second."]),
        &mut Closed,
        Instant::now,
    );
    assert!(result.is_err());
    assert_eq!(runner.sent, request("First."));
}

fn heard(transcript: &str) -> Result<Value, &'static str> {
    Ok(
        json!({"type":"conversation.item.input_audio_transcription.completed",
        "item_id":"take","content_index":0,"transcript":transcript}),
    )
}

/// Typed input stays open, as while the player holds the key, until the script ends.
fn listen(runner: &mut Script, sink: &mut impl Sink) -> (Result<()>, String) {
    runner.events.push_back(Err("end"));
    let (_open, input) = mpsc::channel();
    talk(runner, sink, &input)
}

#[test]
fn heard_speech_prints_on_its_own_line_before_the_reply() {
    let mut runner = Script::default();
    runner.events.push_back(heard(" Count to two. "));
    runner
        .events
        .extend(reply("a", &["One", ", two."], &[1; 10]));
    let (result, out) = listen(&mut runner, &mut instant());
    assert_eq!(result.unwrap_err().to_string(), "end");
    assert_eq!(out, "You: Count to two.\nOne, two.\n");
    assert!(runner.sent.is_empty());
}

#[test]
fn heard_speech_during_reply_text_starts_a_new_line() {
    let mut runner = Script::default();
    let mut events = reply("a", &["Hi"], &[1; 10]);
    events.insert(3, heard("Stop."));
    runner.events.extend(events);
    // The reply ends after the heard line without printing another newline.
    let (result, out) = listen(&mut runner, &mut instant());
    assert_eq!(result.unwrap_err().to_string(), "end");
    assert_eq!(out, "Hi\nYou: Stop.\n");
}

use super::held::{Edge, Held, Scripted};
use cpal::{SampleFormat, SupportedBufferSize, SupportedStreamConfig};

const SOURCE: u64 = 7;

/// Adds runner events after a cancel and after a delivered take, and notes
/// how many events had been sent when the take was delivered.
#[derive(Default)]
struct Takes {
    script: Script,
    after_cancel: Vec<Result<Value, &'static str>>,
    after_take: Vec<Result<Value, &'static str>>,
    sent_before_take: Option<usize>,
    /// Runner events still unread whenever an event was sent.
    unread: Vec<usize>,
}

fn speech_started() -> Result<Value, &'static str> {
    Ok(json!({"type":"input_audio_buffer.speech_started","item_id":"take"}))
}

impl Runner for Takes {
    fn read(&mut self) -> Result<Option<Value>> {
        self.script.read()
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        if event["type"] == "response.cancel" {
            self.script.events.extend(self.after_cancel.drain(..));
        }
        self.unread.push(self.script.events.len());
        self.script.send_event(event)
    }
}

impl Holds for Takes {
    fn begin_hold(
        &mut self,
        hold: &mut Hold,
        source: u64,
        started_at: Instant,
        start: StreamInstant,
        ceiling: StreamInstant,
    ) -> Result<Option<PressPermit>> {
        self.script
            .begin_hold(hold, source, started_at, start, ceiling)
    }

    fn send_recording(
        &mut self,
        recording: Recording<'_>,
        current: impl Fn() -> Option<Press>,
    ) -> Result<Delivery> {
        let delivery = self.script.send_recording(recording, current)?;
        if delivery == Delivery::Written {
            self.sent_before_take = Some(self.script.sent.len());
            self.script.events.extend(self.after_take.drain(..));
        }
        Ok(delivery)
    }
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

/// 20-millisecond packets of nonzero 16 kHz samples.
fn spoken(from: u64, to: u64) -> Vec<i16> {
    let n = ((to - from) * 16) as usize;
    (0..n).map(|i| (i % 200) as i16 + 1).collect()
}

/// The key is pressed and released at these milliseconds, with speech captured
/// in between.
fn hands(base: Instant, takes: &[(u64, u64)]) -> Held<Scripted> {
    let mut hands = Scripted::new(base);
    for &(press, release) in takes {
        hands.edges.push_back(Edge::Press(base + ms(press)));
        hands.edges.push_back(Edge::Release(base + ms(release)));
        hands.capture(ms(press), &spoken(press, release), 320);
    }
    let config =
        SupportedStreamConfig::new(1, 16_000, SupportedBufferSize::Unknown, SampleFormat::I16);
    Held::new(hands, Hold::new(SOURCE, &config).unwrap(), SOURCE)
}

/// Converses with a clock that advances 10 milliseconds on every reading.
fn hold_talk(
    runner: &mut Takes,
    voice: &mut impl Voice,
    base: Instant,
    input: &Receiver<io::Result<String>>,
) -> (Result<()>, String) {
    let mut out = Vec::new();
    let mut ticks = 0;
    let clock = || {
        ticks += 1;
        base + ms(10 * ticks)
    };
    let result = converse(
        &mut None::<Visit>,
        runner,
        &mut instant(),
        voice,
        input,
        &mut out,
        clock,
    );
    (result, String::from_utf8(out).unwrap())
}

#[test]
fn a_press_during_a_reply_interrupts_it_and_the_take_is_answered() {
    let base = Instant::now();
    let mut runner = Takes::default();
    let mut first = reply("a", &["One"], &[1; 10]);
    first.pop();
    runner.script.events.extend(first);
    runner.after_cancel = vec![
        Ok(json!({"type":"response.output_audio_transcript.delta",
            "response_id":"a","delta":", two."})),
        Ok(json!({"type":"response.done","response":{"id":"a","status":"cancelled"}})),
    ];
    runner.after_take = [speech_started(), heard(" Count to two. ")]
        .into_iter()
        .chain(reply("b", &["One", ", two."], &[2; 10]))
        .chain([Err("end")])
        .collect();
    let mut voice = hands(base, &[(100, 300)]);
    let (_open, input) = mpsc::channel();
    let (result, out) = hold_talk(&mut runner, &mut voice, base, &input);
    assert_eq!(result.unwrap_err().to_string(), "end");
    assert_eq!(out, "One [interrupted]\nYou: Count to two.\nOne, two.\n");
    assert_eq!(runner.script.sent, [json!({"type":"response.cancel"})]);
    assert_eq!(runner.script.recordings, [spoken(100, 300)]);
}

#[test]
fn a_line_typed_during_a_hold_waits_until_the_take_is_answered() {
    let base = Instant::now();
    let second = reply("b", &["Sure."], &[]);
    let unread = second.len();
    let mut runner = Takes {
        after_take: [speech_started(), heard("Really?")]
            .into_iter()
            .chain(reply("a", &["Yes."], &[]))
            .chain(second)
            .collect(),
        ..Takes::default()
    };
    let mut voice = hands(base, &[(0, 200)]);
    let (result, out) = hold_talk(&mut runner, &mut voice, base, &typed(&["Later."]));
    result.unwrap();
    assert_eq!(runner.sent_before_take, Some(0));
    assert_eq!(runner.script.sent, request("Later."));
    // Only its own reply was still to come.
    assert_eq!(runner.unread, [unread; 2]);
    assert_eq!(out, "You: Really?\nYes.\nSure.\n");
}

#[test]
fn the_end_of_input_waits_for_an_open_hold_and_its_answer() {
    let base = Instant::now();
    let mut runner = Takes {
        after_take: [speech_started(), heard("Really?")]
            .into_iter()
            .chain(reply("a", &["Yes."], &[]))
            .collect(),
        ..Takes::default()
    };
    let mut voice = hands(base, &[(0, 200)]);
    let (result, out) = hold_talk(&mut runner, &mut voice, base, &typed(&[]));
    result.unwrap();
    assert_eq!(runner.script.recordings, [spoken(0, 200)]);
    assert_eq!(out, "You: Really?\nYes.\n");
}

#[test]
fn a_take_the_runner_ignores_does_not_hold_the_end_of_input_forever() {
    let base = Instant::now();
    let mut runner = Takes::default();
    let mut voice = hands(base, &[(0, 200)]);
    let (result, out) = hold_talk(&mut runner, &mut voice, base, &typed(&[]));
    result.unwrap();
    assert_eq!(runner.script.recordings, [spoken(0, 200)]);
    assert_eq!(out, "");
}

#[test]
fn a_long_hold_that_comes_to_nothing_prints_one_line() {
    let unsent = "Nothing was sent. Hold the key and say that again.\n";
    let unheard = "No words were recognized. Hold the key and say that again.\n";
    let empty = || vec![speech_started(), heard("")];
    let cases = [
        (600, true, vec![], unheard),
        (600, true, empty(), unheard),
        (600, false, vec![], unsent),
        // A tap, and a hold too short for the line.
        (100, true, vec![], ""),
        (400, true, vec![], ""),
        (400, true, empty(), ""),
        (400, false, vec![], ""),
    ];
    for (length, speaks, after_take, expected) in cases {
        let base = Instant::now();
        let mut hands = Scripted::new(base);
        hands.edges.push_back(Edge::Press(base));
        hands.edges.push_back(Edge::Release(base + ms(length)));
        if speaks {
            hands.capture(ms(0), &spoken(0, length), 320);
        }
        let config =
            SupportedStreamConfig::new(1, 16_000, SupportedBufferSize::Unknown, SampleFormat::I16);
        let mut voice = Held::new(hands, Hold::new(SOURCE, &config).unwrap(), SOURCE);
        let mut runner = Takes {
            after_take,
            ..Takes::default()
        };
        let (result, out) = hold_talk(&mut runner, &mut voice, base, &typed(&[]));
        result.unwrap();
        assert_eq!(out, expected, "{length} {speaks}");
        assert!(runner.script.sent.is_empty());
    }
}

#[test]
fn a_notice_prints_once_on_its_own_line_during_a_reply() {
    let base = Instant::now();
    let mut hands = Scripted::new(base);
    hands.notice = Some("The microphone stopped.");
    let config =
        SupportedStreamConfig::new(1, 16_000, SupportedBufferSize::Unknown, SampleFormat::I16);
    let held = Held::new(hands, Hold::new(SOURCE, &config).unwrap(), SOURCE);
    let mut voice = Some(Late { held, ticks: 5 });
    let mut runner = Script::default();
    runner
        .events
        .extend(reply("a", &["One", ", two."], &[1; 10]));
    let mut out = Vec::new();
    converse(
        &mut None::<Visit>,
        &mut runner,
        &mut instant(),
        &mut voice,
        &typed(&["Count to two."]),
        &mut out,
        || base,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "One\nThe microphone stopped.\n, two.\n"
    );
}

#[test]
fn an_optional_voice_still_holds_typed_lines_back() {
    let base = Instant::now();
    let mut runner = Takes {
        after_take: [speech_started(), heard("Really?")]
            .into_iter()
            .chain(reply("a", &["Yes."], &[]))
            .chain(reply("b", &["Sure."], &[]))
            .collect(),
        ..Takes::default()
    };
    let mut voice = Some(hands(base, &[(0, 200)]));
    let (result, _) = hold_talk(&mut runner, &mut voice, base, &typed(&["Later."]));
    result.unwrap();
    assert_eq!(runner.sent_before_take, Some(0));
    assert_eq!(runner.script.recordings, [spoken(0, 200)]);
}

/// Holds the notice back until the given tick.
struct Late {
    held: Held<Scripted>,
    ticks: usize,
}

impl Voice for Late {
    fn busy(&self) -> bool {
        self.held.busy()
    }

    fn tick(
        &mut self,
        talk: &mut impl Talk,
        runner: &mut impl Holds,
        sink: &mut impl Sink,
        now: Instant,
    ) -> Result<Option<Output>> {
        self.ticks = self.ticks.saturating_sub(1);
        self.held.tick(talk, runner, sink, now)
    }

    fn notice(&mut self) -> Option<&'static str> {
        if self.ticks > 0 {
            return None;
        }
        self.held.notice()
    }

    fn discard(&mut self, now: Instant) {
        self.held.discard(now);
    }
}

#[test]
fn typed_lines_and_the_end_of_input_wait_for_the_game() {
    let run = |guest: &mut Visit, runner: &mut Script, input: &Receiver<io::Result<String>>| {
        let none = &mut None::<Held<Scripted>>;
        let mut out = Vec::new();
        converse(
            guest,
            runner,
            &mut instant(),
            none,
            input,
            &mut out,
            Instant::now,
        )
    };
    let input = typed(&["Later."]);
    let mut runner = Script::default();
    let mut guest = Visit::new([Floor::Game, Floor::Game], &[]);
    guest.steps.push_back(Err("end"));
    let error = run(&mut guest, &mut runner, &input).unwrap_err();
    assert_eq!(error.to_string(), "end");
    assert!(runner.sent.is_empty());

    // The same line goes out once the game has left, and then the input ends.
    runner.events.extend(reply("a", &["Yes."], &[]));
    let mut guest = Visit::new([Floor::Game, Floor::Back], &[]);
    run(&mut guest, &mut runner, &input).unwrap();
    assert_eq!(runner.sent, request("Later."));
}

#[test]
fn a_reply_cut_by_a_game_does_not_resume() {
    // The speaker takes five seconds at a time, so 10,000 samples still wait when
    // the game arrives.
    let mut first = reply("a", &[], &vec![1; 130_000]);
    first.pop();
    let mut runner = Script::default();
    runner.events.extend(first);
    runner.events.extend(reply("b", &["Two."], &[2; 40]));
    let mut sink = instant();
    let free = [Floor::Free; 3];
    converse(
        &mut Visit::new(free.into_iter().chain([Floor::Game, Floor::Back]), &[3; 40]),
        &mut runner,
        &mut sink,
        &mut None::<Held<Scripted>>,
        &typed(&["One.", "Two."]),
        &mut Vec::new(),
        Instant::now,
    )
    .unwrap();
    assert!(sink.played == [vec![1; 120_000], vec![3; 40], vec![2; 40]].concat());
    assert_eq!(runner.sent, [request("One."), request("Two.")].concat());
}

#[test]
fn the_talk_key_does_nothing_while_a_game_sets_up() {
    let base = Instant::now();
    let mut hands = Scripted::new(base);
    for (press, release) in [(0, 100), (150, 300), (400, 600)] {
        hands.edges.push_back(Edge::Press(base + ms(press)));
        hands.edges.push_back(Edge::Release(base + ms(release)));
    }
    hands.capture(ms(400), &spoken(400, 600), 320);
    let config =
        SupportedStreamConfig::new(1, 16_000, SupportedBufferSize::Unknown, SampleFormat::I16);
    let mut voice = Held::new(hands, Hold::new(SOURCE, &config).unwrap(), SOURCE);
    let mut runner = Takes {
        after_take: [Err("end")].into(),
        ..Takes::default()
    };
    let steps = std::iter::once(Floor::Free)
        .chain((0..30).map(|_| Floor::Game))
        .chain([Floor::Back]);
    let mut ticks = 0;
    let (_open, input) = mpsc::channel();
    let error = converse(
        &mut Visit::new(steps, &[]),
        &mut runner,
        &mut instant(),
        &mut voice,
        &input,
        &mut Vec::new(),
        || {
            ticks += 1;
            base + ms(10 * ticks)
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "end");
    assert_eq!(runner.script.recordings, [spoken(400, 600)]);
    assert!(runner.script.sent.is_empty());
}

/// Runs until `guest` fails or the input ends, with a clock that advances by `step`
/// on every reading.
fn visited(
    mut guest: Visit,
    sink: &mut impl Sink,
    voice: &mut impl Voice,
    runner: &mut Takes,
    base: Instant,
    step: Duration,
) -> Result<()> {
    let mut at = base;
    let mut out = Vec::new();
    converse(
        &mut guest,
        runner,
        sink,
        voice,
        &typed(&[]),
        &mut out,
        || {
            at += step;
            at
        },
    )
}

#[test]
fn a_hold_ends_when_a_game_links_and_a_key_still_down_records_nothing() {
    let base = Instant::now();
    let mut guest = Visit::new([Floor::Free, Floor::Game], &[]);
    guest.steps.push_back(Err("end"));
    let mut voice = hands(base, &[(0, 200)]);
    let mut runner = Takes::default();
    visited(guest, &mut instant(), &mut voice, &mut runner, base, ms(10)).unwrap_err();
    assert!(
        runner
            .script
            .expected
            .is_some_and(|permit| permit.revoked())
    );
    assert!(!voice.busy());

    // The key goes down after the last pass of the game, at 20 ms, and stays down.
    let guest = Visit::new([Floor::Game, Floor::Back], &[]);
    let mut voice = hands(base, &[(25, 200)]);
    let mut runner = Takes::default();
    visited(guest, &mut instant(), &mut voice, &mut runner, base, ms(10)).unwrap();
    assert!(runner.script.recordings.is_empty());
}

#[test]
fn a_press_is_dropped_while_the_desktop_waits_for_a_game() {
    // When the wait begins, the press has opened a hold, or is still queued.
    for steps in [&[Floor::Free, Floor::Waiting][..], &[Floor::Waiting]] {
        let base = Instant::now();
        let guest = Visit::new(steps.iter().copied(), &[]);
        // The key is still down when the wait is over.
        let mut voice = hands(base, &[(0, 200)]);
        let mut runner = Takes::default();
        visited(guest, &mut instant(), &mut voice, &mut runner, base, ms(10)).unwrap();
        assert!(runner.script.recordings.is_empty());
    }
}

#[test]
fn a_games_speech_is_bounded_and_a_stuck_speaker_ends_the_run() {
    use super::desktop_trouble::Trouble;

    let run = |sink: &mut FakeSink, pcm: Option<Vec<i16>>| {
        let mut guest = Visit {
            steps: (0..200).map(|_| Ok(Floor::Game)).collect(),
            pcm,
        };
        guest.steps.push_back(Err("end"));
        let none = &mut None::<Held<Scripted>>;
        let runner = &mut Takes::default();
        let error = visited(guest, sink, none, runner, Instant::now(), ms(1_000)).unwrap_err();
        (error.to_string(), Trouble::from(error))
    };
    let mut stuck = FakeSink::default();
    let (text, trouble) = run(&mut stuck, Some(vec![1; 5_000]));
    assert_eq!(
        text,
        "Reply playback stopped making progress. Check the output device and restart."
    );
    // A stall can also follow sleep, so the desktop does not blame the sound output.
    assert_eq!(trouble, Trouble::Failed);
    assert_eq!(stuck.writes, [2_400, 2_400, 200]);
    // Silence is no stall.
    assert_eq!(run(&mut FakeSink::default(), None).0, "end");
}

/// A linked game whose every pass is `F`.
struct Passes<F>(F);

impl<R, S, F: FnMut(&mut S, &mut Queue) -> Result<Floor>> Guest<R, S> for Passes<F> {
    fn tick(
        &mut self,
        _: &mut R,
        sink: &mut S,
        queue: &mut Queue,
        _: &mut impl Voice,
        _: &mut Console<'_, impl Write>,
    ) -> Result<Floor> {
        (self.0)(sink, queue)
    }
}

/// Runs a linked game on `sink` until `pass` returns none, with a clock that stands still.
/// Returns what the runner was sent and what the console printed.
fn linked<S: Sink>(
    sink: &mut S,
    mut pass: impl FnMut(&mut S, &mut Queue) -> Option<()>,
) -> (Vec<Value>, String) {
    let (mut runner, mut out) = (Script::default(), Vec::new());
    let at = Instant::now();
    converse(
        &mut Passes(|sink: &mut S, queue: &mut Queue| {
            Ok(pass(sink, queue).map_or(Floor::Release, |()| Floor::Game))
        }),
        &mut runner,
        sink,
        &mut None::<Held<Scripted>>,
        &typed(&[]),
        &mut out,
        || at,
    )
    .unwrap();
    (runner.sent, String::from_utf8(out).unwrap())
}

#[test]
fn a_linked_game_goes_on_when_the_sound_output_changes_during_a_reply() {
    let mut sink = DefaultDevice::new(|| Ok(FakeSink::default()));
    sink.reopen(Instant::now() - LOOK).unwrap();
    let (began, mut step) = (Instant::now(), 0);
    let (sent, out) = linked(&mut sink, |sink, queue| {
        step += 1;
        match step {
            1 => queue.push(vec![1; 4_800], Some("a")),
            2 => {
                sink.device().pending -= 2_400;
                sink.device().lost = true;
            }
            // Until the new device is there.
            _ if !sink.available() => {
                assert!(began.elapsed() < Duration::from_secs(10), "no new device");
                step = 2;
            }
            3 => queue.push(vec![1; 4_800], Some("a")),
            4 => queue.finish(),
            5 => {
                assert!(sink.device().played.is_empty());
                queue.push(vec![2; 4_800], Some("b"));
                queue.finish();
            }
            6 => assert_eq!(sink.device().played, [2; 4_800]),
            _ => return None,
        }
        Some(())
    });
    let heard = json!({"type":"conversation.item.truncate","event_id":crate::gaps::HEARD,
        "item_id":"a","content_index":0,"audio_end_ms":100});
    assert_eq!(sent, [heard]);
    // One device after another is nothing to tell.
    assert_eq!(out, "");
}

#[test]
fn a_linked_game_goes_on_when_the_only_sound_output_is_lost_and_later_comes_back() {
    let mut sink = only(Some(FakeSink::default()));
    sink.device().lost = true;
    let mut quiet = 0;
    let (sent, out) = linked(&mut sink, |sink, queue| {
        quiet += 1;
        queue.push(vec![1; 4_800], Some("a"));
        queue.finish();
        match quiet {
            0..50 => {}
            // Something else found it.
            50 => *sink = only(Some(FakeSink::default())),
            _ => return None,
        }
        Some(())
    });
    assert_eq!(
        out,
        format!("{NO_SOUND}\nThere is a sound output now. The next reply plays on it.\n")
    );
    // The first reply was lost with the device. Nobody expected to hear the others.
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["audio_end_ms"], 0);
}

#[test]
fn a_games_speech_without_a_speaker_neither_stalls_nor_ends_the_run() {
    // 200 passes a second apart outlast the stall bound.
    let mut guest = Visit {
        steps: (0..200).map(|_| Ok(Floor::Game)).collect(),
        pcm: Some(vec![1; 5_000]),
    };
    guest.steps.push_back(Err("end"));
    let none = &mut None::<Held<Scripted>>;
    let runner = &mut Takes::default();
    let error = visited(
        guest,
        &mut only(None),
        none,
        runner,
        Instant::now(),
        ms(1_000),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "end");
}

#[test]
fn each_link_of_the_desktop_takes_the_output_that_is_the_default_then() {
    // The output changed, or the first one was connected, while no game was linked.
    for lost in [true, false] {
        let mut sink = DefaultDevice::new(|| Ok(FakeSink::default()));
        if lost {
            sink.reopen(Instant::now()).unwrap();
            sink.device().lost = true;
        }
        let guest = Visit::new([Floor::Waiting, Floor::Game, Floor::Release], &[1; 100]);
        let none = &mut None::<Held<Scripted>>;
        let runner = &mut Takes::default();
        visited(guest, &mut sink, none, runner, Instant::now(), ms(10)).unwrap();
        assert_eq!(sink.device().played, [1; 100]);
    }
    let mut sink = only(Some(FakeSink::default()));
    let guest = Visit::new([Floor::Game, Floor::Waiting, Floor::Release], &[]);
    let none = &mut None::<Held<Scripted>>;
    let runner = &mut Takes::default();
    visited(guest, &mut sink, none, runner, Instant::now(), ms(10)).unwrap();
    assert!(!sink.available(), "closed while no game is linked");
}

/// No game would hear of the failure, and none has to wait for the person to try again.
#[cfg(windows)]
#[test]
fn a_runner_that_ended_while_no_game_was_linked_is_released() {
    use crate::shared::link::desktop::DesktopGroup;
    use std::sync::{Mutex, atomic::AtomicBool};

    static OFF: AtomicBool = AtomicBool::new(false);
    static MENU: Mutex<Option<Status>> = Mutex::new(None);
    let mut games = game::Games::Desktop {
        group: Box::new(DesktopGroup::new(Vec::new(), |_| true)),
        lease: None,
        stop: Default::default(),
        actions: &mut Actions::new(Default::default(), &OFF, &OFF, &MENU),
        approvals: Default::default(),
    };
    let mut ended = crate::windows::runner::Owner::default();
    let none = &mut None::<Held<Scripted>>;
    converse(
        &mut games,
        &mut ended,
        &mut instant(),
        none,
        &typed(&["must not be sent"]),
        &mut Vec::new(),
        Instant::now,
    )
    .unwrap();
}

#[test]
fn text_from_a_game_or_the_model_cannot_command_the_terminal() {
    let mut out = Vec::new();
    let mut console = Console {
        out: &mut out,
        open: false,
    };
    let text = |text: &str| Some(Output::Text(text.into()));
    console
        .line("Game link: Linked with a\x1b[2J\r\nYou: b\u{9b}31m")
        .unwrap();
    console.show(text("One\x1b]0;title\x07,\ntwo\r.")).unwrap();
    console
        .show(Some(Output::Heard("c\x1b[A\nd".into())))
        .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "Game link: Linked with a [2J  You: b 31m\nOne ]0;title ,\ntwo .\nYou: c [A d\n"
    );
}

#[test]
fn desktop_release_clears_audio_without_sending_a_generic_turn() {
    let speaker = Draining::default();
    let mut runner = Script::default();
    let mut guest = Visit::new([Floor::Game, Floor::Waiting, Floor::Release], &[1; 100]);
    let input = typed(&["must not be sent"]);
    converse(
        &mut guest,
        &mut runner,
        &mut speaker.clone(),
        &mut None::<Held<Scripted>>,
        &input,
        &mut Vec::new(),
        Instant::now,
    )
    .unwrap();
    assert_eq!(speaker.0.get(), 0);
    assert!(runner.sent.is_empty());
    assert_eq!(input.try_recv().unwrap().unwrap(), "must not be sent");
}

#[test]
fn desktop_start_watch_cancels_only_its_attempt_and_joins_before_successor() {
    use super::desktop_lifecycle::{Action, Lifecycle};
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    for quit in [false, true] {
        let tray = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        let ticks = AtomicUsize::new(0);
        let mut lifecycle = Lifecycle::default();
        let a = Path::new("a");
        let b = Path::new("b");
        assert!(matches!(
            lifecycle.observe(Some(a), true, false),
            Some(Action::Start { attempt: 1, .. })
        ));
        let (ready, worker_ready) = mpsc::sync_channel(0);
        let worker_cancel = &cancel;
        beside(
            &cancel,
            || {
                let step = ticks.fetch_add(1, Ordering::Relaxed);
                if step == 0 {
                    lifecycle.watch(Some(a), false, false, &cancel);
                    assert!(!cancel.load(Ordering::Acquire));
                    lifecycle.watch(Some(a), true, false, &cancel);
                    assert!(!cancel.load(Ordering::Acquire));
                    ready.send(()).unwrap();
                } else {
                    if quit {
                        tray.store(true, Ordering::Release);
                    }
                    lifecycle.watch(None, false, tray.load(Ordering::Acquire), &cancel);
                }
                Ok(())
            },
            move || {
                worker_ready.recv_timeout(Duration::from_secs(2)).unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while !worker_cancel.load(Ordering::Acquire) {
                    assert!(Instant::now() < deadline, "attempt was not cancelled");
                    thread::yield_now();
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(tray.load(Ordering::Acquire), quit);
        lifecycle.completed(1, Ok(()));
        assert_eq!(lifecycle.observe(Some(b), true, false), None);
        lifecycle.stopped(1);
        let next = lifecycle.observe(Some(b), true, false);
        if quit {
            assert_eq!(next, None);
        } else {
            assert!(matches!(next, Some(Action::Start { attempt: 2, .. })));
        }
    }
}

#[test]
fn games_are_answered_while_the_runner_loads_and_a_failed_answer_stops_it() {
    use std::sync::atomic::AtomicUsize;

    let (stop, ticks) = (AtomicBool::new(false), AtomicUsize::new(0));
    let error = beside(
        &stop,
        || {
            ticks.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
        || {
            while ticks.load(Ordering::Relaxed) < 2 {
                thread::sleep(ms(1));
            }
            bail!("load failed")
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "load failed");
    assert!(!stop.load(Ordering::Acquire));

    let error = beside(
        &stop,
        || bail!("closed"),
        || {
            while !stop.load(Ordering::Acquire) {
                thread::sleep(ms(1));
            }
            bail!("cancelled")
        },
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "closed");
}

/// Counts discards, and has one notice.
struct Spy(usize, Option<&'static str>);

impl Voice for Spy {
    fn busy(&self) -> bool {
        false
    }

    fn tick(
        &mut self,
        _: &mut impl Talk,
        _: &mut impl Holds,
        _: &mut impl Sink,
        _: Instant,
    ) -> Result<Option<Output>> {
        Ok(None)
    }

    fn notice(&mut self) -> Option<&'static str> {
        self.1.take()
    }

    fn discard(&mut self, _: Instant) {
        self.0 += 1;
    }
}

#[test]
fn a_game_that_takes_speech_keeps_the_hold_and_a_notice_still_prints() {
    let mut guest = Visit::new([Floor::Speech, Floor::Speech], &[]);
    guest.steps.push_back(Err("end"));
    let mut voice = Spy(0, Some("The microphone stopped."));
    let mut out = Vec::new();
    let error = converse(
        &mut guest,
        &mut Script::default(),
        &mut instant(),
        &mut voice,
        &typed(&[]),
        &mut out,
        Instant::now,
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "end");
    assert_eq!(voice.0, 0);
    assert_eq!(out, b"The microphone stopped.\n");
}

/// What the console prints when the talk key goes down, then "Hello." is typed.
fn press_then_type(mut open: impl FnMut() -> Result<mic::Microphone<()>, mic::MicError>) -> String {
    let base = Instant::now();
    let (link, keys) = key::link();
    assert!(link.send(key::Key::Edge(Edge::Press(base))));
    let mut voice = lazy::Lazy::new(keys, || open().map(Some), || Some(Ok(())));
    let mut runner = Script::default();
    runner.events.extend(reply("a", &["Hi."], &[]));
    let mut out = Vec::new();
    converse(
        &mut None::<Visit>,
        &mut runner,
        &mut instant(),
        &mut voice,
        &typed(&["Hello."]),
        &mut out,
        || base,
    )
    .unwrap();
    assert_eq!(runner.sent, request("Hello."));
    String::from_utf8(out).unwrap()
}

#[test]
fn a_microphone_that_does_not_open_leaves_typing_working() {
    let printed = press_then_type(|| Err(mic::MicError::NoDevice));
    assert_eq!(printed, "Hi.\n");
}

#[test]
fn a_denied_microphone_is_not_opened_and_leaves_typing_working() {
    let printed = press_then_type(|| mic::unless_denied(true, || panic!("opened")));
    assert_eq!(printed, "Hi.\n");
}

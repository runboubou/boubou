use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

fn created(id: &str) -> Value {
    json!({"type":"response.created","response":{"id":id,"status":"in_progress"}})
}

fn transcript(id: &str, delta: &str) -> Value {
    json!({"type":"response.output_audio_transcript.delta","response_id":id,"delta":delta})
}

fn audio(id: &str, pcm: &[i16]) -> Value {
    let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
    json!({"type":"response.output_audio.delta","response_id":id,"delta":STANDARD.encode(bytes)})
}

fn done(id: &str, status: &str) -> Value {
    json!({"type":"response.done","response":{"id":id,"status":status}})
}

fn speech() -> Value {
    json!({"type":"input_audio_buffer.speech_started"})
}

fn spoken(text: &str, interrupted: bool) -> Spoken {
    Spoken {
        text: text.into(),
        interrupted,
    }
}

/// Feeds events one per step at the same instant and returns each step's result.
fn run(
    turn: &mut Turn,
    sink: &mut FakeSink,
    events: &[Value],
    now: Instant,
) -> Vec<Option<Spoken>> {
    events
        .iter()
        .map(|event| turn.step(Some(event), sink, now).unwrap())
        .collect()
}

fn instant() -> FakeSink {
    FakeSink {
        instant: true,
        ..FakeSink::default()
    }
}

#[test]
fn the_request_is_one_typed_message_and_a_spoken_reply_without_tools() {
    assert_eq!(
        request("Count to two."),
        [
            json!({"type":"conversation.item.create","item":{
                "type":"message","role":"user",
                "content":[{"type":"input_text","text":"Count to two."}]
            }}),
            json!({"type":"response.create","response":{
                "output_modalities":["audio"],"tools":[],"tool_choice":"none"
            }}),
        ]
    );
}

#[test]
fn a_spoken_reply_plays_and_finishes_on_its_own_end() {
    let now = Instant::now();
    let mut turn = Turn::new(now);
    let mut sink = instant();
    let item = json!({"type":"conversation.item.created","item":{"id":"question"}});
    let steps = run(
        &mut turn,
        &mut sink,
        &[
            item,
            created("a"),
            transcript("a", "One"),
            audio("a", &[1, -1, i16::MIN]),
            transcript("a", ", two."),
            done("a", "completed"),
        ],
        now,
    );
    assert!(steps[..5].iter().all(Option::is_none));
    assert_eq!(steps[5], Some(spoken("One, two.", false)));
    assert_eq!(sink.played, [1, -1, i16::MIN]);
}

#[test]
fn playback_stays_five_seconds_ahead_in_short_writes() {
    let now = Instant::now();
    let mut turn = Turn::new(now);
    let mut sink = FakeSink::default();
    let long: Vec<i16> = (0..12 * 24_000).map(|i| (i % 1_000) as i16).collect();
    run(
        &mut turn,
        &mut sink,
        &[created("a"), audio("a", &long)],
        now,
    );
    assert_eq!(sink.pending, AHEAD);
    assert!(sink.writes.iter().all(|&n| n <= CHUNK));
    let writes = sink.writes.len();
    assert_eq!(turn.step(None, &mut sink, now).unwrap(), None);
    assert_eq!(sink.writes.len(), writes);

    sink.pending -= 24_000;
    turn.step(None, &mut sink, now).unwrap();
    assert_eq!(sink.pending, AHEAD);
    assert_eq!(sink.played.len(), AHEAD + 24_000);

    run(&mut turn, &mut sink, &[done("a", "completed")], now);
    while sink.played.len() < long.len() {
        sink.pending = 0;
        assert_eq!(turn.step(None, &mut sink, now).unwrap(), None);
    }
    assert_eq!(sink.played, long);
    sink.pending = 0;
    assert_eq!(
        turn.step(None, &mut sink, now).unwrap(),
        Some(spoken("", false))
    );
}

#[test]
fn deltas_split_across_writes_play_in_order() {
    let now = Instant::now();
    let mut turn = Turn::new(now);
    let mut sink = instant();
    let parts: [Vec<i16>; 3] = [
        vec![i16::MIN, -1, 0, 1, i16::MAX],
        vec![7; 4_800],
        vec![-7; 2_401],
    ];
    let mut events = vec![created("a")];
    events.extend(parts.iter().map(|pcm| audio("a", pcm)));
    events.push(done("a", "completed"));
    let steps = run(&mut turn, &mut sink, &events, now);
    assert_eq!(steps.last().unwrap(), &Some(spoken("", false)));
    assert_eq!(sink.played, parts.concat());
    assert_eq!(sink.writes, [5, 2_400, 2_400, 2_400, 1]);
}

#[test]
fn the_end_waits_for_queued_and_unqueued_audio() {
    let now = Instant::now();
    let mut turn = Turn::new(now);
    let mut sink = FakeSink::default();
    run(&mut turn, &mut sink, &[created("a")], now);
    turn.chunks.push_back(vec![3; 6 * 24_000]);
    // The end arrives while the speaker is empty and audio still waits here.
    assert_eq!(
        turn.step(Some(&done("a", "completed")), &mut sink, now)
            .unwrap(),
        None
    );
    assert_eq!(sink.pending, AHEAD);
    sink.pending = 0;
    assert_eq!(turn.step(None, &mut sink, now).unwrap(), None);
    assert_eq!(sink.pending, 24_000);
    sink.pending = 1;
    assert_eq!(turn.step(None, &mut sink, now).unwrap(), None);
    sink.pending = 0;
    assert_eq!(
        turn.step(None, &mut sink, now).unwrap(),
        Some(spoken("", false))
    );
}

#[test]
fn an_older_reply_ending_does_not_end_the_turn() {
    let now = Instant::now();
    let mut turn = Turn::new(now);
    let mut sink = instant();
    let steps = run(
        &mut turn,
        &mut sink,
        &[created("a"), done("b", "completed"), done("a", "completed")],
        now,
    );
    assert_eq!(steps, [None, None, Some(spoken("", false))]);

    // An older reply may also end before this turn's reply is created, and a
    // second reply does not replace the first.
    let mut turn = Turn::new(now);
    let steps = run(
        &mut turn,
        &mut sink,
        &[
            done("b", "completed"),
            created("a"),
            created("c"),
            done("c", "completed"),
            done("a", "completed"),
        ],
        now,
    );
    assert_eq!(steps, [None, None, None, None, Some(spoken("", false))]);
}

#[test]
fn speech_after_the_end_interrupts_only_unplayed_audio() {
    let now = Instant::now();
    let mut turn = Turn::new(now);
    let mut sink = FakeSink::default();
    let events = [
        created("a"),
        transcript("a", "One, two."),
        audio("a", &vec![6; 10 * 24_000]),
        done("a", "completed"),
    ];
    assert!(
        run(&mut turn, &mut sink, &events, now)
            .iter()
            .all(Option::is_none)
    );
    assert_eq!(
        turn.step(Some(&speech()), &mut sink, now).unwrap(),
        Some(spoken("One, two.", true))
    );
    assert_eq!(sink.played.len(), AHEAD);

    // Speech that arrives just after the speaker drained cuts nothing off.
    let mut turn = Turn::new(now);
    let mut sink = FakeSink::default();
    let events = [created("a"), audio("a", &[6; 100]), done("a", "completed")];
    assert!(
        run(&mut turn, &mut sink, &events, now)
            .iter()
            .all(Option::is_none)
    );
    sink.pending = 0;
    assert_eq!(
        turn.step(Some(&speech()), &mut sink, now).unwrap(),
        Some(spoken("", false))
    );
}

#[test]
fn detected_speech_drops_playback_and_ends_on_the_muted_reply() {
    let now = Instant::now();
    let mut turn = Turn::new(now);
    let mut sink = FakeSink::default();
    run(
        &mut turn,
        &mut sink,
        &[
            created("a"),
            transcript("a", "One"),
            audio("a", &vec![5; 10 * 24_000]),
        ],
        now,
    );
    assert_eq!(sink.pending, AHEAD);
    let played = sink.played.len();
    let steps = run(
        &mut turn,
        &mut sink,
        &[
            speech(),
            transcript("a", ", two."),
            audio("a", &[9; 100]),
            done("a", "cancelled"),
        ],
        now,
    );
    assert_eq!(steps[..3], [None, None, None]);
    assert_eq!(steps[3], Some(spoken("One", true)));
    assert_eq!(sink.pending, 0);
    assert_eq!(sink.played.len(), played);
}

#[test]
fn a_silent_runner_fails_after_the_stall_bound() {
    let start = Instant::now();
    let mut turn = Turn::new(start);
    let mut sink = FakeSink::default();
    let ms = Duration::from_millis(1);
    assert_eq!(
        turn.step(None, &mut sink, start + STALL - ms).unwrap(),
        None
    );
    let later = start + STALL - ms;
    turn.step(Some(&created("a")), &mut sink, later).unwrap();
    assert_eq!(
        turn.step(None, &mut sink, later + STALL - ms).unwrap(),
        None
    );
    let error = turn.step(None, &mut sink, later + STALL).unwrap_err();
    assert_eq!(
        error.to_string(),
        "The voice reply stopped making progress. Restart the conversation."
    );
}

#[test]
fn draining_counts_as_progress_but_a_stuck_speaker_does_not() {
    let start = Instant::now();
    let mut turn = Turn::new(start);
    let mut sink = FakeSink::default();
    run(
        &mut turn,
        &mut sink,
        &[
            created("a"),
            audio("a", &vec![1; 100_000]),
            done("a", "completed"),
        ],
        start,
    );
    let mut now = start;
    for _ in 0..3 {
        now += STALL - Duration::from_millis(1);
        sink.pending -= 1;
        assert_eq!(turn.step(None, &mut sink, now).unwrap(), None);
    }
    assert!(turn.step(None, &mut sink, now + STALL).is_err());
}

#[test]
fn failures_are_reported_in_fixed_words() {
    let now = Instant::now();
    let messages = [
        (
            PlaybackError::QueueFull,
            "The reply overflowed the 30-second playback queue.",
        ),
        (
            PlaybackError::Storage,
            "Cannot reserve memory for reply playback.",
        ),
        (
            PlaybackError::OutputUnavailable,
            "No Windows audio output is available. Check the output device and restart.",
        ),
        (
            PlaybackError::OutputLost,
            "The Windows audio output was lost. Check the output device and restart.",
        ),
    ];
    for (error, message) in messages {
        assert_eq!(playback(error).to_string(), message);
    }

    let mut sink = FakeSink {
        lost: true,
        ..FakeSink::default()
    };
    let lost = Turn::new(now).step(None, &mut sink, now).unwrap_err();
    assert_eq!(lost.to_string(), messages[3].1);

    let private = json!({"type":"error","error":{"message":"private-fixture"}});
    let error = Turn::new(now)
        .step(Some(&private), &mut instant(), now)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "The modular voice runner reported an error"
    );

    let mut turn = Turn::new(now);
    turn.step(Some(&created("a")), &mut instant(), now).unwrap();
    assert!(
        turn.step(Some(&done("a", "failed")), &mut instant(), now)
            .is_err()
    );
}

#[derive(Default)]
struct Script {
    events: VecDeque<Result<Value, &'static str>>,
    sent: Vec<Value>,
}

impl Runner for Script {
    fn read(&mut self) -> Result<Option<Value>> {
        match self.events.pop_front() {
            Some(Ok(event)) => Ok(Some(event)),
            Some(Err(message)) => Err(anyhow!(message)),
            None => Ok(None),
        }
    }

    fn send_event(&mut self, event: Value) -> Result<()> {
        self.sent.push(event);
        Ok(())
    }
}

#[test]
fn speak_sends_the_request_and_plays_the_reply() {
    let mut runner = Script::default();
    runner.events.extend(
        [
            json!({"type":"conversation.item.created","item":{"id":"question"}}),
            created("a"),
            transcript("a", "One"),
            audio("a", &[4; 3_000]),
            transcript("a", ", two."),
            done("a", "completed"),
        ]
        .map(Ok),
    );
    let mut sink = instant();
    let reply = speak(&mut runner, &mut sink, "Count to two.").unwrap();
    assert_eq!(reply, spoken("One, two.", false));
    assert_eq!(runner.sent, request("Count to two."));
    assert_eq!(sink.played, [4; 3_000]);
    assert_eq!(sink.writes, [2_400, 600]);

    let mut stopped = Script::default();
    stopped
        .events
        .extend([Ok(created("a")), Err("The T1 runner stopped.")]);
    let error = speak(&mut stopped, &mut instant(), "Count to two.").unwrap_err();
    assert_eq!(error.to_string(), "The T1 runner stopped.");
}

#[test]
fn audio_after_detected_speech_starts_at_its_first_sample() {
    let now = Instant::now();
    let mut turn = Turn::new(now);
    let mut sink = FakeSink::default();
    let late: Vec<i16> = (1..=3_000).collect();
    run(
        &mut turn,
        &mut sink,
        &[created("a"), audio("a", &vec![5; 10 * 24_000]), speech()],
        now,
    );
    let played = sink.played.len();
    run(
        &mut turn,
        &mut sink,
        &[created("b"), audio("b", &late), done("b", "completed")],
        now,
    );
    assert_eq!(sink.played[played..], late);
}

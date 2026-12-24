use super::queue::{AHEAD, CHUNK};
use super::*;
use crate::gaps::HEARD;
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

fn text(delta: &str) -> Option<Output> {
    Some(Output::Text(delta.into()))
}

fn spoken(text: &str, interrupted: bool) -> Spoken {
    Spoken {
        text: text.into(),
        interrupted,
    }
}

/// Feeds events one per step at the same instant and returns each step's output.
fn run(
    talk: &mut Conversation,
    sink: &mut FakeSink,
    events: &[Value],
    now: Instant,
) -> Vec<Option<Output>> {
    events
        .iter()
        .map(|event| talk.step(Some(event), sink, now).unwrap())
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
fn a_spoken_reply_plays_and_the_conversation_returns_to_idle() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = instant();
    let mut runner = Script::default();
    assert!(talk.idle(&sink).unwrap());
    talk.say(&mut runner, &sink, "Count to two.", now).unwrap();
    assert_eq!(runner.sent, request("Count to two."));
    // The request waits for its reply even before the runner creates it.
    let item = json!({"type":"conversation.item.created","item":{"id":"question"}});
    assert_eq!(run(&mut talk, &mut sink, &[item], now), [None]);
    assert!(!talk.idle(&sink).unwrap());

    let steps = run(
        &mut talk,
        &mut sink,
        &[
            created("a"),
            transcript("a", "One"),
            audio("a", &[1, -1, i16::MIN]),
            transcript("a", ", two."),
        ],
        now,
    );
    assert_eq!(steps, [None, text("One"), None, text(", two.")]);
    assert!(!talk.idle(&sink).unwrap());
    assert_eq!(
        run(&mut talk, &mut sink, &[done("a", "completed")], now),
        [None]
    );
    assert!(talk.idle(&sink).unwrap());
    assert_eq!(sink.played, [1, -1, i16::MIN]);
}

#[test]
fn playback_stays_five_seconds_ahead_in_short_writes() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let long: Vec<i16> = (0..12 * 24_000).map(|i| (i % 1_000) as i16).collect();
    run(
        &mut talk,
        &mut sink,
        &[created("a"), audio("a", &long)],
        now,
    );
    assert_eq!(sink.pending, AHEAD);
    assert!(sink.writes.iter().all(|&n| n <= CHUNK));
    let writes = sink.writes.len();
    assert_eq!(talk.step(None, &mut sink, now).unwrap(), None);
    assert_eq!(sink.writes.len(), writes);

    sink.pending -= 24_000;
    talk.step(None, &mut sink, now).unwrap();
    assert_eq!(sink.pending, AHEAD);
    assert_eq!(sink.played.len(), AHEAD + 24_000);

    run(&mut talk, &mut sink, &[done("a", "completed")], now);
    while sink.played.len() < long.len() {
        sink.pending = 0;
        talk.step(None, &mut sink, now).unwrap();
        assert!(!talk.idle(&sink).unwrap());
    }
    assert_eq!(sink.played, long);
    sink.pending = 0;
    assert!(talk.idle(&sink).unwrap());
}

#[test]
fn deltas_split_across_writes_play_in_order() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = instant();
    let parts: [Vec<i16>; 3] = [
        vec![i16::MIN, -1, 0, 1, i16::MAX],
        vec![7; 4_800],
        vec![-7; 2_401],
    ];
    let mut events = vec![created("a")];
    events.extend(parts.iter().map(|pcm| audio("a", pcm)));
    events.push(done("a", "completed"));
    run(&mut talk, &mut sink, &events, now);
    assert!(talk.idle(&sink).unwrap());
    assert_eq!(sink.played, parts.concat());
    assert_eq!(sink.writes, [5, 2_400, 2_400, 2_400, 1]);
}

#[test]
fn the_end_waits_for_queued_and_unqueued_audio() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    run(&mut talk, &mut sink, &[created("a")], now);
    talk.queue.push(vec![3; 6 * 24_000], None);
    // The end arrives while the speaker is empty and audio still waits here.
    run(&mut talk, &mut sink, &[done("a", "completed")], now);
    assert!(!talk.idle(&sink).unwrap());
    assert_eq!(sink.pending, AHEAD);
    sink.pending = 0;
    talk.step(None, &mut sink, now).unwrap();
    assert_eq!(sink.pending, 24_000);
    assert!(!talk.idle(&sink).unwrap());
    sink.pending = 1;
    talk.step(None, &mut sink, now).unwrap();
    assert!(!talk.idle(&sink).unwrap());
    sink.pending = 0;
    assert!(talk.idle(&sink).unwrap());
}

#[test]
fn every_created_reply_must_end_before_the_conversation_is_idle() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = instant();
    // An older reply's end creates nothing to wait for.
    run(&mut talk, &mut sink, &[done("b", "completed")], now);
    assert!(talk.idle(&sink).unwrap());
    for event in [created("a"), created("c"), done("c", "completed")] {
        talk.step(Some(&event), &mut sink, now).unwrap();
        assert!(!talk.idle(&sink).unwrap());
    }
    run(&mut talk, &mut sink, &[done("a", "completed")], now);
    assert!(talk.idle(&sink).unwrap());
}

#[test]
fn a_reply_the_host_did_not_request_still_plays() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let steps = run(
        &mut talk,
        &mut sink,
        &[
            created("r"),
            transcript("r", "Hello."),
            audio("r", &[2; 50]),
            done("r", "completed"),
        ],
        now,
    );
    assert_eq!(steps, [None, text("Hello."), None, None]);
    assert_eq!(sink.played, [2; 50]);
    assert!(!talk.idle(&sink).unwrap());
    sink.pending = 0;
    assert!(talk.idle(&sink).unwrap());
}

#[test]
fn detected_speech_drops_playback_and_mutes_the_rest_of_the_reply() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    run(
        &mut talk,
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
        &mut talk,
        &mut sink,
        &[speech(), transcript("a", ", two."), audio("a", &[9; 100])],
        now,
    );
    assert_eq!(steps, [Some(Output::Interrupted), None, None]);
    assert_eq!(sink.pending, 0);
    assert_eq!(sink.played.len(), played);
    // The talked-over reply stays open until the runner ends it.
    assert!(!talk.idle(&sink).unwrap());
    run(&mut talk, &mut sink, &[done("a", "cancelled")], now);
    assert!(talk.idle(&sink).unwrap());
}

#[test]
fn speech_after_the_end_interrupts_only_unplayed_audio() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let events = [
        created("a"),
        audio("a", &vec![6; 10 * 24_000]),
        done("a", "completed"),
    ];
    run(&mut talk, &mut sink, &events, now);
    assert_eq!(
        run(&mut talk, &mut sink, &[speech()], now),
        [Some(Output::Interrupted)]
    );
    assert_eq!(sink.played.len(), AHEAD);
    assert!(talk.idle(&sink).unwrap());

    // Speech that arrives just after the speaker drained cuts nothing off.
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let events = [created("a"), audio("a", &[6; 100]), done("a", "completed")];
    run(&mut talk, &mut sink, &events, now);
    sink.pending = 0;
    assert_eq!(run(&mut talk, &mut sink, &[speech()], now), [None]);
}

#[test]
fn audio_after_detected_speech_starts_at_its_first_sample() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let late: Vec<i16> = (1..=3_000).collect();
    run(
        &mut talk,
        &mut sink,
        &[created("a"), audio("a", &vec![5; 10 * 24_000]), speech()],
        now,
    );
    let played = sink.played.len();
    run(
        &mut talk,
        &mut sink,
        &[created("b"), audio("b", &late), done("b", "completed")],
        now,
    );
    assert_eq!(sink.played[played..], late);
}

#[test]
fn a_request_without_a_reply_fails_after_the_stall_bound() {
    let start = Instant::now();
    let mut talk = Conversation::new(start);
    let mut sink = FakeSink::default();
    let ms = Duration::from_millis(1);
    talk.say(&mut Script::default(), &sink, "Hello.", start)
        .unwrap();
    assert_eq!(
        talk.step(None, &mut sink, start + STALL - ms).unwrap(),
        None
    );
    let later = start + STALL - ms;
    talk.step(Some(&created("a")), &mut sink, later).unwrap();
    assert_eq!(
        talk.step(None, &mut sink, later + STALL - ms).unwrap(),
        None
    );
    let error = talk.step(None, &mut sink, later + STALL).unwrap_err();
    assert_eq!(
        error.to_string(),
        "The voice reply stopped making progress. Restart the conversation."
    );
}

#[test]
fn an_idle_conversation_never_stalls() {
    let start = Instant::now();
    let mut talk = Conversation::new(start);
    let mut sink = instant();
    let hour = Duration::from_secs(3_600);
    assert_eq!(talk.step(None, &mut sink, start + hour).unwrap(), None);
    // A reply that starts long after the last one gets a fresh bound.
    let later = start + 2 * hour;
    run(&mut talk, &mut sink, &[created("a")], later);
    let almost = later + STALL - Duration::from_millis(1);
    assert_eq!(talk.step(None, &mut sink, almost).unwrap(), None);
    assert!(talk.step(None, &mut sink, later + STALL).is_err());
}

#[test]
fn draining_counts_as_progress_but_a_stuck_speaker_does_not() {
    let start = Instant::now();
    let mut talk = Conversation::new(start);
    let mut sink = FakeSink::default();
    run(
        &mut talk,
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
        assert_eq!(talk.step(None, &mut sink, now).unwrap(), None);
    }
    assert!(talk.step(None, &mut sink, now + STALL).is_err());
}

#[test]
fn a_typed_turn_waits_until_the_conversation_is_idle() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let mut runner = Script::default();
    // A talked-over reply is still being generated.
    run(&mut talk, &mut sink, &[created("a"), speech()], now);
    let refused = talk.say(&mut runner, &sink, "Hello.", now).unwrap_err();
    assert_eq!(refused.to_string(), "Wait for the current reply to finish.");
    // Its end leaves audio of an unrequested reply playing.
    run(
        &mut talk,
        &mut sink,
        &[
            done("a", "cancelled"),
            created("b"),
            audio("b", &[1; 10]),
            done("b", "completed"),
        ],
        now,
    );
    assert!(talk.say(&mut runner, &sink, "Hello.", now).is_err());
    assert!(runner.sent.is_empty());
    sink.pending = 0;
    talk.say(&mut runner, &sink, "Hello.", now).unwrap();
    assert_eq!(runner.sent, request("Hello."));
    // A second request waits for the first reply.
    assert!(talk.say(&mut runner, &sink, "Hello.", now).is_err());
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
    let lost = Conversation::new(now)
        .step(None, &mut sink, now)
        .unwrap_err();
    assert_eq!(lost.to_string(), messages[3].1);

    let private = json!({"type":"error","error":{"message":"private-fixture"}});
    let error = Conversation::new(now)
        .step(Some(&private), &mut instant(), now)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "The modular voice runner reported an error"
    );

    let mut talk = Conversation::new(now);
    talk.step(Some(&created("a")), &mut instant(), now).unwrap();
    assert!(
        talk.step(Some(&done("a", "failed")), &mut instant(), now)
            .is_err()
    );
}

#[test]
fn speak_plays_typed_turns_on_one_conversation() {
    let mut runner = Script::default();
    let reply = |pcm: i16| {
        [
            json!({"type":"conversation.item.created","item":{"id":"question"}}),
            created("a"),
            transcript("a", "One"),
            audio("a", &[pcm; 3_000]),
            transcript("a", ", two."),
            done("a", "completed"),
        ]
        .map(Ok)
    };
    let mut talk = Conversation::new(Instant::now());
    let mut sink = instant();
    runner.events.extend(reply(4));
    let first = talk.speak(&mut runner, &mut sink, "Count to two.").unwrap();
    runner.events.extend(reply(-4));
    let second = talk.speak(&mut runner, &mut sink, "Again.").unwrap();
    assert_eq!(
        [first, second],
        [spoken("One, two.", false), spoken("One, two.", false)]
    );
    assert_eq!(
        runner.sent,
        [request("Count to two."), request("Again.")].concat()
    );
    assert_eq!(sink.played, [[4; 3_000], [-4; 3_000]].concat());
    assert_eq!(sink.writes, [2_400, 600, 2_400, 600]);

    runner.events.extend(
        [
            created("b"),
            audio("b", &vec![1; 10 * 24_000]),
            speech(),
            done("b", "cancelled"),
        ]
        .map(Ok),
    );
    let cut = Conversation::new(Instant::now())
        .speak(&mut runner, &mut instant(), "Hello.")
        .unwrap();
    assert_eq!(cut, spoken("", true));

    let mut stopped = Script::default();
    stopped
        .events
        .extend([Ok(created("a")), Err("The T1 runner stopped.")]);
    let error = Conversation::new(Instant::now())
        .speak(&mut stopped, &mut instant(), "Count to two.")
        .unwrap_err();
    assert_eq!(error.to_string(), "The T1 runner stopped.");
}

#[test]
fn speech_before_any_audio_interrupts_an_open_reply() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = instant();
    let steps = run(
        &mut talk,
        &mut sink,
        &[speech(), created("a"), speech(), audio("a", &[3; 10])],
        now,
    );
    assert_eq!(steps, [None, None, Some(Output::Interrupted), None]);
    assert!(sink.played.is_empty());
}

fn heard(transcript: &str) -> Value {
    json!({"type":"conversation.item.input_audio_transcription.completed",
        "item_id":"take","content_index":0,"transcript":transcript})
}

#[test]
fn a_recording_reports_what_was_heard_and_its_reply_plays_unrequested() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let pcm: Vec<i16> = (0..5_000).map(|i| i as i16).collect();
    let steps = run(
        &mut talk,
        &mut sink,
        &[
            heard(" Count to two. "),
            created("a"),
            transcript("a", "One"),
            audio("a", &pcm),
            done("a", "completed"),
        ],
        now,
    );
    assert_eq!(
        steps,
        [
            Some(Output::Heard("Count to two.".into())),
            None,
            text("One"),
            None,
            None
        ]
    );
    assert_eq!(sink.played, pcm);
    assert!(sink.writes.iter().all(|&n| n <= CHUNK));
    assert!(!talk.idle(&sink).unwrap());
    sink.pending = 0;
    assert!(talk.idle(&sink).unwrap());
}

#[test]
fn a_recording_without_words_or_a_reply_leaves_the_conversation_idle() {
    let start = Instant::now();
    let mut talk = Conversation::new(start);
    let mut sink = instant();
    let steps = run(&mut talk, &mut sink, &[heard(""), heard("   ")], start);
    assert_eq!(steps, [None, None]);
    assert!(talk.idle(&sink).unwrap());
    // Words heard without a reply never count as a stalled reply.
    run(&mut talk, &mut sink, &[heard("Hello.")], start);
    assert!(talk.idle(&sink).unwrap());
    let later = start + STALL + Duration::from_secs(1);
    assert_eq!(talk.step(None, &mut sink, later).unwrap(), None);
}

fn speech_in(item: &str) -> Value {
    json!({"type":"input_audio_buffer.speech_started","item_id":item})
}

fn failed(item: &str) -> Value {
    json!({"type":"conversation.item.input_audio_transcription.failed","item_id":item})
}

fn waits(talk: &mut Conversation, events: &[Value], now: Instant) -> bool {
    let mut sink = instant();
    run(talk, &mut sink, events, now);
    !talk.idle(&sink).unwrap()
}

#[test]
fn a_delivered_take_keeps_the_conversation_busy_until_its_reply_ends() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    talk.take_sent(now);
    assert!(waits(&mut talk, &[speech_in("take")], now));
    // The runner refuses a typed request while it prepares the reply.
    let mut runner = Script::default();
    assert!(talk.say(&mut runner, &instant(), "Hello.", now).is_err());
    assert!(runner.sent.is_empty());
    assert!(waits(&mut talk, &[heard("Count to two.")], now));
    assert!(waits(&mut talk, &[created("a")], now));
    assert!(!waits(&mut talk, &[done("a", "completed")], now));
}

#[test]
fn a_take_without_words_ends_the_wait_once_the_runner_says_so() {
    let now = Instant::now();
    for end in [heard(""), heard("  "), failed("take")] {
        let mut talk = Conversation::new(now);
        talk.take_sent(now);
        assert!(waits(&mut talk, &[speech_in("take")], now));
        assert!(!waits(&mut talk, &[end], now));
    }
}

#[test]
fn a_take_in_which_no_speech_is_found_is_waited_for_only_briefly() {
    let start = Instant::now();
    let mut talk = Conversation::new(start);
    let mut sink = instant();
    talk.take_sent(start);
    let almost = start + SPEECH_WAIT - Duration::from_millis(1);
    talk.step(None, &mut sink, almost).unwrap();
    assert!(!talk.idle(&sink).unwrap());
    talk.step(None, &mut sink, start + SPEECH_WAIT).unwrap();
    assert!(talk.idle(&sink).unwrap());
}

#[test]
fn a_take_with_speech_and_no_reply_never_ends_the_session() {
    let start = Instant::now();
    let mut talk = Conversation::new(start);
    let mut sink = instant();
    talk.take_sent(start);
    run(&mut talk, &mut sink, &[speech_in("take")], start);
    let almost = start + ANSWER_WAIT - Duration::from_millis(1);
    talk.step(None, &mut sink, almost).unwrap();
    assert!(!talk.idle(&sink).unwrap());
    talk.step(None, &mut sink, start + ANSWER_WAIT).unwrap();
    assert!(talk.idle(&sink).unwrap());
    talk.step(None, &mut sink, start + STALL).unwrap();
}

fn heard_in(item: &str, transcript: &str) -> Value {
    let mut event = heard(transcript);
    event["item_id"] = item.into();
    event
}

#[test]
fn every_take_without_a_turn_traces_one_reason() {
    let start = Instant::now();
    /// `None` delivers a take.
    type Steps = Vec<Option<Value>>;
    let run = |steps: Steps, wait: Duration| {
        crate::trace::traced(|| {
            let mut talk = Conversation::new(start);
            let mut sink = instant();
            for step in &steps {
                match step {
                    None => talk.take_sent(start),
                    event => drop(talk.step(event.as_ref(), &mut sink, start).unwrap()),
                }
            }
            for _ in 0..2 {
                talk.step(None, &mut sink, start + wait).unwrap();
            }
        })
    };
    let first = || Some(speech_in("first"));
    let take = || Some(speech_in("take"));
    let one = || Some(heard_in("first", "One."));
    let cases: [(Steps, Duration, &[&str]); 13] = [
        (vec![None], SPEECH_WAIT, &["NoSpeech"]),
        (vec![None], Duration::ZERO, &["Interrupted"]),
        (vec![None, take()], SPEECH_WAIT, &["Interrupted"]),
        (vec![None, take()], ANSWER_WAIT, &["NoTranscript"]),
        (
            vec![None, take(), Some(heard(" "))],
            ANSWER_WAIT,
            &["NoWords"],
        ),
        (
            vec![None, take(), Some(failed("take"))],
            ANSWER_WAIT,
            &["Failed"],
        ),
        (vec![None, first(), one()], SPEECH_WAIT, &[]),
        (vec![None, first(), one()], ANSWER_WAIT, &["NoReply"]),
        (
            vec![
                None,
                first(),
                one(),
                Some(json!({"type":"response.created","response":{"id":"r1"}})),
            ],
            ANSWER_WAIT,
            &[],
        ),
        (vec![None, None], SPEECH_WAIT, &["NoSpeech", "NoSpeech"]),
        // One of two takes had no speech.
        (
            vec![None, None, first(), one()],
            SPEECH_WAIT,
            &["NoSpeechOrJoined"],
        ),
        // Or the runner joined it to the other one.
        (
            vec![None, first(), None, one()],
            SPEECH_WAIT,
            &["NoSpeechOrJoined"],
        ),
        (
            vec![None, first(), None, take(), one()],
            SPEECH_WAIT,
            &["Interrupted"],
        ),
    ];
    for (steps, wait, reasons) in cases {
        let expected: Vec<_> = reasons
            .iter()
            .map(|reason| format!("hold.unheard reason={reason}"))
            .collect();
        assert_eq!(run(steps.clone(), wait), expected, "{steps:?}");
    }
}

#[test]
fn only_the_last_long_take_without_words_tells_the_person() {
    enum Step {
        Press,
        Take,
        Long,
        Event(Value),
    }
    use Step::*;
    let start = Instant::now();
    let long = |event: Value| vec![Press, Long, Event(speech_in("take")), Event(event)];
    let cases = [
        (vec![Press, Long], true),
        (vec![Press, Take], false),
        (long(heard(" ")), true),
        (long(failed("take")), true),
        (long(heard("One.")), false),
        (vec![Press, Long, Event(speech_in("take"))], true),
        (
            vec![Press, Take, Event(speech_in("take")), Event(heard(""))],
            false,
        ),
        // A newer press replaces it, before or after its speech was reported.
        (vec![Press, Long, Press], false),
        (
            vec![
                Press,
                Long,
                Event(speech_in("take")),
                Press,
                Event(heard("")),
            ],
            false,
        ),
        // The empty transcript is that of the earlier take, and the last one has words.
        (
            vec![
                Press,
                Long,
                Event(speech_in("first")),
                Press,
                Long,
                Event(heard_in("first", "")),
                Event(speech_in("take")),
                Event(heard("Two.")),
            ],
            false,
        ),
        // The words are those of the earlier take, and the last one has none.
        (
            vec![
                Press,
                Long,
                Event(speech_in("first")),
                Press,
                Long,
                Event(speech_in("take")),
                Event(heard_in("first", "One.")),
                Event(heard("")),
            ],
            true,
        ),
        // The runner may have joined the last take to the earlier one.
        (
            vec![
                Press,
                Long,
                Event(speech_in("first")),
                Press,
                Long,
                Event(heard_in("first", "One. Two.")),
            ],
            false,
        ),
    ];
    for (index, (steps, tells)) in cases.into_iter().enumerate() {
        let mut talk = Conversation::new(start);
        let mut sink = instant();
        for step in steps {
            match step {
                Press => drop(talk.press(&mut Script::default(), &mut sink).unwrap()),
                Take => talk.take_sent(start),
                Long => {
                    talk.take_sent(start);
                    talk.long_hold(None);
                }
                Event(event) => drop(talk.step(Some(&event), &mut sink, start).unwrap()),
            }
        }
        let mut told = Vec::new();
        for wait in [Duration::ZERO, SPEECH_WAIT, ANSWER_WAIT, ANSWER_WAIT * 2] {
            talk.step(None, &mut sink, start + wait).unwrap();
            told.extend(talk.notice());
        }
        let expected: &[&str] = if tells { &[NO_WORDS] } else { &[] };
        assert_eq!(told, expected, "{index}");
    }
}

#[test]
fn a_take_transcribed_after_the_next_one_began_is_answered_too() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    talk.take_sent(now);
    waits(&mut talk, &[speech_in("first")], now);
    talk.take_sent(now);
    let first = [
        speech_in("take"),
        heard_in("first", "One."),
        created("a"),
        done("a", "completed"),
    ];
    assert!(waits(&mut talk, &first, now));
    let second = [heard("Two."), created("b")];
    assert!(waits(&mut talk, &second, now));
    assert!(!waits(&mut talk, &[done("b", "completed")], now));
}

#[test]
fn two_takes_transcribed_before_either_reply_are_both_waited_for() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    talk.take_sent(now);
    let first = [
        speech_in("first"),
        speech_in("take"),
        heard_in("first", "One."),
        heard("Two."),
        created("a"),
        done("a", "completed"),
    ];
    assert!(waits(&mut talk, &first, now));
    let second = [created("b"), done("b", "completed")];
    assert!(!waits(&mut talk, &second, now));
}

#[test]
fn a_take_without_words_does_not_end_the_wait_for_an_earlier_reply() {
    let now = Instant::now();
    for end in [heard(""), failed("take")] {
        let mut talk = Conversation::new(now);
        talk.take_sent(now);
        talk.take_sent(now);
        let events = [
            speech_in("first"),
            speech_in("take"),
            heard_in("first", "One."),
            end,
        ];
        assert!(waits(&mut talk, &events, now));
        let reply = [created("a"), done("a", "completed")];
        assert!(!waits(&mut talk, &reply, now));
    }
}

#[test]
fn a_take_in_which_no_speech_is_found_keeps_the_wait_for_an_earlier_reply() {
    let start = Instant::now();
    let mut talk = Conversation::new(start);
    let mut sink = instant();
    talk.take_sent(start);
    run(&mut talk, &mut sink, &[speech_in("take")], start);
    talk.take_sent(start);
    let later = start + SPEECH_WAIT * 2;
    talk.step(None, &mut sink, later).unwrap();
    assert!(!talk.idle(&sink).unwrap());
    let reply = [heard("One."), created("a"), done("a", "completed")];
    assert!(!waits(&mut talk, &reply, later));
}

#[test]
fn a_cancelled_reply_takes_the_owed_ones_with_it() {
    let now = Instant::now();
    // A take still being transcribed is answered after the cancel.
    for (second, busy) in [(Some(heard("Two.")), false), (None, true)] {
        let mut talk = Conversation::new(now);
        talk.take_sent(now);
        let mut events = vec![
            speech_in("first"),
            speech_in("take"),
            heard_in("first", "One."),
        ];
        events.extend(second);
        events.extend([created("a"), done("a", "cancelled")]);
        assert_eq!(waits(&mut talk, &events, now), busy);
    }
}

#[test]
fn speech_cancels_the_replies_still_owed() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    talk.take_sent(now);
    let events = [
        speech_in("first"),
        heard_in("first", "One."),
        speech_in("take"),
        heard("Two."),
        created("b"),
        done("b", "completed"),
    ];
    assert!(!waits(&mut talk, &events, now));
}

#[test]
fn each_runner_event_renews_the_wait_for_an_owed_reply() {
    let start = Instant::now();
    let mut talk = Conversation::new(start);
    let mut sink = instant();
    talk.take_sent(start);
    run(&mut talk, &mut sink, &[speech_in("take")], start);
    let words = start + ANSWER_WAIT - Duration::from_millis(1);
    run(&mut talk, &mut sink, &[heard("One.")], words);
    let almost = words + ANSWER_WAIT - Duration::from_millis(1);
    talk.step(None, &mut sink, almost).unwrap();
    assert!(!talk.idle(&sink).unwrap());
    talk.step(None, &mut sink, words + ANSWER_WAIT).unwrap();
    assert!(talk.idle(&sink).unwrap());
}

#[test]
fn speech_reported_after_the_short_wait_still_counts() {
    let start = Instant::now();
    let mut talk = Conversation::new(start);
    let mut sink = instant();
    talk.take_sent(start);
    let late = start + SPEECH_WAIT;
    talk.step(None, &mut sink, late).unwrap();
    assert!(talk.idle(&sink).unwrap());
    assert!(waits(&mut talk, &[speech_in("take")], late));
}

#[test]
fn takes_without_speech_in_quick_succession_never_stall_the_session() {
    let start = Instant::now();
    let mut talk = Conversation::new(start);
    let mut sink = instant();
    for i in 0..40 {
        let now = start + Duration::from_secs(4) * i;
        talk.step(None, &mut sink, now).unwrap();
        talk.take_sent(now);
    }
}

#[test]
fn the_late_reply_to_a_typed_turn_does_not_end_the_wait_for_a_take() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut runner = Script::default();
    talk.say(&mut runner, &instant(), "Hello.", now).unwrap();
    talk.take_sent(now);
    let typed = [
        speech_in("take"),
        heard("Two."),
        created("a"),
        done("a", "completed"),
    ];
    assert!(waits(&mut talk, &typed, now));
    let answer = [created("b"), done("b", "completed")];
    assert!(!waits(&mut talk, &answer, now));
}

#[test]
fn speech_heard_during_a_reply_does_not_mute_it() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = instant();
    let steps = run(
        &mut talk,
        &mut sink,
        &[
            created("a"),
            transcript("a", "One"),
            heard("Stop."),
            transcript("a", ", two."),
            audio("a", &[4; 10]),
            done("a", "completed"),
        ],
        now,
    );
    assert_eq!(
        steps,
        [
            None,
            text("One"),
            Some(Output::Heard("Stop.".into())),
            text(", two."),
            None,
            None
        ]
    );
    assert_eq!(sink.played, [4; 10]);
}

fn cancels(sent: &[Value]) -> usize {
    sent.iter()
        .filter(|event| **event == json!({"type":"response.cancel"}))
        .count()
}

/// Polls every scripted event and returns the outputs.
fn drain(talk: &mut Conversation, runner: &mut Script, sink: &mut FakeSink) -> Vec<Output> {
    let now = Instant::now();
    let mut outputs = Vec::new();
    while !runner.events.is_empty() {
        outputs.extend(talk.poll(runner, sink, now).unwrap());
    }
    outputs
}

#[test]
fn a_press_cancels_a_generating_reply_once_and_drops_its_speech() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let mut runner = Script::default();
    run(
        &mut talk,
        &mut sink,
        &[
            created("a"),
            audio("a", &vec![5; 10 * 24_000]),
            transcript("a", "One"),
        ],
        now,
    );
    let played = sink.played.len();
    assert!(talk.press(&mut runner, &mut sink).unwrap());
    assert_eq!(runner.sent, [json!({"type":"response.cancel"})]);
    assert_eq!(sink.pending, 0);
    // Late output of the cancelled reply is dropped. A second press cuts nothing.
    runner
        .events
        .extend([transcript("a", ", two."), audio("a", &[9; 10])].map(Ok));
    assert!(drain(&mut talk, &mut runner, &mut sink).is_empty());
    assert!(!talk.press(&mut runner, &mut sink).unwrap());
    assert_eq!(cancels(&runner.sent), 1);
    talk.release();
    runner.events.push_back(Ok(done("a", "cancelled")));
    drain(&mut talk, &mut runner, &mut sink);
    assert_eq!(sink.played.len(), played);
    assert!(talk.idle(&sink).unwrap());
}

#[test]
fn a_press_after_the_end_only_drops_queued_speech() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let mut runner = Script::default();
    // Nothing plays and nothing is known to run: the press cuts nothing.
    assert!(!talk.press(&mut runner, &mut sink).unwrap());
    talk.release();
    run(
        &mut talk,
        &mut sink,
        &[
            created("a"),
            audio("a", &vec![5; 10 * 24_000]),
            done("a", "completed"),
        ],
        now,
    );
    assert!(talk.press(&mut runner, &mut sink).unwrap());
    talk.release();
    assert!(runner.sent.is_empty());
    assert!(talk.idle(&sink).unwrap());
    assert_eq!(sink.played.len(), AHEAD);
}

#[test]
fn a_reply_created_while_the_key_is_held_is_cancelled_once() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = instant();
    let mut runner = Script::default();
    talk.press(&mut runner, &mut sink).unwrap();
    runner.events.extend(
        [
            created("b"),
            transcript("b", "Old."),
            audio("b", &[9; 10]),
            done("b", "cancelled"),
        ]
        .map(Ok),
    );
    assert!(drain(&mut talk, &mut runner, &mut sink).is_empty());
    assert_eq!(runner.sent, [json!({"type":"response.cancel"})]);
    assert!(sink.played.is_empty());
    assert!(talk.idle(&sink).unwrap());
    // After the release, the answer to the recording plays.
    talk.release();
    runner.events.extend(
        [
            created("c"),
            transcript("c", "New."),
            audio("c", &[1; 10]),
            done("c", "completed"),
        ]
        .map(Ok),
    );
    assert_eq!(
        drain(&mut talk, &mut runner, &mut sink),
        [Output::Text("New.".into())]
    );
    assert_eq!(cancels(&runner.sent), 1);
    assert_eq!(sink.played, [1; 10]);
}

#[test]
fn a_press_supersedes_the_late_reply_to_a_typed_turn() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = instant();
    let mut runner = Script::default();
    talk.say(&mut runner, &sink, "Hello.", now).unwrap();
    // No reply is known yet, so the press sends nothing and cuts nothing.
    assert!(!talk.press(&mut runner, &mut sink).unwrap());
    talk.release();
    assert_eq!(cancels(&runner.sent), 0);
    runner
        .events
        .extend([created("a"), audio("a", &[9; 10]), done("a", "cancelled")].map(Ok));
    assert!(drain(&mut talk, &mut runner, &mut sink).is_empty());
    assert_eq!(cancels(&runner.sent), 1);
    assert!(sink.played.is_empty());
    assert!(talk.idle(&sink).unwrap());
    // Only that reply was superseded.
    runner
        .events
        .extend([created("b"), audio("b", &[1; 10]), done("b", "completed")].map(Ok));
    drain(&mut talk, &mut runner, &mut sink);
    assert_eq!(cancels(&runner.sent), 1);
    assert_eq!(sink.played, [1; 10]);
}

#[test]
fn a_superseded_reply_created_while_held_is_cancelled_once() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = instant();
    let mut runner = Script::default();
    talk.say(&mut runner, &sink, "Hello.", now).unwrap();
    talk.press(&mut runner, &mut sink).unwrap();
    runner
        .events
        .extend([created("a"), audio("a", &[9; 10]), done("a", "cancelled")].map(Ok));
    drain(&mut talk, &mut runner, &mut sink);
    assert_eq!(cancels(&runner.sent), 1);
    assert!(sink.played.is_empty());
}

#[test]
fn a_press_cuts_a_reply_that_has_not_spoken_yet() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let mut runner = Script::default();
    run(&mut talk, &mut sink, &[created("a")], now);
    assert!(talk.press(&mut runner, &mut sink).unwrap());
    assert_eq!(cancels(&runner.sent), 1);
}

#[test]
fn a_press_cuts_speech_not_yet_handed_to_a_drained_speaker() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let mut runner = Script::default();
    run(
        &mut talk,
        &mut sink,
        &[
            created("a"),
            audio("a", &vec![5; 10 * 24_000]),
            done("a", "completed"),
        ],
        now,
    );
    // The speaker played what it had before the next refill.
    sink.pending = 0;
    assert!(talk.press(&mut runner, &mut sink).unwrap());
    assert!(runner.sent.is_empty());
    assert!(talk.idle(&sink).unwrap());
}

#[test]
fn a_press_cuts_speech_the_speaker_still_holds() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let mut runner = Script::default();
    run(
        &mut talk,
        &mut sink,
        &[created("a"), audio("a", &[5; 100]), done("a", "completed")],
        now,
    );
    assert_eq!(sink.pending, 100);
    assert!(talk.press(&mut runner, &mut sink).unwrap());
    assert!(runner.sent.is_empty());
    assert_eq!(sink.pending, 0);
}

#[test]
fn the_speaker_of_the_app_reports_every_reply_that_played_however_it_ended() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    // The app keeps its speaker in an `Option`, which passes on each call by hand.
    let mut sink = Some(FakeSink::default());
    let step = |talk: &mut Conversation, sink: &mut Option<FakeSink>, event: Value| {
        talk.step(Some(&event), sink, now).unwrap();
    };
    // Plays what is queued, then stays dry.
    let play = |sink: &mut Option<FakeSink>, dry_ms: usize| {
        let sink = sink.as_mut().unwrap();
        sink.meter
            .played(std::mem::take(&mut sink.pending), dry_ms * 24);
    };
    let lines = crate::trace::traced(|| {
        for status in ["completed", "incomplete", "cancelled"] {
            step(&mut talk, &mut sink, created("a"));
            step(&mut talk, &mut sink, audio("a", &[1; 2_880]));
            play(&mut sink, 50);
            step(&mut talk, &mut sink, audio("a", &[1; 2_400]));
            step(&mut talk, &mut sink, done("a", status));
            assert!(!talk.idle(&sink).unwrap(), "unplayed audio is not idle");
            play(&mut sink, 500);
            assert!(talk.idle(&sink).unwrap());
            talk.step(None, &mut sink, now).unwrap();
        }
        // The key stops the reply, and its end comes later.
        step(&mut talk, &mut sink, created("a"));
        step(&mut talk, &mut sink, audio("a", &[1; 4_800]));
        sink.as_mut().unwrap().pending -= 2_400;
        sink.as_mut().unwrap().meter.played(2_400, 0);
        talk.press(&mut Script::default(), &mut sink).unwrap();
        talk.release();
        step(&mut talk, &mut sink, audio("a", &[1; 2_400]));
        step(&mut talk, &mut sink, done("a", "cancelled"));
        play(&mut sink, 500);
        // The end of a reply waits behind its audio, and the next reply behind that.
        for id in ["b", "c"] {
            step(&mut talk, &mut sink, created(id));
            step(&mut talk, &mut sink, audio(id, &vec![1; AHEAD]));
            step(&mut talk, &mut sink, done(id, "completed"));
        }
        for _ in 0..2 {
            play(&mut sink, 0);
            talk.step(None, &mut sink, now).unwrap();
        }
        talk.step(None, &mut sink, now).unwrap();
    });
    let expected = [
        "gaps=1 gap_ms=50 longest_ms=50 low_ms=0",
        "gaps=1 gap_ms=50 longest_ms=50 low_ms=0",
        "gaps=1 gap_ms=50 longest_ms=50 low_ms=0",
        "gaps=0 gap_ms=0 longest_ms=0 low_ms=200",
        "gaps=0 gap_ms=0 longest_ms=0 low_ms=5000",
        "gaps=0 gap_ms=0 longest_ms=0 low_ms=5000",
    ]
    .map(|line| ["playback.first ".into(), format!("playback.reply {line}")])
    .concat();
    assert_eq!(lines, expected);
}

#[test]
fn an_end_marker_is_no_unplayed_audio() {
    let mut queue = Queue::default();
    let mut sink = FakeSink::default();
    queue.finish();
    assert!(queue.idle(&sink).unwrap());
    assert!(queue.clear(&mut sink).unwrap().is_empty());
}

#[test]
fn a_reply_waits_for_a_reserve_its_end_or_half_a_second_without_speech() {
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut talk = Conversation::new(start);
    let mut sink = FakeSink::default();
    run(&mut talk, &mut sink, &[created("a")], start);
    let speech = |talk: &mut Conversation, sink: &mut FakeSink, count, ms| {
        run(talk, sink, &[audio("a", &vec![1; count])], at(ms));
        sink.pending
    };
    assert_eq!(speech(&mut talk, &mut sink, 2_879, 0), 0);
    assert!(!talk.idle(&sink).unwrap(), "held speech is not idle");
    assert_eq!(speech(&mut talk, &mut sink, 1, 10), 2_880);
    // It goes on without a reserve until the speaker runs dry.
    sink.pending = 1;
    assert_eq!(speech(&mut talk, &mut sink, 10, 20), 11);
    sink.pending = 0;
    assert_eq!(speech(&mut talk, &mut sink, 100, 30), 0);
    assert_eq!(speech(&mut talk, &mut sink, 100, 500), 0);
    talk.step(None, &mut sink, at(999)).unwrap();
    assert_eq!(sink.pending, 0);
    talk.step(None, &mut sink, at(1_000)).unwrap();
    assert_eq!(sink.pending, 200);
    // A key press drops held speech.
    sink.pending = 0;
    assert_eq!(speech(&mut talk, &mut sink, 100, 1_100), 0);
    assert!(talk.press(&mut Script::default(), &mut sink).unwrap());
    talk.release();
    run(&mut talk, &mut sink, &[done("a", "cancelled")], at(1_110));
    assert!(talk.idle(&sink).unwrap());
    // A short reply is held only until its end, however long the last one waited.
    let events = [created("b"), audio("b", &[2; 100])];
    run(&mut talk, &mut sink, &events, at(1_700));
    assert_eq!(sink.pending, 0);
    run(&mut talk, &mut sink, &[done("b", "completed")], at(1_700));
    assert_eq!(sink.pending, 100);
}

/// Reply speech that belongs to a conversation item, as the runner sends it.
fn said(id: &str, item: &str, samples: usize) -> Value {
    let mut event = audio(id, &vec![1; samples]);
    event["item_id"] = json!(item);
    event
}

/// What tells the runner how much of an item was heard.
fn cut_at(item: &str, ms: usize) -> Value {
    json!({"type":"conversation.item.truncate","event_id":HEARD,"item_id":item,
        "content_index":0,"audio_end_ms":ms})
}

#[test]
fn a_press_tells_the_runner_what_was_heard_after_any_cancel() {
    let now = Instant::now();
    const MS: usize = 24;
    // The speech of each item, how much of all of it plays before the press, and what was heard
    // of the items that did not play whole.
    type Case<'a> = (&'a [(&'a str, usize)], usize, &'a [(&'a str, usize)]);
    let cases: &[Case] = &[
        (&[("a", 2_000)], 700, &[("a", 700)]),
        (&[("a", 2_000)], 0, &[("a", 0)]),
        (&[("a", 2_000)], 2_000, &[]),
        // Too short to start before more of it comes.
        (&[("a", 100)], 0, &[("a", 0)]),
        // Two items of one reply.
        (&[("a", 1_000), ("b", 1_000)], 400, &[("a", 400), ("b", 0)]),
        (&[("a", 1_000), ("b", 1_000)], 1_500, &[("b", 500)]),
        // The speaker has no room for the last two seconds.
        (&[("a", 7_000)], 1_000, &[("a", 1_000)]),
        (&[], 0, &[]),
    ];
    for (speech, plays, expected) in cases {
        for ended in [false, true] {
            let mut talk = Conversation::new(now);
            let mut sink = FakeSink::default();
            let mut runner = Script::default();
            // An older reply that played whole.
            let old = [
                created("r0"),
                said("r0", "old", 4_800),
                done("r0", "completed"),
            ];
            run(&mut talk, &mut sink, &old, now);
            sink.pending = 0;
            run(&mut talk, &mut sink, &[created("r1")], now);
            for (item, ms) in *speech {
                run(&mut talk, &mut sink, &[said("r1", item, ms * MS)], now);
            }
            if ended {
                run(&mut talk, &mut sink, &[done("r1", "completed")], now);
            }
            sink.pending -= plays * MS;
            talk.press(&mut runner, &mut sink).unwrap();
            let cancel = (!ended).then(Reply::cancel_event);
            let positions = expected.iter().map(|(item, ms)| cut_at(item, *ms));
            let expected: Vec<_> = cancel.into_iter().chain(positions).collect();
            assert_eq!(runner.sent, expected, "{speech:?} {ended}");

            // Late speech of that reply is not heard, and the next one starts anew.
            talk.release();
            let late = [said("r1", "a", 2_400), done("r1", "cancelled")];
            run(&mut talk, &mut sink, &late[usize::from(ended)..], now);
            run(
                &mut talk,
                &mut sink,
                &[created("r2"), said("r2", "c", 4_800)],
                now,
            );
            sink.pending -= 2_400;
            runner.sent.clear();
            talk.press(&mut runner, &mut sink).unwrap();
            assert_eq!(runner.sent, [Reply::cancel_event(), cut_at("c", 100)]);
        }
    }
}

#[test]
fn speech_that_the_runner_heard_itself_tells_it_what_was_heard() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = FakeSink::default();
    let mut runner = Script::default();
    run(
        &mut talk,
        &mut sink,
        &[created("r1"), said("r1", "a", 4_800)],
        now,
    );
    sink.pending -= 2_400;
    // The runner may refuse the position, and the conversation goes on.
    let refused = json!({"type":"error","error":{"event_id":HEARD,"message":"No such item."}});
    runner.events = [speech(), refused].map(Ok).into();
    let output = talk.poll(&mut runner, &mut sink, now).unwrap();
    assert_eq!(output, Some(Output::Interrupted));
    // It has cancelled the reply itself.
    assert_eq!(runner.sent, [cut_at("a", 100)]);
    assert_eq!(talk.poll(&mut runner, &mut sink, now).unwrap(), None);
    assert_eq!(runner.sent.len(), 1, "it is told once");
}

#[test]
fn without_an_output_device_no_position_is_sent() {
    let now = Instant::now();
    let mut talk = Conversation::new(now);
    let mut sink = None::<FakeSink>;
    let mut runner = Script::default();
    // The second piece waits for more speech, so it is still here.
    let events = [created("r1"), said("r1", "a", 4_800), said("r1", "a", 240)];
    for event in events {
        talk.step(Some(&event), &mut sink, now).unwrap();
    }
    assert!(!talk.idle(&sink).unwrap());
    talk.press(&mut runner, &mut sink).unwrap();
    assert_eq!(runner.sent, [Reply::cancel_event()]);
}

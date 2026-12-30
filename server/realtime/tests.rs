use super::*;
use crate::http::websocket::leave_socket;
use base64::{Engine, engine::general_purpose::STANDARD};
use boubou_runtime::{
    activity::{Activity, Source},
    models::catalog,
    realtime::{
        Command, InvalidInput,
        test_support::{Controller, Decoded, Job, ResultPart, Work, controlled},
    },
};
use serde_json::{Value, json};
use std::{
    io::{self, ErrorKind},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::mpsc::{self, Receiver},
};
use tungstenite::protocol::Role;

const WAIT: Duration = Duration::from_secs(5);

type Client = WebSocket<TcpStream>;

fn page<S: Read + Write>(stream: S) -> WebSocket<S> {
    WebSocket::from_raw_socket(stream, Role::Server, Some(limits()))
}

#[test]
fn startup_answers_pings_and_bounds_both_count_and_payload() -> Result<()> {
    for (messages, size) in [(MAX_EARLY + 1, 0), (2, MAX_MESSAGE / 2 + 1)] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let near = TcpStream::connect(listener.local_addr()?)?;
        near.set_read_timeout(Some(WAIT))?;
        let mut client = WebSocket::from_raw_socket(near, Role::Client, None);
        let far = listener.accept()?.0;
        far.set_nonblocking(true)?;
        let mut page = page(far);
        client.send(Message::Ping(b"ready".to_vec().into()))?;
        for _ in 0..messages {
            client.send(Message::Text("a".repeat(size).into()))?;
        }
        let mut early = VecDeque::new();
        let until = Instant::now() + WAIT;
        let result = preparing(&mut page, &mut early, &AtomicBool::new(false), || {
            Instant::now() > until
        });
        assert_eq!(result, Err(Some(CloseCode::Size)));
        assert_eq!(early.len(), messages - 1);
        assert_eq!(client.read()?, Message::Pong(b"ready".to_vec().into()));
    }
    Ok(())
}

fn sockets() -> (Client, TcpStream) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    near.set_read_timeout(Some(WAIT)).unwrap();
    let far = listener.accept().unwrap().0;
    far.set_nonblocking(true).unwrap();
    (WebSocket::from_raw_socket(near, Role::Client, None), far)
}

fn operation(activity: &Activity) -> Operation {
    activity.admit(Source::Realtime, None).unwrap()
}

/// Runs `visit` as the client of an exchange that sends what `next` returns. Returns the close
/// code, and what the session was asked meanwhile.
fn conversation(
    next: impl FnMut(bool) -> Result<Option<Event>> + Send,
    visit: impl FnOnce(&mut Client, &Receiver<Input>, &AtomicBool),
) -> Option<CloseCode> {
    let (mut client, far) = sockets();
    let closing = AtomicBool::new(false);
    let (asked, inputs) = mpsc::channel();
    thread::scope(|scope| {
        let closing = &closing;
        let serving = scope.spawn(move || {
            let socket = far.try_clone().unwrap();
            let mut page = page(far);
            let accept = |input| asked.send(input).map_err(anyhow::Error::new);
            let code = exchange(
                &mut page,
                VecDeque::new(),
                true,
                closing,
                &operation(&Activity::default()),
                accept,
                next,
            );
            if let Some(code) = code {
                let _ = leave_socket(&mut page, &socket, code);
            }
            code
        });
        visit(&mut client, &inputs, closing);
        drop(client);
        serving.join().unwrap()
    })
}

fn say(client: &mut Client, text: &str) {
    client.send(Message::Text(text.to_owned().into())).unwrap();
}

fn hear(client: &mut Client) -> Value {
    serde_json::from_str(client.read().unwrap().to_text().unwrap()).unwrap()
}

fn closed(client: &mut Client) -> CloseCode {
    match client.read().unwrap() {
        Message::Close(Some(frame)) => frame.code,
        other => panic!("Expected a close, got {other:?}"),
    }
}

#[test]
fn duplicate_item_fields_report_an_ordered_refusal_to_the_session() {
    let line = r#"{"type":"conversation.item.create","event_id":"a","item":{"type":"message","role":"user","content":[{"text":"one","text":"two"}]}}"#;
    let input = parse(line, true).unwrap();
    assert_eq!(input.request.as_deref(), Some("a"));
    assert!(
        matches!(input.command, Command::Invalid{input: InvalidInput::User,field} if field=="item.content.0.text")
    );
}

#[test]
fn rejected_tool_members_are_not_failed_questions() {
    for kind in ["function_exchange", "function_call", "function_call_output"] {
        let sent = json!({"type":"conversation.item.create","item":{"type":kind}});
        assert!(parse(&sent.to_string(), true).is_err());
    }
}

#[test]
fn an_unavailable_audio_input_keeps_only_the_event_identity() {
    let sent = r#"{"type":"input_audio_buffer.append","event_id":"part","audio":"AAA="}"#;
    let input = parse(sent, false).unwrap();
    assert_eq!(input.request.as_deref(), Some("part"));
    assert!(
        matches!(input.command,Command::Invalid{input: InvalidInput::Append,field} if field=="stt")
    );
}

#[test]
fn malformed_audio_is_an_ordered_refusal_without_samples() {
    for (sent, param) in [
        (r#"{"type":"input_audio_buffer.append"}"#, "audio"),
        (
            r#"{"type":"input_audio_buffer.append","audio":"A"}"#,
            "audio",
        ),
        (
            r#"{"type":"input_audio_buffer.append","audio":"AQD+"}"#,
            "audio",
        ),
        (
            r#"{"type":"input_audio_buffer.append","audio":"AQE=","audio":"AQE="}"#,
            "audio",
        ),
        (
            r#"{"type":"input_audio_buffer.commit","event_id":"id","event_id":"two"}"#,
            "event_id",
        ),
        (
            r#"{"type":"input_audio_buffer.commit","type":"response.cancel"}"#,
            "type",
        ),
    ] {
        let Command::Invalid {
            input: source,
            field,
        } = parse(sent, true).unwrap().command
        else {
            panic!("{sent}")
        };
        assert_eq!(field, param);
        assert!(matches!(
            source,
            InvalidInput::Append | InvalidInput::Commit
        ));
    }
}

#[test]
fn malformed_fragments_keep_the_first_target() {
    for (fields, line) in [
        (r#"append","response_id":"r1""#, Some("r1")),
        (r#"append","response_id":"r1","text":1"#, Some("r1")),
        (r#"end","response_id":"r1","text":"lost""#, Some("r1")),
        (r#"append","text":"lost""#, None),
        (r#"end""#, None),
        (r#"end","response_id":"r1","response_id":"r2""#, Some("r1")),
        (
            r#"append","text":"a","text":"b","response_id":"r1","response_id":"r2""#,
            Some("r1"),
        ),
    ] {
        let sent = format!(r#"{{"type":"response.say.{fields}}}"#);
        let Command::Invalid {
            input: InvalidInput::Say(target),
            ..
        } = parse(&sent, false).unwrap().command
        else {
            panic!("{sent}")
        };
        assert_eq!(target.as_deref(), line, "{sent}");
    }
}

fn audio(pcm: Vec<i16>) -> Event {
    Event {
        request: None,
        kind: Output::Audio {
            response_id: "r".into(),
            item_id: "i".into(),
            rate: 24000,
            pcm,
        },
    }
}

#[test]
fn a_combined_speech_heading_streams_in_order_across_utf8_boundaries() {
    let text = "\t".repeat(MAX_UNSENT / 8 - 1) + "🌍" + &"\t".repeat(3 * MAX_UNSENT / 8 - 4);
    let kind = Output::Delta {
        response_id: "r".into(),
        item_id: "i".into(),
        audio: true,
        text: text.clone(),
    };
    let mut messages = VecDeque::new();
    encode(
        Event {
            request: None,
            kind,
        },
        &mut messages,
    );
    let mut received = String::new();
    for frame in messages {
        assert!(frame.len() + 10 <= MAX_UNSENT);
        let part: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(part["type"], "response.output_audio_transcript.delta");
        received.push_str(part["delta"].as_str().unwrap());
    }
    assert_eq!(received, text);
}

#[test]
fn a_wire_error_cannot_split_a_session_event() {
    let (start, go) = mpsc::channel();
    let (sent, written) = mpsc::channel();
    let mut event = Some(Event {
        request: None,
        kind: Output::Announced {
            response_id: "r".into(),
            item_id: "i".into(),
            audio: false,
        },
    });
    conversation(
        move |ready| {
            if ready && event.is_some() {
                start.send(()).unwrap();
                written.recv_timeout(WAIT).unwrap();
                return Ok(event.take());
            }
            Ok(None)
        },
        |client, _, _| {
            go.recv_timeout(WAIT).unwrap();
            say(client, "invalid");
            sent.send(()).unwrap();
            for kind in [
                "response.output_item.added",
                "response.content_part.added",
                "error",
            ] {
                assert_eq!(hear(client)["type"], kind);
            }
        },
    );
}

#[test]
fn audio_is_base64_only_on_the_wire_and_invalid_options_are_refused() {
    let mut event = Some(audio(vec![1, -2]));
    let code = conversation(
        move |ready| Ok(if ready { event.take() } else { None }),
        |client, inputs, closing| {
            let chunk = hear(client);
            assert_eq!(chunk["type"], "response.output_audio.delta");
            assert_eq!(chunk["item_id"], "i");
            assert_eq!(chunk["sample_rate_hz"], 24000);
            assert_eq!(chunk["delta"], "AQD+/w==");
            for (sent, param) in [
                ("no JSON", "type"),
                (
                    r#"{"type":"response.cancel","request_id":"a","response_id":"b"}"#,
                    "response_id",
                ),
                (
                    r#"{"type":"response.cancel","request_id":null}"#,
                    "request_id",
                ),
                (
                    r#"{"type":"response.cancel","response_id":""}"#,
                    "response_id",
                ),
                (r#"{"type":"response.cancel","stopped":"yes"}"#, "stopped"),
                (
                    r#"{"type":"session.update","session":{"stop_note":true}}"#,
                    "session.stop_note",
                ),
                (
                    r#"{"type":"response.create","response":{"stop_note":"once"}}"#,
                    "response.stop_note",
                ),
                (
                    r#"{"type":"conversation.item.truncate","item_id":"a","content_index":1,"audio_end_ms":0}"#,
                    "content_index",
                ),
                ("[]", "type"),
                (
                    r#"{"type":"session.update","session":{"context_budget":{"total_tokens":512,"total_tokens":4096}}}"#,
                    "session.context_budget.total_tokens",
                ),
                (
                    r#"{"type":"response.create","event_id":"mine","response":null}"#,
                    "type",
                ),
                (
                    r#"{"type":"response.create","event_id":"mine","session":{"tool_choice":"none"}}"#,
                    "session",
                ),
                (
                    r#"{"type":"response.create","tool_choice":"none"}"#,
                    "tool_choice",
                ),
                (
                    r#"{"type":"session.update","session":{"instructions":"new"},"tts_backend":"bad"}"#,
                    "tts_backend",
                ),
                (
                    r#"{"type":"session.update","event_id":"mine","session":{"temperature":1,"temperature":0}}"#,
                    "session.temperature",
                ),
                (
                    r#"{"type":"session.update","event_id":"mine","session":{"audio":{"output":{"voice":"bad","vo\u0069ce":"alba"}}}}"#,
                    "session.audio.output.voice",
                ),
                (
                    r#"{"type":"session.update","session":{"audio":{"input":{"turn_detection":{"create_response":false,"create_response":true}}}}}"#,
                    "session.audio.input.turn_detection.create_response",
                ),
                (
                    r#"{"type":"response.create","response":{"tools":[{"name":"look","name":"edit"}]}}"#,
                    "response.tools.0.name",
                ),
                (r#"{"type":1,"event_id":"mine"}"#, "type"),
            ] {
                say(client, sent);
                let reply = hear(client);
                assert_eq!(reply["type"], "error", "{sent}");
                assert_eq!(reply["error"]["param"], param, "{sent}");
                let id = if sent.contains("mine") {
                    json!("mine")
                } else {
                    Value::Null
                };
                assert_eq!(reply["error"]["event_id"], id);
            }
            client.send(Message::Binary(b"{}".to_vec().into())).unwrap();
            assert_eq!(hear(client)["type"], "error");
            say(
                client,
                r#"{"type":"input_audio_buffer.append","audio":"AQD+/w=="}"#,
            );
            say(client, r#"{"type":"input_audio_buffer.commit"}"#);
            assert!(
                matches!(inputs.recv_timeout(WAIT).unwrap().command, Command::Append(samples) if samples==[1,-2])
            );
            assert!(matches!(
                inputs.recv_timeout(WAIT).unwrap().command,
                Command::Commit { after: None }
            ));
            let here = b"here".to_vec();
            client.send(Message::Ping(here.clone().into())).unwrap();
            assert_eq!(client.read().unwrap(), Message::Pong(here.into()));
            closing.store(true, Ordering::SeqCst);
            assert_eq!(closed(client), CloseCode::Away);
        },
    );
    assert_eq!(code, Some(CloseCode::Away));
}

#[test]
fn a_conversation_ends_with_its_client_its_session_or_an_oversized_event() {
    let code = conversation(
        |_| Ok(None),
        |client, _, _| {
            client.close(None).unwrap();
            assert!(matches!(client.read().unwrap(), Message::Close(_)));
        },
    );
    assert_eq!(code, None);

    let code = conversation(
        |_| Err(anyhow::anyhow!("The session failed")),
        |client, _, _| assert_eq!(closed(client), CloseCode::Error),
    );
    assert_eq!(code, Some(CloseCode::Error));

    let code = conversation(
        |_| Ok(None),
        |client, inputs, _| {
            // One byte over the limit, whatever the event is.
            say(client, &" ".repeat(MAX_READY_MESSAGE + 1));
            assert_eq!(closed(client), CloseCode::Size);
            assert!(inputs.try_recv().is_err());
        },
    );
    assert_eq!(code, Some(CloseCode::Size));
}

#[test]
fn a_client_that_stops_reading_can_still_interrupt_and_is_then_disconnected() {
    let (notify, stalled) = mpsc::sync_channel(1);
    let mut blocked = 0;
    let speaking = |ready: bool| {
        if !ready {
            blocked += 1;
            let _ = notify.try_send(());
            return Ok(None);
        }
        blocked = 0;
        Ok(Some(audio(vec![0; 24_000])))
    };
    let code = conversation(speaking, |client, inputs, _| {
        // Wait for a blocked flush. TCP may still make room after a delayed ACK.
        stalled.recv_timeout(WAIT).unwrap();
        say(client, r#"{"type":"response.cancel"}"#);
        assert!(matches!(
            inputs.recv_timeout(STALLED).unwrap().command,
            Command::Cancel {
                target: None,
                stopped: None
            }
        ));
        assert!(matches!(
            inputs.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ));
    });
    // The session stays responsive without delivering more during the final stall.
    assert!(blocked > 1);
    assert_eq!(code, None);
}

#[test]
fn readiness_and_activity_follow_the_opening_and_result_flushes() {
    // A loopback socket can accept even a multi-megabyte frame in one write on Windows.
    struct Sink<'a>(&'a std::cell::Cell<bool>);
    impl Read for Sink<'_> {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(ErrorKind::WouldBlock.into())
        }
    }
    impl Write for Sink<'_> {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.0.get() {
                Err(ErrorKind::WouldBlock.into())
            } else {
                Ok(bytes.len())
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let blocked = std::cell::Cell::new(true);
    let mut page = page(Sink(&blocked));
    assert!(!sent(page.send(Message::text("opening"))).unwrap());
    let activity = Activity::default();
    let closing = AtomicBool::new(false);
    let mut observations = Vec::new();
    exchange(
        &mut page,
        VecDeque::new(),
        true,
        &closing,
        &operation(&activity),
        |_| unreachable!(),
        |ready| {
            let entry = &activity.snapshot().entries[0];
            observations.push((ready, entry.connected, entry.active));
            match observations.len() {
                1 | 3 => blocked.set(false),
                2 => {
                    blocked.set(true);
                    return Ok(Some(audio(vec![0; 24])));
                }
                _ => closing.store(true, Ordering::Release),
            }
            Ok(None)
        },
    );
    assert_eq!(
        observations,
        [
            (false, false, false),
            (true, true, false),
            (false, true, true),
            (true, true, false),
        ]
    );
}

/// Real WebSocket and Session. Only inference is controlled.
fn session<const N: usize>(
    models: [(&str, &str); N],
    visit: impl FnOnce(&mut Client, &Controller, Value),
) {
    let (mut client, far) = sockets();
    let models = catalog::Selection::resolve(models).unwrap();
    let accepts_audio = models.stt.is_some();
    let (session, jobs) = controlled(models);
    thread::scope(|scope| {
        let serve = scope.spawn(move || {
            let mut page = page(far);
            exchange(
                &mut page,
                VecDeque::new(),
                accepts_audio,
                &AtomicBool::new(false),
                &operation(&Activity::default()),
                |input| session.send_sized(input.request, input.command, input.bytes),
                |ready| session.poll(ready),
            )
        });
        let opened = hear(&mut client);
        assert_eq!(opened["type"], "session.created");
        visit(&mut client, &jobs, opened["session"].clone());
        client.close(None).unwrap();
        drop(client);
        assert_eq!(serve.join().unwrap(), None);
    });
}

fn job(jobs: &Controller) -> (Job, Work) {
    let until = Instant::now() + WAIT;
    loop {
        if let Some(work) = jobs.next() {
            return work;
        }
        assert!(Instant::now() < until, "missing worker request");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_large_id_and_a_prior_stop_note_cannot_overflow_the_update_receipt() {
    session([("llm", "Qwen3.5-4B-Q4_K_M")], |client, jobs, opened| {
        let large = "x".repeat(MAX_READY_MESSAGE - 64);
        let edit = json!({"type":"session.update","session":{"stop_note":large}}).to_string();
        assert!(edit.len() <= MAX_READY_MESSAGE);
        say(client, &edit);
        let (count, Work::Count(_)) = job(jobs) else {
            panic!()
        };
        count.send(ResultPart::Count(Some(10)));
        assert_eq!(
            hear(client)["session"]["stop_note"].as_str(),
            Some(large.as_str())
        );
        let next = json!({"type":"session.update","event_id":large,"session":{}}).to_string();
        assert!(next.len() <= MAX_READY_MESSAGE);
        say(client, &next);
        let event = hear(client);
        assert_eq!(event["type"], "session.updated");
        assert_eq!(event["request_id"].as_str(), Some(large.as_str()));
        assert_eq!(event["session"]["position"], opened["position"]);
        assert!(event["session"].get("stop_note").is_none());
        say(client, r#"{"type":"session.update","session":{}}"#);
        assert_eq!(
            hear(client)["session"]["stop_note"].as_str(),
            Some(large.as_str())
        );
    });
}

#[test]
fn a_large_retrieval_id_cannot_disconnect_the_reader_or_change_the_item() {
    session([("llm", "Qwen3.5-4B-Q4_K_M")], |client, jobs, opened| {
        // A supplied caption needs neither token counting nor synthesis.
        // Leave 111 bytes for the serialized item and 28 for its generated ID.
        let text = "x".repeat(MAX_READY_MESSAGE - 139);
        let line =
            json!({"type":"response.create","response":{"after":opened["position"],"say":text}})
                .to_string();
        assert!(line.len() <= MAX_READY_MESSAGE);
        say(client, &line);
        let item = loop {
            let event = hear(client);
            assert_ne!(event["type"], "error");
            if event["type"] == "response.done" {
                assert_eq!(event["response"]["status"], "completed");
                break event["response"]["output"][0].clone();
            }
        };
        assert!(jobs.next().is_none());
        let mut get =
            json!({"type":"conversation.item.retrieve","item_id":item["id"],"event_id":""});
        let large = "r".repeat(MAX_READY_MESSAGE - get.to_string().len());
        get["event_id"] = large.as_str().into();
        let full = get.to_string();
        assert_eq!(full.len(), MAX_READY_MESSAGE);
        say(client, &full);
        let error = hear(client);
        assert_eq!(error["error"]["code"], "result_too_large");
        assert!(error["error"]["event_id"] == large);

        get["event_id"] = "short".into();
        say(client, &get.to_string());
        let result = hear(client);
        assert_eq!(result["type"], "conversation.item.retrieved");
        assert_eq!(result["request_id"], "short");
        assert!(result["item"] == item);
    });
}

#[test]
fn a_stop_note_is_optional_session_text_and_only_affects_the_prompt() {
    session(
        [
            ("llm", "Qwen3.5-4B-Q4_K_M"),
            ("tts", "pocket-tts:english_2026-10"),
        ],
        |client, jobs, opened| {
            assert!(opened["stop_note"].is_null());
            for (question, note, expected) in [
                ("one", json!("skipped"), vec!["one"]),
                ("two", json!("replaced"), vec!["one", "replaced", "two"]),
                ("three", Value::Null, vec!["one", "two", "three"]),
            ] {
                say(
                    client,
                    &json!({"type":"session.update","session":{"stop_note":note}}).to_string(),
                );
                let (count, Work::Count(_)) = job(jobs) else {
                    panic!()
                };
                count.send(ResultPart::Count(Some(10)));
                let event = hear(client);
                assert_eq!(event["type"], "session.updated");
                assert_eq!(event["session"]["stop_note"], note);
                say(
                    client,
                    &json!({"type":"response.create","response":{"user_text":question}})
                        .to_string(),
                );
                let (count, Work::Count(prompt)) = job(jobs) else {
                    panic!()
                };
                assert_eq!(
                    prompt.messages,
                    expected
                        .iter()
                        .map(|s| json!({"role":"user","content":s}))
                        .collect::<Vec<_>>()
                );
                count.send(ResultPart::Count(Some(10)));
                let (generate, Work::Generate(actual)) = job(jobs) else {
                    panic!()
                };
                assert_eq!(actual.messages, prompt.messages);
                assert_eq!(hear(client)["type"], "conversation.item.created");
                assert_eq!(hear(client)["type"], "response.created");
                say(client, r#"{"type":"response.cancel","stopped":true}"#);
                assert_eq!(hear(client)["response"]["status"], "cancelled");
                assert!(generate.cancelled());
            }
        },
    );
}

#[test]
fn transcription_alone_accepts_the_next_clip_without_creating_a_dialogue_item() {
    session([("stt", "whisper-base")], |client, jobs, opened| {
        assert_eq!(opened["streaming"]["stt"], false);
        say(
            client,
            r#"{"type":"session.update","session":{"audio":{"input":{"turn_detection":null}}}}"#,
        );
        let updated = hear(client);
        assert_eq!(updated["type"], "session.updated");
        assert_eq!(updated["session"]["position"], opened["position"]);
        let audio = STANDARD.encode([0u8; 4800]);
        let mut last = Value::Null;
        for (words, language) in [("first", Some("en")), ("second", None)] {
            say(
                client,
                &json!({"type":"input_audio_buffer.append","audio":audio}).to_string(),
            );
            say(client, r#"{"type":"input_audio_buffer.commit"}"#);
            let committed = hear(client);
            assert_eq!(committed["type"], "input_audio_buffer.committed");
            assert_ne!(committed["item_id"], last);
            last = committed["item_id"].clone();
            let (recognize, Work::Recognize(_, _)) = job(jobs) else {
                panic!()
            };
            recognize.send(ResultPart::Transcript(
                words.into(),
                language.map(str::to_owned),
            ));
            let event = hear(client);
            assert_eq!(
                event["type"],
                "conversation.item.input_audio_transcription.completed"
            );
            assert_eq!(event["item_id"], last);
            assert_eq!(event["transcript"], words);
            assert_eq!(event["language"], json!(language));
            assert!(event["position"].is_null());
        }
        say(client, r#"{"type":"session.update","session":{}}"#);
        assert_eq!(hear(client)["session"]["position"], opened["position"]);
        assert!(jobs.next().is_none());
    });
}

#[test]
fn a_live_draft_is_replaced_then_completed_or_discarded_under_its_item() {
    let kind = |event| format!("conversation.item.input_audio_transcription.{event}");
    let models = [("stt", "zipformer2:en"), ("tts", "kokoro:82m")];
    session(models, |client, jobs, opened| {
        let streaming = json!({"stt":true,"say":true,"tts":false});
        assert_eq!(opened["streaming"], streaming);
        say(
            client,
            r#"{"type":"session.update","session":{"audio":{"input":{"format":{"type":"audio/pcm","rate":16000},"turn_detection":null}}}}"#,
        );
        assert_eq!(hear(client)["session"]["streaming"], streaming);
        // Each append completes the window for one step.
        let step = |client: &mut Client, ramp: std::ops::Range<i16>, checkpoint: &[u8]| {
            let audio = STANDARD.encode(ramp.flat_map(i16::to_le_bytes).collect::<Vec<_>>());
            say(
                client,
                &json!({"type":"input_audio_buffer.append","audio":audio}).to_string(),
            );
            let (job, Work::Advance { state, last, .. }) = job(jobs) else {
                panic!()
            };
            assert_eq!((state.as_slice(), last), (checkpoint, false));
            job
        };
        step(client, 0..7320, &[]).send(ResultPart::Preview("HELLO THERE".into(), vec![1]));
        let draft = hear(client);
        assert_eq!(draft["transcript"], "HELLO THERE");
        step(client, 7320..12440, &[1]).send(ResultPart::Preview("HELP".into(), vec![2]));
        let revised = hear(client);
        assert_eq!(revised["type"], kind("interim"));
        assert_eq!(revised["item_id"], draft["item_id"]);
        assert_eq!(revised["content_index"], 0);
        assert_eq!(revised["transcript"], "HELP");

        // A step still running at commit yields its checkpoint, never another draft.
        let running = step(client, 12440..17720, &[2]);
        say(client, r#"{"type":"input_audio_buffer.commit"}"#);
        let committed = hear(client);
        assert_eq!(committed["type"], "input_audio_buffer.committed");
        assert_eq!(committed["item_id"], draft["item_id"]);
        running.send(ResultPart::Preview("STALE".into(), vec![3]));
        let (finish, Work::Advance { pcm, state, last }) = job(jobs) else {
            panic!()
        };
        assert_eq!((pcm.last(), state, last), (Some(&17719), vec![3], true));
        finish.send(ResultPart::Transcript("HELP ME".into(), None));
        let done = hear(client);
        assert_eq!(done["type"], kind("completed"));
        assert_eq!(done["item_id"], draft["item_id"]);
        assert_eq!(done["transcript"], "HELP ME");

        step(client, 0..7320, &[]).send(ResultPart::Preview("NEVER MIND".into(), vec![4]));
        let abandoned = hear(client);
        assert_eq!(abandoned["type"], kind("interim"));
        assert_ne!(abandoned["item_id"], draft["item_id"]);
        say(client, r#"{"type":"input_audio_buffer.clear"}"#);
        let discarded = hear(client);
        assert_eq!(discarded["type"], kind("discarded"));
        assert_eq!(discarded["item_id"], abandoned["item_id"]);
        assert_eq!(hear(client)["type"], "input_audio_buffer.cleared");
    });
}

#[test]
fn independent_clips_preserve_a_buffered_turn_on_an_all_stage_socket() {
    let stages = [
        ("stt", "whisper-base"),
        ("llm", "Qwen3.5-4B-Q4_K_M"),
        ("tts", "pocket-tts:english_2026-10"),
    ];
    session(stages, |client, jobs, opened| {
        say(
            client,
            r#"{"type":"session.update","session":{"audio":{"input":{"turn_detection":null}}}}"#,
        );
        assert_eq!(hear(client)["type"], "session.updated");
        say(
            client,
            &json!({"type":"input_audio_buffer.append","audio":STANDARD.encode([0u8;4800])})
                .to_string(),
        );
        for id in ["skip", "fail", "silent", "cancel", "next"] {
            say(client, &json!({"type":"input_audio.transcribe","event_id":id,"audio":STANDARD.encode([1u8;2400])}).to_string());
            let (clip, Work::Recognize(pcm, _)) = job(jobs) else {
                panic!()
            };
            assert_eq!(pcm.len(), 800);
            if id == "cancel" {
                say(
                    client,
                    r#"{"type":"response.cancel","request_id":"cancel"}"#,
                );
                let refusal = hear(client);
                assert_eq!(refusal["error"]["code"], "transcription_cancelled");
                assert_eq!(refusal["error"]["event_id"], id);
                assert!(clip.cancelled());
                continue;
            }
            clip.send(match id {
                "fail" => ResultPart::Failed,
                "silent" => ResultPart::Transcript(String::new(), None),
                _ => ResultPart::Transcript(id.into(), Some("en".into())),
            });
            let event = hear(client);
            assert_eq!(event["request_id"], id);
            assert!(event["position"].is_null());
            if matches!(id, "fail" | "silent") {
                assert_eq!(
                    event["type"],
                    "conversation.item.input_audio_transcription.failed"
                );
                assert_eq!(
                    event["error"]["code"],
                    if id == "silent" {
                        "no_speech"
                    } else {
                        "transcription_failed"
                    }
                );
            } else {
                assert_eq!(event["transcript"], id);
                assert_eq!(event["language"], "en");
            }
        }
        say(
            client,
            &json!({"type":"input_audio_buffer.commit","after":opened["position"]}).to_string(),
        );
        assert_eq!(hear(client)["type"], "input_audio_buffer.committed");
        assert_eq!(hear(client)["type"], "conversation.item.created");
        let (recognize, Work::Recognize(pcm, _)) = job(jobs) else {
            panic!()
        };
        assert_eq!(pcm, vec![0; 1600]);
        recognize.send(ResultPart::Transcript("kept".into(), None));
        assert_eq!(hear(client)["transcript"], "kept");
        say(client, r#"{"type":"response.create"}"#);
        let (_, Work::Count(prompt)) = job(jobs) else {
            panic!()
        };
        assert_eq!(prompt.messages, [json!({"role":"user","content":"kept"})]);
    });
}

#[test]
fn a_full_input_queue_still_allows_targeted_cancellation_during_count() {
    use tungstenite::protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    };
    session([("llm", "Qwen3.5-4B-Q4_K_M")], |client, jobs, _| {
        let padded = |id| {
            let request =
                json!({"type":"response.create","event_id":id,"response":{"user_text":"first"}})
                    .to_string();
            let padding = MAX_READY_MESSAGE - request.len();
            request + &" ".repeat(padding)
        };
        let first = padded("a");
        let (start, end) = first.split_at(MAX_READY_MESSAGE / 2);
        for (data, kind, last) in [(start, Data::Text, false), (end, Data::Continue, true)] {
            client
                .send(Message::Frame(Frame::message(
                    data.to_owned(),
                    OpCode::Data(kind),
                    last,
                )))
                .unwrap();
        }
        let (count, Work::Count(_)) = job(jobs) else {
            panic!("not counting")
        };
        say(client, &padded("b"));
        say(
            client,
            r#"{"type":"response.create","event_id":"c","response":{"user_text":"extra"}}"#,
        );
        let error = hear(client);
        assert_eq!(error["error"]["event_id"], "c");
        assert_eq!(error["error"]["code"], "input_too_long");
        for id in ["b", "a"] {
            say(
                client,
                &json!({"type":"response.cancel","request_id":id}).to_string(),
            );
            let cancelled = hear(client);
            assert_eq!(cancelled["error"]["event_id"], id);
            assert_eq!(cancelled["error"]["code"], "response_cancelled");
            assert_eq!(count.cancelled(), id == "a");
        }
    });
}

#[test]
fn two_proposals_arrive_once_only_in_the_terminal_response() {
    session([("llm", "Qwen3.5-4B-Q4_K_M")], |client, jobs, _| {
        let tool = json!({"type":"function","name":"last_available","parameters":{
            "type":"object","required":["id"],"additionalProperties":false,"properties":{"id":{"type":"integer"}}}});
        for (id, last) in [("a", json!({"id":"2"})), ("b", json!({}))] {
            let request = json!({"type":"response.create","event_id":id,"response":{"user_text":"Do it.","tools":[tool],"tool_choice":"required"}});
            say(client, &request.to_string());
            let (count, Work::Count(prompt)) = job(jobs) else {
                panic!("missing count")
            };
            let history = if id == "a" { 1 } else { 2 };
            assert_eq!(
                prompt.messages,
                vec![json!({"role":"user","content":"Do it."}); history]
            );
            assert_eq!(prompt.tools, std::slice::from_ref(&tool));
            count.send(ResultPart::Count(Some(10)));
            let (generate, Work::Generate(actual)) = job(jobs) else {
                panic!("missing generation")
            };
            assert_eq!(actual.messages, prompt.messages);
            assert_eq!(actual.tools, prompt.tools);
            let item = hear(client);
            assert_eq!(item["type"], "conversation.item.created");
            assert_eq!(item["request_id"], id);
            let created = hear(client);
            assert_eq!(created["type"], "response.created");
            assert_eq!(created["request_id"], id);
            generate.send(ResultPart::Finished(Decoded::Calls(vec![
                ("last_available".into(), json!({"id":"1"})),
                ("last_available".into(), last),
            ])));
            let done = hear(client);
            assert_eq!(done["type"], "response.done");
            assert_eq!(done["request_id"], id);
            assert_eq!(done["response"]["id"], created["response"]["id"]);
            let calls = done["response"]["output"].as_array().unwrap();
            if id == "a" {
                assert_eq!(done["response"]["status"], "completed");
                assert_eq!(calls.len(), 2);
                assert_ne!(calls[0]["call_id"], calls[1]["call_id"]);
                assert_eq!(calls[0]["arguments"], r#"{"id":1}"#);
                assert_eq!(calls[1]["arguments"], r#"{"id":2}"#);
            } else {
                assert_eq!(done["response"]["status"], "failed");
                assert!(calls.is_empty());
            }
        }
    });
}

#[test]
fn a_speech_error_reports_the_stage_with_completed_tool_proposals() {
    session(
        [
            ("llm", "Qwen3.5-4B-Q4_K_M"),
            ("tts", "pocket-tts:english_2026-10"),
        ],
        |client, jobs, _| {
            say(
                client,
                r#"{"type":"response.create","response":{"user_text":"Check.","tools":[{"type":"function","name":"look"}]}}"#,
            );
            let (count, Work::Count(_)) = job(jobs) else {
                panic!()
            };
            count.send(ResultPart::Count(Some(15)));
            let (g, Work::Generate(_)) = job(jobs) else {
                panic!()
            };
            g.send(ResultPart::Text("Checking.".into()));
            g.send(ResultPart::Finished(Decoded::Calls(vec![(
                "look".into(),
                json!({}),
            )])));
            let (voice, Work::Speak(..)) = job(jobs) else {
                panic!()
            };
            voice.send(ResultPart::MissingFiles);
            loop {
                let event = hear(client);
                assert_ne!(event["item"]["type"], "function_call");
                if event["type"] == "response.done" {
                    let r = &event["response"];
                    assert_eq!(r["status"], "failed");
                    assert_eq!(r["status_details"]["error"]["param"], "tts");
                    assert_eq!(r["status_details"]["error"]["code"], "missing_files");
                    assert_eq!(r["output"][0]["content"][0]["transcript"], "");
                    assert_eq!(r["output"][1]["name"], "look");
                    assert_eq!(r["output"][1]["status"], "completed");
                    break;
                }
            }
        },
    );
}

#[test]
fn an_oversized_text_or_call_batch_returns_one_compact_terminal() {
    use boubou_runtime::realtime::Call;
    let calls = (1..=2)
        .map(|i| Call {
            id: i.to_string(),
            call_id: format!("c{i}"),
            name: "last_available".into(),
            arguments: "\"".repeat(MAX_UNSENT / 4),
        })
        .collect();
    compact_failure(String::new(), calls);
    // Each delta can fit, yet the combined text fills the frame after escaping.
    compact_failure("\n".repeat(MAX_UNSENT / 2), vec![]);
}

fn compact_failure(text: String, calls: Vec<boubou_runtime::realtime::Call>) {
    use boubou_runtime::realtime::{ReplyInfo, Status};
    let response = ReplyInfo {
        id: "resp".into(),
        conversation_id: Some("live".into()),
        metadata: Value::Null,
        audio: false,
    };
    let mut messages = VecDeque::new();
    let kind = Output::Done {
        response,
        item_id: (!text.is_empty()).then(|| "item".into()),
        status: Status::Completed,
        text,
        calls,
        position: Some("p".into()),
    };
    encode(
        Event {
            request: Some("ask".into()),
            kind,
        },
        &mut messages,
    );
    assert_eq!(messages.len(), 1);
    let result: Value = serde_json::from_str(messages[0].to_text().unwrap()).unwrap();
    assert_eq!(result["type"], "response.done");
    assert_eq!(result["request_id"], "ask");
    assert_eq!(result["response"]["status"], "failed");
    assert_eq!(
        result["response"]["status_details"]["error"]["code"],
        "result_too_large"
    );
    assert_eq!(result["response"]["position"], "p");
    assert_eq!(result["response"]["output"], json!([]));
}

#[test]
fn streamed_speech_uses_one_response_until_end_or_a_bad_fragment() {
    session([("tts", "kokoro:82m")], |client, jobs, opened| {
        assert_eq!(opened["streaming"], json!({"say":true, "tts":false}));
        for malformed in [false, true] {
            say(
                client,
                r#"{"type":"response.create","event_id":"line","response":{"conversation":"none","say":{"stream":true}}}"#,
            );
            let created = hear(client);
            assert_eq!(created["type"], "response.created");
            let id = &created["response"]["id"];
            say(
                client,
                &format!(r#"{{"type":"response.say.append","response_id":{id},"text":"Look. "}}"#),
            );
            let (job, Work::Speak(_, _, text)) = job(jobs) else {
                panic!()
            };
            assert_eq!(text, "Look.");
            job.send(ResultPart::Pcm(vec![1; 2400]));
            job.send(ResultPart::Spoken);
            loop {
                let part = hear(client);
                assert_eq!(part["response_id"], *id);
                if part["type"] == "response.output_audio.delta" {
                    break;
                }
            }
            let extra = if malformed { r#","text":"lost""# } else { "" };
            say(
                client,
                &format!(r#"{{"type":"response.say.end","response_id":{id}{extra}}}"#),
            );
            loop {
                let event = hear(client);
                assert_ne!(event["type"], "error");
                if event["type"] == "response.done" {
                    let reply = &event["response"];
                    assert_eq!(reply["id"], *id);
                    assert_eq!(event["request_id"], "line");
                    if malformed {
                        assert_eq!(reply["status"], "failed");
                        assert_eq!(reply["status_details"]["error"]["code"], "invalid_request");
                    } else {
                        assert_eq!(reply["status"], "completed");
                    }
                    break;
                }
            }
        }
    });
}

#[test]
fn supplied_lines_can_be_corrected_after_both_responses_finish() {
    session(
        [("tts", "pocket-tts:english_2026-10")],
        |client, jobs, opened| {
            let mut position = opened["position"].clone();
            let mut items = Vec::new();
            for text in ["First sentence.", "Second sentence."] {
                say(
                    client,
                    &json!({"type":"response.create","response":{"after":position,"say":text}})
                        .to_string(),
                );
                let (voice, Work::Speak(_, _, line)) = job(jobs) else {
                    panic!("expected speech only")
                };
                assert_eq!(line, text);
                assert_eq!(hear(client)["type"], "response.created");
                voice.send(ResultPart::Pcm(vec![1; 48_000]));
                voice.send(ResultPart::Spoken);
                let mut samples = 0;
                loop {
                    let event = hear(client);
                    match event["type"].as_str().unwrap() {
                        "response.output_audio.delta" => {
                            assert_eq!(event["sample_rate_hz"], 24000);
                            samples += STANDARD
                                .decode(event["delta"].as_str().unwrap())
                                .unwrap()
                                .len()
                                / 2;
                        }
                        "response.done" => {
                            let response = &event["response"];
                            assert_eq!(response["status"], "completed");
                            assert_ne!(position, response["position"]);
                            position = response["position"].clone();
                            items.push(response["output"][0]["id"].clone());
                            break;
                        }
                        "error" => panic!("speech failed: {event}"),
                        _ => (),
                    }
                }
                assert_eq!(samples, 48_000);
            }
            for (index, ms) in [(0, 1000), (1, 0), (0, 2000)] {
                say(client,&json!({"type":"conversation.item.truncate","item_id":items[index],"audio_end_ms":ms,"stopped":false}).to_string());
                let update = hear(client);
                assert_eq!(update["type"], "conversation.item.truncated");
                assert_eq!(update["item_id"], items[index]);
                assert_eq!(update["audio_end_ms"], ms);
                if ms == 0 {
                    assert_eq!(update["transcript"], "");
                }
                if ms == 2000 {
                    assert_eq!(update["transcript"], "First sentence.");
                }
            }
            say(
                client,
                &json!({"type":"response.create","response":{"after":position,"say":"Late."}})
                    .to_string(),
            );
            assert_eq!(hear(client)["error"]["code"], "stale_position");
            assert!(jobs.next().is_none());
        },
    );
}

#[test]
fn metadata_must_fit_the_reply_together_with_the_escaped_request_id() {
    // Four input bytes become eighteen when serde_json writes the number.
    let values = "1e15,".repeat(210_000);
    let request = |id: &str| {
        format!(
            r#"{{"type":"response.create","event_id":"{id}","response":{{"user_text":"q","metadata":{{"v":[{values}0]}}}}}}"#
        )
    };
    // 3,990,009 metadata bytes plus 203,796 encoded ID bytes leave exactly
    // the 499-byte compact envelope (including the request_id field name).
    let mut id = "\\n".repeat(101_897);
    let full = request(&id);
    assert!(full.len() + 1 < MAX_READY_MESSAGE);
    assert!(matches!(
        parse(&full, false).unwrap().command,
        Command::Reply(_)
    ));
    id.push('x');
    let too_big = parse(&request(&id), false).unwrap();
    assert!(matches!(
        too_big.command,
        Command::Invalid { field, input: InvalidInput::User } if field == "response.metadata"
    ));
}

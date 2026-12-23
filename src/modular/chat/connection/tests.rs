use super::*;
use std::{net::TcpListener, sync::mpsc};
use tungstenite::{
    handshake::server::{Request, Response},
    http::StatusCode,
    protocol::frame::{
        Frame,
        coding::{Data, OpCode},
    },
};

const KEY: &str = "private-fixture-key";
const SESSION: &str = "test-session";

fn fixture(
    script: impl FnOnce(TcpStream) + Send + 'static,
) -> (TcpStream, SocketAddr, thread::JoinHandle<()>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let stream = TcpStream::connect(address).unwrap();
    let server = thread::spawn(move || {
        let (wire, _) = listener.accept().unwrap();
        wire.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        wire.set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        script(wire);
    });
    (stream, address, server)
}

#[allow(clippy::result_large_err)] // tungstenite fixes the callback's error type.
fn accept(
    stream: TcpStream,
    status: StatusCode,
) -> Result<WebSocket<TcpStream>, impl std::fmt::Debug> {
    tungstenite::accept_hdr(stream, move |request: &Request, response: Response| {
        assert_eq!(request.uri(), "/v1/realtime");
        assert!(
            request
                .headers()
                .get_all("boubou-runner-key")
                .iter()
                .eq([KEY])
        );
        assert!(request.headers().get("authorization").is_none());
        if status != StatusCode::SWITCHING_PROTOCOLS {
            return Err(tungstenite::http::Response::builder()
                .status(status)
                .body(Some(KEY.to_owned()))
                .unwrap());
        }
        Ok(response)
    })
}

fn send(socket: &mut WebSocket<TcpStream>, event: Value) {
    socket.send(message(event)).unwrap();
}

fn receive(socket: &mut WebSocket<TcpStream>) -> Value {
    serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap()
}

fn created(socket: &mut WebSocket<TcpStream>) {
    send(
        socket,
        json!({"type":"session.created","event_id":"first","session":{
            "id":SESSION,"type":"realtime","audio":{"input":{"format":null}}
        }}),
    );
}

/// The runner repeats what was asked and adds the other settings in use.
fn updated(update: &Value) -> Value {
    let mut audio = update["session"]["audio"].clone();
    audio["input"]["format"] = json!({"type":"audio/pcm","rate":null});
    audio["output"]["speed"] = 1.into();
    let detection = audio["input"]["turn_detection"].as_object_mut().unwrap();
    for (key, value) in [
        ("threshold", json!(0.6)),
        ("silence_duration_ms", json!(64)),
        ("prefix_padding_ms", json!(500)),
        ("create_response", json!(true)),
    ] {
        detection.entry(key).or_insert(value);
    }
    json!({"type":"session.updated","event_id":"second","session":{
        "id":SESSION,"type":"realtime","audio":audio
    }})
}

#[test]
fn configures_held_and_open_mic_sessions_and_exchanges_a_typed_turn() {
    for silence in [None, Some(30_000)] {
        let (stream, address, server) = fixture(move |wire| {
            let mut socket = accept(wire, StatusCode::SWITCHING_PROTOCOLS).unwrap();
            // The client must read and answer the ping while waiting for session.created.
            socket
                .send(Message::Ping(b"probe".to_vec().into()))
                .unwrap();
            assert_eq!(
                socket.read().unwrap(),
                Message::Pong(b"probe".to_vec().into())
            );
            created(&mut socket);
            let update = receive(&mut socket);
            assert_eq!(update["type"], "session.update");
            let input = &update["session"]["audio"]["input"];
            assert!(input.get("format").is_none());
            assert_eq!(input["turn_detection"]["type"], "server_vad");
            assert_eq!(input["turn_detection"]["interrupt_response"], true);
            assert_eq!(
                input["turn_detection"]["silence_duration_ms"],
                json!(silence)
            );
            assert_eq!(
                update["session"]["audio"]["output"]["format"],
                json!({
                    "type":"audio/pcm","rate":24000
                })
            );
            thread::sleep(POLL);
            send(&mut socket, json!({"type":"fixture.unrelated"}));
            let ack = updated(&update).to_string().into_bytes();
            let split = ack.len() / 2;
            for (bytes, code, last) in [
                (&ack[..split], Data::Text, false),
                (&ack[split..], Data::Continue, true),
            ] {
                socket
                    .send(Message::Frame(Frame::message(
                        bytes.to_vec(),
                        OpCode::Data(code),
                        last,
                    )))
                    .unwrap();
                thread::sleep(POLL);
            }

            send(&mut socket, json!({"type":"fixture.queued"}));
            assert_eq!(receive(&mut socket), audio_append([17].into_iter()));
            assert_eq!(receive(&mut socket), audio_boundary());

            let create = receive(&mut socket);
            assert_eq!(create["type"], "conversation.item.create");
            assert_eq!(
                create["item"]["content"][0],
                json!({"type":"input_text","text":"Count to two."})
            );
            send(
                &mut socket,
                json!({"type":"conversation.item.created","item":create["item"]}),
            );
            let response = receive(&mut socket);
            assert_eq!(response["type"], "response.create");
            assert_eq!(response["response"]["output_modalities"], json!(["text"]));
            assert_eq!(response["response"]["tools"], json!([]));
            send(
                &mut socket,
                json!({"type":"response.created","response":{"id":"answer"}}),
            );
            for delta in ["One", ", two."] {
                send(
                    &mut socket,
                    json!({"type":"response.output_text.delta","response_id":"answer",
                    "item_id":"assistant","output_index":0,"content_index":0,"delta":delta}),
                );
            }
            send(
                &mut socket,
                json!({"type":"response.done","response":{"id":"answer","status":"completed"}}),
            );
            let closed = socket.read().unwrap_err();
            assert!(match closed {
                Error::Protocol(
                    tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
                )
                | Error::ConnectionClosed => true,
                Error::Io(error) => {
                    matches!(
                        error.kind(),
                        ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                    )
                }
                _ => false,
            });
        });
        let until = Instant::now() + Duration::from_secs(3);
        let mut connection =
            Connection::connect(stream, address, KEY, silence, Some(until), || Ok(())).unwrap();
        fn next(connection: &mut Connection, deadline: Instant) -> Value {
            loop {
                assert!(Instant::now() < deadline);
                if let Some(event) = connection.read().unwrap() {
                    return event;
                }
            }
        }
        let read_timeout = connection.0.get_ref().stream.read_timeout().unwrap();
        assert!(connection.send_recorded_audio(&[17], || Ok(true)).unwrap());
        assert_eq!(
            connection.0.get_ref().stream.read_timeout().unwrap(),
            read_timeout
        );
        assert_eq!(next(&mut connection, until)["type"], "fixture.queued");
        connection.send_event(json!({"type":"conversation.item.create","item":{
            "id":"question","type":"message","role":"user","content":[{"type":"input_text","text":"Count to two."}]
        }})).unwrap();
        let item = next(&mut connection, until);
        assert_eq!(item["type"], "conversation.item.created");
        assert_eq!(item["item"]["id"], "question");
        connection
            .send_event(json!({"type":"response.create","response":{
                "output_modalities":["text"],"tools":[]
            }}))
            .unwrap();
        let event = next(&mut connection, until);
        assert_eq!(event["type"], "response.created");
        assert_eq!(event["response"]["id"], "answer");
        let mut answer = String::new();
        for _ in 0..2 {
            let event = next(&mut connection, until);
            assert_eq!(event["type"], "response.output_text.delta");
            assert_eq!(event["response_id"], "answer");
            answer.push_str(event["delta"].as_str().unwrap());
        }
        let done = next(&mut connection, until);
        assert_eq!(done["type"], "response.done");
        assert_eq!(
            done["response"],
            json!({"id":"answer","status":"completed"})
        );
        assert_eq!(answer, "One, two.");
        connection.shutdown();
        server.join().unwrap();
    }
}

#[test]
fn rejects_failed_negotiations() {
    for mode in [
        "http",
        "busy",
        "json",
        "close",
        "id",
        "rate",
        "format",
        "vad",
        "interrupt",
        "silence",
    ] {
        let (stream, address, server) = fixture(move |wire| {
            if mode == "http" {
                assert!(accept(wire, StatusCode::FORBIDDEN).is_err());
                return;
            }
            let mut socket = accept(wire, StatusCode::SWITCHING_PROTOCOLS).unwrap();
            match mode {
                "busy" => send(
                    &mut socket,
                    json!({"type":"error","error":{"code":"server_busy","message":KEY}}),
                ),
                "json" => socket
                    .send(Message::Text(format!("invalid {KEY}").into()))
                    .unwrap(),
                "close" => socket.close(None).unwrap(),
                _ => {
                    created(&mut socket);
                    let mut ack = updated(&receive(&mut socket));
                    let session = &mut ack["session"];
                    let audio = &mut session["audio"];
                    match mode {
                        "id" => session["id"] = "different".into(),
                        "rate" => audio["output"]["format"]["rate"] = 16_000.into(),
                        "format" => audio["output"]["format"]["type"] = "audio/pcma".into(),
                        "vad" => audio["input"]["turn_detection"]["type"] = "semantic_vad".into(),
                        "interrupt" => {
                            audio["input"]["turn_detection"]["interrupt_response"] = false.into()
                        }
                        "silence" => {
                            audio["input"]["turn_detection"]["silence_duration_ms"] = 100.into()
                        }
                        _ => unreachable!(),
                    }
                    send(&mut socket, ack);
                }
            }
        });
        let error = Connection::connect(
            stream,
            address,
            KEY,
            Some(30_000),
            Some(Instant::now() + Duration::from_secs(3)),
            || Ok(()),
        )
        .err()
        .unwrap();
        let diagnostic = format!("{error:#}");
        let expected = match mode {
            "http" => "403",
            "busy" | "json" | "close" => "session.created",
            "id" => "different session",
            "rate" | "format" => "24 kHz PCM",
            _ => "turn detection",
        };
        assert!(diagnostic.contains(expected), "{mode}: {diagnostic}");
        if cfg!(windows) {
            assert!(!diagnostic.contains(KEY), "{mode}: leaked private details");
        }
        server.join().unwrap();
    }
}

#[test]
fn read_budget_preserves_a_partial_frame_for_the_next_poll() {
    let (progress, ready) = mpsc::channel();
    let (resume, waiting) = mpsc::channel();
    let event = json!({"type":"response.output_text.delta","delta":"two"});
    let payload = event.to_string().into_bytes();
    let (stream, address, server) = fixture(move |wire| {
        let mut socket = accept(wire, StatusCode::SWITCHING_PROTOCOLS).unwrap();
        created(&mut socket);
        let update = receive(&mut socket);
        send(&mut socket, updated(&update));

        // Split a single final text frame across two writes. The second write
        // waits for a poll to return with the payload still incomplete.
        let mut frame = Vec::new();
        Frame::message(payload, OpCode::Data(Data::Text), true)
            .format(&mut frame)
            .unwrap();
        let (prefix, rest) = frame.split_at(3);
        socket.get_mut().write_all(prefix).unwrap();
        progress.send(()).unwrap();
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        socket.get_mut().write_all(rest).unwrap();
        progress.send(()).unwrap();
    });
    let until = Instant::now() + Duration::from_secs(3);
    let mut connection =
        Connection::connect(stream, address, KEY, None, Some(until), || Ok(())).unwrap();
    ready.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(
        connection
            .read_event(Some(poll_until(until)), false)
            .unwrap()
            .is_none()
    );
    resume.send(()).unwrap();
    ready.recv_timeout(Duration::from_secs(3)).unwrap();

    // Even with the rest of the frame available, an expired poll must yield.
    // Inject the expiry instead of relying on sub-millisecond packet timing.
    assert!(
        connection
            .read_event(Some(Instant::now()), false)
            .unwrap()
            .is_none()
    );
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        assert!(Instant::now() < until);
        if let Some(value) = connection
            .read_event(Some(poll_until(until)), false)
            .unwrap()
        {
            assert_eq!(value, event);
            break;
        }
    }
    server.join().unwrap();
}

#[test]
fn bounds_upgrade_creation_and_acknowledgement() {
    for phase in [
        "private WebSocket upgrade",
        "session.created",
        "session.updated",
    ] {
        for cancel in [false, true] {
            let (ready, waiting) = mpsc::channel();
            let (stream, address, server) = fixture(move |mut wire| {
                if phase == "private WebSocket upgrade" {
                    // Read the first request byte before triggering cancellation.
                    wire.read_exact(&mut [0]).unwrap();
                    ready.send(()).unwrap();
                    let _ = io::copy(&mut wire, &mut io::sink());
                    return;
                }
                let mut socket = accept(wire, StatusCode::SWITCHING_PROTOCOLS).unwrap();
                if phase == "session.updated" {
                    created(&mut socket);
                    assert_eq!(receive(&mut socket)["type"], "session.update");
                }
                ready.send(()).unwrap();
                // Keep traffic flowing beyond the deadline. Drip-feed one frame
                // while waiting for the update, or send unrelated complete events.
                if phase == "session.updated" && socket.get_mut().write_all(&[0x81, 125]).is_err() {
                    return;
                }
                for _ in 0..125 {
                    let closed = if phase == "session.updated" {
                        socket.get_mut().write_all(b" ").is_err()
                    } else {
                        socket
                            .send(message(json!({"type":"fixture.unrelated"})))
                            .is_err()
                    };
                    if closed {
                        return;
                    }
                    thread::sleep(POLL);
                }
            });
            let duration = Duration::from_millis(if cancel { 3000 } else { 500 });
            let started = Instant::now();
            let error =
                Connection::connect(stream, address, KEY, None, Some(started + duration), || {
                    ensure!(!cancel || waiting.try_recv().is_err(), "Fixture cancelled");
                    Ok(())
                })
                .err()
                .unwrap();
            let diagnostic = format!("{error:#}");
            if cancel {
                assert_eq!(diagnostic, "Fixture cancelled");
            } else {
                assert_eq!(diagnostic, format!("Timed out waiting for {phase}"));
                assert!(waiting.try_recv().is_ok(), "Did not reach {phase}");
            }
            assert!(started.elapsed() < duration + Duration::from_secs(1));
            server.join().unwrap();
        }
    }
}

#[test]
fn private_audio_events_preserve_pcm16_and_boundary() {
    let append = audio_append([i16::MIN, -1, 0, 1, i16::MAX].into_iter());
    assert_eq!(append["type"], "input_audio_buffer.append");
    assert_eq!(
        STANDARD.decode(append["audio"].as_str().unwrap()).unwrap(),
        [0, 128, 255, 255, 0, 0, 1, 0, 255, 127]
    );
    assert_eq!(
        audio_boundary(),
        json!({"type":"boubou.input_audio_boundary"})
    );
}

struct WriteScript<F> {
    bytes: Vec<u8>,
    write: F,
}

impl<F> Read for WriteScript<F> {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        panic!("Recording delivery must not read the socket");
    }
}

impl<F: FnMut(&[u8]) -> io::Result<usize>> Write for WriteScript<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = (self.write)(bytes)?;
        self.bytes.extend_from_slice(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn write_socket<F: FnMut(&[u8]) -> io::Result<usize>>(write: F) -> WebSocket<Wire<WriteScript<F>>> {
    WebSocket::from_raw_socket(
        Wire {
            stream: WriteScript {
                bytes: Vec::new(),
                write,
            },
            read_until: None,
            write_until: None,
            #[cfg(windows)]
            after_flush: None,
        },
        tungstenite::protocol::Role::Client,
        None,
    )
}

fn decode_audio(bytes: &[u8]) -> (Vec<i16>, Vec<usize>, bool) {
    use tungstenite::protocol::Role;
    let mut peer = WebSocket::from_raw_socket(io::Cursor::new(bytes.to_vec()), Role::Server, None);
    let mut pcm = Vec::new();
    let mut sizes = Vec::new();
    let mut boundary = false;
    loop {
        let event: Value = match peer.read() {
            Ok(Message::Text(text)) => serde_json::from_str(&text).unwrap(),
            Err(Error::Protocol(
                tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
            )) => break,
            other => panic!("Unexpected frame: {other:?}"),
        };
        assert!(!boundary, "Unexpected frame after the boundary");
        match event["type"].as_str() {
            Some("input_audio_buffer.append") => {
                let decoded = STANDARD.decode(event["audio"].as_str().unwrap()).unwrap();
                assert!(!decoded.is_empty());
                sizes.push(decoded.len() / 2);
                let (samples, tail) = decoded.as_chunks::<2>();
                assert!(tail.is_empty());
                pcm.extend(samples.iter().copied().map(i16::from_le_bytes));
            }
            Some("boubou.input_audio_boundary") => {
                assert_eq!(event, audio_boundary());
                boundary = true;
            }
            _ => panic!("Unexpected event kind"),
        }
    }
    (pcm, sizes, boundary)
}

#[test]
fn recorded_audio_preserves_pcm_and_resumes_short_frames_without_resending() {
    for length in [7_999, 8_000, 8_001, 48_097, 480_000, 480_256] {
        let mut samples: Vec<_> = (0..length)
            .map(|i| [i16::MIN, -9, 0, 81, i16::MAX][i % 5])
            .collect();
        if length == 48_097 {
            samples[7_999..39_999].fill(0);
        }
        let mut calls = 0;
        let mut socket = write_socket(|bytes| {
            calls += 1;
            // Accept a partial first frame, then force two flush polls.
            match calls {
                1 => Ok(7),
                2 | 3 => Err(ErrorKind::WouldBlock.into()),
                _ => Ok(bytes.len()),
            }
        });
        assert!(
            write_audio(
                &mut socket,
                &samples,
                Instant::now() + WRITE_TIMEOUT,
                &|| Ok(true)
            )
            .unwrap()
        );
        let (pcm, sizes, boundary) = decode_audio(&socket.get_ref().stream.bytes);
        assert!(boundary);
        assert_eq!(
            sizes,
            samples.chunks(8_000).map(<[i16]>::len).collect::<Vec<_>>()
        );
        assert_eq!(pcm, samples);
    }
}

#[test]
fn recorded_audio_detects_partial_batch_and_boundary_failures() {
    use std::cell::Cell;

    for (mode, wanted_sizes, boundary, diagnostic) in [
        ("revoked-before-send", &[][..], false, None),
        (
            "blocked-flush",
            &[][..],
            false,
            Some("Private audio write revoked"),
        ),
        (
            "second-append",
            &[8000][..],
            false,
            Some("Cannot deliver private audio"),
        ),
        (
            "boundary",
            &[8000, 1][..],
            false,
            Some("Cannot deliver private audio"),
        ),
        (
            "after-boundary",
            &[8000, 1][..],
            true,
            Some("Fixture liveness check failed"),
        ),
    ] {
        let calls = Cell::new(0);
        let mut socket = write_socket(|bytes| {
            let call = calls.get() + 1;
            calls.set(call);
            match (mode, call) {
                ("blocked-flush", 1) => Ok(7),
                ("blocked-flush", _) => Err(ErrorKind::WouldBlock.into()),
                ("second-append", 2) | ("boundary", 3) => {
                    Err(io::Error::other("private write fixture marker"))
                }
                _ => Ok(bytes.len()),
            }
        });
        let result = write_audio(
            &mut socket,
            &[17; 8_001],
            Instant::now() + WRITE_TIMEOUT,
            &|| match (mode, calls.get()) {
                ("revoked-before-send", _) | ("blocked-flush", 2) => Ok(false),
                ("after-boundary", 3) => bail!("Fixture liveness check failed"),
                _ => Ok(true),
            },
        );
        if let Some(diagnostic) = diagnostic {
            assert_eq!(format!("{:#}", result.unwrap_err()), diagnostic, "{mode}");
        } else {
            assert!(!result.unwrap());
        }
        let (_, sizes, got_boundary) = decode_audio(&socket.get_ref().stream.bytes);
        assert_eq!(sizes, wanted_sizes, "{mode}");
        assert_eq!(got_boundary, boundary, "{mode}");
        if mode == "blocked-flush" {
            assert_eq!(socket.get_ref().stream.bytes.len(), 7);
        }
    }
}

#[test]
fn recorded_audio_exhausts_one_deadline_despite_continuous_short_writes() {
    use std::cell::Cell;

    // The test owns the clock, so a descheduled test thread cannot spend the
    // deadline. Each one-byte write takes 1 ms: every 10 ms poll window makes
    // progress, yet all windows share one absolute 50 ms deadline.
    let started = Instant::now();
    TEST_NOW.set(Some(started));
    let checks = Cell::new(0);
    let mut socket = write_socket(|_| {
        TEST_NOW.set(TEST_NOW.get().map(|now| now + Duration::from_millis(1)));
        Ok(1)
    });
    let result = write_audio(
        &mut socket,
        &[1; 8_001],
        started + Duration::from_millis(50),
        &|| {
            checks.set(checks.get() + 1);
            // Bound the loop: with the clock stopped, a missed deadline would spin forever.
            ensure!(checks.get() <= 100, "The deadline was never spent");
            Ok(true)
        },
    );
    TEST_NOW.set(None);
    assert_eq!(
        result.unwrap_err().to_string(),
        "Private audio write timed out"
    );
    // Five windows of ten bytes each, then the check that finds the deadline spent.
    assert_eq!(checks.get(), 6);
    assert_eq!(socket.get_ref().stream.bytes.len(), 50);
}

#[test]
fn recorded_audio_frames_share_one_deadline() {
    use std::cell::Cell;

    // Each frame is written in one 20 ms write, well within the 35 ms
    // deadline, but the two append frames together outlast it. The boundary
    // must not be sent, which fails if each frame got a deadline of its own.
    let started = Instant::now();
    TEST_NOW.set(Some(started));
    let checks = Cell::new(0);
    let mut socket = write_socket(|bytes| {
        TEST_NOW.set(TEST_NOW.get().map(|now| now + Duration::from_millis(20)));
        Ok(bytes.len())
    });
    let result = write_audio(
        &mut socket,
        &[1; 8_001],
        started + Duration::from_millis(35),
        &|| {
            checks.set(checks.get() + 1);
            Ok(true)
        },
    );
    TEST_NOW.set(None);
    assert_eq!(
        result.unwrap_err().to_string(),
        "Private audio write timed out"
    );
    // Before each append frame, then the check that finds the deadline spent.
    assert_eq!(checks.get(), 3);
    let (_, sizes, boundary) = decode_audio(&socket.get_ref().stream.bytes);
    assert_eq!(sizes, vec![8_000, 1]);
    assert!(!boundary);
}

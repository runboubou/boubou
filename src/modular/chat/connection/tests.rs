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

fn updated(update: &Value) -> Value {
    json!({"type":"session.updated","event_id":"second","session":{
        "id":SESSION,"type":"realtime","audio":update["session"]["audio"]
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

use super::*;

const WAIT: Duration = Duration::from_secs(5);

type Client = WebSocket<TcpStream>;

#[test]
fn startup_answers_pings_and_bounds_both_count_and_payload() -> Result<()> {
    for (messages, size) in [(MAX_EARLY + 1, 0), (2, MAX_MESSAGE / 2 + 1)] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let near = TcpStream::connect(listener.local_addr()?)?;
        near.set_read_timeout(Some(WAIT))?;
        let mut client = WebSocket::from_raw_socket(near, Role::Client, None);
        let far = listener.accept()?.0;
        far.set_nonblocking(true)?;
        let mut page = page(far, Vec::new());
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

/// Runs `visit` as the client of an exchange that sends what `next` returns. Returns the close
/// code, and what the session was asked meanwhile.
fn conversation(
    next: impl FnMut(bool) -> Result<Option<Event>> + Send,
    visit: impl FnOnce(&mut Client, &Receiver<Input>, &AtomicBool),
) -> Option<CloseCode> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let near = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    near.set_read_timeout(Some(WAIT)).unwrap();
    let far = listener.accept().unwrap().0;
    far.set_nonblocking(true).unwrap();
    let mut client = WebSocket::from_raw_socket(near, Role::Client, None);
    let closing = AtomicBool::new(false);
    let (asked, inputs) = mpsc::channel();
    thread::scope(|scope| {
        let closing = &closing;
        let serving = scope.spawn(move || {
            let socket = far.try_clone().unwrap();
            let mut page = page(far, Vec::new());
            let accept = |input| asked.send(input).map_err(anyhow::Error::new);
            let code = exchange(&mut page, VecDeque::new(), closing, accept, next);
            if let Some(code) = code {
                let _ = leave(&mut page, &socket, code);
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
fn audio_is_base64_only_on_the_wire_and_malformed_events_never_reach_the_session() {
    let mut events = vec![
        Event {
            event: json!({"type": "response.output_audio.delta"}),
            pcm: Some(vec![1, -2]),
        },
        Event {
            event: json!({"type": "session.created"}),
            pcm: None,
        },
    ];
    let code = conversation(
        move |ready| Ok(if ready { events.pop() } else { None }),
        |client, inputs, closing| {
            assert_eq!(hear(client), json!({"type": "session.created"}));
            assert_eq!(
                hear(client),
                json!({"type": "response.output_audio.delta", "delta": "AQD+/w=="})
            );
            for (sent, param) in [
                ("no JSON", "type"),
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
                    r#"{"type":"input_audio_buffer.commit","type":"response.cancel"}"#,
                    "type",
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
                (r#"{"type":"input_audio_buffer.append"}"#, "audio"),
                (
                    r#"{"type":"input_audio_buffer.append","audio":"A"}"#,
                    "audio",
                ),
                // One and a half samples.
                (
                    r#"{"type":"input_audio_buffer.append","audio":"AQD+"}"#,
                    "audio",
                ),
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
            assert_eq!(
                inputs.recv_timeout(WAIT).unwrap(),
                Input::Audio(vec![1, -2])
            );
            assert_eq!(
                inputs.recv_timeout(WAIT).unwrap(),
                Input::Event(json!({"type": "input_audio_buffer.commit"}))
            );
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
            say(client, &" ".repeat(MAX_MESSAGE + 1));
            assert_eq!(closed(client), CloseCode::Size);
            assert!(inputs.try_recv().is_err());
        },
    );
    assert_eq!(code, Some(CloseCode::Size));
}

#[test]
fn a_client_that_stops_reading_can_still_interrupt_and_is_then_disconnected() {
    let taken = AtomicUsize::new(0);
    let blocked = AtomicUsize::new(0);
    let speaking = |ready: bool| {
        if !ready {
            blocked.fetch_add(1, Ordering::SeqCst);
            return Ok(None);
        }
        taken.fetch_add(1, Ordering::SeqCst);
        Ok(Some(Event {
            event: json!({"type": "response.output_audio.delta"}),
            pcm: Some(vec![0; 24_000]),
        }))
    };
    let code = conversation(speaking, |client, inputs, _| {
        // Once the socket is full, no more is taken from the session.
        let mut before = 0;
        while before == 0 || taken.load(Ordering::SeqCst) != before {
            before = taken.load(Ordering::SeqCst);
            thread::sleep(Duration::from_millis(100));
        }
        say(client, r#"{"type":"response.cancel"}"#);
        assert_eq!(
            inputs.recv_timeout(STALLED).unwrap(),
            Input::Event(json!({"type": "response.cancel"}))
        );
        // The channel closes when the exchange gives up.
        assert_eq!(
            inputs.recv_timeout(WAIT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert_eq!(taken.load(Ordering::SeqCst), before);
        assert!(blocked.load(Ordering::SeqCst) > 1);
    });
    assert_eq!(code, None);
}

use super::*;
use crate::serve::{upload::UPLOAD_IDLE, wyoming};
use serde_json::{Value, json};

const TWO_VOICES: &str = r#"{"voices":[
    {"id":"aiden","name":"Aiden","languages":[{"code":"en","title":"English"}]},
    {"id":"vivian","name":"Vivian","languages":[{"code":"zh","title":"Chinese"}]}]}"#;

/// A headless service with a Wyoming port.
fn door(service: Service) -> (Door, Links, SocketAddr) {
    let cache = cache();
    let (door, links) = Door::bind(0, &cache, None, service, None, false, true).unwrap();
    fs::remove_dir_all(cache).unwrap();
    let address = door.wyoming(wyoming::listen(0).unwrap()).unwrap();
    (door, links, address)
}

fn full(runner: &TcpListener) -> Api {
    Api {
        voices: Some(TWO_VOICES.into()),
        ..offers(runner.local_addr().unwrap()).unwrap()
    }
}

fn accepted(runner: &TcpListener) -> TcpStream {
    let (stream, _) = runner.accept().unwrap();
    stream
}

struct Client(io::BufReader<TcpStream>);

impl Client {
    fn new(address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Self(io::BufReader::new(stream))
    }

    fn send(&mut self, kind: &str, data: Value, payload: &[u8]) {
        // An older client's form: the data inside the header.
        let header = json!({"type": kind, "data": data, "payload_length": payload.len()});
        let event = [format!("{header}\n").as_bytes(), payload].concat();
        self.0.get_mut().write_all(&event).unwrap();
    }

    /// The next event's type and data, or `None` once the connection has ended.
    fn next(&mut self) -> Option<(String, Value)> {
        use io::BufRead;
        let mut header = String::new();
        if self.0.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header: Value = serde_json::from_str(&header).unwrap();
        let mut part = |name: &str| {
            let mut bytes = vec![0; header[name].as_u64().unwrap() as usize];
            self.0.read_exact(&mut bytes).unwrap();
            bytes
        };
        let data = serde_json::from_slice(&part("data_length")).unwrap();
        part("payload_length");
        Some((header["type"].as_str().unwrap().into(), data))
    }

    fn refused(&mut self) -> String {
        let (kind, data) = self.next().expect("The client was not told why");
        assert_eq!(kind, "error", "{data}");
        assert!(self.next().is_none(), "The connection stayed open");
        data["code"].as_str().unwrap().into()
    }

    fn start_recording(&mut self) {
        let format = json!({"rate": 16000, "width": 2, "channels": 1});
        self.send("audio-start", format.clone(), &[]);
        self.send("audio-chunk", format, &[1; 64]);
    }
}

fn audio(length: usize) -> String {
    format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n")
}

/// Quality runs this with the pinned client on `PYTHONPATH`.
#[test]
#[ignore = "needs the published Wyoming client for Python"]
fn the_published_client_lists_speaks_transcribes_and_is_refused() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let (_door, _, address) = door(Service::Modular(full(&runner)));
    thread::spawn(move || {
        for mut stream in runner.incoming().flatten() {
            let request = fixed_post(&stream);
            let end = request.windows(4).position(|b| b == b"\r\n\r\n").unwrap() + 4;
            let body = &request[end..];
            let failure = br#"{"error":{"code":"inference_failed","type":"server_error","param":null,"message":"Check the model."}}"#;
            if body.windows(6).any(|b| b == br#""fail""#) {
                let head = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: ";
                write!(stream, "{head}{}\r\n\r\n", failure.len()).unwrap();
                stream.write_all(failure).unwrap();
            } else if request.starts_with(b"POST /v1/audio/speech ") {
                let mut body = body.to_vec();
                body.resize(body.len().next_multiple_of(2), b' ');
                stream.write_all(audio(body.len()).as_bytes()).unwrap();
                // Samples arrive in halves.
                for part in body.chunks(7) {
                    stream.write_all(part).unwrap();
                    thread::sleep(Duration::from_millis(6));
                }
            } else {
                let start = body.windows(4).position(|b| b == b"RIFF").unwrap();
                let close = body.windows(4).rposition(|b| b == b"\r\n--").unwrap();
                let form = String::from_utf8_lossy(&body[..start]);
                assert!(form.contains(r#"name="file"; filename="recording.wav""#));
                // Parakeet finds the language itself.
                assert!(!form.contains("language"), "{form}");
                let digest = crate::assets::hex(&<sha2::Sha256 as sha2::Digest>::digest(
                    &body[start..close],
                ));
                let answer = json!({"text": digest}).to_string();
                write!(stream, "{}{answer}", audio(answer.len())).unwrap();
            }
        }
    });
    let output = std::process::Command::new("python3")
        .args(["-B", "src/serve/tests/wyoming_client.py"])
        .arg(address.port().to_string())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}{errors}");
    assert_eq!(said, "lists ok\nspeaks ok\nhears ok\nrefuses ok\n");
}

#[test]
fn a_browser_or_another_protocol_gets_no_answer_and_starts_nothing() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    runner.set_nonblocking(true).unwrap();
    let (_door, _, address) = door(Service::Modular(full(&runner)));
    let event = r#"{"type":"synthesize","data":{"text":"Hello"}}"#;
    let length = event.len() + 1;
    for sent in [
        format!("POST / HTTP/1.1\r\nHost: {address}\r\nContent-Length: {length}\r\n\r\n{event}\n"),
        "\u{16}\u{3}\u{1}".into(),
        format!("[{event}]\n"),
        "{\"data\":{}}\n".into(),
        "{\"type\":\"describe\"\n".into(),
        "{\"type\":\"describe\",\"data_length\":-1}\n".into(),
        "{\"type\":\"describe\",\"data_length\":2}\n[]".into(),
    ] {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(sent.as_bytes()).unwrap();
        let mut reply = Vec::new();
        // Closing with unread bytes can reset the connection.
        if let Err(error) = stream.read_to_end(&mut reply) {
            assert_eq!(error.kind(), ErrorKind::ConnectionReset, "{sent}");
        }
        assert!(reply.is_empty(), "{sent}");
    }
    assert_eq!(runner.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn only_what_the_service_offers_is_listed_and_answered() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = |beside| {
        let mut api = full(&runner);
        api.profile.beside = beside;
        api
    };
    let beside = |speech, transcription| Beside {
        speech,
        transcription,
    };
    let parakeet = TranscriptionBackend::Parakeet;
    for (service, hears, speaks, code) in [
        (Service::Modular(api(Beside::ALL)), true, true, None),
        (
            Service::Modular(api(beside(true, false))),
            false,
            true,
            Some("unsupported_profile"),
        ),
        (
            Service::Modular(api(beside(false, true))),
            true,
            false,
            Some("unsupported_profile"),
        ),
        (
            Service::Speech(full(&runner)),
            false,
            true,
            Some("unsupported_profile"),
        ),
        (
            Service::Transcription(full(&runner), parakeet),
            true,
            false,
            Some("unsupported_profile"),
        ),
        (
            Service::Modular(private_default(runner.local_addr().unwrap())),
            true,
            false,
            Some("voice_access_denied"),
        ),
    ] {
        let case = format!("hears {hears}, speaks {speaks}, {code:?}");
        let (_door, _, address) = door(service);
        let mut client = Client::new(address);
        client.send("describe", Value::Null, &[]);
        let (kind, info) = client.next().unwrap();
        assert_eq!(kind, "info");
        assert_eq!(
            info["asr"].as_array().unwrap().len(),
            usize::from(hears),
            "{case}"
        );
        assert_eq!(
            info["tts"].as_array().unwrap().len(),
            usize::from(speaks),
            "{case}"
        );
        if !speaks {
            client.send("synthesize", json!({"text": "Hello"}), &[]);
            assert_eq!(client.refused(), code.unwrap(), "{case}");
        } else if !hears {
            client.start_recording();
            client.send("audio-stop", Value::Null, &[]);
            assert_eq!(client.refused(), code.unwrap(), "{case}");
        }
    }
}

/// Sharing needs a terminal, and a service has none. Even so, nobody without the key finds a
/// shared voice here.
#[test]
fn a_shared_private_voice_is_neither_listed_nor_read() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let (folder, share) = share::granny();
    let listed: Value = serde_json::from_str(&share.listed(TWO_VOICES)).unwrap();
    let id = listed["voices"][2]["id"].as_str().unwrap();
    let mut api = full(&runner);
    api.share = Some(Arc::new(share));
    let (_door, _, address) = door(Service::Modular(api));
    let mut client = Client::new(address);
    client.send("describe", Value::Null, &[]);
    let (_, info) = client.next().unwrap();
    assert_eq!(info["tts"][0]["voices"].as_array().unwrap().len(), 2);
    assert!(!info.to_string().contains("shared"));
    client.send(
        "synthesize",
        json!({"text": "Hi", "voice": {"name": id}}),
        &[],
    );
    let request = String::from_utf8(fixed_post(&accepted(&runner))).unwrap();
    // The runner reads the shared voice only with this header.
    assert!(!request.contains("Boubou-Shared-Voice"), "{request}");
    fs::remove_dir_all(folder.parent().unwrap()).unwrap();
}

#[test]
fn the_whisper_recognizer_is_told_the_language_of_a_recording() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let service = Service::Transcription(full(&runner), TranscriptionBackend::Whisper);
    let (_door, _, address) = door(service);
    let mut client = Client::new(address);
    client.send("describe", Value::Null, &[]);
    let (_, info) = client.next().unwrap();
    let model = &info["asr"][0]["models"][0];
    assert_eq!(model["name"], "whisper-large-v3-turbo");
    assert_eq!(model["languages"].as_array().unwrap().len(), 100);
    client.send("transcribe", json!({"language": "TH"}), &[]);
    client.start_recording();
    client.send("audio-stop", Value::Null, &[]);
    let mut held = accepted(&runner);
    let request = fixed_post(&held);
    let request = String::from_utf8_lossy(&request);
    assert!(
        request.contains("name=\"language\"\r\n\r\nth\r\n"),
        "{request}"
    );
    let answer = r#"{"text":"สวัสดี"}"#;
    write!(held, "{}{answer}", audio(answer.len())).unwrap();
    let heard = client.next().unwrap();
    assert_eq!(heard, ("transcript".into(), json!({"text": "สวัสดี"})));
}

#[test]
fn a_reading_waits_in_the_same_line_as_the_api_and_never_behind_a_conversation() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let (door, links, address) = door(Service::Modular(full(&runner)));
    let speech = json!({"text": "Hello"});
    let host = self::address(&links.here);
    let mut api = TcpStream::connect(host).unwrap();
    write!(
        api,
        "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nContent-Length: 2\r\n\r\n{{}}"
    )
    .unwrap();
    let mut first = accepted(&runner);
    fixed_post(&first);
    let mut client = Client::new(address);
    client.send("synthesize", speech.clone(), &[]);
    let desk = door.desk.upgrade().unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while desk.line.lock().unwrap().len() < 2 {
        assert!(Instant::now() < until, "The reading is not in line");
        thread::sleep(Duration::from_millis(2));
    }
    runner.set_nonblocking(true).unwrap();
    assert_eq!(runner.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    runner.set_nonblocking(false).unwrap();
    write!(first, "{}ab", audio(2)).unwrap();
    drop(first);
    let mut second = accepted(&runner);
    fixed_post(&second);
    write!(second, "{}ab", audio(2)).unwrap();
    for kind in ["audio-start", "audio-chunk", "audio-stop"] {
        assert_eq!(client.next().unwrap().0, kind);
    }
    drop(second);
    let until = Instant::now() + Duration::from_secs(2);
    let visit = loop {
        if let Some(visit) = desk.seat(true) {
            break visit;
        }
        assert!(Instant::now() < until, "The reading kept its seat");
        thread::sleep(Duration::from_millis(2));
    };
    client.send("synthesize", speech, &[]);
    assert_eq!(client.refused(), "busy");
    drop(visit);
}

#[test]
fn a_client_that_leaves_ends_its_reading_and_a_cut_one_is_no_success() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let (_door, _, address) = door(Service::Modular(full(&runner)));
    let mut client = Client::new(address);
    client.send("synthesize", json!({"text": "Hello"}), &[]);
    let mut held = accepted(&runner);
    fixed_post(&held);
    drop(client);
    assert_eq!(
        held.read(&mut [0]).unwrap(),
        0,
        "The runner still works for nobody"
    );

    for reset in [false, true] {
        let mut client = Client::new(address);
        client.send("synthesize", json!({"text": "Hello"}), &[]);
        let mut held = accepted(&runner);
        if reset {
            // Closing with unread bytes resets the connection. The request ends with its JSON.
            let mut request = [0; 4096];
            while !matches!(held.peek(&mut request).unwrap(), n if request[..n].ends_with(b"}")) {
                thread::sleep(Duration::from_millis(1));
            }
        } else {
            fixed_post(&held);
        }
        write!(held, "{}ab", audio(4)).unwrap();
        assert_eq!(client.next().unwrap().0, "audio-start");
        assert_eq!(client.next().unwrap().0, "audio-chunk");
        drop(held);
        assert_eq!(client.refused(), "runner_unavailable", "{reset}");
    }
}

#[test]
fn sizes_silence_and_connections_are_bounded() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let (_door, _, address) = door(Service::Modular(full(&runner)));
    for sent in [
        "{".repeat((64 << 10) + 1),
        "{\"type\":\"describe\",\"data_length\":65537}\n".into(),
        "{\"type\":\"future\",\"payload_length\":65537}\n".into(),
    ] {
        let mut client = Client::new(address);
        client.0.get_mut().write_all(sent.as_bytes()).unwrap();
        assert_eq!(client.refused(), "event_too_large");
    }
    let mut client = Client::new(address);
    let format = r#""rate":16000,"width":2,"channels":1"#;
    writeln!(
        client.0.get_mut(),
        "{{\"type\":\"audio-chunk\",\"data\":{{{format}}},\"payload_length\":26214401}}"
    )
    .unwrap();
    assert_eq!(client.refused(), "body_too_large");
    // What came before counts too, whatever length the next chunk claims.
    for length in [26214400 - 63, u64::MAX] {
        let mut client = Client::new(address);
        client.start_recording();
        writeln!(
            client.0.get_mut(),
            "{{\"type\":\"audio-chunk\",\"data\":{{{format}}},\"payload_length\":{length}}}"
        )
        .unwrap();
        assert_eq!(client.refused(), "body_too_large", "{length}");
    }
    drop(client);

    // Silence ends an idle connection, and is named to a client in the middle of a recording.
    let start = Instant::now();
    let mut idle = Client::new(address);
    let mut client = Client::new(address);
    client.start_recording();
    assert_eq!(client.refused(), "upload_timeout");
    assert!(idle.next().is_none());
    assert!(start.elapsed() >= UPLOAD_IDLE);
}

#[test]
fn ten_clients_are_answered_and_the_next_is_closed_until_one_leaves() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let (_door, _, address) = door(Service::Modular(full(&runner)));
    let mut open: Vec<_> = (0..10).map(|_| Client::new(address)).collect();
    let asks = |client: &mut Client| {
        // The connection over the limit is closed, perhaps before it is written to.
        let _ = client.0.get_mut().write_all(b"{\"type\":\"ping\"}\n");
        client.next().is_some()
    };
    assert!(open.iter_mut().all(asks));
    assert!(!asks(&mut Client::new(address)));
    drop(open.pop());
    let until = Instant::now() + Duration::from_secs(1);
    while !asks(&mut Client::new(address)) {
        assert!(Instant::now() < until, "The place was not given back");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn stopping_ends_recordings_and_readings_and_releases_the_port() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let (door, _, address) = door(Service::Modular(full(&runner)));
    let desk = door.desk.clone();
    let mut reading = Client::new(address);
    reading.send("synthesize", json!({"text": "Hello"}), &[]);
    let held = accepted(&runner);
    fixed_post(&held);
    let mut recording = Client::new(address);
    recording.start_recording();
    // The answer shows that the audio before it has arrived.
    recording.send("ping", Value::Null, &[]);
    recording.next().unwrap();
    let mut idle = Client::new(address);
    idle.send("ping", Value::Null, &[]);
    idle.next().unwrap();
    let ended = thread::spawn(move || (recording.refused(), reading.refused(), idle.next()));
    drop(door);
    let (recording, reading, idle) = ended.join().unwrap();
    assert_eq!((&*recording, &*reading), ("shutting_down", "shutting_down"));
    assert!(idle.is_none());
    assert_eq!(desk.strong_count(), 0);
    assert!(TcpStream::connect(address).is_err());
}

#[test]
fn the_port_needs_a_service_without_required_keys_and_stays_on_this_computer() {
    use clap::Parser;
    let parse = |flags: &str| {
        let line = format!("boubou serve {} {flags}", crate::profiles::DEFAULT.id);
        crate::Cli::try_parse_from(line.split_whitespace())
    };
    let options = |flags: &str| match parse(flags).unwrap().command {
        Some(crate::Action::Serve { door, .. }) => door,
        _ => unreachable!(),
    };
    assert!(options("--headless").wyoming_port.is_none());
    let chosen = options("--headless --wyoming-port 10300");
    assert_eq!(chosen.wyoming_port, Some(10300));
    assert_eq!(
        chosen.command_flags(false),
        " --headless --wyoming-port 10300"
    );
    for (flags, reason) in [
        ("--wyoming-port 10300", "--headless"),
        (
            "--headless --require-key --wyoming-port 10300",
            "--require-key",
        ),
        ("--headless --wyoming-port 0.0.0.0:10300", "127.0.0.1 alone"),
        ("--headless --wyoming-port 192.168.1.20", "127.0.0.1 alone"),
        ("--headless --wyoming-port 70000", "give only a port"),
    ] {
        let error = parse(flags).err().unwrap().to_string();
        assert!(error.contains(reason), "{flags}: {error}");
    }

    let cache = cache();
    let taken = wyoming::listen(0).unwrap();
    assert!(taken.local_addr().unwrap().ip().is_loopback());
    let port = taken.local_addr().unwrap().port();
    let fails = |options: Options, reason: &str| {
        let error = options.check(&cache, true).unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
    };
    let busy = || options(&format!("--port 0 --headless --wyoming-port {port}"));
    let step = format!("Cannot listen on port {port} for Wyoming");
    fails(busy(), &step);
    drop(taken);
    let step = "--wyoming-port needs speech or transcription in --apis.";
    fails(busy().beside_realtime(false, false), step);
    let same = format!("--port {port} --headless --wyoming-port {port}");
    for flags in [same.clone(), format!("{same} --lan")] {
        fails(options(&flags), "--port and --wyoming-port must differ.");
    }
    busy().check(&cache, true).unwrap();
}

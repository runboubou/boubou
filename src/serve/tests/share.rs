use super::*;
use crate::library;

/// A library with the private voice `granny`, and what a start with `--share-voice granny` shares.
pub(super) fn granny() -> (std::path::PathBuf, Share) {
    let folder = cache().join("voices");
    library::keep(&folder, "granny", "en");
    let voice = library::read(Some(folder.clone()), "granny").unwrap();
    (folder, Share::new(&voice).unwrap())
}

#[test]
fn a_shared_voice_gets_a_random_id_and_says_nothing_else_about_itself() {
    let (folder, first) = granny();
    let voice = library::read(Some(folder.clone()), "granny").unwrap();
    let second = Share::new(&voice).unwrap();
    let list: serde_json::Value = serde_json::from_str(&first.listed(VOICES)).unwrap();
    let id = list["voices"][1]["id"].as_str().unwrap();
    let digits = id.strip_prefix("shared-").unwrap();
    assert!(digits.len() == 8 && digits.bytes().all(|digit| digit.is_ascii_hexdigit()));
    assert_ne!(first.listed(VOICES), second.listed(VOICES));
    assert_eq!(
        list,
        serde_json::json!({"voices": [{"id": "default"}, {
            "id": id, "name": "Shared voice", "languages": [{"code": "en", "title": "English"}],
        }]})
    );
    assert_eq!(
        first.ready().join("\n"),
        format!(
            "Sharing a private voice as {id} (English, read by Qwen3-TTS).\n\
             Anyone with the key can have it read any text. Press W to stop sharing it."
        )
    );
    fs::remove_dir_all(folder.parent().unwrap()).unwrap();
}

#[test]
fn only_a_request_with_the_key_reaches_the_shared_voice() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let address_of_runner = runner.local_addr().unwrap();
    let (received, arrived) = mpsc::channel();
    thread::spawn(move || {
        for mut stream in runner.incoming().flatten() {
            received.send(fixed_post(&stream)).unwrap();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nRIFF");
        }
    });
    let (folder, share) = granny();
    let share = Arc::new(share);
    for require_key in [false, true] {
        let mut api = offers(address_of_runner).unwrap();
        api.share = Some(share.clone());
        let cache = cache();
        let (_door, links) = loopback(&cache, Some(api), require_key);
        fs::remove_dir_all(cache).unwrap();
        let link = &links.here;
        let with_key = format!("Authorization: Bearer {}\r\n", key(link));
        for (credential, has_key) in [
            (with_key.as_str(), true),
            ("", false),
            ("Authorization: Bearer unused\r\n", false),
        ] {
            let case = format!("require_key {require_key}, {credential:?}");
            let ask = |line: &str, rest: &str| {
                let host = address(link);
                let reply = request(
                    link,
                    &format!("{line} HTTP/1.1\r\nHost: {host}\r\n{credential}{rest}"),
                );
                assert!(!reply.contains("granny"), "{case}: {reply}");
                reply
            };
            let list = ask("GET /v1/audio/voices", "\r\n");
            // A client cannot claim the key itself.
            let body = "Boubou-Shared-Voice: live\r\nContent-Length: 2\r\n\r\n{}";
            let posts = ["/v1/audio/speech", "/v1/audio/transcriptions"]
                .map(|path| (path, ask(&format!("POST {path}"), body)));
            if require_key && !has_key {
                api_refusal(&list, 401, "invalid_api_key");
                for (_, reply) in posts {
                    api_refusal(&reply, 401, "invalid_api_key");
                }
                continue;
            }
            let expected = if has_key {
                share.listed(VOICES)
            } else {
                VOICES.to_owned()
            };
            assert!(list.ends_with(&expected), "{case}: {list}");
            for (path, reply) in posts {
                assert!(reply.ends_with("RIFF"), "{case}: {reply}");
                let sent = arrived.recv_timeout(Duration::from_secs(5)).unwrap();
                let sent = String::from_utf8(sent).unwrap().to_lowercase();
                assert!(sent.starts_with(&format!("post {path} ")), "{sent}");
                let shares = usize::from(has_key && path == "/v1/audio/speech");
                assert_eq!(
                    sent.matches("boubou-shared-voice: live\r\n").count(),
                    shares,
                    "{case}: {sent}"
                );
            }
        }
    }
    assert!(arrived.try_recv().is_err());
    fs::remove_dir_all(folder.parent().unwrap()).unwrap();
}

/// A runner that confirms once `clears` is set that it has cleared the voice, and hands every
/// other request to the test.
struct Runner {
    address: SocketAddr,
    clears: Arc<AtomicBool>,
    requests: Receiver<(String, TcpStream)>,
}

impl Runner {
    fn start(clears: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let clears = Arc::new(AtomicBool::new(clears));
        let (received, requests) = mpsc::channel();
        let confirms = clears.clone();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                let mut request = String::from_utf8(request).unwrap();
                assert!(request.contains(RUNNER_KEY));
                if request.starts_with("POST /private/forget ") {
                    let status = match confirms.load(Ordering::SeqCst) {
                        true => "204 No Content",
                        false => "503 Service Unavailable",
                    };
                    write!(stream, "HTTP/1.1 {status}\r\n\r\n").unwrap();
                    continue;
                }
                let mut body = [0; 2];
                stream.read_exact(&mut body).unwrap();
                request.push_str(str::from_utf8(&body).unwrap());
                let _ = received.send((request, stream));
            }
        });
        Self {
            address,
            clears,
            requests,
        }
    }

    fn api(&self, share: &Arc<Share>) -> Api {
        Api {
            share: Some(share.clone()),
            stuck: Some(Arc::default()),
            ..offers(self.address).unwrap()
        }
    }

    /// The next reading that reaches the runner, whose voice the gateway must call `state`.
    fn reading(&self, state: &str) -> TcpStream {
        let (request, stream) = self.requests.recv_timeout(Duration::from_secs(5)).unwrap();
        let header = format!("Boubou-Shared-Voice: {state}\r\n");
        assert!(request.contains(&header), "{request}");
        assert_eq!(request.matches("Boubou-Shared-Voice").count(), 1);
        assert!(request.ends_with("\r\n\r\n{}"), "{request}");
        stream
    }
}

fn sharing(runner: &Runner) -> (std::path::PathBuf, Arc<Share>, Door, String) {
    let (folder, share) = granny();
    let share = Arc::new(share);
    let cache = cache();
    let (door, links) = loopback(&cache, Some(runner.api(&share)), true);
    fs::remove_dir_all(cache).unwrap();
    (folder, share, door, links.here)
}

fn withdraw(door: &Door) {
    door.sharing.as_ref().unwrap().0.stop();
}

fn told(door: &Door) -> &'static str {
    let (_, news) = door.sharing.as_ref().unwrap();
    news.recv_timeout(Duration::from_secs(5)).unwrap()
}

/// Sends a reading with the key.
fn reads(link: &str) -> TcpStream {
    let mut client = TcpStream::connect(address(link)).unwrap();
    let timeout = Some(Duration::from_secs(5));
    client.set_read_timeout(timeout).unwrap();
    write!(
        client,
        "POST /v1/audio/speech HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\n\r\n{{}}",
        key(link)
    )
    .unwrap();
    client
}

fn list(link: &str) -> String {
    let auth = format!("Authorization: Bearer {}", key(link));
    let reply = request(
        link,
        &format!("GET /v1/audio/voices HTTP/1.1\r\n{auth}\r\n\r\n"),
    );
    reply.split_once("\r\n\r\n").unwrap().1.to_owned()
}

/// Whether the other side closed the connection. It may have closed it with bytes left unread.
fn closed(stream: &mut TcpStream) -> bool {
    match stream.read(&mut [0]) {
        Ok(read) => read == 0,
        Err(error) => error.kind() == ErrorKind::ConnectionReset,
    }
}

const STOPPED: &str = "Stopped sharing. New requests for the voice are refused.";
const CLEARED: &str =
    "The voice runner has cleared the recording. To share again, restart with --share-voice.";

#[test]
fn a_withdrawn_voice_is_refused_to_waiting_and_new_requests_but_others_go_on() {
    let runner = Runner::start(true);
    let (folder, share, door, link) = sharing(&runner);
    assert_eq!(list(&link), share.listed(VOICES));
    // A reading in a built-in voice.
    let mut first = reads(&link);
    let mut speaking = runner.reading("live");
    write!(
        speaking,
        "HTTP/1.1 200 OK\r\nBoubou-Voice: default\r\nContent-Length: 8\r\n\r\nRIFF"
    )
    .unwrap();
    let mut heard = Vec::new();
    while !heard.ends_with(b"RIFF") {
        let mut byte = [0];
        first.read_exact(&mut byte).unwrap();
        heard.push(byte[0]);
    }
    let waiting = reads(&link);
    let until = Instant::now() + Duration::from_secs(5);
    while door.desk.upgrade().unwrap().line.lock().unwrap().len() < 2 {
        assert!(Instant::now() < until, "It never waited");
        thread::sleep(Duration::from_millis(2));
    }
    withdraw(&door);
    assert_eq!(list(&link), VOICES);
    assert_eq!([told(&door), told(&door)], [STOPPED, CLEARED]);
    speaking.write_all(b"last").unwrap();
    drop(speaking);
    let mut rest = Vec::new();
    first.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"last");
    drop(first);
    for mut client in [waiting, reads(&link)] {
        let mut refusing = runner.reading("withdrawn");
        write!(
            refusing,
            "HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\n\r\n"
        )
        .unwrap();
        drop(refusing);
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 409 "), "{reply}");
    }
    // Pressing W again only says so.
    withdraw(&door);
    assert_eq!(told(&door), "The voice is no longer shared.");
    fs::remove_dir_all(folder.parent().unwrap()).unwrap();
}

#[test]
fn withdrawing_cuts_a_shared_reading_that_has_begun() {
    for framing in ["Transfer-Encoding: chunked", "Content-Length: 1000"] {
        let runner = Runner::start(true);
        let (folder, share, door, link) = sharing(&runner);
        let mut client = reads(&link);
        let mut speaking = runner.reading("live");
        // The name of the voice arrives in two parts, after the status line.
        let id = share.listed(VOICES);
        let at = id.find("shared-").unwrap();
        let (one, two) = id[at..at + 15].split_at(9);
        write!(
            speaking,
            "HTTP/1.1 200 OK\r\n{framing}\r\nBoubou-Voice: {one}"
        )
        .unwrap();
        thread::sleep(Duration::from_millis(50));
        write!(speaking, "{two}\r\n\r\n3\r\nabc\r\n").unwrap();
        let mut heard = Vec::new();
        while !heard.ends_with(b"abc\r\n") {
            let mut byte = [0];
            client.read_exact(&mut byte).unwrap();
            heard.push(byte[0]);
        }
        withdraw(&door);
        // Neither side ends normally, although the runner still has audio to send. A silent
        // runner would end the reading too, but only after RUNNER_IDLE.
        let soon = Some(Duration::from_secs(1));
        client.set_read_timeout(soon).unwrap();
        assert!(closed(&mut client), "{framing}");
        speaking
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert!(closed(&mut speaking), "{framing}");
        assert_eq!([told(&door), told(&door)], [STOPPED, CLEARED]);
        fs::remove_dir_all(folder.parent().unwrap()).unwrap();
    }
}

#[test]
fn a_reading_that_starts_after_the_withdrawal_sends_no_audio() {
    let runner = Runner::start(true);
    let (folder, share, door, link) = sharing(&runner);
    let mut client = reads(&link);
    let mut speaking = runner.reading("live");
    let id = share.listed(VOICES);
    let at = id.find("shared-").unwrap();
    withdraw(&door);
    // The runner sends the whole head at once.
    let start = format!(
        "HTTP/1.1 200 OK\r\nBoubou-Voice: {}\r\nContent-Length: 8\r\n\r\nRIFF",
        &id[at..at + 15]
    );
    speaking.write_all(start.as_bytes()).unwrap();
    let mut reply = String::new();
    client.read_to_string(&mut reply).unwrap();
    api_refusal(&reply, 409, "voice_unavailable");
    assert!(!reply.contains("RIFF"), "{reply}");
    fs::remove_dir_all(folder.parent().unwrap()).unwrap();
}

#[test]
fn a_voice_that_the_runner_refuses_is_no_longer_shared() {
    let runner = Runner::start(true);
    let (folder, share, door, link) = sharing(&runner);
    let mut client = reads(&link);
    let mut refusing = runner.reading("live");
    write!(
        refusing,
        "HTTP/1.1 409 Conflict\r\nContent-Length: 0\r\n\r\n"
    )
    .unwrap();
    drop(refusing);
    let mut reply = String::new();
    client.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 409 "), "{reply}");
    let refused =
        "The voice runner can no longer read the shared voice, so it is no longer shared.";
    assert_eq!([told(&door), told(&door)], [refused, CLEARED]);
    assert!(!share.on());
    assert_eq!(list(&link), VOICES);
    fs::remove_dir_all(folder.parent().unwrap()).unwrap();
}

#[test]
fn a_runner_that_does_not_confirm_is_replaced_and_the_next_one_still_refuses() {
    let runner = Runner::start(false);
    let (folder, share, door, link) = sharing(&runner);
    let stuck = |door: &Door| {
        let service = door.desk.upgrade().unwrap().service();
        let stuck = service.api().unwrap().stuck.clone().unwrap();
        stuck.load(Ordering::SeqCst)
    };
    withdraw(&door);
    let unconfirmed =
        "The voice runner did not confirm that it cleared the recording. Boubou is replacing it.";
    assert_eq!([told(&door), told(&door)], [STOPPED, unconfirmed]);
    let until = Instant::now() + Duration::from_secs(5);
    while !stuck(&door) {
        assert!(Instant::now() < until, "Nothing replaces it");
        thread::sleep(Duration::from_millis(2));
    }
    let next = Runner::start(false);
    let service = Service::Modular(next.api(&share));
    door.replace(service, &AtomicBool::new(false), || Ok(()))
        .unwrap();
    // It is asked, but only one runner is replaced for this.
    thread::sleep(WAITING * 5);
    assert!(!stuck(&door));
    next.clears.store(true, Ordering::SeqCst);
    assert_eq!(told(&door), CLEARED);
    let _client = reads(&link);
    next.reading("withdrawn");
    assert_eq!(list(&link), VOICES);
    fs::remove_dir_all(folder.parent().unwrap()).unwrap();
}

#[test]
fn a_changed_file_ends_the_sharing_while_nothing_is_read() {
    type Change = fn(&Path);
    let changes: [(&str, Change); 3] = [
        ("recorded again", |folder| {
            library::keep(folder, "granny", "en")
        }),
        ("renamed", |folder| {
            fs::rename(folder.join("granny.wav"), folder.join("grandma.wav")).unwrap()
        }),
        ("missing words", |folder| {
            fs::remove_file(folder.join("granny.json")).unwrap()
        }),
    ];
    for (name, change) in changes {
        let runner = Runner::start(true);
        let (folder, share, door, link) = sharing(&runner);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(list(&link), share.listed(VOICES), "{name}");
        change(&folder);
        let until = Instant::now() + Duration::from_secs(2);
        while list(&link) != VOICES {
            assert!(Instant::now() < until, "{name} was not noticed");
            thread::sleep(Duration::from_millis(5));
        }
        let changed = "The shared voice's files changed, so it is no longer shared. Restart with --share-voice to share the new version.";
        assert_eq!([told(&door), told(&door)], [changed, CLEARED], "{name}");
        fs::remove_dir_all(folder.parent().unwrap()).unwrap();
    }
}

#[test]
fn w_is_a_command_only_while_a_voice_is_shared() {
    let shares = |sharing: bool, reads: &[&[u8]]| {
        let mut input = approval::Input::default();
        let mut commands = 0;
        let keys = reads.iter().map(|keys| {
            input.read(keys, sharing, |key| {
                let managed = sharing && matches!(key, b'w' | b'W');
                commands += usize::from(managed);
                managed
            })
        });
        let last = keys.last().unwrap();
        (last, commands)
    };
    for key in [b"w", b"W"] {
        assert_eq!(shares(true, &[key]), (Key::Menu, 1));
        // Esc pauses a phone call first.
        assert_eq!(shares(true, &[b"\x1b", key]), (Key::Menu, 1));
        assert_eq!(shares(false, &[key]), (Key::Plain(key[0]), 0));
        assert_eq!(shares(false, &[b"\x1b", key]), (Key::Ignore, 0));
    }
}

#[test]
fn w_answers_no_question_about_a_robot() {
    crate::tests::hang_up_with_input(
        "serve::tests::share::w_answers_no_question_about_a_robot",
        b"",
        &[
            // What follows W in the same read is no answer either.
            ("Remember until revoked (R)", b"wy"),
            ("has cleared the recording", b""),
            ("asked again", b"y"),
            ("answer received", b""),
        ],
        || {
            let runner = Runner::start(true);
            let (folder, share) = granny();
            let cache = cache();
            let share = Arc::new(share);
            let (door, _) = lan(&cache, Some(runner.api(&share)), false);
            let answer = queue_robot(&door, WS);
            let (mut since, mut shown) = (None, false);
            let result = door.wait(&AtomicBool::new(false), || {
                if let Some(decision) = door.approvals.get(WS) {
                    assert_eq!(decision, Decision::UntilExit);
                    eprintln!("answer received");
                } else if !share.on() {
                    assert!(answer.try_recv().is_err());
                    // By now the terminal has said everything and shows the question again.
                    let since = since.get_or_insert_with(Instant::now);
                    if !shown && since.elapsed() > Duration::from_secs(1) {
                        eprintln!("asked again\r");
                        shown = true;
                    }
                }
                Ok(())
            });
            assert_eq!(answer.recv()?.unwrap().decision, Decision::UntilExit);
            fs::remove_dir_all(cache)?;
            fs::remove_dir_all(folder.parent().unwrap())?;
            result.map(drop)
        },
    );
}

#[test]
fn w_stops_sharing_during_a_phone_call() {
    crate::tests::hang_up_with_input(
        "serve::tests::share::w_stops_sharing_during_a_phone_call",
        b"",
        &[
            ("Ctrl+C exits", b"\x1b"),
            ("Paused", b"w"),
            ("Stopped sharing. New requests", b""),
            ("has cleared the recording", b""),
        ],
        || {
            let runner = Runner::start(true);
            let (folder, share) = granny();
            let share = Arc::new(share);
            let cache = cache();
            let (door, link) = lan(&cache, Some(runner.api(&share)), false);
            let mut page = talk(&link, key(&link), lan_tls(&cache, &link))?;
            let stopped = AtomicBool::new(false);
            let (mut audio, captured) = door.wait(&stopped, || Ok(()))?.unwrap().start();
            let result = crate::live::converse(
                crate::live::Model::liquid(&mut crate::tests::ScriptedChat::default()),
                &mut audio,
                &captured,
                &stopped,
                false,
                None,
                Some(&door),
            );
            assert!(!share.on());
            // The call went on.
            audio.enqueue(&[17])?;
            while page.read()?.into_data().as_ref() != [17, 0] {}
            fs::remove_dir_all(cache)?;
            fs::remove_dir_all(folder.parent().unwrap())?;
            result
        },
    );
}

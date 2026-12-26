use super::*;
use boubou_runtime::{
    Runtime,
    models::catalog::{Model, RECOGNIZER},
    workers::unix::Server,
};
use std::{os::fd::AsRawFd, sync::atomic::AtomicBool};

const POCKET: &str = "pocket-tts:english_2026-10";

/// A fake worker of its own in `folder`, already started as the runtime would start it.
fn worker(folder: &Path, realtime: bool) -> Server {
    fs::create_dir_all(folder).unwrap();
    let mut command = Server::command("python3");
    command
        .args(["-I", "-B", "-c", crate::host::tests::FAKE_RUNNER])
        .arg(folder)
        .arg("r");
    let (patience, stopped) = (Duration::from_secs(8), AtomicBool::new(false));
    if realtime {
        Server::start(command, patience, false, &stopped).unwrap().0
    } else {
        Server::start_transcription(command, patience, &stopped).unwrap()
    }
}

/// The process id of the worker in `folder`.
fn pid(folder: &Path) -> String {
    fs::read_to_string(folder.join("starts"))
        .unwrap()
        .trim()
        .into()
}

fn talk(link: &str) -> tungstenite::Result<Page> {
    let url = format!("ws://{}/v1/realtime?model={POCKET}", address(link));
    let (page, reply) =
        tungstenite::client(url, TcpStream::connect(address(link))?).map_err(|e| match e {
            tungstenite::HandshakeError::Failure(error) => error,
            tungstenite::HandshakeError::Interrupted(_) => unreachable!("blocking socket"),
        })?;
    assert_eq!(reply.headers()["Boubou-Model"], POCKET);
    page.get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    Ok(page)
}

fn read(page: &mut Page) -> String {
    page.read().unwrap().to_text().unwrap().to_owned()
}

fn transcribe(link: &str) -> String {
    let body = format!(
        "--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\nRIFF\r\n\
         --x\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{RECOGNIZER}\r\n--x--\r\n"
    );
    request(
        link,
        &format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {}\r\nContent-Type: multipart/form-data; boundary=x\r\nContent-Length: {}\r\n\r\n{body}",
            address(link),
            body.len()
        ),
    )
}

#[test]
fn a_file_is_transcribed_on_its_own_worker_while_realtime_talks() {
    let root = cache();
    let (voice, hearing) = (root.join("realtime"), root.join("transcription"));
    let model = Model::select("realtime", POCKET).expect("Pocket is a Realtime preset");
    let workers = vec![
        (model, worker(&voice, true)),
        (Model::Transcription, worker(&hearing, false)),
    ];
    let runtime = Arc::new(Runtime::with_workers(&root.join("cache"), workers));
    let service = Service::Local(runtime.clone(), None);
    let door = Door::bind(
        0,
        &root.join("cache"),
        None,
        service,
        None,
        false,
        true,
        Ink::default(),
    )
    .unwrap();
    let link = door.links.here.clone();
    let (talker, listener) = (pid(&voice), pid(&hearing));
    let preflight = request(
        &link,
        &format!(
            "OPTIONS /v1/audio/voices HTTP/1.1\r\nHost: {}\r\nOrigin: null\r\n\r\n",
            address(&link)
        ),
    );
    assert!(preflight.contains("Access-Control-Allow-Methods: GET, POST"));
    assert!(preflight.contains("Boubou-Voice-Key"));

    let (stt, llm, tts) = boubou_runtime::models::catalog::components(POCKET);
    let query = format!("?tts={tts}&stt={stt}&llm={llm}");
    assert_eq!(
        status(realtime(
            &link,
            &format!("{query}&model=missing"),
            None,
            None
        )),
        400
    );
    let mut page = realtime(&link, &query, None, None).unwrap();
    page.get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    assert!(read(&mut page).contains(&talker));
    page.send(
        r#"{"type":"session.update","session":{"audio":{"output":{"voice":"alba"}}}}"#.into(),
    )
    .unwrap();
    let updated = read(&mut page);
    assert!(
        updated.contains("session.updated") && updated.contains("alba"),
        "{updated}"
    );

    // The file goes to the other worker while the conversation holds its own.
    let heard = transcribe(&link);
    assert!(
        heard.starts_with("HTTP/1.1 200 ") && heard.ends_with(&listener),
        "{heard}"
    );
    assert_ne!(talker, listener);
    assert_eq!(status(talk(&link)), 409);
    // Whole, because the worker reads the file as soon as it appears.
    fs::write(voice.join("next"), r#"{"type":"still.here"}"#).unwrap();
    fs::rename(voice.join("next"), voice.join("events")).unwrap();
    assert!(read(&mut page).contains("still.here"));

    // Ending the conversation leaves the recognizer, and each worker serves again.
    drop(page);
    let heard = transcribe(&link);
    assert!(
        heard.starts_with("HTTP/1.1 200 ") && heard.ends_with(&listener),
        "{heard}"
    );
    let mut again = once_free(|| talk(&link));
    assert!(read(&mut again).contains(&talker));
    // Closing the gateway ends the conversation before its worker can report idle.
    let stopping = thread::spawn(move || drop(door));
    assert!(matches!(
        again.read().unwrap(),
        tungstenite::Message::Close(_)
    ));
    drop(again);
    stopping.join().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(&runtime) > 1 {
        assert!(Instant::now() < deadline, "The service kept the runtime");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(runtime.state(model).1 && runtime.state(Model::Transcription).1);
    runtime.expire(Instant::now() + Duration::from_secs(301));
    assert!(!runtime.state(model).1 && !runtime.state(Model::Transcription).1);
    drop(runtime);
    for folder in [&voice, &hearing] {
        assert!(!folder.join("overlap").exists(), "two runners at once");
        let lock = fs::File::open(folder.join("lock")).unwrap();
        let free = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(free, 0, "a worker process is left");
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn native_audio_commits_after_pcm_and_finishes_only_after_reset() -> Result<()> {
    use crate::test_support::{loaded_reader, passed_alone, responding_to_speech};
    use boubou_runtime::{Cancelled, models::catalog};
    if responding_to_speech()? || passed_alone() {
        return Ok(());
    }
    let binding = catalog::speech(POCKET, None).unwrap();
    let model = Model::Speech(binding);
    for failure in ["dirty", "no audio", "cancel"] {
        let root = cache();
        let runtime = Arc::new(Runtime::with_workers(
            &root,
            vec![(model, loaded_reader()?)],
        ));
        let service = Service::Local(runtime.clone(), None);
        let door = Door::bind(0, &root, None, service, None, false, true, Ink::default())?;
        let link = &door.links.here;
        let post = |text, stream| {
            let body = serde_json::json!({"model": POCKET, "input": text, "response_format": "pcm", "stream": stream}).to_string();
            format!(
                "POST /v1/audio/speech HTTP/1.1\r\nHost: {}\r\nOrigin: null\r\nAuthorization: Bearer {}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                address(link),
                key(link),
                body.len()
            )
        };
        let read = |text, stream| request(link, &post(text, stream));
        let first = read("clean", true);
        assert!(first.contains("Boubou-Backend: xn\r\n"));
        assert!(first.ends_with("2\r\n\x01\x02\r\n0\r\n\r\n"));
        // A legacy HTTP caller cannot take the idle native worker.
        assert!(runtime.run(model, None, &AtomicBool::new(false)).is_err());
        assert!(read("clean", false).ends_with("Content-Length: 2\r\n\r\n\x01\x02"));
        match failure {
            "dirty" => {
                let cut = read(failure, true);
                assert!(cut.starts_with("HTTP/1.1 200 ") && cut.ends_with("2\r\n\x01\x02\r\n"));
            }
            "no audio" => api_error(&read(failure, true), 500, "inference_failed"),
            _ => {
                // Queue the entire request and EOF before the gateway reads anything.
                // Dispatching "no audio" would retire this healthy worker.
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
                let mut client = TcpStream::connect(listener.local_addr()?)?;
                client.write_all((post("no audio", false) + &"\r\n".repeat(2048)).as_bytes())?;
                client.shutdown(Shutdown::Write)?;
                accept(listener.accept()?.0, &door.desk.upgrade().unwrap())?;
                assert!(runtime.state(model).1);

                let left = std::cell::Cell::new(false);
                let reading = runtime.speak(binding, "clean", &|| {
                    ensure!(!left.replace(true), Cancelled);
                    Ok(())
                });
                assert!(reading.err().unwrap().is::<Cancelled>());
            }
        }
        assert!(!runtime.state(model).1);
        drop(door);
        fs::remove_dir_all(root)?;
    }
    Ok(())
}

use super::*;
use crate::shared::link::{Game, Ready};
use crate::windows::capture::hold::Outcome;
use crate::windows::console::{
    self,
    held::{Edge, Hands, Held, Scripted},
};
use crate::windows::turn::{Conversation, FakeSink, Output, Spoken};
use cpal::{InputCallbackInfo, InputStreamTimestamp, SampleFormat, SupportedBufferSize};
use std::net::Ipv4Addr;
use std::sync::Mutex;

const SOURCE: u64 = 2;
const PERIOD_NS: u64 = 62_500;
const HOLD_NS: u64 = 30_000_000_000;

fn capture_from(source: u64) -> Hold {
    let config = cpal::SupportedStreamConfig::new(
        1,
        16_000,
        SupportedBufferSize::Unknown,
        SampleFormat::I16,
    );
    Hold::new(source, &config).unwrap()
}

fn capture() -> Hold {
    capture_from(SOURCE)
}

fn push(hold: &mut Hold, press: Press, now: Instant, offset: u64, pcm: &[i16]) {
    let end = offset + pcm.len() as u64 * PERIOD_NS;
    let info = InputCallbackInfo::new(InputStreamTimestamp {
        capture: StreamInstant::from_nanos(offset),
        callback: StreamInstant::from_nanos(end),
    });
    hold.push(press, pcm, &info, now + Duration::from_nanos(end));
}

fn finish<'a>(hold: &'a mut Hold, press: Press, now: Instant, pcm: &[i16]) -> Recording<'a> {
    let end = pcm.len() as u64 * PERIOD_NS;
    let stopped = now + Duration::from_nanos(end);
    assert!(end <= HOLD_NS);
    for (i, chunk) in pcm.chunks(16_000).enumerate() {
        let offset = i as u64 * 1_000_000_000;
        if end < HOLD_NS && offset + chunk.len() as u64 * PERIOD_NS == end {
            hold.release(press, stopped, StreamInstant::from_nanos(end));
        }
        push(hold, press, now, offset, chunk);
    }
    let Outcome::Recording(recording) = hold.poll(stopped) else {
        panic!("The synthetic hold did not finalize");
    };
    recording
}

fn start_hold(session: &mut Configured, hold: &mut Hold, now: Instant) -> PressPermit {
    session
        .begin_hold(
            hold,
            SOURCE,
            now,
            StreamInstant::ZERO,
            StreamInstant::from_nanos(HOLD_NS),
        )
        .unwrap()
        .unwrap()
}

fn paired_session(expected: Vec<Vec<i16>>) -> (Configured, JoinHandle<()>) {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde_json::json;
    use std::net::TcpListener;
    use tungstenite::Message;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        let mut ws = tungstenite::accept(stream).unwrap();
        let session = json!({"type":"session.created","session":{"id":"fixture-audio"}});
        ws.send(Message::Text(session.to_string().into())).unwrap();
        let update: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        let ack = json!({"type":"session.updated","session":{
            "id":"fixture-audio","audio":update["session"]["audio"]
        }});
        ws.send(Message::Text(ack.to_string().into())).unwrap();
        for pcm in expected {
            for chunk in pcm.chunks(8_000) {
                let event: Value =
                    serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(event["type"], "input_audio_buffer.append");
                let bytes = STANDARD.decode(event["audio"].as_str().unwrap()).unwrap();
                assert!(
                    bytes
                        .into_iter()
                        .eq(chunk.iter().flat_map(|sample| sample.to_le_bytes()))
                );
            }
            assert_eq!(
                ws.read().unwrap().to_text().unwrap(),
                r#"{"type":"boubou.input_audio_boundary"}"#
            );
        }
        let event: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(event["type"], "fixture.finished");
    });
    let connection = Connection::connect(
        TcpStream::connect(address).unwrap(),
        address,
        "private-fixture-audio",
        Some(30_000),
        Some(Instant::now() + Duration::from_secs(5)),
        || Ok(()),
    )
    .unwrap();
    (
        Configured {
            connection,
            identity: next_identity().unwrap(),
            expected: None,
        },
        server,
    )
}

#[test]
fn finalized_holds_require_a_current_one_use_authorization() {
    let mut pcm = vec![i16::MIN; 480_000];
    pcm[8_000..40_000].fill(0);
    pcm[479_999] = i16::MAX;
    let mut manual_pcm = vec![-19; 16_001];
    manual_pcm[16_000] = i16::MAX;
    let (mut session, peer) = paired_session(vec![pcm.clone(), manual_pcm.clone()]);
    let now = Instant::now();
    let mut hold = capture();
    let current = start_hold(&mut session, &mut hold, now);
    assert!(matches!(hold.poll(now), Outcome::Pending));

    let press = current.press();
    let mut wrong_owner = press;
    wrong_owner.owner += 1;
    let mut wrong_source = press;
    wrong_source.source += 1;
    assert!(
        session
            .begin_hold(
                &mut hold,
                wrong_source.source,
                now,
                StreamInstant::ZERO,
                StreamInstant::from_nanos(HOLD_NS),
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(session.expected.as_ref().unwrap().press(), press);
    assert!(!current.revoked());
    for wrong in [
        wrong_owner,
        wrong_source,
        Press::issue(press.owner, press.source).unwrap(),
    ] {
        let mut stale = capture_from(wrong.source);
        assert!(
            stale
                .begin(
                    wrong,
                    now,
                    StreamInstant::ZERO,
                    StreamInstant::from_nanos(HOLD_NS)
                )
                .unwrap()
        );
        let recording = finish(&mut stale, wrong, now, &[55]);
        assert_eq!(
            session
                .send_recording(recording, || Some(press), &|| Ok(()))
                .unwrap(),
            Delivery::Discarded
        );
    }
    let recording = finish(&mut hold, press, now, &pcm);
    assert_eq!(
        session
            .send_recording(recording, || Some(press), &|| Ok(()))
            .unwrap(),
        Delivery::Written
    );
    let limit = now + Duration::from_secs(30);

    let mut prior = capture();
    for (i, current_press) in [None, Some(press)].into_iter().enumerate() {
        let started = limit + Duration::from_secs(i as u64);
        let permit = start_hold(&mut session, &mut prior, started);
        assert!(!permit.revoked());
        let recording = finish(&mut prior, permit.press(), started, &[54]);
        assert_eq!(
            session
                .send_recording(recording, || current_press, &|| Ok(()))
                .unwrap(),
            Delivery::Discarded
        );
        assert!(session.expected.is_none());
    }

    let next = limit + Duration::from_secs(2);
    let revoked = start_hold(&mut session, &mut prior, next);
    let recording = finish(&mut prior, revoked.press(), next, &[56]);
    assert_eq!(
        session
            .send_recording(
                recording,
                || {
                    revoked.revoke();
                    Some(revoked.press())
                },
                &|| Ok(())
            )
            .unwrap(),
        Delivery::Discarded,
    );
    assert!(session.expected.is_none());

    let later = next + Duration::from_secs(1);
    let superseded = start_hold(&mut session, &mut prior, later);
    let old_recording = finish(&mut prior, superseded.press(), later, &[57]);
    let mut newer = capture();
    let last = start_hold(&mut session, &mut newer, later);
    assert!(superseded.revoked());
    // The full-length hold still awaits its release while the newer permit is live.
    assert!(
        session
            .begin_hold(
                &mut hold,
                SOURCE,
                later,
                StreamInstant::ZERO,
                StreamInstant::from_nanos(HOLD_NS),
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(session.expected.as_ref().unwrap().press(), last.press());
    assert!(!last.revoked());
    hold.release(press, later, StreamInstant::from_nanos(HOLD_NS));
    assert!(matches!(hold.poll(later), Outcome::Pending));
    assert_eq!(
        session
            .send_recording(old_recording, || Some(last.press()), &|| Ok(()))
            .unwrap(),
        Delivery::Discarded
    );
    let recording = finish(&mut newer, last.press(), later, &manual_pcm);
    assert!(
        prior
            .begin(
                last.press(),
                later,
                StreamInstant::ZERO,
                StreamInstant::from_nanos(HOLD_NS),
            )
            .unwrap()
    );
    let duplicate = finish(&mut prior, last.press(), later, &[59]);
    assert_eq!(
        session
            .send_recording(recording, || Some(last.press()), &|| Ok(()))
            .unwrap(),
        Delivery::Written
    );
    assert_eq!(
        session
            .send_recording(duplicate, || Some(last.press()), &|| Ok(()))
            .unwrap(),
        Delivery::Discarded
    );

    let restarted = later + Duration::from_secs(2);
    let stale_launch = start_hold(&mut session, &mut hold, restarted);
    let old_recording = finish(&mut hold, stale_launch.press(), restarted, &[58]);
    session
        .connection
        .send_event(serde_json::json!({"type":"fixture.finished"}))
        .unwrap();
    drop(session);
    peer.join().unwrap();

    let (mut replacement, peer) = paired_session(vec![]);
    assert_eq!(
        replacement
            .send_recording(old_recording, || Some(stale_launch.press()), &|| Ok(()))
            .unwrap(),
        Delivery::Discarded
    );
    replacement
        .connection
        .send_event(serde_json::json!({"type":"fixture.finished"}))
        .unwrap();
    peer.join().unwrap();
}

#[test]
fn cancelled_start_does_not_read_an_index_or_claim_a_runner() {
    let mut owner = Owner::default();
    let result = owner.start_with(
        Path::new("."),
        Path::new("absent"),
        "",
        false,
        Arc::new(AtomicBool::new(true)),
        || panic!("Cancelled startup reached adapter selection."),
    );
    assert_eq!(result.unwrap_err().to_string(), "T1 startup cancelled.");
    let result = owner.start(
        Path::new("."),
        Path::new("absent"),
        "",
        false,
        false,
        Arc::new(AtomicBool::new(true)),
    );
    assert_eq!(result.unwrap_err().to_string(), "T1 startup cancelled.");
    let result = owner.start_selected(
        Path::new("."),
        Path::new("absent"),
        "",
        Arc::new(AtomicBool::new(true)),
        SelectedMode::Speech,
    );
    assert_eq!(result.unwrap_err().to_string(), "T1 startup cancelled.");
    assert!(owner.check().is_err());
    owner.stop().unwrap();
}

#[test]
fn reservation_excludes_other_binders_and_does_not_listen() {
    use std::{
        net::{TcpListener, TcpStream},
        time::Duration,
    };
    let socket = Reservation::new().unwrap();
    let address = socket.address().unwrap();
    assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(address.port(), 0);
    assert!(TcpListener::bind(address).is_err());
    assert!(TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_err());
    drop(socket);
    TcpListener::bind(address).unwrap();
}

#[test]
fn handoff_uses_the_selected_adapter_and_new_independent_keys() {
    assert!(Adapter::new(0, 0).is_err());
    assert!(Adapter::new(1, 32).is_err());
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0x1234));
    let first = Endpoint::new(address, true).unwrap();
    let next = Endpoint::new(address, true).unwrap();
    assert!(first.runner_key != next.runner_key && first.link_key != next.link_key);
    let link = first.link_key.as_ref().unwrap();
    assert!(!first.runner_key.contains(link));
    let record = first.handoff(Adapter::new(2u64.pow(63) + 42, 31).unwrap(), [0xab; 628]);
    assert_eq!(&record[..15], b"BBR1\x2a\0\0\0\0\0\0\x80\x1f\x34\x12");
    assert!(record[15..79] == *first.runner_key.as_bytes());
    assert!(record[79..111] == *link.as_bytes());
    assert!(
        record[15..111]
            .iter()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    );
    assert!(record[111..] == [0xab; 628]);
    let standalone = Endpoint::new(address, false).unwrap();
    assert!(standalone.handoff(Adapter::new(1, 0).unwrap(), [0; 628])[79..111] == [0; 32]);
}

#[test]
fn speech_handoff_contains_only_port_key_and_socket_share() {
    let endpoint = Endpoint::new(SocketAddr::from((Ipv4Addr::LOCALHOST, 0x1234)), false).unwrap();
    let record = endpoint.selected_handoff(SelectedMode::Speech, [0xab; 628]);
    assert_eq!(&record[..4], b"BBS1");
    assert_eq!(&record[4..13], &[0; 9]);
    assert_eq!(&record[13..15], &[0x34, 0x12]);
    assert_eq!(&record[15..79], endpoint.runner_key.as_bytes());
    assert_eq!(&record[79..111], &[0; 32]);
    assert_eq!(&record[111..], &[0xab; 628]);
    let transcription = endpoint.selected_handoff(SelectedMode::Transcription, [0xab; 628]);
    assert_eq!(&transcription[..4], b"BBT1");
    assert_eq!(&transcription[4..], &record[4..]);
    let combined = endpoint.selected_handoff(SelectedMode::SpeechTranscription, [0xab; 628]);
    assert_eq!(&combined[..4], b"BBC1");
    assert_eq!(&combined[4..], &record[4..]);
}

#[test]
fn an_owner_that_stops_or_goes_takes_its_state_out_of_the_menu() {
    let menu: &'static Mutex<Option<console::State>> = Box::leak(Box::default());
    let showing = || {
        let mut owner = Owner::default();
        owner.showing = Some(Showing::new(menu));
        assert!(menu.lock().unwrap().is_some());
        owner
    };
    let mut owner = showing();
    owner.stop().unwrap();
    assert!(menu.lock().unwrap().is_none());
    drop(showing());
    assert!(menu.lock().unwrap().is_none());
}

#[test]
fn an_unstarted_owner_rejects_session_operations() {
    let mut owner = Owner::default();
    assert!(owner.connect(std::time::Duration::from_secs(1)).is_err());
    assert!(owner.read().is_err());
    assert!(owner.send_event(serde_json::Value::Null).is_err());
}

fn wait(path: &Path) -> Result<()> {
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(45);
    while !path.exists() {
        ensure!(
            Instant::now() < deadline,
            "The fixture driver stopped responding."
        );
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn fixture_hold(owner: &mut Owner, hold: &mut Hold, now: Instant) -> Result<PressPermit> {
    owner
        .begin_hold(
            hold,
            SOURCE,
            now,
            StreamInstant::ZERO,
            StreamInstant::from_nanos(HOLD_NS),
        )?
        .context("The fixture press was not accepted.")
}

fn discarded_fixture_holds(owner: &mut Owner) -> Result<()> {
    use crate::windows::capture::CaptureError;

    let mut hold = capture();
    let base = Instant::now();
    for (i, mode) in ["cancelled", "lost", "expired", "gap", "silence"]
        .into_iter()
        .enumerate()
    {
        let started = base + Duration::from_secs(i as u64);
        let permit = fixture_hold(owner, &mut hold, started)?;
        let press = permit.press();
        let release = started + Duration::from_millis(20);
        let end = StreamInstant::from_nanos(20_000_000);
        hold.release(press, release, end);
        assert!(matches!(hold.poll(release), Outcome::Pending));
        match mode {
            "cancelled" => {
                hold.cancel(press);
                assert!(matches!(hold.poll(release), Outcome::Discarded(_, None)));
            }
            "lost" => {
                hold.input_lost(press);
                assert!(matches!(
                    hold.poll(release),
                    Outcome::Discarded(_, Some(CaptureError::InputUnavailable))
                ));
            }
            "expired" => {
                assert!(matches!(
                    hold.poll(release + Duration::from_millis(100)),
                    Outcome::Discarded(_, Some(CaptureError::DrainExpired))
                ));
            }
            "gap" => {
                push(&mut hold, press, release, 0, &[13]);
                push(&mut hold, press, release, 1_000_000, &[13]);
                assert!(matches!(
                    hold.poll(release + Duration::from_millis(20)),
                    Outcome::Discarded(_, Some(CaptureError::Discontinuity))
                ));
            }
            "silence" => {
                push(&mut hold, press, release, 0, &[0; 320]);
                assert!(matches!(
                    hold.poll(release + Duration::from_millis(20)),
                    Outcome::Empty(_)
                ));
            }
            _ => unreachable!(),
        }
        permit.revoke();
        assert!(matches!(
            hold.poll(release + Duration::from_millis(100)),
            Outcome::Pending
        ));
    }
    let started = base + Duration::from_secs(5);
    let permit = fixture_hold(owner, &mut hold, started)?;
    let recording = finish(&mut hold, permit.press(), started, &[13]);
    permit.revoke();
    assert_eq!(
        owner.send_recording(recording, || Some(permit.press()))?,
        Delivery::Discarded
    );
    Ok(())
}

/// Console output shared with a watcher thread.
#[derive(Clone, Default)]
struct Shared(Arc<std::sync::Mutex<Vec<u8>>>);

impl Shared {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Nonzero 16 kHz samples for a held take. `check_windows_runner.py` expects them.
fn held_take() -> Vec<i16> {
    (0..8_000).map(|i| (i % 200) as i16 + 1).collect()
}

/// Real-time key edges that begin once `start` says so: a tap at once, then a take
/// held from 300 to 800 milliseconds.
struct Gated {
    start: Box<dyn Fn() -> bool>,
    hands: Option<Scripted>,
}

impl Hands for Gated {
    fn edge(&mut self, now: Instant) -> Option<Edge> {
        if self.hands.is_none() && (self.start)() {
            let ms = Duration::from_millis;
            let mut hands = Scripted::new(now);
            hands.edges.extend([
                Edge::Press(now),
                Edge::Release(now + ms(20)),
                Edge::Press(now + ms(300)),
                Edge::Release(now + ms(800)),
            ]);
            hands.capture(ms(300), &held_take(), 320);
            self.hands = Some(hands);
        }
        self.hands.as_mut()?.edge(now)
    }

    fn interval(&self, at: Instant) -> Option<(cpal::StreamInstant, cpal::StreamInstant)> {
        self.hands.as_ref()?.interval(at)
    }

    fn bound(&self, at: Instant) -> Option<cpal::StreamInstant> {
        self.hands.as_ref()?.bound(at)
    }

    fn feed(&mut self, hold: &mut Hold, press: Press, now: Instant) {
        if let Some(hands) = &mut self.hands {
            hands.feed(hold, press, now);
        }
    }

    fn previous(&self) -> Option<Instant> {
        self.hands.as_ref()?.previous()
    }

    fn notice(&mut self) -> Option<&'static str> {
        None
    }
}

fn session_fixture(owner: &mut Owner, case: &Path, cancelled: Arc<AtomicBool>) -> Result<()> {
    use serde_json::Value;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    fn next(owner: &mut Owner) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            ensure!(Instant::now() < deadline, "Missing fixture event.");
            if let Some(event) = owner.read()? {
                return Ok(event);
            }
        }
    }

    fn failure(result: Result<()>, expected: &str, secrets: &[&str]) {
        let error = result.unwrap_err();
        let diagnostic = format!("{error:#}");
        assert!(
            secrets.iter().all(|secret| !diagnostic.contains(secret)),
            "A T1 diagnostic included private runner data."
        );
        assert!(
            diagnostic.contains(expected),
            "Unexpected T1 diagnostic: {diagnostic}"
        );
    }

    let name = case.file_name().unwrap().to_str().unwrap();
    let endpoint = owner.check()?;
    let key = endpoint.runner_key.clone();
    let link = endpoint.link_key.clone().unwrap();
    let secrets = &[key.as_str(), link.as_str(), "private-fixture", "Moved 语音"];
    assert!(owner.read().is_err());
    assert!(owner.send_event(Value::Null).is_err());
    if name == "session-recording" {
        let mut hold = capture();
        let press = Press::issue(next_identity()?, SOURCE)?;
        let now = Instant::now();
        assert!(
            hold.begin(
                press,
                now,
                StreamInstant::ZERO,
                StreamInstant::from_nanos(HOLD_NS)
            )
            .unwrap()
        );
        let recording = finish(&mut hold, press, now, &[17]);
        failure(
            owner.send_recording(recording, || Some(press)).map(drop),
            "No configured T1 session.",
            secrets,
        );
    }
    let started = Instant::now();
    fs::write(case.join("connecting"), [])?;
    let budget = Duration::from_secs(5);
    let mut waited = None;
    let result = if name == "session-cancelled" {
        thread::scope(|scope| {
            let driver = scope.spawn(|| {
                wait(&case.join("cancel"))?;
                cancelled.store(true, Ordering::Release);
                Ok::<_, anyhow::Error>(())
            });
            let result = owner.connect(budget);
            driver.join().unwrap()?;
            Ok::<_, anyhow::Error>(result)
        })?
    } else if name == "session-link" {
        // The game says hello first. The session opens only once it was told to wait.
        let folder = case.join("mailbox");
        fs::create_dir(&folder)?;
        let mut game = Game::new(vec![folder.clone()], Ready::waiting())?;
        let mut player = FixtureGame {
            folder: folder.clone(),
            v: 1,
            e: "",
            s: 0,
        };
        player.hello(1, "k3h9x0qa")?;
        let player = thread::spawn(move || player.play());
        let mut out = Vec::new();
        let loaded = console::beside(
            &cancelled,
            || console::game::wait(&mut game, &mut out),
            || {
                wait(&folder.join("told"))?;
                owner.connect(budget)
            },
        );
        waited = Some((game, player, out));
        loaded
    } else {
        owner.connect(budget)
    };
    let expected_error = match name {
        "session-refused" => Some("HTTP 403"),
        "session-withheld" => Some("Timed out waiting for session.updated"),
        "session-wrong-audio" => Some("24 kHz PCM"),
        "session-cancelled" => Some("T1 session cancelled"),
        _ => None,
    };
    if let Some(expected) = expected_error {
        let cancelled = result.as_ref().is_err_and(|error| error.is::<Cancelled>());
        assert_eq!(cancelled, name == "session-cancelled");
        failure(result, expected, secrets);
        return Ok(());
    }

    result?;
    if name == "session-delayed" {
        assert!(started.elapsed() >= Duration::from_millis(350));
    }
    let enable = || {
        serde_json::json!({"type":"session.update","session":{
            "type":"realtime","decision_model":"enabled","tools":[],"tool_choice":"auto"
        }})
    };
    if name == "session-assistance" {
        let offline = owner.prepare_decision(true, |_, _| {})?;
        assert!(offline().is_err());
        assert!(owner.send_event(enable()).is_err());
    }
    assert!(owner.connect(budget).is_err());
    if name == "session-busy" {
        // The runner never lets go. The last attempt may also time out.
        failure(owner.reconnect(Duration::from_secs(3)), "", secrets);
        return Ok(());
    }
    if name == "session-replaced" {
        let mut hold = capture();
        let now = Instant::now();
        let permit = fixture_hold(owner, &mut hold, now)?;
        let target = owner.running.as_mut().unwrap().decision.as_mut().unwrap();
        let package = verify::tests::install_fixture(target.root());
        let late = target.prepare(true);
        owner.reconnect(budget)?;
        // Neither a check nor a recording from the old session reaches this one.
        assert!(late(&package, &|_, _| {}).is_err());
        assert!(owner.send_event(enable()).is_err());
        assert!(permit.revoked());
        let recording = finish(&mut hold, permit.press(), now, &[17]);
        assert_eq!(
            owner.send_recording(recording, || Some(permit.press()))?,
            Delivery::Discarded
        );
    }
    if name == "session-recording-revoked" {
        let mut hold = capture();
        let started = Instant::now();
        let permit = fixture_hold(owner, &mut hold, started)?;
        let hook_permit = permit.clone();
        let prefix = case.join("audio-prefix");
        owner
            .running
            .as_mut()
            .unwrap()
            .session
            .as_mut()
            .unwrap()
            .connection
            .after_next_flush(move || {
                // Synchronize after a real append is flushed and observed, before
                // the next write. The peer sends no acknowledgement on the socket.
                let deadline = Instant::now() + Duration::from_secs(2);
                while !prefix.exists() {
                    assert!(
                        Instant::now() < deadline,
                        "The fixture did not observe the audio prefix."
                    );
                    thread::sleep(Duration::from_millis(1));
                }
                hook_permit.revoke();
            });
        let recording = finish(&mut hold, permit.press(), started, &[23; 8_001]);
        let result = owner.send_recording(recording, || Some(permit.press()));
        failure(result.map(drop), "Private audio write revoked", secrets);
        return Ok(());
    }
    if matches!(
        name,
        "session-recording" | "session-after-recording-revoked"
    ) {
        discarded_fixture_holds(owner)?;
        let mut hold = capture();
        let short = [i16::MIN, -1, 0, 1, i16::MAX];
        let long = [29; 8_001];
        let takes: &[&[i16]] = if name == "session-recording" {
            &[&short, &long]
        } else {
            &[&[31]]
        };
        let base = Instant::now();
        for (i, pcm) in takes.iter().enumerate() {
            let now = base + Duration::from_secs(i as u64);
            let permit = fixture_hold(owner, &mut hold, now)?;
            let recording = finish(&mut hold, permit.press(), now, pcm);
            assert_eq!(
                owner.send_recording(recording, || Some(permit.press()))?,
                Delivery::Written
            );
        }
        assert_eq!(next(owner)?["type"], "fixture.queued");
    }
    let mut speaker = FakeSink {
        instant: true,
        ..FakeSink::default()
    };
    let mut talk = Conversation::new(Instant::now());
    let mut pcm = Vec::new();
    let mut turn = || {
        pcm.extend([i16::MIN, -1, 0, 1, i16::MAX]);
        pcm.extend([7; 4_800]);
        pcm.extend([-7; 2_401]);
    };
    if name == "session-recording" {
        // The runner answers the recordings without a request. The next request
        // the fixture receives must be the typed turn below.
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut outputs = Vec::new();
        while outputs.len() < 3 || !talk.idle(&speaker)? {
            ensure!(Instant::now() < deadline, "Missing fixture reply.");
            let event = owner.read()?;
            outputs.extend(talk.step(event.as_ref(), &mut speaker, Instant::now())?);
        }
        assert_eq!(
            outputs,
            [
                Output::Heard("Count to two.".into()),
                Output::Text("One".into()),
                Output::Text(", two.".into()),
            ]
        );
        turn();
    }
    if name == "session-typed" {
        // Two lines typed at once, then the end of input, as `boubou run` reads them.
        let (lines, input) = std::sync::mpsc::channel();
        lines.send(Ok("Count to two.".to_owned()))?;
        lines.send(Ok("Count to two.".to_owned()))?;
        drop(lines);
        let mut out = Vec::new();
        console::converse(
            &mut None::<Game>,
            owner,
            &mut speaker,
            &mut None::<Held<Gated>>,
            &input,
            &mut out,
            Instant::now,
        )?;
        assert_eq!(out, b"One, two.\nOne, two.\n");
        turn();
        turn();
    } else if name == "session-held" {
        // A tap interrupts the typed reply and sends nothing. A held take is
        // heard and answered. Typed input closes once the answer has printed.
        let out = Shared::default();
        // The key goes down once the console shows the first reply text.
        let shown = out.clone();
        let mut voice = Held::new(
            Gated {
                start: Box::new(move || shown.text().contains("One")),
                hands: None,
            },
            capture(),
            SOURCE,
        );
        let expected = "One [interrupted]\nYou: Count to two.\nOne, two.\n";
        let (lines, input) = std::sync::mpsc::channel();
        lines.send(Ok("Count to two.".to_owned()))?;
        let result = thread::scope(|scope| {
            let watched = out.clone();
            scope.spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !watched.text().contains(expected) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                drop(lines);
            });
            console::converse(
                &mut None::<Game>,
                owner,
                &mut speaker,
                &mut voice,
                &input,
                &mut out.clone(),
                Instant::now,
            )
        });
        result?;
        assert_eq!(out.text(), expected);
        turn();
        pcm.splice(0..0, [5; 2_880]);
    } else if name == "session-link" {
        // The typed line and the end of input wait until the game has gone.
        let (mut game, player, mut out) = waited.take().unwrap();
        console::game::hand_over(&mut game, owner, true)?;
        let speak = case.join("mailbox/speak");
        let mut voice = Held::new(
            Gated {
                start: Box::new(move || speak.exists()),
                hands: None,
            },
            capture(),
            SOURCE,
        );
        let (lines, input) = std::sync::mpsc::channel();
        lines.send(Ok("Count to two.".to_owned()))?;
        drop(lines);
        let talked = console::converse(
            &mut game,
            owner,
            &mut speaker,
            &mut voice,
            &input,
            &mut out,
            Instant::now,
        );
        player.join().unwrap()?;
        talked?;
        let out = String::from_utf8(out)?;
        assert!(out.contains("Game link: example 1 is waiting."), "{out}");
        assert!(out.contains("Game link: Linked with example 1"), "{out}");
        assert!(out.contains("\nMara: One, two.\n"), "{out}");
        assert!(out.contains("Game link: Hold Right Ctrl"), "{out}");
        assert!(
            out.contains("\nYou: Come with me.\nMara: One, two.\n"),
            "{out}"
        );
        assert!(!out.contains("Press Enter"), "{out}");
        assert!(out.ends_with("\nOne, two.\n"), "{out}");
        turn();
        turn();
        turn();
        // The game's own line comes between its two replies.
        pcm.splice(7_206..7_206, [3; 10]);
    } else if name == "session-interrupt" {
        // The key is pressed once the reply has started to speak.
        talk.say(owner, &speaker, "Count to two.", Instant::now())?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while talk.poll(owner, &mut speaker, Instant::now())? != Some(Output::Text("One".into())) {
            ensure!(Instant::now() < deadline, "Missing fixture reply.");
        }
        assert!(talk.press(owner, &mut speaker)?);
        talk.release();
        while !talk.idle(&speaker)? {
            ensure!(Instant::now() < deadline, "Missing fixture end.");
            assert_eq!(talk.poll(owner, &mut speaker, Instant::now())?, None);
        }
        pcm.extend([5; 2_880]);
    } else {
        let spoken = talk.speak(owner, &mut speaker, "Count to two.");
        if name == "session-crash" {
            // The first error stays, whether the read or the exit came first.
            let error = spoken.map(drop).unwrap_err();
            assert!(!error.to_string().contains("stop cleanly"), "{error}");
            failure(Err(error), "runner", secrets);
            return Ok(());
        }
        if name == "session-model" {
            failure(spoken.map(drop), "reported an error", secrets);
            assert!(owner.stop().unwrap_err().is::<exit::ModelStopped>());
            return Ok(());
        }
        assert_eq!(
            spoken?,
            Spoken {
                text: "One, two.".into(),
                interrupted: false,
            }
        );
        turn();
    }
    assert_eq!(speaker.played, pcm);
    assert!(speaker.writes.iter().all(|&n| n <= 2_400));
    if name == "session-assistance" {
        // No weights at launch. After a full chat turn, deliver a tiny
        // package through the same verifier, on a separate setup worker.
        let target = owner.running.as_mut().unwrap().decision.as_mut().unwrap();
        let package = verify::tests::install_fixture(target.root());
        let check = target.prepare(false);
        thread::spawn(move || check(&package, &|_, _| {}))
            .join()
            .unwrap()?;
        owner.send_event(enable())?;
        assert_eq!(next(owner)?["decision_model_confirmed"], true);
        assert!(owner.send_event(enable()).is_err());
    }
    assert!(owner.read()?.is_none());
    owner.stop()
}

/// The game's side of the mailbox.
struct FixtureGame {
    folder: PathBuf,
    v: u64,
    e: &'static str,
    s: u64,
}

impl FixtureGame {
    fn send(&mut self, mut line: Value) -> Result<()> {
        self.s += 1;
        line["v"] = self.v.into();
        line["e"] = self.e.into();
        line["s"] = self.s.into();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.folder.join("to_boubou.txt"))?;
        Ok(file.write_all(format!("{line}\n").as_bytes())?)
    }

    fn hello(&mut self, v: u64, e: &'static str) -> Result<()> {
        (self.v, self.e, self.s) = (v, e, 0);
        // Version 1 ignores the decision request.
        self.send(
            serde_json::json!({"t":"hello","game":"example","game_version":"1",
            "mod_version":"1","save":"save-1","name":"Mara","instructions":"Speak briefly.",
            "tools":[{"name":"wait","description":"Wait here.",
                "parameters":{"type":"object","properties":{}}}],
            "voices":{},"fallback":{"no_answer":["What?"],"refused":["No."]},
            "decision_model":"enabled"}),
        )
    }

    fn status(&mut self) -> Result<()> {
        self.send(
            serde_json::json!({"t":"status","ack":0,"gen":0,"paused":false,
            "state":{},"offered":["wait"]}),
        )
    }

    fn until(&mut self, wanted: impl Fn(&Value) -> bool) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let file = std::fs::read(self.folder.join("to_game.json")).unwrap_or_default();
            let sent: Vec<Value> = serde_json::from_slice(&file).unwrap_or_default();
            if let Some(found) = sent.into_iter().find(|m| m["e"] == self.e && wanted(m)) {
                return Ok(found);
            }
            ensure!(Instant::now() < deadline, "Missing mailbox message.");
            // Nothing may follow a hello before its welcome.
            if self.s > 1 {
                self.status()?;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// An action that is refused, a tap, a spoken command, then a new epoch. It then stops
    /// writing, as a game that quits does.
    fn play(mut self) -> Result<()> {
        use serde_json::json;

        let waiting = self.until(|m| m["t"] == "welcome")?;
        assert!(waiting["s"] == 1 && waiting["error"]["code"] == "not_ready");
        // Heartbeats go on while the game waits.
        self.status()?;
        self.until(|m| m["t"] == "status" && m["ack"].as_u64() >= Some(2))?;
        std::fs::write(self.folder.join("told"), [])?;
        // The same epoch, without another hello.
        let welcome = self.until(|m| m["t"] == "welcome" && m["text"] == true)?;
        assert!(welcome["voice"] == true && welcome["b"] == waiting["b"]);
        assert!(welcome["s"].as_u64() > waiting["s"].as_u64());
        self.send(json!({"t":"turn","id":"g1","gen":1,"input":"Count to two.",
            "state":{"near":true},"offered":["wait"]}))?;
        let act = self.until(|m| m["t"] == "act")?;
        assert!(act["name"] == "wait" && act["turn"] == "g1");
        self.send(json!({"t":"result","call":act["call"],"status":"refused","reason":"Too far."}))?;
        let line = self.until(|m| m["t"] == "say" && m["text"] == "What?")?;
        // Idle again only once that line has been read aloud.
        self.until(|m| {
            m["t"] == "status" && m["mode"] == "idle" && m["s"].as_u64() > line["s"].as_u64()
        })?;
        // The key is tapped, which is turn b1, and then held for a command.
        std::fs::write(self.folder.join("speak"), [])?;
        let act = self.until(|m| m["t"] == "act" && m["turn"] == "b2")?;
        assert_eq!(act["name"], "wait");
        let say = self.until(|m| m["t"] == "say" && m["turn"] == "b2")?;
        assert_eq!(say["heard"], "Come with me.");
        // The new epoch drops the open call.
        self.hello(2, "m4j0y1rb")?;
        let welcome =
            self.until(|m| m["t"] == "welcome" && m["decision_model"] == "unavailable")?;
        assert_eq!(welcome["voice"], true);
        Ok(())
    }
}

fn fixture_adapter(name: &str, current: bool) -> Result<Adapter> {
    use adapter::{Descriptor, Luid, select_card};

    let first = Descriptor {
        name: [0; 128],
        luid: Luid(i32::MIN, 77),
        vendor: 0x10de,
        flags: 0,
        dedicated_bytes: 8 << 30,
        capability: None,
        driver: 0,
    };
    let second = Descriptor {
        luid: Luid(-1, 77),
        dedicated_bytes: first.dedicated_bytes - 1,
        ..first
    };
    let snapshot = match name {
        "clean" | "selection-stale" => [second, first],
        "plain" => [
            first,
            Descriptor {
                dedicated_bytes: first.dedicated_bytes + 1,
                ..second
            },
        ],
        _ => return Adapter::new((1 << 63) + 42, 31),
    };
    let card = select_card(&snapshot, |_| Ok(1), || current, &|| Ok(()))?;
    Adapter::new(
        (u64::from(card.luid.0 as u32) << 32) | u64::from(card.luid.1),
        0,
    )
}

// The Python driver observes both processes from outside the host and kills
// the host itself in the last case. Nothing in this fixture is a CLI command.
#[test]
#[ignore = "run .github/scripts/check_windows_runner.py with Windows Python 3.11"]
fn owner_fixture() -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::{
        cell::Cell,
        env, fs,
        os::windows::io::{FromRawHandle, OwnedHandle},
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    let pid: u32 = env::var("BOUBOU_TEST_SENTINEL")?.parse()?;
    // SAFETY: deliberately create an unrelated inheritable handle. The runner
    // must not receive it, even when it is open for every launch.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 1, pid) };
    ensure!(!handle.is_null());
    // SAFETY: OpenProcess returned a new handle owned by this test.
    let _sentinel = unsafe { OwnedHandle::from_raw_handle(handle) };
    fs::write("sentinel", format!("{} {pid}", handle as usize))?;

    let root = Path::new("Moved 语音");
    let index = Path::new("pair/index.json");
    let pin = env::var("BOUBOU_TEST_PIN")?;
    // Only a failure makes the next launch hash the files again.
    let checked = root.join("checked");
    // A missing optional package leaves the verified base usable.
    let mut owner = Owner::with_decision_model(PathBuf::from("absent"));
    fs::write("case", "selection-unverified")?;
    let error = owner
        .start_with(root, index, &"0".repeat(64), true, Arc::default(), || {
            panic!("An untrusted installation reached adapter selection.")
        })
        .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "The T1 index does not match the trusted digest."
    );

    for (name, expected) in [
        ("selection-stale", "The T1 adapter inventory changed."),
        ("selection-cancelled", "T1 startup cancelled."),
    ] {
        fs::write("case", name)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let error = owner
            .start_with(root, index, &pin, false, cancelled.clone(), || {
                assert!(OCCUPIED.load(Ordering::Acquire));
                let adapter = fixture_adapter(name, false)?;
                cancelled.store(true, Ordering::Release);
                Ok(adapter)
            })
            .unwrap_err();
        assert_eq!(format!("{error:#}"), expected);
        assert_eq!(error.is::<Cancelled>(), name == "selection-cancelled");
        assert_eq!(checked.exists(), name == "selection-cancelled");
        assert!(owner.check().is_err());
        assert!(!OCCUPIED.load(Ordering::Acquire));
        assert!(!Path::new(name).join("calls").exists());
        for entry in fs::read_dir(env::temp_dir())? {
            assert!(!entry?.file_name().to_string_lossy().starts_with("boubou-"));
        }
    }

    for name in env::var("BOUBOU_TEST_CASES")?.split_whitespace() {
        let case = Path::new(name);
        if matches!(name, "session-assistance" | "session-replaced") {
            let directory = case.join("Action 语音");
            fs::create_dir(&directory)?;
            owner = Owner::with_decision_model(directory);
        }
        fs::write("case", name)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let calls = Cell::new(0);
        owner.start_with(
            root,
            index,
            &pin,
            name != "plain",
            cancelled.clone(),
            || {
                calls.set(calls.get() + 1);
                fixture_adapter(name, true)
            },
        )?;
        assert_eq!(calls.get(), 1);
        let endpoint = owner.check()?;
        let mut hash = Sha256::new();
        hash.update(&endpoint.runner_key);
        hash.update(endpoint.link_key.as_deref().unwrap_or_default());
        fs::write(
            case.join("expected"),
            format!(
                "{} {}",
                endpoint.address.port(),
                verify::hex(&hash.finalize())
            ),
        )?;
        if name == "clean" {
            assert!(
                Owner::default()
                    .start_with(root, index, &pin, false, Arc::default(), || {
                        panic!("An occupied slot reached adapter selection.")
                    })
                    .is_err()
            );
        }
        fs::write(case.join("started"), [])?;
        wait(&case.join("action"))?;
        match name {
            "plain" => drop(std::mem::take(&mut owner)),
            "failure" | "model" | "crash" => {
                assert!(checked.exists());
                let error = owner.check().err().unwrap();
                assert_eq!(error.is::<exit::ModelStopped>(), name == "model");
                assert!(!checked.exists());
            }
            "cancel" => {
                cancelled.store(true, Ordering::Release);
                wait(&case.join("retired"))?;
                owner.stop()?;
            }
            "stuck" => assert!(owner.stop().is_err()),
            "loading" | "closing" => {
                let cancel = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(500));
                    cancelled.store(true, Ordering::Release);
                });
                if name == "loading" {
                    let error = owner.connect(Duration::from_secs(30)).unwrap_err();
                    assert!(error.is::<Cancelled>(), "{error:#}");
                    assert!(checked.exists());
                } else {
                    owner.stop()?;
                }
                cancel.join().unwrap();
            }
            "host" => bail!("The host should have been terminated."),
            name if name.starts_with("session-") => session_fixture(&mut owner, case, cancelled)?,
            _ => owner.stop()?,
        }
        assert!(owner.check().is_err());
        owner.stop()?;
        if matches!(name, "session-assistance" | "session-replaced") {
            owner = Owner::default();
        }
        fs::write(case.join("done"), [])?;
        wait(&case.join("next"))?;
    }
    Ok(())
}

// Use a relocated installation and a digest obtained from the trusted build.
#[test]
#[ignore = "requires a verified Windows T1 installation and a physical NVIDIA GPU"]
fn selected_gpu_realtime() -> Result<()> {
    use std::env;

    let root = env::var_os("BOUBOU_TEST_T1_ROOT").context("Set BOUBOU_TEST_T1_ROOT.")?;
    let index = env::var_os("BOUBOU_TEST_T1_INDEX").context("Set BOUBOU_TEST_T1_INDEX.")?;
    let pin = env::var("BOUBOU_TEST_T1_PIN").context("Set BOUBOU_TEST_T1_PIN.")?;
    let mut owner = Owner::default();
    owner.start(
        Path::new(&root),
        Path::new(&index),
        &pin,
        false,
        false,
        Arc::default(),
    )?;
    owner.connect(Duration::from_secs(300))?;
    owner.stop()
}

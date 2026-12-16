use super::*;
use std::net::Ipv4Addr;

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
        Arc::new(AtomicBool::new(true)),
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

fn session_fixture(owner: &mut Owner, case: &Path, cancelled: Arc<AtomicBool>) -> Result<()> {
    use serde_json::{Value, json};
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
    let started = Instant::now();
    fs::write(case.join("connecting"), [])?;
    let budget = Duration::from_secs(5);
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
        failure(result, expected, secrets);
        return Ok(());
    }

    result?;
    if name == "session-delayed" {
        assert!(started.elapsed() >= Duration::from_millis(350));
    }
    assert!(owner.connect(budget).is_err());
    owner.send_event(json!({"type":"conversation.item.create","item":{
        "type":"message","id":"fixture-question","role":"user",
        "content":[{"type":"input_text","text":"Count to two."}]
    }}))?;
    let item = next(owner)?;
    assert_eq!(item["type"], "conversation.item.created");
    assert_eq!(item["item"]["id"], "fixture-question");
    owner.send_event(json!({"type":"response.create","response":{
        "output_modalities":["text"],"tools":[]
    }}))?;
    let response = next(owner);
    if name == "session-crash" {
        failure(response.map(drop), "status 42", secrets);
        return Ok(());
    }
    let response = response?;
    assert_eq!(response["type"], "response.created");
    assert_eq!(response["response"]["id"], "fixture-answer");
    let mut answer = String::new();
    for _ in 0..2 {
        let delta = next(owner)?;
        assert_eq!(delta["type"], "response.output_text.delta");
        assert_eq!(delta["response_id"], "fixture-answer");
        answer.push_str(delta["delta"].as_str().unwrap());
    }
    let done = next(owner)?;
    assert_eq!(done["type"], "response.done");
    assert_eq!(done["response"]["id"], "fixture-answer");
    assert_eq!(done["response"]["status"], "completed");
    assert_eq!(answer, "One, two.");
    assert!(owner.read()?.is_none());
    owner.stop()
}

fn fixture_adapter(name: &str, current: bool) -> Result<Adapter> {
    use adapter::{Descriptor, Luid, select_luid};

    let first = Descriptor {
        luid: Luid(i32::MIN, 77),
        vendor: 0x10de,
        flags: 0,
        dedicated_bytes: 8 << 30,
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
    let luid = select_luid(&snapshot, |_| Ok(1), || current, &|| Ok(()))?;
    Adapter::new(luid, 0)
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
        assert!(owner.check().is_err());
        assert!(!OCCUPIED.load(Ordering::Acquire));
        assert!(!Path::new(name).join("calls").exists());
        for entry in fs::read_dir(env::temp_dir())? {
            assert!(!entry?.file_name().to_string_lossy().starts_with("boubou-"));
        }
    }

    for name in env::var("BOUBOU_TEST_CASES")?.split_whitespace() {
        let case = Path::new(name);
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
            "failure" | "crash" => assert!(owner.check().is_err()),
            "cancel" | "stuck" => {
                cancelled.store(true, Ordering::Release);
                wait(&case.join("retired"))?;
                assert_eq!(owner.stop().is_err(), name == "stuck");
            }
            "host" => bail!("The host should have been terminated."),
            name if name.starts_with("session-") => session_fixture(&mut owner, case, cancelled)?,
            _ => owner.stop()?,
        }
        assert!(owner.check().is_err());
        owner.stop()?;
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
        Arc::default(),
    )?;
    owner.connect(Duration::from_secs(300))?;
    owner.stop()
}

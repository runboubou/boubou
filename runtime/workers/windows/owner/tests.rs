use super::*;
use std::net::Ipv4Addr;

#[test]
fn cancelled_start_does_not_read_an_index_or_claim_a_runner() {
    let mut owner: Owner = Owner::default();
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
        &Pool::new(u64::MAX),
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
    let result = owner.start_component(
        Path::new("."),
        Path::new("absent"),
        "",
        Arc::new(AtomicBool::new(true)),
        verify::Component::Speech,
    );
    assert!(result.unwrap_err().is::<Cancelled>());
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
fn an_unstarted_owner_rejects_session_operations() {
    let mut owner: Owner = Owner::default();
    assert!(owner.connect(std::time::Duration::from_secs(1)).is_err());
    assert!(owner.read().is_err());
    assert!(owner.send_event(serde_json::Value::Null).is_err());
}

// Use a relocated installation and a digest obtained from the trusted build.
#[test]
#[ignore = "requires a verified Windows T1 installation and a physical NVIDIA GPU"]
fn selected_gpu_realtime() -> Result<()> {
    use std::env;

    let root = env::var_os("BOUBOU_TEST_T1_ROOT").context("Set BOUBOU_TEST_T1_ROOT.")?;
    let index = env::var_os("BOUBOU_TEST_T1_INDEX").context("Set BOUBOU_TEST_T1_INDEX.")?;
    let pin = env::var("BOUBOU_TEST_T1_PIN").context("Set BOUBOU_TEST_T1_PIN.")?;
    let mut owner: Owner = Owner::default();
    owner.start_with(
        Path::new(&root),
        Path::new(&index),
        &pin,
        false,
        Arc::default(),
        || adapter::select(false, &|| Ok(())),
    )?;
    owner.connect(Duration::from_secs(300))?;
    owner.stop()
}

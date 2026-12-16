use super::*;
use std::net::Ipv4Addr;

#[test]
fn cancelled_start_does_not_read_an_index_or_claim_a_runner() {
    let mut owner = Owner::default();
    let result = owner.start(
        Path::new("."),
        Path::new("absent"),
        "",
        Adapter::new(1, 0).unwrap(),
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

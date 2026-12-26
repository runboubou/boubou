mod headers;
mod keys;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native;
mod openapi;
mod selection;
mod shared;

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
use super::fixed::tests::{RUNNER_KEY, VOICES, fixed_post, local, loopback, offers, release_queue};
use super::*;

/// A cache folder of this test's own.
pub(super) fn cache() -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("boubou-serve-{}-{next}", std::process::id()))
}

/// Every operation, with no model files and no download of any.
fn local_service(cache: &Path) -> Service {
    Service::Local(Arc::new(boubou_runtime::Runtime::new(cache, true)), None)
}

pub(super) const ROBOT: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 7);
const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 20);

/// Serves over loopback sockets. Only the two addresses normally reported by the accepted
/// socket stand in for a private LAN.
pub(super) fn at_lan(
    cache: &Path,
    service: Service,
    require_key: bool,
    headless: bool,
) -> (Door, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let key = super::key(cache, false).unwrap();
    let link = format!("http://{}/#{key}", listener.local_addr().unwrap());
    let accept = |stream: TcpStream, desk: &Arc<Desk>| {
        let local = SocketAddr::from((LAN, stream.local_addr()?.port()));
        accept_from(stream, ROBOT.into(), local, desk)
    };
    let tls = Some(identity(cache, LAN, None).unwrap());
    let links = plain_links(link.clone());
    let door = Door::listen(
        listener,
        cache,
        key,
        require_key,
        tls,
        service,
        accept,
        headless,
        links,
        Ink::default(),
    )
    .unwrap();
    (door, link)
}

/// Links to a door that a test listens with, reached only at `here`.
pub(super) fn plain_links(here: String) -> Links {
    Links {
        here,
        network: None,
        fallback: None,
        api_here: String::new(),
        api_elsewhere: String::new(),
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        guide: Guide::default(),
    }
}

pub(super) fn lan_tls(
    cache: &Path,
    link: &str,
) -> StreamOwned<rustls::ClientConnection, TcpStream> {
    let root = fs::read(cache.join(format!("serve/{LAN}/certificate.der"))).unwrap();
    let port = address(link).parse::<SocketAddr>().unwrap().port();
    client(&root, IpAddr::from(LAN).into(), port)
}

/// A TLS client that trusts only `root` and asks for `name`.
pub(super) fn client(
    root: &[u8],
    name: rustls::pki_types::ServerName<'static>,
    port: u16,
) -> StreamOwned<rustls::ClientConnection, TcpStream> {
    let mut trusted = rustls::RootCertStore::empty();
    trusted.add(root.to_vec().into()).unwrap();
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(trusted)
        .with_no_client_auth();
    let session = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    StreamOwned::new(session, stream)
}

pub(super) fn request(link: &str, text: &str) -> String {
    let stream = TcpStream::connect(address(link)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    exchange(stream, text)
}

pub(super) fn exchange(mut stream: impl Stream, text: &str) -> String {
    // A refused request may be cut off while it is still being written.
    let _ = stream.write_all(text.as_bytes());
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}

pub(super) fn address(link: &str) -> &str {
    link.split('/').nth(2).unwrap()
}

pub(super) fn key(link: &str) -> &str {
    link.split('#').nth(1).unwrap()
}

pub(super) fn api_error(response: &str, status: u16, code: &str) {
    let (head, _) = response.split_once("\r\n\r\n").unwrap();
    assert!(head.contains("Access-Control-Allow-Origin: *"));
    assert!(head.contains(
        "Access-Control-Expose-Headers: Allow, Retry-After, Boubou-Backend, Boubou-Voice, WWW-Authenticate"
    ));
    api_refusal(response, status, code);
}

pub(super) fn api_refusal(response: &str, status: u16, code: &str) {
    assert!(
        response.starts_with(&format!("HTTP/1.1 {status} ")),
        "{response}"
    );
    let (head, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(head.contains("Content-Type: application/json"));
    assert!(head.contains("Cache-Control: no-store"));
    assert_eq!(
        head.contains("\r\nWWW-Authenticate: Bearer\r\n"),
        status == 401
    );
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    let error = &body["error"];
    assert_eq!(error["code"], code);
    assert_eq!(
        error["type"],
        match status {
            401 => "authentication_error",
            403 => "permission_error",
            409 => "conflict_error",
            429 => "rate_limit_error",
            500.. => "server_error",
            _ => "invalid_request_error",
        }
    );
    assert!(error["message"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(error.get("param"), Some(&serde_json::Value::Null));
}

pub(super) const UPGRADE: &str = "Host: localhost\r\nUpgrade: WebSocket\r\nConnection: keep-alive, Upgrade\r\n\
                       Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";

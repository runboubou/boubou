mod headers;
#[cfg(unix)]
mod keys;
mod native;
mod openapi;
#[cfg(unix)]
mod policy;
mod selection;
mod shared;
use super::*;
use crate::routes::{CHECK, PREPARE};

/// A cache folder of this test's own.
pub(super) fn cache() -> std::path::PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("boubou-serve-{}-{next}", std::process::id()))
}

/// Every operation, with no model files and no download of any.
fn local_service(cache: &Path) -> Arc<Runtime> {
    Arc::new(Runtime::new(cache, true))
}

fn offline(cache: &Path) -> Door {
    Door::open(&Options::loopback(0), cache, local_service(cache)).unwrap()
}

#[cfg(unix)]
const LAN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 20);

/// The TCP sockets stay on loopback. Only the addresses reported by accept stand in for a LAN.
#[cfg(unix)]
fn at_lan(cache: &Path) -> Door {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let accept = |stream: TcpStream, desk: &Arc<Desk>| {
        let local = SocketAddr::from((LAN, stream.local_addr()?.port()));
        let robot = Ipv4Addr::new(192, 168, 1, 7);
        accept_from(stream, robot.into(), local, desk)
    };
    let desk = Arc::new(Desk {
        key: credentials::key(cache).unwrap(),
        identity: Some(credentials::identity(cache, LAN, None).unwrap()),
        runtime: local_service(cache),
        require_key: false,
        apis: Apis::ALL,
        closing: Arc::default(),
        connections: AtomicUsize::new(0),
        working: AtomicUsize::new(0),
        preparing: AtomicUsize::new(0),
        cancelled: AtomicBool::new(false),
    });
    Door::listen(vec![listener], desk, String::new(), accept, None).unwrap()
}

#[cfg(unix)]
fn lan_tls(cache: &Path, link: &str) -> StreamOwned<rustls::ClientConnection, TcpStream> {
    let root = fs::read(cache.join(format!("serve/{LAN}/certificate.der"))).unwrap();
    let port = address(link).parse::<SocketAddr>().unwrap().port();
    client(&root, IpAddr::from(LAN).into(), port)
}

/// A TLS client that trusts only `root` and asks for `name`.
#[cfg(unix)]
fn client(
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

fn request(link: &str, text: &str) -> String {
    let stream = TcpStream::connect(address(link)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    exchange(stream, text)
}

fn exchange(mut stream: impl Stream, text: &str) -> String {
    // A refused request may be cut off while it is still being written.
    let _ = stream.write_all(text.as_bytes());
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    response
}

fn address(link: &str) -> &str {
    link.split('/').nth(2).unwrap()
}

fn key(link: &str) -> &str {
    link.split('#').nth(1).unwrap()
}

fn multipart(name: &str, fields: &[(&str, &str)], file: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    for (field, value) in fields {
        write!(
            body,
            "--x\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n{value}\r\n"
        )
        .unwrap();
    }
    write!(
        body,
        "--x\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"sample\"\r\n\r\n"
    )
    .unwrap();
    body.extend_from_slice(file);
    body.extend_from_slice(b"\r\n--x--\r\n");
    body
}

fn api_error(response: &str, status: u16, code: &str) {
    let (head, _) = response.split_once("\r\n\r\n").unwrap();
    assert!(head.contains("Access-Control-Allow-Origin: *"));
    assert!(head.contains(
        "Access-Control-Expose-Headers: Allow, Boubou-Backend, Boubou-Voice, WWW-Authenticate, x-should-retry"
    ));
    api_refusal(response, status, code);
}

fn api_refusal(response: &str, status: u16, code: &str) {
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
            500.. => "server_error",
            _ => "invalid_request_error",
        }
    );
    assert!(error["message"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(error.get("param"), Some(&serde_json::Value::Null));
}

const UPGRADE: &str = "Host: localhost\r\nUpgrade: WebSocket\r\nConnection: keep-alive, Upgrade\r\n\
                       Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";

fn silence(hz: u32, seconds: u32) -> Vec<u8> {
    let bytes = hz * seconds * 2;
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wav.extend(hz.to_le_bytes());
    wav.extend((hz * 2).to_le_bytes());
    wav.extend_from_slice(b"\x02\0\x10\0data");
    wav.extend(bytes.to_le_bytes());
    wav.resize(44 + bytes as usize, 0);
    wav
}

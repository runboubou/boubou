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
use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine};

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

#[test]
fn concurrent_starts_share_one_identity_and_notice_renewal() -> Result<()> {
    let cache = cache();
    fs::create_dir_all(&cache)?;
    fs::write(cache.join("api-key"), b"unrelated")?;
    let (first, other) = thread::scope(|scope| {
        let second = scope.spawn(|| offline(&cache));
        (offline(&cache), second.join().unwrap())
    });
    let link = &first.links.here;
    assert!(key(link) == key(&other.links.here));
    let path = cache.join("serve").join(credentials::PEM);
    let original = fs::read(&path)?;
    let stamp = path.metadata()?.modified()?;
    let mut connected = local_tls(link);
    connected.conn.complete_io(&mut connected.sock)?;
    fs::remove_file(&path)?;
    let renewed = offline(&cache);
    // Two replacements can have the same modification time.
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(stamp)?;
    let der = credentials::certificate(&path, Ipv4Addr::LOCALHOST)?;
    assert_ne!(fs::read(&path)?, original);
    let query = |link: &str| {
        format!(
            "GET /v1/capabilities HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\r\n",
            address(link),
            key(link)
        )
    };
    assert!(exchange(connected, &query(link)).starts_with("HTTP/1.1 200 "));
    for door in [&first, &other, &renewed] {
        let link = &door.links.here;
        let addr: SocketAddr = address(link).parse()?;
        let mut stream = client(&der, addr.ip().into(), addr.port());
        stream.conn.complete_io(&mut stream.sock)?;
        assert!(stream.conn.peer_certificates().unwrap()[0] == der);
        assert!(exchange(stream, &query(link)).starts_with("HTTP/1.1 200 "));
    }
    drop((first, other, renewed));
    assert_eq!(fs::read(cache.join("api-key"))?, b"unrelated");
    fs::remove_dir_all(cache)?;
    Ok(())
}

#[test]
fn only_a_default_service_can_be_reused() -> Result<()> {
    let cache = cache();
    let folder = cache.join("serve");
    let door = offline(&cache);
    let port = crate::DEFAULT_PORT;
    let mut options = Options::loopback(port);
    assert!(options.default_serve());
    credentials::publish_connection(&folder, options.default_serve())?;
    let (_, key) = local_credentials(&cache)?;
    let first = local_listener(&cache, port)?.unwrap();
    credentials::publish_connection(&folder, true)?;
    assert_ne!(first, local_listener(&cache, port)?.unwrap());
    assert!(local_credentials(&cache)?.1 == key);
    options.offline = true;
    assert!(!options.default_serve());
    // An existing client may still be reading the old record during handover.
    #[cfg(windows)]
    let reader = {
        let record = boubou_runtime::platform::files::open(&folder.join("connection.json"))?;
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            drop(record);
        })
    };
    credentials::publish_connection(&folder, options.default_serve())?;
    #[cfg(windows)]
    reader.join().unwrap();
    assert!(local_listener(&cache, port).is_err());
    options.offline = false;
    options.apis = Some(Apis::default());
    assert!(!options.default_serve());
    #[cfg(unix)]
    {
        options.apis = None;
        options.lan = true;
        assert!(!options.default_serve());
    }
    drop(door);
    fs::remove_dir_all(cache)?;
    Ok(())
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
        _service: fs::File::open(cache.join("serve")).unwrap(),
        local: credentials::identity(cache, Ipv4Addr::LOCALHOST, None).unwrap(),
        network: Some((LAN, credentials::identity(cache, LAN, None).unwrap())),
        runtime: local_service(cache),
        apis: Apis::ALL,
        closing: Arc::default(),
        connections: AtomicUsize::new(0),
        working: AtomicUsize::new(0),
        preparing: AtomicUsize::new(0),
        cancelled: AtomicBool::new(false),
    });
    Door::listen(vec![listener], desk, String::new(), accept, None, &[]).unwrap()
}

type Client = StreamOwned<rustls::ClientConnection, TcpStream>;

fn local_tls(link: &str) -> Client {
    let (url, _) = link.split_once('#').unwrap();
    let (_, encoded) = url.rsplit_once('/').unwrap();
    let root = BASE64_URL_SAFE_NO_PAD.decode(encoded).unwrap();
    let here = address(link).parse::<SocketAddr>().unwrap();
    client(&root, here.ip().into(), here.port())
}

#[cfg(unix)]
fn lan_tls(cache: &Path, link: &str) -> Client {
    let root = fs::read(cache.join(format!("serve/{LAN}/certificate.der"))).unwrap();
    let port = address(link).parse::<SocketAddr>().unwrap().port();
    client(&root, IpAddr::from(LAN).into(), port)
}

/// A TLS client that trusts only `root` and asks for `name`.
fn client(root: &[u8], name: rustls::pki_types::ServerName<'static>, port: u16) -> Client {
    let mut trusted = rustls::RootCertStore::empty();
    trusted.add(root.to_vec().into()).unwrap();
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(trusted)
        .with_no_client_auth();
    let session = rustls::ClientConnection::new(Arc::new(config), name).unwrap();
    StreamOwned::new(session, connect((Ipv4Addr::LOCALHOST, port)))
}

fn connect(address: impl std::net::ToSocketAddrs) -> TcpStream {
    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
}

fn request(link: &str, text: &str) -> String {
    exchange(local_tls(link), text)
}

fn exchange(mut stream: impl Read + Write, text: &str) -> String {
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

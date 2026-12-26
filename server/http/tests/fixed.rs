//! A fixed service: one model server behind the gateway, with its phone page and approved robots.
use super::*;
use crate::http::tests::{
    ROBOT, UPGRADE, address, api_error, api_refusal, at_lan, cache, client, exchange, key, lan_tls,
    plain_links, request,
};

mod apis;
mod concurrent;
mod discovery;
mod guide;
mod policy;
mod revocation;
mod robots;
mod serving;
mod uploads;
mod websocket;

/// Discovery shortens the timer in tests. Verify it before comparing a published example.
pub(in crate::http) fn release_queue(value: &mut serde_json::Value) {
    if let Some(queue) = value
        .get_mut("queue")
        .and_then(serde_json::Value::as_object_mut)
    {
        assert_eq!(queue["max_waiters"], MAX_WAITING);
        assert_eq!(queue["max_wait_seconds"], QUEUE_WAIT.as_secs());
        queue.insert("max_wait_seconds".into(), RELEASE_QUEUE_WAIT.into());
    }
}

type Page<S = TcpStream> = tungstenite::WebSocket<S>;

/// A door that only this computer can reach, in front of `api` or an echoing model server.
/// Its links are `door.links`.
pub(in crate::http) fn loopback(cache: &Path, api: Option<Fixed>, require_key: bool) -> Door {
    let api = api.unwrap_or_else(|| offers(model_server()).unwrap());
    let service = Service::Modular(api);
    Door::bind(
        0,
        cache,
        None,
        service,
        None,
        require_key,
        false,
        Ink::default(),
    )
    .unwrap()
}

/// A door that only this computer can reach, and its link.
pub(in crate::http) fn local() -> (Door, String) {
    let cache = cache();
    let door = loopback(&cache, None, false);
    fs::remove_dir_all(cache).unwrap();
    assert!(door.links.network.is_none());
    let here = door.links.here.clone();
    (door, here)
}

/// What a model server at `address` offers, with one voice to ask for.
pub(in crate::http) fn offers(address: SocketAddr) -> Option<Fixed> {
    static RUNNER: std::sync::LazyLock<Arc<socket2::Socket>> = std::sync::LazyLock::new(|| {
        Arc::new(socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap())
    });
    Some(Fixed {
        worker: Api(boubou_runtime::workers::unix::Endpoint {
            address,
            reservation: Arc::downgrade(&RUNNER),
            key: RUNNER_KEY.into(),
            stuck: Arc::default(),
        }),
        voices: Some(VOICES.into()),
        profile: Profile {
            id: "kokoro:82m",
            tools: true,
            decision_model: false,
            beside: Beside::ALL,
        },
        confirms_idle: false,
    })
}

/// A service in front of an echoing model server.
fn echo() -> Service {
    Service::Modular(offers(model_server()).unwrap())
}

/// Holds the model as a conversation does.
fn seated(door: &Door) -> Seat {
    door.desk.upgrade().unwrap().seat(true).unwrap()
}

/// Waits until whoever held the model has left it.
fn freed(door: &Door) {
    let desk = door.desk.upgrade().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while desk.seat(true).is_none() {
        assert!(Instant::now() < deadline, "The seat was never freed");
        thread::sleep(Duration::from_millis(2));
    }
}

fn private_default(address: SocketAddr) -> Fixed {
    Fixed {
        voices: None,
        ..offers(address).unwrap()
    }
}

pub(in crate::http) const RUNNER_KEY: &str = "private-runner-only";
pub(in crate::http) const VOICES: &str = r#"{"voices":[{"id":"default"}]}"#;

#[test]
fn gateway_workers_never_send_a_key_after_the_runner_releases_its_port() {
    // Keep a listener on the old address without a race to reclaim the port.
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    other.set_nonblocking(true).unwrap();
    let reservation = Arc::new(other.try_clone().unwrap().into());
    let mut api = offers(other.local_addr().unwrap()).unwrap();
    api.worker.0.reservation = Arc::downgrade(&reservation);
    let cache = cache();
    let door = loopback(&cache, Some(api), true);
    fs::remove_dir_all(cache).unwrap();
    let link = &door.links.here;
    let host = address(link);
    let discover = || {
        let reply = request(
            link,
            &format!(
                "GET /v1/capabilities HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\n\r\n",
                key(link)
            ),
        );
        assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
        serde_json::from_str::<serde_json::Value>(reply.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    let live = discover();
    assert_eq!(live["state"], "idle");
    for operation in ["speech", "transcription", "realtime"] {
        assert_eq!(live[operation]["ready"], true);
    }
    let desk = door.desk.upgrade().unwrap();
    let _seat = desk.seat(true).unwrap();
    assert_eq!(discover()["state"], "busy");
    drop(reservation);
    let unavailable = discover();
    assert_eq!(unavailable["state"], "unavailable");
    for operation in ["speech", "transcription", "realtime"] {
        assert_eq!(unavailable[operation]["ready"], false);
    }
    let unauthenticated = request(
        link,
        &format!("GET /v1/capabilities HTTP/1.1\r\nHost: {host}\r\n\r\n"),
    );
    api_refusal(&unauthenticated, 401, "invalid_api_key");
    // A terminal shows the key, but a service only the path of its file.
    assert!(unauthenticated.contains("prints the key or, as a service, the path of its key file"));
    let bad_framing = request(
        link,
        &format!(
            "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Length: invalid\r\n\r\n",
            key(link)
        ),
    );
    api_refusal(&bad_framing, 400, "invalid_request");
    let oversized = request(
        link,
        &format!(
            "POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {}\r\nContent-Length: 65537\r\n\r\n",
            key(link)
        ),
    );
    api_refusal(&oversized, 413, "body_too_large");
    for head in [
        format!("POST /v1/audio/speech HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\n"),
        format!(
            "GET /v1/realtime HTTP/1.1\r\n{}",
            UPGRADE.replace("localhost", host)
        ),
    ] {
        let reply = request(
            link,
            &format!("{head}Authorization: Bearer {}\r\n\r\n", key(link)),
        );
        api_refusal(&reply, 503, "runner_unavailable");
        assert_eq!(other.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }
}

/// A stand-in for a model server's Realtime API: it greets, then echoes.
fn model_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut socket = tungstenite::accept(stream).unwrap();
                socket.send("created".into()).unwrap();
                while let Ok(message) = socket.read() {
                    if message.is_text() {
                        socket.send(message).unwrap();
                    }
                }
            });
        }
    });
    address
}

const SITE: Option<&str> = Some("https://page.test");
const WS: Robot = Robot::realtime(ROBOT, false);
const WSS: Robot = Robot::realtime(ROBOT, true);
const OTHER: Robot = Robot::realtime(Ipv4Addr::new(192, 168, 1, 8), false);

/// Exercise the real prompt, saved addresses and relay as robots on a private LAN would.
fn lan(cache: &Path, api: Option<Fixed>, require_key: bool) -> (Door, String) {
    lan_door(cache, api, require_key, false)
}

fn lan_door(cache: &Path, api: Option<Fixed>, require_key: bool, headless: bool) -> (Door, String) {
    let service = api.map_or_else(echo, Service::Modular);
    at_lan(cache, service, require_key, headless)
}

fn robot_stream(cache: &Path, link: &str, encrypted: bool) -> Box<dyn Stream> {
    if encrypted {
        Box::new(lan_tls(cache, link))
    } else {
        let stream = TcpStream::connect(address(link)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Box::new(stream)
    }
}

fn robot(cache: &Path, link: &str, encrypted: bool) -> tungstenite::Result<Page<Box<dyn Stream>>> {
    let scheme = if encrypted { "wss" } else { "ws" };
    let url = format!("{scheme}://{}/v1/realtime", address(link));
    handshake(url, robot_stream(cache, link, encrypted))
}

fn remember_both(approvals: &Approvals) {
    for robot in [WS, WSS] {
        approvals
            .record(robot, Decision::Remember, || true)
            .unwrap();
    }
}

/// Connects as a robot or program would, with the key in the address or as an API key, or
/// as a web page from `site`.
fn realtime(
    link: &str,
    query: &str,
    bearer: Option<&str>,
    site: Option<&str>,
) -> tungstenite::Result<Page> {
    use tungstenite::client::IntoClientRequest;
    let url = format!("ws://{}/v1/realtime{query}", address(link));
    let mut request = url.into_client_request().unwrap();
    if let Some(bearer) = bearer {
        let value = format!("Bearer {bearer}").parse().unwrap();
        request.headers_mut().insert("Authorization", value);
    }
    if let Some(site) = site {
        request
            .headers_mut()
            .insert("Origin", site.parse().unwrap());
    }
    handshake(request, TcpStream::connect(address(link)).unwrap())
}

fn handshake<S: Read + Write>(
    request: impl tungstenite::client::IntoClientRequest,
    stream: S,
) -> tungstenite::Result<Page<S>> {
    tungstenite::client(request, stream)
        .map(|(socket, _)| socket)
        .map_err(|error| match error {
            tungstenite::HandshakeError::Failure(error) => error,
            tungstenite::HandshakeError::Interrupted(_) => unreachable!("blocking socket"),
        })
}

fn status<S>(result: tungstenite::Result<Page<S>>) -> u16 {
    match result {
        Err(tungstenite::Error::Http(response)) => response.status().as_u16(),
        other => panic!("Expected an HTTP refusal, got {:?}", other.map(drop)),
    }
}

/// Visits again until whoever held the seat has left it.
fn once_free<S>(mut visit: impl FnMut() -> tungstenite::Result<Page<S>>) -> Page<S> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match visit() {
            Ok(visitor) => return visitor,
            refused => assert_eq!(status(refused), 409),
        }
        assert!(Instant::now() < deadline, "The seat was never freed");
        thread::sleep(Duration::from_millis(2));
    }
}

fn question(door: &Door) -> (ThreadId, Robot) {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(ask) = door.console.asks.next() {
            return ask;
        }
        assert!(Instant::now() < until, "Nobody was asked");
        thread::sleep(Duration::from_millis(2));
    }
}

fn queue_robot(door: &Door, robot: Robot) -> Receiver<Option<Arc<Approval>>> {
    let (answer, replies) = mpsc::channel();
    assert!(door.console.asks.join(
        robot,
        Waiter {
            until: Instant::now() + Duration::from_secs(5),
            connected: Box::new(|| true),
            answer,
        },
    ));
    replies
}

/// Adds a connection that waits for `robot` until the returned flag is cleared, if
/// there is room for it.
fn hold_question(asks: &Prompts, robot: Robot) -> Option<Arc<AtomicBool>> {
    let (answer, _) = mpsc::channel();
    let connected = Arc::new(AtomicBool::new(true));
    let held = connected.clone();
    let waiter = Waiter {
        until: Instant::now() + Duration::from_secs(5),
        connected: Box::new(move || held.load(Ordering::SeqCst)),
        answer,
    };
    asks.join(robot, waiter).then_some(connected)
}

/// Remembers the robot in `ask` while another process has the cache, so that the decision
/// is still being saved when `meanwhile` runs.
fn saving<T: Send>(
    door: &Door,
    cache: &Path,
    ask: (ThreadId, Robot),
    stopped: &AtomicBool,
    meanwhile: impl FnOnce(&Prompts) -> T + Send,
) -> T {
    let lock = hold(&cache.join("serve")).unwrap();
    let asks = &*door.console.asks;
    thread::scope(|scope| {
        let others = scope.spawn(move || {
            // An answered question is no longer the next one. Its save waits for the lock.
            let until = Instant::now() + Duration::from_secs(5);
            while asks.next() == Some(ask) {
                assert!(Instant::now() < until, "The question was not answered");
                thread::sleep(Duration::from_millis(2));
            }
            let result = meanwhile(asks);
            drop(lock);
            result
        });
        door.settle(ask, stopped, || Ok(Some(Decision::Remember)))
            .unwrap();
        others.join().unwrap()
    })
}

/// Visits without the key while the person answers as `decide` says, when asked.
fn asking<T: Send>(
    door: &Door,
    decide: impl FnOnce() -> Result<Option<Decision>>,
    visit: impl FnOnce() -> T + Send,
) -> T {
    thread::scope(|scope| {
        let visitor = scope.spawn(visit);
        let ask = question(door);
        assert_eq!(ask.1.peer(), ROBOT);
        door.settle(ask, &AtomicBool::new(false), decide).unwrap();
        visitor.join().unwrap()
    })
}

#[test]
fn phones_open_the_page_and_talk_over_https() {
    let cache = cache();
    // Loopback stands in for the Wi-Fi address.
    let network = Ipv4Addr::LOCALHOST;
    let door = Door::bind(
        0,
        &cache,
        Some(network),
        echo(),
        None,
        false,
        false,
        Ink::default(),
    )
    .unwrap();
    let link = door.links.network.as_deref().unwrap();
    let own = fs::read(cache.join("serve/127.0.0.1/certificate.der")).unwrap();
    fs::remove_dir_all(cache).unwrap();
    let port = address(link).parse::<SocketAddr>().unwrap().port();
    let connect = || client(&own, IpAddr::from(network).into(), port);
    let page = exchange(connect(), "GET / HTTP/1.1\r\n\r\n");
    assert!(page.starts_with("HTTP/1.1 200 ") && page.ends_with(PAGE));
    let url = format!("wss://{}/v1/realtime?key={}", address(link), key(link));
    let mut socket = handshake(url, connect()).unwrap();
    assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
    socket.send("hello".into()).unwrap();
    assert_eq!(socket.read().unwrap().to_text().unwrap(), "hello");
}

#[test]
fn api_routes_and_preflights_do_not_need_approval_or_a_free_seat() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    for require_key in [false, true] {
        let cache = cache();
        let door = loopback(&cache, offers(address), require_key);
        fs::remove_dir_all(cache).unwrap();
        let link = &door.links.here;
        let _seat = seated(&door);
        let ask = |method: &str, path: &str, headers: &str| {
            let line = format!("{method} {path}?key=secret HTTP/1.1");
            request(link, &format!("{line}\r\nOrigin: null\r\n{headers}\r\n"))
        };
        for path in ["/", "/talk", "/favicon.ico"] {
            let response = ask("OPTIONS", path, "");
            api_refusal(&response, 404, "not_found");
            assert!(!response.contains("Access-Control-Allow-Methods"));
        }
        // A base URL without /v1 is the likely mistake, so the refusal says so.
        for path in ["/capabilities", "/audio/speech"] {
            let response = ask("GET", path, "");
            api_refusal(&response, 404, "not_found");
            assert!(response.contains("Start API paths with /v1"), "{response}");
        }
        let visit = format!(
            "GET /v1/realtime HTTP/1.1\r\n{UPGRADE}Authorization: Bearer {}\r\n\r\n",
            key(link)
        );
        api_refusal(&request(link, &visit), 409, "busy");
        for path in ["/v1", "/v1/missing", "/v1/models/", "/v1/capabilities/"] {
            for method in ["GET", "OPTIONS"] {
                let response = ask(method, path, "");
                api_error(&response, 404, "not_found");
                assert!(!response.contains("secret"));
            }
        }
        for (path, status) in [
            ("/v1/missing", 404),
            ("/v1/models", 405),
            ("/v1/capabilities", 405),
        ] {
            let response = ask("HEAD", path, "");
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with(&format!("HTTP/1.1 {status} ")));
            assert!(!headers.contains("Content-Length:"));
            assert!(body.is_empty());
        }
        for (path, method) in [
            ("/v1/capabilities", "GET"),
            ("/v1/models", "GET"),
            ("/v1/audio/voices", "GET"),
            ("/v1/audio/speech", "POST"),
            ("/v1/audio/transcriptions", "POST"),
            ("/v1/realtime", "GET"),
        ] {
            let wrong_method = if method == "GET" { "POST" } else { "GET" };
            let wrong = ask(wrong_method, path, "Upgrade: websocket\r\n");
            api_error(&wrong, 405, "method_not_allowed");
            assert!(wrong.contains(&format!("\r\nAllow: {method}\r\n")));
            let headers = format!(
                "Access-Control-Request-Method: {method}\r\nAccess-Control-Request-Headers: authorization\r\n"
            );
            let preflight = ask("OPTIONS", path, &headers);
            assert!(preflight.starts_with("HTTP/1.1 204 No Content\r\n"));
            assert!(preflight.contains(ANY_SITE));
            assert!(preflight.contains(&format!("Access-Control-Allow-Methods: {method}\r\n")));
            assert!(preflight.contains("Authorization"));
            assert!(preflight.contains("Access-Control-Allow-Private-Network: true\r\n"));
            assert!(!preflight.contains("Set-Cookie"));
        }
        let key_only = "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n";
        for request in [
            ask("GET", "/v1/realtime", ""),
            ask("GET", "/v1/realtime", key_only),
            ask("GET", "/v1/capabilities", UPGRADE),
            ask("GET", "/v1/models", UPGRADE),
            ask("POST", "/v1/audio/speech", "Upgrade: websocket\r\n"),
        ] {
            api_error(&request, 400, "invalid_request");
        }
        assert!(door.console.asks.is_empty());
    }
}

#[test]
fn a_private_default_leaves_transcription_and_model_listing_available() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let api = private_default(server.local_addr().unwrap());
    let door = Door::bind(
        0,
        &cache,
        Some(Ipv4Addr::LOCALHOST),
        Service::Modular(api),
        None,
        false,
        false,
        Ink::default(),
    )
    .unwrap();
    let links = &door.links;
    fs::remove_dir_all(cache).unwrap();
    let link = &links.here;
    let host = address(link);
    let guide = links
        .guide(&Ink::default(), 80, &["<QR>".into()])
        .join("\n");
    assert!(guide.contains("built-in voice") && guide.contains("transcription"));
    for unavailable in ["<QR>", "/#", "/realtime", "DUMMY", "Voice     "] {
        assert!(!guide.contains(unavailable), "{guide}");
    }
    assert!(!door.console.approvals_active && links.guide.bare.is_none());
    assert!(request(link, "GET / HTTP/1.1\r\n\r\n").ends_with(PAGE));
    let upgrade = UPGRADE.replace("localhost", host);

    // Hold a transcription open. Denied work cannot wait in line or report busy.
    let mut client = TcpStream::connect(host).unwrap();
    write!(
        client,
        "POST /v1/audio/transcriptions HTTP/1.1\r\nHost: {host}\r\nContent-Length: 3\r\n\r\nwav"
    )
    .unwrap();
    let (ready, arrived) = mpsc::channel();
    let listener = server.try_clone().unwrap();
    thread::spawn(move || ready.send(listener.accept().unwrap().0).unwrap());
    let mut runner = arrived.recv_timeout(Duration::from_secs(5)).unwrap();
    let sent = fixed_post(&runner);
    assert!(sent.starts_with(b"POST /v1/audio/transcriptions ") && sent.ends_with(b"wav"));
    let models = request(
        link,
        &format!("GET /v1/models HTTP/1.1\r\nHost: {host}\r\n\r\n"),
    );
    assert!(models.starts_with("HTTP/1.1 200 ") && models.contains(r#""id":"boubou""#));
    let here = format!("Host: {host}\r\n");
    for (method, path, headers) in [
        ("GET", "/v1/audio/voices", &here),
        ("POST", "/v1/audio/speech", &here),
        ("GET", "/v1/realtime", &upgrade),
    ] {
        let ask = |method, extra| {
            request(
                link,
                &format!("{method} {path} HTTP/1.1\r\n{headers}{extra}\r\n"),
            )
        };
        assert!(ask("OPTIONS", "Origin: null\r\n").starts_with("HTTP/1.1 204 "));
        api_error(
            &ask(method, "Origin: null\r\nAuthorization: Bearer wrong\r\n"),
            401,
            "invalid_api_key",
        );
        api_refusal(&ask(method, ""), 403, "voice_access_denied");
        let auth = format!("Origin: null\r\nAuthorization: Bearer {}\r\n", key(link));
        let denied = ask(method, &auth);
        api_error(&denied, 403, "voice_access_denied");
        assert!(denied.contains("built-in voice") && !denied.contains(key(link)));
    }
    let post = format!(
        "POST /v1/audio/speech HTTP/1.1\r\n{here}Content-Length: bad\r\nExpect: 100-continue\r\n\r\n"
    );
    api_refusal(&request(link, &post), 403, "voice_access_denied");
    runner
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK")
        .unwrap();
    drop(runner);
    assert!(exchange(client, "").ends_with("\r\n\r\nOK"));
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    assert!(door.console.asks.is_empty());
}

#[test]
fn robots_cannot_approve_a_private_voice() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let api = private_default(server.local_addr().unwrap());
    let (door, link) = lan(&cache, Some(api), false);
    let head = |auth: &str| format!("GET /v1/realtime HTTP/1.1\r\n{UPGRADE}{auth}\r\n");
    let keyed = head(&format!("Authorization: Bearer {}\r\n", key(&link)));
    api_refusal(&request(&link, &keyed), 403, "tls_required");
    let tls = || lan_tls(&cache, &link);
    api_refusal(
        &exchange(tls(), &head("Authorization: Bearer wrong\r\n")),
        401,
        "invalid_api_key",
    );
    api_refusal(&exchange(tls(), &keyed), 403, "voice_access_denied");
    for saved in [false, true] {
        if saved {
            remember_both(&door.console.approvals);
        }
        for encrypted in [false, true] {
            let stream = robot_stream(&cache, &link, encrypted);
            api_refusal(
                &exchange(stream, &head("Authorization: Bearer DUMMY\r\n")),
                403,
                "voice_access_denied",
            );
            assert!(door.console.asks.is_empty());
        }
    }
    server.set_nonblocking(true).unwrap();
    assert_eq!(server.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    fs::remove_dir_all(cache).unwrap();
}

/// Read a fixed-length request as bytes, including any surplus in the final read.
pub(in crate::http) fn fixed_post(mut stream: &TcpStream) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut sent = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let read = stream.read(&mut buffer).unwrap();
        assert_ne!(read, 0);
        sent.extend_from_slice(&buffer[..read]);
        let Some(end) = sent.windows(4).position(|pair| pair == b"\r\n\r\n") else {
            continue;
        };
        let length = str::from_utf8(&sent[..end])
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("Content-Length: ")?.parse::<usize>().ok())
            .unwrap();
        if sent.len() >= end + 4 + length {
            return sent;
        }
    }
}

/// A runner that says whether it is idle, and answers every text with "read".
fn runner_that_confirms(idle: Arc<AtomicBool>) -> Option<Fixed> {
    use std::io::BufRead;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let idle = Arc::clone(&idle);
            thread::spawn(move || {
                let mut reader = io::BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut head).unwrap(), 0);
                }
                assert!(head.contains(RUNNER_KEY));
                if head.starts_with("GET /private/idle ") {
                    // Like a real runner, a refusal means it exhausted its idle wait.
                    let until = Instant::now() + CONFIRMING / 2;
                    while !idle.load(Ordering::SeqCst) && Instant::now() < until {
                        thread::sleep(WAITING);
                    }
                    let status = match idle.load(Ordering::SeqCst) {
                        true => "204 No Content",
                        false => "503 Service Unavailable",
                    };
                    write!(stream, "HTTP/1.1 {status}\r\nConnection: close\r\n\r\n").unwrap();
                } else if head.starts_with("GET /v1/realtime") {
                    stream
                        .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n")
                        .unwrap();
                    let _ = reader.read_to_end(&mut Vec::new());
                } else {
                    // Read the whole text, "{}", then close as a runner does.
                    reader.read_exact(&mut [0; 2]).unwrap();
                    stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nread")
                        .unwrap();
                }
            });
        }
    });
    Some(Fixed {
        confirms_idle: true,
        ..offers(address).unwrap()
    })
}

fn leave_robot(stream: &mut TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.shutdown(Shutdown::Write)?;
    assert_eq!(stream.read(&mut [0])?, 0);
    Ok(())
}

#[test]
fn transcription_only_open_uses_headless_lifecycle_without_flag() {
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = cache();
    let options = Options {
        port: 0,
        local: false,
        require_key: false,
        self_signed: false,
        headless: false,
        lan: false,
        ink: Ink::default(),
        files: None,
    };
    let service = Service::Transcription(offers(runner.local_addr().unwrap()).unwrap());
    let door = Door::open(&options, &cache, service).unwrap();
    assert!(door.headless);
    assert!(!door.console.approvals_active);
    let stopped = AtomicBool::new(false);
    let result = door.wait(&stopped, || {
        stopped.store(true, Ordering::SeqCst);
        Ok(())
    });
    result.unwrap();
    assert!(cache.join("serve/key").is_file());
    drop(door);
    fs::remove_dir_all(cache).unwrap();
}

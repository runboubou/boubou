//! One keyed loopback listener for the Windows tray and the profile-free CLI.
use super::{claim, form, ready, upload};
use crate::{DEFAULT_PORT, MAX_HEADERS, MAX_HTTP_HEAD, MAX_REQUESTS, MODEL, input, receive, same};
use anyhow::{Context, Result, bail};
use boubou_runtime::{
    models::{
        DETECTOR, PARAKEET, POCKET_SPEECH_PROFILE,
        windows::{self as verify, Component, install},
    },
    workers::{
        pool::{Pool, Unavailable},
        windows::{self, Endpoint, Owner},
    },
};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

type Source = (PathBuf, PathBuf, String);

struct Service {
    source: Option<Source>,
    key: String,
    pool: Arc<Pool>,
    stop: Arc<AtomicBool>,
}

fn bind() -> io::Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, DEFAULT_PORT))
}

/// Serves until `stop` is set, first waiting while another process, such as `boubou serve`, has
/// the port.
pub fn desktop(source: Option<Source>, stop: Arc<AtomicBool>, pool: Arc<Pool>) -> Result<()> {
    let pause = || thread::sleep(Duration::from_millis(500));
    match claim(&stop, bind, pause)? {
        Some(listener) => listen(listener, source, stop, pool, io::sink()),
        None => Ok(()),
    }
}

pub fn serve(source: Option<Source>, stop: Arc<AtomicBool>, output: impl Write) -> Result<()> {
    let listener = bind().context("Cannot bind the local API on 127.0.0.1:2682.")?;
    listen(
        listener,
        source,
        stop,
        Arc::new(Pool::new(u64::MAX)),
        output,
    )
}

fn listen(
    listener: TcpListener,
    source: Option<Source>,
    stop: Arc<AtomicBool>,
    pool: Arc<Pool>,
    mut output: impl Write,
) -> Result<()> {
    listener.set_nonblocking(true)?;
    let home = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Missing LOCALAPPDATA.")?)
        .join("BouBou");
    std::fs::create_dir_all(&home)?;
    verify::local(&home)?;
    let (path, key) = windows::local_key(&home)?;
    let source =
        source.or_else(|| install::RELEASE.map(|release| release.files(&home.join("runner"))));
    let service = Service {
        source,
        key,
        pool,
        stop,
    };
    let _ = writeln!(
        output,
        "Ready: http://127.0.0.1:{DEFAULT_PORT}/v1\nAPI key file: {}",
        path.display()
    );
    thread::scope(|scope| {
        let mut requests: Vec<thread::ScopedJoinHandle<'_, ()>> = Vec::new();
        let mut last = Instant::now();
        while !service.stop.load(Ordering::Acquire) {
            if last.elapsed() >= Duration::from_secs(10) {
                last = Instant::now();
                service.pool.expire(last);
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    requests.retain(|h| !h.is_finished());
                    if requests.len() < MAX_REQUESTS {
                        let server = &service;
                        if let Ok(handle) = thread::Builder::new().spawn_scoped(scope, move || {
                            let _ = server.answer(&stream);
                        }) {
                            requests.push(handle);
                        }
                    }
                }
                // A client may disconnect before accept. It does not own the listener.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    continue;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(20))
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    })
}

fn reply(mut stream: &TcpStream, status: &str, value: Value) -> Result<()> {
    let body = serde_json::to_vec(&value)?;
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    Ok(())
}

fn stopping(stream: &TcpStream) -> Result<()> {
    error(
        stream,
        "503 Service Unavailable",
        "shutting_down",
        "The local service is stopping.",
    )
}

fn error(stream: &TcpStream, status: &str, code: &str, message: &str) -> Result<()> {
    let kind = if status.starts_with('5') {
        "server_error"
    } else {
        "invalid_request_error"
    };
    reply(
        stream,
        status,
        json!({"error":{"type":kind,"code":code,"message":message}}),
    )
}

impl Service {
    fn model(&self, component: Component, id: &str, op: &str) -> Value {
        let installed = self
            .source
            .as_ref()
            .is_some_and(|(root, index, pin)| verify::installed(root, index, pin, component));
        input::model(
            id,
            op,
            installed,
            self.pool.loaded(component) && windows::component_occupied(component),
        )
    }

    fn answer(&self, mut stream: &TcpStream) -> Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_millis(200)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut head = [0; MAX_HTTP_HEAD];
        let mut used = 0;
        let start = Instant::now();
        while used < head.len()
            && start.elapsed() < Duration::from_secs(10)
            && !self.stop.load(Ordering::Acquire)
        {
            let Some(bytes) = receive(&mut stream, &mut head[used..])? else {
                return Ok(());
            };
            if bytes.is_empty() {
                continue;
            }
            used += bytes.len();
            let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
            let mut parsed = httparse::Request::new(&mut headers);
            match parsed.parse(&head[..used]) {
                Ok(httparse::Status::Complete(n)) => {
                    return self.dispatch(stream, &parsed, &head[n..used]);
                }
                Ok(httparse::Status::Partial) => (),
                Err(_) => break,
            }
        }
        error(
            stream,
            "400 Bad Request",
            "invalid_request",
            "Send a complete HTTP request.",
        )
    }

    fn dispatch(
        &self,
        mut stream: &TcpStream,
        request: &httparse::Request<'_, '_>,
        early: &[u8],
    ) -> Result<()> {
        let field = |name: &str| {
            let mut values = request
                .headers
                .iter()
                .filter(|h| h.name.eq_ignore_ascii_case(name));
            let first = values
                .next()
                .map(|h| str::from_utf8(h.value))
                .transpose()
                .ok()?;
            values.next().is_none().then_some(first)
        };
        let invalid = |(code, msg): (&str, &str)| error(stream, "400 Bad Request", code, msg);
        if field("Host") != Some(Some("127.0.0.1:2682"))
            || !matches!(field("Origin"), Some(None | Some("http://127.0.0.1:2682")))
        {
            return error(
                stream,
                "403 Forbidden",
                "invalid_request",
                "Use the local service address.",
            );
        }
        let uri = request.path.unwrap_or_default();
        let (path, query) = uri.split_once('?').unwrap_or((uri, ""));
        let params: Vec<_> = form_urlencoded::parse(query.as_bytes()).collect();
        if params.iter().any(|(k, _)| k == "key") {
            return invalid(("key_in_url", "Use a Bearer header."));
        }
        if field("Boubou-Runner-Key") != Some(None) || field("Authorization").is_none() {
            return invalid(("ambiguous_credentials", "Send the service key once."));
        }
        if !field("Authorization")
            .flatten()
            .and_then(|s| s.split_once(' '))
            .is_some_and(|(scheme, key)| {
                scheme.eq_ignore_ascii_case("bearer") && same(key.trim_start(), &self.key)
            })
        {
            return error(
                stream,
                "401 Unauthorized",
                "invalid_api_key",
                "Use the service API key.",
            );
        }
        let ok = |value| reply(stream, "200 OK", value);
        match (request.method.unwrap_or_default(), path) {
            ("GET", "/v1/capabilities") => return ok(input::capabilities(PARAKEET, false, false)),
            ("GET", "/v1/models") => {
                return ok(json!({"object":"list","data":[
                    input::model(DETECTOR,"detection",true,true),
                    self.model(Component::Speech,POCKET_SPEECH_PROFILE,"speech"),
                    self.model(Component::Transcription,PARAKEET,"transcription")
                ]}));
            }
            ("GET", "/v1/audio/voices") => {
                return match params.as_slice() {
                    [] => ok(input::voices(
                        boubou_runtime::models::definitions::speech_voice(),
                    )),
                    [(k, v)] if k == "model" && v == POCKET_SPEECH_PROFILE => ok(input::voices(
                        boubou_runtime::models::definitions::speech_voice(),
                    )),
                    _ => invalid(input::MODEL_ERROR),
                };
            }
            ("POST", "/v1/audio/speech" | "/v1/audio/transcriptions" | "/v1/audio/detections") => {}
            _ => {
                return error(
                    stream,
                    "404 Not Found",
                    "not_found",
                    "Use an operation listed by /v1/capabilities.",
                );
            }
        }
        let socket = stream;
        let body = match upload::collect(path, request, &mut stream, socket, early, &self.stop) {
            Ok(body) => body,
            Err(upload::End::TooLarge) => {
                return error(
                    stream,
                    "413 Content Too Large",
                    "body_too_large",
                    "Send a smaller request.",
                );
            }
            Err(upload::End::UploadTimeout) => {
                return error(
                    stream,
                    "408 Request Timeout",
                    "upload_timeout",
                    "Finish uploading the request.",
                );
            }
            Err(upload::End::ShuttingDown) => return stopping(stream),
            Err(_) => return invalid(("invalid_request", "Check the request body.")),
        };
        let kind = field("Content-Type").flatten().unwrap_or("");
        let (component, bytes, data) = if path == "/v1/audio/speech" {
            if !input::json_content(kind) {
                return invalid(("invalid_content_type", "Use application/json for speech."));
            }
            let Ok(mut data) = serde_json::from_slice::<Value>(&body) else {
                return invalid(("invalid_json", "Expected a JSON object."));
            };
            if data["model"] != POCKET_SPEECH_PROFILE {
                return invalid(input::MODEL_ERROR);
            }
            if !data["input"].as_str().is_some_and(input::valid_text) {
                return invalid(("invalid_input", "Provide between 1 and 4096 characters."));
            }
            if !data["voice"].is_null() {
                let voice = boubou_runtime::models::definitions::speech_voice();
                if data["voice"] != voice && data["voice"] != "default" {
                    return invalid(("unsupported_voice", "Choose a voice offered by this model."));
                }
                data["voice"] = voice.into();
            }
            data["model"] = MODEL.into();
            (
                Component::Speech,
                Component::Speech.memory(&[]),
                serde_json::to_vec(&data)?,
            )
        } else {
            let Some(form) = form::parse(kind, &body) else {
                return invalid(("invalid_audio", "Send a multipart file and its model."));
            };
            let model = form.fields.get("model").copied().unwrap_or("");
            if path == "/v1/audio/detections" {
                return match input::detection(model, form.file) {
                    Ok(v) => ok(v),
                    Err(e) => invalid(e),
                };
            }
            if model != PARAKEET {
                return invalid(input::MODEL_ERROR);
            }
            (
                Component::Transcription,
                Component::Transcription.memory(form.file),
                form.replace_model(MODEL),
            )
        };
        self.post(stream, component, bytes, path, kind, &data)
    }

    fn post(
        &self,
        stream: &TcpStream,
        component: Component,
        bytes: u64,
        path: &str,
        kind: &str,
        body: &[u8],
    ) -> Result<()> {
        // Cancel only this cold start if its caller leaves during verification or loading.
        let cancelled = Arc::new(AtomicBool::new(false));
        stream.set_read_timeout(Some(Duration::from_millis(30)))?;
        let result = thread::scope(|scope| {
            let start = scope.spawn(|| self.acquire(component, bytes, cancelled.clone()));
            while !start.is_finished() {
                if self.stop.load(Ordering::Acquire) || gone(stream) {
                    cancelled.store(true, Ordering::Release);
                    break;
                }
            }
            start.join().unwrap()
        });
        let unavailable = || {
            error(
                stream,
                "503 Service Unavailable",
                "runner_unavailable",
                "The requested model could not start. Check the installed files.",
            )
        };
        if self.stop.load(Ordering::Acquire) {
            return stopping(stream);
        }
        let mut lease = match result {
            Ok(lease) => lease,
            Err(err) => {
                return match err.downcast_ref::<Unavailable>() {
                    Some(Unavailable::Busy) => error(
                        stream,
                        "409 Conflict",
                        "busy",
                        "The requested model is busy.",
                    ),
                    Some(Unavailable::Capacity) => error(
                        stream,
                        "503 Service Unavailable",
                        "insufficient_capacity",
                        "The model set exceeds local capacity.",
                    ),
                    None => unavailable(),
                };
            }
        };
        if cancelled.load(Ordering::Acquire) {
            if lease.endpoint().is_ok_and(idle) {
                lease.release();
            }
            return Ok(());
        }
        let Ok(endpoint) = lease.endpoint() else {
            return unavailable();
        };
        let Ok(mut worker) = TcpStream::connect_timeout(&endpoint.address, Duration::from_secs(1))
        else {
            return unavailable();
        };
        worker.set_write_timeout(Some(Duration::from_secs(5)))?;
        worker.set_read_timeout(Some(Duration::from_millis(80)))?;
        write!(
            worker,
            "POST {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            endpoint.address,
            endpoint.runner_key,
            body.len()
        )?;
        worker.write_all(body)?;
        let mut buffer = [0; 16 * 1024];
        let mut started = false;
        let mut last = Instant::now();
        let mut client = stream;
        while !self.stop.load(Ordering::Acquire) && last.elapsed() < upload::RUNNER_IDLE {
            match receive(&mut worker, &mut buffer)? {
                Some([]) if gone(stream) => return Ok(()),
                Some([]) => continue,
                Some(data) => {
                    client.write_all(data)?;
                    started = true;
                    last = Instant::now();
                }
                None => {
                    if !started {
                        return unavailable();
                    }
                    // The selected runner publishes its admission state after releasing its seat.
                    if idle(endpoint) {
                        lease.release();
                    }
                    return Ok(());
                }
            }
        }
        if started {
            return Ok(());
        }
        if self.stop.load(Ordering::Acquire) {
            return stopping(stream);
        }
        error(
            stream,
            "504 Gateway Timeout",
            "runner_timeout",
            "The model did not answer in time.",
        )
    }

    fn acquire(
        &self,
        component: Component,
        bytes: u64,
        cancelled: Arc<AtomicBool>,
    ) -> Result<boubou_runtime::workers::pool::Lease<'_>> {
        let (root, index, pin) = self.source.as_ref().context("No local installation.")?;
        self.pool.acquire(component, bytes, || {
            let mut owner = Owner::default();
            owner.start_component(root, index, pin, cancelled.clone(), component)?;
            let deadline = Instant::now() + Duration::from_secs(300);
            while Instant::now() < deadline {
                windows::check_startup(&cancelled)?;
                if ready(owner.check()?.address, deadline) {
                    owner.check()?;
                    return Ok(owner);
                }
                thread::sleep(Duration::from_millis(75));
            }
            verify::recheck(root);
            bail!("Timed out starting a local model.")
        })
    }
}

fn gone(stream: &TcpStream) -> bool {
    match stream.peek(&mut [0]) {
        Ok(_) => true,
        Err(e) => !matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ),
    }
}

fn idle(endpoint: &Endpoint) -> bool {
    let check = || -> Result<bool> {
        let response = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(1))
            .build()?
            .get(format!("http://{}/v1/capabilities", endpoint.address))
            .bearer_auth(&endpoint.runner_key)
            .send()?
            .error_for_status()?;
        use std::io::Read;
        let status: Value = serde_json::from_reader(response.take(65536))?;
        Ok(status["state"] == "idle")
    };
    check().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn discovery_needs_a_key_but_no_installation() {
        let service = Service {
            source: None,
            key: "local-test".into(),
            pool: Arc::new(Pool::new(0)),
            stop: Arc::default(),
        };
        let ask = |method: &str, path: &str, headers: &str, body: &str| {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            write!(client,"{method} /v1/{path} HTTP/1.1\r\nHost: 127.0.0.1:2682\r\n{headers}Content-Length: {}\r\n\r\n{body}",body.len()).unwrap();
            let (socket, _) = listener.accept().unwrap();
            service.answer(&socket).unwrap();
            drop(socket);
            let mut reply = String::new();
            client.read_to_string(&mut reply).unwrap();
            serde_json::from_str::<Value>(reply.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        let key = "Authorization: Bearer local-test\r\n";
        assert_eq!(
            ask("GET", "models", "", "")["error"]["code"],
            "invalid_api_key"
        );
        assert_eq!(
            ask("GET", "models", &key.repeat(2), "")["error"]["code"],
            "ambiguous_credentials"
        );
        assert_eq!(
            ask("GET", "models?key=unused", key, "")["error"]["code"],
            "key_in_url"
        );
        let cap = ask("GET", "capabilities", key, "");
        assert_eq!(cap["selection"], "request");
        assert!(cap["realtime"].is_null());
        assert_eq!(cap["voice_registration"], false);
        let models = ask("GET", "models", key, "");
        let tts = models["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == POCKET_SPEECH_PROFILE)
            .unwrap();
        assert_eq!(tts["installed"]["speech"], false);
        assert_eq!(tts["loaded"]["speech"], false);
        let headers = format!("{key}Content-Type: application/json\r\n");
        for (model, code) in [
            (PARAKEET, "unsupported_model"),
            (POCKET_SPEECH_PROFILE, "runner_unavailable"),
        ] {
            let body = json!({"model":model,"input":"Hello."}).to_string();
            assert_eq!(
                ask("POST", "audio/speech", &headers, &body)["error"]["code"],
                code
            );
        }
    }
}

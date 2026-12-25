//! The Wyoming protocol, for a smart home on this computer. Each request becomes the HTTP request
//! that a local app without the key would send, so the gateway decides about it as it always does.
//! Wyoming has no key and no encryption: it is offered on loopback only.

use super::{
    Desk, MAX_CHANNELS, MAX_FILE_BYTES, MAX_HTTP_HEAD, MAX_MESSAGE, MAX_RATE, MAX_WAITING,
    Transport, WAITING, answer, finish_refused_upload, receive,
    upload::{MAX_SPEECH_BODY, UPLOAD_IDLE},
};
use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use std::{
    io::{self, Cursor, ErrorKind, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

/// Each can hold a recording of [`MAX_FILE_BYTES`] in memory: the one at the runner, those waiting
/// in line and one more, which can still ask what there is.
pub(super) const MAX_CLIENTS: usize = MAX_WAITING + 2;
/// The most bytes of an event's header line, of its data and of a payload that is not audio.
const MAX_EVENT: usize = MAX_SPEECH_BODY as usize;
/// The most JSON that an answer of the gateway or the runner takes.
const MAX_ANSWER: usize = 1 << 20;
/// The one program of each kind that `info` lists.
const PROGRAM: &str = "boubou";
/// Parts the form that carries a recording. No sound happens to contain it.
const BOUNDARY: &str = "boubou-wyoming-2f1f7c0e5b6d4a35a1c8";

const STOPPING: &str = "boubou serve is stopping.";

/// Reads `--wyoming-port`. An address is refused, not ignored.
pub(super) fn port(value: &str) -> Result<u16, String> {
    let step = "give only a port, such as 10300. Boubou offers Wyoming on 127.0.0.1 alone, because the protocol has no key";
    value.parse().map_err(|_| step.into())
}

pub(super) fn listen(port: u16) -> Result<TcpListener> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port)).with_context(|| {
        format!("Cannot listen on port {port} for Wyoming. Choose another with --wyoming-port.")
    })
}

/// Why a connection ends.
enum End {
    /// The client left, or never spoke Wyoming. It hears nothing.
    Quiet,
    /// The client is told a code and a reason first. Neither ever holds a text or a transcript.
    Refused(&'static str, String),
}

impl From<io::Error> for End {
    fn from(_: io::Error) -> Self {
        Self::Quiet
    }
}

fn refused<T>(code: &'static str, reason: impl Into<String>) -> Result<T, End> {
    Err(End::Refused(code, reason.into()))
}

/// Answers one client until it leaves, breaks the protocol or is refused.
pub(super) fn serve(stream: TcpStream, desk: Arc<Desk>) {
    let mut client = Client {
        stream,
        early: Vec::new(),
        desk,
    };
    if let Err(End::Refused(code, text)) = client.run() {
        let told = write_event(&mut client.stream, "error", &error(code, &text), &[]);
        if told.is_ok() {
            // The client may still be sending its recording, and reads the reason afterwards.
            let _ = finish_refused_upload(&client.stream);
        }
    }
}

struct Client {
    stream: TcpStream,
    /// What was read before it was needed.
    early: Vec<u8>,
    desk: Arc<Desk>,
}

/// An event without its payload, whose length follows.
struct Event {
    kind: String,
    data: Map<String, Value>,
    payload: usize,
}

/// A recording on its way in.
#[derive(Default)]
struct Recording {
    language: Option<String>,
    format: Option<Format>,
    audio: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq)]
struct Format {
    rate: u32,
    /// Bytes of one sample. Wyoming's samples are those of a WAV file.
    width: u16,
    channels: u16,
}

impl Client {
    fn run(&mut self) -> Result<(), End> {
        self.stream.set_nodelay(true)?;
        self.stream
            .set_write_timeout(Some(Duration::from_secs(5)))?;
        let mut recording = None;
        while let Some(event) = self.event(recording.is_some())? {
            let data = &event.data;
            if event.kind != "audio-chunk" {
                self.skip(event.payload)?;
            }
            match event.kind.as_str() {
                "describe" => {
                    let info = self.info()?;
                    write_event(&mut self.stream, "info", &info, &[])?;
                }
                "ping" => {
                    let same = json!({"text": text(data, "text")?});
                    write_event(&mut self.stream, "pong", &same, &[])?;
                }
                "select-program" if text(data, "name")? != Some(PROGRAM) => {
                    return refused(
                        "program_not_found",
                        format!("The only program is {PROGRAM}."),
                    );
                }
                "synthesize" => self.speak(data)?,
                "transcribe" => {
                    recording = Some(Recording {
                        language: self.language(data)?,
                        ..Recording::default()
                    });
                }
                "audio-start" => {
                    let recording = recording.get_or_insert_default();
                    recording.format = Some(Format::read(data)?);
                    recording.audio.clear();
                }
                "audio-chunk" => {
                    let format = Format::read(data)?;
                    let recording = recording.get_or_insert_default();
                    if *recording.format.get_or_insert(format) != format {
                        return refused(
                            "invalid_audio",
                            "Send every audio-chunk with the rate, width and channels of its audio-start.",
                        );
                    }
                    // The client chose the length, so adding to it could overflow.
                    if event.payload > MAX_FILE_BYTES as usize - recording.audio.len() {
                        return refused("body_too_large", "Send at most 25 MiB of audio.");
                    }
                    self.read(event.payload, |bytes| {
                        recording.audio.extend_from_slice(bytes)
                    })?;
                }
                "audio-stop" => {
                    let Some(recording) = recording.take() else {
                        return refused("empty_audio", "Send audio before audio-stop.");
                    };
                    self.transcribe(recording)?;
                }
                // Clients that can stream a text also send it whole, in `synthesize`. Wyoming asks
                // a server to drop every event it does not know.
                _ => {}
            }
        }
        Ok(())
    }

    /// The next event, or `None` once the client has gone or was idle for too long. `busy` says
    /// that it owes the rest of a recording.
    fn event(&mut self, busy: bool) -> Result<Option<Event>, End> {
        let until = Instant::now() + UPLOAD_IDLE;
        if self.early.is_empty() {
            match self.fill(until) {
                Err(End::Refused(..)) if !busy => return Ok(None),
                more => more?,
            }
        }
        // A browser's request starts with its method, and a TLS client with a record type. Both
        // are dropped before their bodies are read.
        if self.early[0] != b'{' {
            return Err(End::Quiet);
        }
        let until = Instant::now() + UPLOAD_IDLE;
        let mut searched = 0;
        let end = loop {
            let found = self.early[searched..]
                .iter()
                .position(|&byte| byte == b'\n');
            if let Some(at) = found.map(|at| searched + at) {
                break at;
            }
            searched = self.early.len();
            if searched > MAX_EVENT {
                return refused("event_too_large", "Send event headers of at most 64 KiB.");
            }
            self.fill(until)?;
        };
        let header: Vec<u8> = self.early.drain(..=end).collect();
        let Ok(Value::Object(mut header)) = serde_json::from_slice(&header) else {
            return Err(End::Quiet);
        };
        let Some(Value::String(kind)) = header.remove("type") else {
            return Err(End::Quiet);
        };
        let length = |name| match header.get(name) {
            None | Some(Value::Null) => Ok(0),
            Some(length) => length
                .as_u64()
                .and_then(|length| usize::try_from(length).ok())
                .ok_or(End::Quiet),
        };
        let (more, payload) = (length("data_length")?, length("payload_length")?);
        let mut data = match header.remove("data") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(data)) => data,
            Some(_) => return Err(End::Quiet),
        };
        if more > MAX_EVENT || kind != "audio-chunk" && payload > MAX_EVENT {
            return refused(
                "event_too_large",
                "Send at most 64 KiB of data in one event.",
            );
        }
        if more > 0 {
            let mut bytes = Vec::with_capacity(more);
            self.read(more, |part| bytes.extend_from_slice(part))?;
            let Ok(Value::Object(more)) = serde_json::from_slice(&bytes) else {
                return Err(End::Quiet);
            };
            data.extend(more);
        }
        Ok(Some(Event {
            kind,
            data,
            payload,
        }))
    }

    /// Waits for more bytes. Refuses a client that stays silent past `until`, or once Boubou stops.
    fn fill(&mut self, until: Instant) -> Result<(), End> {
        self.stream.set_read_timeout(Some(WAITING))?;
        let mut buffer = [0; 16 * 1024];
        loop {
            if self.desk.closing() {
                return refused("shutting_down", STOPPING);
            }
            match receive(&mut self.stream, &mut buffer)? {
                None => return Err(End::Quiet),
                Some([]) if Instant::now() >= until => {
                    return refused(
                        "upload_timeout",
                        "The request stopped for 30 seconds before it was complete. Send it again.",
                    );
                }
                Some([]) => {}
                Some(bytes) => {
                    self.early.extend_from_slice(bytes);
                    return Ok(());
                }
            }
        }
    }

    /// Hands the next `length` bytes to `take` as they come.
    fn read(&mut self, mut length: usize, mut take: impl FnMut(&[u8])) -> Result<(), End> {
        while length > 0 {
            if self.early.is_empty() {
                self.fill(Instant::now() + UPLOAD_IDLE)?;
            }
            let part = length.min(self.early.len());
            take(&self.early[..part]);
            self.early.drain(..part);
            length -= part;
        }
        Ok(())
    }

    fn skip(&mut self, length: usize) -> Result<(), End> {
        self.read(length, |_| ())
    }

    /// What `describe` answers: the operations and voices that a local app without the key finds.
    fn info(&mut self) -> Result<Value, End> {
        let capabilities = self.get("/v1/capabilities")?;
        let mut info = json!({
            "asr": [], "tts": [], "handle": [], "intent": [], "wake": [], "mic": [], "snd": []
        });
        if capabilities["transcription"].is_object() {
            let name = capabilities["components"]["stt"].as_str();
            let mut model = artifact(name.unwrap_or_default(), None);
            model["languages"] = heard(&capabilities).into();
            let mut program = artifact(PROGRAM, Some("Boubou speech recognition"));
            program["models"] = json!([model]);
            // A recording ends when the client says so.
            program["requires_external_vad"] = true.into();
            info["asr"] = json!([program]);
        }
        if capabilities["speech"].is_object() {
            let list = self.get("/v1/audio/voices")?;
            let voices = list["voices"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|voice| {
                    let (id, name) = (voice["id"].as_str(), voice["name"].as_str());
                    let mut offered = artifact(id.unwrap_or_default(), name);
                    offered["languages"] = spoken(voice).collect();
                    offered
                });
            let mut program = artifact(PROGRAM, Some("Boubou voices"));
            program["voices"] = voices.collect();
            program["supports_synthesize_streaming"] = false.into();
            info["tts"] = json!([program]);
        }
        Ok(info)
    }

    fn speak(&mut self, data: &Map<String, Value>) -> Result<(), End> {
        let Some(input) = text(data, "text")? else {
            return refused("invalid_request", "Send the text to speak in `text`.");
        };
        if !matches!(text(data, "text_format")?, None | Some("text")) {
            return refused(
                "unsupported_parameter",
                "Boubou reads plain text only. Leave out `text_format` or send \"text\".",
            );
        }
        let none = Map::new();
        let voice = match data.get("voice") {
            None | Some(Value::Null) => &none,
            Some(Value::Object(voice)) => voice,
            Some(_) => return refused("invalid_request", "`voice` must be an object."),
        };
        if text(voice, "speaker")?.is_some() {
            return refused(
                "unsupported_parameter",
                "No voice has several speakers. Leave out `voice.speaker`.",
            );
        }
        let name = match (text(voice, "name")?, text(voice, "language")?) {
            (Some(name), _) => Some(name.to_owned()),
            (None, Some(language)) => Some(self.speaker_of(language)?),
            (None, None) => None,
        };
        let mut request = json!({"input": input, "response_format": "pcm"});
        if let Some(name) = name {
            request["voice"] = name.into();
            request["strict_voice"] = true.into();
        }
        let request = request.to_string();
        let head = format!(
            "POST /v1/audio/speech HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            request.len()
        );
        self.ask(&head, Cursor::new(request.into_bytes()), true)?;
        Ok(())
    }

    /// The first listed voice that speaks `language`, which is the default one if it does.
    fn speaker_of(&mut self, language: &str) -> Result<String, End> {
        let list = self.get("/v1/audio/voices")?;
        let voices = list["voices"].as_array().into_iter().flatten();
        let found = voices.into_iter().find(|voice| {
            spoken(voice).any(|code| {
                code.as_str()
                    .is_some_and(|c| c.eq_ignore_ascii_case(language))
            })
        });
        match found.and_then(|voice| voice["id"].as_str()) {
            Some(id) => Ok(id.to_owned()),
            None => refused(
                "voice_not_found",
                "No voice speaks the language in `voice.language`. `info` lists the languages.",
            ),
        }
    }

    /// Checks what `transcribe` asks for, and gives the language if the recognizer can be told one.
    /// One that finds the language itself needs no telling, but has to know it.
    fn language(&mut self, data: &Map<String, Value>) -> Result<Option<String>, End> {
        for bias in ["transcript_names", "transcript_terms"] {
            let blank = |value: &Value| value.is_null() || *value == json!([]);
            if !data.get(bias).is_none_or(blank) {
                return refused(
                    "unsupported_parameter",
                    format!("The recognizer cannot be given words to expect. Leave out `{bias}`."),
                );
            }
        }
        let (name, language) = (text(data, "name")?, text(data, "language")?);
        if name.is_none() && language.is_none() {
            return Ok(None);
        }
        let capabilities = self.get("/v1/capabilities")?;
        if name.is_some_and(|name| capabilities["components"]["stt"] != name) {
            return refused(
                "model_not_found",
                "This recognition model is not loaded. `info` lists the one that is.",
            );
        }
        let Some(language) = language else {
            return Ok(None);
        };
        let known = heard(&capabilities);
        let Some(code) = known.iter().find(|c| c.eq_ignore_ascii_case(language)) else {
            return refused(
                "unsupported_parameter",
                "The recognizer does not know the language in `language`. `info` lists the ones it knows.",
            );
        };
        let told = capabilities["transcription"]["language_hint"] == true;
        Ok(told.then(|| (*code).to_owned()))
    }

    fn transcribe(&mut self, recording: Recording) -> Result<(), End> {
        let Some(format) = recording.format else {
            return refused("empty_audio", "Send audio before audio-stop.");
        };
        let audio = recording.audio;
        if !audio
            .len()
            .is_multiple_of(usize::from(format.width * format.channels))
        {
            return refused("invalid_audio", "The audio ends in the middle of a sample.");
        }
        let mut form = String::new();
        if let Some(language) = recording.language {
            form = format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{language}\r\n"
            );
        }
        form += &format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"recording.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        );
        let mut start = form.into_bytes();
        start.extend(format.wav(audio.len() as u32));
        let end = format!("\r\n--{BOUNDARY}--\r\n").into_bytes();
        let head = format!(
            "POST /v1/audio/transcriptions HTTP/1.1\r\n\
             Content-Type: multipart/form-data; boundary={BOUNDARY}\r\nContent-Length: {}\r\n",
            start.len() + audio.len() + end.len()
        );
        let body = Cursor::new(start)
            .chain(Cursor::new(audio))
            .chain(Cursor::new(end));
        let answer = self.ask(&head, body, false)?;
        let transcript = json!({"text": answer["text"].as_str().unwrap_or_default()});
        write_event(&mut self.stream, "transcript", &transcript, &[])?;
        Ok(())
    }

    fn get(&mut self, path: &str) -> Result<Value, End> {
        self.ask(&format!("GET {path} HTTP/1.1\r\n"), io::empty(), false)
    }

    /// Has the gateway answer an HTTP request that never leaves this process. With `speaks`, a
    /// successful answer goes to the client as audio.
    fn ask(
        &mut self,
        head: &str,
        body: impl Read + Send + 'static,
        speaks: bool,
    ) -> Result<Value, End> {
        let local = self.stream.local_addr()?;
        let transport = Transport {
            peer: self.stream.peer_addr()?.ip(),
            local,
            encrypted: false,
        };
        // The same rules as for a local app that connects itself: no key, so no shared voice.
        let head = format!("{head}Host: {local}\r\n\r\n").into_bytes();
        let exchange = Arc::new(Mutex::new(Exchange {
            request: Box::new(Cursor::new(head).chain(body)),
            client: self.stream.try_clone()?,
            early: std::mem::take(&mut self.early),
            speaks,
            head: Vec::new(),
            left: None,
            body: Vec::new(),
            ended: None,
        }));
        // An error can also mean that the runner failed partway. A client that left hears nothing.
        let _ = answer(
            Shared(Arc::clone(&exchange)),
            &self.stream,
            transport,
            &self.desk,
        );
        let mut exchange = exchange.lock().unwrap();
        self.early = std::mem::take(&mut exchange.early);
        match exchange.ended.take() {
            Some(Ok(answer)) => Ok(answer),
            // It has been told, or cannot be.
            Some(Err(())) => Err(End::Quiet),
            None if self.desk.closing() => refused("shutting_down", STOPPING),
            None => refused(
                "runner_unavailable",
                "The voice runner stopped before the answer was complete.",
            ),
        }
    }
}

/// The connection that the gateway sees: it reads one request and writes one answer.
struct Exchange {
    request: Box<dyn Read + Send>,
    client: TcpStream,
    /// What the client sends meanwhile, for afterwards.
    early: Vec<u8>,
    /// Pass a successful answer on as audio.
    speaks: bool,
    /// The answer's status line and header fields, until they are whole.
    head: Vec<u8>,
    /// Whether the answer is a success, and how much of its body is to come.
    left: Option<(bool, usize)>,
    /// The body so far, or the part of a sample.
    body: Vec<u8>,
    /// The whole answer, or that the client was told an error or takes no more events.
    ended: Option<Result<Value, ()>>,
}

struct Shared(Arc<Mutex<Exchange>>);

impl Read for Shared {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut exchange = self.0.lock().unwrap();
        let read = exchange.request.read(buffer)?;
        if read > 0 {
            return Ok(read);
        }
        // From here on the gateway only looks whether the client is still there.
        if exchange.early.len() >= MAX_MESSAGE {
            // The rest stays unread, and so does a goodbye.
            thread::sleep(WAITING);
            return Err(ErrorKind::WouldBlock.into());
        }
        let read = exchange.client.read(buffer)?;
        exchange.early.extend_from_slice(&buffer[..read]);
        Ok(read)
    }
}

impl Write for Shared {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().take(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Exchange {
    fn tell(&mut self, kind: &str, data: &Value, payload: &[u8]) -> io::Result<()> {
        let told = write_event(&mut self.client, kind, data, payload);
        if told.is_err() {
            // It may have part of this event, so another one would be read as the rest.
            self.ended = Some(Err(()));
        }
        told
    }

    fn take(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.ended.is_some() {
            return Ok(());
        }
        let Some((success, left)) = self.left else {
            return self.start(bytes);
        };
        let bytes = &bytes[..bytes.len().min(left)];
        self.body.extend_from_slice(bytes);
        let left = left - bytes.len();
        self.left = Some((success, left));
        if success && self.speaks {
            let whole = self.body.len() & !1;
            if whole > 0 {
                let audio: Vec<u8> = self.body.drain(..whole).collect();
                self.tell("audio-chunk", &spoken_format(), &audio)?;
            }
        } else if self.body.len() > MAX_ANSWER {
            return Err(ErrorKind::InvalidData.into());
        }
        if left == 0 {
            self.end(success)?;
        }
        Ok(())
    }

    /// Reads the head of the answer, and what came with it.
    fn start(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.head.extend_from_slice(bytes);
        let mut fields = [httparse::EMPTY_HEADER; 64];
        let mut answer = httparse::Response::new(&mut fields);
        let parsed = answer.parse(&self.head).map_err(io::Error::other)?;
        let httparse::Status::Complete(end) = parsed else {
            if self.head.len() > MAX_HTTP_HEAD {
                return Err(ErrorKind::InvalidData.into());
            }
            return Ok(());
        };
        let rest = self.head[end..].to_vec();
        let status = answer.code.unwrap_or_default();
        if status < 200 {
            self.head.clear();
            return self.start(&rest);
        }
        let mut lengths = answer.headers.iter();
        let length = lengths.find(|h| h.name.eq_ignore_ascii_case("Content-Length"));
        let length = length.and_then(|h| str::from_utf8(h.value).ok()?.parse().ok());
        let length = length.ok_or(ErrorKind::InvalidData)?;
        self.left = Some((status == 200, length));
        if status == 200 && self.speaks {
            self.tell("audio-start", &spoken_format(), &[])?;
        }
        self.take(&rest)
    }

    fn end(&mut self, success: bool) -> io::Result<()> {
        let answer = serde_json::from_slice::<Value>(&self.body).unwrap_or_default();
        if !success {
            let error = &answer["error"];
            let code = error["code"].as_str().unwrap_or("request_failed");
            let text = error["message"].as_str().unwrap_or("The request failed.");
            self.tell("error", &self::error(code, text), &[])?;
        } else if self.speaks {
            self.tell("audio-stop", &json!({}), &[])?;
        }
        self.ended = Some(success.then_some(answer).ok_or(()));
        Ok(())
    }
}

impl Format {
    /// Reads the format of `audio-start` or `audio-chunk`, within what a transcription accepts.
    fn read(data: &Map<String, Value>) -> Result<Self, End> {
        let field = |name: &str, most: u32| match data.get(name).and_then(Value::as_u64) {
            Some(value) if (1..=u64::from(most)).contains(&value) => Ok(value as u32),
            _ => refused(
                "invalid_audio",
                format!("Send the audio's `{name}` as a whole number from 1 to {most}."),
            ),
        };
        Ok(Self {
            rate: field("rate", MAX_RATE)?,
            width: field("width", 4)? as u16,
            channels: field("channels", MAX_CHANNELS)? as u16,
        })
    }

    /// The header of a WAV file with `length` bytes of samples.
    fn wav(self, length: u32) -> Vec<u8> {
        let frame = self.width * self.channels;
        let mut header = b"RIFF".to_vec();
        header.extend((36 + length).to_le_bytes());
        header.extend(b"WAVEfmt \x10\0\0\0\x01\0");
        header.extend(self.channels.to_le_bytes());
        header.extend(self.rate.to_le_bytes());
        header.extend((self.rate * u32::from(frame)).to_le_bytes());
        header.extend(frame.to_le_bytes());
        header.extend((self.width * 8).to_le_bytes());
        header.extend(b"data");
        header.extend(length.to_le_bytes());
        header
    }
}

/// The format of the runner's `pcm`.
fn spoken_format() -> Value {
    json!({"rate": 24000, "width": 2, "channels": 1})
}

/// The codes of the languages that the loaded recognizer knows. Those of a custom pipeline are
/// unknown.
fn heard(capabilities: &Value) -> Vec<&'static str> {
    match capabilities["components"]["stt"].as_str() {
        Some("parakeet-tdt-0.6b-v3") => crate::profiles::parakeet_languages().collect(),
        Some("whisper-large-v3-turbo") => crate::modular::LANGUAGES.map(|(code, _)| code).to_vec(),
        // It is set to English.
        Some("whisper-tiny") => vec!["en"],
        _ => Vec::new(),
    }
}

/// The codes of the languages that a voice of `/v1/audio/voices` speaks.
fn spoken(voice: &Value) -> impl Iterator<Item = Value> {
    let languages = voice["languages"].as_array().into_iter().flatten();
    languages.map(|language| language["code"].clone())
}

/// What `info` says about each program, model and voice.
fn artifact(name: &str, description: Option<&str>) -> Value {
    json!({
        "name": name, "description": description, "installed": true, "version": null,
        "attribution": {"name": "Offered by Boubou", "url": "https://github.com/runboubou/boubou"},
    })
}

/// A text field that may be missing.
fn text<'a>(data: &'a Map<String, Value>, field: &str) -> Result<Option<&'a str>, End> {
    match data.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => refused("invalid_request", format!("`{field}` must be text.")),
    }
}

fn error(code: &str, text: &str) -> Value {
    json!({"text": text, "code": code})
}

fn write_event(
    stream: &mut impl Write,
    kind: &str,
    data: &Value,
    payload: &[u8],
) -> io::Result<()> {
    // Readers limit the length of a line, so the data follows it, as in the published clients.
    let data = data.to_string();
    let header = json!({"type": kind, "data_length": data.len(), "payload_length": payload.len()});
    let mut event = format!("{header}\n{data}").into_bytes();
    event.extend_from_slice(payload);
    stream.write_all(&event)
}

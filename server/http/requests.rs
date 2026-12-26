//! Dispatch a validated local request to one model. Public credentials terminate here.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod realtime;
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
mod runner;
mod speech;
use super::*;
use crate::input::{self, MODEL_ERROR};
use boubou_runtime::{
    Runtime,
    models::catalog::{CLONER, DETECTOR, DETECTOR_BACKEND, Model},
    voices::registry::Registered,
    workers::pool::Unavailable,
};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use native::describe;
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
use runner::describe;
use serde::de::{DeserializeSeed, Deserializer, MapAccess, Visitor};
use serde_json::{Value, json};

const BACKEND_ERROR: &str = "Choose a backend offered for this model.";

// Refuse ambiguous controls before serde_json::Value keeps only the last occurrence.
// Keep the event ID so a WebSocket caller can match the refusal to its request.
struct Fields;

impl<'de> DeserializeSeed<'de> for Fields {
    type Value = (Value, Option<String>);

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<Self::Value, D::Error> {
        decoder.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for Fields {
    type Value = (Value, Option<String>);

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a request object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut object = serde_json::Map::new();
        let mut duplicate = None;
        while let Some(key) = map.next_key::<String>()? {
            let value = if matches!(key.as_str(), "session" | "response" | "context_budget") {
                let (options, repeated) = map.next_value_seed(Fields)?;
                if let Some(field) = repeated {
                    duplicate.get_or_insert_with(|| format!("{key}.{field}"));
                }
                options
            } else {
                map.next_value()?
            };
            if object.contains_key(&key) {
                duplicate.get_or_insert(key);
            } else {
                object.insert(key, value);
            }
        }
        Ok((Value::Object(object), duplicate))
    }
}

fn fields(body: &[u8]) -> serde_json::Result<(Value, Option<String>)> {
    let mut decoder = serde_json::Deserializer::from_slice(body);
    let result = Fields.deserialize(&mut decoder)?;
    decoder.end()?;
    Ok(result)
}

pub(super) struct Request<'a, 'h> {
    pub runtime: &'a Runtime,
    pub files: Option<Beside>,
    pub desk: &'a Arc<Desk>,
    pub socket: &'a TcpStream,
    pub parsed: &'a httparse::Request<'h, 'h>,
    pub early: &'a [u8],
    pub cors: &'static str,
    pub access: Access,
}

struct Working<'a>(&'a AtomicUsize);

impl Drop for Working<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn models(runtime: &Runtime, files: Option<Beside>) -> Vec<Value> {
    let mut data = Vec::new();
    if files.is_none() {
        let mut item = input::model(DETECTOR, "detection", true, true);
        item["operations"]["detection"] = json!({
            "default_backend": DETECTOR_BACKEND,
            "backends": [{"id": DETECTOR_BACKEND, "installed": true, "loaded": true}]
        });
        data.push(item);
    }
    for model in Model::supported() {
        let op = model.operation();
        if files.is_some_and(|allowed| match op {
            "speech" => !allowed.speech || model == Model::PrivateVoice,
            "transcription" => !allowed.transcription,
            _ => true,
        }) {
            continue;
        }
        let (installed, loaded) = runtime.state(model);
        let item = if let Some(pos) = data.iter().position(|item| item["id"] == model.id()) {
            let item = &mut data[pos];
            // The summary describes the default. Keep every backend's state below.
            if item["installed"][op].is_null() {
                item["capabilities"].as_array_mut().unwrap().push(op.into());
                item["installed"][op] = installed.into();
                item["loaded"][op] = loaded.into();
            }
            item
        } else {
            data.push(input::model(model.id(), op, installed, loaded));
            data.last_mut().unwrap()
        };
        let mut backend = match model {
            Model::Speech(binding) => json!({
                "id": binding.backend,
                "default_voice": binding.voice, "voices": [binding.voice],
                "formats": ["pcm", "wav"], "sample_rate_hz": 24000, "channels": 1,
                "incremental": true, "max_input_chars": MAX_INPUT_CHARS
            }),
            _ => describe(model, item),
        };
        if backend.is_null() {
            continue;
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if op == "speech" {
            backend["max_audio_seconds"] = boubou_runtime::tts::MAX_AUDIO_SECONDS.into();
        }
        backend["installed"] = installed.into();
        backend["loaded"] = loaded.into();
        let operation = &mut item["operations"][op];
        if operation.is_null() {
            *operation = json!({"default_backend": backend["id"], "backends": []});
        }
        operation["backends"].as_array_mut().unwrap().push(backend);
    }
    data
}

/// The model and backend that a form names. An error is the field to correct.
fn choice<'a>(form: &form::Form<'a>) -> Result<(&'a str, Option<&'a str>), &'static str> {
    let named = |name: &str| form.fields.get(name).copied();
    let model = named("model").filter(|id| !id.trim().is_empty());
    let backend = named("backend");
    if backend.is_some_and(|id| id.trim().is_empty()) {
        return Err("backend");
    }
    Ok((model.ok_or("model")?, backend))
}

impl Request<'_, '_> {
    // Register before checking admission so shutdown either waits for us or refuses us.
    fn begin(&self) -> Option<Working<'_>> {
        self.desk.working.fetch_add(1, Ordering::SeqCst);
        (!self.desk.closing()).then_some(Working(&self.desk.working))
    }

    fn send(&self, stream: &mut impl Write, status: &str, body: Value) -> Result<()> {
        respond(
            stream,
            status,
            "application/json",
            self.cors,
            Some(&body.to_string()),
        )
    }

    fn complete(
        &self,
        stream: &mut impl Write,
        kind: &str,
        backend: &str,
        body: &str,
    ) -> Result<()> {
        let headers = format!("{}Boubou-Backend: {backend}\r\n", self.cors);
        respond(stream, "200 OK", kind, &headers, Some(body))
    }

    fn invalid(&self, stream: &mut impl Write, (code, detail): (&str, &str)) -> Result<()> {
        self.send(
            stream,
            "400 Bad Request",
            json!({"error":{"type":"invalid_request_error","message":detail,"code":code,"param":null}}),
        )
    }

    fn failure(&self, stream: &mut impl Write, error: anyhow::Error) -> Result<()> {
        match error.downcast_ref::<Unavailable>() {
            None if error.is::<boubou_runtime::Cancelled>() => {
                if !self.desk.closing() {
                    // The client has left.
                    return Ok(());
                }
                Refusal::ShuttingDown.send(stream, self.cors, false)
            }
            Some(Unavailable::Busy) => Refusal::Busy.send(stream, self.cors, false),
            Some(Unavailable::Capacity) => {
                let error = json!({"code":"insufficient_capacity", "type":"server_error",
                    "message":"The model set exceeds local capacity.", "param":null});
                self.send(stream, "503 Service Unavailable", json!({"error": error}))
            }
            None => Refusal::RunnerUnavailable.send(stream, self.cors, false),
        }
    }

    fn field(&self, name: &str) -> Option<&str> {
        let mut values = self
            .parsed
            .headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case(name));
        let first = str::from_utf8(values.next()?.value).ok()?;
        values.next().is_none().then_some(first)
    }

    pub fn handle(
        &self,
        mut client: impl Stream + 'static,
        path: &str,
        query: &str,
        route: Route,
    ) -> Result<()> {
        match route {
            Route::Capabilities => {
                let cloner = self.files.is_none() && Model::select("speech", CLONER).is_some();
                let recognizer = Model::supported()
                    .find(|model| model.operation() == "transcription")
                    .map_or("", Model::id);
                let mut details = input::capabilities(recognizer, cloner, self.files.is_none());
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                native::capabilities(&mut details);
                if boubou_runtime::models::catalog::speech(
                    boubou_runtime::models::POCKET_SPEECH_PROFILE,
                    None,
                )
                .is_err()
                {
                    details["speech"] = Value::Null;
                }
                if let Some(files) = self.files {
                    details["detection"] = Value::Null;
                    if !files.speech {
                        details["speech"] = Value::Null;
                    }
                    if !files.transcription {
                        details["transcription"] = Value::Null;
                    }
                }
                return self.send(&mut client, "200 OK", details);
            }
            Route::Models => {
                let list = json!({"object": "list", "data": models(self.runtime, self.files)});
                return self.send(&mut client, "200 OK", list);
            }
            Route::Voices => return self.voices(&mut client, query),
            Route::Realtime => return self.realtime(client, query),
            Route::Transcriptions | Route::Speech => {}
        }
        if let Some(id) = path.strip_prefix("/v1/audio/voices/") {
            let voice_key = self.field("Boubou-Voice-Key").unwrap_or("");
            if self.access != Access::Key || !self.runtime.voices.revoke(id, voice_key) {
                return Refusal::VoiceAccessDenied.send(&mut client, self.cors, false);
            }
            return self.send(&mut client, "200 OK", json!({"id":id,"deleted":true}));
        }
        if path == "/v1/audio/voices" && self.access != Access::Key {
            Refusal::VoiceAccessDenied.send(&mut client, self.cors, false)?;
            let _ = finish_refused_upload(self.socket);
            return Ok(());
        }
        let kind = self.field("Content-Type").unwrap_or("");
        let body = match upload::collect(
            path,
            self.parsed,
            &mut client,
            self.socket,
            self.early,
            &self.desk.closing,
        ) {
            Ok(body) => body,
            Err(end) => return finish(end, &mut client, self.socket, self.cors),
        };
        if let Some((field, _)) = form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k != "key")
        {
            return self.bad(
                &mut client,
                &field,
                "Send audio options in the request body.",
            );
        }
        if path == "/v1/audio/speech" {
            return self.speech(client, kind, &body);
        }
        self.recording(client, path, kind, &body)
    }

    fn recording(
        &self,
        mut client: impl Stream,
        path: &str,
        kind: &str,
        body: &[u8],
    ) -> Result<()> {
        let Some(form) = form::parse(kind, body) else {
            return self.invalid(
                &mut client,
                ("invalid_audio", "Send a multipart file and its model."),
            );
        };
        if path == "/v1/audio/detections" {
            let (model, backend) = match choice(&form) {
                Ok(choice) => choice,
                Err(field) => return self.bad(&mut client, field, "Specify a non-empty value."),
            };
            let known = |name: &&String| matches!(name.as_str(), "model" | "backend");
            if let Some(name) = form.fields.keys().find(|name| !known(name)) {
                return self.bad(&mut client, name, "Unsupported detection option.");
            }
            let backend = match boubou_runtime::models::catalog::detection(model, backend) {
                Ok(id) => id,
                Err(error) => return self.unsupported(&mut client, error),
            };
            return match input::detection(model, form.file) {
                Ok(spans) => {
                    let spans = spans.to_string();
                    self.complete(&mut client, "application/json", backend, &spans)
                }
                Err(error) => self.invalid(&mut client, error),
            };
        }
        if path == "/v1/audio/voices" {
            let model = form.fields.get("model").copied().unwrap_or("");
            if model != CLONER || Model::select("speech", model).is_none() {
                return self.invalid(&mut client, MODEL_ERROR);
            }
            if form.fields.contains_key("backend") {
                return self.unsupported(
                    &mut client,
                    boubou_runtime::models::catalog::Unsupported::Backend,
                );
            }
            if let Some(name) = form
                .fields
                .keys()
                .find(|k| !matches!(k.as_str(), "model" | "text" | "language" | "consent"))
            {
                return self.bad(&mut client, name, "Unsupported registration option.");
            }
            let (Some(text), Some(lang)) = (form.fields.get("text"), form.fields.get("language"))
            else {
                return self.invalid(
                    &mut client,
                    (
                        "invalid_voice",
                        "Provide a reference recording, text and language.",
                    ),
                );
            };
            if form.fields.get("consent") != Some(&"true") {
                return self.invalid(
                    &mut client,
                    ("consent_required", "Confirm permission to use this voice."),
                );
            }
            let Ok(reg) = self.runtime.voices.enroll(form.file, text, lang) else {
                return self.invalid(
                    &mut client,
                    (
                        "invalid_voice",
                        "Check the recording, words and language or revoke unused voices.",
                    ),
                );
            };
            return self.send(
                &mut client,
                "201 Created",
                json!({"id":reg.id,"model":CLONER,"voice_key":reg.token}),
            );
        }
        self.transcription(client, kind, &form)
    }

    fn post(
        &self,
        mut client: impl Stream,
        model: Model,
        body: &[u8],
        kind: &str,
        voice: Option<Arc<Registered>>,
    ) -> Result<()> {
        let share = voice.as_deref();
        let stop = &self.desk.cancelled;
        if share.is_some_and(|s| !s.on()) {
            return Refusal::VoiceUnavailable.send(&mut client, self.cors, false);
        }
        let Some(working) = self.begin() else {
            return Refusal::ShuttingDown.send(&mut client, self.cors, false);
        };
        let lease = match self.runtime.run(model, share, &self.desk.closing) {
            Ok(lease) => lease,
            Err(error) => return self.failure(&mut client, error),
        };
        // Finish draining before a discarded lease waits for its worker to exit.
        let _working = working;
        if share.is_some_and(|s| !s.on()) {
            return Refusal::VoiceUnavailable.send(&mut client, self.cors, false);
        }
        let api = Api::new(lease.worker())?;
        let path = self.parsed.path.unwrap().split('?').next().unwrap();
        let post = upload::Post::buffered(&api, path, kind, body.len(), share);
        let end = post.relay(&mut client, self.socket, body, self.cors, stop);
        if voice.is_none() && api.idle(stop, Instant::now() + CONFIRMING).unwrap_or(false) {
            lease.release()
        }
        finish(end?, &mut client, self.socket, self.cors)
    }
}

pub(super) fn finish(
    end: upload::End,
    stream: &mut impl Stream,
    socket: &TcpStream,
    cors: &str,
) -> Result<()> {
    let refuse = |why: Refusal, stream: &mut _| why.send(stream, cors, false);
    match end {
        upload::End::Done => Ok(()),
        upload::End::BadFraming | upload::End::TooLarge => {
            refuse(
                if matches!(end, upload::End::TooLarge) {
                    Refusal::BodyTooLarge
                } else {
                    Refusal::Framing
                },
                stream,
            )?;
            let _ = finish_refused_upload(socket);
            Ok(())
        }
        upload::End::UploadTimeout => refuse(Refusal::UploadTimeout, stream),
        upload::End::Stalled => Ok(()),
        upload::End::Unavailable => refuse(Refusal::RunnerUnavailable, stream),
        upload::End::RunnerTimeout => refuse(Refusal::RunnerTimeout, stream),
        upload::End::Withdrawn => refuse(Refusal::VoiceUnavailable, stream),
        upload::End::ShuttingDown => refuse(Refusal::ShuttingDown, stream),
        upload::End::EarlyReply => {
            let _ = finish_refused_upload(socket);
            Ok(())
        }
    }
}

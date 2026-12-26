//! Dispatch a validated local request to one model. Public credentials terminate here.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod native;
mod speech;
use super::*;
use crate::{
    host::chat,
    input::{self, MODEL_ERROR},
};
use boubou_runtime::{
    Runtime,
    models::catalog::{CLONER, DETECTOR, Model, RECOGNIZER, components},
    voices::registry::Registered,
    workers::pool::Unavailable,
};
use serde_json::{Value, json};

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
        data.push(input::model(DETECTOR, "detection", true, true));
    }
    for model in Model::supported() {
        if files.is_some_and(|allowed| match model {
            Model::Speech(_) => !allowed.speech,
            Model::Transcription => !allowed.transcription,
            Model::Realtime(_) | Model::PrivateVoice => true,
        }) {
            continue;
        }
        let (installed, loaded) = runtime.state(model);
        let op = model.operation();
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
        if let Model::Speech(binding) = model {
            let operation = &mut item["operations"]["speech"];
            if operation.is_null() {
                *operation = json!({"default_backend": binding.backend, "backends": []});
            }
            let backends = operation["backends"].as_array_mut().unwrap();
            backends.push(json!({
                "id": binding.backend, "installed": installed, "loaded": loaded,
                "default_voice": binding.voice, "voices": [binding.voice],
                "formats": ["pcm", "wav"], "sample_rate_hz": 24000, "channels": 1,
                "incremental": true, "max_input_chars": MAX_INPUT_CHARS
            }));
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            {
                backends.last_mut().unwrap()["max_audio_seconds"] =
                    boubou_runtime::tts::MAX_AUDIO_SECONDS.into();
            }
        }
        if let Model::Realtime(id) = model {
            let (stt, llm, tts) = components(id);
            item["components"] = json!({"tts": tts, "stt": stt, "llm": llm});
            let offered = boubou_runtime::offered::Conversation::app(id).voices;
            item["realtime_voices"] =
                json!(offered.choices().map(|(id, _)| id).collect::<Vec<_>>());
        }
    }
    data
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

    fn invalid(&self, stream: &mut impl Write, (code, detail): (&str, &str)) -> Result<()> {
        self.send(
            stream,
            "400 Bad Request",
            json!({"error":{"type":"invalid_request_error","message":detail,"code":code}}),
        )
    }

    fn failure(&self, stream: &mut impl Write, error: anyhow::Error) -> Result<()> {
        match error.downcast_ref::<Unavailable>() {
            None if error.is::<boubou_runtime::Cancelled>() => {
                Refusal::ShuttingDown.send(stream, self.cors, false)
            }
            Some(Unavailable::Busy) => Refusal::Busy.send(stream, self.cors, false),
            Some(Unavailable::Capacity) => {
                let error = json!({"code":"insufficient_capacity", "type":"server_error",
                    "message":"The model set exceeds local capacity."});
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
                let mut details = input::capabilities(RECOGNIZER, cloner, self.files.is_none());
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
            Route::Realtime => {
                let fields =
                    form_urlencoded::parse(query.as_bytes()).filter(|(key, _)| key != "key");
                let Some(model) = Model::realtime(fields) else {
                    return self.invalid(&mut client, MODEL_ERROR);
                };
                return self.realtime(client, model);
            }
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
        if path == "/v1/audio/speech" {
            return self.speech(client, kind, query, &body);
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
        let model = form.fields.get("model").copied().unwrap_or("");
        if path == "/v1/audio/detections" {
            return match input::detection(model, form.file) {
                Ok(spans) => self.send(&mut client, "200 OK", spans),
                Err(error) => self.invalid(&mut client, error),
            };
        }
        if path == "/v1/audio/voices" {
            if model != CLONER || Model::select("speech", model).is_none() {
                return self.invalid(&mut client, MODEL_ERROR);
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
        if model != RECOGNIZER {
            return self.invalid(&mut client, MODEL_ERROR);
        }
        self.post(
            client,
            Model::Transcription,
            &form.replace_model(MODEL),
            kind,
            None,
        )
    }

    fn post(
        &self,
        mut client: impl Stream,
        model: Model,
        body: &[u8],
        kind: &str,
        voice: Option<Arc<Registered>>,
    ) -> Result<()> {
        let share = voice.as_ref().map(|v| &v.share);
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
        let api = chat::api(lease.worker(), None, profile(model), false)?;
        let path = self.parsed.path.unwrap().split('?').next().unwrap();
        let post = upload::Post::buffered(&api, path, kind, body.len(), share);
        let end = post.relay(&mut client, self.socket, body, self.cors, stop);
        if voice.is_none() && api.idle(stop, Instant::now() + CONFIRMING).unwrap_or(false) {
            lease.release()
        }
        finish(end?, &mut client, self.socket, self.cors)
    }

    fn realtime(&self, mut client: impl Stream + 'static, model: Model) -> Result<()> {
        let Some(working) = self.begin() else {
            return Refusal::ShuttingDown.send(&mut client, self.cors, false);
        };
        let stop = &self.desk.cancelled;
        let lease = match self.runtime.run(model, None, &self.desk.closing) {
            Ok(lease) => lease,
            Err(error) => return self.failure(&mut client, error),
        };
        // Finish draining before a discarded lease waits for its worker to exit.
        let _working = working;
        let api = chat::api(lease.worker(), None, profile(model), false)?;
        if !api
            .idle(&self.desk.closing, Instant::now() + CONFIRMING)
            .unwrap_or(false)
        {
            if self.desk.closing() {
                return Refusal::ShuttingDown.send(&mut client, self.cors, false);
            }
            return Refusal::RunnerUnavailable.send(&mut client, self.cors, false);
        }
        let Ok(runner) = api.connect() else {
            return Refusal::RunnerUnavailable.send(&mut client, self.cors, false);
        };
        let request = realtime_request(&api, "", self.parsed.headers);
        let protocol = protocols(self.parsed.headers).any(|name| name == "realtime");
        let mut visitor = Stamped::new(
            client,
            (!self.cors.is_empty()).then_some(API_CORS.as_bytes()),
            Some(protocol),
        );
        visitor.model = Some(model.id());
        let result = relay(
            visitor,
            self.socket,
            runner,
            request,
            self.early.to_vec(),
            None,
            &self.desk.closing,
            &self.desk.ink,
        );
        if api.idle(stop, Instant::now() + CONFIRMING).unwrap_or(false) {
            lease.release()
        }
        result
    }
}

fn profile(model: Model) -> Profile {
    Profile {
        id: model.id(),
        tools: matches!(model, Model::Realtime(_)),
        decision_model: false,
        beside: Beside::ALL,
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
        upload::End::BadFraming => refuse(Refusal::Framing, stream),
        upload::End::TooLarge => refuse(Refusal::BodyTooLarge, stream),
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

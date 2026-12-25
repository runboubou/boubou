//! Dispatch a validated local request to one model. Public credentials terminate here.
use super::*;
use crate::host::chat;
use boubou_runtime::{
    Runtime,
    models::catalog::{CLONER, DETECTOR, Model, RECOGNIZER, components},
    vad,
    voices::registry::Registered,
    workers::pool::Unavailable,
};
use serde_json::{Value, json};

pub(super) struct Request<'a, 'h> {
    pub runtime: &'a Runtime,
    pub desk: &'a Arc<Desk>,
    pub socket: &'a TcpStream,
    pub parsed: &'a httparse::Request<'h, 'h>,
    pub early: &'a [u8],
    pub cors: &'static str,
    pub access: Access,
}

fn models(runtime: &Runtime) -> Vec<Value> {
    let mut data = vec![json!({
       "id": DETECTOR, "object": "model", "owned_by": "boubou", "created": 0,
       "capabilities": ["detection"], "installed": {"detection": true}, "loaded": {"detection": true}
    })];
    for model in Model::supported() {
        let (installed, loaded) = runtime.state(model);
        let pos = data.iter().position(|item| item["id"] == model.id());
        let item = if let Some(pos) = pos {
            &mut data[pos]
        } else {
            data.push(json!({"id":model.id(),"object":"model","owned_by":"boubou","created":0,"capabilities":[]}));
            data.last_mut().unwrap()
        };
        let op = model.operation();
        item["capabilities"].as_array_mut().unwrap().push(op.into());
        item["installed"][op] = installed.into();
        item["loaded"][op] = loaded.into();
        if let Model::Realtime(id) = model {
            let (stt, llm, tts) = components(id);
            item["components"] = json!({"tts": tts, "stt": stt, "llm": llm});
            let offered =
                boubou_runtime::models::install::Voices::default().for_apps(id, false, &[]);
            item["realtime_voices"] =
                json!(offered.choices().map(|(id, _)| id).collect::<Vec<_>>());
        }
    }
    data
}

fn realtime_model(query: &str) -> Option<Model> {
    let mut fields = std::collections::HashMap::new();
    for (name, value) in form_urlencoded::parse(query.as_bytes()) {
        if name == "key" {
            continue;
        }
        if !matches!(name.as_ref(), "model" | "tts" | "stt" | "llm")
            || fields.insert(name, value).is_some()
        {
            return None;
        }
    }
    if fields.is_empty() {
        return None;
    }
    let mut matches = Model::supported().filter(|model| {
        let Model::Realtime(id) = *model else {
            return false;
        };
        let (stt, llm, tts) = components(id);
        [("model", id), ("stt", stt), ("llm", llm), ("tts", tts)]
            .iter()
            .all(|(name, actual)| fields.get(*name).is_none_or(|asked| asked == actual))
    });
    let selected = matches.next()?;
    matches.next().is_none().then_some(selected)
}

impl Request<'_, '_> {
    fn send(&self, stream: &mut impl Write, status: &str, body: Value) -> Result<()> {
        respond(
            stream,
            status,
            "application/json",
            self.cors,
            Some(&body.to_string()),
        )
    }

    fn invalid(&self, stream: &mut impl Write, code: &str, detail: &str) -> Result<()> {
        self.send(
            stream,
            "400 Bad Request",
            json!({"error":{"type":"invalid_request_error","message":detail,"code":code}}),
        )
    }

    fn model_error(&self, client: &mut impl Write) -> Result<()> {
        self.invalid(
            client,
            "unsupported_model",
            "Choose a supported model for this operation from /v1/models.",
        )
    }

    fn failure(&self, stream: &mut impl Write, error: anyhow::Error) -> Result<()> {
        match error.downcast_ref::<Unavailable>() {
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
                let details = json!({
                    "object": "boubou.capabilities", "api_version": 1,
                    "service": "boubou", "selection": "request", "models": "/v1/models",
                    "detection": {"model": DETECTOR, "format": "wav", "channels": 1, "sample_rate_hz": 16000, "max_seconds": vad::MAX_SECONDS},
                    "speech": {"model": Model::Speech.id(), "formats": ["wav", "pcm"], "max_input_chars": MAX_INPUT_CHARS},
                    "transcription": {"model": RECOGNIZER},
                    "voice_registration": Model::select("speech", CLONER).is_some(),
                    "realtime": {"model": "query", "turn_detection": ["manual", "server_vad"]}
                });
                return self.send(&mut client, "200 OK", details);
            }
            Route::Models => {
                let list = json!({"object": "list", "data": models(self.runtime)});
                return self.send(&mut client, "200 OK", list);
            }
            Route::Voices => {
                let pairs: Vec<_> = form_urlencoded::parse(query.as_bytes())
                    .filter(|(k, _)| k != "key")
                    .collect();
                let id = match pairs.as_slice() {
                    [] => Model::Speech.id(),
                    [(k, v)] if k == "model" => v.as_ref(),
                    _ => return self.model_error(&mut client),
                };
                let list = if id == Model::Speech.id() {
                    json!({"voices": [{"id": "alba", "name": "Alba", "languages": [{"code": "en", "title": "English"}]}]})
                } else if let Some(model) = Model::select("realtime", id) {
                    serde_json::from_str(&crate::host::voices(model.id(), None))?
                } else {
                    return self.model_error(&mut client);
                };
                return self.send(&mut client, "200 OK", list);
            }
            Route::Realtime => {
                let Some(model) = realtime_model(query) else {
                    return self.model_error(&mut client);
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
            &self.desk.cancelled,
        ) {
            Ok(body) => body,
            Err(end) => return finish(end, &mut client, self.socket, self.cors),
        };
        if path == "/v1/audio/speech" {
            return self.speech(client, kind, &body);
        }
        self.recording(client, path, kind, &body)
    }

    fn speech(&self, mut client: impl Stream, kind: &str, body: &[u8]) -> Result<()> {
        if !kind
            .split(';')
            .next()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
        {
            return self.invalid(
                &mut client,
                "invalid_content_type",
                "Use application/json for speech.",
            );
        }
        let Ok(mut data) = serde_json::from_slice::<Value>(body) else {
            return self.invalid(&mut client, "invalid_json", "Expected a JSON object.");
        };
        let Some(model) = data["model"]
            .as_str()
            .and_then(|id| Model::select("speech", id))
        else {
            return self.model_error(&mut client);
        };
        if data["input"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty() || s.chars().count() > MAX_INPUT_CHARS)
        {
            return self.invalid(
                &mut client,
                "invalid_input",
                "Provide between 1 and 4096 characters.",
            );
        }
        let grant = if model == Model::PrivateVoice {
            let Some(voice) = data["voice"]
                .as_str()
                .and_then(|id| self.runtime.voices.get(id, self.field("Boubou-Voice-Key")?))
            else {
                return Refusal::VoiceAccessDenied.send(&mut client, self.cors, false);
            };
            if self.access != Access::Key {
                return Refusal::VoiceAccessDenied.send(&mut client, self.cors, false);
            }
            Some(voice)
        } else {
            if data["voice"] == "alba" {
                data["voice"] = "default".into();
            }
            if !data["voice"].is_null() && data["voice"] != "default" {
                return self.invalid(
                    &mut client,
                    "unsupported_voice",
                    "Choose a voice offered by this model.",
                );
            }
            None
        };
        data["model"] = MODEL.into();
        self.post(client, model, &serde_json::to_vec(&data)?, kind, grant)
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
                "invalid_audio",
                "Send a multipart file and its model.",
            );
        };
        let model = form.fields.get("model").copied().unwrap_or("");
        if path == "/v1/audio/detections" {
            if model != DETECTOR {
                return self.model_error(&mut client);
            }
            let Ok(spans) = vad::detect(form.file) else {
                return self.invalid(
                    &mut client,
                    "invalid_audio",
                    "Send a mono PCM16 WAV at 16000 Hz, up to 600 seconds.",
                );
            };
            return self.send(
                &mut client,
                "200 OK",
                json!({"model":model,"segments":spans}),
            );
        }
        if path == "/v1/audio/voices" {
            if model != CLONER || Model::select("speech", model).is_none() {
                return self.model_error(&mut client);
            }
            let (Some(text), Some(lang)) = (form.fields.get("text"), form.fields.get("language"))
            else {
                return self.invalid(
                    &mut client,
                    "invalid_voice",
                    "Provide a reference recording, text and language.",
                );
            };
            if form.fields.get("consent") != Some(&"true") {
                return self.invalid(
                    &mut client,
                    "consent_required",
                    "Confirm permission to use this voice.",
                );
            }
            let Ok(reg) = self.runtime.voices.enroll(form.file, text, lang) else {
                return self.invalid(
                    &mut client,
                    "invalid_voice",
                    "Check the recording, words and language or revoke unused voices.",
                );
            };
            return self.send(
                &mut client,
                "201 Created",
                json!({"id":reg.id,"model":CLONER,"voice_key":reg.token}),
            );
        }
        if model != RECOGNIZER {
            return self.model_error(&mut client);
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
        let lease = match self.runtime.run(model, share, stop) {
            Ok(lease) => lease,
            Err(error) => return self.failure(&mut client, error),
        };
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
        let stop = &self.desk.cancelled;
        let lease = match self.runtime.run(model, None, stop) {
            Ok(lease) => lease,
            Err(error) => return self.failure(&mut client, error),
        };
        let api = chat::api(lease.worker(), None, profile(model), false)?;
        if !api.idle(stop, Instant::now() + CONFIRMING).unwrap_or(false) {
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

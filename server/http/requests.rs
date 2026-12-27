//! Credentials end at the gateway. Only resolved choices and operation inputs reach Runtime.
mod discovery;
#[cfg(unix)]
pub(super) mod editor;
mod native;
mod realtime;
mod speech;
use super::*;
use boubou_runtime::parse_json;
use boubou_runtime::{
    models::catalog::{self, Model, Unsupported},
    workers::pool::Unavailable,
};
use serde_json::{Value, json};

const MODEL_ERROR: &str = "Choose a supported model for this operation from /v1/models.";
const BACKEND_ERROR: &str = "Choose a backend offered for this model.";

pub(super) struct Request<'a, 'h> {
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

pub(super) fn registration() -> bool {
    Model::supported().any(|model| matches!(model, Model::Reference(_)))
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
        mut client: impl Stream,
        path: &str,
        query: &str,
        route: Route,
    ) -> Result<()> {
        if !matches!(route, Route::Voices | Route::Realtime)
            && let Some((field, _)) =
                form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k != "key")
        {
            self.bad(
                &mut client,
                &field,
                "This endpoint accepts no options in the URL.",
            )?;
            if self.parsed.method == Some("POST") {
                let _ = finish_refused_upload(self.socket);
            }
            return Ok(());
        }
        match route {
            Route::Capabilities => {
                return self.send(
                    &mut client,
                    "200 OK",
                    discovery::capabilities(self.desk.apis),
                );
            }
            Route::Models => {
                return self.send(&mut client, "200 OK", discovery::models(self.desk));
            }
            Route::Voices => return self.voices(&mut client, query),
            Route::Realtime => return self.realtime(client, query),
            Route::Transcriptions | Route::Detections | Route::Speech => {}
        }
        if let Some(id) = path.strip_prefix("/v1/audio/voices/") {
            let voice_key = self.field("Boubou-Voice-Key").unwrap_or("");
            if self.access != Access::Key || !self.desk.runtime.voices.revoke(id, voice_key) {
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
        let Some(body) = self.upload(path, &mut client)? else {
            return Ok(());
        };
        if path == "/v1/audio/speech" {
            return self.speech(client, kind, &body);
        }
        self.recording(client, path, kind, &body)
    }

    fn upload(&self, path: &str, client: &mut impl Stream) -> Result<Option<Vec<u8>>> {
        let body = match upload::collect(
            path,
            self.parsed,
            client,
            self.socket,
            self.early,
            &self.desk.closing,
        ) {
            Ok(body) => body,
            Err(end) => {
                let refusal = match end {
                    upload::End::BadFraming => Refusal::Framing,
                    upload::End::TooLarge => Refusal::BodyTooLarge,
                    upload::End::UploadTimeout => Refusal::UploadTimeout,
                    upload::End::ShuttingDown => Refusal::ShuttingDown,
                };
                refusal.send(client, self.cors, false)?;
                let _ = finish_refused_upload(self.socket);
                return Ok(None);
            }
        };
        Ok(Some(body))
    }

    fn recording(
        &self,
        mut client: impl Stream,
        path: &str,
        kind: &str,
        body: &[u8],
    ) -> Result<()> {
        let Some(form) = form::parse(kind, body) else {
            return self.bad(
                &mut client,
                "file",
                "Send one multipart file and each option once.",
            );
        };
        let (model, backend) = match choice(&form) {
            Ok(choice) => choice,
            Err(field) => return self.bad(&mut client, field, "Specify a non-empty value."),
        };
        if path == "/v1/audio/detections" {
            if let Some(name) = form
                .fields
                .keys()
                .find(|k| !matches!(k.as_str(), "model" | "backend"))
            {
                return self.bad(&mut client, name, "Unsupported detection option.");
            }
            use boubou_runtime::{vad::Detection, workers::InferenceError};
            let binding = match catalog::detection(model, backend) {
                Ok(binding) => binding,
                Err(error) => return self.unsupported(&mut client, error),
            };
            let Some(_working) = self.begin() else {
                return Refusal::ShuttingDown.send(&mut client, self.cors, false);
            };
            let visitor = RefCell::new(&mut client);
            let result = self.desk.runtime.detect(binding, form.file, &|| {
                self.waiting(&mut *visitor.borrow_mut(), &self.desk.cancelled)
            });
            let body = match result {
                Ok(Detection::Speech(spans)) => json!({"model": model, "segments": spans}),
                Ok(Detection::Turn(probability)) => {
                    json!({"model": model, "probability": probability})
                }
                Err(error)
                    if matches!(error.downcast_ref(), Some(InferenceError::InvalidInput)) =>
                {
                    return self.option_error(
                        &mut client,
                        "file",
                        "invalid_audio",
                        "Send a mono PCM16 WAV at 16000 Hz, up to 600 seconds.",
                    );
                }
                Err(error) => return self.stopped(&mut client, error),
            };
            return self.complete(
                &mut client,
                "application/json",
                binding.backend,
                &body.to_string(),
            );
        }
        if path == "/v1/audio/voices" {
            let binding = match catalog::reference(model, backend) {
                Ok(binding) => binding,
                Err(error) => return self.unsupported(&mut client, error),
            };
            if let Some(name) = form.fields.keys().find(|k| {
                !matches!(
                    k.as_str(),
                    "model" | "backend" | "text" | "language" | "consent"
                )
            }) {
                return self.bad(&mut client, name, "Unsupported registration option.");
            }
            let (Some(text), Some(lang)) = (form.fields.get("text"), form.fields.get("language"))
            else {
                return self.option_error(
                    &mut client,
                    "file",
                    "invalid_voice",
                    "Provide a reference recording, text and language.",
                );
            };
            if form.fields.get("consent") != Some(&"true") {
                return self.option_error(
                    &mut client,
                    "consent",
                    "consent_required",
                    "Confirm permission to use this voice.",
                );
            }
            let Ok(reg) = self
                .desk
                .runtime
                .voices
                .enroll(binding, form.file, text, lang)
            else {
                return self.option_error(
                    &mut client,
                    "file",
                    "invalid_voice",
                    "Check the recording, words and language or revoke unused voices.",
                );
            };
            let reply = json!({"id":reg.id,"model":model,"voice_key":reg.token});
            let result = respond(
                &mut client,
                "201 Created",
                "application/json",
                &format!("{}Boubou-Backend: {}\r\n", self.cors, binding.backend),
                Some(&reply.to_string()),
            );
            if result.is_err() {
                self.desk.runtime.voices.revoke(&reg.id, &reg.token);
            }
            return result;
        }
        let binding = match catalog::recognition(model, backend) {
            Ok(binding) => binding,
            Err(cause) => return self.unsupported(&mut client, cause),
        };
        self.transcription(client, binding, &form)
    }
}

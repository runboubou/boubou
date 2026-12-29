//! Credentials end at the gateway. Only resolved choices and operation inputs reach Runtime.
mod check;
mod discovery;
mod generation;
mod native;
mod prepare;
mod realtime;
mod speech;
use super::*;
use boubou_runtime::parse_json;
use boubou_runtime::{
    Unavailable,
    activity::{self, Operation, Source},
    models::{
        catalog::{self, Model, Unsupported},
        pin,
    },
};
use serde_json::{Value, json};

const MODEL_ERROR: &str = "Choose a model compatible with this operation.";
const BACKEND_ERROR: &str = "Choose a backend offered for this model.";

pub(super) struct Request<'a, 'h> {
    pub desk: &'a Arc<Desk>,
    pub socket: &'a TcpStream,
    pub parsed: &'a httparse::Request<'h, 'h>,
    pub early: &'a [u8],
    pub cors: &'static str,
}

struct Working<'a>(&'a AtomicUsize);

impl Drop for Working<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The caller's public display label. It never groups, authorizes or targets work.
fn app_name(query: &str) -> Option<String> {
    let mut names = form_urlencoded::parse(query.as_bytes())
        .filter(|(key, _)| key == "app_name")
        .map(|(_, value)| value);
    let name = names.next()?;
    // Decoding replaces invalid UTF-8, which leaves the caller anonymous.
    (names.next().is_none() && !name.contains(char::REPLACEMENT_CHARACTER))
        .then(|| name.into_owned())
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

    /// Counts a preparation, or refuses one more than the limit.
    fn reserve(&self) -> Option<Working<'_>> {
        let before = self.desk.preparing.fetch_add(1, Ordering::SeqCst);
        let slot = Working(&self.desk.preparing);
        (before < MAX_PREPARATIONS).then_some(slot)
    }

    fn send(&self, stream: &mut impl Write, status: &str, body: Value) -> Result<()> {
        respond(
            stream,
            self.parsed,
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
        let _delivery = activity::processing();
        let headers = format!("{}Boubou-Backend: {backend}\r\n", self.cors);
        respond(stream, self.parsed, "200 OK", kind, &headers, Some(body))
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
        let discovery = matches!(route, Route::Capabilities | Route::Models);
        if !matches!(route, Route::Voices | Route::Realtime)
            && let Some((field, _)) = form_urlencoded::parse(query.as_bytes())
                .find(|(k, _)| k != "key" && (discovery || k != "app_name"))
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
        let source = match route {
            Route::Capabilities => {
                return self.send(&mut client, "200 OK", discovery::capabilities(self.desk));
            }
            Route::Models => {
                return self.send(&mut client, "200 OK", discovery::models(self.desk));
            }
            Route::Voices => return self.voices(&mut client, query),
            Route::Realtime => Source::Realtime,
            Route::Prepare | Route::Check => Source::Preparation,
            Route::Generate | Route::Transcriptions | Route::Detections | Route::Speech => {
                Source::Http
            }
        };
        let slot = if source == Source::Preparation {
            let Some(slot) = self.reserve() else {
                Refusal::Busy.send(&mut client, self.cors, self.parsed)?;
                let _ = discard_upload(self.socket, LEAVING);
                return Ok(());
            };
            Some(slot)
        } else {
            None
        };
        // Admit work before accepting its body or upgrade, so maintenance cannot begin under it.
        let activity = &self.desk.runtime.activity;
        let Some(operation) = activity.admit(source, app_name(query)) else {
            drop(slot);
            Refusal::ShuttingDown.send(&mut client, self.cors, self.parsed)?;
            if source != Source::Realtime {
                let _ = finish_refused_upload(self.socket);
            }
            return Ok(());
        };
        if source == Source::Realtime {
            return operation.run(|| self.realtime(client, query, &operation));
        }
        let (kind, body) = match upload::collect(
            path,
            self.parsed,
            &mut client,
            self.socket,
            self.early,
            &self.desk.closing,
        ) {
            Ok(body) => body,
            Err(refusal) => {
                refusal.send(&mut client, self.cors, self.parsed)?;
                drop((operation, slot));
                let _ = finish_refused_upload(self.socket);
                return Ok(());
            }
        };
        if source == Source::Preparation {
            return self.setup(client, &body, &operation);
        }
        operation.run(|| self.standalone(client, path, kind, &body))
    }

    /// Answers one uploaded request.
    fn standalone(
        &self,
        mut client: impl Stream,
        path: &str,
        kind: form::Content<'_>,
        body: &[u8],
    ) -> Result<()> {
        let boundary = match kind {
            form::Content::Json => {
                let data = match parse_json(body) {
                    Ok((data, None)) if data.is_object() => data,
                    Ok((_, Some(key))) => {
                        return self.bad(&mut client, &key, "Send each field only once.");
                    }
                    _ => return self.bad(&mut client, "body", "Expected a JSON object."),
                };
                return if path == GENERATE {
                    self.generate(client, data)
                } else {
                    self.speech(client, data)
                };
            }
            form::Content::Multipart(boundary) => boundary,
        };
        let form = match form::parse(boundary, body) {
            Ok(form) => form,
            Err(name) => {
                return self.bad(
                    &mut client,
                    name,
                    "Send one multipart file and each UTF-8 option once.",
                );
            }
        };
        let (model, backend) = match choice(&form) {
            Ok(choice) => choice,
            Err(field) => return self.bad(&mut client, field, "Specify a non-empty value."),
        };
        if path == "/v1/audio/detections" {
            if let Some(name) = form
                .fields
                .keys()
                .find(|&&k| !matches!(k, "model" | "backend"))
            {
                return self.bad(&mut client, name, "Unsupported detection option.");
            }
            use boubou_runtime::{InferenceError, vad::Detection};
            let binding = match self.desk.runtime.resolve_id("detection", model, backend) {
                Ok(Model::Detector(binding)) => binding,
                Ok(_) => return self.unsupported(&mut client, Unsupported::Model),
                Err(error) => return self.unsupported(&mut client, error),
            };
            let Some(_working) = self.begin() else {
                return Refusal::ShuttingDown.send(&mut client, self.cors, self.parsed);
            };
            let visitor = RefCell::new(&mut client);
            let model = binding.id();
            let result = self.desk.runtime.detect(&binding, form.file, &|| {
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
        if form.file.len() > boubou_runtime::audio::MAX_INPUT_BYTES {
            let error = json!({"type": "invalid_request_error", "code": "file_too_large",
                "param": "file", "message": "Send a recording of at most 25 MiB."});
            return self.send(
                &mut client,
                "413 Content Too Large",
                json!({"error": error}),
            );
        }
        if path == "/v1/audio/speech" {
            let binding = match self.desk.runtime.resolve_id("reference", model, backend) {
                Ok(Model::Reference(binding)) => binding,
                Ok(_) => return self.unsupported(&mut client, Unsupported::Model),
                Err(error) => return self.unsupported(&mut client, error),
            };
            return self.reference_speech(client, binding, &form);
        }
        let binding = match self
            .desk
            .runtime
            .resolve_id("transcription", model, backend)
        {
            Ok(Model::Recognition(binding)) => binding,
            Ok(_) => return self.unsupported(&mut client, Unsupported::Model),
            Err(cause) => return self.unsupported(&mut client, cause),
        };
        self.transcription(client, &binding, &form)
    }
}

#[test]
fn only_one_readable_label_names_the_caller() {
    for (query, expected) in [
        ("app_name=My%20App&key=secret", Some("My App")),
        ("key=secret", None),
        ("app_name=One&app_name=One", None),
        ("app_name=%FF", None),
    ] {
        assert_eq!(app_name(query).as_deref(), expected, "{query}");
    }
}

//! Resolve the selection for preparation or a local check.
//! Desktop streams only this request's progress while awaiting approval or preparing files.
use super::{native::chunk, *};
use boubou_runtime::{
    activity::Phase,
    models::cache::{NoSpace, VerificationFailed},
    models::catalog::Selection,
};

/// How often the latest state repeats, so a long wait still finds a lost client.
const REPEAT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

const NDJSON: &str = "application/x-ndjson";
const APPROVAL: &str = "application/x-ndjson;approval=1";

/// Only an explicit range opts into the additional state. A quoted comma stays in its parameter.
fn accepts_approval(header: &str) -> bool {
    let (mut quoted, mut escaped) = (false, false);
    let ranges = header.split(|c| {
        if c == '"' && !escaped {
            quoted = !quoted;
        }
        escaped = quoted && !escaped && c == '\\';
        c == ',' && !quoted
    });
    ranges.filter_map(form::split).any(|(media, params)| {
        media.eq_ignore_ascii_case(NDJSON)
            && params
                .iter()
                .any(|(name, value)| name == "approval" && *value == "1")
            && params.iter().all(|(name, value)| match name.as_str() {
                "approval" => true,
                "q" => positive_quality(value),
                _ => false,
            })
    })
}

fn positive_quality(value: &str) -> bool {
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    fraction.len() <= 3
        && match whole {
            "0" => {
                fraction.bytes().all(|b| b.is_ascii_digit()) && fraction.bytes().any(|b| b != b'0')
            }
            "1" => fraction.bytes().all(|b| b == b'0'),
            _ => false,
        }
}

/// The Realtime field that names this model.
pub(super) fn stage(model: &Model) -> &'static str {
    match model {
        Model::Recognition(_) => "stt",
        Model::Generation(_) => "llm",
        Model::Speech(_) => "tts",
        Model::Detector(binding) if binding.turn_completion => "turn",
        Model::Detector(_) => "vad",
        // Realtime never selects a reference model.
        Model::Reference(_) => "model",
    }
}

fn record(client: &mut impl Write, value: &Value) -> io::Result<()> {
    chunk(client, format!("{value}\n").as_bytes())
}

impl Request<'_, '_> {
    /// Prepare and check share selection rules but accept different identifiers.
    pub(super) fn setup(
        &self,
        mut client: impl Stream,
        body: &[u8],
        operation: &Operation,
    ) -> Result<()> {
        let preparing = self.desk.prepares();
        let fields = match parse_json(body) {
            Ok((Value::Object(fields), None)) => fields,
            Ok((_, Some(key))) => return self.bad(&mut client, &key, "Send each field only once."),
            _ => return self.bad(&mut client, "body", "Expected a JSON object."),
        };
        if let Some((key, _)) = fields
            .iter()
            .find(|(_, value)| value.as_str().is_none_or(|s| s.trim().is_empty()))
        {
            return self.bad(&mut client, key, "Specify a non-empty string.");
        }
        let named = |name: &str| fields.get(name).and_then(Value::as_str);
        let kind = named("operation").unwrap_or_default();
        let apis = self.desk.apis;
        let offered = match kind {
            "generation" => apis.generation,
            "transcription" => apis.transcription,
            "detection" => apis.detection,
            "speech" => apis.speech,
            "realtime" => apis.realtime,
            _ => {
                let reason = "Choose generation, transcription, detection, speech or realtime.";
                return self.bad(&mut client, "operation", reason);
            }
        };
        if !offered {
            return Refusal::NotSelected.send(&mut client, self.cors, self.parsed);
        }
        let realtime = kind == "realtime";
        let models = if realtime {
            let stages = fields
                .iter()
                .filter(|(key, _)| *key != "operation")
                .filter_map(|(key, value)| Some((key.as_str(), value.as_str()?)));
            let selection = if preparing {
                Selection::resolve_pins(stages)
            } else {
                self.desk.runtime.resolve_ids(stages)
            };
            let selection = match selection {
                Ok(selection) => selection,
                Err(error) => return self.unselected(&mut client, error),
            };
            if let Err(reason) = selection.check_capacity() {
                return self.hardware(&mut client, None, &reason.to_string());
            }
            selection.models().collect()
        } else {
            if let Some(name) = fields.keys().find(|key| match key.as_str() {
                "operation" | "model" | "backend" => false,
                "voice" => kind != "speech",
                _ => true,
            }) {
                return self.bad(
                    &mut client,
                    name,
                    "Send only the selection for this operation.",
                );
            }
            let Some(id) = named("model") else {
                return self.bad(&mut client, "model", "Specify a model.");
            };
            let backend = named("backend");
            let selected = if preparing {
                Model::resolve_pin(kind, id, backend)
            } else {
                self.desk.runtime.resolve_id(kind, id, backend)
            };
            // Setup covers both JSON speech and multipart reference speech.
            let selected = match selected {
                Err(Unsupported::Model) if kind == "speech" => {
                    catalog::reference(pin::alias(id), backend).map(Model::Reference)
                }
                other => other,
            };
            let model = match selected.and_then(|model| match (model, named("voice")) {
                (model, None) => Ok(model),
                (Model::Speech(binding), voice) => binding.with_voice(voice).map(Model::Speech),
                _ => Err(Unsupported::Voice),
            }) {
                Ok(model) => model,
                Err(error) => return self.unsupported(&mut client, error),
            };
            if let Err(reason) = model.check_capacity() {
                return self.hardware(&mut client, Some("model"), &reason.to_string());
            }
            vec![model]
        };
        if preparing {
            self.follow(&mut client, &models, operation)
        } else {
            operation.run(|| self.check(&mut client, &models, realtime))
        }
    }

    /// Another thread prepares, so a slow client never delays a holder of file locks.
    fn follow(
        &self,
        client: &mut impl Stream,
        models: &[Model],
        operation: &Operation,
    ) -> Result<()> {
        let approval = self.parsed.headers.iter().any(|field| {
            field.name.eq_ignore_ascii_case("Accept")
                && str::from_utf8(field.value).is_ok_and(accepts_approval)
        });
        let media = if approval { APPROVAL } else { NDJSON };
        let runtime = &self.desk.runtime;
        let closing = &self.desk.closing;
        let lost = AtomicBool::new(false);
        let result = thread::scope(|scope| -> Result<_> {
            let work = thread::Builder::new().spawn_scoped(scope, || {
                runtime.prepare_for(models, operation, &|| {
                    boubou_runtime::check_cancel(closing)?;
                    boubou_runtime::check_cancel(&lost)
                })
            })?;
            let mut report = || -> Result<()> {
                write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Type: {media}\r\n\
                     Cache-Control: no-store\r\n{}Transfer-Encoding: chunked\r\n\
                     Connection: close\r\n\r\n",
                    self.cors
                )?;
                let mut state = "waiting";
                let mut due = Instant::now();
                while !work.is_finished() {
                    self.waiting(client, &lost)?;
                    let latest = match operation.phase() {
                        Phase::Consent(_) if approval => "awaiting_approval",
                        Phase::Waiting | Phase::Consent(_) => "waiting",
                        Phase::Downloading(..) => "downloading",
                        Phase::Paused => "paused",
                        Phase::Verifying => "verifying",
                        // Keep the last state until the result.
                        Phase::Loading | Phase::Idle => state,
                    };
                    if latest != state || Instant::now() >= due {
                        state = latest;
                        record(client, &json!({"state": state}))?;
                        due = Instant::now() + REPEAT;
                    }
                    thread::sleep(WAITING);
                }
                Ok(())
            };
            let reported = report();
            if reported.is_err() {
                // Withdraw the caller's row and controls before its work has stopped.
                lost.store(true, Ordering::SeqCst);
                operation.retire();
            }
            let result = work.join().ok().context("Preparation stopped")?;
            reported.map(|()| result)
        })?;
        let last = match result {
            Ok(()) => json!({"state": "prepared"}),
            Err(error) if error.is::<boubou_runtime::Cancelled>() && !self.desk.closing() => {
                json!({"state": "cancelled", "code": "cancelled"})
            }
            Err(error) if error.is::<Unavailable>() => {
                let (_, cause) = self.problem(&error);
                json!({"state": "failed", "code": cause["code"]})
            }
            Err(error) => {
                let code = if error.is::<boubou_runtime::Cancelled>() {
                    "shutting_down"
                } else if error.is::<pin::Incompatible>() {
                    "unsupported_model"
                } else if error.is::<NoSpace>()
                    || error.chain().any(|cause| {
                        cause
                            .downcast_ref::<io::Error>()
                            .is_some_and(|e| e.kind() == ErrorKind::StorageFull)
                    })
                {
                    "insufficient_space"
                } else if error.is::<VerificationFailed>() {
                    "verification_failed"
                } else if error.is::<Model>() {
                    "runner_unavailable"
                } else {
                    "download_failed"
                };
                json!({"state": "failed", "code": code})
            }
        };
        record(client, &last)?;
        chunk(client, &[])?;
        Ok(())
    }
}

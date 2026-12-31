//! Resolve the selection for preparation or a local check.
//! With local controls, Desktop streams only this request's progress while awaiting approval
//! or preparing files. Otherwise the client can only check.
//! A check verifies the operator's staged models without writing files or acquiring workers.
use crate::http::{Refusal, Request, Stream, WAITING, finish, record};
use anyhow::{Context, Result};
use boubou_runtime::{
    InferenceError, Unavailable,
    activity::{Operation, Phase},
    models::{
        cache::{NoSpace, VerificationFailed},
        catalog::{self, Model, Selection, Unsupported},
        pin,
    },
};
use serde_json::{Map, Value, json};
use std::{
    cell::RefCell,
    io::{self, ErrorKind},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

/// How often the latest state repeats, so a long wait still finds a lost client.
const REPEAT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });

/// The Realtime field that names this model.
pub(crate) fn stage(model: &Model) -> &'static str {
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

impl Request<'_, '_> {
    /// Prepare and check share selection rules but accept different identifiers.
    pub(crate) fn setup(
        &self,
        mut client: impl Stream,
        fields: &Map<String, Value>,
        operation: &Operation,
        preparing: bool,
    ) -> Result<()> {
        if let Some((key, _)) = fields
            .iter()
            .find(|(_, value)| value.as_str().is_none_or(|s| s.trim().is_empty()))
        {
            return self.bad(&mut client, key, "Specify a non-empty string.");
        }
        let named = |name: &str| fields.get(name).and_then(Value::as_str);
        let kind = named("operation").unwrap_or_default();
        let Some(offered) = self.apis().named(kind).copied() else {
            let reason = "Choose generation, transcription, detection, speech or realtime.";
            return self.bad(&mut client, "operation", reason);
        };
        if !offered {
            return self.refuse(&mut client, Refusal::NotSelected);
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
                self.runtime().resolve_ids(stages)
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
                self.runtime().resolve_id(kind, id, backend)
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

    fn check(&self, client: &mut impl Stream, models: &[Model], realtime: bool) -> Result<()> {
        for model in models {
            let visitor = RefCell::new(&mut *client);
            let verified = self.runtime().verify(model, &|| {
                self.waiting(&mut *visitor.borrow_mut(), self.closing())
            });
            let Err(error) = verified else { continue };
            if error.is::<boubou_runtime::Cancelled>() {
                return self.stopped(client, error);
            }
            let field = if realtime { stage(model) } else { "model" };
            let missing = matches!(error.downcast_ref(), Some(InferenceError::MissingFiles));
            let (status, mut cause) = crate::error::problem(&error, Some(field));
            cause["param"] = field.into();
            if missing {
                // IDs here are catalog names or verified digests. Never echo arbitrary pin labels.
                let mut command =
                    format!("boubou pull {} --backend {}", model.id(), model.backend());
                let mut voice = "";
                if let Model::Speech(binding) = model {
                    if pin::valid_id(model.id()) {
                        voice =
                            ". If you selected a voice, add --voice=\"LABEL\" with its exact label";
                    } else {
                        command += &format!(" --voice \"{}\"", binding.voice());
                    }
                }
                // The panel can connect during this check and replace the check route.
                let message = if self.runtime().is_desktop() {
                    format!(
                        "Open BouBou in Applications. Read /v1/capabilities again and send the model name or original pin to the advertised prepare route. Or run `{command}`{voice}."
                    )
                } else {
                    format!(
                        "Use the service account and its BOUBOU_HOME or --cache-dir. Run `{command}`{voice}. Check again."
                    )
                };
                cause["message"] = message.into();
            }
            return self.send(client, status, json!({"error": cause}));
        }
        self.send(client, "200 OK", json!({"status": "ready"}))
    }

    /// Another thread prepares, so a slow client never delays a holder of file locks.
    fn follow(
        &self,
        client: &mut impl Stream,
        models: &[Model],
        operation: &Operation,
    ) -> Result<()> {
        let runtime = self.runtime();
        let closing = self.closing();
        let lost = AtomicBool::new(false);
        let result = thread::scope(|scope| -> Result<_> {
            let work = thread::Builder::new().spawn_scoped(scope, || {
                runtime.prepare_for(models, operation, &|| {
                    boubou_runtime::check_cancel(closing)?;
                    boubou_runtime::check_cancel(&lost)
                })
            })?;
            let mut report = || -> Result<()> {
                let approval = self.start_preparation(client)?;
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
        let last = terminal(result, self.closing().load(Ordering::SeqCst));
        record(client, &last)?;
        finish(client)?;
        Ok(())
    }
}

// Headers are already committed. The final record must distinguish reader
// admission from file failures, including errors annotated with a model.
fn terminal(result: Result<()>, closing: bool) -> Value {
    match result {
        Ok(()) => json!({"state": "prepared"}),
        Err(error) if error.is::<boubou_runtime::Cancelled>() && !closing => {
            json!({"state": "cancelled", "code": "cancelled"})
        }
        Err(error) if error.is::<Unavailable>() => {
            let (_, cause) = crate::error::problem(&error, None);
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_stream_preserves_reader_refusals() {
        let model = Model::Recognition(catalog::recognition("whisper-tiny", None).unwrap());
        for (cause, code) in [
            (Unavailable::Busy, "busy"),
            (Unavailable::Capacity, "insufficient_capacity"),
            (Unavailable::Limit("limit".into()), "insufficient_capacity"),
            (Unavailable::Measurement("unknown"), "runner_unavailable"),
        ] {
            let result = Err(anyhow::Error::new(cause).context(model.clone()));
            assert_eq!(
                terminal(result, false),
                json!({"state":"failed","code":code})
            );
        }
    }
}

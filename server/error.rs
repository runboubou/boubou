//! Map selection and execution failures to the fields the caller can correct.
use crate::http::{Refusal, Request};
use anyhow::Result;
use boubou_runtime::{
    InferenceError, Unavailable,
    models::{
        catalog::{Model, SelectionError, Unsupported},
        pin,
    },
};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    sync::atomic::Ordering,
};

const MODEL_ERROR: &str = "Choose a model compatible with this operation.";
const BACKEND_ERROR: &str = "Choose a backend offered for this model.";

fn unavailable(cause: &Unavailable) -> (&'static str, Value) {
    let (code, message) = match cause {
        Unavailable::Busy => return Refusal::Busy.details(),
        Unavailable::Capacity => (
            "insufficient_capacity",
            "The model set exceeds local capacity.",
        ),
        Unavailable::Limit(reason) => ("insufficient_capacity", reason.as_str()),
        Unavailable::Measurement(reason) => ("runner_unavailable", *reason),
    };
    (
        "503 Service Unavailable",
        json!({"code":code, "type":"server_error", "message":message, "param":null}),
    )
}

impl Request<'_, '_> {
    pub(crate) fn bad(&self, client: &mut impl Write, field: &str, reason: &str) -> Result<()> {
        self.option_error(client, field, "invalid_request", reason)
    }

    pub(crate) fn option_error(
        &self,
        client: &mut impl Write,
        field: &str,
        code: &str,
        reason: &str,
    ) -> Result<()> {
        self.send(
            client,
            "400 Bad Request",
            json!({"error": {
                "type": "invalid_request_error", "code": code, "param": field, "message": reason
            }}),
        )
    }

    pub(crate) fn hardware(
        &self,
        client: &mut impl Write,
        field: Option<&str>,
        reason: &str,
    ) -> Result<()> {
        let (status, mut error) = Refusal::RunnerUnavailable.details();
        error["message"] = reason.into();
        error["param"] = field.into();
        self.send(client, status, json!({"error": error}))
    }

    pub(crate) fn unsupported(&self, client: &mut impl Write, cause: Unsupported) -> Result<()> {
        match cause {
            Unsupported::Invalid => self.bad(
                client,
                "model",
                "Use a built-in name, a full pin for preparation or a prepared ID for other requests.",
            ),
            Unsupported::Missing => self.missing_record(client, "model"),
            Unsupported::Hardware(reason) => self.hardware(client, Some("model"), reason),
            Unsupported::Model => {
                self.option_error(client, "model", "unsupported_model", MODEL_ERROR)
            }
            Unsupported::Backend => {
                self.option_error(client, "backend", "unsupported_backend", BACKEND_ERROR)
            }
            Unsupported::Voice => {
                self.bad(client, "voice", "Choose a voice offered by this backend.")
            }
        }
    }

    fn missing_record(&self, client: &mut impl Write, field: &str) -> Result<()> {
        let message = if self.prepares() {
            "The model record is missing or corrupt. Prepare the original pin again."
        } else if self.runtime().is_desktop() {
            "The model record is missing or corrupt. Open BouBou in Applications. Read /v1/capabilities again and send the original pin to the advertised prepare route. Or run `boubou pull \"@file\"` with the original record."
        } else {
            "The model record is missing or corrupt. Use the service account and its BOUBOU_HOME or --cache-dir. Run `boubou pull \"@file\"` with the original record and any requested --backend and --voice."
        };
        self.send(
            client,
            "503 Service Unavailable",
            json!({"error":{
                "type":"server_error","code":"missing_files","param":field,"message":message
            }}),
        )
    }

    /// Names the stage field to correct.
    pub(crate) fn unselected(&self, client: &mut impl Write, error: SelectionError) -> Result<()> {
        if let Some(reason) = error.hardware {
            return self.hardware(client, Some(error.field), reason);
        }
        let reason = match error.code {
            "missing_files" => return self.missing_record(client, error.field),
            "unsupported_model" => MODEL_ERROR,
            "unsupported_backend" => BACKEND_ERROR,
            _ if error.field == "voice" => "Specify one voice offered by the selected tts backend.",
            _ if matches!(error.field, "vad" | "turn") => {
                "Name one detector per stage with a transcription model (stt)."
            }
            _ if matches!(error.field, "llm" | "tts" | "stt") => {
                "Name each stage once. Use a built-in name, a pin for Desktop preparation or its ID for a check or upgrade."
            }
            _ => "Name each stage once and specify a backend only with its model.",
        };
        self.option_error(client, error.field, error.code, reason)
    }

    /// Says why Runtime did not finish, while no part of an answer has been sent.
    pub(crate) fn stopped(&self, client: &mut impl Write, error: anyhow::Error) -> Result<()> {
        if error.is::<boubou_runtime::Cancelled>() && !self.closing().load(Ordering::SeqCst) {
            return Ok(());
        }
        // Shutdown can interrupt the first nonblocking write before it commits any headers.
        if self.cancelled().load(Ordering::SeqCst) && error.is::<io::Error>() {
            return self.refuse(client, Refusal::ShuttingDown);
        }
        let (status, cause) = problem(&error, error.is::<Model>().then_some("model"));
        self.send(client, status, json!({"error":cause}))
    }
}

/// The caller knows whether the model came from a single field or a Realtime stage.
pub(crate) fn problem(error: &anyhow::Error, stage: Option<&str>) -> (&'static str, Value) {
    if error.is::<pin::Incompatible>() {
        return (
            "400 Bad Request",
            json!({
                "type":"invalid_request_error","code":"unsupported_model",
                "message":pin::Incompatible.to_string(), "param":stage.unwrap_or("model")
            }),
        );
    }
    if let Some(space) = error.downcast_ref::<boubou_runtime::models::cache::NoSpace>() {
        return (
            "503 Service Unavailable",
            json!({
                "type":"server_error","code":"insufficient_capacity","param":stage,"message":space.to_string()
            }),
        );
    }
    let failure = error.downcast_ref::<InferenceError>();
    let (status, code) = match failure {
        Some(cause @ InferenceError::InvalidInput) => {
            return (
                "400 Bad Request",
                json!({
                    "code":"invalid_request", "type":"invalid_request_error",
                    "message":cause.to_string(), "param":"input"
                }),
            );
        }
        Some(InferenceError::MissingFiles) => ("503 Service Unavailable", "missing_files"),
        Some(InferenceError::Timeout) => ("504 Gateway Timeout", "runner_timeout"),
        Some(InferenceError::Failed) => ("500 Internal Server Error", "inference_failed"),
        None if stage.is_some()
            && !error.is::<Unavailable>()
            && !error.is::<boubou_runtime::Cancelled>() =>
        {
            ("503 Service Unavailable", "runner_unavailable")
        }
        None => {
            return match error.downcast_ref::<Unavailable>() {
                Some(cause) => unavailable(cause),
                None if error.is::<boubou_runtime::Cancelled>() => Refusal::ShuttingDown.details(),
                None => Refusal::RunnerUnavailable.details(),
            };
        }
    };
    let message = failure.map_or_else(
        || "Could not load the selected model.".to_string(),
        ToString::to_string,
    );
    (
        status,
        json!({"message":message,"type":"server_error","code":code,"param":stage}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_distinguish_a_limit_from_a_failed_reading() {
        for (cause, code) in [
            (Unavailable::Limit("detail".into()), "insufficient_capacity"),
            (Unavailable::Measurement("detail"), "runner_unavailable"),
        ] {
            let (status, error) = unavailable(&cause);
            assert_eq!(status, "503 Service Unavailable");
            assert_eq!(error["code"], code);
            assert_eq!(error["message"], "detail");
        }
    }
}

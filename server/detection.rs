//! Speech spans or turn completion in one recording.
use crate::http::{Refusal, Request, Stream, form};
use anyhow::Result;
use boubou_runtime::{
    InferenceError,
    models::catalog::{Model, Unsupported},
    vad::Detection,
};
use serde_json::json;
use std::cell::RefCell;

impl Request<'_, '_> {
    pub(crate) fn detection(
        &self,
        mut client: impl Stream,
        model: &str,
        backend: Option<&str>,
        form: &form::Form<'_>,
    ) -> Result<()> {
        if let Some(name) = form
            .fields
            .keys()
            .find(|&&k| !matches!(k, "model" | "backend"))
        {
            return self.bad(&mut client, name, "Unsupported detection option.");
        }
        let binding = match self.runtime().resolve_id("detection", model, backend) {
            Ok(Model::Detector(binding)) => binding,
            Ok(_) => return self.unsupported(&mut client, Unsupported::Model),
            Err(error) => return self.unsupported(&mut client, error),
        };
        let Some(_working) = self.begin() else {
            return self.refuse(&mut client, Refusal::ShuttingDown);
        };
        let visitor = RefCell::new(&mut client);
        let model = binding.id();
        let result = self.runtime().detect(&binding, form.file, &|| {
            self.waiting(&mut *visitor.borrow_mut(), self.cancelled())
        });
        let body = match result {
            Ok(Detection::Speech(spans)) => json!({"model": model, "segments": spans}),
            Ok(Detection::Turn(probability)) => {
                json!({"model": model, "probability": probability})
            }
            Err(error) if matches!(error.downcast_ref(), Some(InferenceError::InvalidInput)) => {
                return self.option_error(
                    &mut client,
                    "file",
                    "invalid_audio",
                    "Send a mono PCM16 WAV at 16000 Hz, up to 600 seconds.",
                );
            }
            Err(error) => return self.stopped(&mut client, error),
        };
        self.complete(
            &mut client,
            "application/json",
            binding.backend,
            &body.to_string(),
        )
    }
}

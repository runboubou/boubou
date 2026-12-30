//! One prompt per request. A complete stream ends with a terminal record.
use crate::http::{NDJSON, Refusal, Request, Stream, finish, record};
use anyhow::Result;
use boubou_runtime::{
    InferenceError, activity,
    generation::Finish,
    models::catalog::{Model, Unsupported},
};
use serde_json::{Map, Value, json};

impl Request<'_, '_> {
    pub(crate) fn generate(
        &self,
        mut client: impl Stream,
        fields: &Map<String, Value>,
    ) -> Result<()> {
        let text_field = |name: &str| fields.get(name).and_then(Value::as_str);
        let Some(model) = text_field("model").filter(|s| !s.trim().is_empty()) else {
            return self.bad(&mut client, "model", "Specify a generation model.");
        };
        let Some(prompt) = text_field("prompt") else {
            return self.bad(&mut client, "prompt", "Send one nonblank prompt.");
        };
        for (name, value) in fields {
            let valid = match name.as_str() {
                "model" | "prompt" => true,
                "backend" => value.as_str().is_some_and(|s| !s.trim().is_empty()),
                "stream" => value.is_boolean(),
                _ => false,
            };
            if !valid {
                return self.bad(&mut client, name, "Unsupported generation option or value.");
            }
        }
        let backend = text_field("backend");
        let binding = match self.runtime().resolve_id("generation", model, backend) {
            Ok(Model::Generation(binding)) => binding,
            Ok(_) => return self.unsupported(&mut client, Unsupported::Model),
            Err(error) => return self.unsupported(&mut client, error),
        };
        let Some(_working) = self.begin() else {
            return self.refuse(&mut client, Refusal::ShuttingDown);
        };
        let streaming = fields
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        self.transfer(client, |output, check| {
            let mut response = String::new();
            let result = self.runtime().generate_text(
                &binding,
                prompt,
                |part| {
                    if !streaming {
                        response.push_str(part);
                        return Ok(());
                    }
                    let _delivery = activity::processing();
                    if !output.started {
                        self.start(output, NDJSON, Some(binding.backend), None, None)?;
                    }
                    let delta = json!({"model":model, "response":part, "done":false});
                    record(output, &delta)?;
                    Ok(())
                },
                &|| check(self.cancelled()),
            );
            let reason = match result {
                Ok(Finish::Stop) => "stop",
                Ok(Finish::Length) => "length",
                Ok(_) => return Err(InferenceError::Failed.into()),
                Err(error)
                    if !output.started
                        && matches!(error.downcast_ref(), Some(InferenceError::InvalidInput)) =>
                {
                    return self.bad(
                        output,
                        "prompt",
                        "Send a nonblank prompt that fits the model's context.",
                    );
                }
                Err(error) => return Err(error),
            };
            let done =
                json!({"model":model, "response":response, "done":true, "done_reason":reason});
            if streaming {
                let _delivery = activity::processing();
                record(output, &done)?;
                finish(output)?;
                Ok(())
            } else {
                self.complete(
                    output,
                    "application/json",
                    binding.backend,
                    &done.to_string(),
                )
            }
        })
    }
}

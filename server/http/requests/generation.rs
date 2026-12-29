//! One prompt per request. A complete stream ends with a terminal record.
use super::{native::chunk, *};
use boubou_runtime::{InferenceError, generation::Finish};

impl Request<'_, '_> {
    pub(super) fn generate(&self, mut client: impl Stream, data: Value) -> Result<()> {
        let Some(model) = data["model"].as_str().filter(|s| !s.trim().is_empty()) else {
            return self.bad(&mut client, "model", "Specify a generation model.");
        };
        let Some(prompt) = data["prompt"].as_str() else {
            return self.bad(&mut client, "prompt", "Send one nonblank prompt.");
        };
        for (name, value) in data.as_object().unwrap() {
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
        let backend = data["backend"].as_str();
        let binding = match self.desk.runtime.resolve_id("generation", model, backend) {
            Ok(Model::Generation(binding)) => binding,
            Ok(_) => return self.unsupported(&mut client, Unsupported::Model),
            Err(error) => return self.unsupported(&mut client, error),
        };
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(&mut client, self.cors, self.parsed);
        };
        let streaming = data["stream"] != false;
        self.transfer(client, |output, check| {
            let mut response = String::new();
            let finish = self.desk.runtime.generate_text(
                &binding,
                prompt,
                |part| {
                    if !streaming {
                        response.push_str(part);
                        return Ok(());
                    }
                    let _delivery = activity::processing();
                    if !output.started {
                        write!(
                            output,
                            "HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\n\
                             Cache-Control: no-store\r\n{}Boubou-Backend: {}\r\n\
                             Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                            self.cors, binding.backend
                        )?;
                    }
                    let record = json!({"model":model, "response":part, "done":false});
                    chunk(output, format!("{record}\n").as_bytes())?;
                    Ok(())
                },
                &|| check(&self.desk.cancelled),
            );
            let reason = match finish {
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
                chunk(output, format!("{done}\n").as_bytes())?;
                chunk(output, &[])?;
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

//! Recognition and Realtime on hosts where a separate worker still serves them.
use super::*;
use boubou_runtime::models::catalog::{RECOGNIZER, components};

/// Adds what a conversation preset offers. These hosts list no other bindings.
pub(super) fn describe(model: Model, item: &mut Value) -> Value {
    if let Model::Realtime(id) = model {
        let (stt, llm, tts) = components(id);
        item["components"] = json!({"tts": tts, "stt": stt, "llm": llm});
        let offered = boubou_runtime::offered::Conversation::app(id).voices;
        item["realtime_voices"] = json!(offered.choices().map(|(id, _)| id).collect::<Vec<_>>());
    }
    Value::Null
}

impl Request<'_, '_> {
    pub(super) fn transcription(
        &self,
        mut client: impl Stream,
        kind: &str,
        form: &form::Form<'_>,
    ) -> Result<()> {
        if form.fields.get("model") != Some(&RECOGNIZER) {
            return self.invalid(&mut client, MODEL_ERROR);
        }
        let body = form.replace_model(MODEL);
        self.post(client, Model::Transcription, &body, kind, None)
    }

    pub(super) fn realtime(&self, mut client: impl Stream, query: &str) -> Result<()> {
        let fields = form_urlencoded::parse(query.as_bytes()).filter(|(key, _)| key != "key");
        let Some(model) = Model::realtime(fields) else {
            return self.invalid(&mut client, MODEL_ERROR);
        };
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
        let api = Api::new(lease.worker())?;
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

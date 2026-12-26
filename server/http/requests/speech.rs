use super::*;
use boubou_runtime::models::catalog::{self, Unsupported};
use serde::de::{Deserializer, MapAccess, Visitor};

// A map built by serde_json alone silently keeps the last occurrence. Dispatch
// must see duplicate controls before an untrusted field can select a worker.
struct Fields;
impl<'de> Visitor<'de> for Fields {
    type Value = Result<Value, String>;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a speech request")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut object = serde_json::Map::new();
        let mut duplicate = None;
        while let Some((key, value)) = map.next_entry::<String, Value>()? {
            if object.contains_key(&key) {
                duplicate.get_or_insert(key);
            } else {
                object.insert(key, value);
            }
        }
        Ok(duplicate.map_or_else(|| Ok(Value::Object(object)), Err))
    }
}

impl Request<'_, '_> {
    pub(super) fn bad(&self, client: &mut impl Write, field: &str, reason: &str) -> Result<()> {
        self.speech_error(client, field, "invalid_request", reason)
    }

    fn speech_error(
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

    fn unsupported(&self, client: &mut impl Write, cause: Unsupported) -> Result<()> {
        match cause {
            Unsupported::Model => self.speech_error(client, "model", MODEL_ERROR.0, MODEL_ERROR.1),
            Unsupported::Backend => self.speech_error(
                client,
                "backend",
                "unsupported_backend",
                "Choose a backend offered for this model.",
            ),
            Unsupported::Voice => {
                self.bad(client, "voice", "Choose a voice offered by this backend.")
            }
        }
    }

    pub(super) fn voices(&self, client: &mut impl Write, query: &str) -> Result<()> {
        let mut model = None;
        let mut backend = None;
        for (key, value) in form_urlencoded::parse(query.as_bytes()) {
            let slot = match key.as_ref() {
                "key" => continue,
                "model" => &mut model,
                "backend" => &mut backend,
                _ => return self.bad(client, "query", "Use model and optional backend."),
            };
            if value.trim().is_empty() || slot.replace(value).is_some() {
                return self.bad(client, &key, "Specify a non-empty value once.");
            }
        }
        if backend.is_some() && model.is_none() {
            return self.bad(client, "model", "A backend requires a model.");
        }
        let id = model
            .as_deref()
            .unwrap_or(boubou_runtime::models::POCKET_SPEECH_PROFILE);
        let list = match catalog::speech(id, backend.as_deref()) {
            Ok(binding) => input::voices(binding.voice),
            Err(Unsupported::Model)
                if self.files.is_none()
                    && backend.is_none()
                    && Model::select("realtime", id).is_some() =>
            {
                serde_json::from_str(&crate::host::voices(id, None))?
            }
            Err(cause) => return self.unsupported(client, cause),
        };
        self.send(client, "200 OK", list)
    }

    pub(super) fn speech(
        &self,
        mut client: impl Stream,
        kind: &str,
        query: &str,
        body: &[u8],
    ) -> Result<()> {
        if !input::json_content(kind) {
            return self.bad(
                &mut client,
                "Content-Type",
                "Use application/json for speech.",
            );
        }
        if let Some((key, _)) = form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k != "key") {
            return self.bad(&mut client, &key, "Send speech options in the JSON body.");
        }
        let mut decoder = serde_json::Deserializer::from_slice(body);
        let mut data = match decoder.deserialize_map(Fields) {
            Ok(Ok(data)) if decoder.end().is_ok() => data,
            Ok(Err(key)) => return self.bad(&mut client, &key, "Send each field only once."),
            _ => return self.bad(&mut client, "body", "Expected a JSON object."),
        };
        let Some(model) = data["model"].as_str().filter(|s| !s.trim().is_empty()) else {
            return self.bad(&mut client, "model", "Specify a speech model.");
        };
        let Some(text) = data["input"].as_str() else {
            return self.bad(
                &mut client,
                "input",
                "Provide the text to read as a string.",
            );
        };
        if (model == CLONER || !cfg!(all(target_os = "macos", target_arch = "aarch64")))
            && !input::valid_text(text)
        {
            return self.bad(
                &mut client,
                "input",
                "Provide between 1 and 4096 characters.",
            );
        };
        for name in ["backend", "voice"] {
            if data
                .get(name)
                .is_some_and(|value| value.as_str().is_none_or(|s| s.trim().is_empty()))
            {
                return self.bad(&mut client, name, "Specify a non-empty string.");
            }
        }
        if self.files.is_none() && model == CLONER && Model::select("speech", CLONER).is_some() {
            if data.get("backend").is_some() {
                return self.unsupported(&mut client, Unsupported::Backend);
            }
            let voice = data["voice"]
                .as_str()
                .and_then(|id| self.runtime.voices.get(id, self.field("Boubou-Voice-Key")?));
            let Some(grant) = voice.filter(|_| self.access == Access::Key) else {
                return Refusal::VoiceAccessDenied.send(&mut client, self.cors, false);
            };
            data["model"] = MODEL.into();
            return self.post(
                client,
                Model::PrivateVoice,
                &serde_json::to_vec(&data)?,
                kind,
                Some(grant),
            );
        }
        let binding = match catalog::speech(model, data["backend"].as_str())
            .and_then(|binding| binding.with_voice(data["voice"].as_str()))
        {
            Ok(binding) => binding,
            Err(error) => return self.unsupported(&mut client, error),
        };
        for (key, value) in data.as_object().unwrap() {
            let valid = match key.as_str() {
                "model" | "backend" | "input" | "voice" => true,
                "stream" => value.is_boolean(),
                "response_format" => matches!(value.as_str(), Some("wav" | "pcm")),
                "stream_format" => value == "audio",
                "speed" => value.as_f64() == Some(1.),
                "instructions" => value.as_str().is_some_and(|s| s.trim().is_empty()),
                _ => false,
            };
            if !valid {
                return self.bad(&mut client, key, "Unsupported speech option or value.");
            }
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            self.native_speech(
                &mut client,
                binding,
                text,
                data["response_format"] != "pcm",
                data["stream"] == true,
            )
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            data["model"] = MODEL.into();
            data["voice"] = binding.voice.into();
            data.as_object_mut().unwrap().remove("backend");
            self.post(
                client,
                Model::Speech(binding),
                &serde_json::to_vec(&data)?,
                kind,
                None,
            )
        }
    }
}

use super::*;
pub(super) enum Voice {
    BuiltIn(&'static catalog::Speech),
    Private(Arc<boubou_runtime::voices::registry::Registered>),
}

impl Voice {
    pub(super) fn active(&self) -> bool {
        match self {
            Self::BuiltIn(_) => true,
            Self::Private(grant) => grant.on(),
        }
    }
}

impl Request<'_, '_> {
    pub(super) fn bad(&self, client: &mut impl Write, field: &str, reason: &str) -> Result<()> {
        self.option_error(client, field, "invalid_request", reason)
    }

    pub(super) fn option_error(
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

    pub(super) fn unsupported(&self, client: &mut impl Write, cause: Unsupported) -> Result<()> {
        match cause {
            Unsupported::Hardware(reason) => self.send(
                client,
                "503 Service Unavailable",
                json!({"error":{
                    "type":"server_error","code":"runner_unavailable","param":"llm","message":reason
                }}),
            ),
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
        let Some(id) = model else {
            return self.bad(client, "model", "Specify a speech model.");
        };
        let binding = match catalog::speech(&id, backend.as_deref()) {
            Ok(binding) => binding,
            Err(cause) => return self.unsupported(client, cause),
        };
        let voices = discovery::voices(&self.desk.runtime, binding);
        self.complete(
            client,
            "application/json",
            binding.backend,
            &voices.to_string(),
        )
    }

    pub(super) fn speech(&self, mut client: impl Stream, kind: &str, body: &[u8]) -> Result<()> {
        if !kind
            .split(';')
            .next()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
        {
            return self.bad(
                &mut client,
                "Content-Type",
                "Use application/json for speech.",
            );
        }
        let data = match parse_json(body) {
            Ok((data, None)) if data.is_object() => data,
            Ok((_, Some(key))) => return self.bad(&mut client, &key, "Send each field only once."),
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
        for name in ["backend", "voice", "language"] {
            if data
                .get(name)
                .is_some_and(|value| value.as_str().is_none_or(|s| s.trim().is_empty()))
            {
                return self.bad(&mut client, name, "Specify a non-empty string.");
            }
        }
        let backend = data["backend"].as_str();
        let named = data["voice"].as_str();
        let voice =
            match catalog::speech(model, backend).and_then(|binding| binding.with_voice(named)) {
                Ok(binding) => Voice::BuiltIn(binding),
                Err(Unsupported::Model) if self.desk.files.is_none() => {
                    let binding = match catalog::reference(model, backend) {
                        Ok(binding) => binding,
                        Err(error) => return self.unsupported(&mut client, error),
                    };
                    let grant = named.filter(|_| self.access == Access::Key).and_then(|id| {
                        self.desk
                            .runtime
                            .voices
                            .get(id, self.field("Boubou-Voice-Key")?)
                    });
                    let Some(grant) = grant.filter(|voice| voice.binding == binding) else {
                        return Refusal::VoiceAccessDenied.send(&mut client, self.cors, false);
                    };
                    Voice::Private(grant)
                }
                Err(error) => return self.unsupported(&mut client, error),
            };
        for (key, value) in data.as_object().unwrap() {
            let valid = match key.as_str() {
                "model" | "backend" | "input" | "voice" => true,
                "language" => {
                    matches!(&voice, Voice::BuiltIn(b) if b.languages().any(|code| code == value))
                }
                "stream" => value.is_boolean(),
                "response_format" => matches!(value.as_str(), Some("wav" | "pcm")),
                "stream_format" => value == "audio",
                "speed" => value.as_f64() == Some(catalog::Speech::SPEED.into()),
                "instructions" => value.as_str().is_some_and(|s| s.trim().is_empty()),
                _ => false,
            };
            if !valid {
                return self.bad(&mut client, key, "Unsupported speech option or value.");
            }
        }
        self.native_speech(
            &mut client,
            voice,
            text,
            data["language"].as_str(),
            data["response_format"] != "pcm",
            data["stream"] == true,
        )
    }
}

use super::{
    LanguageModel, Model, Recognizer, Speech, TokenBudget, Unsupported, generation, recognition,
    speech,
};
use serde_json::{Value, json};

#[derive(Debug, PartialEq, Eq)]
pub struct SelectionError {
    pub code: &'static str,
    pub field: &'static str,
    pub hardware: Option<&'static str>,
}

impl std::fmt::Display for SelectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.code, self.field)
    }
}

impl std::error::Error for SelectionError {}

/// Only resolved stages cross into operations. Omitted stages stay off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub stt: Option<&'static Recognizer>,
    pub llm: Option<&'static LanguageModel>,
    pub tts: Option<&'static Speech>,
    pub vad: Option<&'static super::Detector>,
    pub turn: Option<&'static super::Detector>,
    // Only the opening request. Later edits belong to the session.
    pub(crate) budget: TokenBudget,
}

impl Selection {
    pub fn resolve<S: AsRef<str>>(
        fields: impl IntoIterator<Item = (S, S)>,
    ) -> Result<Self, SelectionError> {
        const STAGES: usize = 5;
        const VOICE: usize = 2 * STAGES;
        const NAMES: [&str; VOICE + 1] = [
            "stt",
            "llm",
            "tts",
            "vad",
            "turn",
            "stt_backend",
            "llm_backend",
            "tts_backend",
            "vad_backend",
            "turn_backend",
            "voice",
        ];
        let invalid = |field| SelectionError {
            code: "invalid_request",
            field,
            hardware: None,
        };
        let mut asked: [Option<S>; NAMES.len()] = [const { None }; NAMES.len()];
        for (key, value) in fields {
            let i = NAMES
                .iter()
                .position(|&k| k == key.as_ref())
                .ok_or_else(|| invalid("selection"))?;
            if value.as_ref().trim().is_empty() || asked[i].replace(value).is_some() {
                return Err(invalid(NAMES[i]));
            }
        }
        let fields = |i: usize| {
            let model = asked[i].as_ref().map(AsRef::as_ref);
            let backend = asked[i + STAGES].as_ref().map(AsRef::as_ref);
            if backend.is_some() && model.is_none() {
                return Err(invalid(NAMES[i + STAGES]));
            }
            Ok(model.map(|id| (id, backend)))
        };
        let unsupported = |i: usize| {
            move |e| match e {
                Unsupported::Model => SelectionError {
                    code: "unsupported_model",
                    ..invalid(NAMES[i])
                },
                Unsupported::Backend => SelectionError {
                    code: "unsupported_backend",
                    ..invalid(NAMES[i + STAGES])
                },
                Unsupported::Hardware(reason) => SelectionError {
                    code: "runner_unavailable",
                    field: NAMES[i],
                    hardware: Some(reason),
                },
                Unsupported::Voice => invalid("voice"),
            }
        };
        let stt = fields(0)?
            .map(|(m, b)| recognition(m, b))
            .transpose()
            .map_err(unsupported(0))?;
        let llm = fields(1)?
            .map(|(m, b)| generation(m, b))
            .transpose()
            .map_err(unsupported(1))?;
        let voice = asked[VOICE].as_ref().map(AsRef::as_ref);
        let tts = fields(2)?
            .map(|(m, b)| speech(m, b)?.with_voice(voice))
            .transpose()
            .map_err(unsupported(2))?;
        if voice.is_some() && tts.is_none() {
            return Err(invalid("voice"));
        }
        let detector = |i, turn| {
            fields(i)?
                .map(|(model, backend)| {
                    if stt.is_none() {
                        return Err(invalid(NAMES[i]));
                    }
                    let binding = super::detection(model, backend).map_err(unsupported(i))?;
                    if binding.turn_completion != turn {
                        return Err(unsupported(i)(Unsupported::Model));
                    }
                    Ok(binding)
                })
                .transpose()
        };
        let vad = detector(3, false)?;
        let turn = detector(4, true)?;
        if stt.is_none() && llm.is_none() && tts.is_none() {
            return Err(invalid("selection"));
        }
        let budget = llm.map(|b| b.defaults).unwrap_or_default();
        Ok(Self {
            stt,
            llm,
            tts,
            vad,
            turn,
            budget,
        })
    }

    pub fn context_tokens(self) -> u32 {
        self.budget.total
    }

    pub fn fields(self) -> Value {
        let mut value = json!({});
        for (name, choice) in [
            ("stt", self.stt.map(|b| (b.model, b.backend))),
            ("llm", self.llm.map(|b| (b.model, b.backend))),
            ("tts", self.tts.map(|b| (b.model, b.backend))),
            ("vad", self.vad.map(|b| (b.model, b.backend))),
            ("turn", self.turn.map(|b| (b.model, b.backend))),
        ] {
            if let Some((model, backend)) = choice {
                value[name] = model.into();
                value[format!("{name}_backend")] = backend.into();
            }
        }
        value
    }

    /// The worker bindings needed by this session, excluding embedded stages.
    pub fn models(self) -> impl Iterator<Item = Model> {
        [
            self.stt.map(Model::Recognition),
            self.llm.map(Model::Generation),
            self.tts.map(|b| Model::Speech(b.worker_binding())),
            self.vad.filter(|b| !b.embedded()).map(Model::Detector),
            self.turn.map(Model::Detector),
        ]
        .into_iter()
        .flatten()
    }
}

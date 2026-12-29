use super::{Bound, LanguageModel, Model, Recognizer, Speech, TokenBudget, Unsupported};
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Selection {
    pub stt: Option<Bound<Recognizer>>,
    pub llm: Option<Bound<LanguageModel>>,
    pub tts: Option<Bound<Speech>>,
    pub vad: Option<Bound<super::Detector>>,
    pub turn: Option<Bound<super::Detector>>,
    // Only the opening request. Later edits belong to the session.
    pub(crate) budget: TokenBudget,
}

impl From<Bound<LanguageModel>> for Selection {
    fn from(llm: Bound<LanguageModel>) -> Self {
        Self {
            budget: llm.defaults,
            llm: Some(llm),
            stt: None,
            tts: None,
            vad: None,
            turn: None,
        }
    }
}

impl Selection {
    pub fn resolve<S: AsRef<str>>(
        fields: impl IntoIterator<Item = (S, S)>,
    ) -> Result<Self, SelectionError> {
        Self::resolve_with(fields, Model::resolve)
    }

    pub(crate) fn resolve_with<S: AsRef<str>>(
        fields: impl IntoIterator<Item = (S, S)>,
        resolve: impl Fn(&str, &str, Option<&str>) -> Result<Model, Unsupported>,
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
                Unsupported::Invalid => invalid(NAMES[i]),
                Unsupported::Missing => SelectionError {
                    code: "missing_files",
                    ..invalid(NAMES[i])
                },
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
        let stage = |i, operation| {
            fields(i)?
                .map(|(id, backend)| resolve(operation, id, backend).map_err(unsupported(i)))
                .transpose()
        };
        let stt = match stage(0, "transcription")? {
            Some(Model::Recognition(b)) => Some(b),
            None => None,
            _ => return Err(unsupported(0)(Unsupported::Model)),
        };
        let llm = match stage(1, "generation")? {
            Some(Model::Generation(b)) => Some(b),
            None => None,
            _ => return Err(unsupported(1)(Unsupported::Model)),
        };
        let voice = asked[VOICE].as_ref().map(AsRef::as_ref);
        let tts = match stage(2, "speech")? {
            Some(Model::Speech(b)) => Some(b.with_voice(voice).map_err(unsupported(2))?),
            None if voice.is_some() => return Err(invalid("voice")),
            None => None,
            _ => return Err(unsupported(2)(Unsupported::Model)),
        };
        let detector = |i, turn| {
            if stt.is_none() && fields(i)?.is_some() {
                return Err(invalid(NAMES[i]));
            }
            match stage(i, "detection")? {
                Some(Model::Detector(b)) if b.turn_completion == turn => Ok(Some(b)),
                None => Ok(None),
                _ => Err(unsupported(i)(Unsupported::Model)),
            }
        };
        let vad = detector(3, false)?;
        let turn = detector(4, true)?;
        if stt.is_none() && llm.is_none() && tts.is_none() {
            return Err(invalid("selection"));
        }
        let budget = llm.as_ref().map(|b| b.defaults).unwrap_or_default();
        Ok(Self {
            stt,
            llm,
            tts,
            vad,
            turn,
            budget,
        })
    }

    pub fn context_tokens(&self) -> u32 {
        self.budget.total
    }

    pub fn fields(&self) -> Value {
        let mut value = json!({});
        for (name, choice) in [
            ("stt", self.stt.as_ref().map(|b| (b.id(), b.backend))),
            ("llm", self.llm.as_ref().map(|b| (b.id(), b.backend))),
            ("tts", self.tts.as_ref().map(|b| (b.id(), b.backend))),
            ("vad", self.vad.as_ref().map(|b| (b.id(), b.backend))),
            ("turn", self.turn.as_ref().map(|b| (b.id(), b.backend))),
        ] {
            if let Some((model, backend)) = choice {
                value[name] = model.into();
                value[format!("{name}_backend")] = backend.into();
            }
        }
        value
    }

    /// The worker bindings needed by this session, excluding embedded stages.
    pub fn models(&self) -> impl Iterator<Item = Model> {
        [
            self.stt.clone().map(Model::Recognition),
            self.llm.clone().map(Model::Generation),
            self.tts.as_ref().map(|b| Model::Speech(b.worker_binding())),
            self.vad
                .as_ref()
                .filter(|b| !b.embedded())
                .cloned()
                .map(Model::Detector),
            self.turn.clone().map(Model::Detector),
        ]
        .into_iter()
        .flatten()
    }
}

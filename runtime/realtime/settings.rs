//! Decode app settings once. A patch stays independent of the live settings
//! until its place in the queue, including resets and partial VAD edits.
use super::*;
use crate::models::catalog::{Bound, Speech, TokenBudget};
use serde::{Serialize, Serializer};
use serde_json::Map;

type Checked<T> = std::result::Result<T, &'static str>;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub(super) struct Detection {
    pub threshold: f32,
    pub prefix_padding_ms: usize,
    pub silence_duration_ms: usize,
    pub interrupt_response: bool,
    pub create_response: bool,
}

impl Detection {
    fn defaults(models: &Selection) -> Self {
        Self {
            threshold: 0.5,
            prefix_padding_ms: 300,
            silence_duration_ms: 480,
            interrupt_response: true,
            create_response: models.llm.is_some(),
        }
    }

    fn check(&self, models: &Selection) -> Checked<()> {
        if !(0.0..=1.0).contains(&self.threshold) {
            return Err("audio.input.turn_detection.threshold");
        }
        let turn_ms = crate::audio::MAX_TURN_SAMPLES / 16;
        let frame_ms = audio::frame_size(models) / 16;
        // Leave one voiced frame before the rounded-up silence.
        let window_ms = models
            .turn
            .as_ref()
            .map_or(turn_ms, |b| b.window_samples / 16);
        let max_quiet = (window_ms / frame_ms - 1) * frame_ms;
        if !(frame_ms..=max_quiet).contains(&self.silence_duration_ms) {
            return Err("audio.input.turn_detection.silence_duration_ms");
        }
        let quiet = self.silence_duration_ms.next_multiple_of(frame_ms);
        if self.prefix_padding_ms > turn_ms - frame_ms - quiet {
            return Err("audio.input.turn_detection.prefix_padding_ms");
        }
        if self.create_response && models.llm.is_none() {
            return Err("audio.input.turn_detection.create_response");
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
enum Setting {
    Instructions(Arc<str>),
    StopNote(Option<Arc<str>>),
    Tools(Arc<[Value]>),
    Choice(Value),
    Context(Option<u32>),
    Limit(Option<u32>),
    ResetLimit,
    Temperature(f64),
    TopP(f64),
    Trim(bool),
    Language(Option<String>),
    Audio(bool),
    Input(InputEdit),
    Output {
        rate: Option<u32>,
        voice: Option<Option<String>>,
    },
}

#[derive(Clone, Debug, Default)]
struct InputEdit {
    rate: Option<u32>,
    language: Option<Option<String>>,
    detection: Option<Option<DetectionEdit>>,
}

#[derive(Clone, Debug, Default)]
struct DetectionEdit {
    enable: bool,
    threshold: Option<Option<f32>>,
    pad: Option<Option<usize>>,
    silence: Option<Option<usize>>,
    interrupt: Option<Option<bool>>,
    create: Option<Option<bool>>,
}

fn nullable<T: serde::de::DeserializeOwned>(v: &Value, field: &'static str) -> Checked<Option<T>> {
    serde_json::from_value(v.clone()).map_err(|_| field)
}

impl InputEdit {
    fn parse(v: &Value) -> Checked<Self> {
        let mut input = Self::default();
        for (name, v) in v.as_object().ok_or("audio.input")? {
            match name.as_str() {
                "format" => input.rate = rate(v).ok_or("audio.input.format")?,
                "transcription" if v.is_null() => input.language = Some(None),
                "transcription" => {
                    let field = "audio.input.transcription";
                    for (key, value) in v.as_object().ok_or(field)? {
                        if key != "language" {
                            return Err(field);
                        }
                        input.language =
                            Some(nullable(value, "audio.input.transcription.language")?);
                    }
                }
                "turn_detection" if v.is_null() => input.detection = Some(None),
                "turn_detection" => {
                    let field = "audio.input.turn_detection";
                    let mut edit = DetectionEdit::default();
                    for (key, value) in v.as_object().ok_or(field)? {
                        match key.as_str() {
                            "type" if value == "server_vad" => edit.enable = true,
                            "threshold" => edit.threshold = Some(nullable(value, field)?),
                            "prefix_padding_ms" => edit.pad = Some(nullable(value, field)?),
                            "silence_duration_ms" => edit.silence = Some(nullable(value, field)?),
                            "interrupt_response" => edit.interrupt = Some(nullable(value, field)?),
                            "create_response" => edit.create = Some(nullable(value, field)?),
                            _ => return Err(field),
                        }
                    }
                    input.detection = Some(Some(edit));
                }
                _ => return Err("audio.input"),
            }
        }
        Ok(input)
    }

    fn apply(&self, next: &mut Settings, models: &Selection) -> Checked<()> {
        let stt = models.stt.as_ref().ok_or("audio.input")?;
        if let Some(rate) = self.rate {
            next.input_rate = rate;
        }
        if let Some(language) = &self.language {
            if language.as_ref().is_some_and(|l| !stt.accepts_language(l)) {
                return Err("audio.input.transcription.language");
            }
            next.language.clone_from(language);
        }
        if let Some(edit) = &self.detection {
            let Some(edit) = edit else {
                next.detect = None;
                return Ok(());
            };
            if !edit.enable && next.detect.is_none() {
                return Err("audio.input.turn_detection");
            }
            let reset = Detection::defaults(models);
            let detect = next.detect.get_or_insert_with(|| reset.clone());
            if let Some(v) = edit.threshold {
                detect.threshold = v.unwrap_or(reset.threshold);
            }
            if let Some(v) = edit.pad {
                detect.prefix_padding_ms = v.unwrap_or(reset.prefix_padding_ms);
            }
            if let Some(v) = edit.silence {
                detect.silence_duration_ms = v.unwrap_or(reset.silence_duration_ms);
            }
            if let Some(v) = edit.interrupt {
                detect.interrupt_response = v.unwrap_or(reset.interrupt_response);
            }
            if let Some(v) = edit.create {
                detect.create_response = v.unwrap_or(reset.create_response);
            }
            detect.check(models)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub struct Update(Vec<Setting>);

impl TryFrom<Value> for Update {
    type Error = &'static str;

    fn try_from(value: Value) -> Checked<Self> {
        let Value::Object(fields) = value else {
            return Err("type");
        };
        Self::parse(fields, false)
    }
}

impl Update {
    /// Use complete 16 kHz clips with no automatic turn detection.
    pub fn set_manual_input_16khz(&mut self, language: Option<String>) {
        self.0.retain(|edit| !matches!(edit, Setting::Input(_)));
        self.0.insert(
            0,
            Setting::Input(InputEdit {
                rate: Some(16_000),
                language: Some(language),
                detection: Some(None),
            }),
        );
    }

    pub(super) fn parse(fields: Map<String, Value>, once: bool) -> Checked<Self> {
        let mut edits = Vec::new();
        for (key, value) in fields {
            let option = match key.as_str() {
                "type" if !once && value == "realtime" => continue,
                "instructions" => {
                    Setting::Instructions(value.as_str().ok_or("instructions")?.into())
                }
                "stop_note" if once => return Err("stop_note"),
                "stop_note" => Setting::StopNote(match value {
                    Value::Null => None,
                    Value::String(s) => (!s.trim().is_empty()).then(|| s.into()),
                    _ => return Err("stop_note"),
                }),
                "tools" => {
                    let Value::Array(tools) = value else {
                        return Err("tools");
                    };
                    Setting::Tools(tools.into())
                }
                "tool_choice" => Setting::Choice(value),
                "temperature" => Setting::Temperature(value.as_f64().ok_or("temperature")?),
                "top_p" => Setting::TopP(value.as_f64().ok_or("top_p")?),
                "truncation" if !once => Setting::Trim(match value.as_str() {
                    Some("auto") => true,
                    Some("disabled") => false,
                    _ => return Err("truncation"),
                }),
                "context_budget" if !once => {
                    let field = "context_budget.total_tokens";
                    let map = value.as_object().ok_or(field)?;
                    if map.keys().any(|k| k != "total_tokens") {
                        return Err(field);
                    }
                    Setting::Context(
                        map.get("total_tokens")
                            .map(|n| integer(n, field))
                            .transpose()?,
                    )
                }
                "max_output_tokens" if value.is_null() => Setting::ResetLimit,
                "max_output_tokens" if value == "inf" => Setting::Limit(None),
                "max_output_tokens" => Setting::Limit(Some(integer(&value, "max_output_tokens")?)),
                "reply_language" => Setting::Language(nullable(&value, "reply_language")?),
                "output_modalities" => {
                    let audio = match value.as_array().map(Vec::as_slice) {
                        Some([m]) if m == "text" => false,
                        Some([m]) if m == "audio" => true,
                        _ => return Err("output_modalities"),
                    };
                    Setting::Audio(audio)
                }
                "audio" => {
                    for (side, v) in value.as_object().ok_or("audio")? {
                        match side.as_str() {
                            "input" if !once => edits.push(Setting::Input(InputEdit::parse(v)?)),
                            "input" => return Err("audio.input"),
                            "output" => {
                                let mut output_rate = None;
                                let mut voice = None;
                                for (key, v) in v.as_object().ok_or("audio.output")? {
                                    match key.as_str() {
                                        "format" => {
                                            output_rate = rate(v).ok_or("audio.output.format")?
                                        }
                                        "speed" if v.as_f64() == Some(Speech::SPEED.into()) => (),
                                        "voice" => voice = Some(nullable(v, "audio.output.voice")?),
                                        _ => return Err("audio.output"),
                                    }
                                }
                                edits.push(Setting::Output {
                                    rate: output_rate,
                                    voice,
                                });
                            }
                            _ => return Err("audio"),
                        }
                    }
                    continue;
                }
                "model" | "llm" | "tts" | "stt" | "vad" | "turn" | "llm_backend"
                | "tts_backend" | "stt_backend" | "vad_backend" | "turn_backend" => {
                    return Err("selection");
                }
                _ => return Err("type"),
            };
            edits.push(option);
        }
        Ok(Self(edits))
    }

    fn input(&self) -> Option<&InputEdit> {
        self.0.iter().find_map(|e| match e {
            Setting::Input(input) => Some(input),
            _ => None,
        })
    }

    pub(super) fn affects_input(&self) -> bool {
        self.input().is_some()
    }

    pub(super) fn resets_input(&self, settings: &Settings) -> bool {
        self.input().is_some_and(|input| {
            input.rate.is_some_and(|r| r != settings.input_rate)
                || input
                    .detection
                    .as_ref()
                    .is_some_and(|d| d.is_some() != settings.detect.is_some())
        })
    }

    pub(super) fn changes_offers(&self, settings: &Settings) -> bool {
        self.0.iter().any(|edit| match edit {
            Setting::Tools(t) => *t != settings.tools,
            Setting::Choice(c) => *c != settings.choice,
            _ => false,
        })
    }

    pub(super) fn output_only(&self) -> bool {
        self.0.iter().all(|e| {
            matches!(
                e,
                Setting::Audio(_) | Setting::Language(_) | Setting::Output { .. }
            )
        })
    }

    pub(super) fn audio_only(&self) -> bool {
        self.0
            .iter()
            .all(|e| matches!(e, Setting::Input(_) | Setting::Output { .. }))
    }

    pub(super) fn needs_count(&self) -> bool {
        !self.audio_only() && !matches!(self.0.as_slice(), [Setting::Trim(_)])
    }

    pub(super) fn changes_budget(&self) -> bool {
        self.0.iter().any(|e| matches!(e, Setting::Context(_)))
    }

    fn token_range(
        &self,
        field: &str,
        settings: &Settings,
        models: &Selection,
    ) -> Option<(u32, u32)> {
        let binding = models.llm.as_ref()?;
        match field {
            "context_budget.total_tokens" => {
                let room = self
                    .0
                    .iter()
                    .find_map(|edit| match edit {
                        Setting::ResetLimit => Some(binding.defaults.reserve()),
                        Setting::Limit(_) => Some(1),
                        _ => None,
                    })
                    .unwrap_or_else(|| settings.budget.reserve());
                Some((room + 1, binding.context_tokens))
            }
            "max_output_tokens" => {
                let total = self
                    .0
                    .iter()
                    .find_map(|edit| match edit {
                        Setting::Context(n) => Some(n.unwrap_or(binding.defaults.total)),
                        _ => None,
                    })
                    .unwrap_or(settings.budget.total);
                Some((1, total.saturating_sub(1)))
            }
            _ => None,
        }
    }
}

fn integer(v: &Value, field: &'static str) -> Checked<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or(field)
}

fn rate(v: &Value) -> Option<Option<u32>> {
    if v.is_null() {
        return Some(Some(24000));
    }
    if v.get("type").is_some_and(|kind| kind != "audio/pcm")
        || v.as_object()?.keys().any(|k| k != "type" && k != "rate")
    {
        return None;
    }
    match v.get("rate") {
        None => Some(None),
        Some(Value::Null) => Some(Some(24000)),
        Some(n) => match n.as_u64()? {
            16000 => Some(Some(16000)),
            24000 => Some(Some(24000)),
            _ => None,
        },
    }
}

#[derive(Clone, Debug)]
pub(super) struct Settings {
    pub instructions: Arc<str>,
    pub stop_note: Option<Arc<str>>,
    pub tools: Arc<[Value]>,
    pub choice: Value,
    pub budget: TokenBudget,
    pub temperature: f64,
    pub top_p: f64,
    pub trim: bool,
    pub input_rate: u32,
    pub output_rate: u32,
    pub voice: Option<Bound<Speech>>,
    pub detect: Option<Detection>,
    pub language: Option<String>,
    pub reply_language: Option<(&'static str, &'static str)>,
    pub audio: bool,
}

impl Settings {
    pub fn new(models: &Selection) -> Self {
        let (temperature, top_p) = models
            .llm
            .as_ref()
            .map(|b| b.default_sampling())
            .unwrap_or_default();
        Self {
            instructions: Arc::default(),
            stop_note: None,
            tools: Arc::default(),
            choice: json!("auto"),
            budget: models.budget,
            temperature,
            top_p,
            trim: true,
            input_rate: 24000,
            output_rate: 24000,
            voice: models.tts.clone(),
            detect: models.stt.as_ref().map(|_| Detection::defaults(models)),
            language: None,
            reply_language: None,
            audio: models.tts.is_some(),
        }
    }

    pub fn change(
        &self,
        update: &Update,
        models: &Selection,
        isolated_audio: Option<bool>,
    ) -> Result<Self, InvalidSetting> {
        let mut next = if let Some(audio) = isolated_audio {
            Self {
                budget: self.budget,
                temperature: self.temperature,
                top_p: self.top_p,
                voice: self.voice.clone(),
                output_rate: self.output_rate,
                audio,
                ..Self::new(models)
            }
        } else {
            self.clone()
        };
        next.apply(update, models).map_err(|field| InvalidSetting {
            code: "invalid_value",
            field,
            range: update.token_range(field, self, models),
        })?;
        Ok(next)
    }

    fn apply(&mut self, update: &Update, models: &Selection) -> Checked<()> {
        for option in &update.0 {
            match option {
                Setting::Input(edit) => edit.apply(self, models)?,
                Setting::Output { rate, voice } => {
                    let binding = models.tts.as_ref().ok_or("audio.output")?;
                    if let Some(rate) = rate {
                        self.output_rate = *rate;
                    }
                    if let Some(id) = voice {
                        self.voice = Some(
                            binding
                                .with_voice(id.as_deref())
                                .map_err(|_| "audio.output.voice")?,
                        );
                    }
                }
                Setting::Audio(audio) => {
                    if *audio && models.tts.is_none() {
                        return Err("output_modalities");
                    }
                    self.audio = *audio;
                }
                Setting::Language(_) if models.llm.is_none() && models.tts.is_none() => {
                    return Err("reply_language");
                }
                Setting::Language(code) => {
                    self.reply_language = code
                        .as_deref()
                        .map(|code| {
                            crate::models::languages::reply_language(code).ok_or("reply_language")
                        })
                        .transpose()?;
                }
                _ if models.llm.is_none() => return Err("llm"),
                Setting::Instructions(text) => self.instructions.clone_from(text),
                Setting::StopNote(note) => self.stop_note.clone_from(note),
                Setting::Tools(tools) => self.tools.clone_from(tools),
                Setting::Choice(choice) => self.choice.clone_from(choice),
                Setting::Limit(limit) => self.budget.output = *limit,
                Setting::ResetLimit => {
                    self.budget.output = models.llm.as_ref().unwrap().defaults.output
                }
                Setting::Context(total) => {
                    let field = "context_budget.total_tokens";
                    let (min, max) = update.token_range(field, self, models).unwrap();
                    self.budget.total =
                        total.unwrap_or(models.llm.as_ref().unwrap().defaults.total);
                    if !(min..=max).contains(&self.budget.total) {
                        return Err(field);
                    }
                }
                Setting::Temperature(value) => self.temperature = *value,
                Setting::TopP(value) => self.top_p = *value,
                Setting::Trim(trim) => self.trim = *trim,
            }
        }
        if let Some(binding) = &models.llm {
            if self.budget.reserve() == 0 || self.budget.reserve() >= self.budget.total {
                return Err("max_output_tokens");
            }
            binding.sampling(self.temperature, self.top_p)?;
        }
        if self.audio
            && let Some((_, language)) = self.reply_language
            && self.voice.as_ref().is_some_and(|b| !b.speaks(language))
        {
            return Err("reply_language");
        }
        if let Some(binding) = &models.llm
            && update
                .0
                .iter()
                .any(|e| matches!(e, Setting::Tools(_) | Setting::Choice(_)))
        {
            crate::generation::validate_tools(binding, &self.tools, &self.choice)?;
        }
        Ok(())
    }

    pub(super) fn write_parameters(&self, models: &Selection, session: &mut Value) {
        if models.llm.is_some() {
            session["max_output_tokens"] =
                self.budget.output.map_or_else(|| json!("inf"), Value::from);
            session["context_budget"] = json!({"total_tokens":self.budget.total});
            session["truncation"] = json!(if self.trim { "auto" } else { "disabled" });
            session["temperature"] = self.temperature.into();
            session["top_p"] = self.top_p.into();
        }
        if models.llm.is_some() || models.tts.is_some() {
            session["reply_language"] = json!(self.reply_language.map(|(code, _)| code));
        }
        session["output_modalities"] = json!([if self.audio { "audio" } else { "text" }]);
        if models.stt.is_some() {
            let mut detect = json!(self.detect);
            if detect.is_object() {
                detect["type"] = "server_vad".into();
            }
            session["audio"]["input"] = json!({"format":{"type":"audio/pcm","rate":self.input_rate},"turn_detection":detect,"transcription":{"language":self.language}});
        }
        if let Some(voice) = &self.voice {
            session["audio"]["output"] = json!({"format":{"type":"audio/pcm","rate":self.output_rate},"voice":voice.voice(),"speed":Speech::SPEED});
        }
    }

    pub fn prompt(&self, mut messages: Vec<Value>) -> Prompt {
        if let Some((_, language)) = self.reply_language {
            messages.insert(
                0,
                json!({"role":"system","content":format!("Reply in {language}.")}),
            );
        }
        if !self.instructions.is_empty() {
            messages.insert(
                0,
                json!({"role":"system","content":self.instructions.as_ref()}),
            );
        }
        Prompt {
            messages,
            tools: self.tools.to_vec(),
            tool_choice: self.choice.clone(),
            context_tokens: self.budget.total,
            max_tokens: self.budget.reserve(),
            temperature: self.temperature as f32,
            top_p: self.top_p as f32,
        }
    }
}

#[derive(Debug)]
pub struct Description {
    pub id: String,
    pub position: String,
    pub models: Selection,
    pub(super) settings: Arc<Settings>,
}

impl Description {
    /// Effective generation and audio parameters, without identity, prompts or offers.
    pub fn write_parameters(&self, session: &mut Value) {
        self.settings.write_parameters(&self.models, session);
    }
}

impl Serialize for Description {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut session = self.models.fields();
        self.write_parameters(&mut session);
        if let Some(voice) = &self.settings.voice {
            session["streaming"] = json!({"say":true, "tts":voice.incremental()});
        }
        if let Some(stt) = &self.models.stt {
            session["streaming"]["stt"] = stt.incremental().into();
        }
        session["id"] = self.id.clone().into();
        session["position"] = self.position.clone().into();
        session["type"] = "realtime".into();
        if self.models.llm.is_some() {
            session["instructions"] = self.settings.instructions.as_ref().into();
            session["stop_note"] = json!(self.settings.stop_note.as_deref());
            session["tools"] = json!(self.settings.tools.as_ref());
            session["tool_choice"] = self.settings.choice.clone();
        }
        session.serialize(serializer)
    }
}

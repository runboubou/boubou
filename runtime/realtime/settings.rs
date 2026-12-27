//! Validate a complete candidate before asking the binding to count it.
use super::*;
use crate::models::catalog::Speech;

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Detection {
    pub threshold: f32,
    pub prefix_padding_ms: usize,
    pub silence_duration_ms: usize,
    pub interrupt_response: bool,
    pub create_response: bool,
}

impl Default for Detection {
    fn default() -> Self {
        Self {
            threshold: 0.5,
            prefix_padding_ms: 300,
            silence_duration_ms: 480,
            interrupt_response: true,
            create_response: true,
        }
    }
}

#[derive(Clone)]
pub(super) struct Settings {
    pub instructions: String,
    pub tools: Vec<Value>,
    pub choice: Value,
    pub budget: crate::models::catalog::TokenBudget,
    pub temperature: f64,
    pub top_p: f64,
    pub trim: bool,
    pub input_rate: u32,
    pub output_rate: u32,
    pub voice: Option<&'static Speech>,
    pub detect: Option<Detection>,
    pub language: Option<String>,
    pub reply_language: Option<(&'static str, &'static str)>,
    pub audio: bool,
}

type Checked<T> = std::result::Result<T, &'static str>;

impl Settings {
    /// Threshold and language edits can wait while the current detector
    /// listens. A new rate or switching to manual input changes the buffer.
    pub fn resets_input(&self, session: &Value) -> bool {
        let input = &session["audio"]["input"];
        input
            .get("format")
            .and_then(|v| rate(v, self.input_rate))
            .is_some_and(|r| r != self.input_rate)
            || input
                .get("turn_detection")
                .is_some_and(|v| v.is_null() == self.detect.is_some())
    }

    pub fn token_range(
        &self,
        field: &str,
        raw: &Value,
        selection: Selection,
    ) -> Option<(u32, u32)> {
        let binding = selection.llm?;
        let maximum = binding.context_tokens;
        match field {
            "context_budget.total_tokens" => {
                // A simultaneous explicit reply limit is checked against the
                // proposed context. Otherwise keep the existing reply room.
                let room = match raw.get("max_output_tokens") {
                    Some(Value::Null) => binding.defaults.reserve(),
                    Some(_) => 1,
                    None => self.budget.reserve(),
                };
                Some((room + 1, maximum))
            }
            "max_output_tokens" => {
                let total = raw
                    .get("context_budget")
                    .map_or(self.budget.total, |budget| {
                        budget["total_tokens"]
                            .as_u64()
                            .and_then(|n| u32::try_from(n).ok())
                            .filter(|n| (2..=maximum).contains(n))
                            .unwrap_or(binding.defaults.total)
                    });
                Some((1, total - 1))
            }
            _ => None,
        }
    }

    pub fn new(selection: Selection, mode: Mode) -> Self {
        let (temperature, top_p) = selection
            .llm
            .map(|b| b.default_sampling())
            .unwrap_or_default();
        Self {
            instructions: String::new(),
            tools: vec![],
            choice: json!("auto"),
            budget: selection.budget,
            temperature,
            top_p,
            trim: true,
            input_rate: if mode == Mode::Game { 16000 } else { 24000 },
            output_rate: 24000,
            voice: selection.tts,
            detect: (selection.stt.is_some() && mode == Mode::Public).then(|| Detection {
                create_response: selection.llm.is_some(),
                ..Detection::default()
            }),
            language: None,
            reply_language: None,
            audio: selection.tts.is_some(),
        }
    }

    pub fn describe(&self, id: &str, selection: Selection) -> Value {
        let mut session = selection.fields();
        session["id"] = id.into();
        session["type"] = "realtime".into();
        if selection.llm.is_some() {
            session["instructions"] = self.instructions.clone().into();
            session["tools"] = json!(self.tools);
            session["tool_choice"] = self.choice.clone();
            session["max_output_tokens"] =
                self.budget.output.map_or_else(|| json!("inf"), Value::from);
            session["context_budget"] = json!({"total_tokens":self.budget.total});
            session["truncation"] = json!(if self.trim { "auto" } else { "disabled" });
            session["temperature"] = self.temperature.into();
            session["top_p"] = self.top_p.into();
            session["reply_language"] = json!(self.reply_language.map(|(code, _)| code));
            session["output_modalities"] = json!([if self.audio { "audio" } else { "text" }]);
        }
        if selection.stt.is_some() {
            let mut detect = json!(self.detect);
            if detect.is_object() {
                detect["type"] = "server_vad".into();
            }
            session["audio"]["input"] = json!({"format":{"type":"audio/pcm","rate":self.input_rate},"turn_detection":detect,"transcription":{"language":self.language}});
        }
        if let Some(voice) = self.voice {
            session["audio"]["output"] = json!({"format":{"type":"audio/pcm","rate":self.output_rate},"voice":voice.voice,"speed":Speech::SPEED});
        }
        session
    }

    pub fn change(
        &self,
        raw: &Value,
        selection: Selection,
        once: bool,
        mode: Mode,
    ) -> Checked<Self> {
        let mut next = self.clone();
        for (name, v) in raw.as_object().ok_or("type")? {
            match name.as_str() {
                "type" if !once && v == "realtime" => (),
                "conversation" if once && (v == "none" || v == "auto") => {
                    // A Game Link ask supplies its entire system message.
                    if mode == Mode::Game && v == "none" {
                        next.reply_language = None;
                    }
                }
                "input" if once && v.is_array() => (),
                "metadata" if once && v.is_object() => (),
                "decision_turns" | "exact_instructions" | "app_reply_length"
                    if !once && mode == Mode::Game && v == true => {}
                "audio" => next.audio(v, selection, once)?,
                "model" | "llm" | "tts" | "stt" | "vad" | "turn" | "llm_backend"
                | "tts_backend" | "stt_backend" | "vad_backend" | "turn_backend" => {
                    return Err("selection");
                }
                "type" => return Err("type"),
                _ if selection.llm.is_none() => return Err("llm"),
                "instructions" => next.instructions = v.as_str().ok_or("instructions")?.into(),
                "tools" => {
                    let tools = v.as_array().ok_or("tools")?;
                    next.tools = tools.clone();
                }
                "tool_choice" => next.choice = v.clone(),
                "output_modalities" => {
                    if *v == json!(["text"]) {
                        next.audio = false;
                    } else if *v == json!(["audio"]) && selection.tts.is_some() {
                        next.audio = true;
                    } else {
                        return Err("output_modalities");
                    }
                }
                "truncation" if !once => {
                    next.trim = match v.as_str() {
                        Some("auto") => true,
                        Some("disabled") => false,
                        _ => return Err("truncation"),
                    }
                }
                "max_output_tokens" => {
                    next.budget.output = match v {
                        Value::Null if once => self.budget.output,
                        Value::Null if mode == Mode::Public => {
                            selection.llm.unwrap().defaults.output
                        }
                        _ if v == "inf" && mode == Mode::Public => None,
                        _ => Some(integer(v, "max_output_tokens")?),
                    }
                }
                "context_budget" if !once => {
                    let field = "context_budget.total_tokens";
                    let map = v.as_object().ok_or(field)?;
                    if map.keys().any(|k| k != "total_tokens") {
                        return Err(field);
                    }
                    next.budget.total = match v.get("total_tokens") {
                        Some(n) => integer(n, field)?,
                        None => selection.llm.unwrap().defaults.total,
                    };
                    let (min, max) = self.token_range(field, raw, selection).unwrap();
                    if !(min..=max).contains(&next.budget.total) {
                        return Err(field);
                    }
                }
                "temperature" => next.temperature = v.as_f64().ok_or("temperature")?,
                "top_p" => next.top_p = v.as_f64().ok_or("top_p")?,
                "reply_language" if !once => {
                    next.reply_language = if v.is_null() {
                        None
                    } else {
                        let code = v.as_str().ok_or("reply_language")?;
                        Some(
                            selection
                                .llm
                                .unwrap()
                                .reply_language(code)
                                .ok_or("reply_language")?,
                        )
                    };
                }
                _ => return Err("type"),
            }
        }
        if let Some(binding) = selection.llm {
            if next.budget.reserve() == 0 || next.budget.reserve() >= next.budget.total {
                return Err("max_output_tokens");
            }
            binding.sampling(next.temperature, next.top_p)?;
            if next.audio
                && let Some((_, language)) = next.reply_language
                && next.voice.is_some_and(|b| !b.speaks(language))
            {
                return Err("reply_language");
            }
        }
        if raw.get("tools").is_some() || raw.get("tool_choice").is_some() {
            crate::generation::validate_tools(&next.tools, &next.choice)?;
        }
        Ok(next)
    }

    fn audio(&mut self, options: &Value, selection: Selection, once: bool) -> Checked<()> {
        for (side, v) in options.as_object().ok_or("audio")? {
            match side.as_str() {
                "input" if !once && selection.stt.is_some() => {
                    for (key, v) in v.as_object().ok_or("audio.input")? {
                        match key.as_str() {
                            "format" => {
                                self.input_rate =
                                    rate(v, self.input_rate).ok_or("audio.input.format")?
                            }
                            "turn_detection" => {
                                self.detect = detection(v, self.detect.as_ref(), selection)?
                            }
                            "transcription" => {
                                if v.is_null() {
                                    self.language = None;
                                    continue;
                                }
                                if !v
                                    .as_object()
                                    .is_some_and(|o| o.keys().all(|k| k == "language"))
                                {
                                    return Err("audio.input.transcription");
                                }
                                let Some(lang) = v.get("language") else {
                                    continue;
                                };
                                self.language = if lang.is_null() {
                                    None
                                } else {
                                    let lang = lang
                                        .as_str()
                                        .ok_or("audio.input.transcription.language")?;
                                    if !selection.stt.unwrap().accepts_language(lang) {
                                        return Err("audio.input.transcription.language");
                                    }
                                    Some(lang.into())
                                };
                            }
                            _ => return Err("audio.input"),
                        }
                    }
                }
                "output" if selection.tts.is_some() => {
                    for (key, v) in v.as_object().ok_or("audio.output")? {
                        match key.as_str() {
                            "format" => {
                                self.output_rate =
                                    rate(v, self.output_rate).ok_or("audio.output.format")?
                            }
                            "speed" if v.as_f64() == Some(Speech::SPEED.into()) => (),
                            "voice" => {
                                let binding = selection.tts.unwrap();
                                let id = if v.is_null() {
                                    None
                                } else {
                                    Some(v.as_str().ok_or("audio.output.voice")?)
                                };
                                self.voice =
                                    Some(binding.with_voice(id).map_err(|_| "audio.output.voice")?);
                            }
                            _ => return Err("audio.output"),
                        }
                    }
                }
                "input" => return Err("audio.input"),
                "output" => return Err("audio.output"),
                _ => return Err("audio"),
            }
        }
        Ok(())
    }

    pub fn prompt(&self, mut messages: Vec<Value>) -> Prompt {
        if let Some((_, language)) = self.reply_language {
            messages.insert(
                0,
                json!({"role":"system","content":format!("Reply in {language}.")}),
            );
        }
        if !self.instructions.is_empty() {
            messages.insert(0, json!({"role":"system","content":self.instructions}));
        }
        Prompt {
            messages,
            tools: self.tools.clone(),
            tool_choice: self.choice.clone(),
            context_tokens: self.budget.total,
            max_tokens: self.budget.reserve(),
            temperature: self.temperature as f32,
            top_p: self.top_p as f32,
        }
    }
}

fn integer(v: &Value, field: &'static str) -> Checked<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or(field)
}

fn rate(v: &Value, current: u32) -> Option<u32> {
    if v.is_null() {
        return Some(24000);
    }
    if v.get("type").is_some_and(|kind| kind != "audio/pcm")
        || v.as_object()?.keys().any(|k| k != "type" && k != "rate")
    {
        return None;
    }
    match v.get("rate") {
        None => Some(current),
        Some(Value::Null) => Some(24000),
        Some(n) => match n.as_u64()? {
            16000 => Some(16000),
            24000 => Some(24000),
            _ => None,
        },
    }
}

fn detection(
    v: &Value,
    current: Option<&Detection>,
    selection: Selection,
) -> Checked<Option<Detection>> {
    let llm = selection.llm.is_some();
    let field = "audio.input.turn_detection";
    if v.is_null() {
        return Ok(None);
    }
    if current.is_none() && v["type"] != "server_vad" {
        return Err(field);
    }
    let defaults = Detection {
        create_response: llm,
        ..Detection::default()
    };
    // An omitted control keeps its value. Null resets just that control.
    let mut fields = json!(current.unwrap_or(&defaults));
    for (key, value) in v.as_object().ok_or(field)? {
        if key == "type" && value == "server_vad" {
            continue;
        }
        fields[key] = if value.is_null() {
            json!(defaults)[key].take()
        } else {
            value.clone()
        };
    }
    let d: Detection = serde_json::from_value(fields).map_err(|_| field)?;
    if !(0.0..=1.0).contains(&d.threshold) {
        return Err("audio.input.turn_detection.threshold");
    }
    let turn_ms = crate::audio::MAX_TURN_SAMPLES / 16;
    let frame_ms = audio::frame_size(selection) / 16;
    // Leave room for the last frame marked as speech after rounding up the silence.
    let window_ms = selection.turn.map_or(turn_ms, |b| b.window_samples / 16);
    let max_quiet = (window_ms / frame_ms - 1) * frame_ms;
    if !(frame_ms..=max_quiet).contains(&d.silence_duration_ms) {
        return Err("audio.input.turn_detection.silence_duration_ms");
    }
    let quiet = d.silence_duration_ms.next_multiple_of(frame_ms);
    if d.prefix_padding_ms > turn_ms - frame_ms - quiet {
        return Err("audio.input.turn_detection.prefix_padding_ms");
    }
    if d.create_response && !llm {
        return Err("audio.input.turn_detection.create_response");
    }
    Ok(Some(d))
}

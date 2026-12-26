//! Validate a complete candidate before asking the binding to count it.
use super::*;
use crate::generation::CONTEXT;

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
    pub limit: u32,
    pub max: u32,
    pub temperature: f32,
    pub top_p: f32,
    pub trim: bool,
    pub input_rate: u32,
    pub output_rate: u32,
    pub voice: Option<&'static str>,
    pub detect: Option<Detection>,
    pub language: Option<String>,
    pub reply_language: Option<String>,
    pub audio: bool,
}

type Checked<T> = std::result::Result<T, &'static str>;

impl Settings {
    pub fn new(selection: Selection, mode: Mode) -> Self {
        Self {
            instructions: String::new(),
            tools: vec![],
            choice: json!("auto"),
            limit: CONTEXT,
            max: 1024,
            temperature: 0.0,
            top_p: 1.,
            trim: true,
            input_rate: if mode == Mode::Game { 16000 } else { 24000 },
            output_rate: 24000,
            voice: selection.tts.map(|b| b.voice),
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
            session["max_output_tokens"] = self.max.into();
            session["context_budget"] = json!({"total_tokens":self.limit});
            session["truncation"] = json!(if self.trim { "auto" } else { "disabled" });
            session["temperature"] = self.temperature.into();
            session["top_p"] = self.top_p.into();
            session["reply_language"] = json!(self.reply_language);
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
            session["audio"]["output"] = json!({"format":{"type":"audio/pcm","rate":self.output_rate},"voice":voice,"speed":1});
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
                "conversation" if once && (v == "none" || v == "auto") => (),
                "input" if once && v.is_array() => (),
                "metadata" if once && v.is_object() => (),
                "decision_turns" | "exact_instructions" | "app_reply_length"
                    if !once && mode == Mode::Game && v == true => {}
                "decision_model" if !once && mode == Mode::Game && v == "disabled" => (),
                "audio" => next.audio(v, selection, once)?,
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
                "max_output_tokens" => next.max = integer(v, "max_output_tokens")?,
                "context_budget" if !once => {
                    let map = v.as_object().ok_or("context_budget")?;
                    if map.keys().any(|k| k != "total_tokens") {
                        return Err("context_budget");
                    }
                    next.limit = match v.get("total_tokens") {
                        Some(n) => integer(n, "context_budget.total_tokens")?,
                        None => CONTEXT,
                    };
                }
                "temperature" => next.temperature = number(v, 2., "temperature")?,
                "top_p" => next.top_p = number(v, 1., "top_p")?,
                "reply_language" if !once => {
                    next.reply_language = if v.is_null() {
                        None
                    } else {
                        let code = v
                            .as_str()
                            .ok_or("reply_language")?
                            .trim()
                            .to_ascii_lowercase();
                        if code != "en" {
                            return Err("reply_language");
                        }
                        Some(code)
                    };
                }
                _ => {
                    return Err(match name.as_str() {
                        "model" | "llm" | "tts" | "stt" | "llm_backend" | "tts_backend"
                        | "stt_backend" => "selection",
                        "decision_model" => "decision_model",
                        _ => "type",
                    });
                }
            }
        }
        if !(1025..=CONTEXT).contains(&next.limit) {
            return Err("context_budget.total_tokens");
        }
        if next.max == 0 || next.max >= next.limit {
            return Err("max_output_tokens");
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
                            "format" => self.input_rate = rate(v).ok_or("audio.input.format")?,
                            "turn_detection" => {
                                self.detect = detection(v, selection.llm.is_some())?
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
                                let lang = &v["language"];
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
                            "format" => self.output_rate = rate(v).ok_or("audio.output.format")?,
                            "speed" if v.as_f64() == Some(1.) => (),
                            "voice" if v.is_null() || v.as_str() == self.voice => (),
                            "voice" => return Err("audio.output.voice"),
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
        if self.reply_language.as_deref() == Some("en") {
            messages.insert(0, json!({"role":"system","content":"Reply in English."}));
        }
        if !self.instructions.is_empty() {
            messages.insert(0, json!({"role":"system","content":self.instructions}));
        }
        Prompt {
            messages,
            tools: self.tools.clone(),
            tool_choice: self.choice.clone(),
            max_tokens: self.max,
            temperature: self.temperature,
            top_p: self.top_p,
        }
    }
}

fn integer(v: &Value, field: &'static str) -> Checked<u32> {
    v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or(field)
}

fn number(v: &Value, max: f64, field: &'static str) -> Checked<f32> {
    v.as_f64()
        .filter(|n| (0.0..=max).contains(n))
        .map(|n| n as f32)
        .ok_or(field)
}

fn rate(v: &Value) -> Option<u32> {
    if v["type"] != "audio/pcm" || v.as_object()?.keys().any(|k| k != "type" && k != "rate") {
        return None;
    }
    match v.get("rate") {
        None | Some(Value::Null) => Some(24000),
        Some(n) => match n.as_u64()? {
            16000 => Some(16000),
            24000 => Some(24000),
            _ => None,
        },
    }
}

fn detection(v: &Value, llm: bool) -> Checked<Option<Detection>> {
    let field = "audio.input.turn_detection";
    if v.is_null() {
        return Ok(None);
    }
    if v["type"] != "server_vad" {
        return Err(field);
    }
    let mut fields = v.clone();
    fields.as_object_mut().unwrap().remove("type");
    if !llm && fields.get("create_response").is_none() {
        fields["create_response"] = false.into();
    }
    let d: Detection = serde_json::from_value(fields).map_err(|_| field)?;
    if !(0.0..=1.0).contains(&d.threshold) {
        return Err("audio.input.turn_detection.threshold");
    }
    if d.prefix_padding_ms > 3000
        || !(32..=30000).contains(&d.silence_duration_ms)
        || d.create_response && !llm
    {
        return Err(field);
    }
    Ok(Some(d))
}

//! Describe the same bindings used for inference, without fetching files or starting workers.
use crate::{
    http::Request,
    realtime::MAX_READY_MESSAGE,
    routes::{CHECK, GENERATE, PREPARE},
    transcription::FORMATS,
};
use anyhow::Result;
use boubou_runtime::{
    Runtime, audio,
    models::{
        MAX_INPUT_CHARS,
        catalog::{self, Model},
        languages::LANGUAGES,
        pin,
    },
    tts, vad,
};
use serde_json::{Value, json};
use std::{collections::HashMap, io::Write};

impl Request<'_, '_> {
    pub(crate) fn voices(&self, client: &mut impl Write) -> Result<()> {
        let mut model = None;
        let mut backend = None;
        for (key, value) in self.options() {
            let slot = match key.as_ref() {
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
        let binding = match self.speaker(&id, backend.as_deref(), None) {
            Ok(binding) => binding,
            Err(cause) => return self.unsupported(client, cause),
        };
        let voices = voices(self.runtime(), &binding);
        self.complete(
            client,
            "application/json",
            binding.backend,
            &voices.to_string(),
        )
    }
}

pub(crate) fn capabilities(req: &Request<'_, '_>) -> Value {
    let allowed = req.apis();
    let mut speech = false;
    let mut transcription = false;
    let mut generation = false;
    let mut reference = false;
    let mut detector = None;
    let mut turn = false;
    for model in Model::supported() {
        match model {
            Model::Speech(_) => speech = true,
            Model::Recognition(_) => transcription = true,
            Model::Generation(_) => generation = true,
            Model::Reference(_) => reference = true,
            Model::Detector(b) if b.embedded() => detector = Some(b.id().to_owned()),
            Model::Detector(b) => turn |= b.turn_completion,
        }
    }
    let stages = [
        transcription.then_some("stt"),
        generation.then_some("llm"),
        speech.then_some("tts"),
        (transcription && detector.is_some()).then_some("vad"),
        (transcription && turn).then_some("turn"),
    ];
    let mut capabilities = json!({
        "object": "boubou.capabilities", "api_version": 3,
        "service": "boubou", "selection": "request", "models": "/v1/models",
        "model_pins": if pin::supported() { &["bb1"][..] } else { &[] },
        "generation": (allowed.generation && generation).then(|| json!({"path": GENERATE})),
        "detection": detector.filter(|_| allowed.detection).map(|model| json!({
            "model": model, "format": "wav", "channels": 1,
            "sample_rate_hz": 16000, "max_seconds": vad::MAX_SECONDS
        })),
        "speech": (allowed.speech && (speech || reference)).then(|| json!({
            "reference_input_formats": ["wav", "flac", "mp3", "ogg", "m4a"],
            "formats": ["wav", "pcm"], "max_input_chars": MAX_INPUT_CHARS,
            "max_audio_seconds": tts::MAX_AUDIO_SECONDS
        })),
        "transcription": (allowed.transcription && transcription).then(|| json!({
            "input_formats": ["wav", "flac", "mp3", "ogg"], "formats": FORMATS,
            "max_file_bytes": audio::MAX_INPUT_BYTES, "max_seconds": audio::MAX_SECONDS
        })),
        "realtime": (allowed.realtime && (speech || transcription || generation)).then(|| json!({
            "selection": stages.into_iter().flatten().collect::<Vec<_>>(),
            "turn_detection": ["manual", "server_vad"],
            "sample_rates_hz": [16000, 24000], "default_sample_rate_hz": 24000,
            "max_turn_seconds": audio::MAX_TURN_SAMPLES / 16000,
            "min_commit_ms": audio::MIN_TURN_SAMPLES / 16,
            "max_message_bytes": MAX_READY_MESSAGE,
            "max_queued_bytes": boubou_runtime::realtime::MAX_QUEUED_BYTES
        }))
    });
    if req.prepares() {
        capabilities["prepare"] = PREPARE.into();
    } else if !req.runtime().is_desktop() {
        capabilities["check"] = CHECK.into();
    }
    capabilities
}

pub(crate) fn models(req: &Request<'_, '_>) -> Value {
    let mut data = Vec::new();
    let mut indices = HashMap::new();
    let mut offer = |id: &str,
                     op: &str,
                     backend: &str,
                     mut binding: Value,
                     (installed, loaded): (bool, bool)| {
        let index = indices.entry(id.to_owned()).or_insert_with(|| {
            data.push(json!({
                "id": id, "object": "model", "owned_by": "boubou", "created": 0,
                "capabilities": [], "installed": {}, "loaded": {}, "operations": {}
            }));
            data.len() - 1
        });
        let item = &mut data[*index];
        // Hardware order fixes the default, independent of installation or load state.
        if item["operations"][op].is_null() {
            item["capabilities"].as_array_mut().unwrap().push(op.into());
            item["installed"][op] = installed.into();
            item["loaded"][op] = loaded.into();
            item["operations"][op] = json!({"default_backend": backend, "backends": []});
        }
        binding["id"] = backend.into();
        binding["installed"] = installed.into();
        binding["loaded"] = loaded.into();
        item["operations"][op]["backends"]
            .as_array_mut()
            .unwrap()
            .push(binding);
    };
    let allowed = req.apis();
    for model in Model::supported() {
        if match model {
            Model::Reference(_) => !allowed.speech,
            _ if allowed.realtime => false,
            Model::Speech(_) => !allowed.speech,
            Model::Recognition(_) => !allowed.transcription,
            Model::Detector(_) => !allowed.detection,
            Model::Generation(_) => !allowed.generation,
        } {
            continue;
        }
        let binding = match &model {
            Model::Speech(b) => json!({
                "default_voice": b.voice(), "voices": b.voices().collect::<Vec<_>>(),
                "language_codes": b.supported_languages().collect::<Vec<_>>(),
                "formats": ["pcm", "wav"], "sample_rate_hz": 24000, "channels": 1,
                "incremental": b.incremental(), "max_input_chars": MAX_INPUT_CHARS,
                "max_audio_seconds": tts::MAX_AUDIO_SECONDS
            }),
            Model::Reference(b) => json!({
                "formats": ["pcm", "wav"],
                "reference_language_codes": b.languages().collect::<Vec<_>>(),
                "sample_rate_hz": 24000, "channels": 1, "incremental": b.incremental(),
                "max_input_chars": MAX_INPUT_CHARS, "max_audio_seconds": tts::MAX_AUDIO_SECONDS
            }),
            Model::Detector(b) => json!({
                "formats": ["wav"], "sample_rate_hz": 16000, "channels": 1,
                "max_seconds": vad::MAX_SECONDS, "turn_completion": b.turn_completion
            }),
            Model::Recognition(b) => {
                let hints = b.languages().filter(|code| b.accepts_language(code));
                json!({
                    "formats": FORMATS, "incremental": b.incremental(), "sample_rate_hz": 16000,
                    "max_seconds": audio::MAX_SECONDS, "language_codes": hints.collect::<Vec<_>>(),
                    "automatic_language_codes": b.languages().collect::<Vec<_>>(),
                    "temperature": catalog::Recognizer::TEMPERATURE
                })
            }
            Model::Generation(b) => {
                let (temperature, top_p) = b.default_sampling();
                json!({
                    "context_tokens": b.context_tokens,
                    "default_context_tokens": b.defaults.total, "default_max_output_tokens": b.defaults.output,
                    "default_temperature": temperature, "default_top_p": top_p,
                    "max_prompt_bytes": boubou_runtime::generation::MAX_PROMPT,
                    "incremental": true, "tools": b.supports_tools()
                })
            }
        };
        offer(
            model.id(),
            model.operation(),
            model.backend(),
            binding,
            req.runtime().state(&model),
        );
    }
    json!({"object": "list", "data": data})
}

fn voices(runtime: &Runtime, binding: &catalog::Bound<catalog::Speech>) -> Value {
    let builtin = !pin::valid_id(binding.id());
    let voices = binding.variants().map(|voice| {
        let id = voice.voice();
        let mut name = id.to_owned();
        if builtin && let Some(first) = name.get_mut(..1) {
            first.make_ascii_uppercase();
        }
        let languages = voice.languages().map(|code| {
            let title = LANGUAGES
                .iter()
                .find(|(id, _)| *id == code)
                .map_or(code, |(_, title)| *title);
            json!({"code": code, "title": title})
        });
        json!({"id": id, "name": name, "languages": languages.collect::<Vec<_>>(),
               "installed": runtime.installed(&Model::Speech(voice.clone()))})
    });
    json!({"voices": voices.collect::<Vec<_>>()})
}

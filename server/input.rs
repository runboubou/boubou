//! Request checks and discovery answers that the Unix and Windows servers share. An error is an
//! `invalid_request_error` code and message.
use crate::MAX_INPUT_CHARS;
use boubou_runtime::{
    models::{CLONER, DETECTOR, POCKET_SPEECH_PROFILE, definitions::speech_voice},
    vad,
};
use serde_json::{Value, json};

type Invalid = (&'static str, &'static str);

pub(crate) const MODEL_ERROR: Invalid = (
    "unsupported_model",
    "Choose a supported model for this operation from /v1/models.",
);

/// Checks a speech request and leaves its model as sent. Only the cloner may name a voice other
/// than the default, and the caller checks that voice.
pub(crate) fn speech(kind: &str, body: &[u8], private_voice: bool) -> Result<Value, Invalid> {
    if !kind
        .split(';')
        .next()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
    {
        return Err(("invalid_content_type", "Use application/json for speech."));
    }
    let mut data: Value =
        serde_json::from_slice(body).map_err(|_| ("invalid_json", "Expected a JSON object."))?;
    let cloner = private_voice && data["model"] == CLONER;
    if !cloner && data["model"] != POCKET_SPEECH_PROFILE {
        return Err(MODEL_ERROR);
    }
    if data["input"]
        .as_str()
        .is_none_or(|s| s.trim().is_empty() || s.chars().count() > MAX_INPUT_CHARS)
    {
        return Err(("invalid_input", "Provide between 1 and 4096 characters."));
    }
    if !cloner && !data["voice"].is_null() {
        let voice = speech_voice();
        if data["voice"] != voice && data["voice"] != "default" {
            return Err(("unsupported_voice", "Choose a voice offered by this model."));
        }
        // The selected Windows runner calls its configured voice by name.
        data["voice"] = if cfg!(windows) { voice } else { "default" }.into();
    }
    Ok(data)
}

pub(crate) fn detection(model: &str, file: &[u8]) -> Result<Value, Invalid> {
    if model != DETECTOR {
        return Err(MODEL_ERROR);
    }
    let spans = vad::detect(file).map_err(|_| {
        (
            "invalid_audio",
            "Send a mono PCM16 WAV at 16000 Hz, up to 600 seconds.",
        )
    })?;
    Ok(json!({"model": model, "segments": spans}))
}

pub(crate) fn capabilities(recognizer: &str, voice_registration: bool, realtime: bool) -> Value {
    json!({
        "object": "boubou.capabilities", "api_version": 1,
        "service": "boubou", "selection": "request", "models": "/v1/models",
        "detection": {"model": DETECTOR, "format": "wav", "channels": 1, "sample_rate_hz": 16000, "max_seconds": vad::MAX_SECONDS},
        "speech": {"model": POCKET_SPEECH_PROFILE, "formats": ["wav", "pcm"], "max_input_chars": MAX_INPUT_CHARS},
        "transcription": {"model": recognizer},
        "voice_registration": voice_registration,
        "realtime": realtime.then(|| json!({"model": "query", "turn_detection": ["manual", "server_vad"]}))
    })
}

/// One `/v1/models` entry offering one operation.
pub(crate) fn model(id: &str, operation: &str, installed: bool, loaded: bool) -> Value {
    json!({
        "id": id, "object": "model", "owned_by": "boubou", "created": 0,
        "capabilities": [operation], "installed": {operation: installed}, "loaded": {operation: loaded}
    })
}

/// The voices of the standalone speech model.
pub(crate) fn voices() -> Value {
    let id = speech_voice();
    let mut name = id.to_owned();
    if let Some(first) = name.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    json!({"voices": [{"id": id, "name": name, "languages": [{"code": "en", "title": "English"}]}]})
}

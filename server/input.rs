//! Request checks and discovery answers that the Unix and Windows servers share. An error is an
//! `invalid_request_error` code and message.
use crate::MAX_INPUT_CHARS;
use boubou_runtime::{
    models::{DETECTOR, POCKET_SPEECH_PROFILE},
    vad,
};
use serde_json::{Value, json};

type Invalid = (&'static str, &'static str);

pub(crate) const MODEL_ERROR: Invalid = (
    "unsupported_model",
    "Choose a supported model for this operation from /v1/models.",
);

pub(crate) fn json_content(kind: &str) -> bool {
    kind.split(';')
        .next()
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("application/json"))
}

pub(crate) fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && text.chars().count() <= MAX_INPUT_CHARS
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
pub(crate) fn voices(id: &str) -> Value {
    let mut name = id.to_owned();
    if let Some(first) = name.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    json!({"voices": [{"id": id, "name": name, "languages": [{"code": "en", "title": "English"}]}]})
}

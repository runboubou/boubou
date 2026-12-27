//! ONNX worker identities and input framing, shared with Runtime.
pub const PARAKEET: &[u8] = b"parakeet/2 onnx cpu int8 16000\n";
// Silero prefixes PCM requests and score replies with 64 context samples
// and two recurrent layers of 128 values, all little-endian f32.
pub const SILERO: &[u8] = b"silero/2 onnx cpu f32 16000\n";
pub const STATE_BYTES: usize = (64 + 2 * 128) * 4;
pub const TURN: &[u8] = b"smart-turn/1 onnx cpu f32 16000\n";
pub const WINDOW: usize = 512;
pub const TAIL: usize = 8 * 16_000;
pub const MMS: &[u8] = b"mms/1 onnx cpu f32 24000\n";
pub const SUPERTONIC: &[u8] = b"supertonic/1 onnx cpu f32 24000\n";
pub const SUPERTONIC_LANGUAGES: [&str; 32] = [
    "en", "ko", "ja", "ar", "bg", "cs", "da", "de", "el", "es", "et", "fi", "fr", "hi", "hr", "hu",
    "id", "it", "lt", "lv", "nl", "pl", "pt", "ro", "ru", "sk", "sl", "sv", "tr", "uk", "vi", "na",
];
pub const KITTEN: &[u8] = b"kitten/1 onnx cpu 24000\n";
pub const KOKORO: &[u8] = b"kokoro/1 onnx cpu f32 24000\n";
pub const CHAT: &[u8] = b"chattts/1 onnx cpu int8 24000\n";

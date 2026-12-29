//! Wire definitions shared with the native engine binaries.
#[path = "../engines/candle/protocol.rs"]
pub(crate) mod candle;
#[path = "../engines/frames.rs"]
pub(crate) mod frames;
#[path = "../engines/llama/protocol.rs"]
pub(crate) mod llama;
#[path = "../engines/onnx/protocol.rs"]
pub(crate) mod onnx;
#[path = "../engines/pocket/protocol.rs"]
pub(crate) mod pocket;
#[path = "../engines/whisper/protocol.rs"]
pub(crate) mod whisper;

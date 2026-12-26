//! A language hint terminated by NUL, then mono 16 kHz PCM16 little endian.
pub const READY: &[u8] = concat!(
    "whisper/1 ",
    env!("CARGO_PKG_VERSION"),
    " metal f16 16000\n"
)
.as_bytes();
pub const MAX_AUDIO: usize = 600 * 16000;

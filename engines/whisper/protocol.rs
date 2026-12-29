//! A language hint terminated by NUL, then mono 16 kHz PCM16 little endian.
pub const READY: &[u8] = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    concat!(
        "whisper/2 ",
        env!("CARGO_PKG_VERSION"),
        " metal f16 16000\n"
    )
    .as_bytes()
} else {
    concat!("whisper/2 ", env!("CARGO_PKG_VERSION"), " cpu f16 16000\n").as_bytes()
};

/// Pinned readers also accept quantized GGML. Keep the original handshake
/// for built-ins so an older CLI can still use its matching workers.
pub fn ready(pinned: bool) -> &'static [u8] {
    if !pinned {
        READY
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        concat!(
            "whisper/3 ",
            env!("CARGO_PKG_VERSION"),
            " metal ggml 16000\n"
        )
        .as_bytes()
    } else {
        concat!("whisper/3 ", env!("CARGO_PKG_VERSION"), " cpu ggml 16000\n").as_bytes()
    }
}

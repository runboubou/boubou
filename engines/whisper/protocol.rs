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

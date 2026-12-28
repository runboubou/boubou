//! Private, single-owner stream. A job starts with UTF-8 and produces PCM16
//! frames followed by END and IDLE. Only IDLE permits another job on this socket.
pub const READY: &[u8] = concat!(
    "pocket/2 ",
    env!("CARGO_PKG_VERSION"),
    " xn cpu f32 24000\n"
)
.as_bytes();
pub const MAX_TEXT_BYTES: usize = 16 * 1024;
pub const FRAME_BYTES: usize = 1920 * 2;
pub const PHONON: &[u8] = b"phonon/1 xn cpu f32 24000\n";

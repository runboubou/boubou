//! Private, single-owner stream. A job starts with UTF-8 and produces PCM16
//! frames followed by END and IDLE. Only IDLE permits another job on this socket.
pub const READY: &[u8] = concat!(
    "pocket/1 ",
    env!("CARGO_PKG_VERSION"),
    " xn cpu f32 24000\n"
)
.as_bytes();
pub const MAX_TEXT_BYTES: usize = 16 * 1024;
pub const FRAME_BYTES: usize = 1920 * 2;
pub const END: u32 = 0;
pub const IDLE: u32 = u32::MAX;
pub const FAILED: u32 = u32::MAX - 1;

pub fn header(job: u32, size: u32) -> [u8; 8] {
    ((u64::from(job) << 32) | u64::from(size)).to_be_bytes()
}

pub fn parse(bytes: [u8; 8]) -> (u32, u32) {
    let value = u64::from_be_bytes(bytes);
    ((value >> 32) as u32, value as u32)
}

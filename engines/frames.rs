//! Private single-owner stream. The host never writes a second job until
//! the first has ended and the worker has acknowledged its reset.
pub const END: u32 = 0;
pub const IDLE: u32 = u32::MAX;
pub const FAILED: u32 = u32::MAX - 1;
pub const CANCEL: u32 = u32::MAX - 2;
/// A worker reached a decode checkpoint without producing public output.
pub const PROGRESS: u32 = u32::MAX - 3;
/// A rejected request produced no output. Like END, requires a matching IDLE.
pub const INVALID_INPUT: u32 = u32::MAX - 4;

pub fn header(job: u32, size: u32) -> [u8; 8] {
    ((u64::from(job) << 32) | u64::from(size)).to_be_bytes()
}

pub fn parse(bytes: [u8; 8]) -> (u32, u32) {
    let value = u64::from_be_bytes(bytes);
    ((value >> 32) as u32, value as u32)
}

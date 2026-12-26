pub mod gaps;

/// Manual recognition needs 32 ms of mono PCM16 at 16 kHz.
pub const MIN_TURN_SAMPLES: usize = 512;
/// The longest turn, in samples of mono PCM16 at 16 kHz.
pub const MAX_TURN_SAMPLES: usize = 16_000 * 30;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod decode;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use decode::Resampler;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use decode::decode;

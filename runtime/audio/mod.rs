pub mod gaps;

/// Manual recognition needs 32 ms of mono PCM16 at 16 kHz.
pub const MIN_TURN_SAMPLES: usize = 512;
/// The longest turn, in samples of mono PCM16 at 16 kHz.
pub const MAX_TURN_SAMPLES: usize = 16_000 * 30;

mod decode;
pub use decode::{MAX_INPUT_BYTES, MAX_SECONDS, decode};
pub(crate) use decode::{Resampler, decode_reference, validate_channels, validate_rate};

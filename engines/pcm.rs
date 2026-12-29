//! Private speech output between Runtime and its workers. A data frame carries
//! 1 to FRAME_SAMPLES mono samples at 24 kHz as signed 16-bit little-endian
//! PCM. A zero size is END, so a worker never sends an empty data frame.
pub const FRAME_SAMPLES: usize = 1920;

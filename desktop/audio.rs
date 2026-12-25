//! The speaker of a linked conversation. The Mac app has none and shows captions instead.
use anyhow::Result;

/// What a linked conversation needs from the device that speaks for it.
pub(crate) trait Device {
    /// Discards scheduled audio that has not played yet. Returns how many samples that was.
    fn clear(&mut self) -> Result<usize>;
}

/// No speaker: replies are only shown.
pub(crate) struct Captions;

impl Device for Captions {
    fn clear(&mut self) -> Result<usize> {
        Ok(0)
    }
}

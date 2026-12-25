//! The speech of a linked conversation, until its device takes it.
use crate::{audio::Device, gaps::Items};
use anyhow::Result;
use serde_json::Value;
use std::collections::VecDeque;

#[derive(Default)]
pub(crate) struct Speaker {
    /// Speech that the device has no room for yet.
    chunks: VecDeque<Vec<i16>>,
    items: Items,
}

impl Speaker {
    pub(crate) fn playing(&self) -> bool {
        !self.chunks.is_empty()
    }

    pub(crate) fn push(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        if let Some(item) = item {
            self.items.push(item, pcm.len());
        }
        self.chunks.push_back(pcm);
    }

    /// Drops what the device has no room for yet.
    pub(crate) fn forget(&mut self) {
        self.chunks.clear();
        self.items = Items::default();
    }

    /// Stops the speech. Returns what the runner has to know about it, once it knows of the cancel.
    pub(crate) fn clear(&mut self, audio: &mut dyn Device) -> Result<Vec<Value>> {
        let waiting = self.chunks.iter().map(Vec::len).sum::<usize>();
        let items = std::mem::take(&mut self.items);
        self.forget();
        let unplayed = waiting + audio.clear()?;
        Ok(items.heard(unplayed))
    }
}

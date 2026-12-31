//! A device knows the length of its unplayed tail. Keep item boundaries
//! until each item drains or is cut, even after generation has finished.
#[cfg(any(windows, test))]
pub(crate) mod gaps;

use crate::link::{DeliveryStatus, Playback};
use std::{collections::VecDeque, time::Instant};

/// Both native players consume mono PCM at this rate.
pub(crate) const RATE: u32 = 24_000;
/// Stop pulling more speech at the device's existing high-water mark.
pub(crate) const AHEAD: usize = RATE as usize * if cfg!(target_os = "macos") { 2 } else { 5 };

#[derive(Default)]
pub(crate) struct Items {
    queue: VecDeque<Playback>,
    open: bool,
    last_sound: Option<Instant>,
    // Losing the output mid-utterance must never resume it on a new device.
    dropped: Option<Playback>,
    reports: Vec<Playback>,
}

impl Items {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn open(&self) -> bool {
        self.open
    }

    /// A gap between chunks still owns the speaker. A failed item can no
    /// longer play, even while its final sample report waits for synthesis.
    pub fn blocks_capture(&self, press: Instant) -> bool {
        !self.queue.is_empty() || self.last_sound.is_some_and(|end| press <= end)
    }

    /// False means mute the rest of this item.
    pub fn push(&mut self, id: &str, count: usize) -> bool {
        if self.open && self.queue.is_empty() {
            return false;
        }
        if !self.open {
            self.queue.push_back(Playback {
                item: id.to_owned(),
                samples: 0,
                rate: RATE,
                status: DeliveryStatus::Completed,
            });
            self.open = true;
        }
        let item = self.queue.back_mut().expect("open playback");
        debug_assert_eq!(item.item, id);
        item.samples += count as u64;
        true
    }

    /// Returns whether the device still needs the end marker.
    pub fn finish(&mut self) -> bool {
        let open = std::mem::take(&mut self.open);
        if let Some(item) = self.dropped.take() {
            self.reports.push(item);
            return false;
        }
        open && !self.queue.is_empty()
    }

    pub fn drain(&mut self, pending: usize) -> u64 {
        let total: u64 = self.queue.iter().map(|item| item.samples).sum();
        let mut heard = total.saturating_sub(pending as u64);
        if heard > 0 {
            self.last_sound = Some(Instant::now());
        }
        while self.queue.len() > usize::from(self.open) && heard >= self.queue[0].samples {
            let item = self.queue.pop_front().unwrap();
            heard -= item.samples;
            self.reports.push(item);
        }
        heard
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn lose_buffers(&mut self, pending: usize, rejected: usize, status: DeliveryStatus) {
        // Only whole buffers are confirmed on route loss. Guard a possible partial
        // buffer without crediting it as heard or counting a rejected write.
        if pending > 0 {
            self.last_sound = Some(Instant::now());
        }
        self.discard(pending + rejected, status);
    }

    /// The tail includes both waiting chunks and samples dropped by the device.
    pub fn discard(&mut self, pending: usize, status: DeliveryStatus) {
        let mut heard = self.drain(pending);
        while let Some(mut item) = self.queue.pop_front() {
            item.status = status;
            item.samples = item.samples.min(heard);
            heard -= item.samples;
            // An absent speaker is known at the first chunk. Switch the
            // live response to captions before another sentence is spoken.
            if self.open && self.queue.is_empty() && status != DeliveryStatus::TextOnly {
                self.dropped = Some(item);
            } else {
                self.reports.push(item);
            }
        }
    }

    pub fn take(&mut self) -> Vec<Playback> {
        std::mem::take(&mut self.reports)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DeliveryStatus::*;

    fn report(item: &str, samples: u64, status: DeliveryStatus) -> Playback {
        Playback {
            item: item.into(),
            samples,
            rate: RATE,
            status,
        }
    }

    #[test]
    fn drain_does_not_round_down_or_close_an_open_item() {
        let mut items = Items::default();
        items.push("a", 24_000);
        items.drain(0);
        assert!(items.take().is_empty());
        items.push("a", 1);
        items.finish();
        items.push("b", 900);
        items.drain(901);
        assert!(items.take().is_empty());
        items.drain(900);
        assert_eq!(items.take(), [report("a", 24_001, Completed)]);
        items.discard(400, Failed);
        assert!(!items.push("b", 300));
        items.finish();
        assert_eq!(items.take(), [report("b", 500, Failed)]);
        assert!(items.take().is_empty());
    }

    #[test]
    fn a_lost_output_releases_later_presses_without_resuming_the_item() {
        let mut items = Items::default();
        items.push("a", 2400);
        items.drain(0);
        let during = Instant::now();
        assert!(items.blocks_capture(during));
        items.push("a", 200);
        items.discard(200, Failed);
        assert!(items.blocks_capture(during));
        let later = Instant::now() + std::time::Duration::from_millis(1);
        assert!(!items.blocks_capture(later));
        assert!(!items.push("a", 100));
        assert!(items.take().is_empty());
        items.finish();
        assert_eq!(items.take(), [report("a", 2400, Failed)]);
        assert!(!items.blocks_capture(later));
    }

    #[test]
    fn a_missing_speaker_reports_immediately_and_mutes_until_the_item_ends() {
        let mut items = Items::default();
        items.push("a", 200);
        items.discard(200, TextOnly);
        assert_eq!(items.take(), [report("a", 0, TextOnly)]);
        assert!(!items.push("a", 100));
        assert!(!items.finish());
        assert!(items.take().is_empty());
        assert!(items.push("b", 100));
    }

    #[test]
    fn an_unplayed_item_still_gets_its_own_correction_after_synthesis() {
        let mut items = Items::default();
        for (name, length) in [("a", 15), ("b", 48_000), ("c", 500)] {
            items.push(name, length);
            items.finish();
        }
        items.discard(24_500, Interrupted);
        assert_eq!(
            items.take(),
            [
                report("a", 15, Completed),
                report("b", 24_000, Interrupted),
                report("c", 0, Interrupted),
            ]
        );
        items.discard(24_500, Interrupted);
        assert!(items.take().is_empty());
    }
}

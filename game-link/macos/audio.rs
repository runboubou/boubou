//! Bounded 24 kHz playback with per-item interruption offsets from the device clock.
use crate::{
    link::{DeliveryStatus, Playback},
    playback::Items,
};
use anyhow::Result;
use std::{ffi::c_void, ptr::NonNull};

unsafe extern "C" {
    fn bou_speaker_new() -> *mut c_void;
    fn bou_speaker_drop(speaker: *mut c_void);
    fn bou_speaker_play(speaker: *mut c_void, pcm: *const i16, len: usize) -> isize;
    fn bou_speaker_pending(speaker: *mut c_void) -> isize;
    fn bou_speaker_clear(speaker: *mut c_void) -> usize;
}

struct Speaker(NonNull<c_void>);

impl Drop for Speaker {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner of a retained native graph.
        unsafe { bou_speaker_drop(self.0.as_ptr()) };
    }
}

#[derive(Default)]
pub(crate) struct Audio {
    speaker: Option<Speaker>,
    items: Items,
}

impl Audio {
    fn pending(&self) -> isize {
        self.speaker.as_ref().map_or(0, |speaker| {
            // SAFETY: the graph is retained by self for the duration of the call.
            unsafe { bou_speaker_pending(speaker.0.as_ptr()) }
        })
    }

    pub(crate) fn blocks_capture(&self, press: std::time::Instant) -> bool {
        self.items.blocks_capture(press)
    }

    pub(crate) fn playing(&self) -> bool {
        self.pending() > 0
    }

    pub(crate) fn full(&self) -> bool {
        self.pending() >= crate::playback::AHEAD as isize
    }

    pub(crate) fn play(&mut self, item: &str, pcm: Vec<i16>) {
        if !self.items.open() {
            if self.pending() < 0 {
                self.clear(DeliveryStatus::Failed, 0);
            }
            if self.speaker.is_none() {
                // SAFETY: ownership of a non-null graph passes to Speaker.
                self.speaker = NonNull::new(unsafe { bou_speaker_new() }).map(Speaker);
            }
        }
        self.schedule(item, &pcm);
    }

    fn schedule(&mut self, item: &str, pcm: &[i16]) {
        let continuing = self.items.open();
        if !self.items.push(item, pcm.len()) {
            return;
        }
        let Some(speaker) = &self.speaker else {
            self.items.discard(pcm.len(), DeliveryStatus::TextOnly);
            return;
        };
        // SAFETY: the graph has copied the samples when this returns.
        let gap = unsafe { bou_speaker_play(speaker.0.as_ptr(), pcm.as_ptr(), pcm.len()) };
        if gap < 0 {
            self.clear(DeliveryStatus::Failed, pcm.len());
        } else if continuing && gap > 0 {
            crate::trace("playback.gap", format_args!("samples={gap}"));
        }
    }

    pub(crate) fn finish(&mut self) {
        self.items.finish();
    }

    fn clear(&mut self, status: DeliveryStatus, rejected: usize) {
        let pending = self.speaker.as_ref().map_or(0, |speaker| {
            // SAFETY: only the owning thread schedules and stops this graph.
            unsafe { bou_speaker_clear(speaker.0.as_ptr()) }
        });
        if status == DeliveryStatus::Failed || self.pending() < 0 {
            self.items.lose_buffers(pending, rejected, status);
            self.speaker = None;
        } else {
            self.items.discard(pending, status);
        }
    }

    pub(crate) fn check(&mut self) -> Result<Vec<Playback>> {
        match usize::try_from(self.pending()) {
            Ok(pending) => {
                self.items.drain(pending);
            }
            Err(_) => self.clear(DeliveryStatus::Failed, 0),
        }
        Ok(self.items.take())
    }

    pub(crate) fn silence(&mut self) -> Result<Vec<Playback>> {
        self.clear(DeliveryStatus::Interrupted, 0);
        self.items.finish();
        Ok(self.items.take())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_without_a_speaker_keeps_its_caption_and_never_starts_midway() {
        let mut audio = Audio::default();
        audio.schedule("a", &[1; 480]);
        audio.play("a", vec![0; 480]);
        assert!(audio.speaker.is_none());
        audio.finish();
        assert!(!audio.playing());
        let reports = audio.check().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, DeliveryStatus::TextOnly);
        assert_eq!(reports[0].samples, 0);
        assert!(audio.silence().unwrap().is_empty());
    }

    #[test]
    fn only_scheduled_buffers_can_overlap_a_press_on_device_loss() {
        use std::time::{Duration, Instant};

        for queued in [0, 24_000] {
            let mut items = Items::default();
            items.push("a", 24_000);
            let press = Instant::now();
            items.lose_buffers(queued, 24_000 - queued, DeliveryStatus::Failed);
            assert_eq!(items.blocks_capture(press), queued > 0);
            assert!(!items.blocks_capture(Instant::now() + Duration::from_millis(1)));
            items.finish();
            let reports = items.take();
            assert_eq!(reports[0].samples, 0);
            assert_eq!(reports[0].status, DeliveryStatus::Failed);
        }
    }

    #[test]
    fn device_loss_preserves_drained_items_and_drops_the_active_tail() {
        let mut audio = Audio::default();
        audio.items.push("a", 12_000);
        audio.finish();
        audio.items.push("b", 24_000);
        audio.clear(DeliveryStatus::Failed, 12_000);
        let whole = audio.check().unwrap();
        assert_eq!(whole.len(), 1);
        assert_eq!(whole[0].status, DeliveryStatus::Completed);
        audio.play("b", vec![0; 480]);
        audio.finish();
        let lost = audio.check().unwrap();
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].item, "b");
        assert_eq!(lost[0].samples, 12_000);
        assert_eq!(lost[0].status, DeliveryStatus::Failed);
        assert!(audio.silence().unwrap().is_empty());
    }
}

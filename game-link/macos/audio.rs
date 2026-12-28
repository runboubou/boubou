//! Bounded 24 kHz playback with per-item interruption offsets from the device clock.
use crate::{DeliveryStatus, gaps::Items};
use anyhow::Result;
use serde_json::Value;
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
    status: Option<DeliveryStatus>,
    discarded: usize,
    replying: bool,
}

impl Audio {
    fn pending(&self) -> isize {
        self.speaker.as_ref().map_or(0, |speaker| {
            // SAFETY: the graph is retained by self for the duration of the call.
            unsafe { bou_speaker_pending(speaker.0.as_ptr()) }
        })
    }

    pub(crate) fn playing(&self) -> bool {
        // Do not advance delivery until check() repairs the unheard suffix.
        self.pending() != 0 || self.discarded != 0
    }

    pub(crate) fn full(&self) -> bool {
        self.pending() >= 2 * 24_000
    }

    pub(crate) fn play(&mut self, pcm: Vec<i16>, item: Option<&str>) {
        if pcm.is_empty() {
            return;
        }
        if !self.replying {
            // The previous graph can disappear after the last poll. Only
            // reopen once the previous reply has no pending corrections.
            if self.pending() < 0 {
                self.lost(0);
            }
            if self.speaker.is_none() && self.discarded == 0 {
                // SAFETY: ownership of a non-null graph passes to Speaker.
                self.speaker = NonNull::new(unsafe { bou_speaker_new() }).map(Speaker);
            }
        }
        self.schedule(&pcm, item);
    }

    fn schedule(&mut self, pcm: &[i16], item: Option<&str>) {
        if !self.replying {
            self.status = Some(if self.speaker.is_some() {
                DeliveryStatus::Completed
            } else {
                DeliveryStatus::TextOnly
            });
        }
        // If no speaker opened, the subtitle is the reply. Never start halfway
        // through it or truncate its text as though playback had been cut.
        if self.status == Some(DeliveryStatus::TextOnly) {
            self.replying = true;
            return;
        }
        if let Some(item) = item {
            self.items.push(item, pcm.len());
        }
        let gap = self.speaker.as_ref().map_or(-1, |speaker| {
            // SAFETY: the graph owns its copy of the samples when this returns.
            unsafe { bou_speaker_play(speaker.0.as_ptr(), pcm.as_ptr(), pcm.len()) }
        });
        if gap < 0 {
            self.lost(pcm.len());
        } else if self.replying && gap > 0 {
            crate::trace("playback.gap", format_args!("samples={gap}"));
        }
        self.replying = true;
    }

    pub(crate) fn finish(&mut self) {
        self.replying = false;
    }

    pub(crate) fn outcome(&mut self) -> DeliveryStatus {
        if self.pending() < 0 {
            self.lost(0);
        }
        self.status.take().unwrap_or(DeliveryStatus::TextOnly)
    }

    fn clear(&mut self) -> usize {
        self.speaker.as_ref().map_or(0, |speaker| {
            // SAFETY: only the owning thread schedules and stops this graph.
            unsafe { bou_speaker_clear(speaker.0.as_ptr()) }
        })
    }

    fn lost(&mut self, rejected: usize) {
        self.discarded += rejected + self.clear();
        if self.discarded != 0 {
            self.status = Some(DeliveryStatus::Failed);
        }
        self.speaker = None;
    }

    /// Device failure must also repair history when the player did not press stop.
    pub(crate) fn check(&mut self) -> Vec<Value> {
        if self.pending() < 0 {
            self.lost(0);
        }
        if self.discarded != 0 && !self.replying {
            std::mem::take(&mut self.items).heard(std::mem::take(&mut self.discarded))
        } else {
            Vec::new()
        }
    }

    pub(crate) fn silence(&mut self) -> Result<Vec<Value>> {
        self.replying = false;
        self.status = None;
        let unheard = self.clear() + std::mem::take(&mut self.discarded);
        if self.pending() < 0 {
            self.speaker = None;
        }
        Ok(std::mem::take(&mut self.items).heard(unheard))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_without_a_speaker_keeps_its_caption_and_never_starts_midway() {
        let mut audio = Audio::default();
        audio.schedule(&[1; 480], Some("a"));
        audio.play(vec![0; 480], Some("a"));
        assert!(audio.speaker.is_none());
        audio.finish();
        assert!(!audio.playing());
        assert!(audio.check().is_empty());
        assert_eq!(audio.outcome(), DeliveryStatus::TextOnly);
        assert!(audio.silence().unwrap().is_empty());
    }

    #[test]
    fn losing_an_idle_device_cannot_undo_a_completed_delivery() {
        let mut audio = Audio {
            status: Some(DeliveryStatus::Completed),
            ..Audio::default()
        };
        audio.lost(0);
        assert_eq!(audio.outcome(), DeliveryStatus::Completed);
        assert!(audio.check().is_empty());
    }

    #[test]
    fn route_loss_discards_the_tail_and_corrects_both_items_once() {
        let mut audio = Audio {
            replying: true,
            ..Audio::default()
        };
        audio.items.push("a", 24_000);
        audio.lost(12_000);
        assert!(audio.check().is_empty());
        audio.play(vec![0; 480], Some("b"));
        audio.finish();
        assert!(audio.playing());
        let heard = audio.check();
        assert!(!audio.playing());
        assert_eq!(heard.len(), 2);
        assert_eq!(heard[0]["audio_end_ms"], 500);
        assert_eq!(heard[1]["audio_end_ms"], 0);
        assert_eq!(audio.outcome(), DeliveryStatus::Failed);
        assert!(audio.silence().unwrap().is_empty());
    }
}

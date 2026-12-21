use anyhow::{Context, Result, ensure};
use std::collections::VecDeque;

/// Mono PCM16 at 16 kHz, captured in 20 ms frames.
pub const FRAME: usize = 320;
pub const START_FRAMES: usize = 5;
pub const MAX_TURN_SAMPLES: usize = 16_000 * 30;
pub const QUIET_FRAMES: usize = 30;
const MAX_PENDING_SAMPLES: usize = 16_000 * 120;

pub enum Segment {
    Start(Vec<i16>),
    Continue(Vec<i16>),
    End(Vec<i16>),
}

#[derive(Default)]
pub struct PendingAudio {
    turns: VecDeque<(u64, Vec<i16>, bool)>,
    samples: usize,
    next_id: u64,
    skipping: bool,
    /// Samples pushed to the newest turn, sent or not.
    newest: usize,
}

impl PendingAudio {
    pub fn clear(&mut self) {
        self.turns.clear();
        self.samples = 0;
        self.skipping = false;
        self.newest = 0;
    }

    /// Reserve room for a whole turn at onset. A slow backend must never truncate a turn.
    pub fn can_start(&self) -> bool {
        self.samples <= MAX_PENDING_SAMPLES - MAX_TURN_SAMPLES
    }

    pub fn push(&mut self, segment: Segment) -> Result<Option<u64>> {
        let (pcm, end) = match segment {
            Segment::Start(pcm) => {
                self.skipping = !self.can_start();
                if !self.skipping {
                    self.next_id += 1;
                    self.turns.push_back((self.next_id, Vec::new(), false));
                    self.newest = 0;
                }
                (pcm, false)
            }
            Segment::Continue(pcm) => (pcm, false),
            Segment::End(pcm) => (pcm, true),
        };
        if self.skipping {
            return Ok(None);
        }
        self.newest += pcm.len();
        // A turn that ends without audio was never spoken: drop it rather than submit silence.
        if end && self.newest == 0 && matches!(self.turns.back(), Some((.., false))) {
            self.turns.pop_back();
            return Ok(None);
        }
        let (id, buffer, complete) = self
            .turns
            .back_mut()
            .context("Audio arrived without a user turn")?;
        self.samples += pcm.len();
        if buffer.is_empty() {
            *buffer = pcm;
        } else {
            buffer.extend(pcm);
        }
        *complete = end;
        Ok(Some(*id))
    }

    pub fn take(&mut self, allow_finish: bool) -> Option<(u64, Vec<i16>, bool)> {
        let (id, buffer, complete) = self.turns.front_mut()?;
        if (*complete && !allow_finish) || (buffer.is_empty() && !*complete) {
            return None;
        }
        let pcm = std::mem::take(buffer);
        let end = *complete;
        let id = *id;
        self.samples -= pcm.len();
        if end {
            self.turns.pop_front();
        }
        Some((id, pcm, end))
    }
}

/// Endpoint 20 ms frames using the audio layer's echo-aware near-end speech indication.
pub struct Voice {
    preroll: VecDeque<Vec<i16>>,
    active: bool,
    /// After submitting at the limit, the same sound must not interrupt its own reply.
    awaiting_pause: bool,
    speech: usize,
    silence: usize,
    frames: usize,
}

impl Voice {
    pub fn new() -> Self {
        Self {
            preroll: VecDeque::new(),
            active: false,
            awaiting_pause: false,
            speech: 0,
            silence: 0,
            frames: 0,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    #[cfg(test)]
    pub fn push(&mut self, samples: Vec<i16>, near_end_speech: bool) -> Result<Option<Segment>> {
        self.push_checked(samples, near_end_speech, |_| 0)
    }

    pub fn push_checked(
        &mut self,
        pcm: Vec<i16>,
        voiced: bool,
        echo_frames: impl FnOnce(&VecDeque<Vec<i16>>) -> usize,
    ) -> Result<Option<Segment>> {
        ensure!(
            pcm.len() == FRAME,
            "Audio capture did not produce a 20 ms frame"
        );
        self.silence = if voiced {
            0
        } else {
            self.silence.saturating_add(1)
        };
        if self.awaiting_pause {
            if self.silence < QUIET_FRAMES {
                return Ok(None);
            }
            self.awaiting_pause = false;
        }
        if !self.active {
            self.preroll.push_back(pcm);
            if self.preroll.len() > 10 {
                self.preroll.pop_front();
            }
            self.speech = if voiced { self.speech + 1 } else { 0 };
            // A false start cancels the reply locally and can also interrupt the runner.
            if self.speech < START_FRAMES {
                return Ok(None);
            }
            let echo = echo_frames(&self.preroll);
            if echo > 0 {
                self.speech -= echo;
                self.preroll.drain(..self.preroll.len() - self.speech);
                return Ok(None);
            }
            self.active = true;
            self.silence = 0;
            self.frames = self.preroll.len();
            return Ok(Some(Segment::Start(
                self.preroll.drain(..).flatten().collect(),
            )));
        }
        self.frames += 1;
        if self.silence >= QUIET_FRAMES || self.frames == MAX_TURN_SAMPLES / FRAME {
            self.awaiting_pause = self.silence < QUIET_FRAMES;
            self.active = false;
            self.speech = 0;
            return Ok(Some(Segment::End(pcm)));
        }
        Ok(Some(Segment::Continue(pcm)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_never_opens_a_turn_and_preroll_stays_bounded() {
        let mut voice = Voice::new();
        for _ in 0..10_000 {
            assert!(voice.push(vec![0; 320], false).unwrap().is_none());
        }
        assert_eq!(voice.preroll.len(), 10);
    }

    #[test]
    fn wrong_frame_size_is_an_explicit_error() {
        assert!(Voice::new().push(vec![0; 441], false).is_err());
    }

    #[test]
    fn rejected_echo_cannot_complete_a_later_short_noise() {
        let mut voice = Voice::new();
        for _ in 0..START_FRAMES {
            let segment = voice.push_checked(vec![9; FRAME], true, |_| START_FRAMES);
            assert!(segment.unwrap().is_none());
        }
        // A fading tail can lose its correlation while the detector still fires.
        for _ in 1..START_FRAMES {
            assert!(voice.push(vec![1; FRAME], true).unwrap().is_none());
        }
        assert!(voice.push(vec![0; FRAME], false).unwrap().is_none());
        assert!(!voice.is_active());
    }

    #[test]
    fn a_pause_after_echo_preserves_the_quiet_lead_in_of_the_next_word() {
        let mut voice = Voice::new();
        for _ in 0..START_FRAMES {
            assert!(
                voice
                    .push_checked(vec![9; FRAME], true, |_| START_FRAMES)
                    .unwrap()
                    .is_none()
            );
        }
        assert!(voice.push(vec![1; FRAME], false).unwrap().is_none());
        for _ in 1..START_FRAMES {
            assert!(voice.push(vec![3; FRAME], true).unwrap().is_none());
        }
        let Some(Segment::Start(pcm)) = voice.push(vec![3; FRAME], true).unwrap() else {
            panic!("the word should open a turn");
        };
        assert_eq!(pcm.len(), (START_FRAMES + 1) * FRAME);
        assert_eq!(&pcm[..FRAME], &[1; FRAME]);
        assert!(pcm[FRAME..].iter().all(|&s| s == 3));
    }

    #[test]
    fn far_end_speech_does_not_start_a_turn_but_near_end_speech_does() {
        let mut voice = Voice::new();
        for _ in 0..200 {
            assert!(voice.push(vec![9000; 320], false).unwrap().is_none());
        }
        for _ in 0..4 {
            assert!(voice.push(vec![1000; 320], true).unwrap().is_none());
        }
        assert!(matches!(
            voice.push(vec![1000; 320], true).unwrap(),
            Some(Segment::Start(_))
        ));
        for _ in 0..29 {
            assert!(matches!(
                voice.push(vec![0; 320], false).unwrap(),
                Some(Segment::Continue(_))
            ));
        }
        assert!(matches!(
            voice.push(vec![0; 320], false).unwrap(),
            Some(Segment::End(_))
        ));
    }

    #[test]
    fn continuous_speech_submits_exactly_thirty_seconds_and_rearms_after_quiet() {
        let mut voice = Voice::new();
        let mut pending = PendingAudio::default();
        for index in 0..MAX_TURN_SAMPLES / FRAME {
            let segment = voice.push(vec![index as i16; FRAME], true).unwrap();
            if let Some(segment) = segment {
                pending.push(segment).unwrap();
            }
        }
        let (id, pcm, finished) = pending.take(!voice.is_active()).unwrap();
        assert_eq!((id, pcm.len(), finished), (1, MAX_TURN_SAMPLES, true));
        for (index, frame) in pcm.as_chunks::<FRAME>().0.iter().enumerate() {
            assert_eq!(frame, &[index as i16; FRAME]);
        }
        for _ in 0..100 {
            assert!(voice.push(vec![9; FRAME], true).unwrap().is_none());
        }
        for _ in 0..QUIET_FRAMES {
            assert!(voice.push(vec![0; FRAME], false).unwrap().is_none());
        }
        for _ in 0..4 {
            assert!(voice.push(vec![2; FRAME], true).unwrap().is_none());
        }
        assert!(matches!(
            voice.push(vec![2; FRAME], true).unwrap(),
            Some(Segment::Start(_))
        ));
    }

    #[test]
    fn pauses_during_cancellation_keep_separate_turn_boundaries() {
        let mut pending = PendingAudio::default();
        pending.push(Segment::Start(vec![1; 320])).unwrap();
        pending.push(Segment::End(vec![2; 320])).unwrap();
        pending.push(Segment::Start(vec![3; 320])).unwrap();
        assert_eq!(
            pending.take(true),
            Some((1, [vec![1; 320], vec![2; 320]].concat(), true))
        );
        assert_eq!(pending.take(false), Some((2, vec![3; 320], false)));
        pending.push(Segment::End(vec![4; 320])).unwrap();
        assert_eq!(pending.take(true), Some((2, vec![4; 320], true)));
        assert_eq!(pending.take(true), None);
    }

    #[test]
    fn delayed_cancellation_waits_for_current_speech_and_preserves_both_turns() {
        let mut pending = PendingAudio::default();
        // A completes while cancellation is still pending; B starts before its acknowledgement.
        pending.push(Segment::Start(vec![1; 320])).unwrap();
        pending.push(Segment::End(vec![2; 320])).unwrap();
        let mut voice = Voice::new();
        for _ in 0..5 {
            if let Some(segment) = voice.push(vec![3; 320], true).unwrap() {
                pending.push(segment).unwrap();
            }
        }
        assert!(voice.is_active());
        // Once cancellation is acknowledged, A must still wait while B is being captured.
        assert_eq!(pending.take(!voice.is_active()), None);
        for _ in 0..30 {
            pending
                .push(voice.push(vec![4; 320], false).unwrap().unwrap())
                .unwrap();
        }
        assert!(!voice.is_active());
        assert_eq!(
            pending.take(!voice.is_active()),
            Some((1, [vec![1; 320], vec![2; 320]].concat(), true))
        );
        assert_eq!(
            pending.take(!voice.is_active()),
            Some((2, [vec![3; 5 * 320], vec![4; 30 * 320]].concat(), true))
        );
        assert_eq!(pending.take(true), None);
    }

    #[test]
    fn a_full_queue_skips_a_whole_turn_even_if_space_opens_midway() {
        let mut pending = PendingAudio::default();
        let full_turns = MAX_PENDING_SAMPLES / MAX_TURN_SAMPLES;
        for id in 1..=full_turns {
            pending
                .push(Segment::Start(vec![id as i16; MAX_TURN_SAMPLES]))
                .unwrap();
            pending.push(Segment::End(vec![])).unwrap();
        }
        assert_eq!(pending.push(Segment::Start(vec![9])).unwrap(), None);
        for id in 1..=full_turns {
            let (turn, pcm, end) = pending.take(true).unwrap();
            assert_eq!((turn, pcm.len(), end), (id as u64, MAX_TURN_SAMPLES, true));
            assert!(pcm.iter().all(|&s| s == id as i16));
        }
        assert_eq!(pending.push(Segment::End(vec![10])).unwrap(), None);
        pending.push(Segment::Start(vec![11])).unwrap();
        pending.push(Segment::End(vec![12])).unwrap();
        assert_eq!(
            pending.take(true),
            Some((full_turns as u64 + 1, vec![11, 12], true))
        );
        assert_eq!(pending.take(true), None);
    }

    #[test]
    fn pause_discards_queued_input_without_reusing_its_identity() {
        let mut pending = PendingAudio::default();
        assert_eq!(pending.push(Segment::Start(vec![1; 320])).unwrap(), Some(1));
        pending.push(Segment::End(vec![2; 320])).unwrap();
        pending.clear();
        assert_eq!(pending.take(true), None);
        assert_eq!(pending.samples, 0);
        assert_eq!(pending.push(Segment::Start(vec![3; 320])).unwrap(), Some(2));
        pending.push(Segment::End(vec![4; 320])).unwrap();
        assert_eq!(
            pending.take(true),
            Some((2, [vec![3; 320], vec![4; 320]].concat(), true))
        );
    }

    #[test]
    fn a_turn_that_ends_without_audio_is_dropped_but_a_streamed_turn_still_ends() {
        let mut pending = PendingAudio::default();
        assert_eq!(pending.push(Segment::Start(vec![1])).unwrap(), Some(1));
        pending.push(Segment::End(vec![2])).unwrap();
        // A tap: the turn opens and ends with no audio.
        assert_eq!(pending.push(Segment::Start(vec![])).unwrap(), Some(2));
        assert_eq!(pending.push(Segment::End(vec![])).unwrap(), None);
        assert_eq!(pending.take(true), Some((1, vec![1, 2], true)));
        assert_eq!(pending.take(true), None);
        // A second end after the tap cannot remove an earlier turn.
        pending.push(Segment::Start(vec![3])).unwrap();
        pending.push(Segment::End(vec![4])).unwrap();
        assert_eq!(pending.push(Segment::End(vec![])).unwrap(), Some(3));
        assert_eq!(pending.take(true), Some((3, vec![3, 4], true)));
        // Audio already sent still lets its turn finish with an empty end.
        pending.push(Segment::Start(vec![5])).unwrap();
        assert_eq!(pending.take(true), Some((4, vec![5], false)));
        assert_eq!(pending.push(Segment::End(vec![])).unwrap(), Some(4));
        assert_eq!(pending.take(true), Some((4, vec![], true)));
        assert_eq!(pending.samples, 0);
    }
}

//! One speculative step on the recognition stage. The session keeps the
//! checkpoint between calls, so the worker is free to serve another client.
use super::*;
use crate::{
    audio::MAX_TURN_SAMPLES,
    protocol::onnx::{ZIP_LEFT, ZIP_STRIDE, ZIP_WINDOW},
};
use std::sync::atomic::AtomicBool;

enum Source {
    Input(String),
    // A recorder can revise the start or end of a held clip on release.
    Clip(String, Vec<i16>),
}

enum Step {
    Ready(Vec<u8>),
    Running(Ticket),
    Stopped,
}

pub(super) struct Preview {
    source: Source,
    cursor: usize,
    step: Step,
    text: String,
    changed: bool,
    visible: bool,
}

impl Preview {
    fn new(source: Source) -> Self {
        Self {
            source,
            cursor: 0,
            step: Step::Ready(Vec::new()),
            text: String::new(),
            changed: false,
            visible: false,
        }
    }

    fn step(&mut self, jobs: &Jobs, samples: &[i16]) {
        let Step::Ready(state) = &mut self.step else {
            return;
        };
        // Feature frames straddle the cursor. Repeat only their left context.
        let pcm = samples[self.cursor.saturating_sub(ZIP_LEFT)..].to_vec();
        let work = Work::Advance {
            pcm,
            state: std::mem::take(state),
            last: false,
        };
        self.cursor += ZIP_STRIDE;
        self.step = jobs.submit(work).map_or(Step::Stopped, Step::Running);
    }

    pub fn owns(&self, id: &Arc<AtomicBool>) -> bool {
        matches!(&self.step, Step::Running(t) if t.owns(id))
    }

    pub fn receive(&mut self, part: ResultPart) {
        // On a busy or failed step leave no checkpoint. The final then
        // takes the ordinary whole-recording path with the same model.
        if let ResultPart::Preview(text, state) = part {
            self.step = Step::Ready(state);
            if matches!(self.source, Source::Input(_)) && self.text != text {
                self.text = text;
                self.changed = true;
            }
        } else {
            self.step = Step::Stopped;
            if let Source::Clip(_, prefix) = &mut self.source {
                *prefix = Vec::new();
            }
        }
    }

    pub fn matches(&self, capture: &Capture) -> bool {
        match &self.source {
            Source::Input(item) => *item == capture.item,
            Source::Clip(id, _) => {
                capture.reply == ReplyMode::Standalone && capture.request.as_ref() == Some(id)
            }
        }
    }

    pub fn finish(self, pcm: &mut Vec<i16>) -> Option<Work> {
        if let Source::Clip(_, prefix) = &self.source
            && !pcm.starts_with(prefix)
        {
            return None;
        }
        let Step::Ready(state) = self.step else {
            return None;
        };
        let mut pcm = std::mem::take(pcm);
        pcm.drain(..self.cursor.saturating_sub(ZIP_LEFT));
        Some(Work::Advance {
            pcm,
            state,
            last: true,
        })
    }
}

impl State {
    pub(super) fn discard_clip(&mut self, request: Option<&String>) {
        self.preview
            .take_if(|p| matches!(&p.source, Source::Clip(id, _) if Some(id) == request));
    }

    fn clip_window(&self) -> Option<usize> {
        if self.settings.input_rate != 16000 || self.speech.is_some() {
            return None;
        }
        self.next_window()
    }

    pub(super) fn advancing(&self) -> bool {
        self.preview
            .as_ref()
            .is_some_and(|p| matches!(p.step, Step::Running(_)))
    }

    fn capturing(&self) -> bool {
        // A queued reply can wait for the speaker while recognition is free.
        self.can_capture(self.waiting.len()) && !self.waiting.iter().any(Input::recognition)
    }

    fn next_window(&self) -> Option<usize> {
        if !self.models.stt.as_ref()?.incremental()
            || self.recognition.is_some()
            || !self.capturing()
        {
            return None;
        }
        let end = match &self.preview {
            Some(p) if matches!(p.step, Step::Ready(_)) => p.cursor + ZIP_WINDOW,
            Some(_) => return None,
            None => ZIP_WINDOW,
        };
        (end <= MAX_TURN_SAMPLES).then_some(end)
    }

    pub(super) fn preview_input(&mut self) {
        if self.settings.detect.is_some() && self.speech.is_none() {
            return;
        }
        let Some(samples) = self
            .next_window()
            .and_then(|n| self.audio.assigned().get(..n))
        else {
            return;
        };
        let item = self.speech.get_or_insert_with(|| self.history.item_id());
        let preview = self
            .preview
            .get_or_insert_with(|| Preview::new(Source::Input(item.clone())));
        if matches!(&preview.source, Source::Input(id) if id == item) {
            preview.step(&self.jobs, samples);
        }
    }

    pub(super) fn interim(&mut self) -> Option<Event> {
        if !self.capturing() {
            return None;
        }
        let p = self.preview.as_mut()?;
        let Source::Input(id) = &p.source else {
            return None;
        };
        if !p.changed || self.speech.as_ref() != Some(id) {
            return None;
        }
        p.changed = false;
        p.visible = true;
        Some(Event {
            request: None,
            kind: Output::Interim {
                item_id: id.clone(),
                text: p.text.clone(),
            },
        })
    }

    pub(super) fn discard_preview(&mut self) {
        if let Some(item_id) = self.speech.take()
            && let Some(p) = self
                .preview
                .take_if(|p| matches!(&p.source, Source::Input(id) if *id == item_id))
            && p.visible
        {
            self.emit(None, Output::Discarded { item_id });
        }
    }
}

impl Session {
    /// Minimum length of a 16 kHz clip worth offering before submission.
    pub fn preview_samples(&self) -> Option<usize> {
        self.0.borrow().clip_window()
    }

    /// Privately advance a future Transcribe request. Only the same ID and
    /// exact audio prefix can reuse this work. No events are emitted.
    pub fn preview_clip(&self, request: &str, pcm: &[i16]) {
        // The recorder can restart even while a step is in flight.
        let s = &mut *self.0.borrow_mut();
        let stale = s.preview.take_if(|p| {
            matches!(&p.source, Source::Clip(id, prefix)
            if id == request && !pcm.starts_with(prefix))
        });
        if stale.is_some() {
            return;
        }
        let Some(samples) = s.clip_window().and_then(|end| pcm.get(..end)) else {
            return;
        };
        let p = s
            .preview
            .get_or_insert_with(|| Preview::new(Source::Clip(request.into(), Vec::new())));
        if let Source::Clip(id, prefix) = &mut p.source
            && id == request
        {
            prefix.extend_from_slice(&samples[prefix.len()..]);
            p.step(&s.jobs, samples);
        }
    }

    /// Drop unsubmitted work if the recording was abandoned.
    pub fn discard_clip_preview(&self) {
        let s = &mut *self.0.borrow_mut();
        s.preview.take_if(|p| {
            let Source::Clip(id, _) = &p.source else {
                return false;
            };
            !s.waiting.iter().any(|i| {
                matches!(i, Input::Request(r)
                if r.id.as_ref() == Some(id) && matches!(r.command, Command::Transcribe(_)))
            })
        });
    }
}

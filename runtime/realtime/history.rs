use super::*;
use std::collections::HashMap;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default)]
pub(super) struct History {
    pub items: Vec<Entry>,
    pub turn: u64,
    pub unanswered: Option<u64>,
    // A correction can cancel an answer before it has a playback item.
    pub paused_before_output: Option<u64>,
    // A player can still report an offset after the reply's terminal.
    // Speech-only sessions need these sources but retain no dialogue items.
    pub playback: HashMap<String, Playback>,
}

pub(super) struct Entry {
    pub item: Item,
    pub turn: u64,
    // Reserve the entire original transcript even after a correction.
    pub bytes: usize,
    stopped: bool,
}

impl History {
    pub fn item_id(&self) -> String {
        loop {
            let candidate = id("item");
            if !self.contains(&candidate) {
                return candidate;
            }
        }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.items.iter().any(|entry| entry.item.id == id) || self.playback.contains_key(id)
    }

    // Keep a question and its answers together through tool continuations.
    // A standalone event has no question to protect.
    pub fn answer_turn(&self) -> u64 {
        if self
            .items
            .iter()
            .rev()
            .take_while(|e| e.turn == self.turn)
            .any(|e| e.item.is_user())
        {
            self.turn
        } else {
            self.turn + 1
        }
    }

    pub fn answered(&mut self, turn: u64, has_calls: bool) {
        if self.unanswered == Some(turn) {
            self.unanswered = None;
        }
        // A later event can evict a finished turn. A new question may
        // already have arrived while its predecessor was speaking.
        if !has_calls && self.turn == turn {
            self.turn += 1;
        }
    }

    pub fn queued_until(&self) -> Option<Instant> {
        self.playback.values().filter_map(|p| p.until).max()
    }

    pub fn fits(&self, skip: usize, bytes: usize) -> bool {
        let cost: usize = self.items[skip..]
            .iter()
            .map(|entry| entry.bytes + self.playback.get(&entry.item.id).map_or(0, Playback::bytes))
            .sum();
        cost + bytes <= crate::generation::MAX_PROMPT
    }

    pub fn clear_pause(&mut self) {
        self.paused_before_output = None;
        for p in self.playback.values_mut() {
            p.paused = false;
        }
    }

    pub fn insert(&mut self, item: Item, turn: u64, bytes: usize) {
        self.turn = self.turn.max(turn);
        if item.is_user() {
            self.unanswered = Some(turn);
            self.clear_pause();
        }
        // Non-interrupting recognition can finish before the prior answer.
        let at = self.items.partition_point(|i| i.turn <= turn);
        self.items.insert(
            at,
            Entry {
                item,
                turn,
                bytes,
                stopped: false,
            },
        );
    }

    pub fn remove(&mut self, at: usize) -> String {
        let entry = self.items.remove(at);
        self.playback.remove(&entry.item.id);
        if entry.item.is_user() && self.unanswered == Some(entry.turn) {
            self.unanswered = None;
        }
        entry.item.id
    }

    pub fn drain(&mut self, skip: usize) -> Vec<String> {
        self.items
            .drain(..skip)
            .map(|entry| {
                self.playback.remove(&entry.item.id);
                if entry.item.is_user() && self.unanswered == Some(entry.turn) {
                    self.unanswered = None;
                }
                entry.item.id
            })
            .collect()
    }

    pub fn stop_request(&mut self, turn: u64) -> bool {
        let Some(request) = self
            .items
            .iter_mut()
            .find(|i| i.turn == turn && i.item.is_user())
        else {
            return false;
        };
        !std::mem::replace(&mut request.stopped, true)
    }

    pub fn messages(
        &self,
        skip: usize,
        context: &[Item],
        extra: Option<&Item>,
        stop_note: Option<&str>,
    ) -> Option<Vec<Value>> {
        let mut messages = Vec::new();
        let mut stopped = false;
        // A settings change can repeat one long note across many old turns.
        // Bound copies before the worker checks the exact encoded prompt.
        let mut room = crate::generation::MAX_PROMPT;
        let mut marker = |note: &str| {
            room = room.checked_sub(note.len())?;
            Some(json!({"role":"user","content":note}))
        };
        for entry in &self.items[skip..] {
            if stopped
                && entry.item.is_user()
                && let Some(note) = stop_note
            {
                messages.push(marker(note)?);
            }
            entry.item.render(&mut messages);
            // Only dialogue can answer a question. A saved lookup and
            // temporary observations must not hide an unheard request.
            if !entry.item.text().is_empty() {
                stopped = entry.stopped;
            }
        }
        if stopped
            && extra.is_some_and(Item::is_user)
            && let Some(note) = stop_note
        {
            messages.push(marker(note)?);
        }
        for item in context.iter().chain(extra) {
            item.render(&mut messages);
        }
        Some(messages)
    }

    // Do not trim the question an operation is bound to, any part of its
    // answer, or audio for which the player still owes a final position.
    pub fn trim_to(&self, from: usize, protected: Option<u64>) -> Option<usize> {
        let turn = self.items.get(from)?.turn;
        if Some(turn) == protected {
            return None;
        }
        let end = self.items.partition_point(|i| i.turn <= turn);
        (!self.items[from..end].iter().any(|entry| {
            self.playback
                .get(&entry.item.id)
                .is_some_and(Playback::pending)
        }))
        .then_some(end)
    }

    pub fn stop_audio(&mut self, now: Instant, stopped: bool) -> bool {
        let mut changed = false;
        let mut mark = Vec::new();
        if stopped {
            mark.extend(self.paused_before_output.take());
        }
        for entry in &mut self.items {
            let Some(playback) = self.playback.get_mut(&entry.item.id) else {
                continue;
            };
            if playback.until.is_some_and(|t| t > now) {
                let prefix = playback.heard(playback.elapsed(now));
                playback.prefix = prefix.len();
                changed |= entry.item.set_transcript(prefix);
            }
        }
        // An announced reply can be paused before its first sample, when
        // there is no dialogue item yet. It still owns the original target.
        for playback in self.playback.values_mut() {
            let pending = playback.until.take().is_some_and(|end| end > now)
                || playback.queued
                || playback.paused;
            playback.explicit_stop |= stopped && pending;
            if stopped
                && pending
                && playback.prefix == 0
                && let Some(target) = playback.target
            {
                mark.push(target);
            }
            playback.paused = pending && !stopped;
        }
        for turn in mark {
            changed |= self.stop_request(turn);
        }
        changed
    }

    pub fn truncate(
        &mut self,
        item_id: &str,
        heard: Heard,
        stopped: bool,
    ) -> Option<(bool, String, u64, bool)> {
        let source = self.playback.get_mut(item_id)?;
        if source.samples == 0 && !matches!(heard, Heard::Samples(0) | Heard::Millis(0)) {
            return None;
        }
        let captions = matches!(heard, Heard::TextOnly);
        let (text, ms) = if captions {
            let text = if source.completed {
                source.sentences.iter().map(|(s, _)| s.as_str()).collect()
            } else {
                String::new()
            };
            (text, 0)
        } else {
            let (frames, ms) = source.offset(heard)?;
            (source.heard(frames), ms)
        };
        source.until = None;
        source.paused = false;
        source.queued = false;
        source.explicit_stop |= stopped;
        let target = source.target;
        let private = source.private;
        // A speech-only session has no dialogue copy. Its correction is
        // still stale when the prefix of this same source gets shorter.
        let mut changed = source.prefix != text.len();
        source.prefix = text.len();
        if let Some(entry) = self.items.iter_mut().find(|i| i.item.id == item_id) {
            changed = entry.item.set_transcript(text.clone());
        }
        if !captions
            && source.explicit_stop
            && text.is_empty()
            && let Some(turn) = target
        {
            changed |= self.stop_request(turn);
        }
        if matches!(heard, Heard::Samples(_) | Heard::TextOnly) {
            self.playback.remove(item_id);
        }
        Some((changed && !private, text, ms, private))
    }
}

pub(super) struct Playback {
    pub rate: u32,
    pub until: Option<Instant>,
    pub paused: bool,
    pub explicit_stop: bool,
    pub target: Option<u64>,
    pub queued: bool,
    pub completed: bool,
    pub private: bool,
    pub prefix: usize,
    // A player can drain a passage before the converter releases its tail.
    // Keep this one exact (frame, text byte) pair across later corrections.
    pub drained: Option<(usize, usize)>,
    pub samples: usize,
    pub sentences: Vec<(String, usize)>,
}

impl Playback {
    pub fn new(rate: u32) -> Self {
        Self {
            rate,
            until: None,
            paused: false,
            explicit_stop: false,
            target: None,
            queued: false,
            completed: false,
            private: false,
            prefix: 0,
            drained: None,
            samples: 0,
            sentences: Vec::new(),
        }
    }

    pub fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self
                .sentences
                .iter()
                .map(|s| std::mem::size_of_val(s) + s.0.len())
                .sum::<usize>()
    }

    pub fn pending(&self) -> bool {
        self.queued || self.until.is_some_and(|t| t > Instant::now())
    }

    pub fn append(&mut self, start: Instant, samples: usize) {
        self.samples += samples;
        let end = start + Duration::from_secs_f64(samples as f64 / self.rate as f64);
        self.until = Some(end);
    }

    pub fn elapsed(&self, now: Instant) -> usize {
        let remaining = self.until.map_or(0, |end| {
            (end.saturating_duration_since(now).as_secs_f64() * self.rate as f64).ceil() as usize
        });
        self.samples.saturating_sub(remaining)
    }

    pub fn offset(&self, heard: Heard) -> Option<(usize, u64)> {
        let rate = u64::from(self.rate);
        if let (Heard::Millis(ms), Some((n, _))) = (heard, self.drained)
            && ms == (n as u64 * 1000).div_ceil(rate)
        {
            return Some((n, ms));
        }
        let requested = match heard {
            Heard::Samples(n) => n,
            Heard::Millis(ms) => ms.saturating_mul(rate) / 1000,
            _ => return None,
        };
        let frames = requested.min(self.samples as u64);
        let ms = if frames == self.samples as u64 {
            (frames * 1000).div_ceil(rate)
        } else {
            frames * 1000 / rate
        };
        Some((frames as usize, ms))
    }

    pub fn passage_start(&self) -> usize {
        self.sentences.iter().rev().nth(1).map_or(0, |s| s.1)
    }

    /// A cancelled synthesis has no final sample count. Bound the speaking
    /// rate in both characters and words for compact scripts.
    pub fn unfinished(&mut self) {
        let before = self.passage_start();
        if let Some((text, end)) = self.sentences.last_mut() {
            let rate = self.rate as usize;
            let estimate =
                (text.chars().count() * rate / 13).max(text.unicode_words().count() * rate / 4);
            *end = (self.samples + 1).max(before + estimate);
        }
    }

    /// Estimate a whole-word boundary inside the last audible sentence.
    pub fn heard(&self, frames: usize) -> String {
        let heard = frames.min(self.samples);
        let source = || {
            self.sentences
                .iter()
                .map(|(s, _)| s.as_str())
                .collect::<String>()
        };
        if let Some((drain, bytes)) = self.drained
            && heard == drain
        {
            return source()[..bytes].trim().to_owned();
        }
        if self.completed && heard == self.samples {
            return source();
        }
        let mut out = String::new();
        let mut start = 0;
        for (sentence, end) in &self.sentences {
            if heard <= start {
                break;
            }
            if heard >= *end {
                out.push_str(sentence);
            } else {
                let mut left = sentence.chars().count() * (heard - start) / (*end - start);
                for part in sentence.split_word_bounds() {
                    let Some(remaining) = left.checked_sub(part.chars().count()) else {
                        break;
                    };
                    out.push_str(part);
                    left = remaining;
                }
                break;
            }
            start = *end;
        }
        out.trim().into()
    }
}

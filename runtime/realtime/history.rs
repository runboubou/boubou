use super::*;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default)]
pub(super) struct History {
    pub items: Vec<Item>,
    pub turn: u64,
    // An announced item cancelled before its first frame has no transcript to store.
    pub unplayed: Option<String>,
}

pub(super) struct Item {
    pub id: String,
    pub turn: u64,
    pub value: Value,
    // A later playback correction can restore a truncated transcript.
    pub bytes: usize,
    // A Game Link insertion is tentative until the app commits the turn.
    pub trim_before: u64,
    pub playback: Option<Playback>,
    pub stopped: bool,
}

impl Item {
    pub fn new(value: Value, turn: u64) -> Self {
        Self {
            id: value["id"].as_str().unwrap().to_owned(),
            turn,
            bytes: Self::cost(&value),
            value,
            trim_before: 0,
            playback: None,
            stopped: false,
        }
    }

    pub fn cost(value: &Value) -> usize {
        // Keep room for a compact result even if other inputs arrive first.
        // Include the Game Link epoch, two u64 IDs and an escaped status with a short reason.
        const RECEIPT: usize = 256;
        let bytes = value.to_string().len();
        match value["type"].as_str() {
            Some("function_call") => bytes + RECEIPT,
            Some("function_call_output") => bytes.saturating_sub(RECEIPT),
            _ => bytes,
        }
    }
}

pub(super) fn text(value: &Value) -> &str {
    let part = &value["content"][0];
    part["text"]
        .as_str()
        .or_else(|| part["transcript"].as_str())
        .unwrap_or("")
}

impl History {
    pub fn staged_trim(&self) -> usize {
        let Some(last) = self.items.last().filter(|item| item.turn == self.turn) else {
            return 0;
        };
        self.items.partition_point(|i| i.turn < last.trim_before)
    }

    pub fn commit_script(&mut self) {
        self.items.drain(..self.staged_trim());
        self.turn += 1;
    }

    pub fn item_id(&self) -> String {
        loop {
            let candidate = id("item");
            if !self.contains(&candidate) {
                return candidate;
            }
        }
    }

    pub fn contains(&self, id: &str) -> bool {
        self.items.iter().any(|item| item.id == id)
    }

    // Manual audio may be committed indefinitely without requesting a
    // reply. Count the whole item, including fields outside the template.
    pub fn fits(&self, skip: usize, bytes: usize) -> bool {
        self.items[skip..].iter().map(|i| i.bytes).sum::<usize>() + bytes
            <= crate::generation::MAX_PROMPT
    }

    pub fn insert(&mut self, mut item: Item) {
        self.unplayed.take_if(|id| *id == item.id);
        // Non-interrupting speech can finish recognition before the
        // previous reply. Keep that reply beside its original input.
        let at = self.items.partition_point(|i| i.turn <= item.turn);
        // A new question ends the previous pause, even when both inputs
        // belong to the same turn. Still queued audio remains interruptible.
        if item.value["role"] == "user" {
            for p in self.items.iter_mut().filter_map(|i| i.playback.as_mut()) {
                p.paused = false;
            }
        } else if let Some(p) = &mut item.playback
            && self.items[at..].iter().any(|i| i.value["role"] == "user")
        {
            p.paused = false;
        }
        self.items.insert(at, item);
    }

    pub fn pending(&self, call: &Value) -> Option<u64> {
        let mut calls = self
            .items
            .iter()
            .filter(|i| i.value["type"] != "message" && i.value["call_id"] == *call);
        let first = calls.next()?;
        (first.value["type"] == "function_call" && calls.next().is_none()).then_some(first.turn)
    }

    pub fn stop_request(&mut self, turn: u64) {
        if let Some(request) = self
            .items
            .iter_mut()
            .rev()
            // A direct retry has its own response turn but no new question.
            .find(|i| i.turn <= turn && i.value["role"] == "user")
        {
            request.stopped = true;
        }
    }

    pub fn messages(&self, skip: usize, extra: Option<&Item>) -> Vec<Value> {
        let mut messages: Vec<Value> = Vec::new();
        let mut assistant_turn = None;
        let mut stopped = false;
        for item in self.items[skip..].iter().chain(extra) {
            let v = &item.value;
            match v["type"].as_str() {
                Some("function_call") => {
                    let call = json!({"type":"function","id":v["call_id"],"function":{"name":v["name"],"arguments":v["arguments"]}});
                    if assistant_turn != Some(item.turn) {
                        messages.push(json!({"role":"assistant","content":""}));
                    }
                    let calls = &mut messages.last_mut().unwrap()["tool_calls"];
                    if calls.is_null() {
                        *calls = json!([]);
                    }
                    calls.as_array_mut().unwrap().push(call);
                }
                Some("function_call_output") => messages
                    .push(json!({"role":"tool","tool_call_id":v["call_id"],"content":v["output"]})),
                _ if !text(v).is_empty() => {
                    // Only a new question needs this note. A retry, a heard
                    // prefix or a tool call already resolves the ambiguity.
                    if stopped && v["role"] == "user" {
                        messages.push(json!({"role":"user","content":"[The user cancelled this request before hearing a reply.]"}));
                    }
                    messages.push(json!({"role":v["role"],"content":text(v)}));
                }
                _ => continue,
            }
            if v["role"] != "system" {
                stopped = item.stopped;
            }
            assistant_turn =
                (messages.last().is_some_and(|m| m["role"] == "assistant")).then_some(item.turn);
        }
        messages
    }

    /// Only complete old turns may leave, and a call stays with its result.
    pub fn trim_to(&self, from: usize) -> Option<usize> {
        let turn = self.items.get(from)?.turn;
        if turn == self.turn {
            return None;
        }
        let end = self.items.partition_point(|i| i.turn <= turn);
        let outstanding = self.items[from..end].iter().any(|i| {
            i.value["type"] == "function_call" && self.pending(&i.value["call_id"]).is_some()
        });
        (!outstanding).then_some(end)
    }

    /// A late client position still takes precedence over this estimate.
    pub fn stop_audio(&mut self, now: Instant, stopped: bool) -> bool {
        let mut changed = false;
        let mut unheard = false;
        // Match each queued answer to its preceding question. Newer inputs
        // and system messages may already be in history when the player stops.
        for item in self.items.iter_mut().rev() {
            if let Some(playback) = &mut item.playback {
                if playback.until.is_some_and(|t| t > now) {
                    let heard = playback.heard(playback.elapsed(now));
                    let transcript = &mut item.value["content"][0]["transcript"];
                    changed |= *transcript != heard;
                    *transcript = heard.into();
                }
                // A pause can become a deliberate stop until the next question
                // or a client position settles which audio was interrupted.
                let pending = playback.until.is_some() || playback.paused;
                let deliberate = stopped && pending;
                playback.explicit_stop |= deliberate;
                unheard = (unheard || deliberate) && text(&item.value).is_empty();
                playback.paused = pending && !stopped;
                playback.until = None;
            } else if unheard && item.value["role"] == "user" {
                changed |= !item.stopped;
                item.stopped = true;
                unheard = false;
            } else if !matches!(item.value["role"].as_str(), Some("user" | "system")) {
                unheard = false;
            }
        }
        changed
    }

    pub fn truncate(
        &mut self,
        id: &str,
        ms: u64,
        queued_until: &mut Instant,
        stopped: bool,
    ) -> Option<bool> {
        if ms == 0 && self.unplayed.as_deref() == Some(id) {
            return Some(false);
        }
        let latest = self.items.last().is_some_and(|item| item.id == id);
        let item = self.items.iter_mut().find(|item| item.id == id)?;
        let playback = item.playback.as_mut()?;
        let until = playback.until.take();
        if until == Some(*queued_until) {
            *queued_until = Instant::now();
        }
        playback.paused = false;
        let heard = playback.heard(ms);
        let transcript = &mut item.value["content"][0]["transcript"];
        let changed = *transcript != heard;
        let unplayed = heard.is_empty();
        *transcript = heard.into();
        // A deliberate stop belongs to this item even if a new input
        // arrived before its offset. Infer a stop only for the latest reply.
        if unplayed && (playback.explicit_stop || (latest && stopped && until.is_some())) {
            let turn = item.turn;
            self.stop_request(turn);
        }
        Some(changed)
    }
}

/// Sentence boundaries are measured in samples. Estimate the position
/// inside one sentence conservatively, stopping at a whole word.
pub(super) struct Playback {
    pub rate: u32,
    pub until: Option<Instant>,
    pub paused: bool,
    explicit_stop: bool,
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
            samples: 0,
            sentences: Vec::new(),
        }
    }

    pub fn queued(&mut self, start: Instant, samples: usize) -> Instant {
        self.samples += samples;
        let end = start + Duration::from_secs_f64(samples as f64 / self.rate as f64);
        self.until = Some(end);
        end
    }

    pub fn elapsed(&self, now: Instant) -> u64 {
        let sent = self.samples as u64 * 1000 / u64::from(self.rate);
        let remaining = self.until.map_or(0, |end| {
            end.saturating_duration_since(now).as_millis() as u64
        });
        sent.saturating_sub(remaining)
    }

    /// A cancelled synthesis has no final sample count. Bound the speaking
    /// rate in both characters and words so compact scripts do not inherit
    /// the timing of an English sentence of the same length.
    pub fn unfinished(&mut self) {
        let before = self.sentences.iter().rev().nth(1).map_or(0, |s| s.1);
        if let Some((text, end)) = self.sentences.last_mut() {
            let rate = self.rate as usize;
            let estimate =
                (text.chars().count() * rate / 13).max(text.unicode_words().count() * rate / 4);
            *end = (self.samples + 1).max(before + estimate);
        }
    }

    pub fn heard(&self, ms: u64) -> String {
        let heard = (ms.saturating_mul(u64::from(self.rate)) / 1000).min(self.samples as u64);
        let mut out = String::new();
        let mut start = 0;
        for (sentence, end) in &self.sentences {
            if heard <= start as u64 {
                break;
            }
            if heard >= *end as u64 {
                out.push_str(sentence);
            } else {
                let mut left = sentence.chars().count() * (heard as usize - start) / (*end - start);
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

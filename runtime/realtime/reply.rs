//! A response may generate more text while the current sentence plays.
//! Only the session can publish a terminal event or actionable calls.
use super::*;
use audio::Downsample;
use history::Playback;
use std::sync::{Arc, atomic::AtomicBool};

pub(super) struct Reply {
    pub id: String,
    pub item: String,
    pub settings: Settings,
    metadata: Value,
    pub uses_history: bool,
    pub turn: Option<u64>,
    generation: Option<Ticket>,
    synthesis: Option<Ticket>,
    finish: Option<Finish>,
    leading: String,
    text: String,
    // Text bytes handed to the speech worker or the text-only reader.
    pub sent: usize,
    boundary: Sentence,
    playback: Playback,
    convert: Downsample,
    pub heard: Option<u64>,
}

impl Reply {
    fn new(item: String, settings: Settings, metadata: Value, turn: Option<u64>) -> Self {
        Self {
            id: id("resp"),
            item,
            uses_history: turn.is_some(),
            metadata,
            turn,
            generation: None,
            synthesis: None,
            finish: None,
            leading: String::new(),
            text: String::new(),
            sent: 0,
            boundary: Sentence::default(),
            playback: Playback::new(settings.output_rate),
            settings,
            convert: Downsample::default(),
            heard: None,
        }
    }

    pub fn owns(&self, id: &Arc<AtomicBool>) -> bool {
        self.generation
            .iter()
            .chain(&self.synthesis)
            .any(|t| t.owns(id))
    }

    fn response(&self, status: &str, conversation: &str) -> Value {
        json!({"object":"realtime.response","id":self.id,"status":status,"output":[],
            "conversation_id":self.turn.map(|_| conversation),"metadata":self.metadata,
            "output_modalities":[if self.settings.audio{"audio"}else{"text"}]})
    }

    fn part(&self, kind: &str) -> Value {
        json!({"type":format!("response.{kind}"),"response_id":self.id,"item_id":self.item,
            "output_index":0,"content_index":0})
    }

    fn message(&self, status: &str) -> Value {
        let mut value = json!({"type":"message","id":self.item,"role":"assistant","status":status,"content":[]});
        if status != "in_progress" {
            value["content"] = if self.settings.audio {
                json!([{"type":"output_audio","transcript":self.text}])
            } else {
                json!([{"type":"output_text","text":self.text}])
            };
        }
        value
    }

    fn stage(&mut self, jobs: &Jobs) -> Result<()> {
        while self.settings.audio && self.synthesis.is_none() {
            let remaining = &self.text[self.sent..];
            let Some(len) = self.boundary.next(remaining, self.finish.is_some()) else {
                return Ok(());
            };
            self.boundary = Sentence::default();
            let sentence = &remaining[..len];
            self.sent += len;
            if !sentence.contains(char::is_alphanumeric) {
                if let Some((spoken, _)) = self.playback.sentences.last_mut() {
                    spoken.push_str(sentence);
                }
            } else {
                self.synthesis = Some(jobs.submit(Work::Speak(
                    self.settings.voice.context("Missing voice")?,
                    self.settings.reply_language.map(|(code, _)| code),
                    sentence.trim().into(),
                ))?);
                self.playback.sentences.push((sentence.into(), 0));
            }
        }
        Ok(())
    }
}

#[path = "../../engines/sentence.rs"]
mod sentence;

// A delta can end just before the whitespace that completes a sentence.
// Keep that last character for the next scan, even across UTF-8 boundaries.
#[derive(Default)]
struct Sentence {
    bytes: usize,
    chars: usize,
}

impl Sentence {
    fn next(&mut self, text: &str, done: bool) -> Option<usize> {
        let mut rest = text[self.bytes..].chars().peekable();
        while let Some(c) = rest.next() {
            let end = self.bytes + c.len_utf8();
            if let Some(next) = rest.peek()
                && (matches!(c, '\n' | '。' | '！' | '？')
                    || next.is_whitespace() && sentence::ends_sentence(&text[..end]))
                && !text[..self.bytes].trim().is_empty()
            {
                return Some(end);
            }
            if self.chars + 1 == crate::models::MAX_INPUT_CHARS {
                return Some(
                    text[..end]
                        .rmatch_indices(char::is_whitespace)
                        .next()
                        .map_or(end, |(i, space)| i + space.len()),
                );
            }
            if rest.peek().is_none() {
                break;
            }
            self.bytes = end;
            self.chars += 1;
        }
        (done && !text.is_empty()).then_some(text.len())
    }
}

impl State {
    pub(super) fn generate(
        &mut self,
        settings: Settings,
        prompt: Prompt,
        options: &Value,
    ) -> Result<()> {
        let mut reply = Reply::new(
            self.history.item_id(),
            settings,
            options["metadata"].clone(),
            (options["conversation"] != "none").then_some(self.history.turn),
        );
        reply.uses_history = uses_history(options);
        reply.generation = Some(self.jobs.submit(Work::Generate(prompt))?);
        if reply.turn.is_some() {
            self.history.turn += 1;
        }
        self.created(&reply);
        self.reply = Some(reply);
        Ok(())
    }

    pub(super) fn begin_line(&mut self, text: &str, event: &Value) -> Result<()> {
        let mut reply = Reply::new(
            self.history.item_id(),
            // Reading a supplied line does not generate a reply or choose
            // tools. A text-only language constrains the LLM alone.
            Settings {
                voice: self.settings.voice,
                output_rate: self.settings.output_rate,
                reply_language: self.settings.reply_language.filter(|_| self.settings.audio),
                ..Settings::new(self.models, self.mode)
            },
            json!({"boubou_request":event["event_id"]}),
            None,
        );
        // The game can end a turn by supplying its own line instead of
        // generating one. Previous input can now leave as a complete turn.
        self.history.commit_script();
        self.created(&reply);
        self.delta(&mut reply, text);
        reply.finish = Some(Finish::Stop);
        reply.sent = text.len();
        reply.playback.sentences.push((text.into(), 0));
        reply.synthesis = Some(self.jobs.submit(Work::Speak(
            reply.settings.voice.context("Missing voice")?,
            reply.settings.reply_language.map(|(code, _)| code),
            text.into(),
        ))?);
        self.reply = Some(reply);
        Ok(())
    }

    fn created(&mut self, r: &Reply) {
        self.emit(json!({"type":"response.created","response":r.response("in_progress",&self.id)}));
    }

    fn delta(&mut self, r: &mut Reply, delta: &str) {
        if delta.is_empty() || (r.text.is_empty() && delta.trim().is_empty()) {
            return;
        }
        if r.text.is_empty() {
            self.emit(
                json!({"type":"response.output_item.added","response_id":r.id,
                "output_index":0,"item":r.message("in_progress")}),
            );
            let mut part = r.part("content_part.added");
            part["part"] = if r.settings.audio {
                json!({"type":"audio"})
            } else {
                json!({"type":"text","text":""})
            };
            self.emit(part);
        }
        r.text.push_str(delta);
        let mut event = r.part(if r.settings.audio {
            "output_audio_transcript.delta"
        } else {
            "output_text.delta"
        });
        event["delta"] = delta.into();
        self.emit(event);
    }

    fn audio_delta(&mut self, r: &mut Reply, samples: Vec<i16>) {
        if samples.is_empty() {
            return;
        }
        self.queued_until = r
            .playback
            .queued(self.queued_until.max(Instant::now()), samples.len());
        self.emit(r.part("output_audio.delta"));
        self.events.back_mut().unwrap().pcm = Some(samples);
    }

    pub(super) fn progress(&mut self, mut r: Reply, part: ResultPart) -> Result<()> {
        match part {
            ResultPart::Text(delta) => {
                // Wait for a speakable word before opening an audio item.
                // A symbol followed by a tool call needs only the call.
                if r.settings.audio && r.text.is_empty() && !delta.contains(char::is_alphanumeric) {
                    r.leading.push_str(&delta);
                } else {
                    if !r.leading.is_empty() {
                        let prefix = std::mem::take(&mut r.leading);
                        self.delta(&mut r, &prefix);
                    }
                    self.delta(&mut r, &delta);
                }
            }
            ResultPart::Finished(finish) => {
                r.generation = None;
                let finish = finish.resolve(&r.settings.tools, &r.settings.choice);
                if matches!(finish, Finish::Cancelled | Finish::Invalid)
                    || matches!(finish, Finish::Stop) && r.text.trim().is_empty()
                {
                    self.finish(r, "failed", vec![]);
                    return Ok(());
                }
                r.finish = Some(finish);
            }
            ResultPart::Pcm(pcm) => {
                let converted = r.convert.push(pcm, r.settings.output_rate == 16000);
                self.audio_delta(&mut r, converted);
            }
            ResultPart::Spoken => {
                r.synthesis = None;
                r.playback.sentences.last_mut().unwrap().1 = r.playback.samples;
            }
            ResultPart::Capacity => {
                self.finish(r, "insufficient_capacity", vec![]);
                return Ok(());
            }
            _ => {
                self.finish(r, "failed", vec![]);
                return Ok(());
            }
        }
        r.stage(&self.jobs)?;
        if r.synthesis.is_none()
            && let Some(finish) = r.finish.take()
        {
            let tail = r.convert.finish();
            self.audio_delta(&mut r, tail);
            if let Some(last) = r.playback.sentences.last_mut() {
                last.1 = r.playback.samples;
            }
            match finish {
                Finish::Length => self.finish(r, "incomplete", vec![]),
                _ if r.settings.audio && !r.text.is_empty() && r.playback.samples == 0 => {
                    self.finish(r, "failed", vec![])
                }
                Finish::Calls(calls) => self.finish(r, "completed", calls),
                Finish::Stop => self.finish(r, "completed", vec![]),
                _ => unreachable!("rejected before synthesis"),
            }
        } else {
            self.reply = Some(r);
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, mut r: Reply, reason: &str, calls: Vec<Value>) {
        let mut calls: Vec<_> = calls
            .into_iter()
            .map(|call| {
                let f = &call["function"];
                json!({"type":"function_call","id":self.history.item_id(),"call_id":id("call"),
                "status":"completed","name":f["name"],"arguments":f["arguments"]})
            })
            .collect();
        // Explicit response.input can bypass the dialogue during generation.
        // Admit the entire output before announcing even the first proposal.
        let message_bytes = if r.text.is_empty() {
            0
        } else {
            Item::cost(&r.message("completed"))
        };
        let call_bytes = calls.iter().map(Item::cost).sum::<usize>();
        let fits = if r.turn.is_some() {
            reason == "incomplete"
                || (reason != "completed" && !r.settings.audio)
                || self.admit_history(message_bytes + call_bytes, r.turn)
        } else {
            self.isolated.values().sum::<usize>() + call_bytes <= crate::generation::MAX_PROMPT
        };
        let reason = if fits || reason != "completed" {
            reason
        } else {
            calls.clear();
            "input_too_long"
        };
        let status = match reason {
            "insufficient_capacity" | "input_too_long" => "failed",
            other => other,
        };
        let mut response = r.response(status, &self.id);
        response["status_details"] = match reason {
            "input_too_long" => json!({"type":"failed","error":{"type":"invalid_request_error",
                "code":reason,"message":"The conversation is full."}}),
            "insufficient_capacity" => json!({"type":"failed","error":{"type":"server_error",
                "code":reason,"message":"Not enough memory for the selected models."}}),
            "incomplete" => json!({"type":"incomplete","reason":"max_output_tokens"}),
            "failed" => {
                json!({"type":"failed","error":{"type":"inference_failed","message":"The selected model could not complete this response."}})
            }
            "cancelled" => json!({"type":"cancelled","reason":"client_cancelled"}),
            _ => Value::Null,
        };
        let stopped = matches!(status, "cancelled" | "failed");
        let mut output = Vec::new();
        if !r.text.is_empty() {
            if r.settings.audio {
                if r.synthesis.is_some() {
                    r.playback.unfinished();
                }
                if stopped || r.heard.is_some() {
                    r.playback.paused =
                        reason == "cancelled" && r.heard.is_none() && r.uses_history;
                    if r.playback.until == Some(self.queued_until) {
                        self.queued_until = Instant::now();
                    }
                    r.text = r.playback.heard(
                        r.heard
                            .unwrap_or_else(|| r.playback.elapsed(Instant::now())),
                    );
                    r.playback.until = None;
                } else if self.mode == Mode::Game
                    && let Some(end) = &mut r.playback.until
                {
                    // After handoff the game host reports any unheard suffix.
                    // A later press must not cut a finished caption or inherit
                    // a playback estimate from a scripted line.
                    self.queued_until = Instant::now();
                    *end = self.queued_until;
                }
                self.emit(r.part("output_audio.done"));
                let mut done = r.part("output_audio_transcript.done");
                done["transcript"] = r.text.clone().into();
                self.emit(done);
            } else {
                if stopped {
                    r.text.truncate(r.sent);
                }
                let mut done = r.part("output_text.done");
                done["text"] = r.text.clone().into();
                self.emit(done);
            }
            let item = r.message(status);
            let mut part = r.part("content_part.done");
            part["part"] = item["content"][0].clone();
            self.emit(part);
            self.emit(json!({"type":"response.output_item.done","response_id":r.id,"output_index":0,"item":item}));
            if stopped && r.settings.audio && r.playback.samples == 0 {
                self.history.unplayed = Some(r.item);
            } else if let Some(turn) = r.turn
                && fits
                && (status == "completed" || (stopped && r.settings.audio))
            {
                self.history.insert(Item {
                    id: r.item,
                    turn,
                    bytes: message_bytes,
                    trim_before: 0,
                    value: item.clone(),
                    playback: r.settings.audio.then_some(r.playback),
                    stopped: false,
                });
            }
            output.push(item);
        }
        for item in calls {
            let index = output.len();
            let mut added = item.clone();
            added["status"] = "in_progress".into();
            added["arguments"] = "".into();
            self.emit(json!({"type":"response.output_item.added","response_id":r.id,"output_index":index,"item":added}));
            self.emit(json!({"type":"response.function_call_arguments.done","response_id":r.id,"output_index":index,"item_id":item["id"],
                "call_id":item["call_id"],"name":item["name"],"arguments":item["arguments"]}));
            self.emit(json!({"type":"response.output_item.done","response_id":r.id,"output_index":index,"item":item}));
            if let Some(turn) = r.turn {
                self.history.insert(Item::new(item.clone(), turn));
            } else {
                self.isolated
                    .insert(item["call_id"].as_str().unwrap().into(), Item::cost(&item));
            }
            output.push(item);
        }
        response["output"] = output.into();
        self.emit(json!({"type":"response.done","response":response}));
    }
}

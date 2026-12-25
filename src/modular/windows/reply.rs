//! Read reply events from the private Windows runner session.
//! This follows `Session::process` in `src/modular/chat.rs`, with two differences:
//! a runner `error` is reported without its message, which can carry private
//! details, and typed text turns also produce `response.output_text.delta`.

use crate::gaps::HEARD;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;

#[cfg_attr(test, derive(Debug, Eq, PartialEq))]
pub(in crate::windows) enum ReplyEvent {
    /// What the runner recognized from a held recording.
    Heard(String),
    Text(String),
    /// 24 kHz mono PCM16 for the speaker.
    Audio(Vec<i16>),
    /// The runner heard speech and cancelled its reply. Clear playback.
    SpeechStarted,
    Done,
    /// A reply started while the key is held. Send `cancel_event()`.
    Cancel,
}

#[derive(Default)]
pub(in crate::windows) struct Reply {
    response: Option<String>,
    /// A reply the player talked over. Its late audio and text are discarded.
    muted: Option<String>,
    /// The key is held. A reply created now answers an earlier turn.
    held: bool,
}

impl Reply {
    pub(in crate::windows) fn set_held(&mut self, held: bool) {
        self.held = held;
    }

    /// A reply is being generated and has not been talked over.
    pub(in crate::windows) fn busy(&self) -> bool {
        self.response.is_some() && self.response != self.muted
    }

    /// Mutes the current reply. Returns true when the caller must send `cancel_event()`
    /// and clear playback.
    pub(in crate::windows) fn interrupt(&mut self) -> bool {
        if !self.busy() {
            return false;
        }
        self.muted = self.response.clone();
        true
    }

    pub(in crate::windows) fn cancel_event() -> Value {
        crate::gaps::cancel(true)
    }

    pub(in crate::windows) fn process(&mut self, event: &Value) -> Result<Option<ReplyEvent>> {
        let id = event["response_id"]
            .as_str()
            .or_else(|| event["response"]["id"].as_str());
        let muted = id.is_some() && id == self.muted.as_deref();
        Ok(match event["type"].as_str().unwrap_or_default() {
            // The runner keeps its own account of what was heard.
            "error" if event["error"]["event_id"] == HEARD => None,
            "error" => bail!("The modular voice runner reported an error"),
            "input_audio_buffer.speech_started" => {
                if self.response.is_some() {
                    self.muted = self.response.clone();
                }
                Some(ReplyEvent::SpeechStarted)
            }
            "conversation.item.input_audio_transcription.completed" => event["transcript"]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(|text| ReplyEvent::Heard(text.to_owned())),
            "response.created" => {
                self.response = id.map(str::to_owned);
                (self.held && self.interrupt()).then_some(ReplyEvent::Cancel)
            }
            "response.output_audio_transcript.delta" | "response.output_text.delta" if !muted => {
                event["delta"]
                    .as_str()
                    .map(|text| ReplyEvent::Text(text.to_owned()))
            }
            "response.output_audio.delta" if !muted => {
                let bytes =
                    STANDARD.decode(event["delta"].as_str().context("Invalid audio delta")?)?;
                ensure!(
                    bytes.len() % 2 == 0,
                    "The modular runtime returned an incomplete PCM16 sample"
                );
                let pcm = bytes.as_chunks::<2>().0.iter().copied();
                Some(ReplyEvent::Audio(pcm.map(i16::from_le_bytes).collect()))
            }
            "response.done" => {
                let status = event["response"]["status"].as_str().unwrap_or_default();
                ensure!(
                    matches!(status, "completed" | "cancelled" | "incomplete"),
                    "The modular runtime could not answer (status: {status})"
                );
                if self.response.as_deref() == id {
                    self.response = None;
                }
                if muted {
                    self.muted = None;
                    None
                } else {
                    Some(ReplyEvent::Done)
                }
            }
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ReplyEvent::*;
    use serde_json::json;

    fn created(id: &str) -> Value {
        json!({"type":"response.created","response":{"id":id}})
    }

    fn text(id: &str, delta: &str) -> Value {
        json!({"type":"response.output_text.delta","response_id":id,"delta":delta})
    }

    fn spoken(id: &str, delta: &str) -> Value {
        json!({"type":"response.output_audio_transcript.delta","response_id":id,"delta":delta})
    }

    fn audio(id: &str, bytes: &[u8]) -> Value {
        json!({"type":"response.output_audio.delta","response_id":id,"delta":STANDARD.encode(bytes)})
    }

    fn done(id: &str, status: &str) -> Value {
        json!({"type":"response.done","response":{"id":id,"status":status}})
    }

    fn run(reply: &mut Reply, events: &[Value]) -> Vec<ReplyEvent> {
        events
            .iter()
            .filter_map(|event| reply.process(event).unwrap())
            .collect()
    }

    #[test]
    fn a_typed_turn_streams_text_then_ends() {
        let mut reply = Reply::default();
        assert!(!reply.busy());
        assert_eq!(reply.process(&created("r1")).unwrap(), None);
        assert!(reply.busy());
        let events = run(
            &mut reply,
            &[
                text("r1", "One"),
                text("r1", ", two."),
                done("r1", "completed"),
            ],
        );
        assert_eq!(events, [Text("One".into()), Text(", two.".into()), Done]);
        assert!(!reply.busy());
    }

    #[test]
    fn a_spoken_reply_decodes_little_endian_pcm16() {
        let mut reply = Reply::default();
        let events = run(
            &mut reply,
            &[
                created("r1"),
                spoken("r1", "Hi."),
                audio("r1", &[1, 0, 0xFF, 0xFF, 0x00, 0x80]),
                done("r1", "incomplete"),
            ],
        );
        assert_eq!(
            events,
            [Text("Hi.".into()), Audio(vec![1, -1, i16::MIN]), Done]
        );
    }

    #[test]
    fn the_reply_id_falls_back_to_the_response_object() {
        let mut reply = Reply::default();
        reply.process(&created("r1")).unwrap();
        assert!(reply.interrupt());
        let late =
            json!({"type":"response.output_text.delta","response":{"id":"r1"},"delta":"late"});
        assert_eq!(reply.process(&late).unwrap(), None);
    }

    #[test]
    fn an_interrupted_reply_is_silenced_until_its_end_and_the_next_one_plays() {
        let mut reply = Reply::default();
        reply.process(&created("r1")).unwrap();
        assert!(reply.interrupt());
        assert!(!reply.interrupt(), "cancel is sent once");
        assert!(!reply.busy());
        let late = run(
            &mut reply,
            &[
                text("r1", "late"),
                spoken("r1", "late"),
                audio("r1", &[1, 0]),
                done("r1", "cancelled"),
            ],
        );
        assert!(late.is_empty());
        let next = run(
            &mut reply,
            &[created("r2"), audio("r2", &[2, 0]), done("r2", "completed")],
        );
        assert_eq!(next, [Audio(vec![2]), Done]);
    }

    #[test]
    fn the_end_of_a_muted_reply_lifts_the_mute() {
        // The fixture runner, for one, reuses its reply id on every turn.
        let mut reply = Reply::default();
        reply.process(&created("r1")).unwrap();
        assert!(reply.interrupt());
        assert_eq!(reply.process(&done("r1", "cancelled")).unwrap(), None);
        let again = run(
            &mut reply,
            &[created("r1"), text("r1", "Yes."), done("r1", "completed")],
        );
        assert_eq!(again, [Text("Yes.".into()), Done]);
    }

    #[test]
    fn only_the_muted_reply_is_dropped() {
        // Like the Unix session, output for another or unknown reply still plays.
        let mut reply = Reply::default();
        let events = run(
            &mut reply,
            &[text("r0", "early"), created("r1"), text("r2", "other")],
        );
        assert_eq!(events, [Text("early".into()), Text("other".into())]);
    }

    #[test]
    fn nothing_to_interrupt_before_or_after_a_reply() {
        let mut reply = Reply::default();
        assert!(!reply.interrupt());
        run(&mut reply, &[created("r1"), done("r1", "completed")]);
        assert!(!reply.interrupt());
    }

    #[test]
    fn detected_speech_silences_the_active_reply() {
        let mut reply = Reply::default();
        let started = json!({"type":"input_audio_buffer.speech_started"});
        assert_eq!(reply.process(&started).unwrap(), Some(SpeechStarted));
        reply.process(&created("r1")).unwrap();
        assert_eq!(reply.process(&started).unwrap(), Some(SpeechStarted));
        assert!(!reply.busy());
        assert!(run(&mut reply, &[audio("r1", &[1, 0]), done("r1", "cancelled")]).is_empty());
    }

    #[test]
    fn a_reply_created_while_the_key_is_held_is_cancelled_once() {
        let mut reply = Reply::default();
        reply.set_held(true);
        assert_eq!(reply.process(&created("r1")).unwrap(), Some(Cancel));
        assert!(!reply.interrupt());
        assert_eq!(
            Reply::cancel_event(),
            json!({"type":"response.cancel","event_id":"boubou-stopped"})
        );
        reply.set_held(false);
        assert_eq!(reply.process(&created("r2")).unwrap(), None);
        assert!(reply.busy());
    }

    #[test]
    fn heard_text_is_trimmed_and_blank_transcripts_are_dropped() {
        let mut reply = Reply::default();
        let heard = |text: &str| json!({"type":"conversation.item.input_audio_transcription.completed","transcript":text});
        assert_eq!(
            reply.process(&heard("  Stop. ")).unwrap(),
            Some(Heard("Stop.".into()))
        );
        assert_eq!(reply.process(&heard(" \n")).unwrap(), None);
    }

    #[test]
    fn a_stale_end_does_not_finish_the_current_reply() {
        let mut reply = Reply::default();
        run(&mut reply, &[created("r1"), created("r2")]);
        assert_eq!(reply.process(&done("r1", "completed")).unwrap(), Some(Done));
        assert!(reply.busy());
    }

    #[test]
    fn unknown_events_are_ignored() {
        let mut reply = Reply::default();
        let unknown = json!({"type":"rate_limits.updated"});
        assert_eq!(reply.process(&unknown).unwrap(), None);
        assert_eq!(reply.process(&json!({})).unwrap(), None);
    }

    #[test]
    fn malformed_audio_and_failed_replies_are_errors() {
        let mut reply = Reply::default();
        let failure =
            |reply: &mut Reply, event: Value| format!("{:#}", reply.process(&event).unwrap_err());
        assert!(failure(&mut reply, audio("r1", &[1, 0, 2])).contains("incomplete PCM16 sample"));
        let missing = json!({"type":"response.output_audio.delta","response_id":"r1"});
        assert!(failure(&mut reply, missing).contains("Invalid audio delta"));
        let invalid = json!({"type":"response.output_audio.delta","response_id":"r1","delta":"*"});
        assert!(reply.process(&invalid).is_err());
        assert!(failure(&mut reply, done("r1", "failed")).contains("status: failed"));
        let untold = json!({"type":"response.done","response":{"id":"r1"}});
        assert!(failure(&mut reply, untold).contains("status: )"));
    }

    #[test]
    fn a_runner_error_never_repeats_its_message() {
        let mut reply = Reply::default();
        let error =
            json!({"type":"error","error":{"message":"private-fixture key C:\\Users\\Player"}});
        let message = format!("{:#}", reply.process(&error).unwrap_err());
        assert_eq!(message, "The modular voice runner reported an error");
    }

    #[test]
    fn only_a_refused_position_does_not_end_the_conversation() {
        let mut reply = Reply::default();
        let mut error = |id: Value| {
            reply
                .process(&json!({"type":"error","error":{"message":"No such item.","event_id":id}}))
        };
        assert_eq!(error(json!(HEARD)).unwrap(), None);
        for id in [json!(null), json!("event_1")] {
            assert!(error(id).is_err());
        }
    }
}

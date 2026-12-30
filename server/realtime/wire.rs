//! The WebSocket envelope, item lifecycle and base64 encoding stay at the edge.
use super::MAX_UNSENT;
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use boubou_runtime::{
    parse_json,
    realtime::{
        Command, Event, Heard, InvalidInput, Item, Output, ReplyInfo, Response, Status, Target,
        Update,
    },
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicUsize, Ordering},
};
use tungstenite::Message;

#[derive(Debug)]
pub(super) struct Input {
    pub request: Option<String>,
    pub command: Command,
    pub bytes: usize,
}

/// A malformed input still occupies its place in the sequence. In particular,
/// a pipelined response.create must never answer an older question by mistake.
pub(super) fn parse(text: &str, accepts_audio: bool) -> Result<Input, Message> {
    let (mut event, duplicate) = parse_json(text.as_bytes()).unwrap_or_default();
    let request = event["event_id"].as_str().map(str::to_owned);
    let kind = event["type"].as_str().unwrap_or_default();
    let input = match kind {
        "conversation.item.create" if Item::may_be_user_input(&event["item"]) => {
            Some(InvalidInput::User)
        }
        "input_audio_buffer.append" => Some(InvalidInput::Append),
        "input_audio_buffer.commit" => Some(InvalidInput::Commit),
        "response.create" if event["response"].get("user_text").is_some() => {
            Some(InvalidInput::User)
        }
        // Even malformed input uses the first target retained by parse_json.
        "response.say.append" | "response.say.end" => Some(InvalidInput::Say(
            event["response_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
        )),
        _ => None,
    };
    let decoded = if let Some(field) = duplicate {
        Err(field)
    } else if event.get("event_id").is_some() && request.as_ref().is_none_or(String::is_empty) {
        Err("event_id".into())
    } else {
        command(&mut event, accepts_audio)
    };
    let command = match (decoded, input) {
        (Ok(command), _) => command,
        (Err(field), Some(input)) => Command::Invalid { field, input },
        (Err(field), None) => {
            return Err(invalid(
                request.as_deref(),
                &field,
                "Check the event type and options.",
            ));
        }
    };
    Ok(Input {
        command,
        request,
        bytes: text.len(),
    })
}

// JSON numbers can grow on re-encoding. Count the echo without allocating
// another copy. The largest compact response.done uses 485 bytes including
// its frame header and full-width IDs, before metadata and request_id.
fn fits_echo(event: &Value, metadata: &Value) -> bool {
    use std::fmt::Write;
    struct Bytes(usize);
    impl Write for Bytes {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            self.0 += text.len();
            Ok(())
        }
    }
    let mut bytes = Bytes(485);
    if let Some(id) = event.get("event_id") {
        write!(bytes, r#","request_id":{id}"#).unwrap();
    }
    write!(bytes, "{metadata}").unwrap();
    bytes.0 <= MAX_UNSENT
}

fn command(event: &mut Value, accepts_audio: bool) -> Result<Command, String> {
    let fields = event.as_object().ok_or("type")?;
    // Ignoring an option in the wrong envelope can turn an explicitly
    // restricted request into one that inherits every session tool.
    let only = |allowed: &[&str]| -> Result<(), String> {
        if let Some(key) = fields
            .keys()
            .find(|k| !matches!(k.as_str(), "type" | "event_id") && !allowed.contains(&k.as_str()))
        {
            return Err(key.clone());
        }
        Ok(())
    };
    let id = |field: &'static str| -> Result<String, String> {
        event[field]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| field.into())
    };
    let optional = |key| fields.contains_key(key).then(|| id(key)).transpose();
    let stopped = || {
        event
            .get("stopped")
            .map(|v| v.as_bool().ok_or("stopped"))
            .transpose()
    };
    match event["type"].as_str().ok_or("type")? {
        "session.update" => {
            only(&["session"])?;
            if !event["session"].is_object() {
                return Err("type".into());
            }
            Update::try_from(event["session"].take())
                .map(Command::Update)
                .map_err(|field| format!("session.{field}"))
        }
        "response.create" => {
            only(&["response"])?;
            if let Some(metadata) = event["response"].get("metadata")
                && !fits_echo(event, metadata)
            {
                return Err("response.metadata".into());
            }
            let response = if fields.contains_key("response") {
                if !event["response"].is_object() {
                    return Err("type".into());
                }
                event["response"].take()
            } else {
                json!({})
            };
            Response::try_from(response)
                .map(Command::Reply)
                .map_err(|field| format!("response.{field}"))
        }
        "response.cancel" => {
            only(&["request_id", "response_id", "stopped"])?;
            let target = match (optional("request_id")?, optional("response_id")?) {
                (Some(_), Some(_)) => return Err("response_id".into()),
                (Some(id), None) => Some(Target::Request(id)),
                (None, Some(id)) => Some(Target::Response(id)),
                (None, None) => None,
            };
            Ok(Command::Cancel {
                target,
                stopped: stopped()?,
            })
        }
        "response.say.append" => {
            only(&["response_id", "text"])?;
            Ok(Command::Say {
                response_id: id("response_id")?,
                text: Some(event["text"].as_str().ok_or("text")?.to_owned()),
            })
        }
        "response.say.end" => {
            only(&["response_id"])?;
            Ok(Command::Say {
                response_id: id("response_id")?,
                text: None,
            })
        }
        kind @ ("input_audio_buffer.append" | "input_audio.transcribe") => {
            only(&["audio"])?;
            if !accepts_audio {
                return Err("stt".into());
            }
            let bytes = STANDARD
                .decode(event["audio"].as_str().ok_or("audio")?)
                .map_err(|_| "audio")?;
            let (samples, tail) = bytes.as_chunks::<2>();
            if !tail.is_empty() {
                return Err("audio".into());
            }
            let pcm = samples.iter().copied().map(i16::from_le_bytes).collect();
            Ok(if kind == "input_audio.transcribe" {
                Command::Transcribe(pcm)
            } else {
                Command::Append(pcm)
            })
        }
        "input_audio_buffer.clear" => {
            only(&[])?;
            Ok(Command::Clear)
        }
        "input_audio_buffer.commit" => {
            only(&["after"])?;
            Ok(Command::Commit {
                after: optional("after")?,
            })
        }
        "conversation.item.create" => {
            only(&["item", "after"])?;
            let after = optional("after")?;
            let item = Item::try_from(event["item"].take())?;
            Ok(Command::Record { item, after })
        }
        "conversation.item.delete" => {
            only(&["item_id", "after"])?;
            Ok(Command::Delete {
                item_id: id("item_id")?,
                after: optional("after")?,
            })
        }
        "conversation.item.retrieve" => {
            only(&["item_id"])?;
            Ok(Command::Retrieve(id("item_id")?))
        }
        "conversation.item.truncate" => {
            only(&["item_id", "content_index", "audio_end_ms", "stopped"])?;
            if event.get("content_index").is_some_and(|v| v != 0) {
                return Err("content_index".into());
            }
            Ok(Command::Playback {
                item_id: id("item_id")?,
                heard: Heard::Millis(event["audio_end_ms"].as_u64().ok_or("audio_end_ms")?),
                stopped: stopped()?,
            })
        }
        _ => Err("type".into()),
    }
}

fn message(body: &mut Value) -> Message {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    body["event_id"] = format!("event_{}", NEXT.fetch_add(1, Ordering::Relaxed)).into();
    Message::Text(body.to_string().into())
}

pub(super) fn error_event(detail: Value) -> Message {
    message(&mut json!({"type":"error","error":detail}))
}

pub(super) fn invalid(request: Option<&str>, field: &str, reason: &str) -> Message {
    error_event(
        json!({"type":"invalid_request_error","code":"invalid_request",
        "param":field,"event_id":request,"message":reason}),
    )
}

pub(super) fn opened(event: Event) -> Result<Message> {
    let Output::Opened(session) = event.kind else {
        anyhow::bail!("Expected session creation")
    };
    Ok(message(
        &mut json!({"type":"session.created","session":session}),
    ))
}

fn response(info: &ReplyInfo, status: &str) -> Value {
    json!({"object":"realtime.response","id":info.id,"status":status,"output":[],
        "conversation_id":info.conversation_id,"metadata":info.metadata,
        "output_modalities":[if info.audio {"audio"} else {"text"}]})
}

fn part(name: &str, response: &str, item: &str) -> Value {
    json!({"type":format!("response.{name}"),"response_id":response,"item_id":item,
        "output_index":0,"content_index":0})
}

fn failure(code: &str) -> Value {
    let kind = if matches!(
        code,
        "insufficient_capacity"
            | "inference_failed"
            | "transcription_failed"
            | "busy"
            | "missing_files"
            | "result_too_large"
    ) {
        "server_error"
    } else {
        "invalid_request_error"
    };
    json!({"type":kind,"code":code,"message":format!("Request failed ({code}).")})
}

pub(super) fn encode(Event { request, kind }: Event, outgoing: &mut VecDeque<Message>) {
    use Output::*;
    let start = outgoing.len();
    let mut send = |mut value: Value| {
        // A streamed part already names its response, and an error carries
        // error.event_id. Avoid copying a large caller ID into every chunk.
        if let Some(id) = &request
            && value.get("response_id").is_none()
            && value["type"] != "error"
        {
            value["request_id"] = id.as_str().into();
        }
        let mut frame = message(&mut value);
        // A large request ID and previously accepted prompt can each fit
        // separately. Confirm the update even if their echoes cannot coexist.
        if frame.len() + 10 > MAX_UNSENT && value["type"] == "session.updated" {
            value["session"].as_object_mut().unwrap().retain(|key, _| {
                !matches!(
                    key.as_str(),
                    "instructions" | "stop_note" | "tools" | "tool_choice"
                )
            });
            frame = Message::Text(value.to_string().into());
        }
        // A stored item and a later request ID can fit separately. Return
        // a correlated error so the client can retry with a shorter ID.
        if frame.len() + 10 > MAX_UNSENT && value["type"] == "conversation.item.retrieved" {
            let mut error = failure("result_too_large");
            error["event_id"] = value["request_id"].take();
            frame = error_event(error);
        }
        // The terminal includes all final text and calls. Escaping can also
        // overflow the preceding copies of that text. Replace the whole batch.
        if frame.len() + 10 > MAX_UNSENT && value["type"] == "response.done" {
            outgoing.truncate(start);
            let response = &mut value["response"];
            response["status"] = "failed".into();
            response["status_details"] =
                json!({"type":"failed","error":failure("result_too_large")});
            response["output"] = json!([]);
            frame = Message::Text(value.to_string().into());
        }
        outgoing.push_back(frame);
    };
    match kind {
        Opened(session) => send(json!({"type":"session.created","session":session})),
        Updated(session) => send(json!({"type":"session.updated","session":session})),
        Position(position) => {
            send(json!({"type":"conversation.position.updated","position":position}))
        }
        Refused { code, field, range } => {
            let mut error = failure(code);
            error["param"] = field.into();
            error["event_id"] = json!(request);
            if let Some((min, max)) = range {
                error["minimum"] = min.into();
                error["maximum"] = max.into();
                error["message"] = format!("Choose a whole number from {min} to {max}.").into();
            }
            send(json!({"type":"error","error":error}));
        }
        Cleared => send(json!({"type":"input_audio_buffer.cleared"})),
        Committed { item_id, retained } => {
            send(json!({"type":"input_audio_buffer.committed","item_id":item_id}));
            if retained {
                send(
                    json!({"type":"conversation.item.created","item":{"id":item_id,"type":"message",
                    "role":"user","content":[{"type":"input_audio","transcript":""}]}}),
                );
            }
        }
        Started { item_id, at_ms } => send(
            json!({"type":"input_audio_buffer.speech_started","item_id":item_id,"audio_start_ms":at_ms}),
        ),
        Stopped { item_id, at_ms } => send(
            json!({"type":"input_audio_buffer.speech_stopped","item_id":item_id,"audio_end_ms":at_ms}),
        ),
        Interim { item_id, text } => send(
            json!({"type":"conversation.item.input_audio_transcription.interim","item_id":item_id,"content_index":0,"transcript":text}),
        ),
        Discarded { item_id } => send(
            json!({"type":"conversation.item.input_audio_transcription.discarded","item_id":item_id,"content_index":0}),
        ),
        Transcript {
            item_id,
            text,
            language,
            position,
        } => send(
            json!({"type":"conversation.item.input_audio_transcription.completed","item_id":item_id,"content_index":0,"transcript":text,"language":language,"position":position}),
        ),
        TranscriptionFailed { item_id, code } => send(
            json!({"type":"conversation.item.input_audio_transcription.failed","item_id":item_id,"content_index":0,"error":failure(code)}),
        ),
        Recorded { item, position } => {
            send(json!({"type":"conversation.item.created","item":item,"position":position}))
        }
        Retrieved(item) => send(json!({"type":"conversation.item.retrieved","item":item})),
        Deleted { item_id, position } => {
            send(json!({"type":"conversation.item.deleted","item_id":item_id,"position":position}))
        }
        Truncated {
            item_id,
            text,
            position,
            audio_end_ms,
        } => {
            let mut event = json!({"type":"conversation.item.truncated","item_id":item_id,"content_index":0,"audio_end_ms":audio_end_ms,"transcript":text});
            if let Some(position) = position {
                event["position"] = position.into();
            }
            send(event);
        }
        Created(info) => {
            send(json!({"type":"response.created","response":response(&info,"in_progress")}))
        }
        Announced {
            response_id,
            item_id,
            audio,
        } => {
            send(
                json!({"type":"response.output_item.added","response_id":response_id,"output_index":0,
                    "item":{"type":"message","id":item_id,"role":"assistant","status":"in_progress","content":[]}}),
            );
            let mut added = part("content_part.added", &response_id, &item_id);
            added["part"] = if audio {
                json!({"type":"audio"})
            } else {
                json!({"type":"text","text":""})
            };
            send(added);
        }
        Delta {
            response_id,
            item_id,
            mut text,
            audio,
        } => {
            let mut delta = part(
                if audio {
                    "output_audio_transcript.delta"
                } else {
                    "output_text.delta"
                },
                &response_id,
                &item_id,
            );
            // A speech heading may combine many worker deltas. Leave room
            // for six-byte JSON escapes and the envelope, splitting only text.
            while text.len() > MAX_UNSENT / 8 {
                let rest = text.split_off(text.floor_char_boundary(MAX_UNSENT / 8));
                let mut chunk = delta.clone();
                chunk["delta"] = text.into();
                send(chunk);
                text = rest;
            }
            delta["delta"] = text.into();
            send(delta);
        }
        Audio {
            response_id,
            item_id,
            rate,
            pcm,
        } => {
            let mut delta = part("output_audio.delta", &response_id, &item_id);
            let bytes: Vec<_> = pcm.into_iter().flat_map(i16::to_le_bytes).collect();
            delta["delta"] = STANDARD.encode(bytes).into();
            delta["sample_rate_hz"] = rate.into();
            send(delta);
        }
        Done {
            response: info,
            status,
            item_id,
            text,
            calls,
            position,
        } => {
            let (state, details) = match status {
                Status::Completed => ("completed", Value::Null),
                Status::Failed(code) => ("failed", json!({"type":"failed","error":failure(code)})),
                Status::SpeechFailed(code) => {
                    let mut error = failure(code);
                    error["param"] = "tts".into();
                    ("failed", json!({"type":"failed","error":error}))
                }
                Status::Cancelled => (
                    "cancelled",
                    json!({"type":"cancelled","reason":"client_cancelled"}),
                ),
                Status::Incomplete => (
                    "incomplete",
                    json!({"type":"incomplete","reason":"max_output_tokens"}),
                ),
            };
            let mut output = Vec::new();
            if let Some(item) = item_id {
                let p = |name| part(name, &info.id, &item);
                let content = if info.audio {
                    send(p("output_audio.done"));
                    let mut transcript = p("output_audio_transcript.done");
                    transcript["transcript"] = json!(text);
                    send(transcript);
                    json!({"type":"output_audio","transcript":text})
                } else {
                    let mut done = p("output_text.done");
                    done["text"] = json!(text);
                    send(done);
                    json!({"type":"output_text","text":text})
                };
                let mut done = p("content_part.done");
                done["part"] = content.clone();
                send(done);
                let value = json!({"type":"message","id":item,"role":"assistant","status":state,"content":[content]});
                send(
                    json!({"type":"response.output_item.done","response_id":info.id,"output_index":0,"item":value}),
                );
                output.push(value);
            }
            output.extend(calls.into_iter().map(|c| {
                json!({"type":"function_call","id":c.id,
                "call_id":c.call_id,"name":c.name,"arguments":c.arguments,"status":"completed"})
            }));
            let mut reply = response(&info, state);
            reply["status_details"] = details;
            reply["output"] = output.into();
            if let Some(position) = position {
                reply["position"] = position.into();
            }
            send(json!({"type":"response.done","response":reply}));
        }
    }
}

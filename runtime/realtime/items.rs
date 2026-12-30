//! A complete function exchange is one retrievable, removable history item.
//! The model sees its ordinary assistant call group followed by tool results.
use super::*;
use crate::models::catalog::LanguageModel;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize)]
pub struct Item {
    pub id: String,
    #[serde(flatten)]
    body: Body,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Body {
    Message {
        role: Role,
        content: [Part; 1],
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<String>,
    },
    FunctionExchange {
        items: Vec<Member>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    System,
    User,
    Assistant,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Part {
    InputText { text: String },
    Text { text: String },
    OutputText { text: String },
    InputAudio { transcript: String },
    OutputAudio { transcript: String },
}

impl Part {
    fn text(&self) -> &str {
        match self {
            Self::InputText { text } | Self::Text { text } | Self::OutputText { text } => text,
            Self::InputAudio { transcript } | Self::OutputAudio { transcript } => transcript,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Member {
    FunctionCall {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        call_id: String,
        output: String,
    },
}

impl TryFrom<Value> for Item {
    type Error = &'static str;

    fn try_from(mut raw: Value) -> Result<Self, Self::Error> {
        let id = match raw.as_object_mut().ok_or("item")?.remove("id") {
            Some(Value::String(id)) if !id.is_empty() => id,
            None => id("item"),
            _ => return Err("item.id"),
        };
        let body: Body = serde_json::from_value(raw).map_err(|_| "item")?;
        Self { id, body }.checked()
    }
}

impl Item {
    pub fn user_text(text: String) -> Result<Self, &'static str> {
        Self::user(id("item"), text, false).checked()
    }

    fn checked(self) -> Result<Self, &'static str> {
        match &self.body {
            Body::Message { content, .. } if content[0].text().trim().is_empty() => {
                return Err("item.content");
            }
            Body::FunctionExchange { items } => {
                let calls = items
                    .iter()
                    .take_while(|m| matches!(m, Member::FunctionCall { .. }))
                    .count();
                if calls == 0
                    || calls * 2 != items.len()
                    || items[calls..]
                        .iter()
                        .any(|m| !matches!(m, Member::FunctionCallOutput { .. }))
                {
                    return Err("item.items");
                }
                let mut messages = Vec::new();
                self.render(&mut messages);
                crate::generation::validate_messages(&messages).map_err(|_| "item.items")?;
            }
            _ => (),
        }
        Ok(self)
    }

    /// Classify a rejected write before decoding. An ambiguous message may
    /// be a new question. A rejected tool result cannot be one.
    pub fn may_be_user_input(raw: &Value) -> bool {
        !matches!(
            raw["type"].as_str(),
            Some("function_exchange" | "function_call" | "function_call_output")
        ) && !matches!(raw["role"].as_str(), Some("assistant" | "system"))
    }

    pub(super) fn user(id: String, text: String, audio: bool) -> Self {
        let part = if audio {
            Part::InputAudio { transcript: text }
        } else {
            Part::InputText { text }
        };
        Self {
            id,
            body: Body::Message {
                role: Role::User,
                content: [part],
                status: None,
            },
        }
    }

    pub(super) fn answer(id: String, text: String, audio: bool, status: Status) -> Self {
        let part = if audio {
            Part::OutputAudio { transcript: text }
        } else {
            Part::OutputText { text }
        };
        let status = match status {
            Status::Completed => "completed",
            Status::Cancelled => "cancelled",
            Status::Incomplete => "incomplete",
            Status::Failed(_) | Status::SpeechFailed(_) => "failed",
        };
        Self {
            id,
            body: Body::Message {
                role: Role::Assistant,
                content: [part],
                status: Some(status.into()),
            },
        }
    }

    pub fn is_user(&self) -> bool {
        matches!(
            self.body,
            Body::Message {
                role: Role::User,
                ..
            }
        )
    }

    pub(super) fn is_system(&self) -> bool {
        matches!(
            self.body,
            Body::Message {
                role: Role::System,
                ..
            }
        )
    }

    /// A text-only model cannot read a function exchange.
    pub(super) fn supported_by(&self, model: &LanguageModel) -> bool {
        model.supports_tools() || matches!(self.body, Body::Message { .. })
    }

    pub(super) fn text(&self) -> &str {
        match &self.body {
            Body::Message { content, .. } => content[0].text(),
            _ => "",
        }
    }

    pub(super) fn set_transcript(&mut self, text: String) -> bool {
        let Body::Message {
            content: [Part::OutputAudio { transcript }],
            ..
        } = &mut self.body
        else {
            unreachable!("only spoken replies have playback positions")
        };
        let changed = *transcript != text;
        *transcript = text;
        changed
    }

    pub(super) fn bytes(&self) -> usize {
        serde_json::to_vec(self).unwrap().len()
    }

    pub(super) fn render(&self, messages: &mut Vec<Value>) {
        match &self.body {
            Body::Message { role, content, .. } => {
                let text = content[0].text();
                if !text.is_empty() {
                    messages.push(json!({"role":role,"content":text}));
                }
            }
            Body::FunctionExchange { items } => {
                let mut calls = Vec::with_capacity(items.len() / 2);
                for member in items {
                    match member {
                        Member::FunctionCall {
                            call_id,
                            name,
                            arguments,
                            ..
                        } => {
                            calls.push(json!({"type":"function","id":call_id,"function":{"name":name,"arguments":arguments}}));
                        }
                        Member::FunctionCallOutput {
                            call_id, output, ..
                        } => {
                            if !calls.is_empty() {
                                messages.push(json!({"role":"assistant","content":"","tool_calls":std::mem::take(&mut calls)}));
                            }
                            messages.push(
                                json!({"role":"tool","tool_call_id":call_id,"content":output}),
                            );
                        }
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
pub(super) enum Say {
    Text(String),
    Stream,
}

#[derive(Default, Debug)]
pub struct Response {
    pub(super) after: Option<String>,
    pub(super) user_text: Option<String>,
    pub(super) context: Vec<Item>,
    pub(super) input: Option<Vec<Item>>,
    pub(super) isolated: bool,
    pub(super) say: Option<Say>,
    pub(super) metadata: Value,
    pub(super) settings: Update,
}

impl Response {
    /// Can a new user turn fit the worker and history byte limits on its own?
    /// The loaded model still has to count tokens, including retained history.
    pub fn fits_user_turn(&self, models: &Selection) -> Result<bool> {
        let Some(text) = &self.user_text else {
            anyhow::bail!("Expected a user turn")
        };
        let settings = Settings::new(models)
            .change(&self.settings, models, None)
            .map_err(|invalid| anyhow::anyhow!("Invalid setting: {}", invalid.field))?;
        let user = Item::user(id("item"), text.clone(), false);
        if user.bytes() + Reply::minimum(&id("item"), settings.audio)
            > crate::generation::MAX_PROMPT
        {
            return Ok(false);
        }
        let mut messages = Vec::new();
        for item in self.context.iter().chain([&user]) {
            item.render(&mut messages);
        }
        Ok(settings.prompt(messages).request(true)?.is_some())
    }

    pub fn is_isolated(&self) -> bool {
        self.isolated
    }

    pub fn starts_turn(&self) -> bool {
        self.user_text.is_some() && self.after.is_none()
    }

    pub(super) fn needs_input(&self) -> bool {
        self.input.is_none()
            && self.user_text.is_none()
            && self.after.is_none()
            && self.say.is_none()
    }
}

fn text(raw: Option<Value>, field: &'static str) -> Result<Option<String>, &'static str> {
    match raw {
        None => Ok(None),
        Some(Value::String(s)) if !s.trim().is_empty() => Ok(Some(s)),
        _ => Err(field),
    }
}

fn items(raw: Value, field: &'static str) -> Result<Vec<Item>, &'static str> {
    let Value::Array(items) = raw else {
        return Err(field);
    };
    items
        .into_iter()
        .map(|v| Item::try_from(v).map_err(|_| field))
        .collect()
}

impl TryFrom<Value> for Response {
    type Error = &'static str;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        let Value::Object(mut fields) = value else {
            return Err("type");
        };
        let after = text(fields.remove("after"), "after")?;
        let isolated = match fields.remove("conversation") {
            None => false,
            Some(v) if v == "none" => true,
            Some(v) if v == "auto" => false,
            _ => return Err("conversation"),
        };
        if isolated && after.is_some() {
            return Err("after");
        }
        let metadata = match fields.remove("metadata") {
            Some(v) if v.is_object() => v,
            None => Value::Null,
            _ => return Err("metadata"),
        };
        if let Some(value) = fields.remove("say") {
            let say = match value {
                Value::String(s) if !s.trim().is_empty() => Say::Text(s),
                Value::Object(opts)
                    if opts.len() == 1 && opts.get("stream") == Some(&Value::Bool(true)) =>
                {
                    Say::Stream
                }
                _ => return Err("say"),
            };
            if !isolated && after.is_none() {
                return Err("after");
            }
            let settings = Update::parse(fields, true)?;
            if !settings.output_only() {
                return Err("say");
            }
            return Ok(Self {
                say: Some(say),
                isolated,
                metadata,
                after,
                settings,
                ..Self::default()
            });
        }
        let input = fields
            .remove("input")
            .map(|v| items(v, "input"))
            .transpose()?;
        if input.as_ref().is_some_and(|input| {
            input.is_empty()
                || input
                    .iter()
                    .skip_while(|item| item.is_system())
                    .any(Item::is_system)
        }) || (isolated && input.is_none())
            || (input.is_some()
                && (fields.contains_key("context") || fields.contains_key("user_text")))
        {
            return Err("input");
        }
        let user_text = text(fields.remove("user_text"), "user_text")?;
        let context = if let Some(v) = fields.remove("context") {
            let context = items(v, "context")?;
            if context.iter().any(Item::is_system) {
                return Err("context");
            }
            context
        } else {
            vec![]
        };
        let settings = Update::parse(fields, true)?;
        Ok(Self {
            after,
            user_text,
            context,
            input,
            isolated,
            say: None,
            metadata,
            settings,
        })
    }
}

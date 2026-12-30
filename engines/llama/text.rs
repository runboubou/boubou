//! Plain text chat driven by the embedded template and vocabulary.
use crate::protocol::{Decoded as Finish, MAX_PROMPT, Prompt};
use aho_corasick::AhoCorasick;
use anyhow::{Context, Result, ensure};
use llama_cpp_2::{
    token::LlamaToken,
    vocab::{LlamaVocab, VocabType},
};
use minijinja::{Environment, Error, ErrorKind, context, syntax::SyntaxConfig, value::Serde};
use serde::Serialize;

pub(super) struct Template {
    env: Environment<'static>,
    controls: AhoCorasick,
    bos: Option<String>,
    eos: Option<String>,
    system: bool,
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'a str,
    content: String,
}

impl Template {
    pub(super) fn new(
        mut env: Environment<'static>,
        source: String,
        vocab: &LlamaVocab<'_>,
        maximum: u32,
    ) -> Result<Self> {
        ensure!(
            !matches!(vocab.vocab_type(), VocabType::NONE | VocabType::TEST)
                && vocab.tokens().any(|token| vocab.is_eog(token)),
            "Missing text vocabulary or end marker"
        );
        let piece = |token: LlamaToken| {
            if token.0 < 0 {
                Ok(String::new())
            } else {
                String::from_utf8(vocab.token_to_piece(token, true, None))
            }
        };
        let bos = piece(vocab.bos())?;
        let eos = piece(vocab.eos())?;
        env.add_global("bos_token", bos.clone());
        env.add_global("eos_token", eos.clone());
        // USER_DEFINED includes ordinary newlines in some vocabularies.
        let controls = AhoCorasick::new(
            vocab
                .tokens()
                .filter(|&id| vocab.is_control(id) || vocab.is_eog(id))
                .map(|id| vocab.token_to_piece(id, true, None)),
        )?;
        ensure!(!controls.is_match(""), "Empty control token");
        let mut template = Self {
            env,
            controls,
            bos: vocab.should_add_bos().then_some(bos),
            eos: vocab.should_add_eos().then_some(eos),
            system: true,
        };
        let rendered = template.compile(source)?;
        let count = vocab.tokenize(rendered.as_bytes(), true, true).len();
        ensure!(
            (1..maximum.min(8192) as usize).contains(&count),
            "Unusable chat template"
        );
        Ok(template)
    }

    fn compile(&mut self, source: String) -> Result<String> {
        // MiniJinja 3 charges both instructions and intermediate values.
        // Also cap the completed string before it reaches the tokenizer.
        self.env.set_fuel(Some(524_288));
        self.env.set_recursion_limit(64);
        self.env.set_syntax(
            SyntaxConfig::builder()
                .trim_blocks(true)
                .lstrip_blocks(true)
                .build()?,
        );
        self.env
            .add_function("raise_exception", |_: &str| -> Result<(), Error> {
                Err(Error::new(
                    ErrorKind::InvalidOperation,
                    "Unsupported message sequence",
                ))
            });
        #[cfg(unix)]
        self.env.add_function("strftime_now", now);
        self.env.add_template_owned("chat", source)?;
        let user = Message {
            role: "user",
            content: "bb_user_7".into(),
        };
        let (rendered, _) = self.render(std::slice::from_ref(&user))?;
        let system = Message {
            role: "system",
            content: "bb_system_5".into(),
        };
        self.system = self.render(&[system, user]).is_ok();
        Ok(rendered)
    }

    pub(super) fn prepare(&self, prompt: &Prompt) -> Result<(String, Output)> {
        ensure!(
            prompt.tools.is_empty()
                && (prompt.tool_choice == "none" || prompt.tool_choice == "auto"),
            "Tools unavailable"
        );
        ensure!(
            prompt
                .messages
                .iter()
                .all(|item| item.get("tool_calls").is_none() && item["role"] != "tool"),
            "Tool history unavailable"
        );
        let (system, history) = super::instructions(&prompt.messages)?;
        let mut messages = Vec::with_capacity(history.len() + 1);
        for item in history {
            messages.push(Message {
                role: item["role"].as_str().context("Expected role")?,
                content: item["content"]
                    .as_str()
                    .context("Expected text")?
                    .to_owned(),
            });
        }
        // Settings-only counts need a turn even for alternating templates.
        if history.is_empty() {
            messages.push(Message {
                role: "user",
                content: String::new(),
            });
        }
        if let Some(mut content) = system {
            if self.system {
                messages.insert(
                    0,
                    Message {
                        role: "system",
                        content,
                    },
                );
            } else {
                ensure!(messages[0].role == "user", "Expected first user turn");
                content.push('\n');
                content.push_str(&messages[0].content);
                messages[0].content = content;
            }
        }
        for message in &mut messages {
            if self.controls.is_match(&message.content) {
                let mut escaped = String::new();
                self.controls
                    .replace_all_with(&message.content, &mut escaped, |_, marker, out| {
                        let mut chars = marker.chars();
                        out.push(chars.next().unwrap());
                        out.push('\u{200b}');
                        out.push_str(chars.as_str());
                        true
                    });
                ensure!(!self.controls.is_match(&escaped), "Ambiguous control token");
                message.content = escaped;
            }
        }
        let result = self.render(&messages);
        // An interruption can leave consecutive user items. Preserve distinct
        // messages whenever the template accepts them, otherwise join only
        // adjacent items from the same speaker and try the template once.
        if let Err(error) = &result
            && let Some(error) = error.downcast_ref::<Error>()
            && error.kind() == ErrorKind::InvalidOperation
        {
            let count = messages.len();
            messages.dedup_by(|next, prev| {
                if next.role != prev.role {
                    return false;
                }
                prev.content.push_str("\n\n");
                prev.content.push_str(&next.content);
                true
            });
            if messages.len() < count {
                return self.render(&messages);
            }
        }
        result
    }

    fn render(&self, messages: &[Message<'_>]) -> Result<(String, Output)> {
        // Absent tools and an empty list select different paths in some templates.
        let args = context!(messages => Serde(messages), add_generation_prompt => true, enable_thinking => false);
        #[cfg(unix)]
        let args = context!(date_string => now("%d %b %Y")?, datetime => now("%b %d %Y")?, ..args);
        let template = self.env.get_template("chat")?;
        let mut text = template.render(args)?;
        if let Some(bos) = &self.bos
            && text.starts_with(bos)
        {
            text.drain(..bos.len());
        }
        if let Some(eos) = &self.eos
            && text.ends_with(eos)
        {
            text.truncate(text.len() - eos.len());
        }
        ensure!(
            text.len() <= 2 * MAX_PROMPT && !text.trim().is_empty(),
            "Invalid rendered prompt"
        );
        // Some templates silently drop unsupported roles or earlier turns.
        let mut rest = text.as_str();
        for msg in messages {
            let mut content = msg.content.trim();
            // A template can consume its own system switches. The surrounding
            // instructions and every non-system turn must still be present.
            let mut plain;
            if msg.role == "system" && !rest.contains(content) {
                plain = content.to_owned();
                for switch in ["/no_think", "/think", "/system_override"] {
                    if template.source().contains(switch) {
                        plain = plain.replace(switch, "");
                    }
                }
                content = plain.trim();
            }
            rest = rest
                .split_once(content)
                .context("Incomplete chat history")?
                .1;
        }
        let output = Output::new(rest);
        Ok((text, output))
    }
}

// Match the local date used by llama.cpp. Do not pass arbitrary template
// data to libc as a format string.
#[cfg(unix)]
fn now(format: &str) -> Result<String, Error> {
    let invalid = || Error::new(ErrorKind::InvalidOperation, "Unsupported date format");
    let fmt = match format {
        "%d %b %Y" => c"%d %b %Y",
        "%d %B %Y" => c"%d %B %Y",
        "%b %d %Y" => c"%b %d %Y",
        "%Y-%m-%d" => c"%Y-%m-%d",
        _ => return Err(invalid()),
    };
    let mut bytes = [0u8; 100];
    let mut local = std::mem::MaybeUninit::uninit();
    // SAFETY: localtime_r initializes local on success. strftime receives a
    // constant terminated format and the exact size of the output buffer.
    let size = unsafe {
        let time = libc::time(std::ptr::null_mut());
        if libc::localtime_r(&time, local.as_mut_ptr()).is_null() {
            return Err(invalid());
        }
        libc::strftime(
            bytes.as_mut_ptr().cast(),
            bytes.len(),
            fmt.as_ptr(),
            local.as_ptr(),
        )
    };
    if size == 0 {
        return Err(invalid());
    }
    String::from_utf8(bytes[..size].to_vec()).map_err(|_| invalid())
}

const REASONING: &[(&str, &str)] = &[
    ("<think>", "</think>"),
    ("<analysis>", "</analysis>"),
    ("[THINK]", "[/THINK]"),
    ("<mm:think>", "</mm:think>"),
    ("<|channel>thought", "<channel|>"),
    ("<|channel|>analysis<|message|>", "<|end|>"),
];

#[derive(Default)]
pub(super) struct Output {
    pending: Vec<u8>,
    control: bool,
    hidden: Option<&'static str>,
    reasoned: bool,
    visible: bool,
}

impl Output {
    fn new(prefix: &str) -> Self {
        // A template may prefill a thought despite enable_thinking=false.
        let hidden = REASONING.iter().find_map(|&(open, close)| {
            let (_, rest) = prefix.rsplit_once(open)?;
            (!rest.contains(close)).then_some(close)
        });
        Self {
            hidden,
            reasoned: hidden.is_some(),
            ..Self::default()
        }
    }

    pub(super) fn token(
        &mut self,
        vocab: &LlamaVocab<'_>,
        id: LlamaToken,
        emit: &mut impl FnMut(&str) -> Result<()>,
    ) -> Result<bool> {
        vocab.token_to_piece_into(id, &mut self.pending, true, None);
        // Some vocabularies encode the channel opener as several tokens.
        if vocab.is_control(id) {
            if !REASONING.iter().any(|(open, close)| {
                open.as_bytes().starts_with(&self.pending)
                    || close.as_bytes().starts_with(&self.pending)
            }) {
                return Ok(false);
            }
            self.control = true;
        }
        self.push(emit)
    }

    // Keep only partial markers and UTF-8 between tokens, even inside long thoughts.
    fn push(&mut self, emit: &mut impl FnMut(&str) -> Result<()>) -> Result<bool> {
        let mut text = match str::from_utf8(&self.pending) {
            Ok(text) => text,
            Err(e) if e.error_len().is_none() => str::from_utf8(&self.pending[..e.valid_up_to()])?,
            Err(_) => return Ok(false),
        };
        let len = text.len();
        while !text.is_empty() {
            if let Some(&(open, close)) = REASONING.iter().find(|(open, _)| text.starts_with(open))
            {
                if self.hidden.is_some() {
                    return Ok(false);
                }
                self.control = false;
                self.hidden = Some(close);
                self.reasoned = true;
                text = &text[open.len()..];
                continue;
            }
            if let Some(&(_, close)) = REASONING.iter().find(|(_, close)| text.starts_with(close)) {
                if self.hidden != Some(close) {
                    return Ok(false);
                }
                self.control = false;
                self.hidden = None;
                text = &text[close.len()..];
                continue;
            }
            if text.starts_with("<tool_call>") {
                return Ok(false);
            }
            if REASONING
                .iter()
                .any(|(open, close)| open.starts_with(text) || close.starts_with(text))
                || "<tool_call>".starts_with(text)
            {
                break;
            }
            if self.control {
                return Ok(false);
            }
            let end = text
                .char_indices()
                .skip(1)
                .find(|(_, c)| matches!(c, '<' | '['))
                .map_or(text.len(), |(i, _)| i);
            if self.hidden.is_none() {
                self.visible |= !text[..end].trim().is_empty();
                emit(&text[..end])?;
            }
            text = &text[end..];
        }
        self.pending.drain(..len - text.len());
        Ok(true)
    }

    pub(super) fn finish(
        self,
        reason: Finish,
        mut emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<Finish> {
        if self.control || self.hidden.is_some() || (self.reasoned && !self.visible) {
            return Ok(Finish::Invalid);
        }
        if matches!(reason, Finish::Stop) && !self.pending.is_empty() {
            match self.pending.as_slice() {
                b"<" => emit("<")?,
                b"<|" => emit("<|")?,
                b"[" => emit("[")?,
                _ => return Ok(Finish::Invalid),
            }
        }
        Ok(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn template(source: &str) -> Result<Template> {
        let mut env = Environment::new();
        env.add_global("bos_token", "<s>");
        env.add_global("eos_token", "</s>");
        let mut chat = Template {
            env,
            controls: AhoCorasick::new(["<s>", "</s>", "[INST]", "<|turn|>", "<start_of_turn>"])?,
            bos: Some("<s>".into()),
            eos: Some("</s>".into()),
            system: true,
        };
        chat.compile(source.to_owned())?;
        Ok(chat)
    }

    fn prompt(messages: Vec<Value>) -> Prompt {
        Prompt {
            messages,
            tools: vec![],
            tool_choice: json!("auto"),
            context_tokens: 8192,
            max_tokens: 128,
            temperature: 0.0,
            top_p: 1.0,
        }
    }

    #[test]
    fn renders_the_real_turns_and_escapes_only_vocabulary_controls() -> Result<()> {
        let source = concat!(
            "{{ bos_token }}{% for m in messages %}{{ m.role }}:{{ m.content | trim }}{{ eos_token }}{% endfor %}",
            "{% if add_generation_prompt and tools is not defined and not enable_thinking %}answer{{ eos_token }}{% endif %}"
        );
        let chat = template(source)?;
        let mut request = prompt(vec![
            json!({"role":"system","content":"A"}),
            json!({"role":"system","content":"B"}),
            json!({"role":"user","content":"  hi [INST] <start_of_turn><|turn|> <tag>  "}),
            json!({"role":"assistant","content":"yes"}),
            json!({"role":"user","content":"接着呢？"}),
        ]);
        let body = "hi [\u{200b}INST] <\u{200b}start_of_turn><\u{200b}|turn|> <tag></s>assistant:yes</s>user:接着呢？</s>answer";
        assert_eq!(
            chat.prepare(&request)?.0,
            format!("system:A\n\nB</s>user:{body}")
        );
        request.tool_choice = json!("none");
        let mut chat = template(&format!(
            "{{% if messages[0].role=='system' %}}{{{{ raise_exception('unsupported') }}}}{{% endif %}}{source}"
        ))?;
        assert_eq!(chat.prepare(&request)?.0, format!("user:A\n\nB\n  {body}"));
        request.messages.truncate(2);
        assert_eq!(chat.prepare(&request)?.0, "user:A\n\nB</s>answer");
        chat.bos = None;
        chat.eos = None;
        assert_eq!(chat.prepare(&request)?.0, "<s>user:A\n\nB</s>answer</s>");
        Ok(())
    }

    #[test]
    fn an_interruption_keeps_the_unanswered_question_and_stop_note() -> Result<()> {
        let request = prompt(vec![
            json!({"role":"system","content":"Be brief."}),
            json!({"role":"user","content":"First."}),
            json!({"role":"user","content":"Stopped."}),
            json!({"role":"user","content":"Next."}),
            json!({"role":"assistant","content":"Reply."}),
            json!({"role":"user","content":"Last."}),
        ]);
        let body = "{{ m.role }}:{{ m.content }}|{% endfor %}";
        let turns = "{% for m in messages %}";
        let alternate = "{% if not loop.first and loop.previtem.role == m.role %}{{ raise_exception('alternate') }}{% endif %}";
        let strict = template(&[turns, alternate, body].concat())?;
        assert_eq!(
            strict.prepare(&request)?.0,
            "system:Be brief.|user:First.\n\nStopped.\n\nNext.|assistant:Reply.|user:Last.|"
        );
        let flexible = template(&[turns, body].concat())?;
        assert_eq!(
            flexible.prepare(&request)?.0,
            "system:Be brief.|user:First.|user:Stopped.|user:Next.|assistant:Reply.|user:Last.|"
        );
        Ok(())
    }

    #[test]
    fn templates_may_consume_system_switches_but_must_keep_the_instructions() -> Result<()> {
        let mut request = prompt(vec![
            json!({"role":"system","content":"Keep this. /no_think"}),
            json!({"role":"user","content":"Hello."}),
        ]);
        let chat = template(
            "{% for m in messages %}{{ m.content | replace('/no_think','') | trim }}{% endfor %}",
        )?;
        assert_eq!(chat.prepare(&request)?.0, "Keep this.Hello.");
        let dropping = template(
            "{% for m in messages %}{{ m.content | replace('/no_think','') | replace('Keep this.','') | trim }}{% endfor %}",
        )?;
        assert!(dropping.prepare(&request).is_err());
        request.messages[1]["content"] = json!("Hello. /no_think");
        assert!(chat.prepare(&request).is_err());
        Ok(())
    }

    #[test]
    fn refuses_dropped_history_tools_and_excessive_expansion() -> Result<()> {
        let mut request = prompt(vec![json!({"role":"user","content":"first"})]);
        for source in [
            "constant",
            "{{ 'x' * 50000000 }}",
            "{{ messages[0].content }}{{ 'x' * 4200000 }}",
        ] {
            assert!(template(source).is_err());
        }
        let chat = template("{{ messages[-1].content }}")?;
        request
            .messages
            .push(json!({"role":"user","content":"last"}));
        assert!(chat.prepare(&request).is_err());
        request.messages.remove(0);
        request.tools.push(json!({"name":"lookup"}));
        assert!(chat.prepare(&request).is_err());
        request.tools.clear();
        request.tool_choice = json!("required");
        assert!(chat.prepare(&request).is_err());
        request.tool_choice = json!("none");
        request.messages[0]["tool_calls"] = json!([{"id":"x"}]);
        assert!(chat.prepare(&request).is_err());
        Ok(())
    }

    #[test]
    fn private_channels_never_stream_even_at_token_boundaries() -> Result<()> {
        let mut emitted = String::new();
        let mut reply = Output::new("assistant\n");
        for byte in "三 < 5. <think>private</think>hello [THINK]private[/THINK]there. f <| x <|> y<|channel>thought\nprivate<channel|>".bytes() {
            reply.pending.push(byte);
            assert!(reply.push(&mut |s| {
                emitted.push_str(s);
                Ok(())
            })?);
        }
        assert_eq!(emitted, "三 < 5. hello there. f <| x <|> y");
        assert!(matches!(
            reply.finish(Finish::Stop, |_| panic!())?,
            Finish::Stop
        ));
        for (tail, reason) in [
            ("private", Finish::Length),
            ("private</think>", Finish::Stop),
        ] {
            let mut reply = Output::new("assistant\n<think>\n");
            reply.pending.extend_from_slice(tail.as_bytes());
            assert!(reply.push(&mut |_| panic!())?);
            assert!(matches!(
                reply.finish(reason, |_| panic!())?,
                Finish::Invalid
            ));
        }
        let mut reply = Output::new("<|channel|>analysis<|message|>prefill");
        reply.pending.extend_from_slice(b"private<|end|>OK");
        assert!(reply.push(&mut |s| {
            assert_eq!(s, "OK");
            Ok(())
        })?);
        assert!(matches!(
            reply.finish(Finish::Stop, |_| panic!())?,
            Finish::Stop
        ));
        let mut reply = Output {
            control: true,
            ..Output::default()
        };
        reply.pending.extend_from_slice(b"<|channel>");
        assert!(reply.push(&mut |_| panic!())?);
        reply.pending.extend_from_slice(b"unexpected");
        assert!(!reply.push(&mut |_| panic!())?);
        for guard in ["<tool_call>", "</think>"] {
            let mut reply = Output::default();
            reply.pending.extend_from_slice(guard.as_bytes());
            assert!(!reply.push(&mut |_| panic!())?);
        }
        Ok(())
    }
}

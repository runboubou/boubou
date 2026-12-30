//! Plain text chat driven by the embedded template and vocabulary.
use crate::protocol::{Decoded as Finish, MAX_PROMPT, Prompt};
use aho_corasick::{AhoCorasick, MatchKind};
use anyhow::{Context, Result, ensure};
use llama_cpp_2::{
    token::LlamaToken,
    token_type::{
        LlamaTokenAttr::{Control, Unknown, UserDefined},
        LlamaTokenAttrs,
    },
    vocab::LlamaVocab,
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

fn controls<'a>(
    source: &str,
    tokens: impl Iterator<Item = (LlamaTokenAttrs, bool, &'a [u8])>,
) -> Result<AhoCorasick> {
    let mut has_end = false;
    let mut markers = Vec::new();
    for (attr, eog, bytes) in tokens {
        has_end |= eog;
        if eog || attr.intersects(Control | Unknown) {
            markers.push(str::from_utf8(bytes)?);
        } else if attr.contains(UserDefined) {
            // llama.cpp matches USER_DEFINED before tokenization too. This
            // class also includes ordinary whitespace and non-chat text.
            let marker = str::from_utf8(bytes)?;
            if marker.chars().nth(1).is_some()
                && !marker.trim().is_empty()
                && source.contains(marker)
            {
                markers.push(marker);
            }
        }
    }
    ensure!(has_end, "Missing text vocabulary or end marker");
    let controls = AhoCorasick::builder()
        .match_kind(MatchKind::LeftmostLongest)
        .build(markers)?;
    ensure!(!controls.is_match(""), "Empty control token");
    Ok(controls)
}

impl Template {
    pub(super) fn new(
        mut env: Environment<'static>,
        source: String,
        vocab: &LlamaVocab<'_>,
        maximum: u32,
    ) -> Result<Self> {
        ensure!(
            (!vocab.should_add_bos() || vocab.bos().0 >= 0)
                && (!vocab.should_add_eos() || vocab.eos().0 >= 0)
                && (!vocab.should_add_sep() || vocab.sep().0 >= 0),
            "Missing automatic vocabulary marker"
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
        let controls = controls(
            &source,
            vocab.tokens().filter_map(|id| {
                Some((vocab.attr(id), vocab.is_eog(id), vocab.text(id)?.to_bytes()))
            }),
        )?;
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
        let empty_user = || Message {
            role: "user",
            content: String::new(),
        };
        // Settings-only counts and folded instructions need a user turn.
        if history.is_empty()
            || (system.is_some() && !self.system && messages[0].role == "assistant")
        {
            messages.insert(0, empty_user());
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
                content.push('\n');
                content.push_str(&messages[0].content);
                messages[0].content = content;
            }
        }
        for message in &mut messages {
            let mut rest = message.content.as_str();
            let mut escaped = String::new();
            // Resume inside a match so a second, overlapping marker is escaped too.
            while let Some(found) = self.controls.find(rest) {
                let mut marker = rest[found.start()..].chars();
                escaped.push_str(&rest[..found.start()]);
                escaped.push(marker.next().unwrap());
                escaped.push('\u{200b}');
                rest = marker.as_str();
            }
            if !escaped.is_empty() {
                escaped.push_str(rest);
                ensure!(!self.controls.is_match(&escaped), "Ambiguous control token");
                message.content = escaped;
            }
        }
        let result = self.render(&messages);
        // An app can open with a spoken line or leave consecutive turns
        // after cancellation. Retry a rejected history once in alternating
        // form. The synthetic turns never enter the stored conversation.
        if let Err(error) = &result {
            let count = messages.len();
            // Only join adjacent messages on an explicit template refusal.
            // A template that silently omitted an earlier turn must fail.
            if error
                .downcast_ref::<Error>()
                .is_some_and(|e| e.kind() == ErrorKind::InvalidOperation)
            {
                messages.dedup_by(|next, prev| {
                    if next.role != prev.role {
                        return false;
                    }
                    prev.content.push_str("\n\n");
                    prev.content.push_str(&next.content);
                    true
                });
            }
            let first = usize::from(messages[0].role == "system");
            let leading = messages[first].role == "assistant";
            let trailing = messages.last().unwrap().role == "assistant";
            if leading {
                messages.insert(first, empty_user());
            }
            if trailing {
                messages.push(empty_user());
            }
            if leading || trailing || messages.len() != count {
                return self.render(&messages);
            }
        }
        result
    }

    fn render(&self, messages: &[Message<'_>]) -> Result<(String, Output)> {
        // Absent tools and an empty list select different paths in some templates.
        let args = context!(messages => Serde(messages), enable_thinking => false);
        #[cfg(unix)]
        let args = context!(date_string => now("%d %b %Y")?, datetime => now("%b %d %Y")?, ..args);
        let template = self.env.get_template("chat")?;
        let render = |add_generation_prompt: bool| -> Result<String> {
            let mut text = template.render(context!(add_generation_prompt, ..args.clone()))?;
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
            Ok(text)
        };
        let text = render(true)?;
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
            let (_, tail) = rest
                .split_once(content)
                .context("Incomplete chat history")?;
            // A template may put the instructions inside the last user turn.
            if msg.role != "system" {
                rest = tail;
            }
        }
        let mut output = Output::new(rest, &self.controls);
        // Short or empty content may also match earlier template boilerplate.
        // Isolate the generated prefix in that case, if the template exposes it.
        if output.hidden.is_some()
            && messages
                .last()
                .is_some_and(|m| rest.contains(m.content.trim()))
            && let Ok(history) = render(false)
            && let Some(prefix) = text.strip_prefix(&history)
            && !prefix.trim().is_empty()
        {
            output = Output::new(prefix, &self.controls);
        }
        Ok((text, output))
    }
}

// Match the model's local date format. Only allow plain strftime
// directives, never platform extensions, modifiers or field widths.
#[cfg(unix)]
fn now(format: &str) -> Result<String, Error> {
    let invalid = || Error::new(ErrorKind::InvalidOperation, "Unsupported date format");
    if format.len() > 96 {
        return Err(invalid());
    }
    let mut bytes = format.bytes();
    while bytes.any(|b| b == b'%') {
        if !bytes
            .next()
            .is_some_and(|b| b"%aAbBcdDeFgGhHIjmMpRStTuUVwWxXyY".contains(&b))
        {
            return Err(invalid());
        }
    }
    let fmt = std::ffi::CString::new(format).map_err(|_| invalid())?;
    let mut bytes = [0u8; 100];
    let mut local = std::mem::MaybeUninit::uninit();
    // SAFETY: localtime_r initializes local on success. strftime receives a
    // checked, terminated format and the exact size of the output buffer.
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

pub(super) struct Output {
    controls: AhoCorasick,
    pending: Vec<u8>,
    control: bool,
    hidden: Option<&'static str>,
    reasoned: bool,
    visible: bool,
    newline: bool,
    assistant: Option<String>,
}

impl Output {
    fn new(prefix: &str, controls: &AhoCorasick) -> Self {
        // A template may prefill a thought despite enable_thinking=false.
        let hidden = REASONING.iter().find_map(|&(open, close)| {
            let (_, rest) = prefix.rsplit_once(open)?;
            (!rest.contains(close)).then_some(close)
        });
        // Only recognize an assistant header that the template just used
        // as one control. A fragment of a multi-token header is ambiguous.
        let prefix = prefix.trim_end();
        let assistant = controls.find_iter(prefix).last().and_then(|m| {
            let marker = &prefix[m.start()..];
            (m.end() == prefix.len()
                && marker.trim_matches(|c: char| !c.is_alphanumeric()) == "assistant")
                .then(|| marker.to_owned())
        });
        Self {
            controls: controls.clone(),
            pending: Vec::new(),
            control: false,
            hidden,
            reasoned: hidden.is_some(),
            visible: false,
            newline: false,
            assistant,
        }
    }

    pub(super) fn token(
        &mut self,
        vocab: &LlamaVocab<'_>,
        id: LlamaToken,
        emit: &mut impl FnMut(&str) -> Result<()>,
    ) -> Result<Option<Finish>> {
        let start = self.pending.len();
        vocab.token_to_piece_into(id, &mut self.pending, true, None);
        if start == 0 && self.restarts_turn(&self.pending) && vocab.attr(id).contains(Control) {
            self.pending.clear();
            return Ok(Some(Finish::Stop));
        }
        Ok((!self.push(start, emit)?).then_some(Finish::Invalid))
    }

    // Some models start a second assistant turn instead of emitting EOG.
    // Keep only the completed line, never a partial or hidden answer.
    fn restarts_turn(&self, token: &[u8]) -> bool {
        self.newline
            && self.visible
            && self.hidden.is_none()
            && !self.control
            && self
                .assistant
                .as_ref()
                .is_some_and(|m| m.as_bytes() == token)
    }

    // Keep only partial markers and UTF-8 between tokens, even inside long thoughts.
    fn push(&mut self, start: usize, emit: &mut impl FnMut(&str) -> Result<()>) -> Result<bool> {
        let marker = |s: &[u8]| {
            REASONING.iter().any(|(open, close)| {
                open.as_bytes().starts_with(s) || close.as_bytes().starts_with(s)
            })
        };
        // A control can complete a multi-token marker or follow buffered
        // punctuation. Only the bytes before the control may be prose.
        let control_start = if self.control { 0 } else { start };
        let piece = &self.pending[start..];
        if self
            .controls
            .find(piece)
            .is_some_and(|m| m.len() == piece.len())
        {
            if !marker(&self.pending) && !marker(piece) {
                return Ok(false);
            }
            self.control = true;
        }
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
            if marker(text.as_bytes()) || "<tool_call>".starts_with(text) {
                break;
            }
            let end = text
                .char_indices()
                .skip(1)
                .find(|(_, c)| matches!(c, '<' | '['))
                .map_or(text.len(), |(i, _)| i);
            if self.control && len - text.len() + end > control_start {
                return Ok(false);
            }
            if self.hidden.is_none() {
                self.visible |= !text[..end].trim().is_empty();
                self.newline = text[..end].ends_with('\n');
                emit(&text[..end])?;
            }
            text = &text[end..];
        }
        self.pending.drain(..len - text.len());
        Ok(true)
    }

    pub(super) fn finish(
        mut self,
        reason: Finish,
        mut emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<Finish> {
        if self.control || self.hidden.is_some() {
            return Ok(Finish::Invalid);
        }
        if matches!(reason, Finish::Stop) && !self.pending.is_empty() {
            let Ok(tail) = str::from_utf8(&self.pending) else {
                return Ok(Finish::Invalid);
            };
            self.visible |= !tail.trim().is_empty();
            emit(tail)?;
        }
        if self.reasoned && !self.visible {
            return Ok(Finish::Invalid);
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

    #[cfg(unix)]
    #[test]
    fn date_formats_allow_literal_separators_without_format_modifiers() -> Result<()> {
        let date = now("%B %d, %Y")?;
        assert!(date.contains(", "));
        assert!(template("{{ strftime_now('%B %d, %Y') }} {{ messages[-1].content }}").is_ok());
        for invalid in ["%", "%Q", "%99999Y", "%Y\0"] {
            assert!(now(invalid).is_err());
        }
        Ok(())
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
    fn an_app_can_open_with_a_line_before_the_first_question() -> Result<()> {
        let mut request = prompt(vec![
            json!({"role":"system","content":"Be brief."}),
            json!({"role":"assistant","content":"Welcome."}),
            json!({"role":"user","content":"Where?"}),
        ]);
        let strict = template(concat!(
            "{% for m in messages %}",
            "{% if (m.role == 'user') != (loop.index0 % 2 == 0) or messages[-1].role != 'user' %}",
            "{{ raise_exception('alternate') }}{% endif %}{{ m.role }}:{{ m.content }}|{% endfor %}",
        ))?;
        assert_eq!(
            strict.prepare(&request)?.0,
            "user:Be brief.\n|assistant:Welcome.|user:Where?|"
        );
        request.messages.pop();
        assert_eq!(
            strict.prepare(&request)?.0,
            "user:Be brief.\n|assistant:Welcome.|user:|"
        );
        let flexible =
            template("{% for m in messages %}{{ m.role }}:{{ m.content }}|{% endfor %}")?;
        assert_eq!(
            flexible.prepare(&request)?.0,
            "system:Be brief.|assistant:Welcome.|"
        );
        request.messages.remove(0);
        assert_eq!(
            strict.prepare(&request)?.0,
            "user:|assistant:Welcome.|user:|"
        );
        Ok(())
    }

    #[test]
    fn the_template_decides_where_to_render_the_instructions() -> Result<()> {
        let chat = template(concat!(
            "{% set sys = messages[0].role == 'system' %}",
            "{% for m in messages[1:] if sys %}{% if loop.last %}{{ messages[0].content }} {% endif %}{{ m.content }} {% endfor %}",
            "{% if not sys %}{{ messages[0].content }}{% endif %}",
        ))?;
        let request = prompt(vec![
            json!({"role":"system","content":"Rule"}),
            json!({"role":"user","content":"A"}),
            json!({"role":"assistant","content":"B"}),
            json!({"role":"user","content":"C"}),
        ]);
        assert_eq!(chat.prepare(&request)?.0, "A B Rule C ");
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

    impl Output {
        fn feed(&mut self, piece: &[u8], mut emit: impl FnMut(&str) -> Result<()>) -> Result<bool> {
            let start = self.pending.len();
            self.pending.extend_from_slice(piece);
            self.push(start, &mut emit)
        }
    }

    #[test]
    fn template_defined_controls_are_reserved_in_both_directions() -> Result<()> {
        let source = "<|im_start|> {{ messages[0].content }}\n";
        let mut chat = template(source)?;
        let tokens = [
            (Control, "</s>"),
            (Control, "<<|im_start|>"),
            (Unknown, "<unk>"),
            (UserDefined, "<|im_start|>"),
            (UserDefined, "<code>"),
            (UserDefined, "|"),
            (UserDefined, "\n"),
            (UserDefined, " "),
        ];
        chat.controls = controls(
            source,
            tokens
                .into_iter()
                .map(|(attr, s)| (LlamaTokenAttrs(attr.into()), s == "</s>", s.as_bytes())),
        )?;
        assert!(!chat.controls.is_match("a|b"));
        let request = prompt(vec![
            json!({"role":"user","content":"<<|im_start|> <unk>\n<code>"}),
        ]);
        let (text, mut reply) = chat.prepare(&request)?;
        assert_eq!(
            text,
            "<|im_start|> <\u{200b}<\u{200b}|im_start|> <\u{200b}unk>\n<code>"
        );
        assert!(reply.feed(b"\n", |s| {
            assert_eq!(s, "\n");
            Ok(())
        })?);
        assert!(!reply.feed(b"<|im_start|>", |_| panic!())?);
        Ok(())
    }

    #[test]
    fn punctuation_around_private_text_counts_as_an_answer() -> Result<()> {
        let controls = AhoCorasick::new(["<think>", "</think>"])?;
        for tail in ["<", "<a", "[T", "<|"] {
            let mut reply = Output::new("assistant\n", &controls);
            let mut text = String::new();
            let mut emit = |piece: &str| {
                text.push_str(piece);
                Ok(())
            };
            for piece in ["<think>", "private<", "</think>", " ", tail] {
                assert!(reply.feed(piece.as_bytes(), &mut emit)?);
            }
            assert!(matches!(reply.finish(Finish::Stop, emit)?, Finish::Stop));
            assert_eq!(text, format!(" {tail}"));
        }
        let mut reply = Output::new("", &controls);
        assert!(reply.feed(b"<a", |_| panic!())?);
        let mut text = String::new();
        assert!(reply.feed(b"<think>", |s| {
            text.push_str(s);
            Ok(())
        })?);
        assert_eq!(text, "<a");
        Ok(())
    }

    #[test]
    fn prefill_ignores_instruction_text_before_the_last_user_message() -> Result<()> {
        let chat = template(
            "user mentions <think> {{ messages[-1].content }}{% if add_generation_prompt %}assistant{% endif %}",
        )?;
        let request = prompt(vec![json!({"role":"user","content":"user"})]);
        let (_, mut reply) = chat.prepare(&request)?;
        let mut text = String::new();
        assert!(reply.feed(b"answer", |s| {
            text.push_str(s);
            Ok(())
        })?);
        assert_eq!(text, "answer");
        Ok(())
    }

    #[test]
    fn only_a_repeated_assistant_header_after_a_visible_line_ends_the_turn() -> Result<()> {
        let controls = AhoCorasick::new(["<|assistant|>", "<|user|>", "<|im_start|>"])?;
        let marker = b"<|assistant|>";
        let mut out = Output::new("<|end|>\n<|assistant|>\n", &controls);
        assert!(!out.restarts_turn(marker));
        assert!(out.feed(b"Amber", |_| Ok(()))?);
        assert!(!out.restarts_turn(marker));
        assert!(out.feed(b"\n", |_| Ok(()))?);
        assert!(out.restarts_turn(marker));
        assert!(!out.restarts_turn(b"<|user|>"));
        assert!(out.feed(b"<think>", |_| panic!())?);
        assert!(!out.restarts_turn(marker));
        let mut multi = Output::new("<|im_start|>assistant\n", &controls);
        assert!(multi.feed(b"Amber\n", |_| Ok(()))?);
        assert!(!multi.restarts_turn(b"<|im_start|>"));
        Ok(())
    }

    #[test]
    fn private_channels_never_stream_even_at_token_boundaries() -> Result<()> {
        let mut emitted = String::new();
        let controls = AhoCorasick::new(["<|channel>", "<|start|>", "<unk>"])?;
        let mut reply = Output::new("assistant\n", &controls);
        for byte in "三 < 5. <think>private</think>hello [THINK]private[/THINK]there. f <| x <|> y<|channel>thought\nprivate<channel|>".bytes() {
            assert!(reply.feed(&[byte], |s| {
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
            let mut reply = Output::new("assistant\n<think>\n", &controls);
            assert!(reply.feed(tail.as_bytes(), |_| panic!())?);
            assert!(matches!(
                reply.finish(reason, |_| panic!())?,
                Finish::Invalid
            ));
        }
        let mut reply = Output::new("<|channel|>analysis<|message|>prefill", &controls);
        assert!(reply.feed(b"private<|end|>OK", |s| {
            assert_eq!(s, "OK");
            Ok(())
        })?);
        assert!(matches!(
            reply.finish(Finish::Stop, |_| panic!())?,
            Finish::Stop
        ));
        let mut reply = Output::new("", &controls);
        assert!(reply.feed(b"<|channel>", |_| panic!())?);
        assert!(!reply.feed(b"unexpected", |_| panic!())?);
        for guard in ["<tool_call>", "</think>", "<|start|>", "<unk>"] {
            let mut reply = Output::new("", &controls);
            assert!(!reply.feed(guard.as_bytes(), |_| panic!())?);
        }
        Ok(())
    }
}

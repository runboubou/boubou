//! Plain text chat driven by the embedded template and vocabulary.
#[path = "text/output.rs"]
mod output;
use crate::protocol::{MAX_PROMPT, Prompt};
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
pub(super) use output::Output;
use serde::Serialize;

pub(super) struct Template {
    format: Format,
    controls: AhoCorasick,
    channels: Vec<Channel>,
    system: bool,
}

struct Format {
    env: Environment<'static>,
    bos: Option<String>,
    eos: Option<String>,
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'a str,
    content: String,
}

fn is_control(controls: &AhoCorasick, piece: &[u8]) -> bool {
    controls.find(piece).is_some_and(|m| m.len() == piece.len())
}

fn controls<'a>(
    rendered: &str,
    tokens: impl Iterator<Item = (LlamaTokenAttrs, bool, &'a [u8])>,
) -> Result<(AhoCorasick, Vec<Channel>)> {
    let mut has_end = false;
    let mut markers = Vec::new();
    let mut channels = Vec::new();
    for (attr, eog, bytes) in tokens {
        has_end |= eog;
        // A generated close must be distinct from ordinary text. EOG ends
        // decoding before the output reader sees the token.
        if !eog && attr.intersects(Control | UserDefined) {
            channels.extend(
                CHANNELS
                    .iter()
                    .copied()
                    .filter(|(_, close)| close.as_bytes() == bytes),
            );
        }
        // Generation stops by ID. Only special-token spellings need
        // escaping on input. An ordinary token such as "$" can end output.
        if attr.intersects(Control | Unknown) || (eog && attr.contains(UserDefined)) {
            markers.push(str::from_utf8(bytes)?);
        } else if attr.contains(UserDefined) {
            // llama.cpp matches USER_DEFINED before tokenization too. This
            // class also includes ordinary whitespace and non-chat text.
            let marker = str::from_utf8(bytes)?;
            if marker.chars().nth(1).is_some()
                && !marker.trim().is_empty()
                && (rendered.contains(marker)
                    || matches!(marker, "<tool_response>" | "</tool_response>")
                    || CHANNELS.iter().any(|&(open, close)| {
                        marker == open
                            || marker == close
                            || (marker.starts_with("<|")
                                && marker.ends_with('>')
                                && open.contains(marker))
                    }))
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
    Ok((controls, channels))
}

// Transformers marks training spans with generation blocks. Like llama.cpp,
// ignore the tags during inference. Turn only real statements into comments
// so whitespace controls, raw blocks and quoted examples stay intact.
fn inference_source(source: String, syntax: &SyntaxConfig) -> Result<String> {
    use minijinja::machinery::{Token, tokenize};

    if !source.contains("endgeneration") {
        return Ok(source);
    }
    let mut bytes = source.as_bytes().to_vec();
    let mut tokens = tokenize(&source, false, syntax.clone());
    while let Some(item) = tokens.next() {
        if let (Token::BlockStart, start) = item?
            && let Some((Token::Ident("generation" | "endgeneration"), _)) =
                tokens.next().transpose()?
            && let Some((Token::BlockEnd, end)) = tokens.next().transpose()?
        {
            bytes[start.start_offset as usize + 1] = b'#';
            bytes[end.end_offset as usize - 2] = b'#';
        }
    }
    Ok(String::from_utf8(bytes)?)
}

impl Template {
    pub(super) fn new(
        mut env: Environment<'static>,
        source: String,
        vocab: &LlamaVocab<'_>,
        initial_context: u32,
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
        let format = Format {
            env,
            bos: vocab.should_add_bos().then_some(bos),
            eos: vocab.should_add_eos().then_some(eos),
        };
        let (template, rendered) = Self::compile(
            format,
            source,
            vocab.tokens().filter_map(|id| {
                Some((vocab.attr(id), vocab.is_eog(id), vocab.text(id)?.to_bytes()))
            }),
        )?;
        let count = vocab.tokenize(rendered.as_bytes(), true, true).len();
        ensure!(
            (1..initial_context as usize).contains(&count),
            "Unusable chat template"
        );
        Ok(template)
    }

    fn compile<'a>(
        mut format: Format,
        source: String,
        tokens: impl Iterator<Item = (LlamaTokenAttrs, bool, &'a [u8])>,
    ) -> Result<(Self, String)> {
        // MiniJinja 3 charges both instructions and intermediate values.
        // Also cap the completed string before it reaches the tokenizer.
        format.env.set_fuel(Some(524_288));
        format.env.set_recursion_limit(64);
        format.env.set_syntax(
            SyntaxConfig::builder()
                .trim_blocks(true)
                .lstrip_blocks(true)
                .build()?,
        );
        format
            .env
            .add_function("raise_exception", |_: &str| -> Result<(), Error> {
                Err(Error::new(
                    ErrorKind::InvalidOperation,
                    "Unsupported message sequence",
                ))
            });
        #[cfg(unix)]
        format.env.add_function("strftime_now", now);
        let source = inference_source(source, format.env.syntax())?;
        format.env.add_template_owned("chat", source)?;
        let probes = ["bb_user_7", "bb_system_5", "bb_assistant_3"];
        let user = || Message {
            role: "user",
            content: probes[0].into(),
        };
        let (rendered, start) = format.render(&[user()])?;
        let system = Message {
            role: "system",
            content: probes[1].into(),
        };
        let assistant = Message {
            role: "assistant",
            content: probes[2].into(),
        };
        // Discover role markers in the active format. A template may build
        // them dynamically or mention unrelated XML in an unused tools branch.
        let instructions = format.render(&[system, user()]).ok();
        let history = format.render(&[user(), assistant, user()]).ok();
        // Compare the generation prompt with a completed turn. Do not
        // stream a recipient or channel envelope as ordinary answer text.
        if let Some((past, _)) = &history
            && let Some((head, _)) = past.split_once(probes[2])
        {
            for header in [
                " to=user<|message|>",
                "<|channel|>final<|message|>",
                ">>>all\n",
            ] {
                ensure!(
                    !head.ends_with(header) || rendered.ends_with(header),
                    "Unsupported assistant output header"
                );
            }
        }
        let mut sample = rendered.clone();
        for (text, _) in instructions.iter().chain(&history) {
            sample.push('\0');
            sample.push_str(text);
        }
        // Only template text can declare a marker. The example messages
        // themselves contain ordinary words such as "user".
        for probe in probes {
            sample = sample.replace(probe, "\0");
        }
        let (controls, channels) = controls(&sample, tokens)?;
        // The isolated probe must reject an ambiguous default before publication.
        output::prefill(&rendered[start..], &controls, &channels)?;
        Ok((
            Self {
                format,
                controls,
                channels,
                system: instructions.is_some(),
            },
            rendered,
        ))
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
        let (text, start) = self.format.render(messages)?;
        let output = Output::new(&text[start..], &self.controls, &self.channels)?;
        Ok((text, output))
    }
}

impl Format {
    fn render(&self, messages: &[Message<'_>]) -> Result<(String, usize)> {
        // Absent tools and an empty list select different paths in some templates.
        let args = context!(enable_thinking => false, add_generation_prompt => true);
        #[cfg(unix)]
        let args = context!(date_string => now("%d %b %Y")?, datetime => now("%b %d %Y")?, ..args);
        let template = self.env.get_template("chat")?;
        let render = |messages: &[Message<'_>]| -> Result<String> {
            let mut text =
                template.render(context!(messages => Serde(messages), ..args.clone()))?;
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
        let text = render(messages)?;
        if let [msg] = messages
            && msg.role == "user"
            && let Some((_, rest)) = text.split_once(msg.content.trim())
            && !rest.contains(msg.content.trim())
        {
            let start = text.len() - rest.len();
            return Ok((text, start));
        }
        // Short turns can match boilerplate. Discover the actual order with
        // distinct content, then match each turn in the real prompt.
        let marked: Vec<_> = messages
            .iter()
            .enumerate()
            .map(|(i, msg)| Message {
                role: msg.role,
                content: format!("bb_turn_{i}_7"),
            })
            .collect();
        let shape = render(&marked)?;
        let start = after_history(template.source(), &text, messages, &shape, &marked)?;
        Ok((text, start))
    }
}

fn after_history(
    source: &str,
    text: &str,
    messages: &[Message<'_>],
    mut shape: &str,
    marked: &[Message<'_>],
) -> Result<usize> {
    let missing = "Incomplete chat history";
    let mut turns: Vec<_> = marked.iter().zip(messages).collect();
    // Only instructions may move, for example into the last user turn.
    if marked[0].role == "system" {
        let (mut before, _) = shape.split_once(&marked[0].content).context(missing)?;
        let mut at = 0;
        for tag in &marked[1..] {
            let Some((_, tail)) = before.split_once(&tag.content) else {
                break;
            };
            before = tail;
            at += 1;
        }
        turns[..=at].rotate_left(1);
    }

    let mut rest = text;
    for (tag, msg) in turns {
        // Never take the ending from the probe. A conditional prefill may
        // itself end with the user input, even a single '>'.
        let (gap, next) = shape.split_once(&tag.content).context(missing)?;
        shape = next;
        let body = rest.strip_prefix(gap).unwrap_or(rest);
        if let Some(tail) = body.strip_prefix(&msg.content) {
            rest = tail;
            continue;
        }
        let content = msg.content.trim();
        if msg.role == "system" && !body.trim_start().starts_with(content) {
            // Preserve the surrounding instructions, paths and URLs.
            let plain: String = content
                .split_inclusive(char::is_whitespace)
                .map(|word| {
                    let flag = word.trim_end();
                    if matches!(flag, "/no_think" | "/think" | "/system_override")
                        && source.contains(flag)
                    {
                        &word[flag.len()..]
                    } else {
                        word
                    }
                })
                .collect();
            if plain != content
                && let Some((_, tail)) = body.split_once(plain.trim())
            {
                rest = tail;
                continue;
            }
        }
        rest = body.split_once(content).context(missing)?.1;
    }
    Ok(text.len() - rest.len())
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

type Channel = (&'static str, &'static str);

const TOOL_CALL: Channel = ("<tool_call>", "</tool_call>");
const CHANNELS: &[Channel] = &[
    ("<think>", "</think>"),
    ("<thought>", "</thought>"),
    ("<analysis>", "</analysis>"),
    ("[THINK]", "[/THINK]"),
    ("<mm:think>", "</mm:think>"),
    ("<|channel>thought", "<channel|>"),
    ("<|channel|>analysis<|message|>", "<|end|>"),
    TOOL_CALL,
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    pub(super) fn with_tokens(
        source: &str,
        tokens: &[(llama_cpp_2::token_type::LlamaTokenAttr, &str)],
    ) -> Result<Template> {
        let mut env = Environment::new();
        env.add_global("bos_token", "<s>");
        env.add_global("eos_token", "</s>");
        let format = Format {
            env,
            bos: Some("<s>".into()),
            eos: Some("</s>".into()),
        };
        Ok(Template::compile(
            format,
            source.to_owned(),
            tokens
                .iter()
                .map(|&(attr, s)| (LlamaTokenAttrs(attr.into()), s == "</s>", s.as_bytes())),
        )?
        .0)
    }

    pub(super) fn template(source: &str) -> Result<Template> {
        with_tokens(
            source,
            &["<s>", "</s>", "[INST]", "<|turn|>", "<start_of_turn>"].map(|s| (Control, s)),
        )
    }

    pub(super) fn prompt(messages: Vec<Value>) -> Prompt {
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
    fn normal_end_tokens_are_not_input_controls() -> Result<()> {
        use llama_cpp_2::token_type::LlamaTokenAttr::Normal;
        let (markers, _) = controls(
            "",
            [(Normal, "$"), (UserDefined, "<end>"), (Control, "</s>")]
                .into_iter()
                .map(|(attr, text)| (LlamaTokenAttrs(attr.into()), true, text.as_bytes())),
        )?;
        assert!(!markers.is_match("$5"));
        assert!(markers.is_match("<end>") && markers.is_match("</s>"));
        Ok(())
    }

    #[test]
    fn generation_annotations_preserve_whitespace_and_literal_text() -> Result<()> {
        let chat = template(concat!(
            "{{ '{% generation %}' }}   {%- generation -%}  ",
            "{{ messages[0].content }}{% endgeneration %}\n",
            "{% raw %}{% endgeneration %}{% endraw %}"
        ))?;
        let request = prompt(vec![json!({"role":"user","content":"答"})]);
        assert_eq!(
            chat.prepare(&request)?.0,
            "{% generation %}答{% endgeneration %}"
        );
        assert!(
            template("{% generation bad %}{{ messages[0].content }}{% endgeneration %}").is_err()
        );
        Ok(())
    }

    #[test]
    fn rejects_required_output_headers_but_allows_prefilled_ones() {
        let turns = concat!(
            "{% for m in messages %}<|start|>{{ m.role }}",
            "{% if m.role == 'assistant' %}HEADER{% endif %}",
            "{{ m.content }}<|eot|>{% endfor %}<|start|>assistant"
        );
        for (prefill, rest) in [
            ("", " to=user<|message|>"),
            ("", "<|channel|>final<|message|>"),
            (">>>", "all\n"),
        ] {
            let source = turns.replace("HEADER", &format!("{prefill}{rest}"));
            let check = |suffix: &str| {
                template(&format!(
                    "{source}{prefill}{{% if add_generation_prompt %}}{suffix}{{% endif %}}"
                ))
            };
            assert!(check("").is_err());
            assert!(check(rest).is_ok());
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
        chat.format.bos = None;
        chat.format.eos = None;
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
        request.messages[1]["content"] = json!("Hello.");
        request.messages[0]["content"] = json!("Read /srv/no_think/config.");
        assert!(chat.prepare(&request).is_err());
        // A switch can change the preamble and still appear in the message.
        request.messages[0]["content"] = json!("Keep /think here.");
        let literal = template(
            "{% if '/think' in messages[0].content %}Mode: {% endif %}{% for m in messages %}{{ m.content }}{% endfor %}",
        )?;
        assert_eq!(
            literal.prepare(&request)?.0,
            "Mode: Keep /think here.Hello."
        );
        Ok(())
    }

    #[test]
    fn boilerplate_cannot_stand_in_for_a_dropped_turn() -> Result<()> {
        let chat = template("Q&A user: {{ messages[-1].content }}\nassistant:")?;
        let mut request = prompt(vec![
            json!({"role":"user","content":"Q"}),
            json!({"role":"assistant","content":"A"}),
            json!({"role":"user","content":"Next?"}),
        ]);
        assert!(chat.prepare(&request).is_err());
        request.messages.drain(..2);
        assert_eq!(chat.prepare(&request)?.0, "Q&A user: Next?\nassistant:");
        request
            .messages
            .insert(0, json!({"role":"system","content":"A"}));
        assert_eq!(chat.prepare(&request)?.0, "Q&A user: A\nNext?\nassistant:");
        let user_only = template(
            "assistant {% for m in messages %}{% if m.role == 'user' %}{{ m.content }}{% endif %}{% endfor %}",
        )?;
        let opening = prompt(vec![json!({"role":"assistant","content":"assistant"})]);
        assert!(user_only.prepare(&opening).is_err());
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
        // An export can prefill a tool request without declaring any tools.
        assert!(template("{{ messages[0].content }}assistant:<tool_call>").is_err());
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
}

//! Convert a token stream into one visible assistant turn.
use super::{CHANNELS, Channel, TOOL_CALL, is_control, prefilled};
use crate::protocol::Decoded as Finish;
use aho_corasick::AhoCorasick;
use anyhow::Result;
use llama_cpp_2::{
    token::LlamaToken,
    token_type::LlamaTokenAttr::{Control, UserDefined},
    vocab::LlamaVocab,
};

pub(in crate::model) struct Output {
    controls: AhoCorasick,
    channels: Vec<Channel>,
    pending: Vec<u8>,
    control: bool,
    hidden: Option<&'static str>,
    reasoned: bool,
    visible: bool,
    newline: bool,
    assistant: Option<String>,
}

impl Output {
    pub(super) fn new(prefix: &str, controls: &AhoCorasick, channels: &[Channel]) -> Self {
        // A conditional prefix can start a thought, including some prefilled
        // text, even when the startup examples did not open the channel.
        let mut channels = channels.to_vec();
        let active = CHANNELS.iter().copied().find(|&c| prefilled(prefix, c));
        if let Some(channel) = active
            && !channels.contains(&channel)
        {
            channels.push(channel);
        }
        let hidden = active.map(|(_, close)| close);
        // Only recognize an assistant header that the template just used
        // as one control. A fragment of a multi-token header is ambiguous.
        // A template can put a thought immediately after the header.
        let assistant = controls
            .find_iter(prefix)
            .filter_map(|m| {
                let marker = &prefix[m.range()];
                let role = marker.trim_matches(|c: char| !c.is_alphanumeric());
                if !role.eq_ignore_ascii_case("assistant") {
                    return None;
                }
                let tail = prefix[m.end()..].trim_start();
                (tail.is_empty() || CHANNELS.iter().any(|(open, _)| tail.starts_with(open)))
                    .then_some(marker)
            })
            .last()
            .map(str::to_owned);
        Self {
            controls: controls.clone(),
            channels,
            pending: Vec::new(),
            control: false,
            hidden,
            reasoned: hidden.is_some(),
            visible: false,
            newline: false,
            assistant,
        }
    }

    pub(in crate::model) fn token(
        &mut self,
        vocab: &LlamaVocab<'_>,
        id: LlamaToken,
        emit: &mut impl FnMut(&str) -> Result<()>,
    ) -> Result<Option<Finish>> {
        let start = self.pending.len();
        vocab.token_to_piece_into(id, &mut self.pending, true, None);
        if start == 0
            && self.restarts_turn(&self.pending)
            && vocab.attr(id).intersects(Control | UserDefined)
        {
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
            self.channels.iter().any(|(open, close)| {
                open.as_bytes().starts_with(s) || close.as_bytes().starts_with(s)
            })
        };
        // A control can complete a multi-token marker or follow buffered
        // punctuation. Only the bytes before the control may be prose.
        let control_start = if self.control { 0 } else { start };
        let piece = &self.pending[start..];
        if is_control(&self.controls, piece) {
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
            if let Some(&(open, close)) = self
                .channels
                .iter()
                .find(|(open, _)| text.starts_with(open))
            {
                if self.hidden.is_some() || (open, close) == TOOL_CALL {
                    return Ok(false);
                }
                self.control = false;
                self.hidden = Some(close);
                self.reasoned = true;
                text = &text[open.len()..];
                continue;
            }
            if let Some(&(_, close)) = self
                .channels
                .iter()
                .find(|(_, close)| text.starts_with(close))
            {
                if self.hidden != Some(close) {
                    return Ok(false);
                }
                self.control = false;
                self.hidden = None;
                text = &text[close.len()..];
                continue;
            }
            if marker(text.as_bytes()) {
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

    pub(in crate::model) fn finish(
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
    use super::super::{
        Template, controls,
        tests::{prompt, template, with_tokens},
    };
    use super::*;
    use llama_cpp_2::token_type::{LlamaTokenAttr::Unknown, LlamaTokenAttrs};
    use serde_json::json;

    impl Output {
        fn feed(&mut self, piece: &[u8], mut emit: impl FnMut(&str) -> Result<()>) -> Result<bool> {
            let start = self.pending.len();
            self.pending.extend_from_slice(piece);
            self.push(start, &mut emit)
        }
    }

    #[test]
    fn template_defined_controls_are_reserved_in_both_directions() -> Result<()> {
        let source =
            "{% if tools %}<code>{% endif %}{{ '<|im_' + 'start|>' }} {{ messages[0].content }}\n";
        let tokens = [
            (Control, "</s>"),
            (Control, "<<|im_start|>"),
            (Unknown, "<unk>"),
            (UserDefined, "<|im_start|>"),
            (UserDefined, "<code>"),
            (UserDefined, "user"),
            (UserDefined, "|"),
            (UserDefined, "\n"),
            (UserDefined, " "),
        ];
        let chat = with_tokens(source, &tokens)?;
        assert!(!chat.controls.is_match("<code>"));
        assert!(!chat.controls.is_match("user"));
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
            let mut reply = Output::new("assistant\n", &controls, CHANNELS);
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
        let mut reply = Output::new("", &controls, CHANNELS);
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
        let chat = template("user mentions <think> {{ messages[-1].content }} assistant")?;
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
    fn prefill_starts_after_the_last_turn_not_a_matching_instruction() -> Result<()> {
        let request = prompt(vec![
            json!({"role":"system","content":"Never write <think>."}),
            json!({"role":"user","content":"Never"}),
        ]);
        let turns = "{% for m in messages %}{{ m.role }}:{{ m.content }}|{% endfor %}";
        // Neither template exposes a separate generation prefix.
        for (prefix, hidden) in [("", None), ("<think>\n", Some("</think>"))] {
            let source = format!("{turns}assistant:{prefix}{{# </think> #}}");
            assert_eq!(template(&source)?.prepare(&request)?.1.hidden, hidden);
        }
        Ok(())
    }

    #[test]
    fn a_turn_can_prefill_a_channel_absent_from_startup_samples() -> Result<()> {
        let chat = template(concat!(
            "{% for m in messages %}{{ m.role }}: {{ m.content }}{% endfor %}",
            "{% if add_generation_prompt %}assistant:{% if messages[0].content == '/think' %}<think>\nA prefilled thought.\n{% endif %}{% endif %}",
        ))?;
        let request = prompt(vec![
            json!({"role":"system","content":"/think"}),
            json!({"role":"user","content":"Answer."}),
        ]);
        let (_, mut reply) = chat.prepare(&request)?;
        let mut answer = String::new();
        assert!(reply.feed(b"private</think>Blue", |piece| {
            answer.push_str(piece);
            Ok(())
        })?);
        assert_eq!(answer, "Blue");
        let (_, mut reply) = chat.prepare(&request)?;
        assert!(reply.feed(b"private", |_| panic!("hidden output escaped"))?);
        assert!(matches!(
            reply.finish(Finish::Stop, |_| panic!())?,
            Finish::Invalid
        ));
        Ok(())
    }

    #[test]
    fn a_channel_header_can_span_several_registered_tokens() -> Result<()> {
        for attr in [Control, UserDefined] {
            let chat = with_tokens(
                "{{ messages[0].content }} assistant:",
                &[
                    (Control, "</s>"),
                    (attr, "<|channel|>"),
                    (attr, "<|message|>"),
                    (attr, "<|end|>"),
                ],
            )?;
            let request = prompt(vec![json!({"role":"user","content":"Go."})]);
            let (_, mut reply) = chat.prepare(&request)?;
            for piece in [
                "<|channel|>",
                "analysis",
                "<|message|>",
                "private",
                "<|end|>",
            ] {
                assert!(reply.feed(piece.as_bytes(), |_| panic!("unexpected visible token"))?);
            }
            let mut visible = String::new();
            assert!(reply.feed(b"Blue", |s| {
                visible.push_str(s);
                Ok(())
            })?);
            assert_eq!(visible, "Blue");
        }
        Ok(())
    }

    #[test]
    fn a_prefilled_thought_stays_hidden_until_its_closing_tag() -> Result<()> {
        let chat = template(
            "{{ messages[0].content }}{% if add_generation_prompt %}[|assistant|]<thought>\n{% endif %}",
        )?;
        let request = prompt(vec![json!({"role":"user","content":"Add."})]);
        let (_, mut reply) = chat.prepare(&request)?;
        for part in ["private", "</tho", "ught>"] {
            assert!(reply.feed(part.as_bytes(), |_| panic!("unexpected output"))?);
        }
        let mut answer = String::new();
        assert!(reply.feed(b"12", |s| {
            answer.push_str(s);
            Ok(())
        })?);
        assert_eq!(answer, "12");
        assert!(matches!(
            reply.finish(Finish::Stop, |_| panic!())?,
            Finish::Stop
        ));
        Ok(())
    }

    #[test]
    fn undeclared_channel_tags_are_ordinary_text() -> Result<()> {
        let body = "{{ messages[0].content }}\nassistant:";
        let request = prompt(vec![json!({"role":"user","content":"Hi."})]);
        let run = |chat: &Template, reply: &str| -> Result<(bool, String)> {
            let (_, mut output) = chat.prepare(&request)?;
            let mut text = String::new();
            let mut valid = true;
            for byte in reply.bytes() {
                valid &= output.feed(&[byte], |s| {
                    text.push_str(s);
                    Ok(())
                })?;
            }
            Ok((valid, text))
        };
        let plain = template(&format!("{body}<|end|>{{# <analysis> #}}"))?;
        for &(open, close) in CHANNELS {
            let reply = format!("{open}Blue{close} sky.");
            assert_eq!(run(&plain, &reply)?, (true, reply.clone()));
            let declared = template(&format!(
                "{{{{ messages[0].content }}}}{open}{close}assistant:"
            ))?;
            let registered = with_tokens(body, &[(Control, "</s>"), (UserDefined, open)])?;
            for chat in [declared, registered] {
                let (valid, text) = run(&chat, &reply)?;
                assert_eq!(valid, (open, close) != TOOL_CALL);
                assert!(!valid || text == " sky.", "{open}: {text}");
            }
        }
        Ok(())
    }

    #[test]
    fn only_a_repeated_assistant_header_after_a_visible_line_ends_the_turn() -> Result<()> {
        // Exports may register chat headers as USER_DEFINED instead of CONTROL.
        let controls = controls(
            "<|assistant|><|user|><|im_start|>",
            [
                (Control, "</s>"),
                (UserDefined, "<|assistant|>"),
                (Control, "<｜Assistant｜>"),
                (Control, "<|user|>"),
                (Control, "<|im_start|>"),
            ]
            .into_iter()
            .map(|(attr, s)| (LlamaTokenAttrs(attr.into()), s == "</s>", s.as_bytes())),
        )?;
        let marker = b"<|assistant|>";
        let mut out = Output::new("<|end|>\n<|assistant|>\n", &controls, CHANNELS);
        assert!(!out.restarts_turn(marker));
        assert!(out.feed(b"Amber", |_| Ok(()))?);
        assert!(!out.restarts_turn(marker));
        assert!(out.feed(b"\n", |_| Ok(()))?);
        assert!(out.restarts_turn(marker));
        assert!(!out.restarts_turn(b"<|user|>"));
        assert!(out.feed(b"<think>", |_| panic!())?);
        assert!(!out.restarts_turn(marker));
        let mut multi = Output::new("<|im_start|>assistant\n", &controls, CHANNELS);
        assert!(multi.feed(b"Amber\n", |_| Ok(()))?);
        assert!(!multi.restarts_turn(b"<|im_start|>"));
        for prefix in [
            "<｜Assistant｜>",
            "<｜Assistant｜><think>\n",
            "<｜Assistant｜><think></think>",
            "<think></think><｜Assistant｜>",
        ] {
            let mut reply = Output::new(prefix, &controls, CHANNELS);
            if prefix.ends_with("<think>\n") {
                assert!(reply.feed(b"private</think>", |_| panic!())?);
            }
            assert!(reply.feed(b"Amber\n", |_| Ok(()))?);
            assert!(reply.restarts_turn("<｜Assistant｜>".as_bytes()));
            assert!(!reply.restarts_turn(marker));
        }
        Ok(())
    }

    #[test]
    fn private_channels_never_stream_even_at_token_boundaries() -> Result<()> {
        let mut emitted = String::new();
        let controls = AhoCorasick::new(["<|channel>", "<|start|>", "<unk>"])?;
        let mut reply = Output::new("assistant\n", &controls, CHANNELS);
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
            let mut reply = Output::new("assistant\n<think>\n", &controls, CHANNELS);
            assert!(reply.feed(tail.as_bytes(), |_| panic!())?);
            assert!(matches!(
                reply.finish(reason, |_| panic!())?,
                Finish::Invalid
            ));
        }
        let mut reply = Output::new("<|channel|>analysis<|message|>prefill", &controls, CHANNELS);
        assert!(reply.feed(b"private<|end|>OK", |s| {
            assert_eq!(s, "OK");
            Ok(())
        })?);
        assert!(matches!(
            reply.finish(Finish::Stop, |_| panic!())?,
            Finish::Stop
        ));
        let mut reply = Output::new("", &controls, CHANNELS);
        assert!(reply.feed(b"<|channel>", |_| panic!())?);
        assert!(!reply.feed(b"unexpected", |_| panic!())?);
        for guard in ["<tool_call>", "</think>", "<|start|>", "<unk>"] {
            let mut reply = Output::new("", &controls, CHANNELS);
            assert!(!reply.feed(guard.as_bytes(), |_| panic!())?);
        }
        Ok(())
    }
}

//! Convert a token stream into one visible assistant turn.
use super::{CHANNELS, Channel, TOOL_CALL, is_control};
use crate::protocol::Decoded as Finish;
use aho_corasick::AhoCorasick;
use anyhow::{Result, ensure};
use llama_cpp_2::{
    token::LlamaToken,
    token_type::{
        LlamaTokenAttr::{Control, Unknown, UserDefined},
        LlamaTokenAttrs,
    },
    vocab::LlamaVocab,
};

pub(in crate::model) struct Output {
    controls: AhoCorasick,
    channels: Vec<Channel>,
    pending: Vec<u8>,
    header: &'static str,
    hidden: Option<&'static str>,
    reasoned: bool,
    visible: bool,
    newline: bool,
    assistant: Option<String>,
}

fn head(open: &str) -> &str {
    open.split_inclusive('>').next().unwrap()
}

pub(super) fn prefill(
    prefix: &str,
    controls: &AhoCorasick,
    channels: &[Channel],
) -> Result<Option<&'static str>> {
    use crate::protocol::AmbiguousReasoning;
    let mut hidden = None;
    for &(open, close) in CHANNELS {
        let first = head(open);
        let Some((_, tail)) = prefix.rsplit_once(first) else {
            continue;
        };
        let rest = &open[first.len()..];
        if !tail.starts_with(rest) {
            // A template may leave a reserved composite header half written.
            ensure!(
                !rest.starts_with(tail) || !is_control(controls, first.as_bytes()),
                AmbiguousReasoning
            );
        } else if !tail.contains(close) {
            ensure!((open, close) != TOOL_CALL, "Tools unavailable");
            ensure!(
                hidden.is_none() && channels.contains(&(open, close)),
                AmbiguousReasoning
            );
            hidden = Some(close);
        }
    }
    Ok(hidden)
}

impl Output {
    pub(super) fn new(prefix: &str, controls: &AhoCorasick, channels: &[Channel]) -> Result<Self> {
        // A request can select a different prefix from the startup probe.
        let hidden = prefill(prefix, controls, channels)?;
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
        Ok(Self {
            controls: controls.clone(),
            channels: channels.to_vec(),
            pending: Vec::new(),
            header: "",
            hidden,
            reasoned: hidden.is_some(),
            visible: false,
            newline: false,
            assistant,
        })
    }

    pub(in crate::model) fn token(
        &mut self,
        vocab: &LlamaVocab<'_>,
        id: LlamaToken,
        emit: &mut impl FnMut(&str) -> Result<()>,
    ) -> Result<Option<Finish>> {
        let start = self.pending.len();
        vocab.token_to_piece_into(id, &mut self.pending, true, None);
        self.push(start, vocab.attr(id), emit)
    }

    fn push(
        &mut self,
        start: usize,
        attr: LlamaTokenAttrs,
        emit: &mut impl FnMut(&str) -> Result<()>,
    ) -> Result<Option<Finish>> {
        // A normal token, or several of them, can spell exactly the same
        // characters as a reserved token. Never rescan ordinary text for tags.
        let piece = &self.pending[start..];
        let control = attr.contains(Control)
            || (attr.contains(UserDefined) && is_control(&self.controls, piece));
        if attr.contains(Unknown) || (control && start != 0) {
            return Ok(Some(Finish::Invalid));
        }
        let text = match str::from_utf8(&self.pending) {
            Ok(text) => text,
            Err(e) if !control && e.error_len().is_none() => {
                str::from_utf8(&self.pending[..e.valid_up_to()])?
            }
            Err(_) => return Ok(Some(Finish::Invalid)),
        };
        if !self.header.is_empty() {
            // A reserved opener may be followed by a channel name and a
            // second reserved token, e.g. <|channel|>analysis<|message|>.
            if !text.contains('<') && self.header.starts_with(text) {
                self.header = &self.header[text.len()..];
            } else if (control && self.header == text)
                || (!control && !self.header.contains('<') && text.starts_with(self.header))
            {
                self.header = "";
            } else {
                return Ok(Some(Finish::Invalid));
            }
        } else if control {
            if let Some(close) = self.hidden {
                if text != close {
                    return Ok(Some(Finish::Invalid));
                }
                self.hidden = None;
            } else if self.visible && self.newline && self.assistant.as_deref() == Some(text) {
                self.pending.clear();
                return Ok(Some(Finish::Stop));
            } else if let Some(&(open, close)) = self
                .channels
                .iter()
                .find(|&&(open, _)| open == text || head(open) == text)
            {
                if (open, close) == TOOL_CALL {
                    return Ok(Some(Finish::Invalid));
                }
                self.header = &open[text.len()..];
                self.hidden = Some(close);
                self.reasoned = true;
            } else {
                return Ok(Some(Finish::Invalid));
            }
        } else if self.hidden.is_none() && !text.is_empty() {
            self.visible |= !text.trim().is_empty();
            self.newline = text.ends_with('\n');
            emit(text)?;
        }
        self.pending.drain(..text.len());
        Ok(None)
    }

    pub(in crate::model) fn finish(self, reason: Finish) -> Finish {
        if self.hidden.is_some()
            || (self.reasoned && !self.visible)
            || (matches!(reason, Finish::Stop) && !self.pending.is_empty())
        {
            return Finish::Invalid;
        }
        reason
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{prompt, template, with_tokens};
    use super::*;
    use llama_cpp_2::token_type::{LlamaTokenAttr, LlamaTokenAttr::Normal};
    use serde_json::json;

    impl Output {
        fn feed(
            &mut self,
            attr: LlamaTokenAttr,
            piece: &[u8],
            answer: &mut String,
        ) -> Result<Option<Finish>> {
            let start = self.pending.len();
            self.pending.extend_from_slice(piece);
            self.push(start, LlamaTokenAttrs(attr.into()), &mut |s| {
                answer.push_str(s);
                Ok(())
            })
        }

        fn replay(mut self, pieces: &[(LlamaTokenAttr, &str)]) -> Result<(Finish, String)> {
            let mut answer = String::new();
            for &(attr, piece) in pieces {
                if let Some(stop) = self.feed(attr, piece.as_bytes(), &mut answer)? {
                    return Ok((self.finish(stop), answer));
                }
            }
            Ok((self.finish(Finish::Stop), answer))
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
        let (text, reply) = chat.prepare(&request)?;
        assert_eq!(
            text,
            "<|im_start|> <\u{200b}<\u{200b}|im_start|> <\u{200b}unk>\n<code>"
        );
        let (stop, text) = reply.replay(&[(UserDefined, "\n"), (UserDefined, "<|im_start|>")])?;
        assert!(matches!(stop, Finish::Invalid));
        assert_eq!(text, "\n");
        Ok(())
    }

    #[test]
    fn prefill_starts_after_the_last_turn_not_a_matching_instruction() -> Result<()> {
        let request = prompt(vec![
            json!({"role":"system","content":"Never write <think>."}),
            json!({"role":"user","content":"Never"}),
        ]);
        let turns = "{% for m in messages %}{{ m.role }}:{{ m.content }}|{% endfor %}";
        for (prefix, hidden) in [("", None), ("<think>\n", Some("</think>"))] {
            let source = format!("{turns}assistant:{prefix}{{# </think> #}}");
            let chat = with_tokens(&source, &[(Control, "</s>"), (Control, "</think>")])?;
            assert_eq!(chat.prepare(&request)?.1.hidden, hidden);
        }
        let chat = template("user mentions <think> {{ messages[-1].content }} assistant")?;
        let request = prompt(vec![json!({"role":"user","content":"user"})]);
        assert!(chat.prepare(&request)?.1.hidden.is_none());
        Ok(())
    }

    #[test]
    fn a_system_switch_must_not_make_the_user_match_the_instructions() -> Result<()> {
        let source = "{% for m in messages %}{{m.content|replace('/no_think','')|trim}}|{% endfor %}assistant:{% if '/no_think' not in messages[0].content %}<think>{% endif %}";
        let chat = with_tokens(source, &[(Control, "</s>"), (Control, "</think>")])?;
        for text in ["Hi", "Go", "Hi <think>", "Go <think>", " Hi <think> "] {
            let request = prompt(vec![
                json!({"role":"system","content":"Hi <think> /no_think"}),
                json!({"role":"user","content":text}),
            ]);
            let (_, reply) = chat.prepare(&request)?;
            let (stop, text) = reply.replay(&[(Normal, "Blue")])?;
            assert!(matches!(stop, Finish::Stop));
            assert_eq!(text, "Blue");
        }
        Ok(())
    }

    #[test]
    fn a_short_turn_cannot_hide_a_conditional_prefill() -> Result<()> {
        let turns = "{% for m in messages %}{{ m.role }}: {{ m.content }}\n{% endfor %}";
        for suffix in ["", "{% if add_generation_prompt %}Begin. {% endif %}"] {
            let source = format!(
                "{turns}{{% if '/think' in messages[0].content %}}<think>\n{suffix}{{% endif %}}"
            );
            let unsafe_chat = template(&source)?;
            let chat = with_tokens(&source, &[(Control, "</s>"), (Control, "</think>")])?;
            for content in [">", "Go"] {
                let request = prompt(vec![
                    json!({"role":"system","content":"/think"}),
                    json!({"role":"user","content":content}),
                ]);
                assert!(unsafe_chat.prepare(&request).is_err());
                assert_eq!(chat.prepare(&request)?.1.hidden, Some("</think>"));
            }
        }
        Ok(())
    }

    #[test]
    fn a_mandatory_thought_needs_a_reserved_closing_token() -> Result<()> {
        let source = "{{ messages[0].content }}{% if add_generation_prompt %}[|assistant|]<thought>\n{% endif %}";
        assert!(template(source).is_err());
        let chat = with_tokens(source, &[(Control, "</s>"), (UserDefined, "</thought>")])?;
        let request = prompt(vec![json!({"role":"user","content":"Add."})]);
        let (_, reply) = chat.prepare(&request)?;
        let (stop, text) = reply.replay(&[
            (Normal, "private"),
            (Normal, "</tho"),
            (Normal, "ught>"),
            (Normal, " still private"),
            (UserDefined, "</thought>"),
            (Normal, "12"),
        ])?;
        assert!(matches!(stop, Finish::Stop));
        assert_eq!(text, "12");
        Ok(())
    }

    #[test]
    fn a_conditional_prefill_is_checked_on_the_actual_request() -> Result<()> {
        let source = concat!(
            "{% for m in messages %}{{ m.role }}: {{ m.content }}{% endfor %}",
            "{% if add_generation_prompt %}assistant:{% if messages[0].content == '/think' %}<think>\nA prefilled thought.\n{% endif %}{% endif %}",
        );
        let request = prompt(vec![
            json!({"role":"system","content":"/think"}),
            json!({"role":"user","content":"Answer."}),
        ]);
        assert!(template(source)?.prepare(&request).is_err());
        let chat = with_tokens(source, &[(Control, "</s>"), (Control, "</think>")])?;
        let (_, reply) = chat.prepare(&request)?;
        let (stop, text) =
            reply.replay(&[(Normal, "private"), (Control, "</think>"), (Normal, "Blue")])?;
        assert!(matches!(stop, Finish::Stop));
        assert_eq!(text, "Blue");
        Ok(())
    }

    #[test]
    fn spelling_a_registered_tag_does_not_switch_channels() -> Result<()> {
        let chat = with_tokens(
            "{{ messages[0].content }}assistant:<think></think>",
            &[
                (Control, "</s>"),
                (Control, "<think>"),
                (Control, "</think>"),
            ],
        )?;
        let request = prompt(vec![json!({"role":"user","content":"Give an example."})]);
        let (_, output) = chat.prepare(&request)?;
        let (stop, answer) = output.replay(&[
            (Control, "<think>"),
            (Normal, "</think>"),
            (Normal, "private"),
            (Control, "</think>"),
            (Normal, "Example: "),
            (Normal, "<"),
            (Normal, "think"),
            (Normal, ">Blue"),
            (Normal, "</"),
            (Normal, "think"),
            (Normal, ">."),
        ])?;
        assert!(matches!(stop, Finish::Stop));
        assert_eq!(answer, "Example: <think>Blue</think>.");
        Ok(())
    }

    #[test]
    fn ordinary_markup_and_partial_utf8_survive_streaming() -> Result<()> {
        let request = prompt(vec![json!({"role":"user","content":"Hi."})]);
        let chat = template("{{ messages[0].content }}\nassistant:<|end|>{# <analysis> #}")?;
        for &(open, close) in CHANNELS {
            let reply = format!("三 < 5. {open}Blue{close} <");
            let (_, mut output) = chat.prepare(&request)?;
            let mut answer = String::new();
            for byte in reply.bytes() {
                assert!(output.feed(Normal, &[byte], &mut answer)?.is_none());
            }
            assert_eq!(answer, reply);
            assert!(matches!(output.finish(Finish::Stop), Finish::Stop));
        }
        Ok(())
    }

    #[test]
    fn partial_channel_prefills_cannot_publish_an_unmarked_continuation() {
        for prefix in ["<|channel>", "<|channel|>ana"] {
            let source = format!("{{{{ messages[0].content }}}} assistant:{prefix}");
            let tokens = [
                (Control, "</s>"),
                (Control, "<|channel>"),
                (Control, "<|channel|>"),
            ];
            assert!(with_tokens(&source, &tokens).is_err());
            assert!(template(&source).is_ok());
        }
    }

    #[test]
    fn composite_headers_require_the_actual_control_tokens() -> Result<()> {
        for attr in [Control, UserDefined] {
            let chat = with_tokens(
                "{{ messages[0].content }} assistant:<|channel>thought<channel|>",
                &[
                    (Control, "</s>"),
                    (attr, "<|channel|>"),
                    (attr, "<|message|>"),
                    (attr, "<|end|>"),
                    (attr, "<|channel>"),
                    (attr, "<channel|>"),
                    (attr, "thought"),
                ],
            )?;
            let request = prompt(vec![json!({"role":"user","content":"Go."})]);
            let (_, reply) = chat.prepare(&request)?;
            let (stop, text) = reply.replay(&[
                (attr, "<|channel|>"),
                (Normal, "ana"),
                (Normal, "lysis"),
                (attr, "<|message|>"),
                (Normal, "private"),
                (attr, "<|end|>"),
                (Normal, "Blue"),
                (attr, "<|channel>"),
                (attr, "thought"),
                (Normal, "private"),
                (attr, "<channel|>"),
                (Normal, " sky"),
            ])?;
            assert!(matches!(stop, Finish::Stop));
            assert_eq!(text, "Blue sky");
            for tail in ["analysis<|message|>", "unexpected", "ana"] {
                let (_, reply) = chat.prepare(&request)?;
                let (stop, text) = reply.replay(&[(attr, "<|channel|>"), (Normal, tail)])?;
                assert!(matches!(stop, Finish::Invalid) && text.is_empty());
            }
        }
        Ok(())
    }

    #[test]
    fn only_a_repeated_assistant_header_after_a_visible_line_ends_the_turn() -> Result<()> {
        let controls = AhoCorasick::new(["<|assistant|>", "<｜Assistant｜>", "<|im_start|>"])?;
        let marker = (UserDefined, "<|assistant|>");
        let reply = || Output::new("<|end|>\n<|assistant|>\n", &controls, CHANNELS);
        for pieces in [
            &[marker][..],
            &[(Normal, "Amber"), marker],
            &[(Normal, "Amber\n"), (Control, "<|user|>")],
            &[(Normal, "Amber\n"), (Control, "<think>"), marker],
        ] {
            assert!(matches!(reply()?.replay(pieces)?.0, Finish::Invalid));
        }
        let (stop, text) = reply()?.replay(&[(Normal, "Amber\n"), marker])?;
        assert!(matches!(stop, Finish::Stop));
        assert_eq!(text, "Amber\n");
        let multi = Output::new("<|im_start|>assistant\n", &controls, CHANNELS)?;
        assert!(matches!(
            multi
                .replay(&[(Normal, "Amber\n"), (Control, "<|im_start|>")])?
                .0,
            Finish::Invalid
        ));
        for prefix in [
            "<｜Assistant｜>",
            "<｜Assistant｜><think>\n",
            "<｜Assistant｜><think></think>",
            "<think></think><｜Assistant｜>",
        ] {
            let mut reply = Output::new(prefix, &controls, CHANNELS)?;
            if prefix.ends_with("<think>\n") {
                assert!(
                    reply
                        .feed(Control, b"</think>", &mut String::new())?
                        .is_none()
                );
            }
            let (stop, text) =
                reply.replay(&[(Normal, "Amber\n"), (Control, "<｜Assistant｜>")])?;
            assert!(matches!(stop, Finish::Stop));
            assert_eq!(text, "Amber\n");
        }
        Ok(())
    }

    #[test]
    fn incomplete_or_hidden_only_output_never_succeeds() -> Result<()> {
        let controls = AhoCorasick::new(["<think>", "</think>"])?;
        for tail in ["<", "<a", "[T", "<|"] {
            let reply = Output::new("<think>", &controls, CHANNELS)?;
            let (stop, text) =
                reply.replay(&[(Normal, "private<"), (Control, "</think>"), (Normal, tail)])?;
            assert!(matches!(stop, Finish::Stop));
            assert_eq!(text, tail);
        }
        for reason in [Finish::Length, Finish::Stop] {
            let reply = Output::new("<think>", &controls, CHANNELS)?;
            assert!(matches!(reply.finish(reason), Finish::Invalid));
        }
        for pieces in [
            &[(Control, "<think>"), (Control, "</think>")][..],
            &[(Control, "<think>"), (Control, "<think>")],
            &[(Control, "<tool_call>")],
            &[(Control, "</think>")],
            &[(Control, "<|start|>")],
            &[(Unknown, "<unk>")],
        ] {
            let reply = Output::new("", &controls, CHANNELS)?;
            let (stop, text) = reply.replay(pieces)?;
            assert!(matches!(stop, Finish::Invalid) && text.is_empty());
        }
        Ok(())
    }
}

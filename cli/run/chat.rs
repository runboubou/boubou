use super::*;
use boubou_runtime::realtime::{Command, Output, Response, Session, Status};

pub(super) struct First {
    interactive: bool,
    reply: Response,
}

pub(super) fn first(
    selection: &Selection,
    input: Option<OsString>,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<First>> {
    let interactive = input.is_none() && io::stdin().is_terminal();
    let reply = if interactive {
        selection.check_capacity()?;
        let Some(reply) = prompt(selection, check)? else {
            return Ok(None);
        };
        reply
    } else {
        let text = text(input, generation::MAX_PROMPT, check)?;
        let reply = turn(&text, false)?;
        ensure!(reply.fits_user_turn(selection)?, Usage::new(TOO_LONG));
        reply
    };
    Ok(Some(First { interactive, reply }))
}

pub(super) fn chat(
    selection: Selection,
    First {
        interactive,
        mut reply,
    }: First,
    out: &mut Emit<'_>,
    check: &dyn Fn() -> Result<()>,
    open: impl FnOnce(Selection) -> Result<Session>,
) -> Result<()> {
    let session = open(selection.clone())?;
    loop {
        let notice = answer(&session, reply, interactive, out, check).inspect_err(|error| {
            if error.is::<boubou_runtime::Cancelled>() {
                let _ = stderr("\nboubou: Incomplete answer.\n");
            }
        })?;
        if let Some(reason) = notice {
            stderr(format!("\n{reason}\n"))?;
        }
        if !interactive {
            return Ok(());
        }
        let Some(next) = prompt(&selection, check)? else {
            return Ok(());
        };
        reply = next;
    }
}

const TOO_LONG: &str = "Encoded chat input exceeds the 2 MiB request limit.";

fn turn(question: &str, interactive: bool) -> Result<Response> {
    let mut fields = json!({"user_text": question, "output_modalities":["text"]});
    if !interactive {
        fields["max_output_tokens"] = "inf".into();
    }
    Response::try_from(fields).map_err(|_| Usage::new("Provide nonblank text.").into())
}

fn prompt(selection: &Selection, check: &dyn Fn() -> Result<()>) -> Result<Option<Response>> {
    loop {
        stderr(">>> ")?;
        let bytes = read(None, generation::MAX_PROMPT, true, check)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let line = bytes
            .strip_suffix(b"\r\n")
            .or_else(|| bytes.strip_suffix(b"\n"))
            .unwrap_or(&bytes);
        if line.len() > generation::MAX_PROMPT {
            stderr("Chat input exceeds 2 MiB.\n")?;
            continue;
        }
        let line = str::from_utf8(line).map_err(|_| Usage::new("Use UTF-8 text."))?;
        if !line.trim().is_empty() {
            let reply = turn(line, true)?;
            if reply.fits_user_turn(selection)? {
                return Ok(Some(reply));
            }
            stderr(format!("{TOO_LONG}\n"))?;
        }
    }
}

fn answer(
    session: &Session,
    reply: Response,
    interactive: bool,
    out: &mut Emit<'_>,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<&'static str>> {
    let request = session.position();
    session.send(Some(request.clone()), Command::Reply(reply))?;
    loop {
        check()?;
        let Some(event) = session.read().context("Incomplete answer")? else {
            thread::sleep(Duration::from_millis(5));
            continue;
        };
        if event.request.as_ref() != Some(&request) {
            continue;
        }
        match event.kind {
            Output::Refused {
                code: "input_too_long",
                ..
            } => {
                let reason = "Input exceeds the model's context.";
                ensure!(interactive, Usage::new(reason));
                return Ok(Some(reason));
            }
            Output::Refused { code, .. } => bail!("Chat request refused ({code})."),
            Output::Delta { text, .. } => {
                out(text.into_bytes()).context("Incomplete answer")?;
            }
            Output::Done { status, .. } => match status {
                Status::Completed => {
                    out(vec![b'\n'])?;
                    return Ok(None);
                }
                Status::Incomplete if interactive => {
                    return Ok(Some(
                        "Incomplete answer. Partial text was left out of the conversation.",
                    ));
                }
                Status::Failed(code) | Status::SpeechFailed(code) => {
                    bail!("Incomplete answer ({code}).")
                }
                _ => bail!("Incomplete answer."),
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boubou_runtime::realtime::test_support::{Decoded, ResultPart, Work, controlled};
    use std::cell::Cell;

    #[test]
    fn pinned_chat_opens_the_selected_export_with_its_default_budget() -> Result<()> {
        use boubou_runtime::models::pin::{Manifest, Origin, Part};
        let record = Manifest {
            reader: "qwen35".into(),
            variant: "2b".into(),
            sources: vec![Origin {
                repo: "org/tune".into(),
                revision: "a".repeat(40),
            }],
            files: vec![Part {
                role: "weights".into(),
                source: 0,
                path: "tune-Q8_0.gguf".into(),
                size: 1234,
                sha256: "1".repeat(64),
            }],
            voices: vec![],
        }
        .record()?;
        let Model::Generation(llm) = record.model(None, None)? else {
            panic!("Expected generation")
        };
        let budget = llm.defaults;
        let selection = Selection::from(llm);
        let input = first(&selection, Some("hello".into()), &|| Ok(()))?.unwrap();
        let result = chat(
            selection,
            input,
            &mut |_| panic!(),
            &|| Ok(()),
            |selected| {
                assert_eq!(selected.fields()["llm"], record.id);
                assert_eq!(selected.context_tokens(), budget.total);
                Err(boubou_runtime::Cancelled.into())
            },
        );
        assert!(result.unwrap_err().is::<boubou_runtime::Cancelled>());
        Ok(())
    }

    #[test]
    fn chat_recovers_interactively_and_uses_the_remaining_budget_for_one_shot() -> Result<()> {
        let selection = Selection::resolve([("llm", "Qwen3.5-2B-Q4_K_M")])?;
        let (session, worker) = controlled(selection.clone());
        session.send(Some("unrelated".into()), Command::Clear)?;
        let mut out = Vec::new();
        for (question, interactive) in [
            ("first", true),
            ("partial", true),
            ("oversized", true),
            ("next", true),
            ("partial", false),
            ("oversized", false),
        ] {
            let polls = Cell::new(0);
            let check = || {
                let n = polls.get() + 1;
                polls.set(n);
                assert!(n < 50, "did not stop at terminal event");
                // Leave the first poll of each job empty.
                if n % 2 == 0
                    && let Some((job, work)) = worker.next()
                {
                    match work {
                        Work::Count(_) => {
                            job.send(ResultPart::Count((question != "oversized").then_some(10)))
                        }
                        Work::Generate(prompt) => {
                            let expected = if interactive {
                                selection.llm.as_ref().unwrap().defaults.output.unwrap()
                            } else {
                                selection.context_tokens() - 10
                            };
                            assert_eq!(prompt.max_tokens, expected);
                            if question == "next" {
                                let messages: Vec<_> =
                                    prompt.messages.iter().map(|m| &m["content"]).collect();
                                assert_eq!(messages, ["first", "One.", "partial", "next"]);
                            }
                            job.send(ResultPart::Text("One".into()));
                            job.send(ResultPart::Text(".".into()));
                            job.send(ResultPart::Finished(if question == "partial" {
                                Decoded::Length
                            } else {
                                Decoded::Stop
                            }));
                        }
                        _ => panic!("expected only text generation"),
                    }
                }
                Ok(())
            };
            let mut emit = |bytes| {
                out.extend(bytes);
                Ok(())
            };
            let result = answer(
                &session,
                turn(question, interactive)?,
                interactive,
                &mut emit,
                &check,
            );
            if interactive {
                assert_eq!(
                    result?.is_some(),
                    matches!(question, "partial" | "oversized")
                );
            } else if question == "partial" {
                assert!(result.unwrap_err().to_string().contains("Incomplete"));
            } else {
                assert!(result.unwrap_err().is::<Usage>());
            }
        }
        assert_eq!(out, b"One.\nOne.One.\nOne.");
        Ok(())
    }
}

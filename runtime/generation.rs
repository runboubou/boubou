//! Text generation and exact token accounting use the same model template.
use crate::{
    Runtime,
    local::Operations,
    models::catalog::{LanguageModel, Model},
    workers::native::Job,
};
use anyhow::{Context, Result, bail, ensure};
#[path = "../engines/llama/protocol.rs"]
mod protocol;
pub use protocol::MAX_PROMPT;
use protocol::Output;
pub(crate) use protocol::READY;
pub use protocol::{Finish, Prompt};
use serde_json::Value;
use std::collections::HashSet;

pub(crate) fn validate_tools(
    tools: &[Value],
    choice: &Value,
) -> std::result::Result<(), &'static str> {
    let mut names = HashSet::new();
    for tool in tools {
        let name = tool["name"].as_str().ok_or("tools")?;
        if tool["type"] != "function"
            || !(1..=64).contains(&name.len())
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
            || !names.insert(name)
            || tool.get("description").is_some_and(|d| !d.is_string())
            || tool
                .get("parameters")
                .is_some_and(|s| !s.is_object() || jsonschema::validator_for(s).is_err())
        {
            return Err("tools");
        }
    }
    match choice.as_str() {
        Some("auto" | "none") => Ok(()),
        Some("required") if !names.is_empty() => Ok(()),
        None if choice["type"] == "function"
            && choice.as_object().is_some_and(|o| o.len() == 2)
            && choice["name"]
                .as_str()
                .is_some_and(|name| names.contains(name)) =>
        {
            Ok(())
        }
        _ => Err("tool_choice"),
    }
}

pub(crate) fn valid_calls(tools: &[Value], choice: &Value, calls: &[Value]) -> bool {
    if choice == "none" || calls.is_empty() {
        return false;
    }
    calls.iter().all(|call| {
        let function = &call["function"];
        if choice.is_object() && choice["name"] != function["name"] {
            return false;
        }
        let Some(tool) = tools.iter().find(|t| t["name"] == function["name"]) else {
            return false;
        };
        let Some(Ok(args)) = function["arguments"]
            .as_str()
            .map(serde_json::from_str::<Value>)
        else {
            return false;
        };
        args.is_object()
            && tool
                .get("parameters")
                .is_none_or(|s| jsonschema::validator_for(s).is_ok_and(|v| v.is_valid(&args)))
    })
}

impl Runtime {
    pub fn generate(
        &self,
        binding: &'static LanguageModel,
        prompt: &Prompt,
        emit: impl FnMut(&str) -> Result<()>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Finish> {
        validate_tools(&prompt.tools, &prompt.tool_choice)
            .map_err(|field| anyhow::anyhow!("Invalid {field}"))?;
        ensure!(
            self.ops
                .count(binding, prompt, check)?
                .is_some_and(|n| prompt.fits(n)),
            "Context limit exceeded"
        );
        let finish = self.ops.generate(binding, prompt, emit, check)?;
        Ok(match &finish {
            Finish::Calls(batch) if !valid_calls(&prompt.tools, &prompt.tool_choice, batch) => {
                Finish::Invalid
            }
            Finish::Stop if !matches!(prompt.tool_choice.as_str(), Some("auto" | "none")) => {
                Finish::Invalid
            }
            _ => finish,
        })
    }
}

impl Operations {
    fn language_job(
        &self,
        binding: &'static LanguageModel,
        prompt: &Prompt,
        count: bool,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<Job<'_>>> {
        ensure!(
            prompt.max_tokens > 0
                && prompt.max_tokens < prompt.context_tokens
                && prompt.context_tokens <= binding.context_tokens,
            "Invalid context or output limit"
        );
        binding
            .sampling(prompt.temperature.into(), prompt.top_p.into())
            .map_err(|field| anyhow::anyhow!("Invalid {field}"))?;
        let request = serde_json::to_vec(&(count, prompt))?;
        if request.len() > MAX_PROMPT {
            return Ok(None);
        }
        self.language_request(
            Model::Generation(binding),
            prompt.context_tokens,
            &request,
            check,
        )
        .map(Some)
    }

    pub(crate) fn count(
        &self,
        binding: &'static LanguageModel,
        prompt: &Prompt,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Option<usize>> {
        let Some(mut job) = self.language_job(binding, prompt, true, check)? else {
            // A large serialized prompt can still fit after removing old turns.
            return Ok(None);
        };
        let mut buf = [0; 64];
        let n = job
            .next(&mut buf, false, check)?
            .context("Missing token count")?;
        let Output::Count(count) = serde_json::from_slice(&buf[..n])? else {
            bail!("Expected token count")
        };
        if !prompt.fits(count) {
            job.refused_context();
        }
        ensure!(
            job.next(&mut [], true, check)?.is_none(),
            "Unexpected token count"
        );
        Ok(Some(count))
    }

    pub(crate) fn generate(
        &self,
        binding: &'static LanguageModel,
        prompt: &Prompt,
        mut emit: impl FnMut(&str) -> Result<()>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Finish> {
        let mut job = self
            .language_job(binding, prompt, false, check)?
            .context("Prompt too large")?;
        let mut buf = vec![0; MAX_PROMPT];
        while let Some(n) = job.next(&mut buf, false, check)? {
            match serde_json::from_slice(&buf[..n])? {
                Output::Text(text) => emit(&text)?,
                Output::Done(reason) => {
                    ensure!(
                        job.next(&mut [], true, check)?.is_none(),
                        "Data after completion"
                    );
                    return Ok(reason);
                }
                Output::Count(_) => bail!("Unexpected count"),
            }
        }
        bail!("Missing completion reason")
    }
}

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
pub(crate) use protocol::ready;
pub use protocol::{Finish, Prompt};
use serde_json::Value;
use std::collections::HashSet;

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// Check that the argument schema can be compiled locally before offering a tool.
pub fn valid_parameters(schema: &Value) -> bool {
    schema.is_object() && jsonschema::validator_for(schema).is_ok()
}

pub(crate) fn validate_tools(
    tools: &[Value],
    choice: &Value,
) -> std::result::Result<(), &'static str> {
    let mut names = HashSet::new();
    for tool in tools {
        let name = tool["name"].as_str().ok_or("tools")?;
        if tool["type"] != "function"
            || !valid_name(name)
            || !names.insert(name)
            || tool.get("description").is_some_and(|d| !d.is_string())
            || tool.get("parameters").is_some_and(|s| !valid_parameters(s))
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

fn arguments(value: &Value) -> Option<Value> {
    let (args, duplicate) = crate::parse_json(value.as_str()?.as_bytes()).ok()?;
    (args.is_object() && duplicate.is_none()).then_some(args)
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
        let Some(args) = arguments(&function["arguments"]) else {
            return false;
        };
        tool.get("parameters")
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
        prompt.validate_messages()?;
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

impl Prompt {
    // Direct clients supply their own history. Reject invalid roles,
    // unmatched results and malformed arguments before acquiring a worker.
    fn validate_messages(&self) -> Result<()> {
        let mut seen = HashSet::new();
        let mut pending = HashSet::new();
        for message in &self.messages {
            let role = message["role"].as_str().context("Missing role")?;
            ensure!(
                matches!(role, "system" | "user" | "assistant" | "tool"),
                "Invalid role"
            );
            if let Some(calls) = message.get("tool_calls") {
                let calls = calls.as_array().context("Expected function calls")?;
                ensure!(
                    role == "assistant"
                        && !calls.is_empty()
                        && (message["content"].is_null() || message["content"].is_string()),
                    "Invalid tool message"
                );
                for call in calls {
                    let id = call["id"].as_str().context("Missing call ID")?;
                    ensure!(!id.is_empty() && seen.insert(id), "Invalid call ID");
                    pending.insert(id);
                    let function = &call["function"];
                    let name = function["name"].as_str().context("Missing function name")?;
                    ensure!(valid_name(name), "Invalid function name");
                    let args = &function["arguments"];
                    ensure!(
                        args.is_object() || arguments(args).is_some(),
                        "Invalid function arguments"
                    );
                }
            } else {
                ensure!(message["content"].is_string(), "Expected text");
            }
            if role == "tool" {
                ensure!(
                    message["tool_call_id"]
                        .as_str()
                        .is_some_and(|id| pending.remove(id)),
                    "Unmatched function output"
                );
            }
        }
        Ok(())
    }

    pub(crate) fn request(&self, count: bool) -> Result<Option<Vec<u8>>> {
        let bytes = serde_json::to_vec(&(count, self))?;
        // The decode request must fit too. JSON false is one byte longer than true.
        Ok((bytes.len() + usize::from(count) <= MAX_PROMPT).then_some(bytes))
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
        let Some(request) = prompt.request(count)? else {
            return Ok(None);
        };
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
                Output::Text(text) => emit(&text).inspect_err(|_| job.cancel(&mut buf))?,
                Output::Done(reason) => {
                    ensure!(
                        job.next(&mut [], true, check)?.is_none(),
                        "Data after completion"
                    );
                    return Ok(reason);
                }
                Output::ContextLimit => {
                    job.refused_context();
                    ensure!(
                        job.next(&mut [], true, check)?.is_none(),
                        "Data after refusal"
                    );
                    bail!("Context limit exceeded")
                }
                Output::Count(_) => bail!("Unexpected count"),
            }
        }
        bail!("Missing completion reason")
    }
}

#[test]
fn counting_refuses_a_prompt_that_cannot_be_sent_for_generation() -> Result<()> {
    let binding = crate::models::catalog::generation("Qwen3.5-4B-Q4_K_M", None).unwrap();
    let mut prompt = Prompt {
        messages: vec![],
        tools: vec![serde_json::json!({"type":"function","name":"unused","description":""})],
        tool_choice: Value::from("none"),
        context_tokens: binding.defaults.total,
        max_tokens: 64,
        temperature: 0.,
        top_p: 1.,
    };
    let padding = MAX_PROMPT - serde_json::to_vec(&(true, &prompt))?.len();
    prompt.tools[0]["description"] = "a".repeat(padding).into();
    let runtime = Runtime::new(&std::env::temp_dir().join("unused-boubou-cache"), true);
    assert_eq!(
        runtime
            .ops
            .count(binding, &prompt, &|| panic!("started a worker"))?,
        None
    );
    Ok(())
}

#[test]
fn malformed_direct_histories_never_start_inference() {
    use serde_json::json;
    let model = crate::models::catalog::generation("Qwen3.5-4B-Q4_K_M", None).unwrap();
    let runtime = Runtime::new(&std::env::temp_dir().join("unused-boubou-cache"), true);
    let call = json!({"role":"assistant","tool_calls":[{"id":"abc","function":{"name":"read","arguments":"{}"}}]});
    let output = json!({"role":"tool","tool_call_id":"abc","content":"value"});
    for messages in [
        vec![json!({"role":"caller","content":"hello"})],
        vec![output.clone()],
        vec![
            json!({"role":"assistant","tool_calls":[{"id":"x","function":{"name":"read","arguments":r#"{"id":1,"id":2}"#}}]}),
        ],
        vec![call.clone(), call.clone()],
        vec![call.clone(), output.clone(), output],
        vec![
            json!({"role":"assistant","tool_calls":[{"id":"abc","function":{"name":"read","arguments":"{"}}]}),
        ],
    ] {
        let prompt = Prompt {
            messages,
            tools: vec![],
            tool_choice: "auto".into(),
            context_tokens: 8192,
            max_tokens: 128,
            temperature: 0.,
            top_p: 1.,
        };
        assert!(
            runtime
                .generate(model, &prompt, |_| panic!(), &|| panic!(
                    "admitted malformed input"
                ))
                .is_err()
        );
    }
}

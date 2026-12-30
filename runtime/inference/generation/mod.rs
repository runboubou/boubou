//! Text generation and exact token accounting use the same model template.
use crate::protocol::llama as protocol;
use crate::{
    InferenceError, Runtime,
    models::catalog::{Bound, LanguageModel, Model},
    workers::{Executor, Job},
};
use anyhow::{Context, Result, bail, ensure};
use jsonschema::paths::Location;
pub(crate) use protocol::Decoded;
use protocol::Output;
pub use protocol::{MAX_PROMPT, Prompt};

use serde_json::{Value, json};
use std::collections::HashSet;

/// A completed generation contains only schema-checked function calls.
pub type Finish = protocol::Finish<Value>;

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
    model: &LanguageModel,
    tools: &[Value],
    choice: &Value,
) -> std::result::Result<(), &'static str> {
    if !model.supports_tools() && !tools.is_empty() {
        return Err("tools");
    }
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

#[derive(Default)]
struct Fields {
    declared: HashSet<Location>,
    selectors: HashSet<Location>,
    conditional: bool,
}

fn field(key: &str) -> Location {
    Location::new().join(key)
}

impl Fields {
    // Only matching declarations determine a parameter's representation.
    // An if can select a specific value, but a type test alone cannot.
    fn visit(&mut self, unit: jsonschema::OutputUnit<'_>, guard: bool) {
        let path = unit.instance_location();
        if !path.is_empty() && !unit.valid() {
            return;
        }
        for child in unit.children() {
            if path == child.instance_location() {
                match child.evaluation_path().as_str().rsplit('/').next() {
                    Some("if") => {
                        self.conditional = true;
                        self.visit(child, true);
                        continue;
                    }
                    Some("not") => continue,
                    Some("type") if guard => continue,
                    Some("anyOf" | "oneOf") if !child.valid() => continue,
                    Some("type" | "const" | "enum") if !path.is_empty() && child.valid() => {
                        self.declared.insert(path.clone());
                        continue;
                    }
                    _ => (),
                }
            } else if guard {
                self.selectors.insert(child.instance_location().clone());
            }
            self.visit(child, guard);
        }
    }
}

fn parameter(literal: &Value, boolean: bool) -> Option<Value> {
    let text = literal.as_str()?;
    if boolean && matches!(text, "True" | "False") {
        return Some(Value::Bool(text == "True"));
    }
    match crate::parse_json(text.as_bytes()) {
        Ok((_, Some(_))) => None,
        Ok((arg, None)) if !arg.is_string() => Some(arg),
        _ => Some(literal.clone()),
    }
}

// Resolve conditions before changing any of their dependent parameters.
fn select_parameters(schema: &jsonschema::Validator, raw: &Value) -> Option<Value> {
    let mut fields = Fields::default();
    fields.visit(schema.evaluate(raw).root(), false);
    let mut args = raw.clone();
    if fields.conditional {
        for (key, arg) in args.as_object_mut()? {
            if !fields.declared.contains(&field(key)) {
                *arg = parameter(arg, true)?;
            }
        }
        fields.visit(schema.evaluate(&args).root(), false);
        for (key, arg) in args.as_object_mut()? {
            if !fields.selectors.contains(&field(key)) {
                *arg = raw[key].clone();
            }
        }
    }
    resolve_branch(schema, &mut args, &fields.selectors)?;
    Some(args)
}

// A branch only suggests a set of fields. Let the same validator test
// each distinct suggestion without searching combinations of fields.
fn resolve_branch(
    schema: &jsonschema::Validator,
    args: &mut Value,
    fixed: &HashSet<Location>,
) -> Option<()> {
    use jsonschema::error::ValidationErrorKind::{AnyOf, OneOfNotValid};
    use std::collections::{BTreeSet, HashMap};
    fn applied(unit: jsonschema::OutputUnit<'_>, branches: &HashSet<Location>) -> bool {
        (unit.valid() && branches.contains(unit.evaluation_path()))
            || unit.children().any(|child| applied(child, branches))
    }
    let convert = |candidate: &mut Value, field: &Location| {
        if fixed.contains(field) {
            return None;
        }
        let value = candidate.pointer_mut(field.as_str())?;
        *value = parameter(value, true)?;
        Some(())
    };
    let mut changed = HashSet::new();
    for error in schema.iter_errors(args) {
        if !error.instance_path().is_empty() {
            changed.insert(error.instance_path().clone());
            continue;
        }
        let (AnyOf { context } | OneOfNotValid { context }) = error.kind() else {
            continue;
        };
        let mut proposals: HashMap<BTreeSet<_>, HashSet<_>> = HashMap::new();
        for (i, branch) in context.iter().enumerate() {
            let changes = branch
                .iter()
                .map(|e| e.instance_path())
                .filter(|p| !p.is_empty())
                .cloned()
                .collect();
            proposals
                .entry(changes)
                .or_default()
                .insert(error.evaluation_path().join(i));
        }
        let one = proposals.len() == 1;
        let mut viable = proposals.into_iter().filter_map(|(fields, branches)| {
            if one {
                return Some(fields);
            }
            let mut candidate = args.clone();
            for path in &fields {
                convert(&mut candidate, path)?;
            }
            applied(schema.evaluate(&candidate).root(), &branches).then_some(fields)
        });
        changed.extend(viable.next()?);
        if viable.next().is_some() {
            return None;
        }
    }
    for field in changed {
        convert(args, &field)?;
    }
    Some(())
}

fn resolve_call(tools: &[Value], choice: &Value, (name, raw): (String, Value)) -> Option<Value> {
    if choice.is_object() && choice["name"] != name {
        return None;
    }
    let tool = tools.iter().find(|t| t["name"] == name)?;
    let schema = tool
        .get("parameters")
        .map(jsonschema::validator_for)
        .transpose()
        .ok()?;
    let mut fields = Fields::default();
    let mut args = if let Some(s) = &schema {
        let args = select_parameters(s, &raw)?;
        fields.visit(s.evaluate(&args).root(), false);
        args
    } else {
        raw.clone()
    };
    // Qwen omits quotes even around string IDs. Without an explicit declaration,
    // default to JSON and validate the resulting object, including its bounds.
    for (key, arg) in args.as_object_mut()? {
        if !fields.declared.contains(&field(key)) {
            *arg = parameter(&raw[key], false)?;
        }
    }
    if schema.is_some_and(|s| !s.is_valid(&args)) {
        return None;
    }
    Some(json!({"type":"function","function":{"name":name,"arguments":args.to_string()}}))
}

impl Decoded {
    pub(crate) fn resolve(self, tools: &[Value], choice: &Value) -> Finish {
        match self {
            Self::Calls(batch) if choice != "none" && !batch.is_empty() => batch
                .into_iter()
                .map(|call| resolve_call(tools, choice, call))
                .collect::<Option<_>>()
                .map_or(Finish::Invalid, Finish::Calls),
            Self::Stop if matches!(choice.as_str(), Some("auto" | "none")) => Finish::Stop,
            Self::Length => Finish::Length,
            Self::Cancelled => Finish::Cancelled,
            _ => Finish::Invalid,
        }
    }
}

impl Runtime {
    /// One user turn with the binding's sampling defaults and all remaining context.
    pub fn generate_text(
        &self,
        binding: &Bound<LanguageModel>,
        text: &str,
        mut emit: impl FnMut(&str) -> Result<()>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Finish> {
        ensure!(!text.trim().is_empty(), InferenceError::InvalidInput);
        let (temperature, top_p) = binding.default_sampling();
        let mut prompt = Prompt {
            messages: vec![json!({"role":"user","content":text})],
            tools: Vec::new(),
            tool_choice: "auto".into(),
            context_tokens: binding.defaults.total,
            max_tokens: 1,
            temperature: temperature as f32,
            top_p: top_p as f32,
        };
        let count = self
            .executor
            .count(binding, &prompt, check)
            .with_context(|| Model::Generation(binding.clone()))?
            .filter(|&n| prompt.fits(n))
            .ok_or(InferenceError::InvalidInput)?;
        ensure!(count > 0, InferenceError::Failed);
        prompt.max_tokens = prompt.context_tokens - count as u32;
        let mut bytes = 0;
        let finish = self.generate(
            binding,
            &prompt,
            |part| {
                if part.is_empty() || (bytes == 0 && part.trim().is_empty()) {
                    return Ok(());
                }
                bytes += part.len();
                ensure!(bytes <= MAX_PROMPT, InferenceError::Failed);
                emit(part)
            },
            check,
        )?;
        ensure!(bytes > 0, InferenceError::Failed);
        Ok(finish)
    }

    pub fn generate(
        &self,
        binding: &Bound<LanguageModel>,
        prompt: &Prompt,
        emit: impl FnMut(&str) -> Result<()>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Finish> {
        validate_tools(binding, &prompt.tools, &prompt.tool_choice)
            .map_err(|field| anyhow::anyhow!("Invalid {field}"))?;
        validate_messages(&prompt.messages)?;
        // Every valid group of calls has an output.
        ensure!(
            binding.supports_tools() || prompt.messages.iter().all(|m| m["role"] != "tool"),
            "This model does not support function calls"
        );
        let finish = self.executor.generate(binding, prompt, emit, check)?;
        Ok(finish.resolve(&prompt.tools, &prompt.tool_choice))
    }
}

/// Instructions come first. Each group of calls is followed directly by one
/// output per call, in any order. Separate groups may reuse a call ID.
pub(crate) fn validate_messages(messages: &[Value]) -> Result<()> {
    let mut front = true;
    let mut pending = HashSet::new();
    for message in messages {
        let role = message["role"].as_str().context("Missing role")?;
        ensure!(
            matches!(role, "system" | "user" | "assistant" | "tool"),
            "Invalid role"
        );
        ensure!(role != "system" || front, "Misplaced instructions");
        front = role == "system";
        if role == "tool" {
            ensure!(
                message["tool_call_id"]
                    .as_str()
                    .is_some_and(|id| pending.remove(id)),
                "Unmatched function output"
            );
        } else {
            ensure!(pending.is_empty(), "Missing function output");
        }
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
                ensure!(!id.is_empty() && pending.insert(id), "Invalid call ID");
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
    }
    ensure!(pending.is_empty(), "Missing function output");
    Ok(())
}

impl Prompt {
    pub(crate) fn request(&self, count: bool) -> Result<Option<Vec<u8>>> {
        let bytes = serde_json::to_vec(&(count, self))?;
        // The decode request must fit too. JSON false is one byte longer than true.
        Ok((bytes.len() + usize::from(count) <= MAX_PROMPT).then_some(bytes))
    }
}

impl Executor {
    fn language_job(
        &self,
        binding: &Bound<LanguageModel>,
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
            &Model::Generation(binding.clone()),
            prompt.context_tokens,
            &request,
            check,
        )
        .map(Some)
    }

    pub(crate) fn count(
        &self,
        binding: &Bound<LanguageModel>,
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
        binding: &Bound<LanguageModel>,
        prompt: &Prompt,
        mut emit: impl FnMut(&str) -> Result<()>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Decoded> {
        // Filling the remaining context can add digits to the encoded output limit.
        let mut job = self
            .language_job(binding, prompt, false, check)?
            .ok_or(InferenceError::InvalidInput)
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
                    return Err(InferenceError::InvalidInput).context("Context limit exceeded");
                }
                Output::Count(_) => bail!("Unexpected count"),
            }
        }
        bail!("Missing completion reason")
    }
}

#[cfg(test)]
mod tests;

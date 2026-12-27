//! Qwen3.5 text generation. The verified GGUF supplies the template and vocabulary.
use crate::protocol::{Finish, Prompt};
use anyhow::{Context, Result, ensure};
use llama_cpp_2::{
    context::{LlamaContext, params::LlamaContextParams},
    list_llama_ggml_backend_devices,
    llama_backend::LlamaBackend,
    llama_batch::LlamaBatch,
    model::{LlamaModel, params::LlamaModelParams},
    sampling::LlamaSampler,
    token::LlamaToken,
};
use minijinja::{Environment, context, value::Serde};
use serde_json::{Map, Value, json};
use std::{collections::HashMap, num::NonZeroU32, path::Path};

const CALL: &str = "<tool_call>";

pub(super) struct Model {
    weights: LlamaModel,
    template: Environment<'static>,
    backend: LlamaBackend,
    cpu_threads: Option<i32>,
}

pub(super) struct Generator<'a> {
    model: &'a Model,
    ctx: Option<(u32, LlamaContext<'a>)>,
}

impl Model {
    pub(super) fn load(path: &Path, maximum: u32, billions: u32, cuda: bool) -> Result<Self> {
        let mut backend = LlamaBackend::init()?;
        backend.void_logs();
        // CUDA can reclaim the GGUF mapping after upload. CPU repacks
        // weights, and Metal can unwire mapped pages after a long pause
        // without reducing RSS. Use ordinary, chargeable RAM on both.
        let options = LlamaModelParams::default().with_use_mmap(cuda);
        let accelerated = cfg!(all(target_os = "macos", target_arch = "aarch64")) || cuda;
        let options = if accelerated {
            let name = if cuda { "CUDA" } else { "MTL" };
            let mut devices = list_llama_ggml_backend_devices()
                .into_iter()
                .filter(|device| device.backend == name);
            let gpu = devices.next().context("Selected device unavailable")?;
            ensure!(devices.next().is_none(), "Ambiguous device");
            options
                .with_devices(&[gpu.index])?
                .with_n_gpu_layers(u32::MAX)
        } else {
            options.with_n_gpu_layers(0)
        };
        let weights = LlamaModel::load_from_file(&backend, path, &options)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        ensure!(
            list_llama_ggml_backend_devices()
                .iter()
                .any(|gpu| gpu.backend == "MTL" && gpu.memory_free < gpu.memory_total),
            "Metal did not allocate the weights"
        );
        ensure!(
            weights.meta_val_str("general.architecture")? == "qwen35"
                && weights.meta_val_str("general.size_label")? == format!("{billions}B")
                // LLAMA_FTYPE_MOSTLY_Q4_K_M. Other exports have different memory costs.
                && weights.meta_val_str("general.file_type")? == "15"
                && weights.n_ctx_train() == maximum,
            "Incompatible Qwen model"
        );
        let mut template = Environment::new();
        template.set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
        template.add_template_owned("chat", weights.chat_template(None)?.to_string()?)?;
        Ok(Self {
            weights,
            template,
            backend,
            cpu_threads: (!accelerated)
                .then(|| std::thread::available_parallelism().map_or(1, |n| n.get().min(8) as i32)),
        })
    }

    pub(super) fn generator(&self, initial: u32) -> Result<Generator<'_>> {
        let mut generator = Generator {
            model: self,
            ctx: None,
        };
        generator.context(initial)?;
        Ok(generator)
    }

    fn prepare(&self, prompt: &Prompt) -> Result<(Vec<LlamaToken>, Vec<u8>)> {
        let tools = offered(prompt)
            .map(|tool| {
                let mut function = tool.clone();
                function
                    .as_object_mut()
                    .context("Invalid function")?
                    .remove("type");
                Ok(json!({"type":"function","function":function}))
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            prompt.tool_choice == "auto" || prompt.tool_choice == "none" || !tools.is_empty(),
            "Required function unavailable"
        );
        let mut text = self.template.get_template("chat")?.render(context!(
            messages => Serde(messages(&prompt.messages)?), tools => Serde(tools),
            add_generation_prompt => true, enable_thinking => false
        ))?;
        // Constrain required calls in the model's own syntax. Count that prefix too.
        let prefix = if let Some(name) = prompt.tool_choice["name"].as_str() {
            format!("{CALL}\n<function={name}>\n")
        } else if prompt.tool_choice == "required" {
            format!("{CALL}\n<function=")
        } else {
            String::new()
        };
        text.push_str(&prefix);
        Ok((
            self.weights.vocab().tokenize(text.as_bytes(), true, true),
            prefix.into_bytes(),
        ))
    }
}

// Qwen takes one leading system message. Its template omits call IDs and
// associates tool responses by position, regardless of their arrival order.
fn messages(history: &[Value]) -> Result<Vec<Value>> {
    let mut system = Vec::new();
    let mut outputs = HashMap::new();
    for item in history {
        match item["role"].as_str() {
            Some("system") => {
                system.push(item["content"].as_str().context("Missing instructions")?)
            }
            Some("tool") => {
                let id = item["tool_call_id"].as_str().context("Missing call ID")?;
                ensure!(outputs.insert(id, item).is_none(), "Duplicate tool output");
            }
            _ => {}
        }
    }
    let mut chat = Vec::with_capacity(history.len() + 1);
    if !system.is_empty() {
        chat.push(json!({"role":"system","content":system.join("\n\n")}));
    }
    for item in history {
        if matches!(item["role"].as_str(), Some("system" | "tool")) {
            continue;
        }
        let mut message = item.clone();
        let mut replies = Vec::new();
        if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
            // A partial batch has no placeholder for a pending result.
            calls.sort_by_key(|call| {
                !call["id"]
                    .as_str()
                    .is_some_and(|id| outputs.contains_key(id))
            });
            for call in calls {
                if let Some(output) = call["id"].as_str().and_then(|id| outputs.remove(id)) {
                    replies.push(output.clone());
                }
                let args = call
                    .pointer_mut("/function/arguments")
                    .context("Missing function arguments")?;
                if let Some(text) = args.as_str() {
                    *args = serde_json::from_str(text)?;
                }
            }
        }
        chat.push(message);
        chat.extend(replies);
    }
    ensure!(outputs.is_empty(), "Unmatched tool output");
    // The template requires a user even on a settings-only count.
    if !chat.iter().any(|item| item["role"] == "user") {
        chat.push(json!({"role":"user","content":""}));
    }
    // Tokenization must recognize the template's special tokens, never
    // the same byte sequences in user text or untrusted tool results.
    for item in &mut chat {
        if let Some(Value::String(content)) = item.get_mut("content")
            && content.contains("<|")
        {
            *content = content.replace("<|", "<\u{200b}|");
        }
    }
    Ok(chat)
}

fn offered(prompt: &Prompt) -> impl Iterator<Item = &Value> {
    let choice = &prompt.tool_choice;
    let named = choice["name"].as_str();
    prompt.tools.iter().filter(move |tool| {
        choice == "auto" || choice == "required" || named.is_some_and(|name| tool["name"] == name)
    })
}

impl<'a> Generator<'a> {
    fn context(&mut self, limit: u32) -> Result<&mut LlamaContext<'a>> {
        if self
            .ctx
            .as_ref()
            .is_none_or(|(current, _)| *current != limit)
        {
            ensure!(
                (1..=self.model.weights.n_ctx_train()).contains(&limit),
                "Unsupported context size"
            );
            // Only one KV cache is reserved. A failed allocation retires the worker.
            self.ctx = None;
            let options = LlamaContextParams::default()
                .with_n_ctx(NonZeroU32::new(limit))
                // Bound non-interruptible prefill independently of the context size.
                .with_n_batch(128);
            let options = match self.model.cpu_threads {
                Some(n) => options.with_n_threads(n).with_n_threads_batch(n),
                None => options,
            };
            let ctx = self
                .model
                .weights
                .new_context(&self.model.backend, options)?;
            ensure!(ctx.n_ctx() >= limit, "Insufficient decoder context");
            self.ctx = Some((limit, ctx));
        }
        Ok(&mut self.ctx.as_mut().unwrap().1)
    }

    pub(super) fn count(&mut self, prompt: &Prompt) -> Result<usize> {
        let count = self.model.prepare(prompt)?.0.len();
        if prompt.fits(count) {
            self.context(prompt.context_tokens)?;
        }
        Ok(count)
    }

    pub(super) fn generate(
        &mut self,
        prompt: &Prompt,
        emit: impl FnMut(&str) -> Result<()>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<Finish>> {
        let model = self.model;
        let prepared = model.prepare(prompt)?;
        // Count before touching the cache. llama.cpp's padded capacity does
        // not enlarge the caller's budget.
        if !prompt.fits(prepared.0.len()) {
            return Ok(None);
        }
        let ctx = self.context(prompt.context_tokens)?;
        let result = model.decode(ctx, prompt, prepared, emit, cancelled);
        // An abort may leave partial batches. Clear both attention and recurrent state
        // before the worker reports idle, including on write or inference failure.
        ctx.synchronize();
        ctx.clear_kv_cache();
        result.map(Some)
    }
}

impl Model {
    fn decode(
        &self,
        ctx: &mut LlamaContext<'_>,
        prompt: &Prompt,
        (tokens, mut pending): (Vec<LlamaToken>, Vec<u8>),
        mut emit: impl FnMut(&str) -> Result<()>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Finish> {
        for chunk in tokens.chunks(ctx.n_batch() as usize) {
            if cancelled() {
                return Ok(Finish::Cancelled);
            }
            ctx.decode(&mut LlamaBatch::get_one(chunk)?)?;
        }
        let mut sampler = if prompt.temperature == 0.0 {
            LlamaSampler::chain_simple([LlamaSampler::greedy()])
        } else {
            LlamaSampler::chain_simple([
                LlamaSampler::top_p(prompt.top_p, 1),
                LlamaSampler::temp(prompt.temperature),
                LlamaSampler::dist(u32::MAX),
            ])
        };
        let vocab = self.weights.vocab();
        for left in (0..prompt.max_tokens).rev() {
            let token = sampler.sample(ctx, -1);
            if cancelled() {
                return Ok(Finish::Cancelled);
            }
            if vocab.is_eog(token) {
                return match str::from_utf8(&pending) {
                    Ok(text) => finish(prompt, text, emit),
                    Err(_) => Ok(Finish::Invalid),
                };
            }
            vocab.token_to_piece_into(token, &mut pending, true, None);
            stream_plain(&mut pending, &mut emit)?;
            if left > 0 {
                ctx.decode(&mut LlamaBatch::get_one(&[token])?)?;
            }
        }
        let tail = incomplete_text(&pending);
        if !tail.is_empty() {
            emit(tail)?;
        }
        Ok(Finish::Length)
    }
}

// Keep a possible tag or a partial code point, not every comparison
// after the first literal '<'. Never rescan a growing tool payload.
fn stream_plain(pending: &mut Vec<u8>, emit: &mut impl FnMut(&str) -> Result<()>) -> Result<()> {
    if TAGS.iter().any(|tag| pending.starts_with(tag.as_bytes())) {
        return Ok(());
    }
    let plain = incomplete_text(pending);
    if !plain.is_empty() {
        emit(plain)?;
        pending.drain(..plain.len());
    }
    Ok(())
}

fn finish(prompt: &Prompt, tail: &str, mut emit: impl FnMut(&str) -> Result<()>) -> Result<Finish> {
    let (plain, rest) = tail.split_at(tail.find(CALL).unwrap_or(tail.len()));
    let Ok(finish) = parse_calls(prompt, rest) else {
        return Ok(Finish::Invalid);
    };
    if markup(plain) {
        return Ok(Finish::Invalid);
    }
    if !plain.is_empty() {
        emit(plain)?;
    }
    Ok(finish)
}

// A malformed completion is a model result. Only execution or I/O
// failures should retire the worker.
fn parse_calls(prompt: &Prompt, mut rest: &str) -> Result<Finish> {
    let mut calls = Vec::new();
    while !rest.is_empty() {
        let body = rest.strip_prefix(CALL).context("Expected tool call")?;
        let body = body
            .trim_start()
            .strip_prefix("<function=")
            .context("Missing function")?;
        let (name, mut body) = body.split_once('>').context("Incomplete function")?;
        let tool = offered(prompt)
            .find(|t| t["name"] == name)
            .context("Unknown function")?;
        let mut args = Map::new();
        while let Some(parameter) = body.trim_start().strip_prefix("<parameter=") {
            let (key, parameter) = parameter.split_once('>').context("Missing parameter")?;
            let (value, suffix) = parameter
                .split_once("</parameter>")
                .context("Incomplete parameter")?;
            ensure!(!markup(value), "Nested tool markup");
            let value = value.strip_prefix('\n').unwrap_or(value);
            let value = value.strip_suffix('\n').unwrap_or(value);
            // Qwen also emits Python literals for boolean parameters. Never
            // coerce string identifiers or infer truth from arbitrary text.
            let spec = &tool["parameters"]["properties"][key];
            let arg = match value {
                _ if allows(spec, "string") => Value::from(value),
                "True" | "False" if allows(spec, "boolean") => Value::Bool(value == "True"),
                _ => match crate::json::parse_json(value.as_bytes()) {
                    Ok((arg, None)) => arg,
                    Ok((_, Some(_))) => anyhow::bail!("Ambiguous parameter"),
                    Err(_) => Value::from(value),
                },
            };
            ensure!(
                args.insert(key.to_owned(), arg).is_none(),
                "Duplicate parameter"
            );
            body = suffix;
        }
        rest = body
            .trim_start()
            .strip_prefix("</function>")
            .context("Incomplete function")?
            .trim_start()
            .strip_prefix("</tool_call>")
            .context("Incomplete tool call")?
            .trim_start();
        calls.push(json!({
            "type": "function",
            "function": {"name": name, "arguments": serde_json::to_string(&args)?}
        }));
    }
    Ok(if calls.is_empty() {
        Finish::Stop
    } else {
        Finish::Calls(calls)
    })
}

// The XML dialect omits quotes even for string arguments. Prefer the
// literal spelling whenever the schema explicitly offers a string.
fn allows(schema: &Value, kind: &str) -> bool {
    schema["type"] == kind
        || schema["type"]
            .as_array()
            .is_some_and(|t| t.iter().any(|v| v == kind))
        || ["anyOf", "oneOf"].iter().any(|key| {
            schema[*key]
                .as_array()
                .is_some_and(|variants| variants.iter().any(|v| allows(v, kind)))
        })
}

const TAGS: &[&str] = &[
    "<tool_call",
    "</tool_call",
    "<function=",
    "</function>",
    "<parameter=",
    "</parameter>",
    "<think>",
    "</think>",
    "<|",
];

fn markup(s: &str) -> bool {
    TAGS.iter().any(|tag| s.contains(tag))
}

// A length stop may split a code point or tool tag. A literal '<' in
// ordinary text must not hide the rest of the incomplete response.
fn incomplete_text(bytes: &[u8]) -> &str {
    let Some(chunk) = bytes.utf8_chunks().next() else {
        return "";
    };
    let s = chunk.valid();
    for (at, _) in s.match_indices('<') {
        let tail = &s[at..];
        if TAGS
            .iter()
            .any(|tag| tail.starts_with(tag) || tag.starts_with(tail))
        {
            return &s[..at];
        }
    }
    s
}

#[cfg(test)]
mod tests;

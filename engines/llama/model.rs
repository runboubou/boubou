//! Shared GGUF loading, budget checks, decoder state and sampling.
#[path = "qwen35.rs"]
mod qwen35;
#[path = "text.rs"]
mod text;

use crate::{
    gguf::BATCH_TOKENS,
    protocol::{Decoded as Finish, Prompt},
};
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
use minijinja::Environment;
use serde_json::Value;
use std::{num::NonZeroU32, path::Path};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reader {
    Catalog(u32),
    Qwen,
    Text {
        probe: bool,
        hybrid: bool,
        layers: u32,
    },
}

enum Template {
    Qwen(Environment<'static>),
    Text(text::Template),
}

enum Output {
    Qwen(Vec<u8>),
    Text(text::Output),
}

pub(super) struct Model {
    weights: LlamaModel,
    template: Template,
    backend: LlamaBackend,
    cpu_threads: Option<i32>,
}

pub(super) struct Generator<'a> {
    model: &'a Model,
    ctx: Option<(u32, LlamaContext<'a>)>,
}

impl Model {
    pub(super) fn load(
        path: &Path,
        maximum: u32,
        initial: u32,
        cuda: bool,
        reader: Reader,
    ) -> Result<Self> {
        let probe = matches!(reader, Reader::Text { probe: true, .. });
        let mut backend = LlamaBackend::init()?;
        backend.void_logs();
        // CUDA can reclaim the GGUF mapping after upload. CPU repacks
        // weights, and Metal can unwire mapped pages after a long pause
        // without reducing RSS. Use ordinary, chargeable RAM on both.
        let options = LlamaModelParams::default()
            .with_use_mmap(cuda)
            .with_no_alloc(probe);
        let accelerated =
            !probe && (cfg!(all(target_os = "macos", target_arch = "aarch64")) || cuda);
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
        let mut weights = LlamaModel::load_from_file(&backend, path, &options)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        ensure!(
            probe
                || list_llama_ggml_backend_devices()
                    .iter()
                    .any(|gpu| gpu.backend == "MTL" && gpu.memory_free < gpu.memory_total),
            "Metal did not allocate the weights"
        );

        ensure!(
            weights.n_ctx_train() == maximum && (1..=maximum).contains(&initial),
            "Incompatible model context"
        );
        let mut env = Environment::new();
        env.set_unknown_method_callback(minijinja_contrib::pycompat::unknown_method_callback);
        let source = weights.chat_template(None)?.to_string()?;
        let template = match reader {
            Reader::Text { hybrid, layers, .. } => {
                check_decoder(&mut weights, hybrid, layers, probe)?;
                Template::Text(crate::alloc::bounded(|| {
                    text::Template::new(env, source, &weights.vocab(), initial)
                })?)
            }
            Reader::Catalog(_) | Reader::Qwen => {
                ensure!(
                    weights.meta_val_str("general.architecture")? == "qwen35",
                    "Incompatible Qwen model"
                );
                // A fine-tune's size label may be rounded. Pinned exports
                // already passed the stricter tensor and tokenizer checks.
                if let Reader::Catalog(billions) = reader {
                    ensure!(
                        weights.meta_val_str("general.size_label")? == format!("{billions}B")
                            && weights.meta_val_str("general.file_type")? == "15",
                        "Incompatible Qwen model"
                    );
                }
                env.add_template_owned("chat", source)?;
                Template::Qwen(env)
            }
        };
        Ok(Self {
            weights,
            template,
            backend,
            cpu_threads: (!accelerated).then(|| crate::worker::available_threads().min(8) as i32),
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

    fn prepare(&self, prompt: &Prompt) -> Result<(Vec<LlamaToken>, Output)> {
        let vocab = self.weights.vocab();
        let (text, output) = match &self.template {
            Template::Text(template) => {
                let (text, output) = crate::alloc::bounded(|| template.prepare(prompt))
                    .context(crate::worker::InvalidInput)?;
                (text, Output::Text(output))
            }
            Template::Qwen(template) => {
                let (text, prefix) = qwen35::prepare(template, prompt)?;
                (text, Output::Qwen(prefix))
            }
        };
        let tokens = vocab.tokenize(text.as_bytes(), true, true);
        ensure!(!tokens.is_empty(), crate::worker::InvalidInput);
        Ok((tokens, output))
    }
}

// Runtime validates role order. Both template paths take at most one
// leading system message, preserving the caller's instruction order.
fn instructions(history: &[Value]) -> Result<(Option<String>, &[Value])> {
    let front = history.iter().take_while(|m| m["role"] == "system").count();
    let (system, rest) = history.split_at(front);
    let strings = system
        .iter()
        .map(|m| m["content"].as_str().context("Missing instructions"))
        .collect::<Result<Vec<_>>>()?;
    Ok(((!strings.is_empty()).then(|| strings.join("\n\n")), rest))
}

// The effective attention mode is a context property. A single token is
// sufficient to ask the backend. no_alloc skips weights, KV and the
// compute graph, but recurrent state still consumes probe memory.
fn check_decoder(weights: &mut LlamaModel, hybrid: bool, layers: u32, probe: bool) -> Result<()> {
    use llama_cpp_sys_2 as sys;
    ensure!(
        !weights.is_recurrent() && weights.is_hybrid() == hybrid,
        "Unsupported decoder memory layout"
    );
    const {
        assert!(size_of::<LlamaModel>() == size_of::<*mut sys::llama_model>());
        assert!(align_of::<LlamaModel>() == align_of::<*mut sys::llama_model>());
    }
    // SAFETY: In the pinned 0.1.161 bindings, both LlamaModel and its Ptr
    // are repr(transparent) wrappers around NonNull<llama_model>. We hold
    // an exclusive borrow until the short-lived context has been freed.
    unsafe {
        let model = *std::ptr::from_mut(weights).cast::<*mut sys::llama_model>();
        ensure!(
            sys::llama_model_has_decoder(model)
                && !sys::llama_model_has_encoder(model)
                && !sys::llama_model_is_diffusion(model),
            "Expected a text decoder"
        );
        // The public layer count excludes auxiliary prediction layers.
        let decoder = sys::llama_model_n_layer(model);
        ensure!(
            decoder > 0 && decoder + sys::llama_model_n_layer_nextn(model) <= layers as i32,
            "Invalid decoder layer count"
        );
        // Repeat model checks on every load, including warm pins. Only the
        // no-allocation probe needs a separate one-token context.
        if !probe {
            return Ok(());
        }
        let mut params = sys::llama_context_default_params();
        params.n_ctx = 1;
        params.n_batch = 1;
        params.n_ubatch = 1;
        let ctx = sys::llama_init_from_model(model, params);
        ensure!(!ctx.is_null(), "Unsupported decoder context");
        let causal = !sys::llama_get_memory(ctx).is_null()
            && sys::llama_get_causal_attn(ctx)
            && sys::llama_pooling_type(ctx) == sys::LLAMA_POOLING_TYPE_NONE;
        sys::llama_free(ctx);
        ensure!(causal, "Expected causal text generation");
    }
    Ok(())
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
                .with_n_batch(BATCH_TOKENS);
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

    pub(super) fn count(
        &mut self,
        prompt: &Prompt,
        cancelled: impl FnOnce() -> bool,
    ) -> Result<usize> {
        let count = self.model.prepare(prompt)?.0.len();
        if prompt.fits(count) && !cancelled() {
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
        if cancelled() {
            return Ok(Some(Finish::Cancelled));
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
        (tokens, mut output): (Vec<LlamaToken>, Output),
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

        let mut reason = Finish::Length;
        for left in (0..prompt.max_tokens).rev() {
            let token = sampler.sample(ctx, -1);
            if cancelled() {
                return Ok(Finish::Cancelled);
            }
            if vocab.is_eog(token) {
                reason = Finish::Stop;
                break;
            }
            match &mut output {
                Output::Text(output) => {
                    if let Some(end) = output.token(&vocab, token, &mut emit)? {
                        reason = end;
                        break;
                    }
                }
                Output::Qwen(pending) => {
                    vocab.token_to_piece_into(token, pending, true, None);
                    qwen35::stream_plain(pending, &mut emit)?;
                }
            }
            if left > 0 {
                ctx.decode(&mut LlamaBatch::get_one(&[token])?)?;
            }
        }
        match output {
            Output::Text(output) => output.finish(reason, emit),
            Output::Qwen(pending) if matches!(reason, Finish::Length) => {
                let tail = qwen35::incomplete_text(&pending);
                if !tail.is_empty() {
                    emit(tail)?;
                }
                Ok(Finish::Length)
            }
            Output::Qwen(pending) => match str::from_utf8(&pending) {
                Ok(text) => qwen35::finish(prompt, text, emit),
                Err(_) => Ok(Finish::Invalid),
            },
        }
    }
}

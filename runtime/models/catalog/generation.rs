use super::{Asset, Bound, Generator, LanguageModel, Unsupported, resolve};
use crate::models::pin::{BATCH_TOKENS, Layout};

const DEFAULT_CONTEXT: u32 = 8192;
const DEFAULT_OUTPUT: u32 = 1024;
const CONTEXT_ALIGN: u32 = 256;

/// The prompt and reply share one budget. An uncapped reply may use
/// what remains after counting the actual input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TokenBudget {
    pub total: u32,
    pub output: Option<u32>,
}

impl TokenBudget {
    pub(crate) fn reserve(self) -> u32 {
        self.output.unwrap_or(1)
    }
}

const fn generator_table(cuda: bool) -> [LanguageModel; 4] {
    let qwen = LanguageModel {
        cuda,
        model: "Qwen3.5-4B-Q4_K_M",
        billions: 4,
        backend: "llama.cpp",
        reader: Generator::Qwen35,
        context_tokens: 262_144,
        defaults: TokenBudget {
            total: DEFAULT_CONTEXT,
            output: Some(DEFAULT_OUTPUT),
        },
        // FP16 keys and values for 8 attention layers, 4 heads, width 256.
        kv_bytes: 2 * 2 * 8 * 4 * 256,
        weights: Some(Asset {
            path: "hub/models--unsloth--Qwen3.5-4B-GGUF/snapshots/e87f176479d0855a907a41277aca2f8ee7a09523/Qwen3.5-4B-Q4_K_M.gguf",
            size: 2740937888,
            sha256: "00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4",
        }),
        peak: 4 << 30,
    };

    [
        LanguageModel { ..qwen },
        LanguageModel {
            model: "Qwen3.5-2B-Q4_K_M",
            billions: 2,
            weights: Some(Asset {
                path: "hub/models--unsloth--Qwen3.5-2B-GGUF/snapshots/f6d5376be1edb4d416d56da11e5397a961aca8ae/Qwen3.5-2B-Q4_K_M.gguf",
                size: 1280835840,
                sha256: "aaf42c8b7c3cab2bf3d69c355048d4a0ee9973d48f16c731c0520ee914699223",
            }),
            peak: 3 << 30,
            kv_bytes: 2 * 2 * 6 * 2 * 256,
            ..qwen
        },
        LanguageModel {
            model: "Qwen3.5-9B-Q4_K_M",
            billions: 9,
            weights: Some(Asset {
                path: "hub/models--unsloth--Qwen3.5-9B-GGUF/snapshots/3885219b6810b007914f3a7950a8d1b469d598a5/Qwen3.5-9B-Q4_K_M.gguf",
                size: 5680522464,
                sha256: "03b74727a860a56338e042c4420bb3f04b2fec5734175f4cb9fa853daf52b7e8",
            }),
            peak: 8 << 30,
            kv_bytes: 2 * 2 * 8 * 4 * 256,
            ..qwen
        },
        LanguageModel {
            model: "Qwen3.5-27B-Q4_K_M",
            billions: 27,
            weights: Some(Asset {
                path: "hub/models--unsloth--Qwen3.5-27B-GGUF/snapshots/3221f178a6b842d04f1fb42f1c413534adcc0a6a/Qwen3.5-27B-Q4_K_M.gguf",
                size: 16740812704,
                sha256: "84b5f7f112156d63836a01a69dc3f11a6ba63b10a23b8ca7a7efaf52d5a2d806",
            }),
            peak: 22 << 30,
            kv_bytes: 2 * 2 * 16 * 4 * 256,
            ..qwen
        },
    ]
}

pub(super) const GENERATORS: &[LanguageModel] =
    &generator_table(cfg!(all(windows, feature = "cuda")));

fn use_cuda() -> Result<bool, &'static str> {
    #[cfg(all(windows, feature = "cuda"))]
    {
        crate::platform::device().map_err(|e| crate::platform::cuda_error(&e))?;
        Ok(true)
    }
    #[cfg(all(target_os = "linux", feature = "cuda"))]
    {
        match crate::platform::device() {
            Ok(Some(_)) => Ok(true),
            Ok(None) => Ok(false),
            Err(_) => Err("Cannot verify the selected CUDA device or driver."),
        }
    }
    #[cfg(not(all(feature = "cuda", any(windows, target_os = "linux"))))]
    {
        Ok(false)
    }
}

pub(super) fn generators() -> Result<&'static [LanguageModel], &'static str> {
    if use_cuda()? {
        const GPU: &[LanguageModel] = &generator_table(true);
        Ok(GPU)
    } else {
        Ok(GENERATORS)
    }
}

/// Use the same llama placement as the catalog. A Hub selection without a
/// header is only a preflight for CLI input and the known transfer size.
pub(in crate::models) fn gguf(
    backend: Option<&str>,
    bytes: u64,
    layout: Option<&Layout>,
) -> Result<Bound<LanguageModel>, Unsupported> {
    if backend.is_some_and(|name| name != "llama.cpp") {
        return Err(Unsupported::Backend);
    }
    let cuda = use_cuda().map_err(Unsupported::Hardware)?;
    let context_tokens = layout.map_or(DEFAULT_CONTEXT, |g| g.context);
    let total = context_tokens.min(DEFAULT_CONTEXT);
    // All eligible placements need at least this much workspace beyond
    // the weights, even before the header gives us the exact layout.
    let mut peak = bytes + (1 << 30);
    let mut kv_bytes = 0;
    if let Some(g) = layout {
        let batch = u64::from(BATCH_TOKENS);
        // One staging buffer, a possibly duplicated output embedding, and
        // headroom for the tokenizer, render, allocator and graph workspace.
        peak += g.stage + g.tied + g.state_bytes() + batch * 4 * u64::from(g.vocab);
        // Charge every layer for full FP16 K and V, even with a sliding
        // window. Also allow for two attention scores and masks per batch.
        let kv = 2
            * u64::from(g.layers)
            * u64::from(g.kv_heads)
            * (u64::from(g.key) + u64::from(g.value));
        kv_bytes = kv + batch * 4 * (2 * u64::from(g.heads) + 2);
        peak = peak.saturating_add(
            kv_bytes.saturating_mul(u64::from(total.next_multiple_of(CONTEXT_ALIGN))),
        );
    }
    Ok(Bound {
        profile: LanguageModel {
            model: "gguf",
            backend: "llama.cpp",
            billions: 0,
            cuda,
            reader: Generator::Gguf,
            context_tokens,
            defaults: TokenBudget {
                total,
                output: Some(DEFAULT_OUTPUT.min(total / 2)),
            },
            weights: None,
            peak,
            kv_bytes,
        },
        pin: None,
        speaker: 0,
    })
}

impl Bound<LanguageModel> {
    pub fn id(&self) -> &str {
        self.pin().map_or(self.model, |pin| &pin.id)
    }
}

impl LanguageModel {
    /// Whether this binding supports structured function calls.
    pub fn supports_tools(&self) -> bool {
        matches!(self.reader, Generator::Qwen35)
    }

    pub fn default_sampling(&self) -> (f64, f64) {
        (0., 1.)
    }

    // The default cache is included in the launch peak. llama.cpp rounds
    // physical capacity to 256 slots, never the caller's logical budget.
    pub(crate) fn peak_for(&self, tokens: u32) -> u64 {
        let blocks = tokens
            .div_ceil(CONTEXT_ALIGN)
            .saturating_sub(self.defaults.total.div_ceil(CONTEXT_ALIGN));
        self.peak.saturating_add(
            (u64::from(blocks) * u64::from(CONTEXT_ALIGN)).saturating_mul(self.kv_bytes),
        )
    }

    pub(crate) fn sampling(&self, temperature: f64, top_p: f64) -> Result<(), &'static str> {
        // Reject out-of-range values before converting to the sampler's
        // precision. Underflow to zero would silently switch to greedy.
        let underflows = |n: f64| n != 0. && n as f32 == 0.;
        if !(0.0..=f64::from(f32::MAX)).contains(&temperature) || underflows(temperature) {
            return Err("temperature");
        }
        if !(0.0..=1.0).contains(&top_p) || underflows(top_p) {
            return Err("top_p");
        }
        Ok(())
    }
}

pub fn generation(model: &str, backend: Option<&str>) -> Result<Bound<LanguageModel>, Unsupported> {
    let choose =
        |table: &'static [LanguageModel]| resolve(table, model, backend, |b| (b.model, b.backend));
    match generators() {
        Ok(table) => choose(table).map(Bound::builtin),
        // Invalid model and backend IDs still fail on an unsupported host.
        Err(reason) => choose(GENERATORS).and(Err(Unsupported::Hardware(reason))),
    }
}

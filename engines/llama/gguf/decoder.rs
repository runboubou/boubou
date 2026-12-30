//! Portable dimensions for a single-file causal transformer. The isolated
//! reader still checks the native graph and the actual chat template.
use super::{
    ARRAY, BOOL, F32, INT32, Metadata, Q6_K, Q8_0, STRING, Tensors, UINT32, read_u32, read_u64,
    string, uint,
};
use anyhow::{Context, Result, ensure};

const MAX_LAYERS: u32 = 512;
const MAX_WIDTH: u32 = 1 << 20;
// Within the graph workspace, allow at most 64 MiB per F32 projection.
// The vocabulary-sized logits are charged separately.
const MAX_PROJECTION: u32 = (64 << 20) / (4 * super::BATCH_TOKENS);

#[derive(Debug, PartialEq, Eq)]
pub struct Layout {
    pub architecture: String,
    pub context: u32,
    pub width: u32,
    pub layers: u32,
    pub heads: u32,
    pub kv_heads: u32,
    pub key: u32,
    pub value: u32,
    pub vocab: u32,
    pub quant: u32,
    /// Largest single tensor staged for a non-mapped load.
    pub stage: u64,
    /// Input embeddings that may also be placed on the output device.
    pub tied: u64,
    /// F32 elements for a single sequence in a recurrent layer, if present.
    pub recurrent: u32,
}

impl Layout {
    pub fn variant(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}",
            self.architecture,
            self.context,
            self.width,
            self.layers,
            self.heads,
            self.kv_heads,
            self.key,
            self.value,
            self.vocab,
            self.quant,
            self.stage,
            self.tied,
            self.recurrent
        )
    }

    /// Preflight can run without any files. Both readers must compare these
    /// dimensions with the actual header before accepting the binding.
    pub fn parse(variant: &str) -> Result<Self> {
        let mut fields = variant.split(':');
        let architecture = architecture(fields.next().unwrap())?;
        let mut number = || fields.next().context("Incomplete GGUF variant");
        let layout = Self {
            architecture,
            context: number()?.parse()?,
            width: number()?.parse()?,
            layers: number()?.parse()?,
            heads: number()?.parse()?,
            kv_heads: number()?.parse()?,
            key: number()?.parse()?,
            value: number()?.parse()?,
            vocab: number()?.parse()?,
            quant: number()?.parse()?,
            stage: number()?.parse()?,
            tied: number()?.parse()?,
            recurrent: number()?.parse()?,
        };
        ensure!(layout.variant() == variant, "Noncanonical GGUF variant");
        layout.validate()?;
        Ok(layout)
    }

    pub fn state_bytes(&self) -> u64 {
        4 * u64::from(self.layers) * u64::from(self.recurrent)
    }

    fn validate(&self) -> Result<()> {
        // The loader uses signed positions, a 256-slot padded context and
        // LLAMA_MAX_LAYERS. Bound the widths and vocabulary independently
        // before using a portable record for buffer sizing.
        ensure!(
            (2..=i32::MAX as u32 - 255).contains(&self.context)
                && (1..=i64::MAX as u64).contains(&self.stage)
                && self.tied <= self.stage
                && (1..=MAX_LAYERS).contains(&self.layers)
                && [
                    self.width,
                    self.heads,
                    self.kv_heads,
                    self.key,
                    self.value,
                    self.vocab
                ]
                .into_iter()
                .all(|n| (1..=MAX_WIDTH).contains(&n))
                && self.width <= MAX_PROJECTION
                && self.kv_heads <= self.heads
                && (self.layers > 1 || self.heads.is_multiple_of(self.kv_heads))
                && self
                    .heads
                    .checked_mul(self.key.max(self.value))
                    .is_some_and(|n| n <= MAX_PROJECTION),
            "Unsupported GGUF transformer dimensions"
        );
        // Unlike KV, llama.cpp materializes recurrent state even in no_alloc
        // mode. Leave the rest of the probe budget for the vocabulary and graph.
        ensure!(
            self.state_bytes() <= 256 << 20,
            "GGUF recurrent state is too large for inspection"
        );
        ensure!(
            super::FILE_TYPES
                .get(self.quant as usize)
                .is_some_and(|name| !name.is_empty()),
            "Unsupported GGUF file type {}",
            self.quant
        );
        Ok(())
    }
}

fn architecture(name: &str) -> Result<String> {
    ensure!(
        !matches!(
            name,
            "llama-embed" | "gemma-embedding" | "qwen3tts" | "pockettts"
        ),
        "This GGUF does not produce text"
    );
    ensure!(
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')),
        "Invalid GGUF architecture"
    );
    Ok(name.into())
}

fn per_layer(mut raw: &[u8], layers: u32) -> Result<Vec<u32>> {
    ensure!(
        (1..=MAX_LAYERS).contains(&layers),
        "Invalid GGUF layer count"
    );
    let values = if let Some(n) = uint(raw) {
        vec![n; layers as usize]
    } else {
        ensure!(
            read_u32(&mut raw)? == ARRAY
                && matches!(read_u32(&mut raw)?, UINT32 | INT32)
                && read_u64(&mut raw)? == u64::from(layers),
            "Expected one GGUF dimension per layer"
        );
        (0..layers)
            .map(|_| read_u32(&mut raw))
            .collect::<Result<_>>()?
    };
    ensure!(
        values.iter().all(|&n| n <= MAX_WIDTH),
        "Invalid GGUF dimension"
    );
    Ok(values)
}

pub(super) fn layout(values: &Metadata, weights: &Tensors) -> Result<Layout> {
    let text = |name: &str| {
        values
            .get(name)
            .and_then(|v| string(v))
            .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
            .with_context(|| format!("Missing or invalid GGUF {name}"))
    };
    let number = |name: &str| {
        values
            .get(name)
            .map(|v| uint(v).with_context(|| format!("Invalid GGUF {name}")))
            .transpose()
    };
    let arch = architecture(text("general.architecture")?)?;
    ensure!(
        (!values.contains_key("general.type") || text("general.type")? == "model")
            && !values.keys().any(|key| key.starts_with("split.")
                || key.starts_with("adapter.")
                || key.starts_with("general.tensor_extra.")),
        "Expected a single, standalone GGUF model"
    );
    let prefix = format!("{arch}.");
    let field = |name: &str| number(&format!("{prefix}{name}"));
    let required =
        |name: &str| field(name)?.with_context(|| format!("Missing GGUF {prefix}{name}"));
    ensure!(
        field("expert_count")?.unwrap_or(0) <= 1,
        "Mixture-of-experts GGUFs need a different memory estimate"
    );
    ensure!(
        values
            .get(&format!("{prefix}attention.causal"))
            .is_none_or(|v| v == &[BOOL as u8, 0, 0, 0, 1])
            && field("pooling_type")?.unwrap_or(0) == 0
            && field("attention.sliding_window")?.is_none_or(|n| n <= i32::MAX as u32)
            && !values
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .any(|k| k.starts_with("adapters.")
                    || k.starts_with("kda.")
                    || k.starts_with("ple.")
                    || k.starts_with("wkv.")
                    || k.starts_with("hyper_connection.")
                    || k.starts_with("attention.indexer.")
                    || k.starts_with("attention.kv_lora_rank")
                    || k.contains("_mla")
                    || k.starts_with("time_mix_")
                    || k.starts_with("classifier.")
                    || k == "decoder_block_count"),
        "Expected a causal GGUF decoder with conventional attention"
    );
    ensure!(
        !matches!(text("tokenizer.ggml.model")?, "none" | "no_vocab" | "test"),
        "Missing GGUF tokenizer"
    );
    ensure!(
        text("tokenizer.chat_template")?.len() <= 256 << 10,
        "Oversized GGUF chat template"
    );
    let mut tokens = values
        .get("tokenizer.ggml.tokens")
        .and_then(|v| v.strip_prefix(&ARRAY.to_le_bytes()))
        .and_then(|v| v.strip_prefix(&STRING.to_le_bytes()))
        .context("Missing GGUF token vocabulary")?;
    let vocab = u32::try_from(read_u64(&mut tokens)?)?;
    ensure!(
        field("vocab_size")?.is_none_or(|n| n == vocab),
        "Inconsistent GGUF vocabulary"
    );
    let width = required("embedding_length")?;
    let layers = required("block_count")?;
    // Auxiliary prediction weights can be distributed separately and
    // parsed by llama.cpp even when there is no standalone decoder.
    if let Some(aux) = field("nextn_predict_layers")?
        && aux > 0
    {
        ensure!(
            aux < layers && weights.keys().any(|name| name.starts_with("blk.0.")),
            "Expected a standalone GGUF decoder"
        );
    }
    let dimensions = |name: &str| {
        let key = format!("{prefix}{name}");
        values
            .get(&key)
            .map(|v| per_layer(v, layers).with_context(|| format!("Invalid {key}")))
            .transpose()
    };
    // llama_hparams::n_embd_r and n_embd_s, with one sequence and no
    // rollback. Count both buffers even on layers that also use attention.
    let state_dim = |key| -> Result<u64> {
        let n = required(key)?;
        ensure!((1..=MAX_WIDTH).contains(&n), "Invalid GGUF {key}");
        Ok(n.into())
    };
    let has_ssm = values.keys().any(|key| {
        key.strip_prefix(&prefix)
            .is_some_and(|k| k.starts_with("ssm."))
    });
    // An explicit mask can replace a regular interval. Only accept it
    // with a known state layout. Charge every layer regardless of the mask.
    if let Some(mask) = values.get(&format!("{prefix}attention.recurrent_layers")) {
        let mut raw = mask.as_slice();
        ensure!(
            has_ssm
                && read_u32(&mut raw)? == ARRAY
                && matches!(read_u32(&mut raw)?, BOOL | INT32 | UINT32)
                && read_u64(&mut raw)? == u64::from(layers),
            "Unsupported GGUF recurrent layers"
        );
    }
    let recurrent = if let Some(cache) = field("shortconv.l_cache")? {
        ensure!(
            !has_ssm && (2..=MAX_WIDTH).contains(&cache),
            "Invalid GGUF convolution"
        );
        u64::from(width) * u64::from(cache - 1)
    } else if has_ssm {
        let conv = state_dim("ssm.conv_kernel")?;
        let inner = state_dim("ssm.inner_size")?;
        // Ungrouped SSMs have a separate projection instead of grouped B/C.
        let groups = field("ssm.group_count")?.unwrap_or(0);
        ensure!(
            groups <= MAX_WIDTH
                && (groups != 0 || weights.keys().any(|s| s.ends_with(".ssm_x.weight"))),
            "Invalid GGUF ssm.group_count"
        );
        let state = state_dim("ssm.state_size")?;
        state_dim("ssm.time_step_rank")?;
        let span = inner + 2 * u64::from(groups) * state;
        ensure!(
            span <= u64::from(MAX_PROJECTION),
            "Invalid GGUF state width"
        );
        (conv - 1) * span + state * inner
    } else {
        0
    };
    // Embeddings are addressed by row and output logits have their own
    // vocabulary budget. Other matrices can project across multiple layers.
    let vocab_matrix = |name: &str| {
        matches!(
            name,
            "token_embd.weight" | "per_layer_token_embd.weight" | "output.weight"
        ) || name.ends_with(".nextn.embed_tokens.weight")
            || name.ends_with(".nextn.shared_head_head.weight")
    };
    ensure!(
        dimensions("feed_forward_length")?.is_none_or(|ff| ff.iter().all(|&n| n <= MAX_PROJECTION))
            && weights.iter().all(|(name, tensor)| {
                let axis = usize::from(!vocab_matrix(name));
                tensor
                    .shape
                    .get(axis)
                    .is_none_or(|&n| n <= u64::from(MAX_PROJECTION))
            }),
        "Oversized GGUF projection"
    );
    let heads = dimensions("attention.head_count")?.context("Missing GGUF attention heads")?;
    let kv = dimensions("attention.head_count_kv")?;
    let kv = kv.as_ref().unwrap_or(&heads);
    // Blocks may share tensors, or skip attention or FFN entirely. The
    // native probe checks the graph. Bound the cache by the layer maxima.
    ensure!(
        heads
            .iter()
            .zip(kv)
            .all(|(&h, &k)| k == 0 || (h > 0 && h.is_multiple_of(k))),
        "Invalid GGUF grouped attention"
    );
    // llama.cpp infers default K and V widths from layer zero.
    let size = width.checked_div(heads[0]).unwrap_or(0);
    // Sliding-window layers can use their own head widths. Budget every
    // layer at the larger width, even where llama.cpp stores fewer slots.
    let head_size = |field_name: &str| -> Result<u32> {
        let full = field(field_name)?.unwrap_or(size);
        let swa = field(&format!("{field_name}_swa"))?.unwrap_or(full);
        ensure!(full > 0 && swa > 0, "Invalid GGUF head width");
        Ok(full.max(swa))
    };
    let embedding = weights
        .get("token_embd.weight")
        .context("Missing GGUF token embedding")?;
    let layout = Layout {
        architecture: arch,
        context: required("context_length")?,
        width,
        // Loops share weights but each pass has its own KV cache.
        layers: layers
            .checked_mul(field("num_loops")?.unwrap_or(1))
            .context("Invalid GGUF layer count")?,
        heads: *heads.iter().max().unwrap(),
        kv_heads: *kv.iter().max().unwrap(),
        key: head_size("attention.key_length")?,
        value: head_size("attention.value_length")?,
        vocab,
        quant: number("general.file_type")?.context("Missing GGUF file type")?,
        recurrent: recurrent.try_into().context("Oversized GGUF state")?,
        stage: weights.values().map(|t| t.bytes).max().unwrap(),
        tied: if weights.contains_key("output.weight") {
            0
        } else {
            embedding.bytes
        },
    };
    layout.validate()?;
    ensure!(
        embedding.shape == [u64::from(width), u64::from(vocab)],
        "Incompatible GGUF token embedding"
    );
    // general.file_type identifies the export recipe. Row widths and
    // per-tensor overrides can replace every nominal block in a mixed export.
    let floats = |kind| matches!(kind, F32 | 1 | 30);
    // Embeddings and output weights often use a different precision.
    // They cannot by themselves show the precision of the decoder blocks.
    let blocks = || {
        weights.iter().filter_map(|(name, t)| {
            (name.starts_with("blk.") && t.shape.len() >= 2 && !vocab_matrix(name))
                .then_some(t.kind)
        })
    };
    let storage = match layout.quant {
        // llama.cpp permits separate embedding and output types even for
        // floating-point exports. Decoder blocks must still match the recipe.
        0 | 1 | 32 => {
            let kind = if layout.quant == 32 { 30 } else { layout.quant };
            blocks().any(|n| n == kind)
                && weights.iter().all(|(name, t)| {
                    t.kind == F32 || (kind != F32 && floats(t.kind)) || vocab_matrix(name)
                })
        }
        // Even mostly-Q8_0 exports can use a different storage type for
        // individual matrices. Q6_K may fall back to Q8_0 for narrow rows.
        7 => blocks().any(|n| n == Q8_0),
        18 => blocks().any(|n| matches!(n, Q6_K | Q8_0)),
        _ => blocks().any(|n| !floats(n)),
    };
    ensure!(
        storage && number("general.quantization_version")?.is_none_or(|version| version == 2),
        "GGUF tensors do not match the declared quantization"
    );
    Ok(layout)
}

#[cfg(test)]
mod tests {
    use super::super::{Q4_K, header, scalar};
    use super::*;

    fn text(s: &str) -> Vec<u8> {
        let mut v = STRING.to_le_bytes().to_vec();
        v.extend((s.len() as u64).to_le_bytes());
        v.extend(s.as_bytes());
        v
    }

    fn number(n: u32) -> Vec<u8> {
        scalar(UINT32, n).to_vec()
    }

    // Metadata and three tensors suffice for preflight. Only the isolated native
    // reader can establish that a complete model implements this architecture.
    fn scan(change: impl FnOnce(&mut Metadata)) -> Result<Layout> {
        scan_with(change, |_| {})
    }

    fn scan_with(
        change: impl FnOnce(&mut Metadata),
        add: impl FnOnce(&mut Tensors),
    ) -> Result<Layout> {
        let mut tokens = [ARRAY, STRING, 2, 0].map(u32::to_le_bytes).concat();
        tokens.extend(&text("A")[4..]);
        tokens.extend(&text("B")[4..]);
        let mut values = Metadata::from([
            ("general.architecture".into(), text("new-model")),
            ("general.file_type".into(), number(15)),
            ("tokenizer.ggml.model".into(), text("llama")),
            ("tokenizer.ggml.tokens".into(), tokens),
            ("tokenizer.chat_template".into(), text("{{ messages }}")),
            ("new-model.context_length".into(), number(1024)),
            ("new-model.embedding_length".into(), number(256)),
            ("new-model.block_count".into(), number(2)),
            ("new-model.attention.head_count".into(), number(4)),
        ]);
        change(&mut values);
        let mut bytes = b"GGUF\x03\0\0\0".to_vec();
        bytes.extend(3u64.to_le_bytes());
        bytes.extend((values.len() as u64).to_le_bytes());
        for (key, value) in values {
            bytes.extend(&text(&key)[4..]);
            bytes.extend(value);
        }
        for (name, rows, kind, offset) in [
            ("token_embd.weight", 2u64, Q8_0, 0u64),
            ("blk.0.attn_q.weight", 256, Q4_K, 544),
            ("blk.1.attn_q.weight", 256, Q4_K, 544 + 36864),
        ] {
            bytes.extend(&text(name)[4..]);
            bytes.extend(2u32.to_le_bytes());
            bytes.extend(256u64.to_le_bytes());
            bytes.extend(rows.to_le_bytes());
            bytes.extend(kind.to_le_bytes());
            bytes.extend(offset.to_le_bytes());
        }
        let size = (bytes.len() as u64).next_multiple_of(32) + 544 + 2 * 36864;
        let (values, mut weights) = header(bytes.as_slice(), size)?;
        add(&mut weights);
        layout(&values, &weights)
    }

    #[test]
    fn repeated_layers_share_weights_but_count_each_cache() -> Result<()> {
        let model = scan(|m| {
            m.insert("new-model.num_loops".into(), number(4));
        })?;
        assert_eq!(model.layers, 8);
        assert_eq!(Layout::parse(&model.variant())?, model);
        Ok(())
    }

    #[test]
    fn prediction_heads_alone_are_not_a_decoder() -> Result<()> {
        let auxiliary = |m: &mut Metadata| {
            m.insert("new-model.nextn_predict_layers".into(), number(1));
        };
        assert_eq!(scan(auxiliary)?.layers, 2);
        assert!(
            scan_with(auxiliary, |w| {
                w.remove("blk.0.attn_q.weight");
            })
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn preflight_uses_verified_dimensions_even_for_an_unlisted_decoder() -> Result<()> {
        let model = scan(|_| {})?;
        let variant = "new-model:1024:256:2:4:4:64:64:2:15:36864:544:0";
        assert_eq!(model.variant(), variant);
        assert_eq!(Layout::parse(variant)?, model);
        let model = scan(|m| {
            m.insert("new-model.attention.head_count_kv".into(), number(1));
            m.insert("new-model.attention.value_length".into(), number(128));
            m.insert("new-model.attention.key_length_swa".into(), number(96));
        })?;
        assert_eq!((model.kv_heads, model.key, model.value), (1, 96, 128));
        for (from, to) in [
            ("1024:", "01024:"),
            ("256:", "0:"),
            ("4:4:", "4:5:"),
            ("new-model", "llama-embed"),
            ("15:", "33:"),
            ("36864:", "0:"),
            ("1024:", "4294967295:"),
        ] {
            assert!(Layout::parse(&variant.replace(from, to)).is_err());
        }
        Ok(())
    }

    #[test]
    fn layer_maxima_can_differ_and_default_head_width_uses_layer_zero() -> Result<()> {
        let array = |kind, dims: &[u32]| {
            let mut v = [ARRAY, kind, dims.len() as u32, 0]
                .map(u32::to_le_bytes)
                .concat();
            v.extend(dims.iter().flat_map(|n| n.to_le_bytes()));
            v
        };
        let read = |kv: &[u32]| {
            scan(|m| {
                m.insert(
                    "new-model.feed_forward_length".into(),
                    array(UINT32, &[1024, 512]),
                );
                m.insert(
                    "new-model.attention.head_count".into(),
                    array(INT32, &[4, 6]),
                );
                m.insert(
                    "new-model.attention.head_count_kv".into(),
                    array(UINT32, kv),
                );
            })
        };
        let shared = scan(|m| {
            m.insert("new-model.block_count".into(), number(3));
            m.insert("new-model.expert_count".into(), number(1));
            m.insert(
                "new-model.attention.head_count".into(),
                array(UINT32, &[4, 0, 4]),
            );
            m.insert(
                "new-model.feed_forward_length".into(),
                array(UINT32, &[512, 512, 0]),
            );
        })?;
        assert_eq!((shared.layers, shared.kv_heads), (3, 4));
        let model = read(&[4, 2])?;
        assert_eq!(
            (model.heads, model.kv_heads, model.key, model.value),
            (6, 4, 64, 64)
        );
        assert_eq!(Layout::parse(&model.variant())?, model);
        assert_eq!(read(&[4, 0])?.kv_heads, 4);
        for invalid in [&[4][..], &[0, 0], &[3, 2], &[4, 2, 2]] {
            assert!(read(invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn hybrid_attention_and_state_are_both_charged_without_family_names() -> Result<()> {
        let ssm = |m: &mut Metadata| {
            for (key, n) in [
                ("conv_kernel", 4),
                ("state_size", 256),
                ("group_count", 1),
                ("time_step_rank", 48),
                ("inner_size", 3072),
            ] {
                m.insert(format!("new-model.ssm.{key}"), number(n));
            }
        };
        let parallel = scan(|m| {
            ssm(m);
            m.insert("new-model.feed_forward_length".into(), number(0));
        })?;
        assert_eq!(parallel.state_bytes(), 2 * 3_188_736);
        assert_eq!(Layout::parse(&parallel.variant())?, parallel);
        // Specifying recurrent layers explicitly never discounts the upper bound.
        let mask = |m: &mut Metadata| {
            let mut value = [ARRAY, BOOL, 2, 0].map(u32::to_le_bytes).concat();
            value.extend([1, 0]);
            m.insert("new-model.attention.recurrent_layers".into(), value);
        };
        assert!(scan(mask).is_err());
        let masked = scan(|m| {
            ssm(m);
            mask(m);
        })?;
        assert_eq!(masked.state_bytes(), parallel.state_bytes());
        for groups in [None, Some(0)] {
            let ungrouped = |m: &mut Metadata| {
                ssm(m);
                m.remove("new-model.ssm.group_count");
                if let Some(n) = groups {
                    m.insert("new-model.ssm.group_count".into(), number(n));
                }
            };
            assert!(scan(ungrouped).is_err());
            let layout = scan_with(ungrouped, |weights| {
                weights.insert(
                    "blk.0.ssm_x.weight".into(),
                    super::super::Tensor {
                        shape: vec![256, 256],
                        kind: Q4_K,
                        bytes: 36864,
                    },
                );
            })?;
            assert_eq!(layout.recurrent, 795648);
        }
        let conv = scan(|m| {
            m.insert("new-model.shortconv.l_cache".into(), number(3));
        })?;
        assert_eq!(conv.state_bytes(), 2 * 256 * 2 * 4);
        assert!(
            scan(|m| {
                ssm(m);
                m.insert("new-model.ssm.state_size".into(), number(1 << 20));
            })
            .is_err()
        );
        assert!(
            scan(|m| {
                ssm(m);
                m.insert("new-model.kda.head_dim".into(), number(128));
            })
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn prefill_limits_apply_to_projections_as_well_as_cache_widths() -> Result<()> {
        let limit = MAX_PROJECTION;
        let mut g = scan(|_| {})?;
        g.kv_heads = 1;
        g.key = limit / g.heads;
        Layout::parse(&g.variant())?;
        g.value = g.key + 1;
        assert!(Layout::parse(&g.variant()).is_err());
        g.value = 64;
        g.key += 1;
        assert!(Layout::parse(&g.variant()).is_err());
        // Fused and shared projections can exceed an individual head.
        // Vocabulary rows, including optional prediction heads, are not
        // intermediate channels.
        let matrix = |name: &str, rows| {
            scan_with(
                |_| {},
                |weights| {
                    let mut tensor = weights.remove("blk.0.attn_q.weight").unwrap();
                    tensor.shape[1] = rows;
                    weights.insert(name.into(), tensor);
                },
            )
        };
        let n = u64::from(limit);
        matrix("blk.0.attn_q.weight", n)?;
        assert!(matrix("blk.0.attn_q.weight", n + 1).is_err());
        assert!(matrix("per_layer_model_proj.weight", n + 1).is_err());
        matrix("blk.1.nextn.embed_tokens.weight", 248320)?;
        matrix("blk.1.nextn.shared_head_head.weight", 248320)?;
        Ok(())
    }

    #[test]
    fn template_size_is_bounded_before_native_compilation() {
        let check = |bytes| {
            scan(|m| {
                m.insert("tokenizer.chat_template".into(), text(&"x".repeat(bytes)));
            })
        };
        assert!(check(256 << 10).is_ok());
        assert!(check((256 << 10) + 1).is_err());
    }

    #[test]
    fn mixed_recipe_preserves_its_file_type_without_a_nominal_tensor() -> Result<()> {
        let model = scan(|m| {
            m.insert("general.file_type".into(), number(10));
        })?;
        assert_eq!((model.quant, model.stage, model.tied), (10, 36864, 544));
        assert_eq!(Layout::parse(&model.variant())?, model);
        Ok(())
    }

    #[test]
    fn a_quantized_embedding_can_override_the_file_recipe() -> Result<()> {
        for (recipe, kind, embedding) in [
            (7, Q8_0, Q6_K),
            (18, Q6_K, Q4_K),
            (0, F32, Q8_0),
            (1, 1, Q8_0),
            (32, 30, Q8_0),
        ] {
            let layout = scan_with(
                |m| {
                    m.insert("general.file_type".into(), number(recipe));
                },
                |weights| {
                    for (name, tensor) in weights {
                        tensor.kind = if name == "token_embd.weight" {
                            embedding
                        } else {
                            kind
                        };
                    }
                },
            )?;
            assert_eq!(layout.quant, recipe);
        }
        // A Q8 embedding alone does not turn floating-point blocks into Q4.
        assert!(
            scan_with(
                |_| {},
                |weights| {
                    for (name, tensor) in weights {
                        if name.starts_with("blk.") {
                            tensor.kind = F32;
                        }
                    }
                }
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn incompatible_files_fail_before_native_loading() {
        for (key, value) in [
            ("split.count", number(2)),
            ("general.type", text("adapter")),
            ("general.alignment", number(0)),
            ("general.file_type", number(7)),
            ("general.file_type", number(0)),
            ("general.file_type", number(1)),
            ("general.file_type", number(32)),
            ("tokenizer.ggml.model", text("test")),
            ("new-model.attention.causal", vec![BOOL as u8, 0, 0, 0, 0]),
            ("new-model.nextn_predict_layers", number(2)),
            ("new-model.ssm.inner_size", number(32)),
            ("new-model.expert_count", number(64)),
            ("new-model.adapters.count", number(1)),
            ("new-model.num_loops", number(0)),
            ("new-model.num_loops", number(257)),
            ("new-model.num_loops", number(u32::MAX)),
            ("new-model.block_count", number(513)),
            ("new-model.feed_forward_length", number(u32::MAX)),
            ("new-model.attention.head_count", number(0)),
            ("new-model.embedding_length", number(128)),
            ("tokenizer.chat_template", text("x\0ignored")),
            ("tokenizer.ggml.tokens", text("A")),
        ] {
            assert!(
                scan(|m| {
                    m.insert(key.into(), value);
                })
                .is_err(),
                "{key}"
            );
        }
    }
}

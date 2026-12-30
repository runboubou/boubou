//! Portable dimensions for a single-file causal transformer. The isolated
//! reader still checks the native graph and the actual chat template.
use super::{
    ARRAY, BOOL, F32, INT32, Metadata, Q6_K, Q8_0, STRING, Tensors, UINT32, read, read_u32,
    read_u64, recurrent, string, uint,
};
use anyhow::{Context, Result, ensure};
use std::fs::File;

const MAX_LAYERS: u32 = 512;
const MAX_WIDTH: u32 = 1 << 20;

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
}

impl Layout {
    pub fn variant(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}",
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
            self.tied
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
        };
        ensure!(layout.variant() == variant, "Noncanonical GGUF variant");
        layout.validate()?;
        Ok(layout)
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
                && self.kv_heads <= self.heads
                && (self.layers > 1 || self.heads.is_multiple_of(self.kv_heads))
                && self
                    .heads
                    .checked_mul(self.key.max(self.value))
                    .is_some_and(|n| n <= i32::MAX as u32),
            "Unsupported GGUF transformer dimensions"
        );
        if self.architecture == "qwen35" {
            // One F32 convolution and state row per recurrent layer, for
            // one sequence with no rollback. Each must fit the full-attention
            // charge that this layer already receives at the initial context.
            let inner = u64::from(self.heads) * 256;
            let state = 4 * (3 * (inner + 4096) + 128 * inner);
            let cache = 2
                * u64::from(self.kv_heads)
                * u64::from(self.key + self.value)
                * u64::from(self.context.min(8192));
            ensure!(
                128 * inner <= u64::from(u32::MAX) && state <= cache,
                "Unsupported Qwen3.5 recurrent dimensions"
            );
        }
        ensure!(
            matches!(self.quant, 0..=3 | 7..=32 | 36..=41),
            "Unsupported GGUF file type {}",
            self.quant
        );
        Ok(())
    }
}

fn architecture(name: &str) -> Result<String> {
    ensure!(
        name != "llama-embed",
        "Embedding-only GGUF has no text decoder"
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
        values.iter().all(|n| (1..=MAX_WIDTH).contains(n)),
        "Invalid GGUF dimension"
    );
    Ok(values)
}

pub fn layout(file: &mut File) -> Result<Layout> {
    let (values, weights) = read(file)?;
    decoder(&values, &weights)
}

fn decoder(values: &Metadata, weights: &Tensors) -> Result<Layout> {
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
        values
            .get(&format!("{prefix}attention.causal"))
            .is_none_or(|v| v == &[BOOL as u8, 0, 0, 0, 1])
            && field("pooling_type")?.unwrap_or(0) == 0
            && field("expert_count")?.unwrap_or(0) == 0
            && field("attention.sliding_window")?.is_none_or(|n| n <= i32::MAX as u32)
            && !values
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .any(|k| (k.starts_with("ssm.") && arch != "qwen35")
                    || k.starts_with("attention.indexer.")
                    || k.starts_with("attention.kv_lora_rank")
                    || k.starts_with("attention.recurrent_layers")
                    || k.contains("_mla")
                    || k.starts_with("time_mix_")
                    || k.starts_with("classifier.")
                    || k == "decoder_block_count"),
        "Expected a causal GGUF decoder with conventional attention"
    );
    ensure!(
        !matches!(text("tokenizer.ggml.model")?, "none" | "no_vocab"),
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
    let dimensions = |name: &str| {
        let key = format!("{prefix}{name}");
        values
            .get(&key)
            .map(|v| per_layer(v, layers).with_context(|| format!("Invalid {key}")))
            .transpose()
    };
    dimensions("feed_forward_length")?;
    let heads = dimensions("attention.head_count")?.context("Missing GGUF attention heads")?;
    let kv = dimensions("attention.head_count_kv")?;
    let kv = kv.as_ref().unwrap_or(&heads);
    // The two maxima may come from different layers. llama.cpp infers
    // default K and V widths from layer zero before applying overrides.
    ensure!(
        heads.iter().zip(kv).all(|(h, k)| h.is_multiple_of(*k)),
        "Invalid GGUF grouped attention"
    );
    let size = width / heads[0];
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
        layers,
        heads: *heads.iter().max().unwrap(),
        kv_heads: *kv.iter().max().unwrap(),
        key: head_size("attention.key_length")?,
        value: head_size("attention.value_length")?,
        vocab,
        quant: number("general.file_type")?.context("Missing GGUF file type")?,
        stage: weights.values().map(|t| t.bytes).max().unwrap(),
        tied: if weights.contains_key("output.weight") {
            0
        } else {
            embedding.bytes
        },
    };
    layout.validate()?;
    if layout.architecture == "qwen35" {
        for (name, _, expected) in recurrent(layout.heads) {
            ensure!(number(name)? == Some(expected), "Unsupported {name:?}");
        }
    }
    ensure!(
        embedding.shape == [u64::from(width), u64::from(vocab)]
            && (0..layout.layers).all(|i| weights.contains_key(&format!("blk.{i}.attn_q.weight"))
                || weights.contains_key(&format!("blk.{i}.attn_qkv.weight"))),
        "Missing or incompatible GGUF token embedding or attention weights"
    );
    // general.file_type identifies the export recipe. Row widths and
    // per-tensor overrides can replace every nominal block in a mixed export.
    let floats = |kind| matches!(kind, F32 | 1 | 30);
    let has_matrix = |kind| {
        weights
            .values()
            .any(|t| t.shape.len() >= 2 && t.kind == kind)
    };
    let storage = match layout.quant {
        0 => weights.values().all(|t| t.kind == F32),
        1 | 32 => {
            has_matrix(if layout.quant == 1 { 1 } else { 30 })
                && weights.values().all(|t| floats(t.kind))
        }
        7 => has_matrix(Q8_0) && weights.values().all(|t| floats(t.kind) || t.kind == Q8_0),
        18 => {
            (has_matrix(Q6_K) || has_matrix(Q8_0))
                && weights
                    .values()
                    .all(|t| floats(t.kind) || matches!(t.kind, Q6_K | Q8_0))
        }
        _ => weights
            .values()
            .any(|t| t.shape.len() >= 2 && !floats(t.kind)),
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
        let (values, weights) = header(bytes.as_slice(), size)?;
        decoder(&values, &weights)
    }

    #[test]
    fn preflight_uses_verified_dimensions_even_for_an_unlisted_decoder() -> Result<()> {
        let model = scan(|_| {})?;
        let variant = "new-model:1024:256:2:4:4:64:64:2:15:36864:544";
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
        let model = read(&[4, 2])?;
        assert_eq!(
            (model.heads, model.kv_heads, model.key, model.value),
            (6, 4, 64, 64)
        );
        assert_eq!(Layout::parse(&model.variant())?, model);
        for invalid in [&[4][..], &[4, 0], &[3, 2], &[4, 2, 2]] {
            assert!(read(invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn recurrent_state_must_fit_the_initial_cache_without_tool_qualification() -> Result<()> {
        // One recurrent row and 798 full-attention slots both take 3,268,608 bytes.
        let variant = "qwen35:798:5120:64:24:4:256:256:248320:15:1042944000:0";
        assert_eq!(Layout::parse(variant)?.qwen(), None);
        assert!(Layout::parse(&variant.replace(":798:", ":797:")).is_err());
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
    fn incompatible_files_fail_before_native_loading() {
        for (key, value) in [
            ("split.count", number(2)),
            ("general.type", text("adapter")),
            ("general.alignment", number(0)),
            ("general.file_type", number(7)),
            ("new-model.attention.causal", vec![BOOL as u8, 0, 0, 0, 0]),
            ("new-model.ssm.inner_size", number(32)),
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

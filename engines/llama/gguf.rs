//! Bounded checks for a single GGUF outside the catalog. Runtime runs them
//! before reporting it ready, the worker before llama.cpp parses the file.
use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
};

#[path = "gguf/decoder.rs"]
mod decoder;
pub use decoder::Layout;

// The engine and the host must agree on the maximum prefill batch when
// sizing attention, feed-forward and output buffers.
pub const BATCH_TOKENS: u32 = 128;

// llama_ftype (general.file_type) names, indexed by file ID. Empty slots
// are retired. This describes a recipe, not the type of every tensor.
#[rustfmt::skip]
pub const FILE_TYPES: &[&str] = &[
    "F32", "F16", "Q4_0", "Q4_1", "", "", "", "Q8_0", "Q5_0", "Q5_1",
    "Q2_K", "Q3_K_S", "Q3_K_M", "Q3_K_L", "Q4_K_S", "Q4_K_M", "Q5_K_S", "Q5_K_M", "Q6_K",
    "IQ2_XXS", "IQ2_XS", "Q2_K_S", "IQ3_XS", "IQ3_XXS", "IQ1_S", "IQ4_NL", "IQ3_S",
    "IQ3_M", "IQ2_S", "IQ2_M", "IQ4_XS", "IQ1_M", "BF16", "", "", "",
    "TQ1_0", "TQ2_0", "MXFP4_MOE", "NVFP4", "Q1_0", "Q2_0",
];

// The Qwen3.5 tokenizer alone takes 11 MB.
const MAX_HEADER: u64 = 16 << 20;
const MAX_NAME: u64 = 256;
const ALIGNMENT: u64 = 32;
const VOCABULARY: u32 = 248_320;

const UINT32: u32 = 4;
const INT32: u32 = 5;
const FLOAT32: u32 = 6;
const BOOL: u32 = 7;
const STRING: u32 = 8;
const ARRAY: u32 = 9;

const STRINGS: &[(&str, &str)] = &[
    ("general.architecture", "qwen35"),
    ("general.type", "model"),
    ("tokenizer.ggml.model", "gpt2"),
    ("tokenizer.ggml.pre", "qwen35"),
];

// Each value has 32 bits.
const SCALARS: &[(&str, u32, u32)] = &[
    ("general.quantization_version", UINT32, 2),
    ("qwen35.context_length", UINT32, 262_144),
    ("qwen35.attention.key_length", UINT32, 256),
    ("qwen35.attention.value_length", UINT32, 256),
    (
        "qwen35.attention.layer_norm_rms_epsilon",
        FLOAT32,
        1e-6_f32.to_bits(),
    ),
    ("qwen35.rope.freq_base", FLOAT32, 1e7_f32.to_bits()),
    ("qwen35.rope.dimension_count", UINT32, 64),
    ("tokenizer.ggml.eos_token_id", UINT32, 248_046),
];

// SHA-256 of the stored values, including their types and lengths. Fine-tunes
// share them. The worker parses tool calls in the syntax of these templates.
const DIGESTS: &[(&str, &[&str])] = &[
    (
        "tokenizer.ggml.tokens",
        &["869290532de410966a10d91ac7ae4732e0b2cd4e922526eb80721e2cb9c12e63"],
    ),
    (
        "tokenizer.ggml.token_type",
        &["4bddc4d296effefebabd3a691aae0da83cfda957a7609e395a20ee1e6b5dc018"],
    ),
    (
        "tokenizer.ggml.merges",
        &["7f25b97883a9768c07745d8c6c2ea8bcf732391d28db490ea3308472e5906e01"],
    ),
    (
        "tokenizer.chat_template",
        &[
            // Two ways to iterate over the same function arguments.
            "4bd03d551aa0b9a68a2bb044d031a6e29442052b7514fff0d260211470f6954d",
            "c12ece154a1c421f0a3e765584491ed0786239be4209ac008edbcb4084182c95",
            // The first with thinking on by default. The worker always turns it off.
            "d5500f319f68e30def33fae399ca3dcee22ba0fcaabc54eb1cd9840127a32700",
        ],
    ),
];

const F32: u32 = 0;
const Q8_0: u32 = 8;
const Q4_K: u32 = 12;
const Q5_K: u32 = 13;
const Q6_K: u32 = 14;

type Metadata = BTreeMap<String, Vec<u8>>;
type Tensors = HashMap<String, Tensor>;

struct Tensor {
    shape: Vec<u64>,
    kind: u32,
    bytes: u64,
}

/// Accepts Qwen3.5 "0.8b" or "2b" as Q4_K_M, Q5_K_M or Q8_0, "4b" or "9b" as
/// Q4_K_M only, and rewinds the file. Returns its `general.file_type` (15, 17
/// or 7), which the tensors match. Callers compare it with the quantization
/// they selected.
pub fn inspect(file: &mut File, variant: &str) -> Result<u32> {
    let sizes = sizes(variant)?;
    let (values, weights) = read(file)?;
    qwen(values, weights, sizes)
}

fn qwen(values: Metadata, weights: Tensors, sizes: Sizes) -> Result<u32> {
    let file_type = metadata(values, sizes)?;
    tensors(weights, sizes, file_type)?;
    Ok(file_type)
}

pub fn layout(file: &mut File) -> Result<Layout> {
    identify(file, None).map(|(layout, _)| layout)
}

/// A Hub candidate can qualify for Qwen tools using the same header as text.
pub fn identify(
    file: &mut File,
    qwen_quant: Option<u32>,
) -> Result<(Layout, Option<&'static str>)> {
    let (values, weights) = read(file)?;
    let layout = decoder::layout(&values, &weights)?;
    if layout.architecture == "qwen35" && qwen_quant == Some(layout.quant) {
        for variant in ["0.8b", "2b", "4b", "9b"] {
            let size = sizes(variant)?;
            if size.width == layout.width && size.layers == layout.layers {
                let qualified = qwen(values, weights, size).is_ok();
                return Ok((layout, qualified.then_some(variant)));
            }
        }
    }
    Ok((layout, None))
}

fn read(file: &mut File) -> Result<(Metadata, Tensors)> {
    let size = file.seek(SeekFrom::End(0))?;
    file.rewind()?;
    let result = header(BufReader::new(&mut *file), size);
    file.rewind()?;
    result
}

fn header(reader: impl Read, size: u64) -> Result<(Metadata, Tensors)> {
    let mut reader = reader.take(MAX_HEADER);
    let mut magic = [0; 4];
    reader.read_exact(&mut magic)?;
    ensure!(
        &magic == b"GGUF" && read_u32(&mut reader)? == 3,
        "Unsupported GGUF version"
    );
    let count = read_u64(&mut reader)?;
    let pairs = read_u64(&mut reader)?;
    ensure!(pairs <= 4096, "Too many GGUF metadata entries");
    let mut values = Metadata::new();
    for _ in 0..pairs {
        let key = read_name(&mut reader)?;
        let value = read_value(&mut reader).with_context(|| format!("Invalid {key:?}"))?;
        ensure!(
            values.insert(key, value).is_none(),
            "Duplicate GGUF metadata"
        );
    }
    let alignment = match values.get("general.alignment") {
        Some(bytes) => u64::from(uint(bytes).context("Invalid GGUF alignment")?),
        None => ALIGNMENT,
    };
    ensure!(alignment.is_power_of_two(), "Invalid GGUF alignment");
    let (weights, data) = read_tensors(&mut reader, count, alignment)?;
    let start = (MAX_HEADER - reader.limit()).next_multiple_of(alignment);
    ensure!(
        start.checked_add(data) == Some(size),
        "Unexpected GGUF length"
    );
    Ok((values, weights))
}

// (elements, bytes) per GGML block. The worker test checks these against
// its linked GGML so the host can size the file without loading native code.
fn block(kind: u32) -> Result<(u64, u64)> {
    Ok(match kind {
        F32 => (1, 4),
        1 | 30 => (1, 2),   // F16, BF16
        2 | 20 => (32, 18), // Q4_0, IQ4_NL
        3 => (32, 20),
        6 => (32, 22),
        7 => (32, 24),
        Q8_0 => (32, 34),
        10 => (256, 84),
        11 => (256, 110),
        Q4_K => (256, 144),
        Q5_K => (256, 176),
        Q6_K => (256, 210),
        16 | 35 => (256, 66),
        17 => (256, 74),
        18 => (256, 98),
        19 => (256, 50),
        21 => (256, 110),
        22 => (256, 82),
        23 => (256, 136),
        29 => (256, 56),
        34 => (256, 54),
        39 => (32, 17),
        40 => (64, 36),
        41 => (128, 18),
        42 => (64, 18),
        _ => bail!("Unsupported GGUF tensor type {kind}"),
    })
}

fn read_tensors(reader: &mut impl Read, count: u64, alignment: u64) -> Result<(Tensors, u64)> {
    // Bound the decoded index even when tensor names are tiny.
    ensure!((1..=16384).contains(&count), "Invalid GGUF tensor count");
    let mut weights = Tensors::new();
    let mut end = 0u64;
    for _ in 0..count {
        let name = read_name(reader)?;
        let dims = read_u32(reader)?;
        ensure!(
            (1..64).contains(&name.len()) && (1..=4).contains(&dims),
            "Invalid GGUF tensor descriptor"
        );
        let mut shape = Vec::new();
        let mut elements = 1i64;
        for _ in 0..dims {
            let n = read_u64(reader)?;
            ensure!(
                (1..=i32::MAX as u64).contains(&n),
                "Invalid shape of {name:?}"
            );
            elements = elements
                .checked_mul(n as i64)
                .context("Oversized GGUF tensor")?;
            shape.push(n);
        }
        let kind = read_u32(reader)?;
        let (length, bytes) = block(kind)?;
        ensure!(
            shape[0].is_multiple_of(length),
            "Partial GGUF block in {name:?}"
        );
        ensure!(read_u64(reader)? == end, "Invalid offset of {name:?}");
        let bytes = (elements as u64 / length)
            .checked_mul(bytes)
            .context("Oversized GGUF tensor")?;
        end = bytes
            .checked_next_multiple_of(alignment)
            .and_then(|n| end.checked_add(n))
            .context("Oversized GGUF tensor data")?;
        ensure!(
            weights
                .insert(name, Tensor { shape, kind, bytes })
                .is_none(),
            "Duplicate GGUF tensor"
        );
    }
    Ok((weights, end))
}

/// The dimensions that vary. Those of both attention types follow from the heads.
#[derive(Clone, Copy)]
struct Sizes {
    layers: u32,
    width: u32,
    hidden: u32,
    heads: u32,
    /// Stores an output matrix instead of reusing the embedding.
    output: bool,
}

fn sizes(variant: &str) -> Result<Sizes> {
    let (layers, width, hidden, heads, output) = match variant {
        "0.8b" => (24, 1024, 3584, 8, false),
        "2b" => (24, 2048, 6144, 8, false),
        "4b" => (32, 2560, 9216, 16, false),
        "9b" => (32, 4096, 12_288, 16, true),
        _ => bail!("Unsupported Qwen3.5 size"),
    };
    Ok(Sizes {
        layers,
        width,
        hidden,
        heads,
        output,
    })
}

fn recurrent(heads: u32) -> [(&'static str, u32, u32); 6] {
    [
        ("qwen35.ssm.conv_kernel", UINT32, 4),
        ("qwen35.ssm.state_size", UINT32, 128),
        ("qwen35.ssm.group_count", UINT32, 16),
        ("qwen35.full_attention_interval", UINT32, 4),
        ("qwen35.ssm.time_step_rank", UINT32, heads * 2),
        ("qwen35.ssm.inner_size", UINT32, heads * 256),
    ]
}

/// Returns the declared quantization.
fn metadata(mut values: Metadata, sizes: Sizes) -> Result<u32> {
    let mut take = |key: &str| {
        values
            .remove(key)
            .with_context(|| format!("Missing {key:?}"))
    };
    for &(key, expected) in STRINGS {
        ensure!(string(&take(key)?) == Some(expected), "Unsupported {key:?}");
    }
    let state = recurrent(sizes.heads);
    let sizes = [
        ("qwen35.block_count", UINT32, sizes.layers),
        ("qwen35.embedding_length", UINT32, sizes.width),
        ("qwen35.feed_forward_length", UINT32, sizes.hidden),
        ("qwen35.attention.head_count", UINT32, sizes.heads),
        ("qwen35.attention.head_count_kv", UINT32, sizes.heads / 4),
    ];
    for &(key, kind, bits) in SCALARS.iter().chain(&sizes).chain(&state) {
        let actual = take(key)?;
        if kind == UINT32
            && let Some(value) = uint(&actual)
        {
            ensure!(
                value == bits,
                "Unsupported {key:?}. Expected {bits}, found {value}"
            );
        } else {
            ensure!(actual == scalar(kind, bits), "Unsupported {key:?}");
        }
    }
    for &(key, expected) in DIGESTS {
        let digest: String = Sha256::digest(take(key)?)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        ensure!(expected.contains(&digest.as_str()), "Unsupported {key:?}");
    }
    let sections = [ARRAY, INT32, 4, 0, 11, 11, 10, 0].map(u32::to_le_bytes);
    ensure!(
        take("qwen35.rope.dimension_sections")? == sections.concat(),
        "Unsupported rope sections"
    );
    let file_type = uint(&take("general.file_type")?).context("Invalid file type")?;

    let mut optional = |key: &str, valid: fn(&[u8]) -> bool| {
        let value = values.remove(key);
        ensure!(value.is_none_or(|v| valid(&v)), "Unsupported {key:?}");
        Ok(())
    };
    optional("general.alignment", |v| uint(v) == Some(ALIGNMENT as u32))?;
    optional("tokenizer.ggml.add_bos_token", |v| {
        v == [BOOL as u8, 0, 0, 0, 0]
    })?;
    optional("tokenizer.ggml.padding_token_id", |v| {
        uint(v).is_some_and(|id| id < VOCABULARY)
    })?;
    // llama.cpp strips spaces around special tokens in any model with this name.
    optional("general.name", |v| {
        string(v).is_some_and(|name| {
            let name = name.to_ascii_lowercase();
            !name.contains("phi3") && !name.contains("phi-3")
        })
    })?;
    // Other settings can add files, change execution or replace a template.
    for (key, value) in &values {
        ensure!(
            (key.starts_with("general.") && !key.starts_with("general.tensor_extra."))
                || key.starts_with("quantize.imatrix.")
                || provenance(key, value),
            "Unsupported {key:?}"
        );
    }
    Ok(file_type)
}

// Exporters can describe their work under their own namespace. Accept only
// descriptive strings, never additional engine or tokenizer settings.
fn provenance(key: &str, value: &[u8]) -> bool {
    let Some((owner, field)) = key.split_once('.') else {
        return false;
    };
    !owner.is_empty()
        && !matches!(owner, "qwen35" | "tokenizer" | "split" | "adapter")
        && matches!(
            field,
            "convert_type" | "quantize_version" | "quantized_at" | "quantized_by" | "quantized_on"
        )
        && string(value).is_some()
}

fn tensors(mut weights: Tensors, sizes: Sizes, file_type: u32) -> Result<()> {
    for (name, (shape, types)) in qwen_layout(sizes, file_type)? {
        let stored = weights
            .remove(&name)
            .with_context(|| format!("Missing tensor {name:?}"))?;
        ensure!(
            shape == stored.shape && types.contains(&stored.kind),
            "Unsupported tensor {name:?}"
        );
    }
    ensure!(weights.is_empty(), "Unexpected Qwen3.5 tensor");
    Ok(())
}

type Expected = (Vec<u64>, &'static [u32]);

fn qwen_layout(sizes: Sizes, file_type: u32) -> Result<HashMap<String, Expected>> {
    // Exporters raise the precision of different sensitive tensors. The others
    // hold most of the weights and must match the declared quantization.
    // Only Q4_K_M exports of the 32-layer sizes have been checked.
    let small = sizes.layers == 24;
    let (base, sensitive): (&'static [u32], &'static [u32]) = match file_type {
        7 if small => (&[Q8_0], &[Q8_0]),
        15 => (&[Q4_K], &[Q4_K, Q5_K, Q6_K, Q8_0]),
        17 if small => (&[Q5_K], &[Q5_K, Q6_K, Q8_0]),
        _ => bail!("Unsupported quantization"),
    };
    let full: &'static [u32] = &[F32];
    let [width, hidden, heads] = [sizes.width, sizes.hidden, sizes.heads].map(u64::from);
    let (inner, rank) = (heads * 256, heads * 2);
    let vocabulary = vec![width, VOCABULARY.into()];
    let mut all = HashMap::from([
        ("output_norm.weight".into(), (vec![width], full)),
        ("token_embd.weight".into(), (vocabulary.clone(), sensitive)),
    ]);
    if sizes.output {
        all.insert("output.weight".into(), (vocabulary, sensitive));
    }
    for layer in 0..sizes.layers {
        let mut add = |name: &str, shape: &[u64], types| {
            all.insert(format!("blk.{layer}.{name}"), (shape.to_vec(), types));
        };
        add("attn_norm.weight", &[width], full);
        add("post_attention_norm.weight", &[width], full);
        add("ffn_gate.weight", &[width, hidden], base);
        add("ffn_up.weight", &[width, hidden], base);
        add("ffn_down.weight", &[hidden, width], sensitive);
        if layer % 4 == 3 {
            add("attn_q.weight", &[width, inner * 2], base);
            add("attn_k.weight", &[width, inner / 4], base);
            add("attn_v.weight", &[width, inner / 4], sensitive);
            add("attn_output.weight", &[inner, width], base);
            add("attn_q_norm.weight", &[256], full);
            add("attn_k_norm.weight", &[256], full);
        } else {
            add("attn_qkv.weight", &[width, 4096 + inner], sensitive);
            add("attn_gate.weight", &[width, inner], base);
            add("ssm_a", &[rank], full);
            add("ssm_alpha.weight", &[width, rank], sensitive);
            add("ssm_beta.weight", &[width, rank], sensitive);
            add("ssm_conv1d.weight", &[4, 4096 + inner], full);
            add("ssm_dt.bias", &[rank], full);
            add("ssm_norm.weight", &[128], full);
            add("ssm_out.weight", &[inner, width], sensitive);
        }
    }
    Ok(all)
}

fn read_u32(reader: &mut impl Read) -> Result<u32> {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes)?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64(reader: &mut impl Read) -> Result<u64> {
    let mut bytes = [0; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

// The declared size is untrusted. Allocate only for bytes that exist.
fn append(reader: &mut impl Read, size: u64, bytes: &mut Vec<u8>) -> Result<()> {
    let read = reader.by_ref().take(size).read_to_end(bytes)?;
    ensure!(read as u64 == size, "Truncated GGUF header");
    Ok(())
}

fn read_name(reader: &mut impl Read) -> Result<String> {
    let size = read_u64(reader)?;
    ensure!(size <= MAX_NAME, "Oversized GGUF name");
    let mut bytes = Vec::new();
    append(reader, size, &mut bytes)?;
    // llama.cpp compares keys as C strings, so a suffix after NUL would shadow
    // the setting checked here.
    ensure!(!bytes.contains(&0), "Invalid GGUF name");
    Ok(String::from_utf8(bytes)?)
}

/// Returns a value as stored, including its type.
fn read_value(reader: &mut impl Read) -> Result<Vec<u8>> {
    let mut kind = read_u32(reader)?;
    let mut value = kind.to_le_bytes().to_vec();
    let mut count = 1;
    if kind == ARRAY {
        kind = read_u32(reader)?;
        count = read_u64(reader)?;
        value.extend(kind.to_le_bytes());
        value.extend(count.to_le_bytes());
    }
    let width = match kind {
        0 | 1 | BOOL => 1,
        2 | 3 => 2,
        UINT32 | INT32 | FLOAT32 => 4,
        10..=12 => 8,
        STRING => {
            for _ in 0..count {
                let size = read_u64(reader)?;
                value.extend(size.to_le_bytes());
                append(reader, size, &mut value)?;
            }
            return Ok(value);
        }
        _ => bail!("Unsupported GGUF type"),
    };
    let size = count.checked_mul(width).context("Oversized GGUF array")?;
    append(reader, size, &mut value)?;
    Ok(value)
}

fn scalar(kind: u32, bits: u32) -> [u8; 8] {
    (u64::from(bits) << 32 | u64::from(kind)).to_le_bytes()
}

fn uint(value: &[u8]) -> Option<u32> {
    let bits = value.strip_prefix(&UINT32.to_le_bytes())?;
    Some(u32::from_le_bytes(bits.try_into().ok()?))
}

fn string(value: &[u8]) -> Option<&str> {
    // The length was checked while reading.
    let text = value.strip_prefix(&STRING.to_le_bytes())?.get(8..)?;
    str::from_utf8(text).ok()
}

#[cfg(test)]
pub(super) fn tensor_block(kind: u32) -> Option<(u64, u64)> {
    block(kind).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exporter_notes_cannot_override_execution() {
        let note = [STRING.to_le_bytes().as_slice(), &2u64.to_le_bytes(), b"v2"].concat();
        assert!(provenance("publisher.quantized_by", &note));
        assert!(!provenance("publisher.quantized_by", &scalar(UINT32, 2)));
        assert!(!provenance("tokenizer.quantized_by", &note));
        assert!(!provenance("publisher.chat_template", &note));
    }

    type Entry = (String, Vec<u64>, u32, u64);

    fn check(variant: &str, file_type: u32, entries: &[Entry]) -> Result<u64> {
        let mut bytes = Vec::new();
        for (name, shape, kind, offset) in entries {
            bytes.extend((name.len() as u64).to_le_bytes());
            bytes.extend(name.as_bytes());
            bytes.extend((shape.len() as u32).to_le_bytes());
            bytes.extend(shape.iter().flat_map(|size| size.to_le_bytes()));
            bytes.extend(kind.to_le_bytes());
            bytes.extend(offset.to_le_bytes());
        }
        let (weights, end) = read_tensors(&mut &bytes[..], entries.len() as u64, ALIGNMENT)?;
        tensors(weights, sizes(variant)?, file_type)?;
        Ok(end)
    }

    #[test]
    fn every_tensor_must_have_its_shape_precision_and_offset() -> Result<()> {
        for (variant, other) in [("0.8b", "2b"), ("2b", "0.8b"), ("4b", "9b"), ("9b", "4b")] {
            for file_type in [7, 17] {
                let accepted = qwen_layout(sizes(variant)?, file_type).is_ok();
                assert_eq!(accepted, matches!(variant, "0.8b" | "2b"));
            }
            let mut end = 0;
            let mut entries: Vec<Entry> = qwen_layout(sizes(variant)?, 15)?
                .into_iter()
                .map(|(name, (shape, types))| {
                    let kind = types[0];
                    let (elements, bytes) = tensor_block(kind).unwrap();
                    let offset = end;
                    let size = shape.iter().product::<u64>() / elements * bytes;
                    end += size.next_multiple_of(ALIGNMENT);
                    (name, shape.to_vec(), kind, offset)
                })
                .collect();
            assert_eq!(check(variant, 15, &entries)?, end);
            assert!(check(variant, 7, &entries).is_err());
            assert!(check(other, 15, &entries).is_err());
            assert!(check(variant, 15, &entries[1..]).is_err());
            assert!(check(variant, 15, &entries[..entries.len() - 1]).is_err());

            let at = entries
                .iter()
                .position(|(name, ..)| name == "blk.0.ffn_up.weight")
                .unwrap();
            let edits: [fn(&mut Entry); 10] = [
                |entry| entry.0 = "blk.24.ffn_up.weight".into(),
                |entry| entry.0 = "blk.32.ffn_up.weight".into(),
                |entry| entry.0 = "blk.1.ffn_up.weight".into(),
                |entry| entry.1.swap(0, 1),
                |entry| entry.1.push(1),
                |entry| entry.1[0] -= 1,
                |entry| entry.1 = vec![i32::MAX as u64; 3],
                |entry| entry.2 = u32::MAX,
                |entry| entry.2 = Q8_0,
                |entry| entry.3 += ALIGNMENT,
            ];
            for edit in edits {
                let entry = entries[at].clone();
                edit(&mut entries[at]);
                assert!(check(variant, 15, &entries).is_err());
                entries[at] = entry;
            }
        }
        Ok(())
    }

    #[test]
    fn declared_lengths_cannot_exceed_the_header() {
        let value = |kinds: &[u32], size: u64| {
            let mut bytes: Vec<u8> = kinds.iter().flat_map(|kind| kind.to_le_bytes()).collect();
            bytes.extend(size.to_le_bytes());
            bytes.extend([0; 16]);
            read_value(&mut &bytes[..])
        };
        assert!(value(&[STRING], 16).is_ok());
        assert!(value(&[ARRAY, UINT32], 4).is_ok());
        for size in [17, 1 << 61, u64::MAX] {
            assert!(value(&[STRING], size).is_err());
            assert!(value(&[ARRAY, STRING], size).is_err());
            assert!(value(&[ARRAY, 10], size).is_err());
        }
        assert!(value(&[ARRAY, ARRAY], 1).is_err());
    }

    #[test]
    fn a_name_cannot_hide_text_from_llama_cpp() {
        let read = |name: &str| {
            let mut bytes = (name.len() as u64).to_le_bytes().to_vec();
            bytes.extend(name.as_bytes());
            read_name(&mut &bytes[..])
        };
        assert_eq!(read("general.name").unwrap(), "general.name");
        assert!(read("general.name\0label").is_err());
    }

    #[test]
    #[ignore = "requires public Qwen3.5 GGUF files in the accepted sizes and quantizations"]
    fn real_exports_pass_and_altered_headers_fail() -> Result<()> {
        use std::io::Write;
        let paths =
            std::env::var_os("BOUBOU_TEST_PINNED_GGUF").expect("set BOUBOU_TEST_PINNED_GGUF");
        let altered = std::env::temp_dir().join(format!("boubou-gguf-{}", std::process::id()));
        let variants = ["0.8b", "2b", "4b", "9b"];
        for path in std::env::split_paths(&paths) {
            let name = path.file_name().unwrap().to_str().unwrap();
            let variant = variants
                .into_iter()
                .find(|variant| name.contains(&variant.to_uppercase()))
                .unwrap();
            let (_, file_type) = [("Q8_0", 7), ("Q4_K_M", 15), ("Q5_K_M", 17)]
                .into_iter()
                .find(|(quantization, _)| name.contains(quantization))
                .unwrap();
            let mut file = File::open(&path)?;
            let (profile, qualified) = identify(&mut file, Some(file_type))?;
            assert_eq!(qualified, Some(variant));
            assert_eq!(layout(&mut file)?, profile);
            assert_eq!(Layout::parse(&profile.variant())?, profile);
            assert_eq!(file.stream_position()?, 0);
            for other in variants.into_iter().chain(["27b", "2B", ""]) {
                assert_eq!(inspect(&mut file, other).is_ok(), other == variant);
            }
            assert_eq!(inspect(&mut file, variant)?, file_type);
            assert_eq!(file.stream_position()?, 0);
            let size = file.metadata()?.len();
            let mut header = Vec::new();
            file.take(MAX_HEADER).read_to_end(&mut header)?;
            // Only the header is written. The tensor data stays sparse.
            let inspect_altered = |header: &[u8], size: u64| -> Result<u32> {
                let mut file = File::options()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&altered)?;
                file.write_all(header)?;
                file.set_len(size)?;
                inspect(&mut file, variant)
            };
            assert_eq!(inspect_altered(&header, size)?, file_type);
            assert!(inspect_altered(&header, size - 1).is_err());
            assert!(inspect_altered(&header, size + ALIGNMENT).is_err());
            assert!(inspect_altered(&header[..1 << 20], 1 << 20).is_err());
            let mut renamed = header.clone();
            let name = header
                .windows(12)
                .position(|w| w == b"general.name")
                .unwrap()
                + 24;
            renamed[name..name + 4].copy_from_slice(b"Phi3");
            assert!(inspect_altered(&renamed, size).is_err());
            let (fallback, qualified) = identify(&mut File::open(&altered)?, Some(file_type))?;
            assert_eq!(fallback, profile);
            assert_eq!(qualified, None);
            let key = b"general.file_type\x04\0\0\0";
            let at = header.windows(key.len()).position(|w| w == key).unwrap() + key.len();
            for label in [7, 14, 15, 17] {
                let mut header = header.clone();
                header[at] = label;
                let accepted = inspect_altered(&header, size).is_ok();
                assert_eq!(accepted, u32::from(label) == file_type, "file type {label}");
            }
            for (from, to) in [
                ("GGUF\u{3}", "GGUF\u{2}"),
                ("general.name", "split.count_"),
                ("general.name", "tokenizer.x_"),
                ("general.name", "general.type"),
                ("general.basename", "qwen35.expert_x_"),
                ("general.size_label", "general.alignment_"),
                ("general.size_label", "general.name\0label"),
                (
                    "qwen35.block_count\u{4}\0\0\0\u{18}",
                    "qwen35.block_count\u{4}\0\0\0\u{19}",
                ),
                (
                    "qwen35.block_count\u{4}\0\0\0\u{20}",
                    "qwen35.block_count\u{4}\0\0\0\u{21}",
                ),
                ("<|im_end|>", "<|im_enD|>"),
                ("enable_thinking is true", "enable_thinking is True"),
                ("enable_thinking is false", "enable_thinking is False"),
                ("blk.0.attn_norm.weight", "blk.1.attn_norm.weight"),
            ] {
                let Some(at) = header
                    .windows(from.len())
                    .position(|w| w == from.as_bytes())
                else {
                    continue;
                };
                let mut header = header.clone();
                header[at..at + to.len()].copy_from_slice(to.as_bytes());
                let accepted = inspect_altered(&header, size).is_ok();
                // Unknown descriptions are harmless.
                assert_eq!(accepted, to == "general.alignment_", "{from:?} to {to:?}");
            }
        }
        std::fs::remove_file(altered)?;
        Ok(())
    }
}

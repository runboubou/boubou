//! Bounded Whisper GGML layout validation shared with the host.
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashSet,
    io::{Read, Seek, SeekFrom},
};

const MAGIC: u32 = 0x6767_6d6c;
const AUDIO_CTX: u32 = 1500;
const TEXT_CTX: u32 = 448;
const FFT_BINS: u32 = 201;
const VOCAB_WORDS: usize = 50_257;
const QNT_VERSION_FACTOR: u32 = 1000;
const MAX_QNT_VERSION: u32 = 2;
const MAX_TOKEN_LEN: usize = 256;
const MAX_TENSOR_NAME: usize = 64;

#[derive(Clone, Copy)]
struct Profile {
    vocab: u32,
    state: u32,
    heads: u32,
    encoder_layers: u32,
    decoder_layers: u32,
    mels: u32,
}

impl Profile {
    fn from_variant(variant: &str) -> Result<Self> {
        Ok(match variant {
            "tiny" => Self {
                vocab: 51_865,
                state: 384,
                heads: 6,
                encoder_layers: 4,
                decoder_layers: 4,
                mels: 80,
            },
            "base" => Self {
                vocab: 51_865,
                state: 512,
                heads: 8,
                encoder_layers: 6,
                decoder_layers: 6,
                mels: 80,
            },
            "large-v3-turbo" => Self {
                vocab: 51_866,
                state: 1280,
                heads: 20,
                encoder_layers: 32,
                decoder_layers: 4,
                mels: 128,
            },
            _ => bail!("Unsupported Whisper variant"),
        })
    }

    fn tensor_count(self) -> usize {
        11 + 15 * self.encoder_layers as usize + 24 * self.decoder_layers as usize
    }
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TensorType {
    F32 = 0,
    F16 = 1,
    Q5_0 = 6,
    Q5_1 = 7,
    Q8_0 = 8,
}

impl TensorType {
    fn from_ftype(ftype: u32) -> Result<Self> {
        ensure!(
            ftype / QNT_VERSION_FACTOR <= MAX_QNT_VERSION,
            "Unsupported Whisper quantization version"
        );
        Ok(match ftype % QNT_VERSION_FACTOR {
            1 => Self::F16,
            7 => Self::Q8_0,
            8 => Self::Q5_0,
            9 => Self::Q5_1,
            _ => bail!("Unsupported Whisper precision"),
        })
    }

    fn bytes(self, dims: &[u32]) -> Result<u64> {
        let (block, size) = match self {
            Self::F32 => (1u64, 4u64),
            Self::F16 => (1, 2),
            Self::Q5_0 => (32, 22),
            Self::Q5_1 => (32, 24),
            Self::Q8_0 => (32, 34),
        };
        let (&first, rest) = dims.split_first().context("Empty Whisper tensor shape")?;
        let first = u64::from(first);
        ensure!(
            first > 0 && first.is_multiple_of(block),
            "Misaligned Whisper tensor"
        );
        let mut total = (first / block)
            .checked_mul(size)
            .context("Oversized Whisper tensor")?;
        for &dim in rest {
            total = total
                .checked_mul(u64::from(dim))
                .context("Oversized Whisper tensor")?;
        }
        Ok(total)
    }
}

struct Scanner<R> {
    reader: R,
    pos: u64,
    len: u64,
}

impl<R: Read + Seek> Scanner<R> {
    fn new(reader: R, len: u64) -> Self {
        Self {
            reader,
            pos: 0,
            len,
        }
    }

    fn remaining(&self) -> u64 {
        self.len - self.pos
    }

    fn read_exact(&mut self, buf: &mut [u8], msg: &'static str) -> Result<()> {
        let n = buf.len() as u64;
        ensure!(n <= self.remaining(), "{msg}");
        self.reader.read_exact(buf).context(msg)?;
        self.pos += n;
        Ok(())
    }

    fn read_u32(&mut self) -> Result<u32> {
        let mut word = [0u8; 4];
        self.read_exact(&mut word, "Truncated Whisper export")?;
        Ok(u32::from_le_bytes(word))
    }

    fn skip(&mut self, len: u64, msg: &'static str) -> Result<()> {
        let next = self
            .pos
            .checked_add(len)
            .filter(|&end| end <= self.len)
            .context(msg)?;
        self.reader.seek(SeekFrom::Start(next)).context(msg)?;
        self.pos = next;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        ensure!(
            self.reader.seek(SeekFrom::End(0))? == self.len,
            "Whisper export changed size"
        );
        Ok(())
    }
}

fn canonical_index(text: &str, limit: u32) -> Option<u32> {
    if text.is_empty()
        || !text.bytes().all(|b| b.is_ascii_digit())
        || (text.len() > 1 && text.starts_with('0'))
    {
        return None;
    }
    let idx: u32 = text.parse().ok()?;
    (idx < limit).then_some(idx)
}

fn block_tensor(
    suffix: &str,
    state: u32,
    weight: TensorType,
    decoder: bool,
) -> Option<(TensorType, [u32; 3], usize)> {
    use TensorType::F32;
    let one = |ty, a| Some((ty, [a, 0, 0], 1));
    let two = |ty, a, b| Some((ty, [a, b, 0], 2));
    match suffix {
        "mlp_ln.weight" | "mlp_ln.bias" | "mlp.2.bias" | "attn_ln.weight" | "attn_ln.bias"
        | "attn.query.bias" | "attn.value.bias" | "attn.out.bias" => one(F32, state),
        "mlp.0.bias" => one(F32, 4 * state),
        "mlp.0.weight" => two(weight, state, 4 * state),
        "mlp.2.weight" => two(weight, 4 * state, state),
        "attn.query.weight" | "attn.key.weight" | "attn.value.weight" | "attn.out.weight" => {
            two(weight, state, state)
        }
        "cross_attn_ln.weight"
        | "cross_attn_ln.bias"
        | "cross_attn.query.bias"
        | "cross_attn.value.bias"
        | "cross_attn.out.bias"
            if decoder =>
        {
            one(F32, state)
        }
        "cross_attn.query.weight"
        | "cross_attn.key.weight"
        | "cross_attn.value.weight"
        | "cross_attn.out.weight"
            if decoder =>
        {
            two(weight, state, state)
        }
        _ => None,
    }
}

fn expected_tensor(
    name: &str,
    profile: Profile,
    weight: TensorType,
) -> Option<(TensorType, [u32; 3], usize)> {
    use TensorType::{F16, F32};
    let state = profile.state;
    let one = |ty, a| Some((ty, [a, 0, 0], 1));
    let two = |ty, a, b| Some((ty, [a, b, 0], 2));
    let three = |ty, a, b, c| Some((ty, [a, b, c], 3));
    if let Some(rest) = name.strip_prefix("encoder.") {
        if let Some(rest) = rest.strip_prefix("blocks.") {
            let (idx, suffix) = rest.split_once('.')?;
            canonical_index(idx, profile.encoder_layers)?;
            return block_tensor(suffix, state, weight, false);
        }
        return match rest {
            "positional_embedding" => two(F32, state, AUDIO_CTX),
            "conv1.weight" => three(F16, 3, profile.mels, state),
            "conv1.bias" | "conv2.bias" => two(F32, 1, state),
            "conv2.weight" => three(F16, 3, state, state),
            "ln_post.weight" | "ln_post.bias" => one(F32, state),
            _ => None,
        };
    }
    if let Some(rest) = name.strip_prefix("decoder.") {
        if let Some(rest) = rest.strip_prefix("blocks.") {
            let (idx, suffix) = rest.split_once('.')?;
            canonical_index(idx, profile.decoder_layers)?;
            return block_tensor(suffix, state, weight, true);
        }
        return match rest {
            "positional_embedding" => two(F32, state, TEXT_CTX),
            "token_embedding.weight" => two(weight, state, profile.vocab),
            "ln.weight" | "ln.bias" => one(F32, state),
            _ => None,
        };
    }
    None
}

// whisper.cpp checks tensor shapes against its own table but accepts
// duplicates, short reads, empty tensor lists and out-of-range metadata.
// Validate the entire GGML layout in Rust before handing bytes to whisper.cpp.
pub fn scan(mut reader: impl Read + Seek, variant: &str) -> Result<(usize, u32)> {
    let total_len = reader.seek(SeekFrom::End(0))?;
    reader.rewind()?;
    let profile = Profile::from_variant(variant)?;
    let mut scanner = Scanner::new(reader, total_len);
    ensure!(scanner.read_u32()? == MAGIC, "Invalid Whisper GGML magic");
    let expected_header = [
        profile.vocab,
        AUDIO_CTX,
        profile.state,
        profile.heads,
        profile.encoder_layers,
        TEXT_CTX,
        profile.state,
        profile.heads,
        profile.decoder_layers,
        profile.mels,
    ];
    for expected in expected_header {
        ensure!(
            scanner.read_u32()? == expected,
            "Incompatible Whisper hyperparameters"
        );
    }
    let ftype = scanner.read_u32()?;
    let weight = TensorType::from_ftype(ftype)?;

    let rows = scanner.read_u32()?;
    let bins = scanner.read_u32()?;
    ensure!(
        rows == profile.mels && bins == FFT_BINS,
        "Incompatible Whisper mel filters"
    );
    let mut filter_bytes = (rows as usize) * (bins as usize) * 4;
    ensure!(
        filter_bytes as u64 <= scanner.remaining(),
        "Truncated Whisper mel filters"
    );
    let mut filter_buf = [0u8; 4096];
    while filter_bytes > 0 {
        let chunk = filter_bytes.min(filter_buf.len());
        scanner.read_exact(&mut filter_buf[..chunk], "Truncated Whisper mel filters")?;
        ensure!(
            filter_buf[..chunk]
                .as_chunks::<4>()
                .0
                .iter()
                .all(|word| f32::from_le_bytes(*word).is_finite()),
            "Non-finite Whisper mel filters"
        );
        filter_bytes -= chunk;
    }

    let words = scanner.read_u32()?;
    ensure!(
        words == VOCAB_WORDS as u32,
        "Incompatible Whisper vocabulary size"
    );
    let mut token_buf = [0u8; MAX_TOKEN_LEN];
    let mut has_space = false;
    for _ in 0..VOCAB_WORDS {
        let len = scanner.read_u32()?;
        ensure!(
            len <= MAX_TOKEN_LEN as u32,
            "Oversized Whisper vocabulary token"
        );
        let len = len as usize;
        scanner.read_exact(&mut token_buf[..len], "Truncated Whisper vocabulary")?;
        has_space |= &token_buf[..len] == b" ";
    }
    ensure!(has_space, "Missing Whisper blank token");

    let expected_tensors = profile.tensor_count();
    let mut seen = HashSet::with_capacity(expected_tensors);
    let mut name_buf = [0u8; MAX_TENSOR_NAME];
    while scanner.remaining() > 0 {
        ensure!(
            seen.len() < expected_tensors,
            "Unexpected trailing Whisper data"
        );
        let ndims = scanner.read_u32()?;
        let name_len = scanner.read_u32()?;
        let raw_type = scanner.read_u32()?;
        ensure!(
            (1..=3).contains(&ndims) && (1..=MAX_TENSOR_NAME as u32).contains(&name_len),
            "Invalid Whisper tensor header"
        );
        let ndims = ndims as usize;
        let name_len = name_len as usize;
        let mut dims = [0u32; 3];
        for dim in &mut dims[..ndims] {
            *dim = scanner.read_u32()?;
        }
        scanner.read_exact(&mut name_buf[..name_len], "Truncated Whisper tensor name")?;
        let name =
            std::str::from_utf8(&name_buf[..name_len]).context("Invalid Whisper tensor name")?;
        let (expected_type, expected_dims, expected_ndims) =
            expected_tensor(name, profile, weight).context("Unexpected Whisper tensor")?;
        ensure!(
            raw_type == expected_type as u32
                && ndims == expected_ndims
                && dims[..ndims] == expected_dims[..ndims],
            "Incompatible Whisper tensor layout"
        );
        ensure!(seen.insert(name.to_owned()), "Duplicate Whisper tensor");
        let len = expected_type.bytes(&dims[..ndims])?;
        scanner.skip(len, "Truncated Whisper tensor data")?;
    }
    ensure!(
        seen.len() == expected_tensors,
        "Incomplete Whisper tensor set"
    );
    scanner.finish()?;
    Ok((VOCAB_WORDS, ftype % QNT_VERSION_FACTOR))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspect(data: &[u8], variant: &str) -> Result<usize> {
        Ok(scan(std::io::Cursor::new(data), variant)?.0)
    }

    fn synthetic(variant: &str, ftype: u32) -> Vec<u8> {
        let profile = Profile::from_variant(variant).unwrap();
        let weight = TensorType::from_ftype(ftype).unwrap();
        let mut out = Vec::new();
        let push_u32 = |buf: &mut Vec<u8>, value: u32| buf.extend_from_slice(&value.to_le_bytes());
        for word in [
            MAGIC,
            profile.vocab,
            AUDIO_CTX,
            profile.state,
            profile.heads,
            profile.encoder_layers,
            TEXT_CTX,
            profile.state,
            profile.heads,
            profile.decoder_layers,
            profile.mels,
            ftype,
            profile.mels,
            FFT_BINS,
        ] {
            push_u32(&mut out, word);
        }
        out.resize(
            out.len() + (profile.mels as usize) * (FFT_BINS as usize) * 4,
            0,
        );
        push_u32(&mut out, VOCAB_WORDS as u32);
        push_u32(&mut out, 1);
        out.push(b' ');
        for _ in 1..VOCAB_WORDS {
            push_u32(&mut out, 0);
        }
        let mut push_tensor = |name: &str, ty: TensorType, dims: &[u32]| {
            push_u32(&mut out, dims.len() as u32);
            push_u32(&mut out, name.len() as u32);
            push_u32(&mut out, ty as u32);
            for &dim in dims {
                push_u32(&mut out, dim);
            }
            out.extend_from_slice(name.as_bytes());
            out.resize(out.len() + ty.bytes(dims).unwrap() as usize, 0);
        };
        let s = profile.state;
        push_tensor(
            "encoder.positional_embedding",
            TensorType::F32,
            &[s, AUDIO_CTX],
        );
        push_tensor(
            "encoder.conv1.weight",
            TensorType::F16,
            &[3, profile.mels, s],
        );
        push_tensor("encoder.conv1.bias", TensorType::F32, &[1, s]);
        push_tensor("encoder.conv2.weight", TensorType::F16, &[3, s, s]);
        push_tensor("encoder.conv2.bias", TensorType::F32, &[1, s]);
        push_tensor("encoder.ln_post.weight", TensorType::F32, &[s]);
        push_tensor("encoder.ln_post.bias", TensorType::F32, &[s]);
        for i in 0..profile.encoder_layers {
            let p = format!("encoder.blocks.{i}");
            push_tensor(&format!("{p}.mlp_ln.weight"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.mlp_ln.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.mlp.0.weight"), weight, &[s, 4 * s]);
            push_tensor(&format!("{p}.mlp.0.bias"), TensorType::F32, &[4 * s]);
            push_tensor(&format!("{p}.mlp.2.weight"), weight, &[4 * s, s]);
            push_tensor(&format!("{p}.mlp.2.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.attn_ln.weight"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.attn_ln.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.attn.query.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.attn.query.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.attn.key.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.attn.value.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.attn.value.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.attn.out.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.attn.out.bias"), TensorType::F32, &[s]);
        }
        push_tensor(
            "decoder.positional_embedding",
            TensorType::F32,
            &[s, TEXT_CTX],
        );
        push_tensor(
            "decoder.token_embedding.weight",
            weight,
            &[s, profile.vocab],
        );
        push_tensor("decoder.ln.weight", TensorType::F32, &[s]);
        push_tensor("decoder.ln.bias", TensorType::F32, &[s]);
        for i in 0..profile.decoder_layers {
            let p = format!("decoder.blocks.{i}");
            push_tensor(&format!("{p}.mlp_ln.weight"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.mlp_ln.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.mlp.0.weight"), weight, &[s, 4 * s]);
            push_tensor(&format!("{p}.mlp.0.bias"), TensorType::F32, &[4 * s]);
            push_tensor(&format!("{p}.mlp.2.weight"), weight, &[4 * s, s]);
            push_tensor(&format!("{p}.mlp.2.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.attn_ln.weight"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.attn_ln.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.attn.query.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.attn.query.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.attn.key.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.attn.value.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.attn.value.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.attn.out.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.attn.out.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.cross_attn_ln.weight"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.cross_attn_ln.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.cross_attn.query.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.cross_attn.query.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.cross_attn.key.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.cross_attn.value.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.cross_attn.value.bias"), TensorType::F32, &[s]);
            push_tensor(&format!("{p}.cross_attn.out.weight"), weight, &[s, s]);
            push_tensor(&format!("{p}.cross_attn.out.bias"), TensorType::F32, &[s]);
        }
        out
    }

    #[test]
    fn accepts_supported_variants_and_precisions() -> Result<()> {
        for ftype in [1, 1008, 1009, 2007] {
            let tiny = synthetic("tiny", ftype);
            assert_eq!(inspect(&tiny, "tiny")?, VOCAB_WORDS);
            assert!(inspect(&tiny, "base").is_err());
            assert!(inspect(&tiny, "large-v3-turbo").is_err());
        }
        let base = synthetic("base", 1008);
        assert_eq!(inspect(&base, "base")?, VOCAB_WORDS);
        assert!(inspect(&base, "tiny").is_err());
        assert!(inspect(&base, "small").is_err());

        let turbo = Profile::from_variant("large-v3-turbo")?;
        assert_eq!(turbo.tensor_count(), 587);
        assert_eq!(
            expected_tensor("encoder.conv1.weight", turbo, TensorType::Q8_0),
            Some((TensorType::F16, [3, 128, 1280], 3))
        );
        assert_eq!(
            expected_tensor("decoder.token_embedding.weight", turbo, TensorType::Q8_0),
            Some((TensorType::Q8_0, [1280, 51_866, 0], 2))
        );
        assert!(
            expected_tensor("encoder.blocks.31.attn.key.weight", turbo, TensorType::Q5_0).is_some()
        );
        assert!(
            expected_tensor("encoder.blocks.32.attn.key.weight", turbo, TensorType::Q5_0).is_none()
        );
        assert!(
            expected_tensor(
                "decoder.blocks.3.cross_attn.out.weight",
                turbo,
                TensorType::Q5_1
            )
            .is_some()
        );
        assert!(
            expected_tensor(
                "decoder.blocks.4.cross_attn.out.weight",
                turbo,
                TensorType::Q5_1
            )
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn rejects_malformed_headers_filters_vocab_and_tensors() -> Result<()> {
        let mut buf = synthetic("tiny", 1008);
        assert!(inspect(&buf[..buf.len() - 1], "tiny").is_err());

        buf.push(0);
        assert!(inspect(&buf, "tiny").is_err());
        buf.pop();

        buf[0] ^= 1;
        assert!(inspect(&buf, "tiny").is_err());
        buf[0] ^= 1;

        buf[4..8].copy_from_slice(&51_864u32.to_le_bytes());
        assert!(inspect(&buf, "tiny").is_err());
        buf[4..8].copy_from_slice(&51_865u32.to_le_bytes());

        for bad_ftype in [0u32, 2, 12, 3007, u32::MAX] {
            buf[44..48].copy_from_slice(&bad_ftype.to_le_bytes());
            assert!(inspect(&buf, "tiny").is_err());
        }
        buf[44..48].copy_from_slice(&1008u32.to_le_bytes());

        buf[48..56].rotate_left(4);
        assert!(inspect(&buf, "tiny").is_err());
        buf[48..56].rotate_left(4);

        buf[56..60].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(inspect(&buf, "tiny").is_err());
        buf[56..60].copy_from_slice(&0f32.to_le_bytes());

        let vocab_offset = (14 + 80 * 201) * 4;
        buf[vocab_offset + 8] = b'!';
        assert!(inspect(&buf, "tiny").is_err());
        buf[vocab_offset + 8] = b' ';

        let needle = b"decoder.blocks.0.attn.value.weight";
        let dup_at = buf.windows(needle.len()).position(|w| w == needle).unwrap();
        buf[dup_at..dup_at + needle.len()].copy_from_slice(b"decoder.blocks.0.attn.query.weight");
        assert!(inspect(&buf, "tiny").is_err());
        buf[dup_at..dup_at + needle.len()].copy_from_slice(needle);

        let tok = b"decoder.token_embedding.weight";
        let tok_at = buf.windows(tok.len()).position(|w| w == tok).unwrap();
        // 2D tensor header: ndims(4), name_len(4), raw_type(4), dim0(4), dim1(4) precede name.
        buf[tok_at - 12..tok_at - 8].copy_from_slice(&(TensorType::F16 as u32).to_le_bytes());
        assert!(inspect(&buf, "tiny").is_err());
        buf[tok_at - 12..tok_at - 8].copy_from_slice(&(TensorType::Q5_0 as u32).to_le_bytes());

        buf[tok_at - 20..tok_at - 16].copy_from_slice(&4u32.to_le_bytes());
        assert!(inspect(&buf, "tiny").is_err());
        buf[tok_at - 20..tok_at - 16].copy_from_slice(&2u32.to_le_bytes());

        let empty_tensors_end = vocab_offset + 4 + 5 + (VOCAB_WORDS - 1) * 4;
        assert!(inspect(&buf[..empty_tensors_end], "tiny").is_err());
        assert_eq!(inspect(&buf, "tiny")?, VOCAB_WORDS);

        let mut non_canonical = buf.clone();
        let key = b"encoder.blocks.0.mlp.0.weight";
        let at = non_canonical
            .windows(key.len())
            .position(|w| w == key)
            .unwrap();
        non_canonical[at - 16..at - 12].copy_from_slice(&(key.len() as u32 + 1).to_le_bytes());
        non_canonical.insert(at + 15, b'0');
        assert!(inspect(&non_canonical, "tiny").is_err());

        buf.splice(
            vocab_offset..vocab_offset + 9,
            ((VOCAB_WORDS - 1) as u32).to_le_bytes(),
        );
        assert!(inspect(&buf, "tiny").is_err());
        Ok(())
    }
}

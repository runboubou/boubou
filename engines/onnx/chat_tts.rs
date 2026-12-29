//! ChatTTS 0.2.5 (2Noise/ChatTTS) English and Mandarin with one built-in speaker,
//! through the LiveBabel int8 ONNX export: a GPT prefill graph, a one-step
//! GPT decode graph with a 20-layer key/value cache, the DVAE decoder and the
//! Vocos backbone, whose spectrum this module inverts.
//!
//! Each piece is one isolated turn of `Chat.infer` with
//! `skip_refine_text=True` and `spk_emb` set.
//! The export has no text head and no DVAE encoder, so the refine-text stage
//! and the reference's reuse of the first sentence's audio as a prompt for
//! later sentences cannot run. Every sentence uses the same speaker vector.
use crate::graph::{Io, graph, graph_with_prepacking};
use crate::worker::InvalidInput;
use anyhow::{Context, Result, anyhow, bail, ensure};
use ort::{
    session::{Session, SessionOutputs},
    value::{
        TensorElementType::{Float32, Int64},
        TensorRef,
    },
};
use rand::Rng;
use regex::{Captures, Regex};
use rustfft::{FftPlanner, num_complex::Complex};
use std::{collections::HashMap, sync::LazyLock};
use tokenizers::Tokenizer;
use unicode_normalization::UnicodeNormalization;

/// Vocos output rate. Samples are mono f32.
pub const SAMPLE_RATE: u32 = 24_000;

/// Speaker 314, restored offline from the verified pre-upgrade speaker: 768
/// little-endian f32 values, already L2-normalized as `Speaker.apply` does.
/// The array type makes a file of any other size a compile error.
const SPEAKER: &[u8; HIDDEN * 4] = include_bytes!("chattts.f32");

const HIDDEN: usize = 768;
const HEADS: usize = 12;
const HEAD_DIM: usize = 64;
/// Codebooks per step, codes per codebook. The last code ends the sentence.
const VQ: usize = 4;
const CODES: usize = 626;
const EOS: usize = CODES - 1;
/// `num_text_tokens`: rows of the prefill text embedding.
const TEXT_TOKENS: usize = 21_178;
/// `max_position_embeddings` of the pinned GPT config.
const MAX_POSITIONS: usize = 4096;
/// With the int8 export, earlier EOS can cut a one-word reply down to
/// the onset of its first syllable. Twenty codes span about 420 ms.
const MIN_NEW: usize = 20;
/// `InferCodeParams` defaults.
const MAX_NEW: usize = 2048;
const TEMPERATURE: f32 = 0.3;
const TOP_P: f32 = 0.7;
const TOP_K: usize = 20;
const REPETITION_PENALTY: f32 = 1.05;
/// Codes per codebook the repetition penalty looks back on.
const PENALTY_WINDOW: usize = 16;
/// `min_tokens_to_keep` of both warpers.
const MIN_KEEP: usize = 3;
/// `[spk_emb]` follows `[Stts]` in every prompt.
const SPEAKER_POS: i64 = 1;
/// Additive attention mask values, the inverted form a 4D Llama mask takes.
const ATTEND: f32 = 0.0;
const MASKED: f32 = f32::MIN;
const MELS: i64 = 100;
/// Vocos `ISTFTHead`: periodic Hann window, `center=True`.
const N_FFT: usize = 1024;
const HOP: usize = 256;
const BINS: usize = N_FFT / 2 + 1;

const LOGITS: &[i64] = &[1, CODES as i64, VQ as i64];
const HIDDEN_DIMS: &[i64] = &[1, HIDDEN as i64];
const CACHE: &[i64] = &[1, -1, HEADS as i64, HEAD_DIM as i64];
const STEP: &[i64] = &[1, 1, HEADS as i64, HEAD_DIM as i64];

/// `fixed` I/O, then the key tensor of each of the 20 layers, then the value
/// tensor of each, so position `i` of the cache means the same layer in
/// every list.
macro_rules! with_cache {
    (@ [$($fixed:expr),*], $k:tt, $v:tt, $dims:expr, $($i:tt)*) => {
        &[$($fixed,)* $((concat!($k, $i), Float32, $dims),)* $((concat!($v, $i), Float32, $dims),)*]
    };
    ($fixed:tt, $k:tt, $v:tt, $dims:expr) => {
        with_cache!(@ $fixed, $k, $v, $dims, 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19)
    };
}

const PREFILL: [&[Io]; 2] = [
    &[
        ("input_ids", Int64, &[1, -1]),
        ("position_ids", Int64, &[1, -1]),
        ("attention_mask", Float32, &[1, 1, -1, -1]),
        ("spk_emb", Float32, HIDDEN_DIMS),
        ("spk_pos", Int64, &[1]),
        ("last_pos", Int64, &[1]),
    ],
    with_cache!(
        [
            ("logits", Float32, LOGITS),
            ("hidden", Float32, HIDDEN_DIMS)
        ],
        "past_k_",
        "past_v_",
        CACHE
    ),
];
const DECODE: [&[Io]; 2] = [
    with_cache!(
        [
            ("vq_ids", Int64, &[1, 1, VQ as i64]),
            ("position_ids", Int64, &[1, 1]),
            ("attention_mask", Float32, &[1, 1, 1, -1])
        ],
        "history_k_",
        "history_v_",
        CACHE
    ),
    with_cache!(
        [
            ("logits", Float32, LOGITS),
            ("hidden", Float32, HIDDEN_DIMS)
        ],
        "new_k_",
        "new_v_",
        STEP
    ),
];
const DECODER: [&[Io]; 2] = [
    &[("dvae_input", Float32, &[1, HIDDEN as i64, -1])],
    &[("mel", Float32, &[1, MELS, -1])],
];
const VOCOS: [&[Io]; 2] = [
    &[("mel", Float32, &[1, MELS, -1])],
    &[
        ("mag", Float32, &[1, -1, -1]),
        ("x", Float32, &[1, -1, -1]),
        ("y", Float32, &[1, -1, -1]),
    ],
];

pub struct Synthesizer {
    prefill: Session,
    decode: Session,
    decoder: Session,
    vocos: Session,
    tokenizer: Tokenizer,
    homophones: HashMap<char, char>,
    speaker: Vec<f32>,
    /// `[Stts][spk_emb][speed_5]` before the text and `[Ptts]` after it.
    head: [i64; 3],
    pause: i64,
    tail: i64,
}

impl Synthesizer {
    /// Takes gpt_prefill.int8.onnx, gpt_decode.int8.onnx, decoder.int8.onnx,
    /// vocos.int8.onnx, the 2Noise tokenizer and the homophone map in that
    /// order. Release each graph's bytes once ONNX Runtime holds its copy.
    pub fn load(mut asset: impl FnMut() -> Result<Vec<u8>>) -> Result<Self> {
        // Prefill runs once per piece. Avoid retaining a second copy of its weights.
        let prefill = graph_with_prepacking("ChatTTS prefill", &asset()?, PREFILL, false)?;
        let decode = graph("ChatTTS decode", &asset()?, DECODE)?;
        let decoder = graph("ChatTTS decoder", &asset()?, DECODER)?;
        let vocos = graph("Vocos", &asset()?, VOCOS)?;
        let mut tokenizer = Tokenizer::from_bytes(asset()?)
            .map_err(|e| anyhow!("Invalid ChatTTS tokenizer: {e}"))?;
        // The file pads and truncates to 256. BertTokenizerFast.encode_plus
        // with padding=True on one sequence does neither.
        tokenizer
            .with_truncation(None)
            .map_err(|e| anyhow!("Invalid ChatTTS tokenizer: {e}"))?
            .with_padding(None);
        ensure!(
            tokenizer.get_vocab_size(true) <= TEXT_TOKENS,
            "Incompatible ChatTTS tokenizer"
        );
        let id = |token: &str| {
            tokenizer
                .token_to_id(token)
                .map(i64::from)
                .with_context(|| format!("ChatTTS tokenizer lacks {token}"))
        };
        let head = [id("[Stts]")?, id("[spk_emb]")?, id("[speed_5]")?];
        let pause = id("[uv_break]")?;
        let tail = id("[Ptts]")?;
        Ok(Self {
            prefill,
            decode,
            decoder,
            vocos,
            tokenizer,
            homophones: serde_json::from_slice(&asset()?)?,
            speaker: speaker(),
            head,
            pause,
            tail,
        })
    }

    /// Reads English and Mandarin, including mixed lines, as mono samples.
    /// Cancellation is checked at every decode step and yields no
    /// samples. A sentence that does not finish within MAX_NEW codes fails.
    pub fn synthesize(
        &mut self,
        text: &str,
        language: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        let primary = language.split(['-', '_']).next().unwrap_or_default();
        let chinese = primary.eq_ignore_ascii_case("zh");
        ensure!(
            chinese || primary.eq_ignore_ascii_case("en") || primary.eq_ignore_ascii_case("eng"),
            InvalidInput
        );
        let mut samples = Vec::new();
        for sentence in sentences(text, chinese, &self.homophones)? {
            let encoding = self
                .tokenizer
                .encode(sentence.as_str(), false)
                .map_err(|e| anyhow!("ChatTTS tokenizer failed: {e}"))?;
            let mut ids = self.head.to_vec();
            // Only the reader can add the refiner's pause token.
            for (&id, token) in encoding.get_ids().iter().zip(encoding.get_tokens()) {
                match token.as_str() {
                    "[UNK]" => bail!(InvalidInput),
                    "." | "。" | "，" => ids.push(self.pause),
                    _ => (),
                }
                ids.push(i64::from(id));
            }
            ids.push(self.tail);
            let Some(hiddens) = self.hiddens(&ids, &cancelled)? else {
                return Ok(Vec::new());
            };
            samples.extend(self.audio(&hiddens)?);
        }
        Ok(samples)
    }

    /// `GPT.generate` for audio codes. Returns the hidden state that produced
    /// each code before the first end code, `HIDDEN` values per code, or None
    /// when cancelled.
    fn hiddens(&mut self, ids: &[i64], cancelled: &impl Fn() -> bool) -> Result<Option<Vec<f32>>> {
        let len = ids.len();
        ensure!(len + MAX_NEW <= MAX_POSITIONS, InvalidInput);
        let positions: Vec<i64> = (0..len as i64).collect();
        let causal: Vec<f32> = (0..len)
            .flat_map(|i| (0..len).map(move |j| if j <= i { ATTEND } else { MASKED }))
            .collect();
        let out = self.prefill.run(ort::inputs![
            "input_ids" => TensorRef::from_array_view(([1, len], ids))?,
            "position_ids" => TensorRef::from_array_view(([1, len], &*positions))?,
            "attention_mask" => TensorRef::from_array_view(([1, 1, len, len], &*causal))?,
            "spk_emb" => TensorRef::from_array_view(([1, HIDDEN], &*self.speaker))?,
            "spk_pos" => TensorRef::from_array_view(([1usize], &[SPEAKER_POS][..]))?,
            "last_pos" => TensorRef::from_array_view(([1usize], &[len as i64 - 1][..]))?,
        ])?;
        // Logits and hidden state at last_pos, then one key and one value
        // tensor per layer covering the whole prompt.
        let mut logits = read(&out, "logits", LOGITS)?.to_vec();
        let mut hidden = read(&out, "hidden", HIDDEN_DIMS)?.to_vec();
        let prompt = [1, len as i64, HEADS as i64, HEAD_DIM as i64];
        let mut cache = PREFILL[1][2..]
            .iter()
            .map(|&(name, ..)| Ok(read(&out, name, &prompt)?.to_vec()))
            .collect::<Result<Vec<_>>>()?;
        drop(out);

        let mut rng = rand::rng();
        let mut codes: Vec<[i64; VQ]> = Vec::new();
        let mut hiddens = Vec::new();
        for step in 0..MAX_NEW {
            if cancelled() {
                return Ok(None);
            }
            ensure!(logits.iter().all(|v| v.is_finite()), "Invalid audio logits");
            let next = sample(&logits, &codes, step < MIN_NEW, &mut rng);
            if next.contains(&(EOS as i64)) {
                return Ok(Some(hiddens));
            }
            hiddens.extend_from_slice(&hidden);
            codes.push(next);

            // The new code sits at position `past` and sees every earlier one.
            let past = len + step;
            let position = [past as i64];
            let visible = vec![ATTEND; past + 1];
            let mut inputs = ort::inputs![
                "vq_ids" => TensorRef::from_array_view(([1, 1, VQ], &next[..]))?,
                "position_ids" => TensorRef::from_array_view(([1usize, 1], &position[..]))?,
                "attention_mask" => TensorRef::from_array_view(([1, 1, 1, past + 1], &*visible))?,
            ];
            for (layer, &(name, ..)) in cache.iter().zip(&DECODE[0][3..]) {
                let view = TensorRef::from_array_view(([1, past, HEADS, HEAD_DIM], &layer[..]))?;
                inputs.push((name.into(), view.into()));
            }
            let out = self.decode.run(inputs)?;
            logits.copy_from_slice(read(&out, "logits", LOGITS)?);
            hidden.copy_from_slice(read(&out, "hidden", HIDDEN_DIMS)?);
            // [1, past, heads, dim] grows along past: append each new row.
            for (layer, &(name, ..)) in cache.iter_mut().zip(&DECODE[1][2..]) {
                layer.extend_from_slice(read(&out, name, STEP)?);
            }
        }
        bail!("ChatTTS did not finish the sentence within {MAX_NEW} codes")
    }

    /// DVAE decoder then Vocos, for one sentence's hidden states.
    fn audio(&mut self, hiddens: &[f32]) -> Result<Vec<f32>> {
        let n = hiddens.len() / HIDDEN;
        // [codes, hidden] to the decoder's [1, hidden, codes].
        let input: Vec<f32> = (0..HIDDEN)
            .flat_map(|d| hiddens.iter().skip(d).step_by(HIDDEN).copied())
            .collect();
        let decoded = self.decoder.run(ort::inputs![
            "dvae_input" => TensorRef::from_array_view(([1, HIDDEN, n], &*input))?,
        ])?;
        let (shape, _) = decoded["mel"].try_extract_tensor::<f32>()?;
        ensure!(
            matches!(shape[..], [1, MELS, frames] if frames > 0),
            "Unexpected ChatTTS mel shape {shape}"
        );
        let out = self.vocos.run(ort::inputs!["mel" => &decoded["mel"]])?;
        let (shape, mag) = out["mag"].try_extract_tensor::<f32>()?;
        let frames = match shape[..] {
            [1, bins, frames] if bins == BINS as i64 && frames > 0 => frames as usize,
            _ => bail!("Unexpected Vocos shape {shape}"),
        };
        Ok(istft(
            mag,
            read(&out, "x", shape)?,
            read(&out, "y", shape)?,
            frames,
        ))
    }
}

/// A float output with exactly `dims`. `graph` has checked that it exists.
fn read<'a>(out: &'a SessionOutputs<'_>, name: &str, dims: &[i64]) -> Result<&'a [f32]> {
    let (shape, data) = out[name].try_extract_tensor::<f32>()?;
    ensure!(
        shape[..] == *dims,
        "Unexpected ChatTTS {name} shape {shape}"
    );
    Ok(data)
}

fn speaker() -> Vec<f32> {
    let (values, _) = SPEAKER.as_chunks::<4>();
    values.iter().map(|&b| f32::from_le_bytes(b)).collect()
}

fn han(c: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&c)
}

/// Keep short clauses together so a one-word opener has enough context.
/// Bound each normalized group so long paragraphs also get fresh decode budgets.
fn sentences(text: &str, chinese: bool, homophones: &HashMap<char, char>) -> Result<Vec<String>> {
    const GROUP_BYTES: usize = 256;
    let mut sentences = Vec::new();
    for line in text.lines() {
        let mut group = String::new();
        let mut period = false;
        for part in line.split_inclusive(|c: char| {
            let end = matches!(c, '。' | '！' | '？') || period && c.is_whitespace();
            period = matches!(c, '.' | '!' | '?');
            end
        }) {
            let zh = chinese || part.contains(han);
            let normalized = if zh {
                mandarin(part, homophones)
            } else {
                crate::english_normalization::normalize(part)
            };
            let part = clean(&normalized, zh)?;
            if !part.contains(char::is_alphabetic) {
                continue;
            }
            if !group.is_empty() && group.len() + part.len() > GROUP_BYTES {
                sentences.push(std::mem::take(&mut group));
            }
            if part.len() <= GROUP_BYTES {
                group.push_str(&part);
            } else {
                // clean() admits only ASCII and three-byte characters.
                let width = if part.is_ascii() { 1 } else { 3 };
                for piece in crate::speech::pieces(&part, GROUP_BYTES / width) {
                    if piece.contains(char::is_alphabetic) {
                        sentences.push(piece.to_owned());
                    }
                }
            }
        }
        if !group.is_empty() {
            sentences.push(group);
        }
    }
    ensure!(!sentences.is_empty(), InvalidInput);
    Ok(sentences)
}

/// The original normalizer drops digits in Chinese. Keep years, codes and
/// long strings as individual digits, and read ordinary quantities by place.
fn mandarin(text: &str, homophones: &HashMap<char, char>) -> String {
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[-−]?([0-9]+)(?:\.([0-9]+))?(%)?").unwrap());
    const DIGITS: [char; 10] = ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    let digit = |d: u8| DIGITS[usize::from(d - b'0')];
    let text: String = text
        .nfkc()
        .map(|c| homophones.get(&c).copied().unwrap_or(c))
        .collect();
    NUMBER
        .replace_all(&text, |n: &Captures| {
            let integer = &n[1];
            let full = n.get(0).unwrap();
            let mut words = String::new();
            if full.as_str().starts_with(['-', '−']) {
                let range = text[..full.start()].ends_with(|c: char| c.is_ascii_alphanumeric());
                words.push(if range { ',' } else { '负' });
            }
            if n.get(3).is_some() {
                words.push_str("百分之");
            }
            if integer.starts_with('0')
                || integer.len() > 4
                || integer.len() == 4 && text[full.end()..].starts_with('年')
            {
                words.extend(integer.bytes().map(digit));
            } else {
                let mut zero = false;
                for (i, d) in integer.bytes().enumerate() {
                    if d == b'0' {
                        zero = true;
                        continue;
                    }
                    if zero {
                        words.push('零');
                        zero = false;
                    }
                    let place = integer.len() - i - 1;
                    if !(i == 0 && d == b'1' && place == 1) {
                        words.push(digit(d));
                    }
                    words.push_str(["", "十", "百", "千"][place]);
                }
            }
            if let Some(fraction) = n.get(2) {
                words.push('点');
                words.extend(fraction.as_str().bytes().map(digit));
            }
            words
        })
        .into_owned()
}

/// Match the punctuation used by the model. Refuse unsupported scripts
/// instead of silently dropping words or interpreting control tokens.
fn clean(text: &str, zh: bool) -> Result<String> {
    text.chars()
        .filter_map(|c| match c {
            'A'..='Z' | 'a'..='z' | '、' | '。' => Some(Ok(c)),
            c if han(c) => Some(Ok(c)),
            ',' | ':' | ';' | '(' | ')' | '<' | '>' | '-' | '–' | '—' | '【' | '】' | '『'
            | '』' | '「' | '」' | '《' | '》' => Some(Ok(if zh { '，' } else { ',' })),
            '.' | '!' => Some(Ok(if zh { '。' } else { '.' })),
            c if c.is_whitespace() => Some(Ok(' ')),
            '?' | '\'' | '"' | '‘' | '’' | '“' | '”' | '[' | ']' | '{' | '}' | '…' => {
                None
            }
            _ => Some(Err(InvalidInput.into())),
        })
        .collect()
}

/// One code per codebook from `logits` [1, CODES, VQ]. Apply the minimum
/// length after the warpers, as in GPT.generate.
fn sample(
    logits: &[f32],
    codes: &[[i64; VQ]],
    suppress_end: bool,
    rng: &mut impl Rng,
) -> [i64; VQ] {
    let recent = &codes[codes.len().saturating_sub(PENALTY_WINDOW)..];
    std::array::from_fn(|q| {
        let mut row: Vec<f32> = (0..CODES).map(|code| logits[code * VQ + q]).collect();
        warp(&mut row, recent.iter().map(|c| c[q]));
        if suppress_end {
            row[EOS] = f32::NEG_INFINITY;
        }
        draw(&row, rng) as i64
    })
}

/// Temperature, CustomRepetitionPenaltyLogitsProcessorRepeat over `recent`
/// codes, then transformers' TopPLogitsWarper and TopKLogitsWarper, in the
/// order `GPT.generate` applies them. Removed codes become -inf.
fn warp(row: &mut [f32], recent: impl Iterator<Item = i64>) {
    let mut counts = [0; CODES];
    for code in recent {
        counts[code as usize] += 1;
    }
    for (logit, &count) in row.iter_mut().zip(&counts) {
        let scaled = *logit / TEMPERATURE;
        let alpha = REPETITION_PENALTY.powi(count);
        *logit = if scaled < 0.0 {
            scaled * alpha
        } else {
            scaled / alpha
        };
    }
    // Ascending: drop the least likely codes while their total probability
    // stays at or below 1 - TOP_P, always keeping the MIN_KEEP most likely.
    let mut order: Vec<usize> = (0..row.len()).collect();
    order.sort_by(|&a, &b| row[a].total_cmp(&row[b]));
    let max = row[order[order.len() - 1]];
    let total: f32 = row.iter().map(|l| (l - max).exp()).sum();
    let mut cumulative = 0.0;
    for &i in &order[..order.len() - MIN_KEEP] {
        cumulative += (row[i] - max).exp() / total;
        if cumulative > 1.0 - TOP_P {
            break;
        }
        row[i] = f32::NEG_INFINITY;
    }
    // Below the TOP_K-th largest remaining logit, which is -inf when top-p
    // kept fewer. Ties stay.
    let kth = row[order[order.len() - TOP_K]];
    for logit in row.iter_mut().filter(|l| **l < kth) {
        *logit = f32::NEG_INFINITY;
    }
}

/// `torch.multinomial` over softmax(row).
fn draw(row: &[f32], rng: &mut impl Rng) -> usize {
    let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let weights: Vec<f32> = row.iter().map(|l| (l - max).exp()).collect();
    let mut u = rng.random::<f32>() * weights.iter().sum::<f32>();
    for (i, &w) in weights.iter().enumerate() {
        if u < w {
            return i;
        }
        u -= w;
    }
    // Rounding can leave u at the total: take the last candidate.
    weights.iter().rposition(|&w| w > 0.0).unwrap_or(0)
}

/// `torch.istft(mag * (x + iy), N_FFT, HOP, window=hann_window(N_FFT),
/// center=True)` for [1, BINS, frames] spectra, `HOP * (frames - 1)` samples.
fn istft(mag: &[f32], cos: &[f32], sin: &[f32], frames: usize) -> Vec<f32> {
    let window: Vec<f32> = (0..N_FFT)
        .map(|n| {
            (std::f32::consts::PI * n as f32 / N_FFT as f32)
                .sin()
                .powi(2)
        })
        .collect();
    let fft = FftPlanner::<f32>::new().plan_fft_inverse(N_FFT);
    let len = N_FFT + HOP * (frames - 1);
    let (mut audio, mut envelope) = (vec![0f32; len], vec![0f32; len]);
    let mut spectrum = vec![Complex::<f32>::default(); N_FFT];
    for f in 0..frames {
        for (k, bin) in spectrum[..BINS].iter_mut().enumerate() {
            let i = k * frames + f;
            *bin = Complex::new(mag[i] * cos[i], mag[i] * sin[i]);
        }
        // A real inverse: the DC and Nyquist bins are real and the upper
        // half mirrors the lower, as irfft assumes.
        spectrum[0].im = 0.0;
        spectrum[BINS - 1].im = 0.0;
        for k in 1..BINS - 1 {
            spectrum[N_FFT - k] = spectrum[k].conj();
        }
        fft.process(&mut spectrum);
        for (n, (s, w)) in spectrum.iter().zip(&window).enumerate() {
            audio[f * HOP + n] += s.re / N_FFT as f32 * w;
            envelope[f * HOP + n] += w * w;
        }
    }
    // center=True removes N_FFT / 2 padding samples at each end.
    let edge = N_FFT / 2;
    audio[edge..len - edge]
        .iter()
        .zip(&envelope[edge..len - edge])
        .map(|(a, e)| a / e)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{SeedableRng, rngs::StdRng};

    #[test]
    fn short_clauses_share_context_and_keep_both_languages_and_numbers() -> Result<()> {
        let map = HashMap::from([('請', '请')]);
        let sentences = |s: &str| super::sentences(s, false, &map);
        assert_eq!(
            sentences("Hello: world! Don't stop (now). Bye-bye")?,
            ["hello, world. dont stop ,now,. bye,bye"]
        );
        // Newlines take precedence; parts without letters are skipped.
        assert_eq!(sentences("One. Two\n\n ?\n“Three”")?, ["one. two", "three"]);
        assert_eq!(
            sentences("你好，世界。請说 Hello!")?,
            ["你好，世界。请说 Hello。"]
        );
        assert_eq!(
            sentences("It is -5 degrees.")?[0]
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["it", "is", "minus", "five", "degrees."]
        );
        assert_eq!(
            sentences("2026年，下午3点15分，-5度，密码0142，折扣10.5%。")?,
            ["二零二六年，下午三点十五分，负五度，密码零一四二，折扣百分之十点五。"]
        );
        let long = "请到门口等我。".repeat(20);
        let parts = sentences(&long)?;
        assert!(parts.len() > 1);
        assert_eq!(parts.concat(), long);
        Ok(())
    }

    #[test]
    fn long_passages_keep_all_words_in_bounded_groups() -> Result<()> {
        for (source, normalized) in [
            ("Are you ready to go? ", "are you ready to go "),
            ("Turn left! ", "turn left. "),
            ("请往左边走！", "请往左边走。"),
            ("Go ahead, then stop, ", "go ahead, then stop, "),
            ("红色，蓝色，", "红色，蓝色，"),
            ("a ", "a "),
        ] {
            let n = 4096 / source.chars().count();
            let parts = sentences(&source.repeat(n), false, &HashMap::new())?;
            assert!(parts.len() > 1, "{source}");
            assert!(
                parts
                    .iter()
                    .all(|s| s.len() <= 256 && s.contains(char::is_alphabetic))
            );
            if source.is_ascii() {
                assert!(
                    parts
                        .join(" ")
                        .split_whitespace()
                        .eq(normalized.repeat(n).split_whitespace())
                );
            } else {
                assert_eq!(parts.concat(), normalized.repeat(n));
            }
        }
        Ok(())
    }

    #[test]
    fn text_the_reference_would_lose_is_rejected() {
        for text in ["你好こんにちは", "[uv_break]", "...", "**Hello**", "🙂"] {
            assert!(
                sentences(text, false, &HashMap::new())
                    .unwrap_err()
                    .is::<InvalidInput>(),
                "{text}"
            );
        }
    }

    #[test]
    fn warpers_follow_temperature_penalty_top_p_and_top_k() {
        let finite = |row: &[f32]| -> Vec<usize> {
            (0..row.len()).filter(|&i| row[i].is_finite()).collect()
        };
        // One dominant code: top-p removes everything except MIN_KEEP codes.
        let mut row: Vec<f32> = (0..CODES).map(|c| -(c as f32)).collect();
        warp(&mut row, std::iter::empty());
        assert_eq!(finite(&row), [0, 1, 2]);
        assert_eq!(row[1], -1.0 / TEMPERATURE);

        // Nearly flat logits: top-p keeps many codes, top-k keeps TOP_K.
        let mut row: Vec<f32> = (0..CODES).map(|c| -(c as f32) * 1e-3).collect();
        warp(&mut row, std::iter::empty());
        assert_eq!(finite(&row), (0..TOP_K).collect::<Vec<_>>());

        // Repeated codes: positive logits shrink, negative ones grow.
        let mut row = vec![-30.0; CODES];
        (row[0], row[1]) = (0.3, -0.3);
        warp(&mut row, [0, 0, 1].into_iter());
        assert!((row[0] - 1.0 / 1.05f32.powi(2)).abs() < 1e-5);
        assert!((row[1] + 1.05).abs() < 1e-5);
        assert_eq!(finite(&row).len(), MIN_KEEP);
    }

    #[test]
    fn the_minimum_length_masks_only_the_end_code() {
        let mut logits = vec![0.0; CODES * VQ];
        logits[EOS * VQ..].fill(100.0);
        let mut rng = StdRng::seed_from_u64(314);
        for _ in 0..20 {
            assert!(!sample(&logits, &[], true, &mut rng).contains(&(EOS as i64)));
        }
        assert_eq!(sample(&logits, &[], false, &mut rng), [EOS as i64; VQ]);
    }

    #[test]
    fn istft_inverts_a_hann_stft() {
        let frames = 20;
        let signal: Vec<f32> = (0..HOP * (frames - 1))
            .map(|t| (t as f32 * 0.05).sin() * 0.5 + (t as f32 * 0.31).cos() * 0.2)
            .collect();
        let window: Vec<f32> = (0..N_FFT)
            .map(|n| {
                (std::f32::consts::PI * n as f32 / N_FFT as f32)
                    .sin()
                    .powi(2)
            })
            .collect();
        let mut padded = vec![0.0; N_FFT / 2];
        padded.extend(&signal);
        padded.resize(signal.len() + N_FFT, 0.0);
        let fft = FftPlanner::<f32>::new().plan_fft_forward(N_FFT);
        let mut mag = vec![0.0; BINS * frames];
        let (mut cos, mut sin) = (mag.clone(), mag.clone());
        for f in 0..frames {
            let mut frame: Vec<Complex<f32>> = padded[f * HOP..][..N_FFT]
                .iter()
                .zip(&window)
                .map(|(s, w)| Complex::new(s * w, 0.0))
                .collect();
            fft.process(&mut frame);
            for (k, bin) in frame[..BINS].iter().enumerate() {
                let i = k * frames + f;
                let (m, phase) = bin.to_polar();
                (mag[i], cos[i], sin[i]) = (m, phase.cos(), phase.sin());
            }
        }
        let audio = istft(&mag, &cos, &sin, frames);
        assert_eq!(audio.len(), signal.len());
        let error = audio
            .iter()
            .zip(&signal)
            .map(|(a, s)| (a - s).abs())
            .fold(0.0, f32::max);
        assert!(error < 1e-4, "{error}");
    }

    #[test]
    fn bundled_speaker_is_a_unit_vector() {
        let speaker = speaker();
        let norm = speaker.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!(speaker.iter().all(|v| v.is_finite()) && (norm - 1.0).abs() < 1e-3);
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_CHATTTS with four LiveBabel graphs, tokenizer.json and homophones_map.json"]
    fn reads_english_and_mandarin_and_stops_when_cancelled() -> Result<()> {
        let dir = std::path::PathBuf::from(std::env::var("BOUBOU_TEST_CHATTTS")?);
        let mut names = [
            "gpt_prefill.int8.onnx",
            "gpt_decode.int8.onnx",
            "decoder.int8.onnx",
            "vocos.int8.onnx",
            "tokenizer.json",
            "homophones_map.json",
        ]
        .into_iter();
        let mut tts = Synthesizer::load(|| Ok(std::fs::read(dir.join(names.next().unwrap()))?))?;
        // A full-size reading can now be split. It must still be cancellable.
        assert!(
            tts.synthesize(&"a ".repeat(2048), "en", || true)?
                .is_empty()
        );
        assert!(
            tts.synthesize(&"a".repeat(4096), "en", || false)
                .unwrap_err()
                .is::<InvalidInput>()
        );
        for (line, language) in [
            ("Hello, world.", "en-US"),
            ("请在下午3点15分到达车站。", "zh"),
            ("請說 Good morning。", "zh"),
        ] {
            let audio = tts.synthesize(line, language, || false)?;
            let rate = SAMPLE_RATE as usize;
            assert!(audio.len() > rate / 2 && audio.len() < 10 * rate);
            assert!(audio.iter().all(|s| s.is_finite()));
        }
        assert!(
            tts.synthesize("测试鿿。", "zh", || false)
                .unwrap_err()
                .is::<InvalidInput>()
        );
        assert!(tts.synthesize("Bonjour.", "fr", || false).is_err());
        assert!(tts.synthesize("Hello.", "en", || true)?.is_empty());
        Ok(())
    }
}

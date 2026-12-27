//! ChatTTS 0.2.5 (2Noise/ChatTTS) English reading with one built-in speaker,
//! through the LiveBabel int8 ONNX export: a GPT prefill graph, a one-step
//! GPT decode graph with a 20-layer key/value cache, the DVAE decoder and the
//! Vocos backbone, whose spectrum this module inverts.
//!
//! Each sentence is one isolated turn of `Chat.infer` with
//! `skip_refine_text=True`, the default `InferCodeParams` and `spk_emb` set.
//! The export has no text head and no DVAE encoder, so the refine-text stage
//! and the reference's reuse of the first sentence's audio as a prompt for
//! later sentences cannot run. Every sentence uses the same speaker vector.
use crate::graph::{Io, graph};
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
use rustfft::{FftPlanner, num_complex::Complex};
use tokenizers::Tokenizer;

/// Vocos output rate. Samples are mono f32.
pub const SAMPLE_RATE: u32 = 24_000;

/// Speaker 314, restored offline from the verified pre-upgrade speaker: 768
/// little-endian f32 values, already L2-normalized as `Speaker.apply` does.
/// The array type makes a file of any other size a compile error.
const SPEAKER: &[u8; HIDDEN * 4] = include_bytes!("../voices/chattts.f32");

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
    speaker: Vec<f32>,
    /// `[Stts][spk_emb][speed_5]` before the text and `[Ptts]` after it.
    head: [i64; 3],
    tail: i64,
}

impl Synthesizer {
    /// Takes gpt_prefill.int8.onnx, gpt_decode.int8.onnx, decoder.int8.onnx,
    /// vocos.int8.onnx and 2Noise/ChatTTS asset/tokenizer/tokenizer.json in
    /// that order. Each graph's bytes are released once ONNX Runtime holds
    /// its copy.
    pub fn load(mut asset: impl FnMut() -> Result<Vec<u8>>) -> Result<Self> {
        let prefill = graph("ChatTTS prefill", &asset()?, PREFILL)?;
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
        let tail = id("[Ptts]")?;
        Ok(Self {
            prefill,
            decode,
            decoder,
            vocos,
            tokenizer,
            speaker: speaker(),
            head,
            tail,
        })
    }

    /// Reads English text ("en", "eng" or a regional tag such as "en-US") as
    /// mono samples at SAMPLE_RATE. Reject text without words.
    /// Cancellation is checked at every decode step and yields no
    /// samples. A sentence that does not finish within MAX_NEW codes fails.
    pub fn synthesize(
        &mut self,
        text: &str,
        language: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        let primary = language.split(['-', '_']).next().unwrap_or_default();
        ensure!(
            primary.eq_ignore_ascii_case("en") || primary.eq_ignore_ascii_case("eng"),
            "ChatTTS English cannot read language {language:?}"
        );
        let mut samples = Vec::new();
        for sentence in sentences(&crate::english::normalize(text))? {
            // The added tokens are looked up, never parsed from the text,
            // which `clean` limits to letters, spaces, commas and periods.
            let encoding = self
                .tokenizer
                .encode(sentence.as_str(), false)
                .map_err(|e| anyhow!("ChatTTS tokenizer failed: {e}"))?;
            let mut ids = self.head.to_vec();
            ids.extend(encoding.get_ids().iter().map(|&id| i64::from(id)));
            ids.push(self.tail);
            let Some(hiddens) = self.hiddens(&ids, &cancelled)? else {
                return Ok(Vec::new());
            };
            ensure!(!hiddens.is_empty(), "ChatTTS returned no audio");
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
            let next = sample(&logits, &codes, step == 0, &mut rng);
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

/// Cleaned sentences with at least one letter. `Chat.infer` splits at
/// newlines if there are any, otherwise after a period and a space.
fn sentences(text: &str) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    if text.contains('\n') {
        parts.extend(text.split('\n'));
    } else {
        let (mut start, mut previous) = (0, None);
        for (i, c) in text.char_indices() {
            if previous == Some('.') && c.is_whitespace() {
                parts.push(&text[start..i + c.len_utf8()]);
                start = i + c.len_utf8();
            }
            previous = Some(c);
        }
        parts.push(&text[start..]);
    }
    let mut sentences = Vec::new();
    for part in parts {
        let part = clean(part)?;
        if part.contains(|c: char| c.is_ascii_alphabetic()) {
            sentences.push(part);
        }
    }
    ensure!(!sentences.is_empty(), InvalidInput);
    Ok(sentences)
}

/// The 0.2.5 Normalizer for English without a registered normalizer: keep
/// letters, spaces, commas and periods, turn clause punctuation into commas
/// and `!` into a period, and drop quotes and other punctuation. Text the
/// reference would silently lose (digits, symbols, other scripts) is
/// rejected. Dashes become commas like `-`, where the reference drops them.
fn clean(text: &str) -> Result<String> {
    text.chars()
        .filter_map(|c| match c {
            'A'..='Z' | 'a'..='z' | ',' | '.' => Some(Ok(c)),
            ':' | ';' | '(' | ')' | '<' | '>' | '-' | '–' | '—' => Some(Ok(',')),
            '!' => Some(Ok('.')),
            c if c.is_whitespace() => Some(Ok(' ')),
            '?' | '\'' | '"' | '‘' | '’' | '“' | '”' | '[' | ']' | '{' | '}' | '…' => {
                None
            }
            _ => Some(Err(InvalidInput.into())),
        })
        .collect()
}

/// One code per codebook from `logits` [1, CODES, VQ]. The first step cannot
/// end: the reference regenerates until it does not, and since the prefill is
/// deterministic and the codebooks are drawn independently, that is the same
/// as removing the end code after the warpers, which always keep 3 codes.
fn sample(logits: &[f32], codes: &[[i64; VQ]], first: bool, rng: &mut impl Rng) -> [i64; VQ] {
    let recent = &codes[codes.len().saturating_sub(PENALTY_WINDOW)..];
    std::array::from_fn(|q| {
        let mut row: Vec<f32> = (0..CODES).map(|code| logits[code * VQ + q]).collect();
        warp(&mut row, recent.iter().map(|c| c[q]));
        if first {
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
    fn text_is_split_and_cleaned_like_the_reference() -> Result<()> {
        assert_eq!(
            sentences("Hello: world! Don't stop (now). Bye-bye")?,
            ["Hello, world. Dont stop ,now,. ", "Bye,bye"]
        );
        // Newlines take precedence; parts without letters are skipped.
        assert_eq!(sentences("One. Two\n\n ?\n“Three”")?, ["One. Two", "Three"]);
        Ok(())
    }

    #[test]
    fn text_the_reference_would_lose_is_rejected() {
        for text in [
            "I have 3 cats.",
            "Café.",
            "你好",
            "salt & pepper",
            "[uv_break]",
            "...",
            "**Hello**",
            "🙂",
        ] {
            assert!(sentences(text).unwrap_err().is::<InvalidInput>(), "{text}");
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
    fn only_the_first_step_cannot_end() {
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
    #[ignore = "requires BOUBOU_TEST_CHATTTS with the four LiveBabel graphs, tokenizer.json and an ONNX Runtime library"]
    fn reads_english_only_and_stops_when_cancelled() -> Result<()> {
        let dir = std::path::PathBuf::from(std::env::var("BOUBOU_TEST_CHATTTS")?);
        let mut names = [
            "gpt_prefill.int8.onnx",
            "gpt_decode.int8.onnx",
            "decoder.int8.onnx",
            "vocos.int8.onnx",
            "tokenizer.json",
        ]
        .into_iter();
        let mut tts = Synthesizer::load(|| Ok(std::fs::read(dir.join(names.next().unwrap()))?))?;
        let error = tts
            .synthesize(&"a ".repeat(2048), "en", || false)
            .unwrap_err();
        assert!(error.is::<InvalidInput>());
        let audio = tts.synthesize("Hello, world.", "en-US", || false)?;
        let rate = SAMPLE_RATE as usize;
        assert!(audio.len() > rate / 2 && audio.len() < 10 * rate);
        assert!(audio.iter().all(|s| s.is_finite()));
        assert!(tts.synthesize("Bonjour.", "fr", || false).is_err());
        assert!(tts.synthesize("Hello.", "en", || true)?.is_empty());
        Ok(())
    }
}

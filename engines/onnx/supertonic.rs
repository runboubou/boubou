//! Supertonic 3 from Supertone/supertonic-3 at 724fb5abbf5502583fb520898d45929e62f02c0b,
//! run as the pinned `supertonic` SDK core does: a duration predictor, a text
//! encoder, a flow-matching vector estimator and a vocoder, one voice style per
//! instance, 8 denoising steps and speed 1. Constants come from that revision's
//! onnx/tts.json, which is therefore not loaded.
use crate::worker::InvalidInput;
use anyhow::{Context, Result, bail, ensure};
use ort::{
    session::Session,
    value::{
        DynValue, Tensor,
        TensorElementType::{Float32, Int64},
        TensorRef,
    },
};
use rand_distr::{Distribution, StandardNormal};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::sync::LazyLock;
use unicode_normalization::UnicodeNormalization;

/// ae.sample_rate. Output is mono f32.
pub const SAMPLE_RATE: u32 = 44_100;
/// Samples per latent frame: ae.base_chunk_size 512 × ttl.chunk_compress_factor 6.
const FRAME: usize = 3072;
/// Channels per latent frame: ttl.latent_dim 24 × ttl.chunk_compress_factor 6.
const LATENT: usize = 144;
/// SDK defaults: denoising steps and 0.3 s of silence between chunks.
const STEPS: usize = 8;
const PAUSE: usize = SAMPLE_RATE as usize * 3 / 10;
/// SDK limits in characters: per call, and per chunk with Korean shorter.
const MAX_TEXT: usize = 100_000;
const CHUNK: usize = 300;
const CHUNK_KO: usize = 120;
const STYLE_TTL: [usize; 3] = [1, 50, 256];
const STYLE_DP: [usize; 3] = [1, 8, 16];
/// The 31 trained languages, then `na` for any other.
use crate::protocol::SUPERTONIC_LANGUAGES as LANGUAGES;
/// No sentence ends after these, as in the SDK's chunker.
const ABBREVIATIONS: [&str; 19] = [
    "Mr.", "Mrs.", "Ms.", "Dr.", "Prof.", "Sr.", "Jr.", "Ph.D.", "etc.", "e.g.", "i.e.", "vs.",
    "Inc.", "Ltd.", "Co.", "Corp.", "St.", "Ave.", "Blvd.",
];
/// Text ending in none of these gets a period.
const ENDINGS: [char; 20] = [
    '.', '!', '?', ';', ':', ',', '\'', '"', ')', ']', '}', '…', '。', '」', '』', '】', '〉',
    '》', '›', '»',
];

static PARAGRAPH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n\s*\n+").expect("valid"));
static SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").expect("valid"));

use crate::graph::{Io, graph};
const TEXT: Io = ("text_ids", Int64, &[-1, -1]);
const TEXT_MASK: Io = ("text_mask", Float32, &[-1, 1, -1]);
const TTL: Io = ("style_ttl", Float32, &[-1, 50, 256]);
const EMBEDDING: Io = ("text_emb", Float32, &[-1, 256, -1]);
const DURATION: [&[Io]; 2] = [
    &[TEXT, ("style_dp", Float32, &[-1, 8, 16]), TEXT_MASK],
    &[("duration", Float32, &[-1])],
];
const ENCODER: [&[Io]; 2] = [&[TEXT, TTL, TEXT_MASK], &[EMBEDDING]];
const ESTIMATOR: [&[Io]; 2] = [
    &[
        ("noisy_latent", Float32, &[-1, 144, -1]),
        EMBEDDING,
        TTL,
        ("latent_mask", Float32, &[-1, 1, -1]),
        TEXT_MASK,
        ("current_step", Float32, &[-1]),
        ("total_step", Float32, &[-1]),
    ],
    &[("denoised_latent", Float32, &[-1, 144, -1])],
];
const VOCODER: [&[Io]; 2] = [
    &[("latent", Float32, &[-1, 144, -1])],
    &[("wav_tts", Float32, &[-1, -1])],
];

#[derive(Deserialize)]
struct Voice {
    style_ttl: Style,
    style_dp: Style,
}

#[derive(Deserialize)]
struct Style {
    dims: Vec<usize>,
    data: Value,
}

pub struct Synthesizer {
    duration: Session,
    encoder: Session,
    estimator: Session,
    vocoder: Session,
    /// Model id by Unicode scalar value, -1 where unsupported.
    indexer: Vec<i64>,
    ttl: DynValue,
    dp: DynValue,
}

impl Synthesizer {
    /// Takes onnx/duration_predictor.onnx, onnx/text_encoder.onnx,
    /// onnx/vector_estimator.onnx, onnx/vocoder.onnx, onnx/unicode_indexer.json
    /// and one voice_styles/*.json in order. Each graph's bytes are released
    /// once ONNX Runtime holds its copy.
    pub fn load(mut asset: impl FnMut() -> Result<Vec<u8>>) -> Result<Self> {
        let duration = graph("duration predictor", &asset()?, DURATION)?;
        let encoder = graph("text encoder", &asset()?, ENCODER)?;
        let estimator = graph("vector estimator", &asset()?, ESTIMATOR)?;
        let vocoder = graph("vocoder", &asset()?, VOCODER)?;
        let indexer = serde_json::from_slice(&asset()?).context("Invalid Supertonic indexer")?;
        let voice: Voice = serde_json::from_slice(&asset()?).context("Invalid Supertonic voice")?;
        let tensor = |style: &Style, dims: [usize; 3]| -> Result<DynValue> {
            Ok(Tensor::from_array((dims, values(style, dims)?))?.into_dyn())
        };
        Ok(Self {
            duration,
            encoder,
            estimator,
            vocoder,
            indexer,
            ttl: tensor(&voice.style_ttl, STYLE_TTL)?,
            dp: tensor(&voice.style_dp, STYLE_DP)?,
        })
    }

    /// Whole speech at SAMPLE_RATE, chunks joined by 0.3 s of silence. All
    /// text is checked before inference. Reject text that normalizes to nothing.
    /// Cancellation yields no samples and is checked before every graph run.
    pub fn synthesize(
        &mut self,
        text: &str,
        language: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        ensure!(
            LANGUAGES.contains(&language),
            "Unsupported Supertonic language"
        );
        ensure!(
            text.chars().count() <= MAX_TEXT,
            "Text too long for Supertonic"
        );
        let max = if language == "ko" { CHUNK_KO } else { CHUNK };
        let chunks = chunks(text, max)
            .iter()
            .filter_map(|chunk| ids(&self.indexer, chunk, language).transpose())
            .collect::<Result<Vec<_>>>()?;
        ensure!(!chunks.is_empty(), InvalidInput);
        let mut audio = Vec::new();
        for (i, ids) in chunks.iter().enumerate() {
            let Some(speech) = self.speak(ids, &cancelled)? else {
                return Ok(Vec::new());
            };
            if i > 0 {
                audio.resize(audio.len() + PAUSE, 0.0);
            }
            audio.extend(speech);
        }
        Ok(audio)
    }

    /// One chunk through the four graphs with batch size 1, so both masks are
    /// all ones. Speech ends at the predicted duration, where the latent mask
    /// of the SDK ends. None once cancelled.
    fn speak(&mut self, ids: &[i64], cancelled: &impl Fn() -> bool) -> Result<Option<Vec<f32>>> {
        let n = ids.len();
        let ones = vec![1f32; n];
        if cancelled() {
            return Ok(None);
        }
        let out = self.duration.run(ort::inputs![
            "text_ids" => TensorRef::from_array_view(([1, n], ids))?,
            "style_dp" => &self.dp,
            "text_mask" => TensorRef::from_array_view(([1, 1, n], &*ones))?,
        ])?;
        let rate = SAMPLE_RATE as f32;
        let samples = match out["duration"].try_extract_tensor::<f32>()?.1 {
            &[seconds] if seconds.is_finite() && seconds <= 600. && seconds * rate >= 1.0 => {
                (seconds * rate) as usize
            }
            _ => bail!("Unexpected Supertonic duration"),
        };
        let frames = samples.div_ceil(FRAME);

        if cancelled() {
            return Ok(None);
        }
        let mut out = self.encoder.run(ort::inputs![
            "text_ids" => TensorRef::from_array_view(([1, n], ids))?,
            "style_ttl" => &self.ttl,
            "text_mask" => TensorRef::from_array_view(([1, 1, n], &*ones))?,
        ])?;
        let embedding = out
            .remove("text_emb")
            .context("Missing Supertonic text embedding")?;

        let latent_mask = vec![1f32; frames];
        let mut latent: Vec<f32> = Distribution::<f32>::sample_iter(StandardNormal, rand::rng())
            .take(LATENT * frames)
            .collect();
        for step in 0..STEPS {
            if cancelled() {
                return Ok(None);
            }
            let out = self.estimator.run(ort::inputs![
                "noisy_latent" => TensorRef::from_array_view(([1, LATENT, frames], &*latent))?,
                "text_emb" => &embedding,
                "style_ttl" => &self.ttl,
                "latent_mask" => TensorRef::from_array_view(([1, 1, frames], &*latent_mask))?,
                "text_mask" => TensorRef::from_array_view(([1, 1, n], &*ones))?,
                "current_step" => TensorRef::from_array_view(([1usize], &[step as f32][..]))?,
                "total_step" => TensorRef::from_array_view(([1usize], &[STEPS as f32][..]))?,
            ])?;
            let (_, denoised) = out["denoised_latent"].try_extract_tensor::<f32>()?;
            ensure!(
                denoised.len() == latent.len(),
                "Unexpected Supertonic latent"
            );
            latent.copy_from_slice(denoised);
        }

        if cancelled() {
            return Ok(None);
        }
        let out = self.vocoder.run(ort::inputs![
            "latent" => TensorRef::from_array_view(([1, LATENT, frames], &*latent))?,
        ])?;
        let (_, wav) = out["wav_tts"].try_extract_tensor::<f32>()?;
        ensure!(wav.len() >= samples, "Unexpected Supertonic waveform");
        Ok(Some(wav[..samples].to_vec()))
    }
}

/// A style vector of exactly `dims`. Nesting of `data` is free, as with
/// NumPy's reshape in the SDK.
fn values(style: &Style, dims: [usize; 3]) -> Result<Vec<f32>> {
    fn flatten(value: &Value, out: &mut Vec<f32>) -> Option<()> {
        match value {
            Value::Array(items) => items.iter().try_for_each(|v| flatten(v, out)),
            v => {
                out.push(v.as_f64()? as f32);
                Some(())
            }
        }
    }
    let mut data = Vec::new();
    ensure!(
        style.dims == dims
            && flatten(&style.data, &mut data).is_some()
            && data.len() == dims.iter().product::<usize>()
            && data.iter().all(|x| x.is_finite()),
        "Incompatible Supertonic voice"
    );
    Ok(data)
}

/// Model ids for `<language>text</language>`, or None when nothing is left
/// to read. Any character without an id fails the whole request.
fn ids(indexer: &[i64], chunk: &str, language: &str) -> Result<Option<Vec<i64>>> {
    let text = normalize(chunk);
    if text.is_empty() {
        return Ok(None);
    }
    format!("<{language}>{text}</{language}>")
        .chars()
        .map(|c| indexer.get(c as usize).copied().filter(|&id| id >= 0))
        .collect::<Option<Vec<_>>>()
        .context(InvalidInput)
        .map(Some)
}

/// Replace spacing accents before NFKD turns them into combining marks.
/// Preserve diacritics that are part of words.
fn normalize(text: &str) -> String {
    let text: String = text
        .replace(['¯', '´'], " ")
        .nfkd()
        .filter_map(|c| match c {
            '\u{2600}'..='\u{27BF}'
            | '\u{1F1E6}'..='\u{1F1FF}'
            | '\u{1F300}'..='\u{1F64F}'
            | '\u{1F680}'..='\u{1FAFF}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{200D}'
            | '©'
            | '\\' => None,
            '‐' | '–' | '—' => Some('-'),
            '_' | '[' | ']' | '|' | '/' | '#' | '→' | '←' => Some(' '),
            '“' | '”' => Some('"'),
            '‘' | '’' | '`' => Some('\''),
            c => Some(c),
        })
        .collect();
    let mut text = text
        .replace('@', " at ")
        .replace("e.g.,", "for example, ")
        .replace("i.e.,", "that is, ");
    for mark in [",", ".", "!", "?", ";", ":", "'"] {
        text = text.replace(&format!(" {mark}"), mark);
    }
    let mut single = String::with_capacity(text.len());
    for c in text.chars() {
        if !(matches!(c, '"' | '\'') && single.ends_with(c)) {
            single.push(c);
        }
    }
    let mut text = single.split_whitespace().collect::<Vec<_>>().join(" ");
    if !text.is_empty() && !text.ends_with(ENDINGS) {
        text.push('.');
    }
    text
}

/// The SDK's chunks of raw text: paragraphs, then whole sentences joined while
/// they fit in `max` characters. A longer sentence, which the SDK passes
/// whole, is first cut after its last space or CJK pause within `max`.
fn chunks(text: &str, max: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    for paragraph in PARAGRAPH.split(text.trim()) {
        let mut chunk = String::new();
        for piece in sentences(paragraph.trim()).flat_map(|s| crate::speech::pieces(s, max)) {
            if !chunk.is_empty() && chunk.chars().count() + piece.chars().count() + 1 > max {
                chunks.push(std::mem::take(&mut chunk));
            }
            if !chunk.is_empty() {
                chunk.push(' ');
            }
            chunk.push_str(piece);
        }
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
    }
    chunks
}

/// Splits at whitespace after . ! or ? unless an abbreviation or a single
/// capital initial such as "J." precedes it.
fn sentences(paragraph: &str) -> impl Iterator<Item = &str> {
    let mut start = 0;
    let mut sentences = Vec::new();
    for space in SPACE.find_iter(paragraph) {
        let before = &paragraph[..space.start()];
        let mut tail = before.chars().rev();
        let initial = matches!((tail.next(), tail.next()), (Some('.'), Some('A'..='Z')))
            && !tail.next().is_some_and(|c| c.is_alphanumeric() || c == '_');
        if before.ends_with(['.', '!', '?'])
            && !initial
            && !ABBREVIATIONS.iter().any(|&a| before.ends_with(a))
        {
            sentences.push(&paragraph[start..space.start()]);
            start = space.end();
        }
    }
    sentences.push(&paragraph[start..]);
    sentences.into_iter().filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_follows_the_sdk() {
        for (raw, clean) in [
            ("Hello  world", "Hello world."),
            ("well‑known ¯ ´", "well-known."),
            ("“Hi” — e.g., see…", "\"Hi\" - for example, see..."),
            ("I ❤️ cats 😺 #1 a/b_c", "I cats 1 a b c."),
            ("Wait , what ?", "Wait, what?"),
            ("He said \"\"hi\"\"", "He said \"hi\""),
            ("me@home", "me at home."),
            ("Café ﬁne", "Cafe\u{301} fine."),
            ("😺 © \\", ""),
        ] {
            assert_eq!(normalize(raw), clean, "{raw}");
        }
    }

    #[test]
    fn chunks_keep_paragraphs_sentences_and_abbreviations_whole() {
        let text = "Dr. Smith arrived. He sat down! Was it J. Doe? Yes.";
        assert_eq!(
            chunks(text, 30),
            ["Dr. Smith arrived.", "He sat down! Was it J. Doe?", "Yes."]
        );
        assert_eq!(chunks(text, 300), [text]);
        assert_eq!(chunks("One.\n \n\nTwo.", 300), ["One.", "Two."]);
        assert!(chunks(" \n\n ", 300).is_empty());
    }

    #[test]
    fn long_sentences_are_cut_at_a_pause_or_at_the_limit() {
        assert_eq!(chunks("aaaa bbbb cccc", 10), ["aaaa bbbb", "cccc"]);
        assert_eq!(
            chunks("あいう。えおか。きく", 5),
            ["あいう。", "えおか。", "きく"]
        );
        assert_eq!(chunks("abcdefghijkl", 5), ["abcde", "fghij", "kl"]);
    }

    #[test]
    fn ids_wrap_the_language_and_reject_unreadable_text() -> Result<()> {
        let ascii: Vec<i64> = (0..128).collect();
        let expected = "<en>Hi.</en>".chars().map(|c| c as i64).collect::<Vec<_>>();
        assert_eq!(ids(&ascii, "Hi", "en")?, Some(expected));
        assert_eq!(ids(&ascii, " 😺 ", "en")?, None);
        // NFKD leaves a combining accent the indexer lacks.
        assert!(ids(&ascii, "Café", "en").is_err());
        let mut gap = ascii.clone();
        gap['x' as usize] = -1;
        assert!(ids(&gap, "box", "en").is_err());
        Ok(())
    }

    #[test]
    fn voices_need_exact_dimensions_and_finite_values() {
        let style = |json: &str| serde_json::from_str::<Style>(json).unwrap();
        let nested = format!(
            r#"{{"dims":[1,8,16],"data":[{}]}}"#,
            vec![format!("[{}]", vec!["0.5"; 16].join(",")); 8].join(",")
        );
        assert_eq!(values(&style(&nested), STYLE_DP).unwrap(), vec![0.5; 128]);
        let flat = format!(
            r#"{{"dims":[1,8,16],"data":[{}]}}"#,
            vec!["1"; 128].join(",")
        );
        assert!(values(&style(&flat), STYLE_DP).is_ok());
        assert!(values(&style(&flat), STYLE_TTL).is_err());
        let short = format!(
            r#"{{"dims":[1,8,16],"data":[{}]}}"#,
            vec!["1"; 127].join(",")
        );
        assert!(values(&style(&short), STYLE_DP).is_err());
        assert!(values(&style(r#"{"dims":[1,8,16],"data":["x"]}"#), STYLE_DP).is_err());
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_SUPERTONIC with the pinned Supertonic 3 files and an ONNX Runtime library"]
    fn graphs_are_checked_and_speech_ends_at_the_predicted_length() -> Result<()> {
        let dir = std::path::PathBuf::from(std::env::var("BOUBOU_TEST_SUPERTONIC")?);
        let load = |names: [&str; 6]| {
            let mut names = names.into_iter();
            Synthesizer::load(|| Ok(std::fs::read(dir.join(names.next().unwrap()))?))
        };
        let files = [
            "onnx/duration_predictor.onnx",
            "onnx/text_encoder.onnx",
            "onnx/vector_estimator.onnx",
            "onnx/vocoder.onnx",
            "onnx/unicode_indexer.json",
            "voice_styles/M1.json",
        ];
        let mut swapped = files;
        swapped.swap(0, 1);
        assert!(load(swapped).is_err());
        let mut synthesizer = load(files)?;
        assert!(synthesizer.synthesize("Hello.", "zh", || false).is_err());
        assert!(synthesizer.synthesize("Hello.", "en", || true)?.is_empty());
        for input in [" 😺 ", "Hello 𐍈"] {
            let error = synthesizer.synthesize(input, "en", || false).unwrap_err();
            assert!(error.is::<InvalidInput>());
        }
        let one = synthesizer.synthesize("Hello there.", "en", || false)?;
        let rate = SAMPLE_RATE as usize;
        assert!((rate / 4..10 * rate).contains(&one.len()));
        // Durations are deterministic, so equal chunks have equal lengths.
        let two = synthesizer.synthesize("Hello there.\n\nHello there.", "en", || false)?;
        assert_eq!(two.len(), 2 * one.len() + PAUSE);
        Ok(())
    }
}

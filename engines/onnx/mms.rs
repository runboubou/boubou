//! MMS English speech (facebook/mms-tts-eng) through the Xenova/mms-tts-eng
//! ONNX export. The VITS graph reads lowercase letters, space, `'`, `-`, `_`
//! and the digits 0 to 6, each followed by id 0. MMS training text had no other
//! punctuation, so numbers and symbols are spoken as words and punctuation
//! becomes silence between separate runs. Text it cannot read is rejected.
use crate::worker::InvalidInput;
use anyhow::{Result, bail, ensure};
use ort::{
    session::Session,
    value::TensorElementType::{Float32, Int64},
    value::TensorRef,
};
use regex::Regex;
use std::{collections::HashMap, sync::LazyLock};

/// `sampling_rate` in the export's config.json. Samples are mono f32.
pub const SAMPLE_RATE: u32 = 16_000;
/// Id 0 is both the blank between symbols and the letter k, as the upstream
/// tokenizer encodes it.
const BLANK: i64 = 0;
/// Characters per run, about 20 s of speech. Relative attention sets no length
/// limit, but its memory grows with the square of the length and cancellation
/// is checked between runs. The tokenizer declares 4096 ids (2047 characters).
const MAX_CHARS: usize = 300;
/// Silence after sentence and clause punctuation, in samples.
const SENTENCE_PAUSE: usize = SAMPLE_RATE as usize * 3 / 10;
const CLAUSE_PAUSE: usize = SAMPLE_RATE as usize * 3 / 20;

static PUNCTUATION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\p{P}$").unwrap());

pub struct Synthesizer {
    session: Session,
    vocab: HashMap<char, i64>,
}

impl Synthesizer {
    /// Takes `onnx/model.onnx` (fp32) and `vocab.json` from Xenova/mms-tts-eng
    /// in that order. The pinned tokenizer_config.json sets add_blank and no
    /// phonemizer or uroman, which this module implements. The graph bytes are
    /// released once ONNX Runtime holds its copy.
    pub fn load(mut asset: impl FnMut() -> Result<Vec<u8>>) -> Result<Self> {
        let session = crate::graph::graph(
            "MMS",
            &asset()?,
            [
                &[
                    ("input_ids", Int64, &[-1, -1]),
                    ("attention_mask", Int64, &[-1, -1]),
                ],
                &[("waveform", Float32, &[-1, -1])],
            ],
        )?;
        let vocab = vocabulary(&asset()?)?;
        Ok(Self { session, vocab })
    }

    /// Reads English text ("en", "eng" or a regional tag such as "en-US") as
    /// mono samples at SAMPLE_RATE. Reject text without words.
    /// Cancellation is checked between runs and yields no samples.
    pub fn synthesize(
        &mut self,
        text: &str,
        language: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        let primary = language.split(['-', '_']).next().unwrap_or_default();
        ensure!(
            primary.eq_ignore_ascii_case("en") || primary.eq_ignore_ascii_case("eng"),
            "MMS English cannot read language {language:?}"
        );
        let mut samples = Vec::new();
        for (chunk, pause) in chunks(text, &self.vocab)? {
            if cancelled() {
                return Ok(Vec::new());
            }
            let ids = ids(&chunk, &self.vocab);
            let mask = vec![1i64; ids.len()];
            let out = self.session.run(ort::inputs![
                "input_ids" => TensorRef::from_array_view(([1, ids.len()], &*ids))?,
                "attention_mask" => TensorRef::from_array_view(([1, mask.len()], &*mask))?,
            ])?;
            samples.extend_from_slice(out["waveform"].try_extract_tensor::<f32>()?.1);
            samples.resize(samples.len() + pause, 0.0);
        }
        Ok(samples)
    }
}

/// `vocab.json` maps each symbol to its embedding row.
fn vocabulary(json: &[u8]) -> Result<HashMap<char, i64>> {
    let mut vocab = HashMap::new();
    for (symbol, id) in serde_json::from_slice::<HashMap<String, i64>>(json)? {
        let mut chars = symbol.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else {
            bail!("Invalid MMS vocabulary");
        };
        vocab.insert(c, id);
    }
    // Every symbol the front end writes needs a row.
    ensure!(
        "abcdefghijklmnopqrstuvwxyz -"
            .chars()
            .all(|c| vocab.contains_key(&c)),
        "Incompatible MMS vocabulary"
    );
    Ok(vocab)
}

/// A blank, then each symbol followed by a blank.
fn ids(chunk: &str, vocab: &HashMap<char, i64>) -> Vec<i64> {
    std::iter::once(BLANK)
        .chain(chunk.chars().flat_map(|c| [vocab[&c], BLANK]))
        .collect()
}

/// Model-ready chunks, each with the silence that follows it.
fn chunks(text: &str, vocab: &HashMap<char, i64>) -> Result<Vec<(String, usize)>> {
    let text = crate::english_normalization::normalize(text);
    let chars: Vec<char> = text.chars().collect();
    let letter = |i: usize| chars.get(i).is_some_and(char::is_ascii_lowercase);
    let (mut chunks, mut phrase) = (Vec::new(), String::new());
    for (i, &c) in chars.iter().enumerate() {
        let pause = match c {
            '.' | '!' | '?' | '\n' => SENTENCE_PAUSE,
            ',' | ';' | ':' | '–' | '—' | '(' | ')' => CLAUSE_PAUSE,
            '-' => {
                // Joins compound words. Elsewhere it only separates words.
                let joins = i > 0 && letter(i - 1) && letter(i + 1);
                phrase.push(if joins { '-' } else { ' ' });
                continue;
            }
            c if vocab.contains_key(&c) => {
                phrase.push(c);
                continue;
            }
            c => {
                if c.is_whitespace() || PUNCTUATION.is_match(c.encode_utf8(&mut [0; 4])) {
                    phrase.push(' ');
                } else {
                    bail!(InvalidInput);
                }
                continue;
            }
        };
        close(&mut chunks, &mut phrase, pause)?;
    }
    close(&mut chunks, &mut phrase, 0)?;
    ensure!(!chunks.is_empty(), InvalidInput);
    Ok(chunks)
}

/// Packs a phrase's words into chunks of at most MAX_CHARS. The latest chunk
/// takes the pause, so repeated punctuation yields one pause.
fn close(chunks: &mut Vec<(String, usize)>, phrase: &mut String, pause: usize) -> Result<()> {
    let start = chunks.len();
    for word in phrase.split_whitespace() {
        ensure!(word.len() <= MAX_CHARS, InvalidInput);
        let open = chunks.len() > start;
        let last = chunks.last_mut();
        match last.filter(|(chunk, _)| open && chunk.len() + 1 + word.len() <= MAX_CHARS) {
            Some((chunk, _)) => {
                chunk.push(' ');
                chunk.push_str(word);
            }
            None => chunks.push((word.to_owned(), 0)),
        }
    }
    if let Some(last) = chunks.last_mut() {
        last.1 = last.1.max(pause);
    }
    phrase.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vocab() -> HashMap<char, i64> {
        // Ids 0 to 37 of the pinned tokenizer.json, in order.
        let symbols = "k'zyudhesw–3cp-1jmi flo0bra42n_xvtq56g".chars().enumerate();
        let json: HashMap<String, usize> = symbols.map(|(i, c)| (c.to_string(), i)).collect();
        vocabulary(&serde_json::to_vec(&json).unwrap()).unwrap()
    }

    fn texts(text: &str) -> Vec<(String, usize)> {
        chunks(text, &vocab()).unwrap()
    }

    #[test]
    fn punctuation_separates_words_and_becomes_pauses() {
        let expected = [
            ("hello", CLAUSE_PAUSE),
            ("world", SENTENCE_PAUSE),
            ("isn't it well-known", SENTENCE_PAUSE),
            ("cafe naive", 0),
        ];
        let expected = expected.map(|(t, p)| (t.to_owned(), p));
        assert_eq!(
            texts("Hello,world! Isn’t it “well-known”... Café NAÏVE"),
            expected
        );
        assert_eq!(ids("ok", &vocab()), [BLANK, 22, BLANK, 0, BLANK]);
    }

    #[test]
    fn numbers_and_symbols_are_spoken() {
        let text =
            "-7 is the 21st 12th 90th 100th of 1,234,567 at 3.05 for $1 or €2 or 007 5-10 50%";
        let spoken = "minus seven is the twenty first twelfth ninetieth one hundredth of one million \
            two hundred thirty four thousand five hundred sixty seven at three point zero five \
            for one dollar or two euros or zero zero seven five ten fifty percent";
        assert_eq!(texts(text), [(spoken.to_owned(), 0)]);
    }

    #[test]
    fn long_text_is_chunked_without_losing_words() {
        let text = "seventy seven ".repeat(60);
        let chunks = texts(&text);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|(c, p)| c.len() <= MAX_CHARS && *p == 0));
        let words: Vec<_> = chunks.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(words.join(" "), text.trim());
    }

    #[test]
    fn unreadable_text_is_rejected() {
        let long = "a".repeat(MAX_CHARS + 1);
        for text in ["你好", "smile 🙂", "x < y", "...!?", long.as_str()] {
            let error = chunks(text, &vocab()).unwrap_err();
            assert!(error.is::<InvalidInput>(), "{text}");
        }
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_MMS with the Xenova/mms-tts-eng files and an ONNX Runtime library"]
    fn reads_english_only_and_stops_when_cancelled() -> Result<()> {
        let dir = std::path::PathBuf::from(std::env::var("BOUBOU_TEST_MMS")?);
        let mut names = ["onnx/model.onnx", "vocab.json"].into_iter();
        let mut tts = Synthesizer::load(|| Ok(std::fs::read(dir.join(names.next().unwrap()))?))?;
        let audio = tts.synthesize("Hello, world.", "en-US", || false)?;
        assert!(audio.len() > SAMPLE_RATE as usize / 2 && audio.iter().all(|s| s.is_finite()));
        assert!(tts.synthesize("Bonjour.", "fr", || false).is_err());
        assert!(tts.synthesize("Hello.", "en", || true)?.is_empty());
        Ok(())
    }
}

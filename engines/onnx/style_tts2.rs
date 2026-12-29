//! KittenTTS ONNX graphs (nano 0.1, 0.2, 0.8 fp32 and int8, micro 0.8, mini
//! 0.1 and 0.8) and onnx-community Kokoro-82M v1.0 on ONNX Runtime's default
//! CPU provider. Each is one StyleTTS 2 graph: `input_ids` [1, n] i64,
//! `style` [1, 256] f32 and `speed` [1] f32 in, 24 kHz mono `waveform` out.
//!
//! The two families differ in their data contracts:
//! - Kitten maps symbols with its reference table, frames ids as
//!   `0 … 10 0`, picks the style row by the chunk's character count (0.1 and
//!   0.2 have one row, 0.8 has 400), scales speed by the config's per-voice
//!   prior and returns a [n] waveform. English only.
//! - Kokoro maps symbols with its `tokenizer.json` vocabulary, frames ids as
//!   `0 … 0`, picks the style row by the id count within its 512-id context
//!   and returns a [1, n] waveform whole.
use crate::worker::InvalidInput;
use anyhow::{Context, Result, bail, ensure};
use kokoro_micro::{Lang, g2p};
use ndarray_npy::ReadNpyExt;
use ort::{
    session::Session,
    value::{
        TensorElementType::{Float32, Int64},
        TensorRef,
    },
};
use regex::Regex;
use serde_json::Value;
use std::{collections::HashMap, io::Cursor, sync::LazyLock};
use unicode_normalization::{UnicodeNormalization, char::decompose_canonical};

pub const SAMPLE_RATE: u32 = 24_000;
const STYLE: usize = 256;
/// The Kitten reference splits text into chunks of at most 400 characters.
const KITTEN_CHARS: usize = 400;
/// Kitten closes every chunk with `…` and the pad.
const KITTEN_END: [i64; 2] = [10, 0];
// Both families have 512 learned positions, including leading and trailing ids.
const POSITIONS: usize = 512;
/// The StyleTTS 2 symbols in id order, as Kitten's reference lists them. A
/// repeated symbol keeps its last id, as in the reference's dict.
const KITTEN_SYMBOLS: &str = concat!(
    "$;:,.!?¡¿—…\"«»\"\" ",
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
    "ɑɐɒæɓʙβɔɕçɗɖðʤəɘɚɛɜɝɞɟʄɡɠɢʛɦɧħɥʜɨɪʝɭɬɫɮʟɱɯɰŋɳɲɴøɵɸθœɶʘɹɺɾɻʀʁɽʂʃʈʧʉʊʋⱱʌɣɤʍχʎʏʑʐʒʔʡʕʢǀǁǂǃ",
    "ˈˌːˑʼʴʰʱʲʷˠˤ˞↓↑→↗↘'\u{329}'ᵻ",
);

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}
static SENTENCE: LazyLock<Regex> = LazyLock::new(|| re(r"[.!?।]+(\s+|$)"));
static CLAUSE: LazyLock<Regex> = LazyLock::new(|| re(r"[,;:—…]\s+"));
static SPACE: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));
/// eSpeak's language-switch flags such as `(en)`.
static SWITCH: LazyLock<Regex> = LazyLock::new(|| re(r"\([a-z]{2,3}(?:-[a-z]{2,3})?\)"));
/// Python's `\w+|[^\w\s]`, whose `\w` excludes combining marks.
static WORD: LazyLock<Regex> = LazyLock::new(|| re(r"[\w&&\P{M}]+|\p{M}|[^\w\s]"));
/// Closing punctuation joins the word before it, opening the word after.
static BIND: LazyLock<Regex> = LazyLock::new(|| re(r"\s+([.,!?;:…”)])|([(“])\s+"));
static DIACRITIC: LazyLock<Regex> = LazyLock::new(|| re(r"[\p{P}\p{S}\p{M}\p{Lm}]"));

#[derive(Clone, Copy, Debug, PartialEq)]
enum Family {
    Kitten,
    Kokoro,
}

// A separate worker owns each loaded graph. Use a virtual root which can
// never name files on the host if the language tables are incomplete.
const ROOT: &str = "\0espeak";

enum Phonemes {
    Espeak(&'static str, Box<espeak_ng::EspeakNg>),
    Kokoro(Lang),
}

fn espeak(
    code: &str,
    names: &[&str],
    mut asset: impl FnMut() -> Result<Vec<u8>>,
) -> Result<Box<espeak_ng::EspeakNg>> {
    let dir = std::path::Path::new(ROOT);
    for name in ["phondata", "phonindex", "phontab", "intonations"]
        .iter()
        .chain(names)
    {
        espeak_ng::vfs::add_file(dir.join(name), asset()?);
    }
    Ok(Box::new(espeak_ng::EspeakNg::with_data_dir(code, dir)?))
}

pub struct Synthesizer {
    phonemes: Phonemes,
    family: Family,
    session: Session,
    vocab: HashMap<char, i64>,
    /// Row-major [rows, STYLE].
    styles: Vec<f32>,
    speed: f32,
}

impl Synthesizer {
    /// Takes the graph, `config.json` and `voices.npz` in order. `voice` is
    /// an npz key such as `expr-voice-5-m` or an alias from the config.
    pub fn kitten(mut asset: impl FnMut() -> Result<Vec<u8>>, voice: &str) -> Result<Self> {
        let session = graph(&asset()?, &[-1])?;
        let config: Value = serde_json::from_slice(&asset()?)?;
        ensure!(
            matches!(config["type"].as_str(), Some("ONNX1" | "ONNX2")),
            "Unsupported Kitten config"
        );
        let id = config["voice_aliases"]
            .get(voice)
            .and_then(Value::as_str)
            .unwrap_or(voice);
        let speed = config["speed_priors"]
            .get(id)
            .map_or(Some(1.0), Value::as_f64)
            .context("Invalid Kitten speed prior")? as f32;
        let mut voices = zip::ZipArchive::new(Cursor::new(asset()?))?;
        let entry = voices
            .by_name(&format!("{id}.npy"))
            .with_context(|| format!("Unknown Kitten voice {voice}"))?;
        let styles = ndarray::Array2::<f32>::read_npy(entry)?;
        ensure!(
            styles.nrows() > 0
                && styles.ncols() == STYLE
                && styles.is_standard_layout()
                && styles.iter().all(|v| v.is_finite())
                && speed.is_finite()
                && speed > 0.,
            "Incompatible Kitten voice"
        );
        let en = espeak(
            "en-us",
            &["en_dict", "lang/gmw/en", "lang/gmw/en-US"],
            asset,
        )?;
        Ok(Self {
            phonemes: Phonemes::Espeak("en", en),
            family: Family::Kitten,
            session,
            vocab: KITTEN_SYMBOLS.chars().zip(0..).collect(),
            styles: styles.into_raw_vec_and_offset().0,
            speed,
        })
    }

    /// Takes the graph, tokenizer, Hindi eSpeak tables for Hindi speakers
    /// and the chosen speaker's style in that order.
    pub fn kokoro(mut asset: impl FnMut() -> Result<Vec<u8>>, speaker: &str) -> Result<Self> {
        let language = Lang::from_voice(speaker).context("Unknown Kokoro voice language")?;
        let session = graph(&asset()?, &[1, -1])?;
        let vocab = kokoro_vocab(&asset()?)?;
        let phonemes = if language == Lang::Hindi {
            // Keep vowel length, stress and the matra after a nukta (ज़ा).
            Phonemes::Espeak("hi", espeak("hi", &["hi_dict", "lang/inc/hi"], &mut asset)?)
        } else {
            Phonemes::Kokoro(language)
        };
        let voice = asset()?;
        ensure!(
            !voice.is_empty() && voice.len() % (4 * STYLE) == 0,
            "Incompatible Kokoro voice"
        );
        Ok(Self {
            phonemes,
            family: Family::Kokoro,
            session,
            vocab,
            styles: voice
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(f32::from_le_bytes)
                .collect(),
            speed: 1.0,
        })
    }

    /// 24 kHz mono samples. Sentences, and pauses within sentences too long
    /// for the graph, are synthesized separately. Cancellation is checked
    /// before each one and returns no audio. It is not an error.
    pub fn synthesize(
        &mut self,
        text: &str,
        language: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        let code = match &self.phonemes {
            Phonemes::Espeak(code, _) => *code,
            Phonemes::Kokoro(lang) => match lang {
                Lang::AmericanEnglish | Lang::BritishEnglish => "en",
                Lang::French => "fr",
                Lang::Spanish => "es",
                Lang::Hindi => "hi",
                Lang::Italian => "it",
                Lang::Japanese => "ja",
                Lang::BrazilianPortuguese => "pt",
                Lang::Mandarin => "zh",
            },
        };
        ensure!(language == code, "Wrong voice language");
        let mut pieces = Vec::new();
        for sentence in sentences(text) {
            self.plan(sentence, &mut pieces)?;
        }
        ensure!(!pieces.is_empty(), InvalidInput);
        let mut audio = Vec::new();
        for (ids, row) in pieces {
            if cancelled() {
                return Ok(Vec::new());
            }
            let out = self.session.run(ort::inputs![
                "input_ids" => TensorRef::from_array_view(([1, ids.len()], &*ids))?,
                "style" => TensorRef::from_array_view(([1, STYLE], &self.styles[row * STYLE..][..STYLE]))?,
                "speed" => TensorRef::from_array_view(([1usize], &[self.speed][..]))?,
            ])?;
            let (_, wave) = out["waveform"].try_extract_tensor::<f32>()?;
            // A fixed 5,000-sample cut removes voiced endings in early Kitten checkpoints.
            audio.extend_from_slice(crate::audible(wave, SAMPLE_RATE)?);
        }
        Ok(audio)
    }

    /// Adds framed ids and a style row for `text`. Text the graph cannot take
    /// at once is halved at the pause nearest its middle. A single word that
    /// cannot fit is an error, never truncated.
    fn plan(&self, text: &str, pieces: &mut Vec<(Vec<i64>, usize)>) -> Result<()> {
        let kitten = self.family == Family::Kitten;
        // The Kitten reference ends every chunk with a pause.
        let text = if kitten && !text.ends_with(['.', '!', '?', ',', ';', ':']) {
            format!("{text},")
        } else {
            text.to_owned()
        };
        let chars = text.chars().count();
        let rows = self.styles.len() / STYLE;
        if !kitten || chars <= KITTEN_CHARS {
            let phones = match &self.phonemes {
                Phonemes::Espeak(_, engine) => SWITCH
                    .replace_all(&engine.text_to_phonemes_phonemizer(&text)?, "")
                    .into_owned(),
                Phonemes::Kokoro(lang) => {
                    g2p::phonemize(&text, *lang).map_err(anyhow::Error::msg)?
                }
            };
            let ids = encode(&self.vocab, self.family, &phones)?;
            let (row, end): (usize, &[i64]) = if kitten {
                (chars.min(rows - 1), &KITTEN_END)
            } else {
                (ids.len(), &[0])
            };
            if row < rows && 1 + ids.len() + end.len() <= POSITIONS {
                if !ids.is_empty() && (!kitten || phones.contains(char::is_alphanumeric)) {
                    pieces.push(([&[0][..], &ids[..], end].concat(), row));
                } else {
                    ensure!(!text.contains(char::is_alphanumeric), InvalidInput);
                }
                return Ok(());
            }
        }
        let (first, rest) = halve(&text).context(InvalidInput)?;
        self.plan(first, pieces)?;
        self.plan(rest, pieces)
    }
}

fn graph(bytes: &[u8], waveform: &'static [i64]) -> Result<Session> {
    crate::graph::graph(
        "StyleTTS",
        bytes,
        [
            &[
                ("input_ids", Int64, &[1, -1]),
                ("style", Float32, &[1, STYLE as i64]),
                ("speed", Float32, &[1]),
            ],
            &[("waveform", Float32, waveform)],
        ],
    )
}

fn kokoro_vocab(json: &[u8]) -> Result<HashMap<char, i64>> {
    let tokenizer: Value = serde_json::from_slice(json)?;
    let vocab = tokenizer["model"]["vocab"]
        .as_object()
        .context("Missing Kokoro vocabulary")?
        .iter()
        .map(|(symbol, id)| {
            let mut chars = symbol.chars();
            match (chars.next(), chars.next(), id.as_i64()) {
                (Some(c), None, Some(id)) => Ok((c, id)),
                _ => bail!("Invalid Kokoro symbol {symbol:?}"),
            }
        })
        .collect::<Result<HashMap<_, _>>>()?;
    ensure!(
        vocab.get(&'$') == Some(&0),
        "Incompatible Kokoro vocabulary"
    );
    Ok(vocab)
}

/// Split unknown symbols into canonical parts. Punctuation and unsupported
/// marks may be absent from a vocabulary. Never drop a letter or digit.
fn encode(vocab: &HashMap<char, i64>, family: Family, ipa: &str) -> Result<Vec<i64>> {
    let mut clean = String::new();
    for c in ipa.nfc() {
        if c.is_whitespace() || vocab.contains_key(&c) {
            clean.push(c);
            continue;
        }
        let mut supported = true;
        decompose_canonical(c, |p| {
            if vocab.contains_key(&p) {
                clean.push(p);
            } else if !DIACRITIC.is_match(p.encode_utf8(&mut [0; 4])) {
                supported = false;
            }
        });
        ensure!(supported, InvalidInput);
    }
    let text = match family {
        Family::Kitten => WORD
            .find_iter(&clean)
            .map(|m| m.as_str())
            .collect::<Vec<_>>()
            .join(" "),
        Family::Kokoro => {
            let words = clean.split_whitespace().collect::<Vec<_>>().join(" ");
            BIND.replace_all(&words, "$1$2").into_owned()
        }
    };
    // Every character is now a vocabulary symbol or a space, which both have.
    text.chars()
        .map(|c| vocab.get(&c).copied().context("Missing space symbol"))
        .collect()
}

/// Sentences end in `.`, `!`, `?` or `।` before whitespace, so decimals stay whole.
fn sentences(text: &str) -> Vec<&str> {
    let mut start = 0;
    let mut out = Vec::new();
    for m in SENTENCE.find_iter(text) {
        out.push(&text[start..m.end()]);
        start = m.end();
    }
    out.push(&text[start..]);
    out.into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

/// Splits trimmed text after the clause pause nearest its middle, or else at
/// the nearest space.
fn halve(text: &str) -> Option<(&str, &str)> {
    let middle = text.len() / 2;
    let nearest = |pause: &Regex| {
        pause
            .find_iter(text)
            .map(|m| m.end())
            .min_by_key(|end| end.abs_diff(middle))
    };
    let end = nearest(&CLAUSE).or_else(|| nearest(&SPACE)).or_else(|| {
        // Chinese and Japanese do not require spaces at word boundaries.
        text.char_indices()
            .filter(|(i, c)| *i > 0 && matches!(*c,'\u{3040}'..='\u{30ff}'|'\u{3400}'..='\u{9fff}'))
            .min_by_key(|(i, _)| i.abs_diff(middle))
            .map(|(i, _)| i)
    })?;
    Some((text[..end].trim_end(), &text[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, fs, path::Path, path::PathBuf};

    #[test]
    fn kitten_ids_follow_the_reference_table_and_word_split() -> Result<()> {
        let vocab: HashMap<char, i64> = KITTEN_SYMBOLS.chars().zip(0..).collect();
        // Ids shared with Kokoro's published vocabulary pin the table's order.
        let ids = ['$', '…', ' ', 'a', 'ɑ', 'ɹ', 'ʧ', 'ˈ', 'ᵻ'].map(|c| vocab[&c]);
        assert_eq!(ids, [0, 10, 16, 43, 69, 123, 133, 156, 177]);
        assert_eq!((vocab[&'"'], vocab[&'\'']), (15, 176));
        // Punctuation and a syllabic mark become words of their own.
        assert_eq!(
            encode(&vocab, Family::Kitten, "bˈʌʔn\u{329},  ok!")?,
            [44, 156, 138, 148, 56, 16, 175, 16, 3, 16, 57, 53, 16, 5]
        );
        assert!(encode(&vocab, Family::Kitten, "5").is_err());
        Ok(())
    }

    #[test]
    fn kokoro_ids_match_the_model_card_and_refuse_unphonemized_text() -> Result<()> {
        let vocab = kokoro_vocab(
            r#"{"model": {"vocab": {"$": 0, "?": 6, " ": 16, "\u0303": 17, "a": 43, "d": 46,
            "e": 47, "h": 50, "k": 53, "n": 56, "o": 57, "s": 61, "t": 62, "ɪ": 102, "ʊ": 135,
            "ˈ": 156, "ˌ": 157}}}"#
                .as_bytes(),
        )?;
        // "How could I know? It's" from the model card's token example.
        assert_eq!(
            encode(&vocab, Family::Kokoro, "hˌaʊ kʊd aɪ nˈoʊ ? ɪts")?,
            [
                50, 157, 43, 135, 16, 53, 135, 46, 16, 43, 102, 16, 56, 156, 57, 135, 6, 16, 102,
                62, 61
            ]
        );
        // ẽ splits into e and its tilde. A parenthetical is speech.
        assert_eq!(
            encode(&vocab, Family::Kokoro, "¿ (h\u{1ebd}) ?")?,
            [50, 47, 17, 6]
        );
        for symbol in ["5", "hˌaʊ XYZ", "ɦ", "क", "\u{200b}", "\0"] {
            let error = encode(&vocab, Family::Kokoro, symbol).unwrap_err();
            assert!(error.is::<InvalidInput>());
        }
        Ok(())
    }

    #[test]
    fn text_is_cut_at_sentence_ends_and_the_pause_nearest_the_middle() {
        assert_eq!(
            sentences("It costs 3.5 dollars. Really?!  Yes"),
            ["It costs 3.5 dollars.", "Really?!", "Yes"]
        );
        assert_eq!(
            halve("one two, three four five six"),
            Some(("one two,", "three four five six"))
        );
        assert_eq!(halve("one two three four"), Some(("one two", "three four")));
        assert_eq!(halve("unbreakable"), None);
    }

    fn assets<'a>(dir: &Path, names: [&'a str; 3]) -> impl FnMut() -> Result<Vec<u8>> + 'a {
        let (dir, mut names) = (dir.to_owned(), names.into_iter());
        move || Ok(fs::read(dir.join(names.next().context("No more assets")?))?)
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_KOKORO, BOUBOU_TEST_DICT with Hindi and ONNX Runtime"]
    fn hindi_preserves_stress_length_and_the_vowel_after_a_nukta() -> Result<()> {
        let dir = PathBuf::from(env::var("BOUBOU_TEST_KOKORO")?);
        let tables = PathBuf::from(env::var("BOUBOU_TEST_DICT")?);
        let mut files = [
            dir.join("onnx/model.onnx"),
            dir.join("tokenizer.json"),
            tables.join("phondata"),
            tables.join("phonindex"),
            tables.join("phontab"),
            tables.join("intonations"),
            tables.join("hi_dict"),
            tables.join("lang/inc/hi"),
            dir.join("voices/hf_alpha.bin"),
        ]
        .into_iter();
        let tts = Synthesizer::kokoro(|| Ok(fs::read(files.next().unwrap())?), "hf_alpha")?;
        let mut chunks = Vec::new();
        tts.plan("नीला दरवाज़ा खुला है।", &mut chunks)?;
        // Misaki EspeakG2P("hi") with the same eSpeak tables.
        let ids = encode(
            &tts.vocab,
            Family::Kokoro,
            "nˈiːlaː dˌəɾʋˈaːzaː kʰˈʊlaː hɛː",
        )?;
        assert_eq!(chunks, [([&[0][..], &ids, &[0]].concat(), ids.len())]);
        Ok(())
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_KITTEN and BOUBOU_TEST_KOKORO, BOUBOU_TEST_DICT and ONNX Runtime"]
    fn pinned_models_speak_and_refuse_mismatches() -> Result<()> {
        let dir = PathBuf::from(env::var("BOUBOU_TEST_KITTEN")?);
        let config: Value = serde_json::from_slice(&fs::read(dir.join("config.json"))?)?;
        let graph = config["model_file"]
            .as_str()
            .context("Missing model_file")?;
        let tables = PathBuf::from(env::var("BOUBOU_TEST_DICT")?);
        let kitten = |voice| {
            let mut files = assets(&dir, [graph, "config.json", "voices.npz"]);
            let mut names = [
                "phondata",
                "phonindex",
                "phontab",
                "intonations",
                "en_dict",
                "lang/gmw/en",
                "lang/gmw/en-US",
            ]
            .into_iter();
            Synthesizer::kitten(
                || {
                    files().or_else(|_| {
                        Ok(fs::read(
                            tables.join(names.next().context("No more tables")?),
                        )?)
                    })
                },
                voice,
            )
        };
        assert!(kitten("nobody").is_err());
        let mut tts = kitten("expr-voice-5-m")?;
        let error = tts.synthesize("...!?", "en", || false).unwrap_err();
        assert!(error.is::<InvalidInput>());
        let mut groups = Vec::new();
        tts.plan(&"7777 ".repeat(40), &mut groups)?;
        assert!(groups.len() > 1 && groups.iter().all(|(ids, _)| ids.len() <= POSITIONS));
        assert!(tts.synthesize("Hello.", "fr", || false).is_err());
        assert!(
            !tts.synthesize("Hello, world. This is a test.", "en", || false)?
                .is_empty()
        );
        assert!(tts.synthesize("Hello.", "en", || true)?.is_empty());

        let dir = PathBuf::from(env::var("BOUBOU_TEST_KOKORO")?);
        let files = ["onnx/model.onnx", "tokenizer.json", "voices/af_heart.bin"];
        assert!(Synthesizer::kitten(assets(&dir, files), "af_heart").is_err());
        let mut tts = Synthesizer::kokoro(assets(&dir, files), "af_heart")?;
        let error = tts.synthesize("🙂", "en", || false).unwrap_err();
        assert!(error.is::<InvalidInput>());
        let long = "This sentence keeps going, and going, ".repeat(40);
        assert!(!tts.synthesize(&long, "en", || false)?.is_empty());
        assert!(tts.synthesize("你好。", "zh", || false).is_err());
        Ok(())
    }
}

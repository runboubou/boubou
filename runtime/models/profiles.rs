pub use super::definitions::*;
use anyhow::{Context, Result, ensure};
use std::path::Path;

/// The Linux runner's published profiles.
pub(super) fn supported() -> impl Iterator<Item = &'static str> {
    catalog().profiles.iter().copied()
}

/// Choose the first app preference that fits, reporting the minimum GiB if none fits.
pub fn for_app(asked: &[String], memory: Option<u64>) -> Result<&'static str, Option<u64>> {
    let mut least = None;
    for id in asked
        .iter()
        .filter_map(|name| supported().find(|id| id == name))
    {
        if let Some((gib, bytes)) = Model(id).memory_gib().zip(memory)
            && gib > bytes >> 30
        {
            least = Some(least.map_or(gib, |min: u64| min.min(gib)));
        } else {
            return Ok(id);
        }
    }
    Err(least)
}

#[derive(Debug, Clone, Copy)]
pub struct Download<'a> {
    pub name: &'a str,
    pub url: &'a str,
    pub size: u64,
    pub sha256: &'a str,
}

#[derive(Clone, Copy, Debug)]
pub struct Model(pub &'static str);

/// A speaker and the language it reads.
pub type Voice = (String, &'static str);

/// KittenTTS's voices, all English: the names 0.8 checkpoints give them, and the IDs every
/// checkpoint has.
pub const KITTEN_VOICES: [(&str, &str); 8] = [
    ("Bella", "expr-voice-2-f"),
    ("Jasper", "expr-voice-2-m"),
    ("Luna", "expr-voice-3-f"),
    ("Bruno", "expr-voice-3-m"),
    ("Rosie", "expr-voice-4-f"),
    ("Hugo", "expr-voice-4-m"),
    ("Kiki", "expr-voice-5-f"),
    ("Leo", "expr-voice-5-m"),
];

/// The languages Supertonic 3 speaks and Parakeet hears, by code. Supertonic also speaks Arabic,
/// Hindi, Indonesian, Japanese, Korean, Turkish and Vietnamese, which Parakeet does not hear.
pub const SUPERTONIC_LANGUAGES: [(&str, &str); 24] = [
    ("en", "English"),
    ("bg", "Bulgarian"),
    ("hr", "Croatian"),
    ("cs", "Czech"),
    ("da", "Danish"),
    ("nl", "Dutch"),
    ("et", "Estonian"),
    ("fi", "Finnish"),
    ("fr", "French"),
    ("de", "German"),
    ("el", "Greek"),
    ("hu", "Hungarian"),
    ("it", "Italian"),
    ("lv", "Latvian"),
    ("lt", "Lithuanian"),
    ("pl", "Polish"),
    ("pt", "Portuguese"),
    ("ro", "Romanian"),
    ("ru", "Russian"),
    ("sk", "Slovak"),
    ("sl", "Slovenian"),
    ("es", "Spanish"),
    ("sv", "Swedish"),
    ("uk", "Ukrainian"),
];

/// The codes of the 25 languages Parakeet hears: Supertonic's and Maltese.
pub fn parakeet_languages() -> impl Iterator<Item = &'static str> {
    let codes = SUPERTONIC_LANGUAGES.iter().map(|(code, _)| *code);
    codes.chain(["mt"])
}

/// Kokoro's language codes, and whether Parakeet hears the language: American and British
/// English, Spanish, French, Hindi, Italian, Japanese, Brazilian Portuguese and Mandarin.
const KOKORO_LANGUAGES: [(char, &str, bool); 9] = [
    ('a', "English", true),
    ('b', "English", true),
    ('e', "Spanish", true),
    ('f', "French", true),
    ('h', "Hindi", false),
    ('i', "Italian", true),
    ('j', "Japanese", false),
    ('p', "Portuguese", true),
    ('z', "Chinese", false),
];

/// Qwen3-TTS names reserved by the voice library.
pub const VOICES: [(&str, &str); 9] = [
    ("Aiden", "English"),
    ("Ryan", "English"),
    ("Ono_Anna", "Japanese"),
    ("Sohee", "Korean"),
    ("Vivian", "Chinese"),
    ("Serena", "Chinese"),
    ("Uncle_Fu", "Chinese"),
    ("Dylan", "Chinese"),
    ("Eric", "Chinese"),
];

impl Model {
    pub fn id(self) -> &'static str {
        self.0
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    pub fn all() -> impl Iterator<Item = Self> {
        let packaged = packaged();
        supported().filter(move |_| packaged).map(Self)
    }

    pub fn memory_gib(self) -> Option<u64> {
        catalog().memory_gib.get(self.id()).copied()
    }

    /// Resolve a voice within the selected Linux profile. Only Supertonic
    /// accepts a language independently of the voice.
    pub fn voiced(
        self,
        voice: Option<&str>,
        language: Option<&str>,
        _cache: &Path,
    ) -> Result<(Self, Option<Voice>)> {
        if voice.is_none() && language.is_none() {
            return Ok((self, None));
        }
        let id = self.id();
        if id.starts_with("supertonic:") {
            // M1 is the voice the runner starts with.
            let name = voice.map_or(Ok("M1"), |voice| {
                let found = catalog()
                    .supertonic
                    .iter()
                    .copied()
                    .find(|name| name.eq_ignore_ascii_case(voice));
                found.with_context(|| {
                    format!(
                        "No Supertonic voice is named {voice}. Choose from: {}.",
                        catalog().supertonic.join(", ").to_lowercase()
                    )
                })
            })?;
            let speaks = language.map_or(Ok("English"), |language| {
                SUPERTONIC_LANGUAGES
                    .into_iter()
                    .find(|(code, title)| {
                        code.eq_ignore_ascii_case(language) || title.eq_ignore_ascii_case(language)
                    })
                    .map(|(_, title)| title)
                    .with_context(|| {
                        format!(
                            "supertonic does not speak {language}. Choose from: {}.",
                            SUPERTONIC_LANGUAGES.map(|(code, _)| code).join(", ")
                        )
                    })
            })?;
            return Ok((self, Some((name.to_owned(), speaks))));
        }
        let Some(voice) = voice.filter(|_| language.is_none()) else {
            anyhow::bail!(
                "{id} speaks one language, or its voice's own. Only Supertonic takes --language."
            );
        };
        if id.starts_with("pocket-tts:") {
            let name = catalog()
                .pocket
                .iter()
                .copied()
                .find(|name| name.eq_ignore_ascii_case(voice))
                .with_context(|| {
                    format!(
                        "No Pocket TTS voice is named {voice}. Choose from: {}.",
                        catalog().pocket.join(", ")
                    )
                })?;
            let (speaks, _) = pocket(id).context("Unknown Pocket TTS language")?;
            return Ok((self, Some((name.to_owned(), speaks))));
        }
        if id.starts_with("phonon:") {
            // Some catalog names have spaces. A command can name them with dashes instead.
            let slug = |name: &str| name.to_lowercase().replace([' ', '_'], "-");
            let wanted = slug(voice);
            let name = catalog()
                .phonon
                .iter()
                .map(|voice| voice.name)
                .find(|name| slug(name) == wanted)
                .with_context(|| {
                    format!(
                        "No Phonon voice is named {voice}. Choose from: {}.",
                        catalog()
                            .phonon
                            .iter()
                            .map(|voice| slug(voice.name))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                })?;
            return Ok((self, Some((name.to_owned(), "English"))));
        }
        if id.starts_with("kokoro:") {
            let name = catalog()
                .kokoro
                .iter()
                .copied()
                .find(|name| name.eq_ignore_ascii_case(voice))
                .with_context(|| {
                    format!(
                        "No Kokoro voice is named {voice}. Choose from: {}.",
                        catalog().kokoro.join(", ")
                    )
                })?;
            let (_, speaks, parakeet) = KOKORO_LANGUAGES
                .into_iter()
                .find(|(code, ..)| name.starts_with(*code))
                .expect("every Kokoro voice names its language");
            ensure!(parakeet, "Parakeet cannot transcribe {speaks}.");
            return Ok((self, Some((name.to_owned(), speaks))));
        }
        if id.starts_with("kitten-tts:") {
            // A 0.8 checkpoint names its voices; earlier ones know only the IDs.
            let named = id.contains("-0.8");
            let pick = |(name, id): (&'static str, &'static str)| if named { name } else { id };
            let names: Vec<_> = KITTEN_VOICES.map(pick).map(str::to_lowercase).into();
            let name = KITTEN_VOICES
                .into_iter()
                .find(|(name, id)| {
                    name.eq_ignore_ascii_case(voice) || id.eq_ignore_ascii_case(voice)
                })
                .map(pick)
                .with_context(|| {
                    format!(
                        "No KittenTTS voice is named {voice}. Choose from: {}.",
                        names.join(", ")
                    )
                })?;
            return Ok((self, Some((name.to_owned(), "English"))));
        }
        anyhow::bail!("{id} has one voice.")
    }
}

#[cfg(target_os = "macos")]
pub use crate::platform::memory;

#[cfg(target_os = "linux")]
pub fn memory() -> Option<u64> {
    std::fs::read_to_string("/proc/meminfo")
        .ok()?
        .lines()
        .find_map(|line| {
            line.strip_prefix("MemTotal:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        })
}

pub fn release_dir() -> Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    let bin = exe.parent().context("Cannot locate the BouBou package")?;
    if let Some(contents) = bin.parent()
        && bin.ends_with("MacOS")
        && contents.ends_with("Contents")
    {
        return Ok(contents.join("Resources/qwen"));
    }
    Ok(bin.join("qwen"))
}

pub fn packaged() -> bool {
    release_dir().is_ok_and(|dir| {
        dir.join("models.json").is_file()
            && (dir.join("runtime.json").is_file() || super::install::bundled(&dir).is_some())
    })
}

/// The languages of the voices a voice list names, by the codes it gives them: the ten Qwen3-TTS
/// speaks, then the twenty more VoxCPM2 reads cloned voices in, Dutch and Hindi first, then the
/// seventy more Whisper hears, which OmniVoice reads. Supertonic's are
/// `profiles::SUPERTONIC_LANGUAGES`.
pub const LANGUAGES: [(&str, &str); 100] = [
    ("en", "English"),
    ("ja", "Japanese"),
    ("zh", "Chinese"),
    ("ko", "Korean"),
    ("es", "Spanish"),
    ("fr", "French"),
    ("de", "German"),
    ("pt", "Portuguese"),
    ("it", "Italian"),
    ("ru", "Russian"),
    ("nl", "Dutch"),
    ("hi", "Hindi"),
    ("ar", "Arabic"),
    ("my", "Burmese"),
    ("da", "Danish"),
    ("fi", "Finnish"),
    ("el", "Greek"),
    ("he", "Hebrew"),
    ("id", "Indonesian"),
    ("km", "Khmer"),
    ("lo", "Lao"),
    ("ms", "Malay"),
    ("no", "Norwegian"),
    ("pl", "Polish"),
    ("sw", "Swahili"),
    ("sv", "Swedish"),
    ("tl", "Tagalog"),
    ("th", "Thai"),
    ("tr", "Turkish"),
    ("vi", "Vietnamese"),
    ("ca", "Catalan"),
    ("uk", "Ukrainian"),
    ("cs", "Czech"),
    ("ro", "Romanian"),
    ("hu", "Hungarian"),
    ("ta", "Tamil"),
    ("ur", "Urdu"),
    ("hr", "Croatian"),
    ("bg", "Bulgarian"),
    ("lt", "Lithuanian"),
    ("la", "Latin"),
    ("mi", "Maori"),
    ("ml", "Malayalam"),
    ("cy", "Welsh"),
    ("sk", "Slovak"),
    ("te", "Telugu"),
    ("fa", "Persian"),
    ("lv", "Latvian"),
    ("bn", "Bengali"),
    ("sr", "Serbian"),
    ("az", "Azerbaijani"),
    ("sl", "Slovenian"),
    ("kn", "Kannada"),
    ("et", "Estonian"),
    ("mk", "Macedonian"),
    ("br", "Breton"),
    ("eu", "Basque"),
    ("is", "Icelandic"),
    ("hy", "Armenian"),
    ("ne", "Nepali"),
    ("mn", "Mongolian"),
    ("bs", "Bosnian"),
    ("kk", "Kazakh"),
    ("sq", "Albanian"),
    ("gl", "Galician"),
    ("mr", "Marathi"),
    ("pa", "Punjabi"),
    ("si", "Sinhala"),
    ("sn", "Shona"),
    ("yo", "Yoruba"),
    ("so", "Somali"),
    ("af", "Afrikaans"),
    ("oc", "Occitan"),
    ("ka", "Georgian"),
    ("be", "Belarusian"),
    ("tg", "Tajik"),
    ("sd", "Sindhi"),
    ("gu", "Gujarati"),
    ("am", "Amharic"),
    ("yi", "Yiddish"),
    ("uz", "Uzbek"),
    ("fo", "Faroese"),
    ("ht", "Haitian Creole"),
    ("ps", "Pashto"),
    ("tk", "Turkmen"),
    ("nn", "Norwegian Nynorsk"),
    ("mt", "Maltese"),
    ("sa", "Sanskrit"),
    ("lb", "Luxembourgish"),
    ("bo", "Tibetan"),
    ("mg", "Malagasy"),
    ("as", "Assamese"),
    ("tt", "Tatar"),
    ("haw", "Hawaiian"),
    ("ln", "Lingala"),
    ("ha", "Hausa"),
    ("ba", "Bashkir"),
    ("jw", "Javanese"),
    ("su", "Sundanese"),
    ("yue", "Cantonese"),
];

/// VoxCPM2's weights, which read the voices cloned in the twenty languages after Qwen3-TTS's
/// ten, from the recording and its words.
pub const VOXCPM: &str = "voxcpm2:2b";
/// OmniVoice's weights, the ones its own entry runs, which read the voices cloned in the other
/// languages Whisper hears.
pub const OMNIVOICE: &str = "omnivoice:clone";

/// What reads a voice cloned in a language.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reader {
    /// Qwen3-TTS's Base weights, for its ten languages.
    Qwen,
    /// VoxCPM2, for the next twenty.
    VoxCpm,
    /// OmniVoice, for the rest.
    OmniVoice,
}

/// What reads a voice cloned in the language `speaks`.
pub fn reader(speaks: &str) -> Reader {
    match LANGUAGES.iter().position(|(_, title)| *title == speaks) {
        Some(0..10) => Reader::Qwen,
        Some(10..30) => Reader::VoxCpm,
        _ => Reader::OmniVoice,
    }
}

/// Voices cloned on this computer, by current recording name and language.
pub fn clones(cache: &Path) -> Vec<Voice> {
    let folder = crate::voices::folder(cache);
    // A folder Boubou cannot write to still lists the voices it holds.
    let _ = crate::voices::tidy(&folder);
    let voices = crate::voices::scan(&folder).voices;
    voices
        .iter()
        .map(|voice| (voice.name.clone(), voice.speaks()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_gets_the_first_model_it_names_that_this_computer_can_run() {
        let ask = |ids: &[&str], gib: u64| {
            let ids: Vec<_> = ids.iter().map(ToString::to_string).collect();
            for_app(&ids, Some(gib << 30))
        };
        let sizes = ["kokoro:82m", "mms-tts:eng"];
        assert_eq!(ask(&sizes, 12), Ok("kokoro:82m"));
        assert_eq!(ask(&sizes, 10), Ok("mms-tts:eng"));
        assert_eq!(ask(&sizes, 8), Err(Some(10)));
        assert_eq!(ask(&["pocket-tts:german"], 8), Ok("pocket-tts:german"));
        assert_eq!(ask(&["future:1b"], 512), Err(None));
        assert_eq!(
            ask(&["future:1b", "omnivoice:0.6b", "kokoro:82m"], 512),
            Ok("omnivoice:0.6b")
        );
    }

    #[test]
    fn voices_use_the_chosen_profiles_language() {
        let cache = std::env::temp_dir().join(format!("boubou-voiced-{}", std::process::id()));
        let spoken = |id, voice, language| {
            Model(id)
                .voiced(voice, language, &cache)
                .map(|(model, voice)| {
                    let (name, language) = voice.unwrap();
                    (model.id(), (name, language))
                })
                .map_err(|error| error.to_string())
        };
        let voiced = |id, voice| spoken(id, Some(voice), None);
        let voice = |name: &str, language| Ok((name.to_owned(), language));
        // A Supertonic voice speaks any language Parakeet hears, English unless one is named.
        for (name, language, expected) in [
            (Some("f1"), None, ("F1", "English")),
            (Some("M5"), Some("fr"), ("M5", "French")),
            (None, Some("ukrainian"), ("M1", "Ukrainian")),
            (Some("f3"), Some("EL"), ("F3", "Greek")),
        ] {
            assert_eq!(
                spoken("supertonic:3", name, language),
                voice(expected.0, expected.1).map(|v| ("supertonic:3", v))
            );
        }
        for name in &catalog().supertonic {
            for (code, _) in SUPERTONIC_LANGUAGES {
                assert!(spoken("supertonic:3", Some(name), Some(code)).is_ok());
            }
        }
        let error = voiced("supertonic:3", "ryan").unwrap_err();
        assert!(
            error.starts_with("No Supertonic voice is named ryan.") && error.ends_with("f4, f5."),
            "{error}"
        );
        let error = spoken("supertonic:3", Some("f1"), Some("ja")).unwrap_err();
        assert!(
            error.starts_with("supertonic does not speak ja. Choose from: en, bg, hr,"),
            "{error}"
        );
        // A model whose voices speak one language each takes no --language.
        for (id, name) in [("kokoro:82m", Some("ef_dora")), ("phonon:31m-en", None)] {
            let error = spoken(id, name, Some("es")).unwrap_err();
            assert!(
                error.starts_with(&format!("{id} speaks one language")),
                "{error}"
            );
        }
        assert!(
            voiced("mms-tts:eng", "ryan")
                .unwrap_err()
                .starts_with("mms-tts:eng has one voice.")
        );
        // A Pocket TTS preset speaks the language of the profile's config.
        for (id, name, expected) in [
            (
                "pocket-tts:english_2026-10",
                "Marius",
                ("marius", "English"),
            ),
            ("pocket-tts:french_24l", "LOLA", ("lola", "French")),
            (
                "pocket-tts:english_2m_refl_2026-10",
                "bill_boerst",
                ("bill_boerst", "English"),
            ),
            ("pocket-tts:portuguese", "alba", ("alba", "Portuguese")),
        ] {
            assert_eq!(
                voiced(id, name),
                voice(expected.0, expected.1).map(|v| (id, v))
            );
        }
        for id in catalog()
            .profiles
            .iter()
            .filter(|id| id.starts_with("pocket-tts:"))
        {
            assert!(pocket(id).is_some(), "{id}");
        }
        let error = voiced("pocket-tts:german", "ryan").unwrap_err();
        assert!(
            error.starts_with("No Pocket TTS voice is named ryan. Choose from: alba, marius,")
                && error.ends_with("daan, estelle."),
            "{error}"
        );
        // A Phonon voice goes by its catalog name, or with dashes for its spaces.
        for (name, expected) in [
            ("zoey", "Zoey"),
            ("Old Mortlake", "Old Mortlake"),
            ("captain-silas-blackwater", "Captain Silas Blackwater"),
            ("elodie-rose", "Elodie-Rose"),
        ] {
            assert_eq!(
                voiced("phonon:31m-en", name),
                voice(expected, "English").map(|v| ("phonon:31m-en", v))
            );
        }
        let error = voiced("phonon:31m-en", "ryan").unwrap_err();
        assert!(
            error.starts_with("No Phonon voice is named ryan. Choose from: zoey, juniper,")
                && error.ends_with("sir-bramwell, fairy-godmother."),
            "{error}"
        );
        // A Kokoro voice speaks the language its first letter names, and Parakeet hears it.
        for (id, name, language) in [
            ("kokoro:82m", "AF_BELLA", ("af_bella", "English")),
            ("kokoro:82m", "bm_george", ("bm_george", "English")),
            ("kokoro:82m", "ef_dora", ("ef_dora", "Spanish")),
            ("kokoro:82m", "ff_siwis", ("ff_siwis", "French")),
            ("kokoro:82m", "im_nicola", ("im_nicola", "Italian")),
            ("kokoro:82m", "pf_dora", ("pf_dora", "Portuguese")),
        ] {
            assert_eq!(
                voiced(id, name),
                voice(language.0, language.1).map(|v| (id, v))
            );
        }
        // Each Kokoro voice speaks a language Kokoro has.
        for name in &catalog().kokoro {
            let hears = voiced("kokoro:82m", name);
            assert!(hears.is_ok() != "hjz".contains(&name[..1]), "{name}");
        }
        // A KittenTTS voice goes by its name on 0.8 checkpoints, and by its ID on earlier ones.
        for (id, name, expected) in [
            ("kitten-tts:mini-0.8", "LUNA", "Luna"),
            ("kitten-tts:nano-0.8-int8", "expr-voice-5-m", "Leo"),
            ("kitten-tts:nano-0.2", "kiki", "expr-voice-5-f"),
            ("kitten-tts:mini-0.1", "expr-voice-2-m", "expr-voice-2-m"),
        ] {
            assert_eq!(
                voiced(id, name),
                voice(expected, "English").map(|v| (id, v))
            );
        }
        let error = voiced("kitten-tts:micro-0.8", "alba").unwrap_err();
        assert!(
            error.starts_with("No KittenTTS voice is named alba.") && error.ends_with("kiki, leo."),
            "{error}"
        );
        let error = voiced("kitten-tts:nano-0.1", "alba").unwrap_err();
        assert!(error.ends_with("expr-voice-5-m."), "{error}");
        for missing in ["ryan", "jx_alpha", "dad"] {
            let error = voiced("kokoro:82m", missing).unwrap_err();
            assert!(
                error.starts_with(&format!("No Kokoro voice is named {missing}."))
                    && error.ends_with("zm_yunxia, zm_yunyang."),
                "{error}"
            );
        }
    }
}

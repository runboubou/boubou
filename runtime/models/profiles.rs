use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{path::Path, sync::OnceLock};

/// Complete English speech pipelines, shared with asset locking and the packaged runner.
#[derive(Deserialize)]
pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    pub guided: bool,
    pub tts: &'static str,
    pub stt: &'static str,
    pub llm: &'static str,
    pub recommended_memory_gib: u64,
    pub memory_gib: u64,
}

pub fn presets() -> &'static [Preset] {
    static PRESETS: OnceLock<Vec<Preset>> = OnceLock::new();
    PRESETS.get_or_init(|| {
        serde_json::from_str(include_str!("../../engines/runtimes.json"))
            .expect("valid bundled runtime catalog")
    })
}

/// Whether the CUDA runner has this profile of the [`Catalog`]. It packages Parakeet and
/// Qwen3.5-4B only: no Whisper entries and none of the macOS presets with other model sizes.
/// Qwen3-TTS waits for upstream RTX 50 support, and ChatTTS, which takes about 9 s for its first
/// sentence, stays on the Mac.
pub fn on_linux(id: &str) -> bool {
    !(whisper(id) || id.starts_with("qwen3-tts:") || id.starts_with("chattts:"))
}

/// The packaged runner's profiles and their stock voices, which `lock_models.py` reads too, so
/// that Boubou offers only what a runner's `models.json` can download.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "'de: 'static"))]
pub struct Catalog {
    /// Profiles served by the packaged speech-to-speech runner. Pocket TTS profiles name a stock
    /// config.
    pub profiles: Vec<&'static str>,
    /// Kokoro-82M's voices. The first letter of a name is the language Kokoro speaks with it, as
    /// `KOKORO_LANGUAGES` names them.
    pub kokoro: Vec<&'static str>,
    /// Supertonic 3's voice styles, five male and five female. Each speaks every language.
    pub supertonic: Vec<&'static str>,
    /// The English voices of Phonon's voice catalog, which its English checkpoint speaks with.
    pub phonon: Vec<PhononVoice>,
    /// Pocket TTS's preset voices. Every stock config has a voice state for each, which speaks the
    /// config's language.
    pub pocket: Vec<&'static str>,
    pub pocket_languages: Vec<PocketLanguage>,
    pub noncommercial: Vec<Weights>,
}

/// Model weights at the revision Boubou downloads, whose card allows noncommercial use only.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weights {
    pub model: &'static str,
    pub repo: &'static str,
    pub revision: &'static str,
    /// As the card names it.
    pub license: &'static str,
    /// The profiles that run these weights. `omnivoice:clone` reads cloned voices.
    pub profiles: Vec<&'static str>,
}

impl Weights {
    pub fn notice(&self) -> String {
        format!(
            "{} allows noncommercial use only ({}). Terms: https://huggingface.co/{}/blob/{}/README.md",
            self.model, self.license, self.repo, self.revision
        )
    }
}

/// The weights of the profile or preset `id` that allow noncommercial use only.
pub fn noncommercial(id: &str) -> Option<&'static Weights> {
    let voice = presets()
        .iter()
        .find(|preset| preset.id == id)
        .map_or(id, |preset| preset.tts);
    catalog()
        .noncommercial
        .iter()
        .find(|weights| weights.profiles.contains(&voice))
}

/// The first model in `asked` that an app can get and that fits `memory`, in bytes. If none fits,
/// the error has the least memory that one of them needs, in GiB. An app cannot accept the terms
/// of a noncommercial model for a person, so it gets none.
pub fn for_app(asked: &[String], memory: Option<u64>) -> Result<&'static str, Option<u64>> {
    let offered: Vec<_> = (asked.iter())
        .filter_map(|asked| {
            let presets = presets().iter().map(|preset| preset.id);
            let mut ids = catalog().profiles.iter().copied().chain(presets);
            ids.find(|id| id == asked && noncommercial(id).is_none())
        })
        .collect();
    let needs = |id: &&'static str| Model(id).memory_gib();
    let fits = |id: &&&'static str| {
        (needs(id).zip(memory)).is_none_or(|(needs, memory)| needs << 30 <= memory)
    };
    let fitting = offered.iter().find(fits).copied();
    fitting.ok_or_else(|| offered.iter().filter_map(needs).min())
}

/// The catalog also has the `id` that names the voice's file, which only `lock_models.py` needs.
#[derive(Deserialize)]
pub struct PhononVoice {
    pub name: &'static str,
}

/// The language of the Pocket TTS stock configs whose names start with the word `config`, and the
/// preset voice they start with.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PocketLanguage {
    pub config: &'static str,
    pub language: &'static str,
    pub voice: &'static str,
}

pub fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("../../engines/catalog.json"))
            .expect("valid bundled voice catalog")
    })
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

/// Who speaks, a Qwen3-TTS CustomVoice speaker, a Kokoro, KittenTTS or Supertonic voice or a
/// voice cloned on this computer, and the language Boubou talks with it in.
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

/// The language a Pocket TTS profile speaks, and the voice it starts with.
pub fn pocket(id: &str) -> Option<(&'static str, &'static str)> {
    let config = id.strip_prefix("pocket-tts:")?;
    let found = catalog()
        .pocket_languages
        .iter()
        .find(|entry| config.split('_').next() == Some(entry.config))?;
    Some((found.language, found.voice))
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

/// Qwen3-TTS CustomVoice's speakers, each with its own language. Each also speaks the other
/// languages of Qwen3-TTS, which `--language` names.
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

    pub fn all() -> impl Iterator<Item = Self> {
        let packaged = packaged();
        let linux = cfg!(target_os = "linux");
        let modular = catalog()
            .profiles
            .iter()
            .copied()
            .filter(move |id| packaged && (!linux || on_linux(id)));
        let presets = presets()
            .iter()
            .filter(move |preset| packaged && !linux && !catalog().profiles.contains(&preset.id))
            .map(|preset| preset.id);
        modular.chain(presets).map(Self)
    }

    pub fn find(id: &str) -> Option<Self> {
        Self::all().find(|model| model.id() == id)
    }

    /// Boubou's estimate of the memory, in GiB, this model needs for speech and conversation,
    /// where it has one. A Whisper entry takes its English preset's: measured after a short
    /// conversation, its runner peaked at 9.1 GB against the preset's 10 GB.
    pub fn memory_gib(self) -> Option<u64> {
        let id = self.id();
        presets()
            .iter()
            .find(|preset| preset.id == id.strip_suffix("-whisper").unwrap_or(id))
            .map(|preset| preset.memory_gib)
    }

    /// Only Qwen3-TTS can name a library entry. Its own speakers are reserved even if
    /// someone puts a file with the same name in the folder.
    pub fn library_voice(self, voice: Option<&str>) -> bool {
        self.id().starts_with("qwen3-tts:")
            && voice.is_some_and(|name| !crate::voices::built_in(name))
    }

    /// This model speaking as the voice `--voice` names, in the language `--language` names. The
    /// voice is one of `VOICES` or of those cloned in `cache` on Qwen3-TTS, one of `KITTEN_VOICES`
    /// on KittenTTS, and one the [`Catalog`] lists on the other models. A Pocket TTS voice speaks
    /// the config's language. Qwen3-TTS and Supertonic voices speak several languages, their own
    /// unless one is named. A language Parakeet does not hear brings the model's Whisper entry,
    /// which hears that language.
    pub fn voiced(
        self,
        voice: Option<&str>,
        language: Option<&str>,
        cache: &Path,
    ) -> Result<(Self, Option<Voice>)> {
        if voice.is_none() && language.is_none() {
            return Ok((self, None));
        }
        let id = self.id();
        // The language `--language` names among those a model speaks, by its code or its name.
        let named = |spoken: &[(&str, &'static str)]| {
            let Some(language) = language else {
                return Ok(None);
            };
            let found = spoken.iter().find(|(code, title)| {
                code.eq_ignore_ascii_case(language) || title.eq_ignore_ascii_case(language)
            });
            let codes: Vec<_> = spoken.iter().map(|(code, _)| *code).collect();
            let family = id.split(':').next().unwrap_or(id);
            found.map(|(_, title)| Some(*title)).with_context(|| {
                format!(
                    "{family} does not speak {language}. Choose from: {}.",
                    codes.join(", ")
                )
            })
        };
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
            let speaks = named(&SUPERTONIC_LANGUAGES)?.unwrap_or("English");
            return Ok((self, Some((name.to_owned(), speaks))));
        }
        ensure!(
            language.is_none() || id.starts_with("qwen3-tts:"),
            "{id} speaks one language, or its voice's own. Qwen3-TTS and Supertonic models take --language."
        );
        // Without --voice, the speaker each Qwen3-TTS entry starts with.
        let voice = voice.unwrap_or(if whisper(id) { "Vivian" } else { "Aiden" });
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
        if self.id().starts_with("kokoro:") {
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
            // The Linux runner has no Whisper.
            ensure!(
                parakeet || cfg!(not(target_os = "linux")),
                "{name} speaks {speaks}, which Boubou hears only on a Mac for now."
            );
            return self.hearing((name.to_owned(), speaks), parakeet, "kokoro:82m");
        }
        if self.id().starts_with("kitten-tts:") {
            // A 0.8 checkpoint names its voices; earlier ones know only the IDs.
            let named = self.id().contains("-0.8");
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
        let mut voices: Vec<Voice> = VOICES
            .iter()
            .map(|&(name, speaks)| (name.to_owned(), speaks))
            .collect();
        if self.library_voice(Some(voice)) {
            voices.extend(clones(cache));
        }
        let names: Vec<_> = voices.iter().map(|(name, _)| name.to_lowercase()).collect();
        let names = names.join(", ");
        ensure!(
            self.id().starts_with("qwen3-tts:"),
            "{} has one voice. Qwen3-TTS models take --voice: {names}. So do Kokoro, KittenTTS, Supertonic, Pocket TTS and Phonon models.",
            self.id()
        );
        let (name, own) = voices
            .into_iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(voice))
            .with_context(|| {
                // A voice OmniVoice reads speaks once the person accepted its terms.
                let unaccepted = unaccepted(cache);
                if unaccepted.iter().any(|name| name.eq_ignore_ascii_case(voice)) {
                    format!(
                        "{voice} is read by OmniVoice, whose model allows noncommercial use only. Read and accept its terms first: boubou voices --accept-noncommercial"
                    )
                } else {
                    format!("No voice is named {voice}. Choose from: {names}.")
                }
            })?;
        let speaker = (name, named(&LANGUAGES[..10])?.unwrap_or(own));
        let parakeet = speaker.1 == "English";
        self.hearing(
            speaker,
            parakeet,
            "qwen3-tts:0.6b-customvoice or qwen3-tts:1.7b-customvoice",
        )
    }

    /// This model with `speaker`, or its Whisper entry when `parakeet` does not hear the
    /// speaker's language. `entries` names the models that have a Whisper entry.
    fn hearing(
        self,
        speaker: Voice,
        parakeet: bool,
        entries: &str,
    ) -> Result<(Self, Option<Voice>)> {
        if parakeet || whisper(self.id()) {
            return Ok((self, Some(speaker)));
        }
        let hears = catalog()
            .profiles
            .iter()
            .find(|id| id.strip_suffix("-whisper") == Some(self.id()))
            .with_context(|| {
                format!(
                    "{} speaks {}. Use {entries}, which can hear it.",
                    speaker.0, speaker.1
                )
            })?;
        Ok((Self(hears), Some(speaker)))
    }
}

/// Physical memory, in bytes, for model eligibility.
#[cfg(target_os = "macos")]
pub fn memory() -> Option<u64> {
    let mut bytes = 0u64;
    let mut len = size_of_val(&bytes);
    // SAFETY: hw.memsize writes one u64 into a buffer of exactly that size.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut bytes as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0).then_some(bytes)
}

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

/// Whisper entries hear languages Parakeet does not, such as Chinese; the others use Parakeet.
pub fn whisper(id: &str) -> bool {
    id.ends_with("-whisper") || id == "chattts:whisper"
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
/// ten, from the recording and its words. A Qwen3-TTS conversation hands it those voices'
/// sentences.
pub const VOXCPM: &str = "voxcpm2:2b";
/// OmniVoice's weights, the ones its own entry runs, which read the voices cloned in the other
/// languages Whisper hears. Its model allows noncommercial use only, so its voices speak once
/// the person accepted that (`crate::voices::accepted`).
pub const OMNIVOICE: &str = "omnivoice:clone";

/// What reads a voice cloned in a language.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reader {
    /// Qwen3-TTS's Base weights, for its ten languages.
    Qwen,
    /// VoxCPM2, for the next twenty.
    VoxCpm,
    /// OmniVoice, for the rest, for noncommercial use only.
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

/// The voices cloned on this computer that can speak, by name, each with the language it speaks.
/// A recording renamed in the folder is found by its new name. A voice OmniVoice reads speaks
/// once the person accepted its noncommercial terms.
pub fn clones(cache: &Path) -> Vec<Voice> {
    let accepted = crate::voices::accepted();
    every_clone(cache)
        .into_iter()
        .filter(|(_, speaks)| speaks_now(speaks, accepted))
        .collect()
}

/// Whether a voice in the language `speaks` can speak, once the person `accepted` OmniVoice's
/// noncommercial terms or not.
pub fn speaks_now(speaks: &str, accepted: bool) -> bool {
    accepted || reader(speaks) != Reader::OmniVoice
}

/// Every voice cloned on this computer, whether it can speak yet or not.
fn every_clone(cache: &Path) -> Vec<Voice> {
    let folder = crate::voices::folder(cache);
    // A folder Boubou cannot write to still lists the voices it holds.
    let _ = crate::voices::tidy(&folder);
    let voices = crate::voices::scan(&folder).voices;
    voices
        .iter()
        .map(|voice| (voice.name.clone(), voice.speaks()))
        .collect()
}

/// The voices cloned on this computer that wait for the person to accept OmniVoice's
/// noncommercial terms.
pub fn unaccepted(cache: &Path) -> Vec<String> {
    let accepted = crate::voices::accepted();
    let every = every_clone(cache).into_iter();
    every
        .filter(|(_, speaks)| !speaks_now(speaks, accepted))
        .map(|(name, _)| name)
        .collect()
}

/// The Base weights of a Qwen3-TTS entry's size, which clone. CustomVoice weights cannot.
pub fn base(id: &str) -> Option<&'static str> {
    match id.get(..14)? {
        "qwen3-tts:0.6b" => Some("qwen3-tts:0.6b-base"),
        "qwen3-tts:1.7b" => Some("qwen3-tts:1.7b-base"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn noncommercial_weights_are_named_with_their_pinned_terms() {
        for (id, model, license) in [
            ("chattts:en", "ChatTTS", "(CC BY-NC 4.0)"),
            ("chattts:whisper", "ChatTTS", "(CC BY-NC 4.0)"),
            ("mms-tts:eng", "MMS English", "(CC BY-NC 4.0)"),
            ("omnivoice:0.6b", "OmniVoice", "(CC BY-NC)"),
            (OMNIVOICE, "OmniVoice", "(CC BY-NC)"),
        ] {
            let weights = noncommercial(id).expect(id);
            let notice = weights.notice();
            assert!(
                notice.starts_with(model)
                    && notice.contains(license)
                    && notice.ends_with(&format!("/blob/{}/README.md", weights.revision)),
                "{notice}"
            );
        }
        for id in &catalog().profiles {
            let named = ["chattts:", "mms-tts:", "omnivoice:"];
            let expected = named.iter().any(|family| id.starts_with(family));
            assert_eq!(noncommercial(id).is_some(), expected, "{id}");
        }
        // A preset runs the weights of the voice it names.
        for preset in presets() {
            let expected = noncommercial(preset.tts).map(|weights| weights.repo);
            assert_eq!(
                noncommercial(preset.id).map(|weights| weights.repo),
                expected
            );
        }
    }

    #[test]
    fn an_app_gets_the_first_model_it_names_that_this_computer_can_run() {
        let ask = |ids: &[&str], gib: u64| {
            let ids: Vec<_> = ids.iter().map(ToString::to_string).collect();
            for_app(&ids, Some(gib << 30))
        };
        let sizes = ["kokoro:82m-27b", "kokoro:82m-9b", "kokoro:82m"];
        assert_eq!(ask(&sizes, 32), Ok("kokoro:82m-27b"));
        assert_eq!(ask(&sizes, 31), Ok("kokoro:82m-9b"));
        assert_eq!(ask(&sizes, 16), Ok("kokoro:82m"));
        assert_eq!(ask(&sizes, 8), Err(Some(12)));
        assert_eq!(ask(&["pocket-tts:german"], 8), Ok("pocket-tts:german"));
        // An unknown model and one whose terms a person has to accept.
        let others = ["future:1b", "mms-tts:eng"];
        assert_eq!(ask(&others, 512), Err(None));
        assert_eq!(
            ask(&[&others[..], &["kokoro:82m"]].concat(), 512),
            Ok("kokoro:82m")
        );
    }

    #[test]
    fn a_voice_names_its_speaker_and_brings_the_ear_for_its_language() {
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
        let small = "qwen3-tts:0.6b-customvoice";
        assert_eq!(
            voiced(small, "RYAN"),
            voice("Ryan", "English").map(|v| (small, v))
        );
        let whisper = "qwen3-tts:0.6b-customvoice-whisper";
        for id in [small, whisper] {
            assert_eq!(
                voiced(id, "ono_anna"),
                voice("Ono_Anna", "Japanese").map(|v| (whisper, v))
            );
        }
        assert_eq!(
            voiced(whisper, "aiden"),
            voice("Aiden", "English").map(|v| (whisper, v))
        );
        // A voice cloned on this computer is found by its name, and heard in its language.
        for (name, language) in [("mom", "zh"), ("dad", "en")] {
            crate::voices::keep(&cache.join("voices"), name, language);
        }
        assert_eq!(
            voiced(small, "Mom"),
            voice("mom", "Chinese").map(|v| (whisper, v))
        );
        assert_eq!(
            voiced(small, "dad"),
            voice("dad", "English").map(|v| (small, v))
        );
        // A voice cloned in a language VoxCPM2 reads is heard by the Whisper entry.
        crate::voices::keep(&cache.join("voices"), "nok", "th");
        assert_eq!(
            voiced(small, "nok"),
            voice("nok", "Thai").map(|v| (whisper, v))
        );
        fs::remove_file(cache.join("voices/nok.json")).unwrap();
        assert!(
            voiced(small, "nobody")
                .unwrap_err()
                .ends_with("eric, dad, mom.")
        );
        // --language names another of Qwen3-TTS's ten languages, by its code or its name. Any
        // but English brings the Whisper entry, with the speaker the entry starts with or the
        // one --voice names.
        let large = "qwen3-tts:1.7b-customvoice";
        let large_whisper = "qwen3-tts:1.7b-customvoice-whisper";
        for (id, name, language, expected) in [
            (small, Some("ryan"), "de", (whisper, ("Ryan", "German"))),
            (small, Some("mom"), "FR", (whisper, ("mom", "French"))),
            (small, None, "Russian", (whisper, ("Aiden", "Russian"))),
            (whisper, None, "pt", (whisper, ("Vivian", "Portuguese"))),
            (
                whisper,
                Some("sohee"),
                "es",
                (whisper, ("Sohee", "Spanish")),
            ),
            (
                small,
                Some("ono_anna"),
                "it",
                (whisper, ("Ono_Anna", "Italian")),
            ),
            (small, Some("vivian"), "en", (small, ("Vivian", "English"))),
            (
                large,
                Some("eric"),
                "es",
                (large_whisper, ("Eric", "Spanish")),
            ),
        ] {
            let (id_, (name_, language_)) = expected;
            assert_eq!(
                spoken(id, name, Some(language)),
                voice(name_, language_).map(|v| (id_, v))
            );
        }
        for language in ["nl", "hi", "klingon"] {
            let error = spoken(small, Some("ryan"), Some(language)).unwrap_err();
            let choices = "Choose from: en, ja, zh, ko, es, fr, de, pt, it, ru.";
            assert_eq!(
                error,
                format!("qwen3-tts does not speak {language}. {choices}")
            );
        }
        let error = spoken("qwen3-tts:1.7b-customvoice-9b", None, Some("de")).unwrap_err();
        assert!(error.starts_with("Aiden speaks German."), "{error}");
        fs::remove_dir_all(&cache).unwrap();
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
        // A model size without a Whisper entry cannot hear the speaker's language.
        let error = voiced("qwen3-tts:1.7b-customvoice-9b", "sohee").unwrap_err();
        assert!(error.starts_with("Sohee speaks Korean."), "{error}");
        assert!(voiced(small, "nobody").unwrap_err().contains("ono_anna"));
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
            ("kokoro:82m-27b", "ef_dora", ("ef_dora", "Spanish")),
            ("kokoro:82m", "ff_siwis", ("ff_siwis", "French")),
            ("kokoro:82m", "im_nicola", ("im_nicola", "Italian")),
            ("kokoro:82m-9b", "pf_dora", ("pf_dora", "Portuguese")),
        ] {
            assert_eq!(
                voiced(id, name),
                voice(language.0, language.1).map(|v| (id, v))
            );
        }
        // Each Kokoro voice speaks a language Kokoro has.
        for name in &catalog().kokoro {
            let hears = voiced("kokoro:82m", name);
            assert!(
                hears.is_ok() || cfg!(target_os = "linux") && "hjz".contains(&name[..1]),
                "{name}"
            );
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
        // A Kokoro voice of a language Parakeet does not hear brings the Whisper entry, on a Mac.
        for (name, language) in [
            ("hf_alpha", "Hindi"),
            ("jm_kumo", "Japanese"),
            ("zf_xiaoxiao", "Chinese"),
        ] {
            let whisper = "kokoro:82m-whisper";
            if cfg!(target_os = "linux") {
                let error = voiced("kokoro:82m", name).unwrap_err();
                assert!(error.ends_with("only on a Mac for now."), "{error}");
                continue;
            }
            for id in ["kokoro:82m", whisper] {
                assert_eq!(
                    voiced(id, name),
                    voice(name, language).map(|v| (whisper, v))
                );
            }
            let error = voiced("kokoro:82m-9b", name).unwrap_err();
            assert_eq!(
                error,
                format!("{name} speaks {language}. Use kokoro:82m, which can hear it.")
            );
        }
        assert_eq!(
            voiced("kokoro:82m-whisper", "ef_dora"),
            voice("ef_dora", "Spanish").map(|v| ("kokoro:82m-whisper", v))
        );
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

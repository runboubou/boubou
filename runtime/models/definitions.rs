//! Model data shared by the installed runners and application interfaces.
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum Tier {
    #[default]
    T1,
    T2,
    T3,
}

/// Complete English speech pipelines, shared with asset locking and the packaged runner.
#[derive(Deserialize)]
pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    pub guided: bool,
    pub tts: &'static str,
    pub stt: &'static str,
    pub llm: &'static str,
    #[serde(default)]
    pub tier: Tier,
    pub voice: Option<&'static str>,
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

pub fn preset(id: &str) -> Option<&'static Preset> {
    presets().iter().find(|preset| preset.id == id)
}

/// The preset name is an application ID. The speech component selects the engine and voice family.
pub fn tts(id: &str) -> &str {
    preset(id).map_or(id, |entry| entry.tts)
}

/// The packaged runner's profiles and their stock voices, which `lock_models.py` reads too, so
/// that Boubou offers only what a runner's `models.json` can download.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub default_profile: &'static str,
    pub windows_llm: &'static str,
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

/// The language a Pocket TTS profile speaks, and the voice it starts with.
pub fn pocket(id: &str) -> Option<(&'static str, &'static str)> {
    let config = tts(id).strip_prefix("pocket-tts:")?;
    let found = catalog()
        .pocket_languages
        .iter()
        .find(|entry| config.split('_').next() == Some(entry.config))?;
    Some((found.language, found.voice))
}

/// The standalone speech runner packages just the English profile's stock voice.
pub fn speech_voice() -> &'static str {
    pocket(super::POCKET_SPEECH_PROFILE)
        .expect("bundled speech profile")
        .1
}

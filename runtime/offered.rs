//! What the installed runner offers to applications.
use crate::models::definitions::{Tier, catalog};

pub struct Conversation {
    pub profile: &'static str,
    pub model: &'static str,
    pub tier: Tier,
    pub engine: &'static str,
    pub voices: AppVoices,
}

impl Conversation {
    /// Use the same selected components and effective voices as Realtime discovery.
    #[cfg(unix)]
    pub fn app(profile: &'static str) -> Self {
        use crate::models::{catalog::components, definitions::preset, install::Voices};
        let (_, model, tts) = components(profile);
        Self {
            profile,
            model,
            tier: preset(profile).map_or(Tier::T1, |p| p.tier),
            engine: tts.split(':').next().unwrap_or(tts),
            voices: Voices::preset(profile).for_apps(profile, false, &[]),
        }
    }

    /// The installed Windows runner supports one profile and its verified voice files.
    #[cfg(any(windows, test, feature = "test-support"))]
    pub fn windows() -> Self {
        use crate::models::{POCKET_SPEECH_PROFILE, definitions::speech_voice};
        use std::collections::BTreeMap;
        let profile = POCKET_SPEECH_PROFILE;
        let files: BTreeMap<&str, serde::de::IgnoredAny> =
            serde_json::from_str(include_str!("../engines/windows/pocket_voices.json"))
                .expect("bundled Windows voice catalog");
        Self {
            profile,
            model: catalog().windows_llm,
            tier: Tier::T1,
            engine: profile.split(':').next().unwrap_or(profile),
            voices: AppVoices {
                startup: speech_voice().into(),
                others: files.into_keys().map(|name| (name, name.into())).collect(),
            },
        }
    }
}

pub fn default_profile() -> &'static str {
    #[cfg(windows)]
    return crate::models::POCKET_SPEECH_PROFILE;
    #[cfg(unix)]
    catalog().default_profile
}

pub fn for_app(asked: &[String]) -> Result<&'static str, Option<u64>> {
    #[cfg(windows)]
    return asked
        .iter()
        .any(|id| id == default_profile())
        .then(default_profile)
        .ok_or(None);
    #[cfg(unix)]
    crate::profiles::for_app(asked, crate::profiles::memory())
}

/// The voices an app can get in this run. Its own words never go further than `choose`.
pub struct AppVoices {
    /// The public ID of the voice that speaks unless the app chooses another.
    pub startup: String,
    /// The names an app can use, each with the engine's name for that voice.
    pub others: Vec<(&'static str, String)>,
}

impl AppVoices {
    /// Only the voice that the runner started with.
    pub fn only(startup: &str) -> Self {
        Self {
            startup: startup.into(),
            others: Vec::new(),
        }
    }

    fn find(&self, asked: &str) -> Option<&(&'static str, String)> {
        let mut others = self.others.iter();
        others.find(|(name, _)| name.eq_ignore_ascii_case(asked))
    }

    /// The same ordered list for discovery and inference. The first voice is the default.
    pub fn choices(&self) -> impl Iterator<Item = (String, Option<&str>)> {
        let startup = (
            self.startup.to_ascii_lowercase(),
            self.find(&self.startup).map(|(_, v)| v.as_str()),
        );
        std::iter::once(startup).chain(
            self.others
                .iter()
                .filter(|(name, _)| !name.eq_ignore_ascii_case(&self.startup))
                .map(|(name, voice)| (name.to_ascii_lowercase(), Some(voice.as_str()))),
        )
    }

    /// The engine's name for the voice that the app asked for, `None` for the startup voice.
    /// An error means that this run does not offer it.
    #[allow(clippy::result_unit_err)]
    pub fn choose(&self, asked: &str) -> Result<Option<&str>, ()> {
        match self.find(asked).map(|(_, name)| name.as_str()) {
            Some(name) if !name.eq_ignore_ascii_case(&self.startup) => Ok(Some(name)),
            None if !asked.eq_ignore_ascii_case(&self.startup) => Err(()),
            _ => Ok(None),
        }
    }

    /// The public ID of the voice that speaks for an app that asked for this one, if any. An
    /// accepted voice keeps the name that the app used, because another ID means declined.
    pub fn speaking(&self, asked: Option<&String>) -> String {
        asked
            .and_then(|asked| self.find(asked))
            .map_or_else(|| self.startup.clone(), |(name, _)| name.to_lowercase())
    }
}

#[cfg(all(test, unix))]
#[test]
fn offers_match_the_runtime_components_and_the_bundled_voice() {
    use crate::models::{
        POCKET_SPEECH_PROFILE,
        definitions::{presets, speech_voice},
    };
    let windows = Conversation::windows();
    assert_eq!(windows.profile, POCKET_SPEECH_PROFILE);
    assert_eq!(windows.voices.startup, speech_voice());
    assert!(
        windows
            .voices
            .others
            .iter()
            .any(|(id, _)| *id == speech_voice())
    );
    assert_eq!(
        crate::profiles::for_app(&[default_profile().to_owned()], None),
        Ok(default_profile())
    );
    if cfg!(target_os = "linux") {
        return;
    }
    for preset in presets() {
        let offer = Conversation::app(preset.id);
        assert_eq!(offer.model, preset.llm);
        assert_eq!(offer.tier, preset.tier);
        if let Some(voice) = preset.voice {
            assert!(offer.voices.startup.eq_ignore_ascii_case(voice));
        }
    }
}

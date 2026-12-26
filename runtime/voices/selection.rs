//! Resolve the voices and language of a local session.
use crate::{
    offered::AppVoices,
    profiles::{self, LANGUAGES, OMNIVOICE, Reader, VOXCPM, clones, reader},
    voices as library,
};
use serde_json::json;
use std::{path::Path, process::Command};
/// Language modes are explicit; Pocket profiles name their stock language.
pub(crate) fn language(id: &str) -> &'static str {
    profiles::pocket(id).map_or("English", |(language, _)| language)
}
/// Resolve the voice once, before the checklist, downloads and runner startup.
#[derive(Default)]
pub struct Voices {
    pub(crate) selected: Option<profiles::Voice>,
    /// The extra readers the voice editor needs for this library.
    pub(crate) readers: Vec<&'static str>,
    /// Only a server with a built-in default offers voices to visitors.
    pub public: Option<String>,
}
impl Voices {
    pub fn local(id: &str, selected: Option<profiles::Voice>, cache: &Path) -> Self {
        let mut readers = Vec::new();
        if id == CLONE {
            let cloned = clones(cache);
            let reads = |which| cloned.iter().any(|(_, language)| reader(language) == which);
            readers.push(library::model());
            if reads(Reader::VoxCpm) {
                readers.push(VOXCPM);
            }
            if reads(Reader::OmniVoice) {
                readers.push(OMNIVOICE);
            }
        }
        Self {
            selected,
            readers,
            public: None,
        }
    }

    pub fn serve(
        model: profiles::Model,
        selected: Option<profiles::Voice>,
        language: Option<&str>,
        pipeline: &[String],
        cache: &Path,
    ) -> Self {
        Self {
            public: public_voices(model, selected.as_ref(), language, pipeline, cache),
            selected,
            readers: Vec::new(),
        }
    }

    /// Voices an app can switch to without changing the active language.
    pub fn for_apps(
        &self,
        id: &'static str,
        explicit_language: bool,
        pipeline: &[String],
    ) -> AppVoices {
        let model = profiles::Model(id);
        let selected = self.selected.as_ref();
        let language = selected
            .filter(|_| explicit_language)
            .map(|(_, title)| *title);
        let listed = public_voices(model, selected, language, pipeline, Path::new(""));
        let listed: serde_json::Value = listed.map_or(json!(null), |list| {
            serde_json::from_str(&list).expect("a voice list is JSON")
        });
        let startup = &listed["voices"][0];
        // A clone, a recording and a voice that only pipeline options name have no language here.
        let Some(language) = startup["languages"][0]["title"].as_str() else {
            return AppVoices::only("custom");
        };
        let startup = match startup["id"].as_str() {
            Some(name) if name != "default" => name,
            _ => profiles::pocket(id).map_or("default", |(_, voice)| voice),
        };
        let catalog = profiles::catalog();
        let names: Vec<&str> = match id.split(':').next() {
            // This option changes the language of every Kokoro voice.
            Some("kokoro") if pipeline_option(pipeline, "kokoro_lang_code").is_none() => {
                catalog.kokoro.clone()
            }
            Some("kitten-tts") => profiles::KITTEN_VOICES
                .iter()
                .flat_map(|(name, id)| [*name, *id])
                .collect(),
            Some("phonon") => catalog.phonon.iter().map(|voice| voice.name).collect(),
            _ => Vec::new(),
        };
        let offered = |name| {
            let (_, voice) = model.voiced(Some(name), None, Path::new("")).ok()?;
            let (voice, speaks) = voice?;
            (speaks == language).then_some((name, voice))
        };
        AppVoices {
            startup: startup.into(),
            others: names.into_iter().filter_map(offered).collect(),
        }
    }
}

fn pipeline_option<'a>(pipeline: &'a [String], name: &str) -> Option<&'a str> {
    pipeline.iter().enumerate().rev().find_map(|(i, arg)| {
        let flag = arg.strip_prefix("--")?;
        let (key, value) = match flag.split_once('=') {
            Some(pair) => pair,
            None => (flag, pipeline.get(i + 1)?.as_str()),
        };
        // The Linux runner accepts hyphens, underscores and unambiguous prefixes.
        (!key.is_empty() && name.starts_with(&key.replace('-', "_"))).then_some(value)
    })
}

/// Pipeline flags follow --voice. Keep the original arguments and downloads, but
/// publish only speakers the active synthesizer can actually select.
fn public_voices(
    model: profiles::Model,
    selected: Option<&profiles::Voice>,
    language: Option<&str>,
    pipeline: &[String],
    cache: &Path,
) -> Option<String> {
    let id = model.id();
    let option = |name: &str| pipeline_option(pipeline, name);
    let family = id.split(':').next()?;
    let preset = match family {
        "kitten-tts" => "kitten",
        "pocket-tts" => "pocket",
        "mms-tts" => "facebookMMS",
        other => other,
    };
    let active = option("tts").unwrap_or(preset);
    // A reference or voice file is not a public speaker. Never copy a path or
    // arbitrary model-specific name into the response or the public catalog.
    let private = match active {
        "qwen3" => option("qwen3_tts_ref_audio").or_else(|| option("qwen3_tts_ref_spk")),
        "omnivoice" => option("omnivoice_ref_audio")
            .or_else(|| option("omnivoice_ref_voices_dir"))
            .or_else(|| option("omnivoice_voice_clone_prompt")),
        "pocket" => {
            option("pocket_tts_voice").filter(|name| !profiles::catalog().pocket.contains(name))
        }
        "drama3" => option("drama3_ref_audio"),
        "irodori" => option("irodori_ref_audio"),
        _ => None,
    };
    if private.is_some() {
        return None;
    }
    let prefix = match active {
        "phonon" | "supertonic" | "pocket" => format!("{active}_tts"),
        _ => active.to_owned(),
    };
    let custom =
        || json!({"voices":[{"id":"default","name":"Default","languages":[]}]}).to_string();
    if active != preset || option(&format!("{prefix}_model_name")).is_some() {
        return Some(custom());
    }
    let Some(name) = option(&format!("{prefix}_voice")) else {
        return Some(voices(id, selected));
    };
    let choice = model
        .voiced(Some(name), language, cache)
        .ok()
        .and_then(|(_, voice)| voice);
    Some(
        choice
            .as_ref()
            .map_or_else(custom, |voice| voices(id, Some(voice))),
    )
}

/// The speaker available for standalone file requests on a fixed service.
pub fn voices(id: &str, voice: Option<&profiles::Voice>) -> String {
    let (name, title) = voice.map_or(("Default", language(id)), |(name, title)| {
        (name.as_str(), *title)
    });
    let code = LANGUAGES
        .iter()
        .chain(&profiles::SUPERTONIC_LANGUAGES)
        .find(|(_, speaks)| *speaks == title)
        .map_or("en", |(code, _)| *code);
    json!({"voices":[{"id":name.to_lowercase(),"name":name,"languages":[{"code":code,"title":title}]}]}).to_string()
}

pub fn uses_packaged_llm(pipeline: &[String]) -> bool {
    [
        "llm_backend",
        "model_name",
        "base_url",
        "responses_api_base_url",
        "responses_api_stream",
    ]
    .iter()
    .all(|name| pipeline_option(pipeline, name).is_none())
}

impl Voices {
    pub fn configure(
        &self,
        command: &mut Command,
        id: &'static str,
        explicit_language: bool,
        pipeline: &[String],
    ) {
        // Never inherit a library, a reader, a default or a private Link from the shell.
        for key in [
            "BOUBOU_LINK_KEY",
            "BOUBOU_BIN",
            "BOUBOU_KEY",
            "BOUBOU_VOICES_DIR",
            "BOUBOU_VOICES",
            "BOUBOU_PUBLIC_VOICES",
            "BOUBOU_REALTIME_VOICES",
            "BOUBOU_VOICE",
            "BOUBOU_CLONER",
            "BOUBOU_VOXCPM",
            "BOUBOU_OMNIVOICE",
            "BOUBOU_SHARED_VOICE",
            "BOUBOU_REPLY_LANGUAGE",
        ] {
            command.env_remove(key);
        }
        // Give the reader the same default and IDs the gateway lists.
        if let Some(list) = &self.public {
            command.env("BOUBOU_PUBLIC_VOICES", list);
            let offered = self.for_apps(id, explicit_language, pipeline);
            if offered.startup != "custom" {
                let choices = offered.choices().collect::<Vec<_>>();
                command.env("BOUBOU_REALTIME_VOICES", json!(choices).to_string());
            }
        }
        if let Some(voice) = &self.selected {
            command
                .args(speech(id, voice))
                .env("BOUBOU_REPLY_LANGUAGE", voice.1);
        }
        command.args(pipeline);
    }
}

/// Linux runner flags for the selected speaker.
fn speech(id: &str, voice: &profiles::Voice) -> Vec<String> {
    let (name, language) = (voice.0.as_str(), voice.1);
    let options = if id.starts_with("kokoro:") {
        // A Kokoro voice's first letter is its language code.
        vec!["--kokoro_voice", name, "--kokoro_lang_code", &name[..1]]
    } else if id.starts_with("kitten-tts:") {
        vec!["--kitten_voice", name]
    } else if id.starts_with("pocket-tts:") {
        // The SDK finds a preset's voice state for the profile's config in the pinned snapshot.
        vec!["--pocket_tts_voice", name]
    } else if id.starts_with("phonon:") {
        vec!["--phonon_tts_voice", name]
    } else if id.starts_with("supertonic:") {
        let code = profiles::SUPERTONIC_LANGUAGES
            .iter()
            .find(|(_, speaks)| *speaks == language)
            .map_or("en", |(code, _)| *code);
        // Upstream reads each reply in the language Parakeet heard, and in this one when it
        // could not tell.
        vec![
            "--supertonic_tts_voice",
            name,
            "--supertonic_tts_lang",
            code,
        ]
    } else {
        Vec::new()
    };
    options.into_iter().map(String::from).collect()
}

/// The Mac voice editor transcribes uploaded clips with its own Whisper export.
pub const CLONE: &str = "qwen3-tts:clone";

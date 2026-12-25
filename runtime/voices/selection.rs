//! Resolve the voices and language of a local session.
use crate::{
    offered::AppVoices,
    profiles::{self, LANGUAGES, OMNIVOICE, Reader, VOXCPM, base, clones, reader, whisper},
    voices as library,
};
use anyhow::{Context, Result};
use serde_json::json;
use std::{path::Path, process::Command, sync::Arc};
/// Language modes are explicit; Pocket profiles name their stock language.
pub(crate) fn language(id: &str) -> String {
    if whisper(id) {
        // Kokoro's Whisper entry speaks any of its languages; the others were tested in these two.
        let kokoro = id.starts_with("kokoro:");
        return if kokoro {
            "Multilingual (Whisper)"
        } else {
            "Chinese / English (Whisper)"
        }
        .into();
    }
    let Some(config) = id.strip_prefix("pocket-tts:") else {
        return "English".into();
    };
    let mut name = config.split('_').next().unwrap_or(config).chars();
    name.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(name).collect()
    })
}
/// Resolve the voice once, before the checklist, downloads and runner startup.
#[derive(Default)]
pub struct Voices {
    pub(crate) selected: Option<profiles::Voice>,
    /// Environment variable and weight profile for each local reader.
    pub(crate) readers: Vec<(&'static str, &'static str)>,
    /// Only a server with a built-in default offers voices to visitors.
    pub public: Option<String>,
    /// The private voice that a server offers to clients with the key.
    pub share: Option<Arc<library::Share>>,
}

impl Voices {
    pub fn local(id: &str, selected: Option<profiles::Voice>, cache: &Path) -> Self {
        let mut readers = Vec::new();
        if id == CLONE || base(id).is_some() {
            let cloned = clones(cache);
            let reads = |which| cloned.iter().any(|(_, language)| reader(language) == which);
            let cloner = if id == CLONE {
                base(library::model())
            } else {
                base(id).filter(|_| reads(Reader::Qwen))
            };
            if let Some(profile) = cloner {
                readers.push(("BOUBOU_CLONER", profile));
            }
            if reads(Reader::VoxCpm) {
                readers.push(("BOUBOU_VOXCPM", VOXCPM));
            }
            if reads(Reader::OmniVoice) {
                readers.push(("BOUBOU_OMNIVOICE", OMNIVOICE));
            }
        }
        Self {
            selected,
            readers,
            public: None,
            share: None,
        }
    }

    /// Says on stderr which weights of the profile `id` and of the readers of cloned voices allow
    /// noncommercial use only, before they are downloaded or loaded. It asks nothing.
    pub fn show_terms(&self, id: &str) {
        for notice in self.terms(id) {
            eprintln!("{notice}");
        }
    }

    pub(crate) fn terms(&self, id: &str) -> Vec<String> {
        // The page fetches OmniVoice later, once a voice in one of its languages first speaks.
        if id == CLONE {
            return profiles::noncommercial(OMNIVOICE)
                .map(|weights| format!("OmniVoice reads some languages. {}", weights.notice()))
                .into_iter()
                .collect();
        }
        std::iter::once(id)
            .chain(self.readers.iter().map(|(_, profile)| *profile))
            .filter_map(profiles::noncommercial)
            .map(profiles::Weights::notice)
            .collect()
    }

    pub fn serve(
        model: profiles::Model,
        selected: Option<profiles::Voice>,
        language: Option<&str>,
        pipeline: &[String],
        cache: &Path,
    ) -> Self {
        // Never consult the folder again. A renamed or removed entry is still private.
        // Keep the chosen recognizer, but don't configure a clone even for warmup.
        if model.library_voice(selected.as_ref().map(|(name, _)| name.as_str())) {
            return Self::default();
        }
        Self {
            public: public_voices(model, selected.as_ref(), language, pipeline, cache),
            selected,
            readers: Vec::new(),
            share: None,
        }
    }

    /// Adds the private `voice` to what a server with the model `id` offers, and what reads it.
    pub fn share(mut self, id: &str, voice: &library::Pinned) -> Result<Self> {
        let base = base(id).context("This model cannot read a cloned voice.")?;
        self.readers.push(match voice.reader {
            Reader::Qwen => ("BOUBOU_CLONER", base),
            Reader::VoxCpm => ("BOUBOU_VOXCPM", VOXCPM),
            Reader::OmniVoice => ("BOUBOU_OMNIVOICE", OMNIVOICE),
        });
        self.share = Some(Arc::new(library::Share::new(voice)?));
        Ok(self)
    }

    /// The voices that an app on the private link can choose. Qwen3-TTS, Kokoro, KittenTTS and
    /// Phonon take a voice for one session. Every other engine keeps the one it started with.
    pub fn for_apps(
        &self,
        id: &'static str,
        explicit_language: bool,
        pipeline: &[String],
    ) -> AppVoices {
        let model = profiles::Model(id);
        let selected = self.selected.as_ref();
        let listed = if model.library_voice(selected.map(|(name, _)| name.as_str())) {
            None
        } else {
            let language = selected
                .filter(|_| explicit_language)
                .map(|(_, title)| *title);
            public_voices(model, selected, language, pipeline, Path::new(""))
        };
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
            Some("qwen3-tts") => {
                return AppVoices {
                    startup: startup.into(),
                    others: profiles::VOICES.map(|(name, _)| (name, name.into())).into(),
                };
            }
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
            let (found, voice) = model.voiced(Some(name), None, Path::new("")).ok()?;
            let (voice, speaks) = voice?;
            (found.id() == id && speaks == language).then_some((name, voice))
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
        // Both runners accept hyphens, underscores and unambiguous prefixes.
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
        "qwen3-tts" => "qwen3",
        "kitten-tts" => "kitten",
        "pocket-tts" => "pocket",
        "chattts" => "chatTTS",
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
        "qwen3" | "phonon" | "supertonic" | "pocket" => format!("{active}_tts"),
        _ => active.to_owned(),
    };
    let custom =
        || json!({"voices":[{"id":"default","name":"Default","languages":[]}]}).to_string();
    if active != preset || option(&format!("{prefix}_model_name")).is_some() {
        return Some(custom());
    }
    let field = if active == "qwen3" {
        "speaker"
    } else {
        "voice"
    };
    let Some(name) = option(&format!("{prefix}_{field}")) else {
        return Some(voices(id, selected));
    };
    // A raw Qwen speaker option doesn't change the recognizer or name a clone.
    let choice = if active == "qwen3" {
        profiles::VOICES
            .into_iter()
            .find(|(speaker, _)| speaker.eq_ignore_ascii_case(name))
            .map(|(speaker, own)| {
                (
                    speaker.to_owned(),
                    selected.filter(|_| language.is_some()).map_or(own, |v| v.1),
                )
            })
    } else {
        model
            .voiced(Some(name), language, cache)
            .ok()
            .and_then(|(_, voice)| voice)
    };
    Some(
        choice
            .as_ref()
            .map_or_else(custom, |voice| voices(id, Some(voice))),
    )
}

/// What `GET /v1/audio/voices` answers for a model: the voices a text to read aloud can name,
/// first the one that reads when none is named. Qwen3-TTS offers its built-in speakers.
/// Every other model offers the one voice it starts with.
pub fn voices(id: &str, voice: Option<&profiles::Voice>) -> String {
    let named = |name: &str, speaks: &[&str]| {
        let languages: Vec<_> = speaks
            .iter()
            .map(|&title| {
                let mut codes = LANGUAGES.iter().chain(&profiles::SUPERTONIC_LANGUAGES);
                let code = codes.find(|(_, speaks)| *speaks == title);
                json!({"code": code.map_or("en", |(code, _)| *code), "title": title})
            })
            .collect();
        json!({"id": name.to_lowercase(), "name": name, "languages": languages})
    };
    let voices: Vec<_> = if id.starts_with("qwen3-tts:") {
        // The speaker the runner starts this entry with, unless --voice names another.
        let own = voice.map_or(if whisper(id) { "Vivian" } else { "Aiden" }, |voice| {
            &voice.0
        });
        let mut speakers = profiles::VOICES;
        speakers.sort_by_key(|(name, _)| *name != own);
        speakers
            .iter()
            .map(|(name, speaks)| match voice {
                // The speaker that speaks first does so in the language --language named.
                Some((first, language)) if first == name => named(name, &[language]),
                _ => named(name, &[speaks]),
            })
            .collect()
    } else if let Some((name, speaks)) = voice {
        // The Kokoro, KittenTTS or Supertonic voice that --voice named.
        vec![named(name, &[speaks])]
    } else if id == "chattts:whisper" {
        vec![named("Default", &["Chinese", "English"])]
    } else {
        // Kokoro's Whisper entry starts as its Parakeet entry does, in English.
        let speaks = if whisper(id) {
            "English".into()
        } else {
            language(id)
        };
        vec![named("Default", &[&speaks])]
    };
    json!({ "voices": voices }).to_string()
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
        cache: &Path,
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
            "BOUBOU_TYPED_ONLY",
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
        command.envs(self.readers.iter().copied());
        if let Some(share) = &self.share {
            // Only this voice. The runner learns of no folder.
            command.env("BOUBOU_SHARED_VOICE", &share.runner);
        } else if !self.readers.is_empty() {
            command.env("BOUBOU_VOICES", library::folder(cache));
        }
        if let Some(voice) = &self.selected {
            if id.starts_with("qwen3-tts:") && !library::built_in(&voice.0) {
                command.env("BOUBOU_VOICE", &voice.0);
            }
            let (options, language) = speech(id, voice, explicit_language);
            command.args(options);
            if let Some(language) = language {
                command.env("BOUBOU_REPLY_LANGUAGE", language);
            }
        }
        command.args(pipeline);
        // Pipeline options may replace the recognizer.
        allow_language_hint(command, pipeline.is_empty() && whisper(id));
    }
}

/// The speech options and any fixed reply language that replaces the profile's default.
pub fn speech(
    id: &str,
    voice: &profiles::Voice,
    explicit_language: bool,
) -> (Vec<String>, Option<&'static str>) {
    let (name, language) = (voice.0.as_str(), voice.1);
    let lowercase = language.to_lowercase();
    let mut reply = Some(language);
    let options = if id.starts_with("kokoro:") {
        // On Whisper, Kokoro switches voices with the speaker's language.
        if whisper(id) {
            reply = None;
        }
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
        // The runner finds a cloned voice by its name instead of a speaker option.
        let mut options = Vec::new();
        if library::built_in(name) {
            options.extend(["--qwen3_tts_speaker", name]);
        }
        if explicit_language {
            options.extend(["--qwen3_tts_language", &lowercase]);
        } else if reader(language) == Reader::Qwen {
            // Qwen speakers follow the profile unless --language was given. A clone read
            // by VoxCPM2 or OmniVoice always needs its own language.
            reply = None;
        }
        options
    };
    (options.into_iter().map(String::from).collect(), reply)
}

/// What `boubou clone` prepares: Qwen3-TTS 0.6B Base weights, which clone, and Whisper, which
/// writes down what an uploaded clip says.
pub const CLONE: &str = "qwen3-tts:clone";

/// Gives the runner the codes that discovery lists, so it takes a language hint exactly when
/// discovery says so.
pub(crate) fn allow_language_hint(command: &mut Command, whisper: bool) {
    if whisper {
        let codes = LANGUAGES.map(|(code, _)| code).join(" ");
        command.env("BOUBOU_LANGUAGE_CODES", codes);
    } else {
        command.env_remove("BOUBOU_LANGUAGE_CODES");
    }
}

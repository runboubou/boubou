use super::*;
use crate::voices as library;

#[test]
fn a_model_lists_the_voices_a_text_can_name_with_its_own_first() {
    assert_eq!(
        voices("pocket-tts:french_24l", None),
        r#"{"voices":[{"id":"default","languages":[{"code":"fr","title":"French"}],"name":"Default"}]}"#
    );
    // Supertonic lists the voice --voice named, in the language --language named.
    assert_eq!(
        voices("supertonic:3", Some(&("F1".into(), "Swedish"))),
        r#"{"voices":[{"id":"f1","languages":[{"code":"sv","title":"Swedish"}],"name":"F1"}]}"#
    );
    // Kokoro lists the voice --voice named, in that voice's language.
    assert_eq!(
        voices("kokoro:82m", Some(&("ef_dora".into(), "Spanish"))),
        r#"{"voices":[{"id":"ef_dora","languages":[{"code":"es","title":"Spanish"}],"name":"ef_dora"}]}"#
    );
}

#[test]
fn public_voices_follow_the_final_active_speaker_without_rewriting_startup() {
    let cache = env::temp_dir().join(format!("boubou-speakers-{}", std::process::id()));
    let catalog = |id, voice, language, pipeline: &str| {
        let (model, selected) = profiles::Model(id).voiced(voice, language, &cache).unwrap();
        let args = shlex::split(pipeline).unwrap();
        let setup = Voices::serve(model, selected.clone(), language, &args, &cache);
        assert_eq!(setup.selected, selected);
        let mut worker = Command::new("python3");
        setup.configure(&mut worker, model.id(), language.is_some(), &args);
        let listed = setup.public.unwrap();
        assert!(worker.get_envs().any(|(key, value)| {
            key == "BOUBOU_PUBLIC_VOICES" && value == Some(listed.as_ref())
        }));
        serde_json::from_str::<serde_json::Value>(&listed).unwrap()["voices"].clone()
    };
    let kitten = "kitten-tts:nano-0.8-int8";
    let args = "--kitten_voice Leo --kitten-voice=Luna";
    let list = catalog(kitten, Some("Kiki"), None, args);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], "luna");
    let args = "--kitten_voice Leo --kitten-voic=Luna";
    assert_eq!(catalog(kitten, None, None, args)[0]["id"], "luna");
    let args = "--tts=kitten --qwen3-tts-speaker Vivian --stt whisper";
    assert_eq!(catalog(kitten, Some("Kiki"), None, args)[0]["id"], "kiki");
    for (id, args, expected) in [
        (kitten, "--kitten_voice expr-voice-3-f", "luna"),
        (
            "kitten-tts:mini-0.1",
            "--kitten-voice expr-voice-3-f",
            "expr-voice-3-f",
        ),
        ("kokoro:82m", "--kokoro_voice ef_dora", "ef_dora"),
        ("pocket-tts:french_24l", "--pocket-tts-voice lola", "lola"),
        ("supertonic:3", "--supertonic_tts_voice F2", "f2"),
        (
            "phonon:31m-en",
            "--phonon-tts-voice 'Old Mortlake'",
            "old mortlake",
        ),
    ] {
        let list = catalog(id, None, None, args);
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["id"], expected);
    }
    assert!(!cache.exists());
}

#[test]
fn pipeline_overrides_cannot_publish_paths_or_inherit_another_models_speakers() {
    let model = profiles::Model("kokoro:82m");
    let cache = env::temp_dir().join(format!("boubou-speaker-paths-{}", std::process::id()));
    let list = |options: &str| {
        let args = shlex::split(options).unwrap();
        Voices::serve(model, None, None, &args, &cache).public
    };
    for args in [
        "--tts kitten --kitten_voice Luna",
        "--kokoro-model-name=/other/model --kokoro_voice private",
        "--kokoro_voice private",
    ] {
        let body: serde_json::Value = serde_json::from_str(&list(args).unwrap()).unwrap();
        assert_eq!(
            body["voices"],
            json!([{"id":"default","name":"Default","languages":[]}])
        );
    }
    assert!(list("--tts qwen3 --qwen3_tts_ref_audio /private.wav").is_none());
    assert!(list("--tts=pocket --pocket-tts-voice=/private.wav").is_none());
    assert!(list("--tts omnivoice --omnivoice_voice_clone_prompt private").is_none());
    assert!(
        list("--pocket_tts_voice /private.wav")
            .unwrap()
            .contains("English")
    );
    assert!(!cache.exists());
}

#[test]
fn an_app_gets_only_voices_that_the_running_model_can_change_to() {
    let cache = env::temp_dir().join(format!("boubou-app-voices-{}", std::process::id()));
    let voices = |id, voice, language, pipeline: &str| {
        let (model, selected) = profiles::Model(id).voiced(voice, language, &cache).unwrap();
        let args = shlex::split(pipeline).unwrap();
        Voices::local(model.id(), selected, &cache).for_apps(model.id(), language.is_some(), &args)
    };
    let kitten = "kitten-tts:nano-0.8-int8";
    let kittens = profiles::KITTEN_VOICES.len() * 2;
    let catalog = profiles::catalog();
    let kokoro = |codes: &[char]| {
        catalog
            .kokoro
            .iter()
            .filter(|name| name.starts_with(codes))
            .count()
    };
    let en = kokoro(&['a', 'b']);
    let es = kokoro(&['e']);
    let phonon = catalog.phonon.len();
    for (id, voice, language, pipeline, startup, count) in [
        // Only the voices of the language that the run speaks, British English included.
        ("kokoro:82m", None, None, "", "default", en),
        ("kokoro:82m", Some("bf_emma"), None, "", "bf_emma", en),
        ("kokoro:82m", Some("ef_dora"), None, "", "ef_dora", es),
        (
            "kokoro:82m",
            None,
            None,
            "--kokoro_lang_code e",
            "default",
            0,
        ),
        // Each by its name and by its ID.
        (kitten, None, None, "", "default", kittens),
        (
            kitten,
            Some("Kiki"),
            None,
            "--kitten-voice=Luna",
            "luna",
            kittens,
        ),
        ("phonon:31m-en", None, None, "", "default", phonon),
        // These speak with the voice they started with, whatever a session asks for.
        ("pocket-tts:english_2026-10", None, None, "", "alba", 0),
        ("pocket-tts:french_24l", None, None, "", "estelle", 0),
        ("pocket-tts:french", Some("lola"), None, "", "lola", 0),
        ("supertonic:3", Some("f2"), Some("fr"), "", "f2", 0),
        ("mms-tts:eng", None, None, "", "default", 0),
        // Neither a name nor a path of the person's own.
        ("kokoro:82m", None, None, "--tts=kitten", "custom", 0),
        (
            "kokoro:82m",
            None,
            None,
            "--kokoro_voice /a.pt",
            "custom",
            0,
        ),
        (
            "pocket-tts:dutch",
            None,
            None,
            "--pocket_tts_voice /a.wav",
            "custom",
            0,
        ),
    ] {
        let voices = voices(id, voice, language, pipeline);
        let case = format!("{id} {voice:?} {pipeline}");
        assert_eq!(voices.startup, startup, "{case}");
        assert_eq!(voices.others.len(), count, "{case}: {:?}", voices.others);
    }
    // The engine gets its own name for each.
    let others = voices(kitten, None, None, "").others;
    assert!(others.contains(&("Luna", "Luna".into())));
    assert!(others.contains(&("expr-voice-3-f", "Luna".into())));
    let others = voices("kitten-tts:mini-0.1", None, None, "").others;
    assert!(others.contains(&("Luna", "expr-voice-3-f".into())));
    // The app gets back the name it used, also for the voice that already speaks.
    for id in [kitten, "kitten-tts:mini-0.1"] {
        for startup in [None, Some("Luna")] {
            let voices = voices(id, startup, None, "");
            for asked in ["Luna", "EXPR-voice-3-f"] {
                let speaking = voices.speaking(Some(&asked.into()));
                assert_eq!(speaking, asked.to_lowercase(), "{id} {startup:?}");
            }
        }
    }
    assert!(!cache.exists());
}

#[test]
fn the_editor_agrees_with_the_library_on_voice_names() {
    let cache = env::temp_dir().join(format!("boubou-private-{}", std::process::id()));
    let folder = cache.join("voices");
    library::keep(&folder, "sample", "th");
    let mut command = Command::new("python3");
    command
        .args([
            "-I",
            "-B",
            "-c",
            r#"
import json, runpy, sys
from pathlib import Path

entry, folder, speakers = sys.argv[1:4]
local = runpy.run_path(entry)
assert local["SPEAKERS"] == {s.lower(): s for s in json.loads(speakers)}
expected = (str((Path(folder) / "sample.wav").resolve()), "Hello.", "th")
assert local["cloned"]("sample") == expected
"#,
            "../engines/mac.py",
        ])
        .arg(&folder)
        .arg(serde_json::to_string(&profiles::VOICES.map(|(name, _)| name)).unwrap());
    command.env("BOUBOU_VOICES", &folder);
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn the_private_worker_accepts_a_shared_voice_as_boubou_pins_it() {
    let cache = env::temp_dir().join(format!("boubou-share-{}", std::process::id()));
    let folder = cache.join("voices");
    for (code, title) in [("de", "german"), ("ja", "japanese"), ("zh", "chinese")] {
        library::keep(&folder, "granny", code);
        let registry = library::registry::Registry::default();
        let reg = registry
            .enroll(
                &fs::read(folder.join("granny.wav")).unwrap(),
                "Hello.",
                code,
            )
            .unwrap();
        let share = registry.get(&reg.id, &reg.token).unwrap();
        let output = Command::new("python3")
            .args([
                "-I",
                "-B",
                "-c",
                r#"
import json, runpy, sys, tempfile
from pathlib import Path

entry, pinned, folder = sys.argv[1:]
with tempfile.TemporaryDirectory() as work:
    shared = runpy.run_path(entry)["Shared"](json.loads(pinned), work)
    recording, *words = shared.open()
    assert Path(recording).read_bytes() == Path(folder, "granny.wav").read_bytes()
    print(shared.id, *words, shared.language)
"#,
                "../engines/boubou_speech_api.py",
                &share.runner,
            ])
            .arg(&folder)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("{} Hello. {code} {title}\n", reg.id),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn explicit_voices_reach_the_linux_runner() -> Result<()> {
    let cache = Path::new("");
    for (id, expected) in [
        ("pocket-tts:english_2026-10", "marius"),
        ("kokoro:82m", "bf_emma"),
    ] {
        let model = profiles::Model(id);
        let (_, selected) = model.voiced(Some(expected), None, cache)?;
        let voices = Voices::serve(model, selected, None, &[], cache);
        if let Some((_, stock)) = profiles::pocket(id) {
            assert_ne!(stock, expected);
            assert_eq!(
                owners(id, &voices),
                [id.to_owned(), format!("{id}/{expected}")]
            );
        }
        let mut worker = Command::new("python3");
        worker.args(["-I", "-B", "-c", r#"
import json, os, runpy, sys, tempfile
from pathlib import Path

profile, expected, *extra = sys.argv[1:]
assert json.loads(os.environ["BOUBOU_PUBLIC_VOICES"])["voices"][0]["id"] == expected
assert not set(os.environ).intersection({"BOUBOU_KEY", "BOUBOU_LINK_KEY", "BOUBOU_VOICE", "BOUBOU_VOICES"})
cuda = runpy.run_path("../engines/cuda.py")
option = cuda["voice"].option
pocket = profile.startswith("pocket-tts:")
def asset(repo, name="config.json"):
    return f"hub/{repo}/snapshots/pinned/{name}"

with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    files = [asset(cuda["LLM"], "model.gguf"),
             asset("models--kyutai--pocket-tts-without-voice-cloning",
                   "languages/english_2026-10/embeddings/alba.safetensors") if pocket else
             asset("models--hexgrad--Kokoro-82M")]
    manifest = root / "models.json"
    manifest.write_text(json.dumps([dict(path=path, profiles=[profile]) for path in files]))
    options, _ = cuda["arguments"](profile, root / "cache", manifest, root)
    flag = "--pocket-tts-voice" if pocket else "--kokoro-voice"
    assert sum(arg.replace("_", "-") == flag for arg in options) == 1
    assert sum(arg.replace("_", "-") == flag for arg in extra) == 1
    assert option([*options, *extra], flag) == expected
    if not pocket:
        assert option([*options, *extra], "--kokoro-lang-code") == expected[0]
"#, id, expected]);
        for key in [
            "BOUBOU_KEY",
            "BOUBOU_LINK_KEY",
            "BOUBOU_VOICE",
            "BOUBOU_VOICES",
        ] {
            worker.env(key, "private");
        }
        voices.configure(&mut worker, id, false, &[]);
        let output = worker.output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

#[test]
fn a_voice_reaches_the_pipeline_with_its_language() {
    let cache = std::env::temp_dir().join(format!("boubou-speech-{}", std::process::id()));
    let options = |id, name, language, expected| {
        let (model, voice) = profiles::Model(id)
            .voiced(Some(name), language, &cache)
            .unwrap();
        let mut worker = Command::new("python3");
        let voices = Voices::serve(model, voice, language, &[], &cache);
        voices.configure(&mut worker, id, language.is_some(), &[]);
        let reply = worker
            .get_envs()
            .find(|(k, _)| *k == "BOUBOU_REPLY_LANGUAGE")
            .unwrap()
            .1;
        assert_eq!(reply.and_then(OsStr::to_str), expected, "{id} {name}");
        worker
            .get_args()
            .map(|arg| arg.to_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        options("kokoro:82m", "ef_dora", None, Some("Spanish")),
        ["--kokoro_voice", "ef_dora", "--kokoro_lang_code", "e"]
    );
    assert_eq!(
        options("kitten-tts:mini-0.8", "Luna", None, Some("English")),
        ["--kitten_voice", "Luna"]
    );
    assert_eq!(
        options("pocket-tts:french_24l", "lola", None, Some("French")),
        ["--pocket_tts_voice", "lola"]
    );
    assert_eq!(
        options("phonon:31m-en", "Old Mortlake", None, Some("English")),
        ["--phonon_tts_voice", "Old Mortlake"]
    );
    assert_eq!(
        options("supertonic:3", "F1", None, Some("English")),
        [
            "--supertonic_tts_voice",
            "F1",
            "--supertonic_tts_lang",
            "en"
        ]
    );
    assert_eq!(
        options("supertonic:3", "M2", Some("sv"), Some("Swedish")),
        [
            "--supertonic_tts_voice",
            "M2",
            "--supertonic_tts_lang",
            "sv"
        ]
    );
}

#[test]
fn the_editor_prepares_only_readers_needed_by_the_local_library() {
    let cache = std::env::temp_dir().join(format!("boubou-clones-{}", std::process::id()));
    let local = |id| owners(id, &Voices::local(id, None, &cache));
    let base = library::model();
    assert_eq!(local(CLONE), [CLONE, base]);
    let voices = cache.join("voices");
    library::keep(&voices, "mom", "zh");
    library::keep(&voices, "dad", "en");
    // Half-written, in a language no model here speaks, not a name the page gives, or words
    // without a recording.
    library::keep(&voices, "pet", "zu");
    fs::copy(voices.join("dad.json"), voices.join(".kid.json")).unwrap();
    fs::copy(voices.join("dad.json"), voices.join("Big.json")).unwrap();
    fs::copy(voices.join("dad.json"), voices.join("gone.json")).unwrap();
    let both = vec![("dad".into(), "English"), ("mom".into(), "Chinese")];
    assert_eq!(clones(&cache), both);
    // A renamed recording is its voice under the new name, without another step.
    fs::rename(voices.join("mom.wav"), voices.join("mother.wav")).unwrap();
    let renamed = vec![("dad".into(), "English"), ("mother".into(), "Chinese")];
    assert_eq!(clones(&cache), renamed);
    fs::rename(voices.join("mother.wav"), voices.join("mom.wav")).unwrap();
    fs::rename(voices.join("mother.json"), voices.join("mom.json")).unwrap();
    assert_eq!(clones(&cache), both);
    assert_eq!(local(CLONE), [CLONE, base]);
    library::keep(&voices, "nok", "th");
    assert_eq!(clones(&cache)[2], ("nok".into(), "Thai"));
    assert_eq!(local(CLONE), [CLONE, base, VOXCPM]);
    assert_eq!(local("kokoro:82m"), ["kokoro:82m"]);
    library::keep(&voices, "kat", "yue");
    assert!(clones(&cache).contains(&("kat".into(), "Cantonese")));
    assert_eq!(local(CLONE), [CLONE, base, VOXCPM, OMNIVOICE]);
    assert_eq!(
        ["Chinese", "Thai", "Cantonese"].map(reader),
        [Reader::Qwen, Reader::VoxCpm, Reader::OmniVoice]
    );
    // Every language Whisper hears has a title, and each reader the share it was given.
    let readers = LANGUAGES.map(|(_, title)| reader(title));
    let count = |which| readers.iter().filter(|r| **r == which).count();
    assert_eq!(
        [Reader::Qwen, Reader::VoxCpm, Reader::OmniVoice].map(count),
        [10, 20, 70]
    );
    let codes: std::collections::HashSet<_> = LANGUAGES.iter().map(|(code, _)| code).collect();
    assert_eq!(codes.len(), 100);
    fs::remove_dir_all(&cache).unwrap();
}

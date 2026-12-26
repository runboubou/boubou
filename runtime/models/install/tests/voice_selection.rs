use super::*;
use crate::voices as library;

#[test]
fn a_model_lists_the_voices_a_text_can_name_with_its_own_first() {
    let ids = |id, voice: Option<(&str, &'static str)>| {
        let voice = voice.map(|(name, speaks)| (name.to_owned(), speaks));
        let listed = voices(id, voice.as_ref());
        let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
        let voices = listed["voices"].as_array().unwrap().iter();
        let ids = voices.map(|voice| voice["id"].as_str().unwrap().to_owned());
        ids.collect::<Vec<_>>()
    };
    let small = "qwen3-tts:0.6b-customvoice";
    let whisper = "qwen3-tts:0.6b-customvoice-whisper";
    assert_eq!(ids(small, None).len(), profiles::VOICES.len());
    assert_eq!(ids(small, None)[..3], ["aiden", "ryan", "ono_anna"]);
    assert_eq!(ids(whisper, None)[..2], ["vivian", "aiden"]);
    let anna = ids(whisper, Some(("Ono_Anna", "Japanese")));
    assert_eq!(anna[..3], ["ono_anna", "aiden", "ryan"]);
    assert_eq!(
        voices(whisper, None).split_once(',').unwrap().0,
        r#"{"voices":[{"id":"vivian""#
    );
    assert!(voices(whisper, None).contains(
        r#"{"id":"ono_anna","languages":[{"code":"ja","title":"Japanese"}],"name":"Ono_Anna"}"#
    ));
    assert_eq!(
        voices("pocket-tts:french_24l", None),
        r#"{"voices":[{"id":"default","languages":[{"code":"fr","title":"French"}],"name":"Default"}]}"#
    );
    let both = r#""languages":[{"code":"zh","title":"Chinese"},{"code":"en","title":"English"}]"#;
    assert!(voices("chattts:whisper", None).contains(both));
    assert_eq!(ids("kokoro:82m", None), ["default"]);
    assert_eq!(
        voices("kokoro:82m-whisper", None),
        voices("kokoro:82m", None)
    );
    assert_eq!(
        voices("kokoro:82m-whisper", Some(&("hf_alpha".into(), "Hindi"))),
        r#"{"voices":[{"id":"hf_alpha","languages":[{"code":"hi","title":"Hindi"}],"name":"hf_alpha"}]}"#
    );
    // The speaker that speaks first is listed in the language --language named.
    assert!(
            voices(whisper, Some(&("Ryan".into(), "German"))).starts_with(
                r#"{"voices":[{"id":"ryan","languages":[{"code":"de","title":"German"}],"name":"Ryan"},{"id":"aiden","languages":[{"code":"en","title":"English"}]"#
            )
        );
    // Supertonic lists the voice --voice named, in the language --language named.
    assert_eq!(
        voices("supertonic:3", Some(&("F1".into(), "Swedish"))),
        r#"{"voices":[{"id":"f1","languages":[{"code":"sv","title":"Swedish"}],"name":"F1"}]}"#
    );
    // Kokoro lists the voice --voice named, in that voice's language.
    assert_eq!(
        voices("kokoro:82m-9b", Some(&("ef_dora".into(), "Spanish"))),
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
        setup.configure(&mut worker, model.id(), &cache, language.is_some(), &args);
        let listed = setup.public.unwrap();
        assert!(worker.get_envs().any(|(key, value)| {
            key == "BOUBOU_PUBLIC_VOICES" && value == Some(listed.as_ref())
        }));
        serde_json::from_str::<serde_json::Value>(&listed).unwrap()["voices"].clone()
    };
    let qwen = "qwen3-tts:0.6b-customvoice";
    for (speaker, _) in profiles::VOICES {
        let args = format!("--qwen3_tts_speaker Aiden --qwen3-tts-speaker={speaker}");
        let list = catalog(qwen, Some("Ryan"), None, &args);
        assert_eq!(list[0]["name"], speaker);
        assert_eq!(list[0]["id"], speaker.to_ascii_lowercase());
        assert_eq!(list.as_array().unwrap().len(), profiles::VOICES.len());
    }
    let args = "--qwen3_tts_speaker vIvIaN --kitten_voice Luna --stt whisper";
    assert_eq!(catalog(qwen, None, None, args)[0]["id"], "vivian");
    let list = catalog(qwen, Some("Ryan"), Some("de"), args);
    assert_eq!(list[0]["languages"][0]["code"], "de");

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
    let model = profiles::Model("qwen3-tts:0.6b-customvoice");
    let cache = env::temp_dir().join(format!("boubou-speaker-paths-{}", std::process::id()));
    let list = |options: &str| {
        let args = shlex::split(options).unwrap();
        Voices::serve(model, None, None, &args, &cache).public
    };
    for args in [
        "--tts kitten --kitten_voice Luna",
        "--qwen3-tts-model-name=/other/model --qwen3_tts_speaker private",
        "--qwen3_tts_speaker private",
    ] {
        let body: serde_json::Value = serde_json::from_str(&list(args).unwrap()).unwrap();
        assert_eq!(
            body["voices"],
            json!([{"id":"default","name":"Default","languages":[]}])
        );
    }
    assert!(list("--qwen3_tts_ref_audio /private.wav").is_none());
    assert!(list("--tts=pocket --pocket-tts-voice=/private.wav").is_none());
    assert!(list("--tts omnivoice --omnivoice_voice_clone_prompt private").is_none());
    assert!(
        list("--pocket_tts_voice /private.wav")
            .unwrap()
            .contains("ryan")
    );
    assert!(!cache.exists());
}

#[test]
fn an_app_gets_only_voices_that_the_running_model_can_change_to() {
    let cache = env::temp_dir().join(format!("boubou-app-voices-{}", std::process::id()));
    library::keep(&cache.join("voices"), "sample", "en");
    let voices = |id, voice, language, pipeline: &str| {
        let (model, selected) = profiles::Model(id).voiced(voice, language, &cache).unwrap();
        let args = shlex::split(pipeline).unwrap();
        Voices::local(model.id(), selected, &cache).for_apps(model.id(), language.is_some(), &args)
    };
    let small = "qwen3-tts:0.6b-customvoice";
    let kitten = "kitten-tts:nano-0.8-int8";
    let qwen = profiles::VOICES.len();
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
        (small, None, None, "", "aiden", qwen),
        (small, Some("ONO_ANNA"), None, "", "ono_anna", qwen),
        (small, Some("ryan"), Some("de"), "", "ryan", qwen),
        (
            small,
            None,
            None,
            "--qwen3_tts_speaker serena",
            "serena",
            qwen,
        ),
        // Only the voices of the language that the run speaks, British English included.
        ("kokoro:82m", None, None, "", "default", en),
        ("kokoro:82m-9b", Some("bf_emma"), None, "", "bf_emma", en),
        ("kokoro:82m", Some("ef_dora"), None, "", "ef_dora", es),
        ("kokoro:82m-whisper", None, None, "", "default", en),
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
        (small, Some("sample"), None, "", "custom", 0),
        (
            small,
            None,
            None,
            "--qwen3_tts_ref_audio /a.wav",
            "custom",
            0,
        ),
        (small, None, None, "--qwen3_tts_speaker sample", "custom", 0),
        (small, None, None, "--tts=kitten", "custom", 0),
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
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn serve_keeps_the_library_out_of_model_selection_and_the_runner() {
    let cache = env::temp_dir().join(format!("boubou-private-{}", std::process::id()));
    let folder = cache.join("voices");
    library::keep(&folder, "sample", "th");
    library::keep(&folder, "ryan", "en"); // Conflicts with a built-in speaker.
    let model = profiles::Model("qwen3-tts:0.6b-customvoice");
    let (whisper, selected) = model.voiced(Some("Sample"), None, &cache).unwrap();
    assert!(super::whisper(whisper.id()));
    let local = Voices::local(whisper.id(), selected.clone(), &cache);
    assert_eq!(owners(whisper.id(), &local), [whisper.id(), VOXCPM]);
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
assert local["cloned"](local["OWN"]) == expected
"#,
            "../engines/mac.py",
        ])
        .arg(&folder)
        .arg(serde_json::to_string(&profiles::VOICES.map(|(name, _)| name)).unwrap());
    local.configure(&mut command, whisper.id(), &cache, false, &[]);
    let output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    // A rename during startup must neither make the old choice public nor cause
    // a built-in selection to rescan the library and repair the renamed entry.
    fs::rename(folder.join("sample.wav"), folder.join("later.wav")).unwrap();
    let private = Voices::serve(whisper, selected, None, &[], &cache);
    assert!(private.public.is_none());
    let (_, selected) = model.voiced(Some("RyAn"), None, &cache).unwrap();
    let built_in = Voices::serve(model, selected, None, &[], &cache);
    let list: serde_json::Value = serde_json::from_str(built_in.public.as_ref().unwrap()).unwrap();
    assert_eq!(list["voices"][0]["id"], "ryan");
    assert_eq!(
        list["voices"].as_array().unwrap().len(),
        profiles::VOICES.len()
    );
    assert!(!folder.join("later.json").exists());
    library::keep(&folder, "sample", "en");
    for (model, setup) in [(whisper, private), (model, built_in)] {
        assert_eq!(owners(model.id(), &setup), [model.id()]);
        let mut worker = Command::new("python3");
        for name in [
            "BOUBOU_LINK_KEY",
            "BOUBOU_VOICES",
            "BOUBOU_VOICES_DIR",
            "BOUBOU_PUBLIC_VOICES",
            "BOUBOU_VOICE",
            "BOUBOU_CLONER",
            "BOUBOU_VOXCPM",
            "BOUBOU_OMNIVOICE",
            "BOUBOU_LANGUAGE_CODES",
        ] {
            worker.env(name, "sample");
        }
        setup.configure(&mut worker, model.id(), &cache, false, &[]);
        let mut env = worker.get_envs().filter_map(|(k, v)| Some((k, v?)));
        if super::whisper(model.id()) {
            let codes = LANGUAGES.map(|(code, _)| code).join(" ");
            assert_eq!(
                env.next(),
                Some(("BOUBOU_LANGUAGE_CODES".as_ref(), codes.as_ref()))
            );
        }
        let args = worker.get_args().collect::<Vec<_>>();
        if let Some(list) = &setup.public {
            assert_eq!(
                env.next(),
                Some(("BOUBOU_PUBLIC_VOICES".as_ref(), list.as_ref()))
            );
            let (name, offered) = env.next().unwrap();
            assert_eq!(name, "BOUBOU_REALTIME_VOICES");
            let ids: Vec<(String, String)> =
                serde_json::from_str(offered.to_str().unwrap()).unwrap();
            assert_eq!(ids[0], ("ryan".into(), "Ryan".into()));
            assert_eq!(ids.len(), profiles::VOICES.len());
            assert!(ids.iter().all(|(id, name)| *id == name.to_lowercase()
                && profiles::VOICES.iter().any(|(given, _)| given == name)));
            assert_eq!(args, ["--qwen3_tts_speaker", "Ryan"]);
        } else {
            assert!(args.is_empty());
        }
        assert!(env.next().is_none());
        // Pipeline options make it a custom service, which takes no hint.
        let pipeline = ["--stt".into(), "parakeet-tdt".into()];
        setup.configure(&mut worker, model.id(), &cache, false, &pipeline);
        assert_eq!(language_codes(&worker), Some(None));
        assert!(worker.get_args().any(|arg| arg == "parakeet-tdt"));
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_shared_voice_reaches_the_runner_without_the_library() {
    let cache = env::temp_dir().join(format!("boubou-share-{}", std::process::id()));
    let folder = cache.join("voices");
    for (id, code, title, reader, profile) in [
        (
            "qwen3-tts:0.6b-customvoice",
            "de",
            "german",
            "BOUBOU_CLONER",
            "qwen3-tts:0.6b-base",
        ),
        (
            "qwen3-tts:1.7b-customvoice-whisper",
            "zh",
            "chinese",
            "BOUBOU_CLONER",
            "qwen3-tts:1.7b-base",
        ),
        (
            "qwen3-tts:0.6b-customvoice",
            "th",
            "thai",
            "BOUBOU_VOXCPM",
            VOXCPM,
        ),
        (
            "qwen3-tts:0.6b-customvoice",
            "yue",
            "cantonese",
            "BOUBOU_OMNIVOICE",
            OMNIVOICE,
        ),
    ] {
        library::keep(&folder, "granny", code);
        let voice = library::read(Some(folder.clone()), "granny").unwrap();
        let model = profiles::Model(id);
        let plain = || Voices::serve(model, None, None, &[], &cache);
        let voices = plain().share(id, &voice).unwrap();
        // Its weights are the only ones that a start with it needs besides the usual ones.
        assert_eq!(owners(id, &voices), [id, profile]);
        assert_eq!(voices.public, plain().public);

        // The runner itself accepts the files as Boubou describes them.
        let mut runner = Command::new("python3");
        runner.args([
                "-I",
                "-B",
                "-c",
                r#"
import json, os, runpy, sys, tempfile
from pathlib import Path

with tempfile.TemporaryDirectory() as work:
    shared = runpy.run_path(sys.argv[1])["Shared"](json.loads(os.environ["BOUBOU_SHARED_VOICE"]), work)
    recording, *words = shared.open()
    assert Path(recording).read_bytes() == Path(sys.argv[2], "granny.wav").read_bytes()
    print(*words, shared.language)
"#,
                "../engines/voice.py",
            ]);
        runner.arg(&folder);
        // A value from outside never replaces the voice that this start names.
        for key in ["BOUBOU_SHARED_VOICE", "BOUBOU_VOICES", "BOUBOU_VOICE"] {
            runner.env(key, "granny");
        }
        voices.configure(&mut runner, id, &cache, false, &[]);
        let output = runner.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("Hello. {code} {title}\n"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut set: Vec<_> = runner
            .get_envs()
            .filter_map(|(key, value)| value.map(|_| key.to_str().unwrap()))
            .filter(|key| *key != "BOUBOU_LANGUAGE_CODES")
            .collect();
        set.sort();
        let realtime = runner
            .get_envs()
            .find(|(key, _)| *key == "BOUBOU_REALTIME_VOICES")
            .unwrap()
            .1
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!realtime.contains("granny"));
        assert!(!realtime.contains(voices.share.as_ref().unwrap().id()));
        let mut expected = [
            "BOUBOU_PUBLIC_VOICES",
            "BOUBOU_REALTIME_VOICES",
            "BOUBOU_SHARED_VOICE",
            reader,
        ];
        expected.sort();
        assert_eq!(set, expected);
        for argument in runner.get_args().skip(6) {
            assert!(!argument.to_str().unwrap().contains("granny"));
        }

        let mut runner = Command::new("python3");
        runner.env("BOUBOU_SHARED_VOICE", "granny");
        plain().configure(&mut runner, id, &cache, false, &[]);
        assert!(
            runner
                .get_envs()
                .any(|(key, value)| key == "BOUBOU_SHARED_VOICE" && value.is_none())
        );
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_run_without_games_starts_with_the_chosen_library_voice_or_stops() {
    let cache = env::temp_dir().join(format!("boubou-own-voice-{}", std::process::id()));
    let folder = cache.join("voices");
    let id = "qwen3-tts:1.7b-customvoice-whisper";
    let reads = [
        (
            "mom",
            "zh",
            "Chinese",
            "BOUBOU_CLONER",
            "qwen3-tts:1.7b-base",
        ),
        ("nok", "th", "Thai", "BOUBOU_VOXCPM", VOXCPM),
        ("kat", "yue", "Cantonese", "BOUBOU_OMNIVOICE", OMNIVOICE),
    ];
    let files: Vec<_> = reads
        .iter()
        .zip(["Qwen3-TTS-Base", "VoxCPM2", "OmniVoice"])
        .map(|((.., profile), repo)| {
            json!({
                "path": format!("hub/models--fixture--{repo}/snapshots/pinned/config.json"),
                "profiles": [profile]
            })
        })
        .collect();
    fs::create_dir(&cache).unwrap();
    fs::write(cache.join("models.json"), json!(files).to_string()).unwrap();
    for (name, code, language, reader, profile) in reads {
        library::keep(&folder, name, code);
        let start = |readers| {
            let voices = Voices {
                selected: Some((name.into(), language)),
                readers,
                ..Voices::default()
            };
            let mut command = Command::new("python3");
            command
                .args([
                    "-I",
                    "-B",
                    "-c",
                    r#"
import runpy, sys

entry, cache = sys.argv[1:3]
arguments = runpy.run_path(entry)["arguments"]
script = arguments.__globals__
script["keep_marks"] = lambda: None
script["pinned"] = lambda *_: ["--qwen3_tts_model_name", "stock"]
options = arguments("qwen3-tts", cache, f"{cache}/models.json", None)
print(script["kind"](script["cloned"](script["OWN"])), *options)
"#,
                    "../engines/mac.py",
                ])
                .arg(&cache);
            voices.configure(&mut command, id, &cache, false, &[]);
            command.output().unwrap()
        };
        let output = start(vec![(reader, profile)]);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{error}");
        let started = String::from_utf8(output.stdout).unwrap();
        let expected = match name {
            "mom" => {
                let root = fs::canonicalize(&cache).unwrap();
                format!(
                    "base --qwen3_tts_model_name {} --qwen3_tts_ref_audio {} --qwen3_tts_ref_text Hello.",
                    root.join("hub/models--fixture--Qwen3-TTS-Base/snapshots/pinned")
                        .display(),
                    root.join("voices/mom.wav").display()
                )
            }
            "nok" => "voxcpm --qwen3_tts_model_name stock".into(),
            _ => "omnivoice --qwen3_tts_model_name stock".into(),
        };
        assert_eq!(started.trim(), expected);

        // Neither a voice without its weights nor one that left the library starts another.
        let unread = start(Vec::new());
        fs::remove_file(folder.join(format!("{name}.wav"))).unwrap();
        for output in [unread, start(vec![(reader, profile)])] {
            let error = String::from_utf8(output.stderr).unwrap();
            assert_eq!(output.status.code(), Some(1), "{error}");
            assert!(output.stdout.is_empty());
            assert!(
                error.starts_with("Cannot read the chosen voice from your voice library.")
                    && !error.contains(name),
                "{error}"
            );
        }
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn preset_and_explicit_voices_reach_the_packaged_runners() -> Result<()> {
    let cache = Path::new("");
    for (id, default, other) in [
        ("pocket-tts:english_2026-10", "marius", "lola"),
        ("kokoro:82m-9b", "bf_emma", "af_sky"),
    ] {
        let model = profiles::Model(id);
        for requested in [None, Some(other)] {
            let (_, selected) = match requested {
                Some(_) => model.voiced(requested, None, cache)?,
                None => model.stock_voice(default, None)?,
            };
            let voices = Voices::serve(model, selected, None, &[], cache);
            let expected = requested.unwrap_or(default);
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

model, default, expected, *extra = sys.argv[1:]
assert json.loads(os.environ["BOUBOU_PUBLIC_VOICES"])["voices"][0]["id"] == expected
assert not set(os.environ).intersection({"BOUBOU_KEY", "BOUBOU_LINK_KEY", "BOUBOU_VOICE", "BOUBOU_VOICES"})
cuda = runpy.run_path("../engines/cuda.py")
voice = cuda["voice"]
preset = next(p for p in json.loads(Path("../engines/runtimes.json").read_text()) if p["id"] == model)
pocket = preset["tts"].startswith("pocket-tts:")
def asset(repo, name="config.json"):
    return f"hub/{repo}/snapshots/pinned/{name}"

# The Mac runner also supports aliases. The CUDA runner ships only the base profiles.
for mac in (True, False):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        profile = "reader" if mac else preset["tts"]
        voice.__file__ = str(root / "voice.py")
        (root / "runtimes.json").write_text(json.dumps([dict(preset, id=profile, voice=default)]))
        files = ([asset("models--mlx-community--" + preset["llm"]), asset("models--mlx-community--" + preset["stt"])]
                 if mac else [asset(cuda["LLM"], "model.gguf")])
        files.append(asset("models--kyutai--pocket-tts-without-voice-cloning",
                           "languages/english_2026-10/embeddings/alba.safetensors") if pocket else
                     asset("models--mlx-community--Kokoro-82M-bf16" if mac else "models--hexgrad--Kokoro-82M"))
        manifest = root / "models.json"
        manifest.write_text(json.dumps([dict(path=path, profiles=[profile]) for path in files]))
        args = (profile, root / "cache", manifest, root)
        options = voice.arguments(*args) if mac else cuda["arguments"](*args)[0]
        flag = "--pocket-tts-voice" if pocket else "--kokoro-voice"
        assert sum(arg.replace("_", "-") == flag for arg in options) == 1
        assert sum(arg.replace("_", "-") == flag for arg in extra) == 1
        assert voice.option([*options, *extra], flag) == expected
        if not pocket:
            assert voice.option([*options, *extra], "--kokoro-lang-code") == expected[0]
"#, id, default, expected]);
            for key in [
                "BOUBOU_KEY",
                "BOUBOU_LINK_KEY",
                "BOUBOU_VOICE",
                "BOUBOU_VOICES",
            ] {
                worker.env(key, "private");
            }
            voices.configure(&mut worker, id, cache, false, &[]);
            let output = worker.output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    Ok(())
}

#[test]
fn a_voice_reaches_the_pipeline_with_its_language() {
    let cache = std::env::temp_dir().join(format!("boubou-speech-{}", std::process::id()));
    library::keep(&cache.join("voices"), "mom", "zh");
    library::keep(&cache.join("voices"), "nok", "th");
    let options = |id, name, language, expected| {
        let (model, voice) = profiles::Model(id)
            .voiced(Some(name), language, &cache)
            .unwrap();
        let (options, reply) = speech(model.id(), &voice.unwrap(), language.is_some());
        assert_eq!(reply, expected, "{id} {name}");
        options
    };
    assert_eq!(
        options("kokoro:82m", "ef_dora", None, Some("Spanish")),
        ["--kokoro_voice", "ef_dora", "--kokoro_lang_code", "e"]
    );
    assert_eq!(
        options("kokoro:82m-whisper", "ef_dora", None, None),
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
    let whisper = "qwen3-tts:0.6b-customvoice-whisper";
    let anna = ["--qwen3_tts_speaker", "Ono_Anna"];
    // The same speaker follows the user unless --language pins a language, even her own.
    assert_eq!(options(whisper, "ono_anna", None, None), anna);
    for (code, language) in [("ja", "Japanese"), ("de", "German")] {
        assert_eq!(
            options(whisper, "ono_anna", Some(code), Some(language)),
            [
                &anna[..],
                &["--qwen3_tts_language", &language.to_lowercase()]
            ]
            .concat()
        );
    }
    assert!(options(whisper, "mom", None, None).is_empty());
    assert_eq!(
        options(whisper, "mom", Some("de"), Some("German")),
        ["--qwen3_tts_language", "german"]
    );
    // A clone read by VoxCPM2 fixes the reply language without changing Qwen's options.
    assert!(options(whisper, "nok", None, Some("Thai")).is_empty());
    fs::remove_dir_all(&cache).unwrap();
}

#[test]
fn cloned_voices_are_listed_and_bring_the_base_weights_of_their_size() {
    let cache = std::env::temp_dir().join(format!("boubou-clones-{}", std::process::id()));
    let small = "qwen3-tts:0.6b-customvoice-whisper";
    let local = |id| owners(id, &Voices::local(id, None, &cache));
    assert_eq!(local(small), [small]);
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
    let large = "qwen3-tts:1.7b-customvoice-27b";
    assert_eq!(local(small), [small, "qwen3-tts:0.6b-base"]);
    assert_eq!(local(large), [large, "qwen3-tts:1.7b-base"]);
    // `boubou clone` speaks with the Base weights of the size this computer clones with.
    assert_eq!(local(CLONE), [CLONE, base(library::model()).unwrap()]);
    // VoxCPM2 comes once a voice speaks a language Qwen3-TTS does not, and only then.
    library::keep(&voices, "nok", "th");
    assert_eq!(clones(&cache)[2], ("nok".into(), "Thai"));
    for id in [small, large, CLONE] {
        assert!(local(id).contains(&VOXCPM.to_owned()), "{id}");
    }
    assert_eq!(local("kokoro:82m"), ["kokoro:82m"]);
    assert_eq!(local(small), [small, "qwen3-tts:0.6b-base", VOXCPM]);
    // With only such voices, no Base weights are fetched.
    for name in ["mom", "dad"] {
        for extension in ["wav", "json"] {
            fs::remove_file(voices.join(format!("{name}.{extension}"))).unwrap();
        }
    }
    assert_eq!(local(small), [small, VOXCPM]);
    library::keep(&voices, "kat", "yue");
    assert!(clones(&cache).contains(&("kat".into(), "Cantonese")));
    assert_eq!(local(small), [small, VOXCPM, OMNIVOICE]);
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

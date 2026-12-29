use super::*;
#[cfg(unix)]
use crate::{Runtime, test_support, test_support::isolated_host};
#[cfg(unix)]
use anyhow::Result;
#[cfg(unix)]
use std::fs;
use std::{collections::HashSet, path::Path};

#[cfg(unix)]
mod discovery;
mod preparation;
#[cfg(unix)]
mod sessions;

#[cfg(unix)]
const fn tiny(asset: &Asset) -> Asset {
    Asset {
        path: asset.path,
        size: 1,
        sha256: "ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb",
    }
}

#[cfg(unix)]
const STT: Recognizer = Recognizer {
    files: &[tiny(&RECOGNIZERS[0].files[0])],
    peak: 1,
    ..RECOGNIZERS[0]
};

const SIX: Recognizer = Recognizer {
    files: &[Asset {
        path: RECOGNIZERS[0].files[0].path,
        size: 6,
        sha256: "bef57ec7f53a6d40beb640a780a639c83bc29ac8a9816f1fc6c5c6dcd93c4721",
    }],
    peak: 1,
    ..RECOGNIZERS[0]
};

#[test]
fn host_order_is_stable_across_overrides_and_voice_refusals() {
    const A: Speech = Speech {
        backend: "a",
        ..POCKET
    };
    const B: Speech = Speech {
        backend: "b",
        voice: "other",
        ..POCKET
    };
    #[cfg(unix)]
    if crate::test_support::responding_to_speech().unwrap() || crate::test_support::passed_alone() {
        return;
    }
    for host in [&[A, B], &[B, A]] {
        let [first, second] = host;
        let choose =
            |backend| resolve(host, POCKET.model, backend, |b| (b.model, b.backend)).unwrap();
        assert_eq!(choose(None), first);
        assert_eq!(
            choose(None).with_voice(Some(second.voice)),
            Err(Unsupported::Voice)
        );
        assert_eq!(
            choose(Some(second.backend)).with_voice(Some(second.voice)),
            Ok(second)
        );
        assert_eq!(choose(None), first);
        assert_eq!(
            resolve(host, POCKET.model, Some("other"), |b| (b.model, b.backend)),
            Err(Unsupported::Backend)
        );
        assert_eq!(
            resolve(host, crate::models::PARAKEET, None, |b| (
                b.model, b.backend
            )),
            Err(Unsupported::Model)
        );
        #[cfg(unix)]
        {
            use crate::{Runtime, Unavailable, test_support::loaded_reader};
            let runtime = Runtime::with_workers(
                std::path::Path::new("/unused"),
                vec![
                    (Model::Speech(first), loaded_reader().unwrap()),
                    (Model::Speech(second), loaded_reader().unwrap()),
                ],
            );
            let read = |backend| runtime.speak(choose(backend), "clean", &|| Ok(()));
            let mut default = read(None).unwrap();
            let mut forced = read(Some(second.backend)).unwrap();
            assert!(matches!(
                read(None).err().unwrap().downcast_ref(),
                Some(Unavailable::Busy)
            ));
            while default.next_pcm(&|| Ok(())).unwrap().is_some() {}
            // The second backend is still busy. Omission must reuse the first.
            let mut again = read(None).unwrap();
            for reading in [&mut forced, &mut again] {
                assert!(reading.next_pcm(&|| Ok(())).unwrap().is_some());
                assert!(reading.next_pcm(&|| Ok(())).unwrap().is_none());
            }
        }
    }
}

#[test]
fn qwen_shares_weights_without_sharing_the_requested_speaker() {
    for reader in SPEECH.iter().filter(|b| b.reader == Synth::Qwen) {
        for voice in reader.variants() {
            assert_eq!(voice.worker_binding(), reader);
            assert_eq!(voice.files, reader.files);
            assert!(voice.state.is_none());
        }
    }
}

#[test]
fn selecting_a_stock_voice_changes_only_the_pinned_state() {
    let default = speech(POCKET.model, None).unwrap();
    let other = default.with_voice(Some("marius")).unwrap();
    assert_eq!(other.voice, "marius");
    assert_ne!(other.state, default.state);
    assert_eq!(other.files, default.files);
    assert_eq!(
        speech(POCKET.model, Some(default.backend)).unwrap().voice,
        "alba"
    );
    assert_eq!(default.with_voice(Some("Marius")), Err(Unsupported::Voice));
}
#[test]
fn each_native_binding_pins_distinct_files_for_its_worker() {
    for model in Model::catalogued() {
        if matches!(model, Model::Detector(d) if d.embedded()) {
            assert!(model.assets().is_empty());
            continue;
        }
        let files = model.assets();
        assert!(!files.is_empty(), "{model:?}");
        let mut paths = HashSet::new();
        for asset in files {
            assert!(paths.insert(asset.path) && asset.size > 0);
            let (_, snapshot) = asset.path.split_once("/snapshots/").unwrap();
            let (revision, _) = snapshot.split_once('/').unwrap();
            for (pin, length) in [(revision, 40), (asset.sha256, 64)] {
                assert_eq!(pin.len(), length);
                assert!(pin.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
            }
        }
        if let Model::Speech(s) = model
            && matches!(s.reader, Synth::Pocket(_))
        {
            assert_eq!(
                Path::new(s.state.as_ref().unwrap().path)
                    .file_stem()
                    .unwrap(),
                s.voice
            );
        }
    }
}

#[test]
fn a_voice_needs_its_own_language_files_to_count_as_installed() {
    let kokoro = speech("kokoro:82m", None).unwrap();
    let hindi = kokoro.with_voice(Some("hf_alpha")).unwrap();
    let state = hindi.state.as_ref().unwrap();
    assert!(!kokoro.available(|asset| asset == state || kokoro.files.contains(asset)));
    assert!(kokoro.available(|asset| asset == state || hindi.files.contains(asset)));
}

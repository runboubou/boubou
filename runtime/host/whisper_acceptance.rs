// Run the test binary beside boubou-whisper with an empty BOUBOU_TEST_WHISPER_CACHE
// and a synthetic BOUBOU_TEST_WHISPER_WAV prepared with
//   say -v Samantha -o words.aiff 'Hello. Dinner is ready.'
//   afconvert -f WAVE -c 1 -d LEI16@16000 words.aiff words.wav
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "requires boubou-whisper, network and a synthetic WAV"]
fn cold_and_offline_recognition() -> anyhow::Result<()> {
    use crate::{
        Runtime, audio,
        models::catalog::{Model, recognition},
    };
    use std::{env, fs, path::PathBuf};

    let cache = PathBuf::from(env::var("BOUBOU_TEST_WHISPER_CACHE")?);
    assert!(cache.read_dir()?.next().is_none());
    let pcm = audio::decode(&fs::read(env::var("BOUBOU_TEST_WHISPER_WAV")?)?)?;
    let silence = vec![0; 42 * 16_000];
    let delayed = [&silence[..28 * 16_000], &pcm, &silence].concat();
    let binding = recognition("whisper-base", None).unwrap();
    let model = Model::Recognition(binding.clone());

    for offline in [false, true] {
        let runtime = Runtime::new(&cache, offline);
        assert_eq!(runtime.state(&model), (offline, false));
        let read =
            |samples: &[i16], language| runtime.recognize(&binding, samples, language, &|| Ok(()));
        for (samples, language) in [(&pcm, None), (&delayed, Some("en"))] {
            let text = read(samples, language)?.to_ascii_lowercase();
            assert!(
                text.split(|c: char| !c.is_alphabetic())
                    .filter(|word| !word.is_empty())
                    .eq(["hello", "dinner", "is", "ready"]),
                "Whisper missed or repeated fixture words"
            );
            assert!(read(&silence, language)?.is_empty());
        }
        assert_eq!(runtime.state(&model), (true, true));
        for other in Model::supported().filter(|other| *other != model) {
            let embedded = matches!(&other, Model::Detector(d) if d.embedded());
            assert_eq!(runtime.state(&other), (embedded, embedded), "{other}");
        }
    }
    Ok(())
}

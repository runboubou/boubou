//! Isolate one CPU graph family in each inference worker.
mod chat_tts;
mod detectors;
mod english_normalization;
#[path = "../frames.rs"]
mod frames;
mod graph;
mod inspect;
#[path = "../limit.rs"]
mod limit;
mod mms;
mod parakeet;
mod protocol;
#[path = "../recognition_io.rs"]
mod recognition_io;
#[path = "../resample.rs"]
mod resample;
#[path = "../speech.rs"]
mod speech;
mod style_tts2;
mod supertonic;
#[path = "../worker.rs"]
mod worker;
mod zipformer;

fn main() -> std::process::ExitCode {
    use anyhow::{Context, ensure};
    if worker::probing() && probe_runtime().is_err() {
        return std::process::ExitCode::FAILURE;
    }
    worker::main(|| {
        #[cfg(windows)]
        load_runtime()?;
        let mut args = worker::arguments();
        if worker::pinned() {
            let budget = args.next().context("Missing memory budget")?;
            limit::memory(budget.parse()?)?;
        }
        let family = args.next().unwrap_or_default();
        // Pinned files are untrusted. Check each graph before it is parsed.
        let roles: &[&str] = match family.as_str() {
            "zipformer2" => &["zipformer_encoder", "zipformer_decoder", "zipformer_joiner"],
            _ if !worker::pinned() => &[],
            "silero" => &["silero"],
            "kokoro" => &["kokoro"],
            "parakeet" => &["features", "encoder", "decoder"],
            _ => anyhow::bail!("Unsupported pinned model family"),
        };
        let mut roles = roles.iter();
        let mut load = |args: &mut _| {
            let bytes = worker::asset(args, true)?.1;
            if let Some(role) = roles.next() {
                inspect::stream(std::io::Cursor::new(&bytes), role, &|| Ok(()))?;
            }
            Ok(bytes)
        };
        if matches!(family.as_str(), "kitten" | "kokoro") {
            let speaker = args
                .next()
                .ok_or_else(|| anyhow::anyhow!("Missing voice"))?;
            let asset = || load(&mut args);
            let (mut model, ready) = if family == "kitten" {
                (
                    style_tts2::Synthesizer::kitten(asset, &speaker)?,
                    protocol::KITTEN,
                )
            } else {
                (
                    style_tts2::Synthesizer::kokoro(asset, &speaker)?,
                    protocol::KOKORO,
                )
            };
            ensure!(args.next().is_none(), "Unexpected voice resource");
            return speech(ready, style_tts2::SAMPLE_RATE, |text, lang, job| {
                model.synthesize(text, lang, || job.cancelled())
            });
        }
        let mut asset = || load(&mut args);
        if family == "chattts" {
            let mut model = chat_tts::Synthesizer::load(asset)?;
            ensure!(args.next().is_none(), "Unexpected ChatTTS resource");
            return speech(protocol::CHAT, chat_tts::SAMPLE_RATE, |text, lang, job| {
                model.synthesize(text, lang, || job.cancelled())
            });
        }
        if family == "mms" {
            let mut model = mms::Synthesizer::load(asset)?;
            ensure!(args.next().is_none(), "Unexpected MMS resource");
            return speech(protocol::MMS, mms::SAMPLE_RATE, |text, lang, job| {
                model.synthesize(text, lang, || job.cancelled())
            });
        }
        if family == "supertonic" {
            let mut model = supertonic::Synthesizer::load(asset)?;
            ensure!(args.next().is_none(), "Unexpected Supertonic resource");
            return speech(
                protocol::SUPERTONIC,
                supertonic::SAMPLE_RATE,
                |text, lang, job| model.synthesize(text, lang, || job.cancelled()),
            );
        }
        if family == "silero" || family == "smart-turn" {
            let bytes = asset()?;
            ensure!(args.next().is_none(), "Unexpected detector resource");
            return detection(&family, &bytes);
        }
        if family == "zipformer2" {
            let recognizer = zipformer::Recognizer::load(asset)?;
            ensure!(args.next().is_none(), "Unexpected recognition resource");
            return recognizer.serve();
        }
        ensure!(family == "parakeet", "Unknown ONNX model family");
        // nemo128.onnx, encoder-model.int8.onnx, decoder_joint-model.int8.onnx, vocab.txt
        let mut recognizer = parakeet::Recognizer::load(asset)?;
        ensure!(args.next().is_none(), "Unexpected recognition resource");
        recognition_io::serve(protocol::PARAKEET, |pcm, hint, job| {
            ensure!(
                hint.is_none(),
                "Parakeet detects the language automatically"
            );
            let text = recognizer.recognize(pcm, || job.abort_requested(), || job.cancelled())?;
            Ok((text, None))
        })
    })
}

// Verify the ONNX Runtime C API 23 prefix layout in ort-sys 2.0.0-rc.12.
// boubou-onnx requests only api-23, though kokoro-micro 1.3.0 currently pulls
// ort's default features (including api-24) via Cargo feature unification.
// In ort-sys 2.0.0-rc.12, the api-24 tail omits KernelInfo_GetOperatorSinceVersion
// after KernelInfo_GetOperatorType, so entries past CreateExternalInitializerInfo
// (slot 389) are misaligned relative to ONNX Runtime 1.24 headers and must not
// be called.
const _: () = {
    const SLOT: usize = std::mem::size_of::<unsafe extern "system" fn()>();
    const API_23_SLOTS: usize = 390;
    const API_24_TAIL_SLOTS: usize = 24;
    assert!(
        ort::sys::ORT_API_VERSION == 23 || ort::sys::ORT_API_VERSION == 24,
        "Unexpected ONNX Runtime C API version"
    );
    assert!(
        std::mem::offset_of!(ort::sys::OrtApi, CreateExternalInitializerInfo)
            == (API_23_SLOTS - 1) * SLOT
    );
    let expected_slots = if ort::sys::ORT_API_VERSION == 23 {
        API_23_SLOTS
    } else {
        API_23_SLOTS + API_24_TAIL_SLOTS
    };
    assert!(std::mem::size_of::<ort::sys::OrtApi>() == expected_slots * SLOT);
};

#[cfg(windows)]
const ONNX_RUNTIME_BYTES: u64 = 14_148_680;
#[cfg(windows)]
const ONNX_RUNTIME_SHA256: &str =
    "114947d633e6844ce3c4b51ef6678f776628571d08a5763859c61642c8dcca9c";
#[cfg(any(windows, test))]
const ONNX_RUNTIME_VERSION: &str = "1.24.2";

// Without a graph, only a session builder proves that ONNX Runtime initializes.
fn probe_runtime() -> anyhow::Result<()> {
    #[cfg(windows)]
    load_runtime()?;
    ort::session::Session::builder()?;
    Ok(())
}

// Validate the C API base table and clone the `OrtApi` dispatch table.
// SAFETY: If `base` is non-null, it must point to a valid `OrtApiBase` whose
// `GetVersionString` returns either null or a NUL-terminated string and whose
// `GetApi(ORT_API_VERSION)` returns either null or a valid `OrtApi` table.
#[cfg(any(windows, test))]
unsafe fn read_ort_api(base: *const ort::sys::OrtApiBase) -> anyhow::Result<ort::sys::OrtApi> {
    use anyhow::Context;
    anyhow::ensure!(!base.is_null(), "Missing ONNX Runtime API base");
    // SAFETY: Caller guarantees `base` points to a valid `OrtApiBase`.
    let base = unsafe { &*base };
    // SAFETY: Caller guarantees `GetVersionString` obeys the ONNX Runtime C API.
    let version = unsafe { (base.GetVersionString)() };
    anyhow::ensure!(!version.is_null(), "Missing ONNX Runtime version");
    // SAFETY: `version` is non-null and NUL-terminated per the ONNX Runtime C API.
    let version = unsafe { std::ffi::CStr::from_ptr(version) }
        .to_str()
        .context("Invalid ONNX Runtime version")?;
    anyhow::ensure!(
        version == ONNX_RUNTIME_VERSION,
        "Unexpected ONNX Runtime version {version}"
    );
    // SAFETY: `ORT_API_VERSION` matches the compile-time verified `OrtApi` table
    // size and API 23 prefix layout.
    let api = unsafe { (base.GetApi)(ort::sys::ORT_API_VERSION) };
    anyhow::ensure!(!api.is_null(), "Unsupported ONNX Runtime API version");
    // SAFETY: Caller guarantees `GetApi(ORT_API_VERSION)` returns a valid `OrtApi`.
    Ok(unsafe { (*api).clone() })
}

// Load the verified companion DLL directly instead of using ort's load-dynamic
// initializer, which deadlocks in 2.0.0-rc.12 when load error construction
// re-enters library initialization.
#[cfg(windows)]
fn load_library_api(
    path: &std::path::Path,
) -> anyhow::Result<(libloading::os::windows::Library, ort::sys::OrtApi)> {
    use libloading::os::windows::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, Library,
    };
    type OrtGetApiBase = unsafe extern "system" fn() -> *const ort::sys::OrtApiBase;
    // SAFETY: Production callers pass only the digest-verified companion DLL,
    // and restricting search flags avoids CWD and PATH DLL hijacking.
    let library = unsafe {
        Library::load_with_flags(
            path,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }?;
    // SAFETY: ONNX Runtime exports `OrtGetApiBase` with the system C ABI.
    let get_api_base = unsafe { library.get::<OrtGetApiBase>(b"OrtGetApiBase\0") }?;
    // SAFETY: `get_api_base` is valid while `library` stays loaded.
    let base = unsafe { get_api_base() };
    // SAFETY: `base` comes directly from `OrtGetApiBase` in the loaded DLL.
    let api = unsafe { read_ort_api(base) }?;
    Ok((library, api))
}

// Only the exact signed-package companion is accepted, including in source builds.
#[cfg(windows)]
fn load_runtime() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    use std::{io::Read, os::windows::fs::OpenOptionsExt};
    let path = std::env::current_exe()?.with_file_name("onnxruntime.dll");
    let mut file = std::fs::File::options()
        .read(true)
        .share_mode(1)
        .open(&path)?;
    anyhow::ensure!(
        file.metadata()?.len() == ONNX_RUNTIME_BYTES,
        "Unexpected ONNX Runtime"
    );
    {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        anyhow::ensure!(
            data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes)) == ONNX_RUNTIME_SHA256,
            "Unexpected ONNX Runtime"
        );
    }
    let (library, api) = load_library_api(&path)?;
    // Keep the DLL mapped only after `ort::set_api` adopts its function table;
    // a failed second load drops `library` cleanly without leaking a handle.
    anyhow::ensure!(ort::set_api(api), "ONNX Runtime already loaded");
    std::mem::forget(library);
    anyhow::ensure!(
        ort::init().with_telemetry(false).commit(),
        "ONNX Runtime already initialized"
    );
    drop(file);
    Ok(())
}

fn detection(family: &str, bytes: &[u8]) -> anyhow::Result<()> {
    let pcm = |input: &[u8]| -> anyhow::Result<Vec<i16>> {
        let (words, tail) = input.as_chunks::<2>();
        anyhow::ensure!(tail.is_empty() && !words.is_empty(), "Invalid PCM");
        Ok(words.iter().copied().map(i16::from_le_bytes).collect())
    };
    if family == "smart-turn" {
        let mut detector = detectors::SmartTurn::load(bytes)?;
        worker::serve(protocol::TURN, 2 * protocol::TAIL, |input, job| {
            let score = detector.predict(&pcm(input)?)?;
            job.send(&score.to_le_bytes())
        })
    } else {
        let mut detector = detectors::Silero::load(bytes)?;
        worker::serve(
            protocol::SILERO,
            protocol::STATE_BYTES + 2 * 600 * 16000,
            |input, job| {
                let (state, input) = input
                    .split_at_checked(protocol::STATE_BYTES)
                    .ok_or_else(|| anyhow::anyhow!("Missing Silero state"))?;
                let scores = detector.scores(state, &pcm(input)?, || job.cancelled())?;
                if !scores.is_empty() {
                    let bytes: Vec<_> = scores.into_iter().flat_map(f32::to_le_bytes).collect();
                    job.send(&bytes)?;
                }
                Ok(())
            },
        )
    }
}

// Preserve 50 ms before the first sound and 120 ms after the last.
fn audible(audio: &[f32], rate: u32) -> anyhow::Result<&[f32]> {
    anyhow::ensure!(audio.iter().all(|s| s.is_finite()), "Invalid audio samples");
    let heard = |x: &f32| x.abs() > 0.002;
    let start = audio
        .iter()
        .position(heard)
        .ok_or_else(|| anyhow::anyhow!("No speech generated"))?;
    let end = audio.iter().rposition(heard).unwrap() + 1;
    Ok(&audio[start.saturating_sub(rate as usize / 20)
        ..(end + (rate as usize * 12 / 100)).min(audio.len())])
}

// Whole-utterance graphs return native-rate float samples. Only the transport
// is framed. Reporting incremental synthesis for these jobs would be incorrect.
fn speech(
    ready: &[u8],
    rate: u32,
    mut synthesize: impl FnMut(&str, &str, &worker::Job) -> anyhow::Result<Vec<f32>>,
) -> anyhow::Result<()> {
    worker::serve(ready, 32 * 1024, |input, job| {
        let (language, text): (&str, &str) = std::str::from_utf8(input)?
            .split_once('\0')
            .ok_or_else(|| anyhow::anyhow!("Missing speech language"))?;
        let audio = synthesize(text, language, job)?;
        if job.cancelled() {
            return Ok(());
        }
        anyhow::ensure!(
            !audio.is_empty() && audio.len() <= rate as usize * 600,
            "Invalid speech output"
        );
        let audio = audible(&audio, rate)?;
        speech::send(job, audio, rate)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trimming_removes_only_excess_edge_silence() {
        const RATE: u32 = 24000;
        let mut speech = [0.; 48000];
        speech[2000] = 0.0021;
        speech[41000] = -0.1;
        let trimmed = audible(&speech, RATE).unwrap();
        assert_eq!(trimmed, &speech[800..43881]);
        assert_eq!(audible(trimmed, RATE).unwrap(), trimmed);
        assert!(audible(&[0.; 1024], RATE).is_err());
        speech[0] = f32::NAN;
        assert!(audible(&speech, RATE).is_err());
        speech[0] = 0.;
        speech[47999] = f32::INFINITY;
        assert!(audible(&speech, RATE).is_err());
        assert_eq!(
            audible(&speech[40000..41001], RATE).unwrap().last(),
            Some(&-0.1)
        );
    }

    #[test]
    fn api_base_validation_rejects_null_wrong_version_and_missing_api() {
        use std::{
            ffi::c_char,
            sync::atomic::{AtomicU32, Ordering},
        };

        static REQUESTED_VERSION: AtomicU32 = AtomicU32::new(0);

        unsafe extern "system" fn null_version() -> *const c_char {
            std::ptr::null()
        }
        unsafe extern "system" fn invalid_utf8_version() -> *const c_char {
            c"\xff".as_ptr()
        }
        unsafe extern "system" fn wrong_version() -> *const c_char {
            c"1.24.4".as_ptr()
        }
        unsafe extern "system" fn expected_version() -> *const c_char {
            c"1.24.2".as_ptr()
        }
        unsafe extern "system" fn null_api(version: u32) -> *const ort::sys::OrtApi {
            REQUESTED_VERSION.store(version, Ordering::Relaxed);
            std::ptr::null()
        }

        // SAFETY: `read_ort_api` handles null `OrtApiBase` pointers.
        assert!(unsafe { read_ort_api(std::ptr::null()) }.is_err());

        for version_fn in [null_version, invalid_utf8_version, wrong_version] {
            let base = ort::sys::OrtApiBase {
                GetApi: null_api,
                GetVersionString: version_fn,
            };
            // SAFETY: `base` is a valid stack `OrtApiBase` with test callbacks.
            assert!(unsafe { read_ort_api(&base) }.is_err());
        }

        REQUESTED_VERSION.store(0, Ordering::Relaxed);
        let base = ort::sys::OrtApiBase {
            GetApi: null_api,
            GetVersionString: expected_version,
        };
        // SAFETY: `base` is a valid stack `OrtApiBase` with test callbacks.
        assert!(unsafe { read_ort_api(&base) }.is_err());
        assert_eq!(
            REQUESTED_VERSION.load(Ordering::Relaxed),
            ort::sys::ORT_API_VERSION
        );
    }

    #[cfg(unix)]
    #[test]
    fn runtime_probe_and_api_table_initialize_cleanly() -> anyhow::Result<()> {
        use std::ffi::c_char;

        unsafe extern "system" fn expected_version() -> *const c_char {
            c"1.24.2".as_ptr()
        }
        unsafe extern "system" fn live_api(version: u32) -> *const ort::sys::OrtApi {
            assert_eq!(version, ort::sys::ORT_API_VERSION);
            ort::api()
        }

        probe_runtime()?;
        let base = ort::sys::OrtApiBase {
            GetApi: live_api,
            GetVersionString: expected_version,
        };
        // SAFETY: `live_api` returns the live linked ONNX Runtime `OrtApi` table.
        let api = unsafe { read_ort_api(&base) }?;
        assert_eq!(api.CreateStatus as usize, ort::api().CreateStatus as usize);
        assert_eq!(
            api.CreateExternalInitializerInfo as usize,
            ort::api().CreateExternalInitializerInfo as usize
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn loading_a_missing_or_invalid_dll_returns_an_error_promptly() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("boubou-onnx-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let missing = dir.join("missing-onnxruntime.dll");
        let invalid = dir.join("invalid-onnxruntime.dll");
        std::fs::write(&invalid, b"not a dll")?;

        let missing_err = load_library_api(&missing);
        let invalid_err = load_library_api(&invalid);
        let _ = std::fs::remove_dir_all(&dir);

        assert!(missing_err.is_err());
        assert!(invalid_err.is_err());
        Ok(())
    }
}

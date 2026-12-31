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

// Without a graph, only a session builder proves that ONNX Runtime initializes.
fn probe_runtime() -> anyhow::Result<()> {
    #[cfg(windows)]
    load_runtime()?;
    ort::session::Session::builder()?;
    Ok(())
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
        file.metadata()?.len() == 14_148_680,
        "Unexpected ONNX Runtime"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    anyhow::ensure!(
        data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes))
            == "114947d633e6844ce3c4b51ef6678f776628571d08a5763859c61642c8dcca9c",
        "Unexpected ONNX Runtime"
    );
    anyhow::ensure!(
        ort::init_from(path)?.with_telemetry(false).commit(),
        "ONNX Runtime already loaded"
    );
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
}

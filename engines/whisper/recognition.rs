use crate::{ggml, worker::Job};
use anyhow::{Context, Result, bail, ensure};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

pub struct Recognizer {
    context: WhisperContext,
    settings: Vec<(Option<&'static str>, FullParams<'static, 'static>)>,
}

impl Recognizer {
    pub fn load(weights: &[u8], languages: i32) -> Result<Self> {
        let variant = match languages {
            99 if weights.get(20..24) == Some(&4u32.to_le_bytes()) => "tiny",
            99 => "base",
            100 => "large-v3-turbo",
            _ => bail!("Unsupported Whisper language count"),
        };
        let (words, _) = ggml::scan(std::io::Cursor::new(weights), variant)
            .context("Incompatible Whisper export")?;
        whisper_rs::install_logging_hooks();
        let mut options = WhisperContextParameters::default();
        options
            .use_gpu(cfg!(all(target_os = "macos", target_arch = "aarch64")))
            .flash_attn(true);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let before = metal_bytes()?;
        let context = WhisperContext::new_from_buffer_with_params(weights, options)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        ensure!(
            metal_bytes()? > before,
            "Whisper weights did not load on Metal"
        );
        ensure!(
            context.is_multilingual()
                && context.token_eot() as usize == words
                && context.token_translate() - context.token_lang(0) == languages,
            "Incompatible Whisper export"
        );

        // whisper-rs 0.16 retains a C string per set_language call. Build the
        // available set once. Language tokens precede the translation token.
        let codes = (0..languages).map(whisper_rs::get_lang_str);
        // whisper.cpp defaults to the host's core count even when a Linux
        // service can use only one CPU. Limit pinned decoding to its share.
        #[cfg(target_os = "linux")]
        let threads = crate::worker::pinned()
            .then(|| std::thread::available_parallelism().map_or(1, |n| n.get().min(4)) as i32);
        let settings = std::iter::once(None)
            .chain(codes)
            .map(|language| {
                let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
                #[cfg(target_os = "linux")]
                if let Some(threads) = threads {
                    params.set_n_threads(threads);
                }
                params.set_language(language);
                params.set_print_progress(false);
                params.set_temperature_inc(0.0);
                // Reusing text across windows can repeat entire sentences.
                params.set_n_max_text_ctx(0);
                (language, params)
            })
            .collect();
        Ok(Self { context, settings })
    }

    pub fn recognize(
        &self,
        pcm: &[i16],
        language: Option<&str>,
        job: &Job,
    ) -> Result<(String, Option<&'static str>)> {
        let (_, params) = self
            .settings
            .iter()
            .find(|(code, _)| *code == language)
            .context("Unsupported Whisper language")?;
        let model = self.context.model_type_readable_str()?;
        let windows = speech(pcm, model, || job.cancelled());
        if windows.is_empty() || job.cancelled() {
            return Ok((String::new(), None));
        }

        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let before = metal_bytes()?;
        let mut state = self.context.create_state()?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        ensure!(
            metal_bytes()? > before,
            "Whisper decoder did not load on Metal"
        );
        unsafe extern "C" fn cancelled(data: *mut std::ffi::c_void) -> bool {
            // SAFETY: each full() call borrows the job below for its entire duration.
            unsafe { &*data.cast::<Job>() }.cancelled()
        }
        let mut params = params.clone();
        // SAFETY: whisper.cpp calls the callback synchronously between graphs.
        // It only polls the socket and cannot unwind or change the decoder.
        unsafe {
            params.set_abort_callback(Some(cancelled));
            params.set_abort_callback_user_data(std::ptr::from_ref(job).cast_mut().cast());
        }
        let mut text = Vec::new();
        let mut detected = None;
        for samples in windows {
            // State creation and segment extraction can outlast the request.
            if job.cancelled() {
                return Ok((String::new(), None));
            }
            let result = state.full(params.clone(), &samples);
            if job.cancelled() {
                return Ok((String::new(), None));
            }
            result?;
            if detected.is_none() && state.full_n_segments() > 0 {
                detected = whisper_rs::get_lang_str(state.full_lang_id_from_state());
            }
            for segment in state.as_iter() {
                text.extend_from_slice(segment.to_bytes()?);
            }
        }
        Ok((std::str::from_utf8(&text)?.trim().to_owned(), detected))
    }
}

// Whisper guesses words in silent windows. Keep half a second beside every
// detected frame, including quiet consonants at either edge of speech.
fn speech(pcm: &[i16], model: &str, cancelled: impl Fn() -> bool) -> Vec<Vec<f32>> {
    const FRAME: usize = 256;
    const PAD: usize = 8_000;
    let mut pauses = 0;
    let mut detector = earshot::Detector::default();
    let mut windows = Vec::new();
    let mut samples = Vec::new();
    let mut voiced_end = 0;
    let mut padded_end = 0;
    for (i, frame) in pcm.as_chunks::<FRAME>().0.iter().enumerate() {
        if i.is_multiple_of(64) && cancelled() {
            return Vec::new();
        }
        if detector.predict_i16(frame) < 0.5 {
            continue;
        }
        // Cut in a pause of at least 200 ms, keeping both quiet edges.
        let pos = i * FRAME;
        let pause = voiced_end != 0 && pos - voiced_end >= 3_200;
        pauses += usize::from(pause);
        // Tiny can skip a whole phrase in a series of short utterances.
        // Keep longer windows for continuous speech and bound the cost of brief bursts.
        let dense = model == "tiny" && pauses >= 8;
        let split_seconds = if dense { 10 } else { 24 };
        if pause && samples.len() >= split_seconds * 16_000 {
            pauses = 0;
            let cut = padded_end.min((voiced_end + pos) / 2);
            samples.truncate(samples.len() - (padded_end - cut));
            windows.push(std::mem::take(&mut samples));
            padded_end = cut;
        }
        voiced_end = pos + FRAME;
        let start = padded_end.max(pos.saturating_sub(PAD));
        padded_end = (voiced_end + PAD).min(pcm.len());
        samples.extend(
            pcm[start..padded_end]
                .iter()
                .map(|&s| f32::from(s) / 32768.0),
        );
    }
    if !samples.is_empty() {
        windows.push(samples);
    }
    windows
}

// use_gpu is advisory. This worker owns one model and one state at a time.
// ggml Metal reports the process's MTLDevice.currentAllocatedSize as total - free.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn metal_bytes() -> Result<usize> {
    // SAFETY: ggml owns registered devices. Both outputs are live during the call.
    unsafe {
        let device = whisper_rs::whisper_rs_sys::ggml_backend_dev_by_name(c"Metal".as_ptr());
        ensure!(!device.is_null(), "Metal is unavailable");
        let (mut free, mut total) = (0, 0);
        whisper_rs::whisper_rs_sys::ggml_backend_dev_memory(device, &mut free, &mut total);
        Ok(total.saturating_sub(free))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiny_splits_earlier_without_losing_or_repeating_samples() {
        // One second of harmonics, half a second of silence, repeated for 21 s.
        let mut burst: Vec<i16> = (0..16_000).map(|i| (i % 150 - 75) * 80).collect();
        burst.resize(24_000, 0);
        let pcm = burst.repeat(14);
        let base = speech(&pcm, "base", || false);
        let tiny = speech(&pcm, "tiny", || false);
        assert_eq!(base.len(), 1);
        assert_eq!(tiny.len(), 2);
        assert!(tiny.iter().flatten().eq(&base[0]));
        let mut sustained = burst[..16_000].repeat(18);
        sustained.extend([0; 8_000]);
        sustained.extend(burst);
        assert_eq!(speech(&sustained, "tiny", || false).len(), 1);
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_WHISPER_BASE"]
    fn readiness_requires_complete_weights_and_the_advertised_vocabulary() -> Result<()> {
        let mut base = std::fs::read(std::env::var("BOUBOU_TEST_WHISPER_BASE")?)?;
        Recognizer::load(&base, 99)?;
        assert!(Recognizer::load(&base, 100).is_err());
        assert!(Recognizer::load(&base[..base.len() - 1], 99).is_err());
        // Preserve the GGML dimensions but omit the filters, vocabulary and tensors.
        let mut empty = base[..48].to_vec();
        empty.extend_from_slice(&[0; 12]);
        assert!(Recognizer::load(&empty, 99).is_err());
        base[48..56].rotate_left(4); // Transposed filters occupy the same bytes.
        assert!(Recognizer::load(&base, 99).is_err());
        base[48..56].rotate_left(4);

        // Base's 14-word header and 80 × 201 filters precede the vocabulary.
        // Remove the first word and lower the count so the tensor spans still fit.
        let vocab = (14 + 80 * 201) * 4;
        let words = ggml::scan(std::io::Cursor::new(&base), "base")?.0 - 1;
        assert_eq!(&base[vocab + 4..vocab + 9], b"\x01\0\0\0!");
        base.splice(vocab..vocab + 9, (words as u32).to_le_bytes());
        assert!(ggml::scan(std::io::Cursor::new(&base), "base").is_err());
        assert!(Recognizer::load(&base, 99).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_WHISPER_BASE"]
    fn readiness_rejects_a_repeated_tensor_of_the_same_shape() -> Result<()> {
        let mut base = std::fs::read(std::env::var("BOUBOU_TEST_WHISPER_BASE")?)?;
        let value = b"decoder.blocks.0.attn.value.weight";
        let start = base.windows(value.len()).position(|s| s == value).unwrap();
        base[start..start + value.len()].copy_from_slice(b"decoder.blocks.0.attn.query.weight");
        assert!(ggml::scan(std::io::Cursor::new(&base), "base").is_err());
        Ok(())
    }
}

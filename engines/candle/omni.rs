//! OmniVoice uses the embedded export contract and exactly the inherited files.
use crate::{DTYPE, METAL, protocol, reference, speech};
use anyhow::{Context, Result, ensure};
use candle_core::pickle::{Object, Stack};
use std::{
    io::{Cursor, Read},
    path::PathBuf,
    sync::Arc,
};
use talechime_omnivoice::{
    DTypeSpec, DeviceSpec, RuntimeOptions,
    artifacts::RuntimeArtifacts,
    contracts::{
        GenerationConfig, GenerationRequest, I64Tensor2, ReferenceAudioInput, VoiceClonePrompt,
        WaveformInput,
    },
    frontend::resolve_language,
    pipeline::Pipeline,
    stage0_model::CancellationProbe,
};

pub fn serve(files: [PathBuf; 7], stock: bool) -> Result<()> {
    let names = [
        "config.json",
        "model.safetensors",
        "tokenizer.json",
        "tokenizer_config.json",
        "audio_tokenizer/config.json",
        "audio_tokenizer/model.safetensors",
        "audio_tokenizer/preprocessor_config.json",
    ];
    #[cfg(target_os = "macos")]
    let files = macos_files(files)?;
    let files = names.into_iter().map(PathBuf::from).zip(files).collect();
    let options = RuntimeOptions::for_resolved_files()
        .with_device(if METAL {
            DeviceSpec::Metal
        } else {
            DeviceSpec::Cpu
        })
        .with_dtype(if METAL {
            DTypeSpec::BF16
        } else {
            DTypeSpec::F32
        });
    let reader = Pipeline::from_runtime_artifacts(options, RuntimeArtifacts::from_files(&files)?)?;
    ensure!(
        reader.stage0().device().is_metal() == METAL && reader.stage0().runtime_dtype() == DTYPE
    );
    // The library initializes both weight sets lazily. Do one bounded step
    // with no user data before confirming readiness, then reseed each job.
    let probe = GenerationRequest::new_text_only("A")
        .with_duration(0.5)
        .with_generation_config(GenerationConfig {
            num_step: 1,
            postprocess_output: false,
            ..Default::default()
        });
    reader.generate(&probe)?;
    ensure!(reader.stage0().is_loaded() && reader.stage1().is_loaded());
    let fixed = stock.then(stock_prompt).transpose()?;
    let ready = if stock {
        protocol::STOCK
    } else {
        protocol::OMNI
    };
    super::serve(ready, !stock, |input, job| {
        let language = protocol::omni_language(&input.language).context("Unknown language")?;
        ensure!(resolve_language(Some(language)).as_deref() == Some(language));
        reader.set_seed(crate::random_seed())?;
        let request = GenerationRequest::new_text_only(input.text).with_language(language);
        let request = if let Some(prompt) = &fixed {
            request.with_voice_clone_prompt(prompt.clone())
        } else {
            let (wav, words) = input.reference.context("Missing reference")?;
            let audio = WaveformInput::mono(reference::<24000>(wav)?, 24000);
            request
                .with_ref_audio(ReferenceAudioInput::Waveform(audio))
                .with_ref_text(words)
        };
        let active = job.clone();
        reader.set_cancellation_probe(Some(CancellationProbe(Arc::new(move || {
            active.cancelled()
        }))));
        let result = reader.generate(&request);
        reader.set_cancellation_probe(None);
        if job.cancelled() {
            return Ok(());
        }
        let audio = result?;
        ensure!(audio.len() == 1 && audio[0].sample_rate == 24000 && !audio[0].samples.is_empty());
        speech::send(job, &audio[0].samples, 24000)
    })
}

// This is the packaged synthetic stock prompt, never an uploaded checkpoint.
// Candle reads the metadata as data. No Python objects or code are loaded.
fn stock_prompt() -> Result<VoiceClonePrompt> {
    let bytes = include_bytes!("../voices/omnivoice.prompt");
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes.as_slice()))?;
    let mut stack = Stack::empty();
    stack.read_loop(&mut std::io::BufReader::new(archive.by_name("C/data.pkl")?))?;
    let Object::Dict(entries) = stack.finalize()? else {
        anyhow::bail!("Invalid stock prompt")
    };
    let (mut text, mut rms) = (None, None);
    for entry in entries {
        match entry {
            (Object::Unicode(key), Object::Unicode(value)) if key == "ref_text" => {
                text = Some(value)
            }
            (Object::Unicode(key), Object::Float(value)) if key == "ref_rms" => {
                rms = Some(value as f32)
            }
            _ => {}
        }
    }
    let mut matrix = [0; 8 * 133 * 8];
    archive.by_name("C/data/0")?.read_exact(&mut matrix)?;
    let tokens = matrix
        .as_chunks::<8>()
        .0
        .iter()
        .copied()
        .map(i64::from_le_bytes)
        .collect();
    Ok(VoiceClonePrompt {
        ref_text: text.context("Missing stock transcript")?,
        ref_audio_tokens: I64Tensor2::new((8, 133), tokens)?,
        ref_rms: Some(rms.context("Missing stock loudness")?),
    })
}

// Reopening /dev/fd on Darwin shares the same offset. OmniVoice reads
// each JSON config and weight header several times. Make independent APFS
// clones of the checked descriptors before loading, outside the model cache.
#[cfg(target_os = "macos")]
fn macos_files(mut files: [PathBuf; 7]) -> Result<[PathBuf; 7]> {
    use std::{ffi::CString, fs, os::fd::AsRawFd};
    let dir = PathBuf::from(
        std::env::var_os("BOUBOU_MODEL_SCRATCH").context("Missing scratch directory")?,
    );
    let parent = fs::File::open(&dir)?;
    for (index, path) in files.iter_mut().enumerate() {
        let source = fs::File::open(&*path)?;
        let name = CString::new(index.to_string())?;
        // SAFETY: both files and the NUL-terminated relative name live through this call.
        let result =
            unsafe { libc::fclonefileat(source.as_raw_fd(), parent.as_raw_fd(), name.as_ptr(), 0) };
        *path = dir.join(index.to_string());
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(libc::EXDEV | libc::ENOTSUP)) {
                return Err(error.into());
            }
            // Non-APFS cache. Copy only the open public model file.
            std::io::copy(&mut &source, &mut fs::File::create_new(&*path)?)?;
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stock_prompt_has_eight_codebooks_and_the_original_loudness() -> Result<()> {
        let prompt = stock_prompt()?;
        assert!(!prompt.ref_text.trim().is_empty());
        assert_eq!(prompt.ref_audio_tokens.data.len(), 8 * 133);
        assert!(
            prompt
                .ref_audio_tokens
                .data
                .iter()
                .all(|id| (0..1024).contains(id))
        );
        assert_eq!(prompt.ref_rms, Some(0.07624499));
        Ok(())
    }
}

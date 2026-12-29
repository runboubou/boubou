//! One verified native reader per process. A reference request gets a fresh worker.
#[path = "../frames.rs"]
mod frames;
mod omnivoice;
mod protocol;
#[path = "../resample.rs"]
mod resample;
#[path = "../speech.rs"]
mod speech;
mod wav;
#[path = "../worker.rs"]
mod worker;

use anyhow::{Context, Result, bail, ensure};
use candle_core::{DType, Device};
use resample::Resampler;
use std::{
    hash::{BuildHasher, RandomState},
    path::PathBuf,
    sync::Arc,
};
use talechime_qwen3_tts::{AudioBuffer, ModelFiles, Qwen3TTS, Speaker, SynthesisOptions};
use talechime_voxcpm as vox;
use worker::Job;

const METAL: bool = cfg!(all(target_os = "macos", target_arch = "aarch64"));
const DTYPE: DType = if METAL { DType::BF16 } else { DType::F32 };

fn device() -> Result<Device> {
    Ok(if METAL {
        Device::new_metal(0)?
    } else {
        Device::Cpu
    })
}

fn main() -> std::process::ExitCode {
    worker::main(|| {
        let mut args = std::env::args().skip(1);
        let family = args.next().context("Missing reader")?;
        let mut files = Vec::new();
        while args.len() != 0 {
            files.push(worker::asset(&mut args, false)?.0);
        }
        match family.as_str() {
            "qwen-custom" | "qwen-base" => qwen(
                files.try_into().ok().context("Expected six Qwen files")?,
                family == "qwen-custom",
            ),
            "voxcpm" => voxcpm(
                files
                    .try_into()
                    .ok()
                    .context("Expected four VoxCPM2 files")?,
            ),
            "omni-stock" | "omni" => omnivoice::serve(
                files
                    .try_into()
                    .ok()
                    .context("Expected seven OmniVoice files")?,
                family == "omni-stock",
            ),
            _ => bail!("Unknown reader"),
        }
    })
}

struct Input<'a> {
    text: String,
    language: String,
    reference: Option<(&'a [u8], String)>,
}

impl<'a> Input<'a> {
    fn parse(bytes: &'a [u8], with_reference: bool) -> Result<Self> {
        let index = bytes
            .iter()
            .position(|&b| b == 0)
            .context("Missing speech input")?;
        let head = &bytes[..index];
        let body = &bytes[index + 1..];
        if with_reference {
            let (text, language, transcript): (String, String, String) =
                serde_json::from_slice(head)?;
            ensure!(!transcript.trim().is_empty() && !body.is_empty());
            Ok(Self {
                text,
                language,
                reference: Some((body, transcript)),
            })
        } else {
            Ok(Self {
                text: std::str::from_utf8(body)?.into(),
                language: std::str::from_utf8(head)?.into(),
                reference: None,
            })
        }
    }
}

fn random_seed() -> u64 {
    RandomState::new().hash_one(())
}

fn serve(
    ready: &[u8],
    with_reference: bool,
    mut read: impl FnMut(Input<'_>, &Arc<Job>) -> Result<()>,
) -> Result<()> {
    let max = if with_reference { 26 << 20 } else { 32 * 1024 };
    worker::serve(ready, max, |bytes, job| {
        let input = Input::parse(bytes, with_reference)?;
        ensure!(!input.text.trim().is_empty() && input.text.chars().count() <= 4096);
        read(input, job)
    })
}

// Decode the checked reference only inside its private process. Convert directly
// to the requested encoder rate so VoxCPM2 does not go through 24 kHz first.
fn reference<const RATE: u32>(wav: &[u8]) -> Result<Vec<f32>> {
    let mut reader = wav::reader(wav)?;
    let spec = reader.spec();
    ensure!(spec.sample_rate > 0 && spec.channels > 0);
    let mut samples = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<Vec<_>, _>>()?,
        hound::SampleFormat::Int => {
            let scale = (1u64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.map(|v| v as f32 / scale))
                .collect::<Result<_, _>>()?
        }
    };
    ensure!(!samples.is_empty() && samples.iter().all(|s| s.is_finite()));
    let channels = usize::from(spec.channels);
    if channels > 1 {
        samples = samples
            .chunks_exact(channels)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32)
            .collect();
    }
    if spec.sample_rate == RATE {
        return Ok(samples);
    }
    let mut converter = Resampler::<RATE>::new(spec.sample_rate);
    let mut out = Vec::new();
    converter.push(&samples, &mut out);
    converter.finish(&mut out);
    Ok(out.into_iter().map(|s| f32::from(s) / 32768.).collect())
}

fn qwen(
    [
        config,
        weights,
        speech_weights,
        vocab,
        merges,
        tokenizer_config,
    ]: [PathBuf; 6],
    custom: bool,
) -> Result<()> {
    let model = Qwen3TTS::from_files(
        &ModelFiles {
            config,
            weights,
            speech_weights,
            vocab,
            merges,
            tokenizer_config,
        },
        device()?,
    )?;
    ensure!(model.model_type().is_some() && model.device().is_metal() == METAL);
    let ready = if custom {
        ensure!(model.supports_preset_speakers());
        protocol::CUSTOM
    } else {
        ensure!(model.supports_voice_cloning() && model.has_speech_encoder());
        protocol::BASE
    };
    serve(ready, !custom, |input, job| {
        let (speaker, language) = if custom {
            let (voice, code) = input.language.split_once(':').context("Missing speaker")?;
            (Some(voice.parse::<Speaker>()?), code.parse()?)
        } else {
            (None, input.language.parse()?)
        };
        let prompt = if let Some((wav, words)) = &input.reference {
            let audio = AudioBuffer::new(reference::<24000>(wav)?, 24000);
            let prompt = model.create_voice_clone_prompt(&audio, Some(words))?;
            ensure!(prompt.ref_text_ids.is_some() && prompt.ref_codes.is_some());
            Some(prompt)
        } else {
            None
        };
        for text in speech::pieces(&input.text, 160) {
            if job.cancelled() {
                break;
            }
            let mut options = SynthesisOptions {
                // The unseeded 0.5.0 sampler draws only the bottom 6% of
                // the cumulative distribution, often missing the stop token.
                seed: Some(random_seed()),
                top_p: 1.0,
                chunk_frames: 4,
                ..Default::default()
            };
            let mut reader = if let Some(speaker) = speaker {
                // At 12.5 frames/s a short prompt can drift for minutes before EOS.
                // Keep 28.8 s for slow speech and scale longer passages by character.
                options.max_length = (8 * text.chars().count()).max(360);
                model.synthesize_streaming(text, speaker, language, options)?
            } else {
                model.synthesize_voice_clone_streaming(
                    text,
                    prompt.as_ref().context("Missing reference")?,
                    language,
                    options,
                )?
            };
            while let Some(chunk) = reader.next_chunk_with_cancel(|| job.cancelled())? {
                ensure!(chunk.sample_rate == 24000);
                speech::send(job, &chunk.samples, chunk.sample_rate)?;
            }
            ensure!(
                job.cancelled() || reader.is_done(),
                "Qwen reached its frame limit"
            );
        }
        Ok(())
    })
}

fn voxcpm([config, model, tokenizer, vae]: [PathBuf; 4]) -> Result<()> {
    let mut reader = vox::Model::load_original_files(
        &config,
        &tokenizer,
        &model,
        &vae,
        &device()?,
        DTYPE,
        &|| false,
    )?;
    serve(protocol::VOX, true, |input, job| {
        let options = vox::Options {
            seed: random_seed(),
            // The decoder also bounds each passage by its actual token count.
            max_frames: 1024,
            ..Default::default()
        };
        let (wav, words) = input.reference.context("Missing reference")?;
        let cancelled = || job.cancelled();
        let prompt = reader.reference(&reference::<16000>(wav)?, Some(words), &cancelled)?;
        let mut converter = Resampler::<24000>::new(vox::SAMPLE_RATE);
        let mut pcm = Vec::new();
        for text in speech::pieces(&input.text, 160) {
            if cancelled() {
                return Ok(());
            }
            // VoxCPM tokenizes transcript + passage as one string. Keep the
            // first word of each passage separate from the last reference word.
            let result = reader.generate(
                &format!(" {text}"),
                Some(&prompt),
                &options,
                &cancelled,
                |block| {
                    if !block.iter().all(|s| s.is_finite()) {
                        candle_core::bail!("Invalid VoxCPM2 samples");
                    }
                    converter.push(block, &mut pcm);
                    speech::pcm(job, &pcm).map_err(candle_core::Error::wrap)?;
                    pcm.clear();
                    Ok(())
                },
            )?;
            match result {
                vox::Outcome::Truncated => bail!("VoxCPM2 reached its frame limit"),
                vox::Outcome::Cancelled => return Ok(()),
                vox::Outcome::Eos => (),
            }
        }
        converter.finish(&mut pcm);
        speech::pcm(job, &pcm)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_preserves_left_aligned_pcm_in_an_extensible_wav() -> Result<()> {
        let mut wav = std::io::Cursor::new(Vec::new());
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 24000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::new(&mut wav, spec)?;
        writer.write_sample(1_i32 << 30)?;
        writer.write_sample(-(1_i32 << 30))?;
        writer.finalize()?;
        let mut wav = wav.into_inner();
        // 24 valid bits in a 32-bit container.
        wav[38..40].copy_from_slice(&24_u16.to_le_bytes());
        assert_eq!(reference::<24000>(&wav)?, [0.5, -0.5]);
        Ok(())
    }
}

//! Pocket and Phonon on xn's f32 CPU backend. The host passes only read-only
//! descriptors and a private socket. No model search, network or audio device.
#[path = "../frames.rs"]
mod frames;
#[path = "../pcm.rs"]
mod pcm;
mod phonon;
mod protocol;
mod text;
#[path = "../worker.rs"]
mod worker;

use anyhow::{Context, Result, bail, ensure};
use protocol::{MAX_TEXT_BYTES, READY};
use ptts::{
    flow_lm::{FlowLMState, NormalRng, StepInput},
    plan::{Chunk, EosPolicy},
    transformer::{LayerAttentionState, StreamingMHAState, StreamingTransformerState},
    tts_model::{TTSConfig, TTSModel, TTSState},
};
use std::process::ExitCode;
use xn::{CPU, CpuDevice, Tensor, Unquantized, nn::VB};

type Cpu = Unquantized<f32, CpuDevice>;
type Voice = StreamingTransformerState<f32, CpuDevice>;
const FRAME_RATE: f64 = 12.5;
// Decoder output per latent at 24 kHz, independent of the transport limit.
const CODEC_FRAME_SAMPLES: usize = 1920;
// Preserve the seed used by ptts::synth::SynthBuilder.
const PHONON_SEED: u64 = 4_242_424_242_424_242;

// Stock voices contain a filled K/V prefix in each attention layer, not
// the speaker embeddings accepted by the generic ptts voice loader.
fn voice(bytes: &[u8], config: &TTSConfig) -> Result<Voice> {
    let file = safetensors::SafeTensors::deserialize(bytes)?;
    let lm = &config.flow_lm;
    let mut layers = Vec::new();
    for i in 0..lm.num_layers {
        let name = format!("transformer.layers.{i}.self_attn");
        let offset = file.tensor(&format!("{name}/offset"))?;
        ensure!(
            offset.dtype() == safetensors::Dtype::I64 && offset.shape() == [1],
            "Incompatible voice offset"
        );
        let used = usize::try_from(i64::from_le_bytes(offset.data().try_into()?))?;
        let cache = file.tensor(&format!("{name}/cache"))?;
        let heads = lm.num_kv_heads.unwrap_or(lm.num_heads);
        let dim = lm.attn_dim.unwrap_or(lm.d_model) / lm.num_heads;
        ensure!(
            cache.dtype() == safetensors::Dtype::F32
                && used > 0
                && cache.shape() == [2, 1, used, heads, dim],
            "Incompatible voice"
        );
        let plane = |data: &[u8]| {
            let values = data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|v| f32::from_le_bytes(*v))
                .collect();
            Tensor::from_vec(values, (1, used, heads, dim), &CPU)
        };
        let (keys, values) = cache.data().split_at(cache.data().len() / 2);
        layers.push(LayerAttentionState::FlowLm(StreamingMHAState {
            k_cache: plane(keys)?,
            v_cache: plane(values)?,
            current_end: used,
        }));
    }
    Ok(Voice {
        layer_states: layers,
    })
}

struct Generator {
    model: TTSModel<Cpu>,
    voice: FlowLMState<Cpu>,
    phonon: bool,
}

struct Pocket {
    generator: Generator,
    language: String,
}

fn tokenizer(bytes: &[u8], config: &TTSConfig) -> Result<ptts::tok::Tok> {
    let spec: serde_json::Value = serde_json::from_slice(bytes)?;
    let model = &spec["model"];
    ensure!(
        model["type"] == "Unigram"
            && model["vocab"]
                .as_array()
                .is_some_and(|entries| entries.len() == config.flow_lm.n_bins),
        "Tokenizer does not match the voice model"
    );
    Ok(ptts::tok::Tok::from_bytes(bytes)?)
}

// The 4.0.1 release has seven tensor layouts. Models and voice states
// select one explicitly. The decoder context excludes the current frame.
fn layout_config(layout: &str) -> Result<TTSConfig> {
    use ptts::flow_lm::FlowType;
    let mut config: TTSConfig = serde_json::from_str(include_str!("base_config.json"))?;
    let lm = &mut config.flow_lm;
    let codec = &mut config.mimi;
    match layout {
        "base" => (),
        "deep" => lm.num_layers = 24,
        "jan" => codec.inner_dim = Some(512),
        "drift" => lm.flow_type = FlowType::Drifting,
        "2m" | "7m" | "18m" => {
            let (width, heads, ff, attention, kv, rank) = match layout {
                "2m" => (112, 3, 96, Some(192), Some(1), Some(32)),
                "7m" => (224, 8, 224, Some(512), Some(2), Some(64)),
                _ => (512, 8, 512, None, None, None),
            };
            let tiny = layout == "2m";
            lm.d_model = width;
            lm.lut_dim = width;
            lm.num_heads = heads;
            lm.num_layers = 8;
            lm.dim_feedforward = ff;
            lm.attn_dim = attention;
            lm.num_kv_heads = kv;
            lm.lut_rank = rank;
            lm.z_dim = Some(64);
            lm.flow_type = if tiny {
                FlowType::Pointwise
            } else {
                FlowType::Drifting
            };
            lm.flow_depth = 4;
            lm.flow_dim = if tiny { 64 } else { 192 };
            codec.dimension = 128;
            codec.quantizer_output_dimension = 128;
            codec.n_filters = if tiny { 24 } else { 32 };
            codec.kernel_size = 3;
            codec.last_kernel_size = 3;
            codec.transformer_d_model = 128;
            codec.transformer_num_heads = 4;
            codec.transformer_num_layers = if tiny { 4 } else { 12 };
            codec.transformer_context = 49;
            codec.transformer_dim_feedforward = 384;
            config.eos_threshold = -1.;
        }
        _ => bail!("Unknown Pocket layout"),
    }
    Ok(config)
}

impl Pocket {
    fn load(mut args: impl Iterator<Item = String>) -> Result<Self> {
        let layout = args.next().context("Missing Pocket layout")?;
        let language = args.next().context("Missing voice language")?;
        let config = layout_config(&layout)?;
        let tokenizer = tokenizer(&worker::asset(&mut args, true)?.1, &config)?;
        let weights = VB::from_bytes_with_key_map(
            vec![worker::asset(&mut args, true)?.1],
            CPU,
            ptts::loader::remap_key,
        )?;
        let voice = voice(&worker::asset(&mut args, true)?.1, &config)?;
        ensure!(args.next().is_none(), "Unexpected speech resource");
        let model = TTSModel::load(
            &weights.root(),
            Box::new(tokenizer),
            &config,
            &Default::default(),
        )?;
        ensure!(
            model.sample_rate() == 24000 && model.mimi.frame_rate == FRAME_RATE,
            "Unexpected codec"
        );
        Ok(Self {
            generator: Generator {
                model,
                voice: FlowLMState {
                    transformer_state: voice,
                    conditions: None,
                },
                phonon: false,
            },
            language,
        })
    }

    fn speak(&self, input: &str, job: &worker::Job) -> Result<()> {
        let tokenizer = self.generator.tokenizer()?;
        let mut rng = NormalRng::new(0.3, 42)?;
        let mut leading = Some(Vec::new());
        for chunk in text::prompts(tokenizer, input, &self.language)? {
            self.generator.generate(&chunk, &mut rng, |samples| {
                ensure!(!job.cancelled(), "Cancelled");
                // Keep 50 ms for soft consonants. An all-silence failure must
                // not start the audio stream. Preserve later pauses in full.
                if let Some(quiet) = &mut leading {
                    if let Some(at) = samples.iter().position(|s| s.abs() > 0.002) {
                        let keep = 1200usize.saturating_sub(at).min(quiet.len());
                        if keep > 0 {
                            send(job, &quiet[quiet.len() - keep..])?;
                        }
                        let start = at.saturating_sub(1200);
                        leading = None;
                        return send(job, &samples[start..]);
                    }
                    quiet.clear();
                    quiet.extend_from_slice(samples);
                    return Ok(());
                }
                send(job, samples)
            })?;
        }
        ensure!(leading.is_none(), "No speech");
        Ok(())
    }
}

impl Generator {
    fn tokenizer(&self) -> Result<&(dyn ptts::Tokenizer + Send + Sync)> {
        self.model
            .flow_lm
            .conditioner
            .tokenizer
            .as_deref()
            .context("Missing tokenizer")
    }

    fn generate(
        &self,
        chunk: &Chunk,
        rng: &mut NormalRng,
        mut emit: impl FnMut(&[f32]) -> Result<()>,
    ) -> Result<()> {
        let mut state = TTSState {
            flow_lm_state: FlowLMState {
                transformer_state: self
                    .voice
                    .transformer_state
                    .with_seq_budget(chunk.seq_budget() + chunk.frames_after_eos)?,
                conditions: self.voice.conditions.clone(),
            },
        };
        self.model.prompt_text(&mut state, &chunk.tokens)?;
        let mut decoder = self.model.init_mimi_state(1)?;
        let mut previous = None;
        let mut batch = Vec::new();
        let mut eos = EosPolicy::new(chunk.frames_after_eos);
        // Even EOS on the last allowed frame gets its full decoder tail.
        for step in 0..chunk.frame_budget + chunk.frames_after_eos {
            if step >= chunk.frame_budget && !eos.saw_eos() {
                break;
            }
            let input = previous
                .as_ref()
                .map_or(StepInput::Bos { batch: 1 }, StepInput::Latent);
            let (latent, end) = self.model.generate_step(&mut state, input, rng)?;
            // Pocket ignores early EOS and stops before the last step.
            // Phonon decodes the EOS frame and its full tail.
            let stop = eos.should_stop(end && (self.phonon || step >= 6));
            if stop && !self.phonon {
                return Ok(());
            }
            // Keep the first frame immediate, then amortize Phonon's codec passes.
            if self.phonon && step > 0 {
                batch.push(latent.clone());
                if !stop && batch.len() < 4 {
                    previous = Some(latent);
                    continue;
                }
            }
            let frames = batch.len().max(1);
            let audio = if frames > 1 {
                Tensor::cat(&batch.iter().collect::<Vec<_>>(), 1)?
            } else {
                latent.clone()
            };
            batch.clear();
            let mut pcm = self.model.decode_latent(&audio, &mut decoder)?.to_vec()?;
            ensure!(
                pcm.len() == frames * CODEC_FRAME_SAMPLES && pcm.iter().all(|s| s.is_finite()),
                "Invalid PCM"
            );
            if !self.phonon && step == 0 {
                // Fade in the first 5 ms after each codec reset.
                for (i, sample) in pcm.iter_mut().take(120).enumerate() {
                    *sample *= i as f32 / 119.;
                }
            }
            emit(&pcm)?;
            if stop {
                return Ok(());
            }
            previous = Some(latent);
        }
        bail!("Generation limit reached")
    }
}

fn send(job: &worker::Job, block: &[f32]) -> Result<()> {
    for frame in pcm_frames(block) {
        job.send(&frame)?;
    }
    Ok(())
}

fn pcm_frames(block: &[f32]) -> impl Iterator<Item = Vec<u8>> {
    block.chunks(pcm::FRAME_SAMPLES).map(|frame| {
        frame
            .iter()
            .flat_map(|v| ((v.clamp(-1., 1.) * 32767.) as i16).to_le_bytes())
            .collect()
    })
}

// Phonon can generate over half a second of silence after the last word.
// Stream the first 120 ms of quiet immediately. If speech resumes, restore
// the rest of the pause before the new sound. Hold at most one second.
fn phonon_audio(mut emit: impl FnMut(&[f32]) -> Result<()>) -> impl FnMut(&[f32]) -> Result<()> {
    let mut pending = Vec::new();
    let mut quiet = None;
    move |samples| {
        // 10 ms windows at 24 kHz, with a -60 dBFS RMS floor.
        for window in samples.chunks(240) {
            if window.iter().map(|&v| v * v).sum::<f32>() > 1e-6 * window.len() as f32 {
                quiet = Some(0usize);
            } else if let Some(n) = &mut quiet {
                *n += window.len();
            }
        }
        pending.extend_from_slice(samples);
        let held = quiet.unwrap_or(0).saturating_sub(2880).min(24000);
        let ready = pending.len() - held;
        emit(&pending[..ready])?;
        pending.drain(..ready);
        Ok(())
    }
}

fn phonon_model(
    config: &[u8],
    tokens: &[u8],
    weights: &std::path::Path,
    speaker: &[u8],
) -> Result<Generator> {
    use ptts::loader;

    let config = serde_json::from_slice(config)?;
    let tokenizer = tokenizer(tokens, &config)?;
    let weights = loader::load_weights::<Cpu>(weights, &CPU)?;
    let model = TTSModel::load(&weights, Box::new(tokenizer), &config, &Default::default())?;
    if worker::pinned() {
        phonon::speaker(speaker)?;
    }
    let emb = loader::load_voice_emb_from_bytes(
        speaker,
        config.embeddings_ext.as_deref(),
        model.speaker_proj(),
        &CPU,
    )?;
    ensure!(
        model.sample_rate() == 24000 && model.mimi.frame_rate == FRAME_RATE,
        "Unexpected Phonon codec"
    );
    let mut voice = model.init_flow_lm_state(1, model.voice_prompt_len(emb.dim(1usize)?))?;
    voice.flow_lm_state.conditions =
        loader::load_conditions(&weights, &config, &Default::default())?;
    weights.check_all_used_with_ignore(loader::is_unused_by_tts_model)?;
    model.prompt_audio(&mut voice, &emb)?;
    Ok(Generator {
        model,
        voice: voice.flow_lm_state,
        phonon: true,
    })
}

fn phonon(mut args: impl Iterator<Item = String>) -> Result<()> {
    let reader = phonon_model(
        &worker::asset(&mut args, true)?.1,
        &worker::asset(&mut args, true)?.1,
        &worker::asset(&mut args, false)?.0,
        &worker::asset(&mut args, true)?.1,
    )?;
    ensure!(args.next().is_none(), "Unexpected Phonon resource");
    worker::serve(protocol::PHONON, MAX_TEXT_BYTES, |input, job| {
        let mut rng = NormalRng::new(0.3, PHONON_SEED)?;
        for chunk in text::phonon(reader.tokenizer()?, std::str::from_utf8(input)?)? {
            let emit = phonon_audio(|samples| {
                ensure!(!job.cancelled(), "Cancelled");
                send(job, samples)
            });
            let result = reader.generate(&chunk, &mut rng, emit);
            if job.cancelled() {
                return Ok(());
            }
            result?;
        }
        Ok(())
    })
}

fn main() -> ExitCode {
    worker::main(|| {
        xn::set_num_threads(4);
        let mut args = worker::arguments();
        match args.next().as_deref() {
            Some("phonon") => return phonon(args),
            Some("pocket") if !worker::pinned() => (),
            _ => bail!("Unknown xn family"),
        }
        let pocket = Pocket::load(args)?;
        worker::serve(READY, MAX_TEXT_BYTES, |input, job| {
            let result = pocket.speak(std::str::from_utf8(input)?, job);
            if job.cancelled() { Ok(()) } else { result }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use safetensors::{
        Dtype,
        tensor::{TensorView, serialize},
    };

    #[test]
    fn output_splits_at_the_transport_limit_and_truncates_toward_zero() {
        let sizes = |n| {
            pcm_frames(&vec![0.5; n])
                .map(|f| f.len())
                .collect::<Vec<_>>()
        };
        assert!(sizes(0).is_empty());
        assert_eq!(sizes(1920), [3840]);
        assert_eq!(sizes(1921), [3840, 2]);
        assert_eq!(sizes(4 * CODEC_FRAME_SAMPLES), [3840; 4]);
        let mut samples = vec![0.; 1919];
        samples.extend([0.5, -0.5, 1.5, -1.5, 1.5 / 32768.]);
        let bytes: Vec<_> = pcm_frames(&samples).flatten().collect();
        assert!(bytes[..3838].iter().all(|&b| b == 0));
        assert_eq!(
            bytes[3838..],
            [0xff, 0x3f, 0x01, 0xc0, 0xff, 0x7f, 0x01, 0x80, 1, 0]
        );
    }

    #[test]
    fn phonon_streams_the_first_frame_and_keeps_the_whole_middle_pause() -> Result<()> {
        let mut samples = vec![0.0001; 24000 * 3];
        samples[..1920].fill(0.1);
        samples[33600..33840].fill(-0.0011);
        for (end, keep) in [(48000, 33840 + 2880), (72000, 72000 - 24000)] {
            let mut spoken = Vec::new();
            let mut push = phonon_audio(|frame| {
                if spoken.is_empty() {
                    assert_eq!(frame, &samples[..1920]);
                }
                spoken.extend_from_slice(frame);
                Ok(())
            });
            for frame in samples[..end].chunks(1920) {
                push(frame)?;
            }
            drop(push);
            assert_eq!(spoken, &samples[..keep]);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_PHONON and BOUBOU_TEST_PHONON_SPEAKER (The Thing Under the Stairs)"]
    fn phonon_requires_eos_and_emits_the_tail_even_on_the_boundary() -> Result<()> {
        let dir = std::path::PathBuf::from(std::env::var("BOUBOU_TEST_PHONON")?);
        let reader = phonon_model(
            &std::fs::read(dir.join("config.json"))?,
            &std::fs::read(dir.join("tokenizer.json"))?,
            &dir.join("model.safetensors"),
            &std::fs::read(std::env::var("BOUBOU_TEST_PHONON_SPEAKER")?)?,
        )?;
        let text = "Soft, clean, blue, green, left, right, stop, bright, open, close, dark, young, brave, live, free, slow, calm, now, drive, sleep, stay beside the window.";
        let mut chunks = text::phonon(reader.tokenizer()?, text)?;
        assert_eq!(chunks.len(), 1);
        let chunk = &mut chunks[0];
        let read = |chunk: &Chunk| -> Result<usize> {
            let mut frames = 0;
            reader.generate(chunk, &mut NormalRng::new(0.3, PHONON_SEED)?, |pcm| {
                frames += pcm.len() / CODEC_FRAME_SAMPLES;
                Ok(())
            })?;
            Ok(frames)
        };
        let frames = read(chunk)?;
        assert!(frames > ptts::plan::frame_budget(chunk.tokens.len(), FRAME_RATE));
        chunk.frame_budget = frames - chunk.frames_after_eos;
        assert_eq!(read(chunk)?, frames);
        chunk.frame_budget -= 1;
        assert!(read(chunk).is_err());
        Ok(())
    }

    #[test]
    fn a_valid_tokenizer_for_a_different_vocabulary_is_not_a_match() -> Result<()> {
        let config: TTSConfig = serde_json::from_str(include_str!("base_config.json"))?;
        let other=br#"{"version":"1.0","added_tokens":[],"model":{"type":"Unigram","unk_id":0,"vocab":[["<unk>",0.0],["a",-1.0]]}}"#;
        ptts::tok::Tok::from_bytes(other)?;
        assert!(tokenizer(other, &config).is_err());
        Ok(())
    }

    #[test]
    fn stock_voices_use_the_filled_key_and_value_planes_in_every_layer() -> Result<()> {
        let mut config: TTSConfig = serde_json::from_str(include_str!("base_config.json"))?;
        config.flow_lm.num_layers = 1;
        config.flow_lm.num_heads = 1;
        config.flow_lm.d_model = 2;
        let prefix = |used: i64| {
            let data: Vec<_> = [1f32, 2., 3., 4.]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect();
            let offset = used.to_le_bytes();
            serialize(
                [
                    (
                        "transformer.layers.0.self_attn/offset",
                        TensorView::new(Dtype::I64, vec![1], &offset)?,
                    ),
                    (
                        "transformer.layers.0.self_attn/cache",
                        TensorView::new(Dtype::F32, vec![2, 1, 1, 1, 2], &data)?,
                    ),
                ],
                None,
            )
        };
        let voice_state = voice(&prefix(1)?, &config)?;
        let LayerAttentionState::FlowLm(layer) = &voice_state.layer_states[0] else {
            panic!("expected a FlowLM prefix");
        };
        assert_eq!(layer.current_end, 1);
        assert_eq!(layer.k_cache.to_vec()?, [1., 2.]);
        assert_eq!(layer.v_cache.to_vec()?, [3., 4.]);
        assert!(voice(&prefix(2)?, &config).is_err());
        config.flow_lm.num_layers = 2;
        assert!(voice(&prefix(1)?, &config).is_err());
        Ok(())
    }
}

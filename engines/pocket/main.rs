//! Pocket English on xn's f32 CPU backend. The host passes only read-only
//! descriptors and a private socket. No model search, network or audio device.
mod protocol;
mod text;

use anyhow::{Context, Result, bail, ensure};
use protocol::{END, FAILED, FRAME_BYTES, IDLE, MAX_TEXT_BYTES, READY, header, parse};
use ptts::{
    flow_lm::{FlowLMState, NormalRng, StepInput},
    plan::{Chunk, EosPolicy},
    transformer::{LayerAttentionState, StreamingMHAState, StreamingTransformerState},
    tts_model::{TTSConfig, TTSModel, TTSState},
};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{File, OpenOptions},
    io::{Read, Write},
    process::ExitCode,
};
use xn::{CPU, CpuDevice, Tensor, Unquantized, nn::VB};

type Cpu = Unquantized<f32, CpuDevice>;
type Voice = StreamingTransformerState<f32, CpuDevice>;
const FRAME_RATE: f64 = 12.5;

// Check the bytes we actually decode, even if the file changed after publication.
fn read_asset(args: &mut impl Iterator<Item = String>) -> Result<Vec<u8>> {
    let fd: u32 = args.next().context("Missing file")?.parse()?;
    let size: u64 = args.next().context("Missing size")?.parse()?;
    let digest = args.next().context("Missing digest")?;
    let mut bytes = Vec::with_capacity(size as usize);
    File::open(format!("/dev/fd/{fd}"))?
        .take(size + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == size
            && data_encoding::HEXLOWER.encode(&Sha256::digest(&bytes)) == digest,
        "Invalid asset"
    );
    Ok(bytes)
}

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
        let heads = lm.num_heads;
        let dim = lm.d_model / heads;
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

struct Pocket {
    model: TTSModel<Cpu>,
    voice: Voice,
}

impl Pocket {
    fn load() -> Result<Self> {
        let mut args = env::args().skip(1);
        let config: TTSConfig = serde_json::from_str(include_str!("english.json"))?;
        let tokenizer = ptts::tok::Tok::from_bytes(&read_asset(&mut args)?)?;
        let voice = voice(&read_asset(&mut args)?, &config)?;
        let weights = VB::from_bytes_with_key_map(
            vec![read_asset(&mut args)?],
            CPU,
            ptts::loader::remap_key,
        )?;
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
        Ok(Self { model, voice })
    }

    fn speak(&self, input: &str, mut output: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let tokenizer = self
            .model
            .flow_lm
            .conditioner
            .tokenizer
            .as_deref()
            .context("Missing tokenizer")?;
        let mut rng = NormalRng::new(0.3, 42)?;
        let mut leading = Some(Vec::new());
        for chunk in text::prompts(tokenizer, input)? {
            self.generate(&chunk, &mut rng, |samples| {
                ensure!(
                    samples.len() * 2 == FRAME_BYTES && samples.iter().all(|s| s.is_finite()),
                    "Invalid PCM"
                );
                let mut send = |s: &[f32]| {
                    let pcm: Vec<u8> = s
                        .iter()
                        .flat_map(|v| ((v.clamp(-1., 1.) * 32767.) as i16).to_le_bytes())
                        .collect();
                    output(&pcm)
                };
                // Send 32 ms immediately. Keep 50 ms before the first sound for
                // soft consonants, and preserve pauses between later sentences.
                if let Some(quiet) = &mut leading {
                    if let Some(at) = samples.iter().position(|s| s.abs() > 0.002) {
                        let keep = 1200usize.saturating_sub(at).min(quiet.len());
                        if keep > 0 {
                            send(&quiet[quiet.len() - keep..])?;
                        }
                        let start = if quiet.is_empty() {
                            0
                        } else {
                            at.saturating_sub(1200)
                        };
                        leading = None;
                        return send(&samples[start..]);
                    }
                    if quiet.is_empty() {
                        send(&samples[..768])?;
                        quiet.extend_from_slice(&samples[768..]);
                    } else {
                        quiet.clear();
                        quiet.extend_from_slice(samples);
                    }
                    return Ok(());
                }
                send(samples)
            })?;
        }
        ensure!(leading.is_none(), "No speech");
        Ok(())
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
                    .with_seq_budget(chunk.seq_budget() + chunk.frames_after_eos)?,
                conditions: None,
            },
        };
        self.model.prompt_text(&mut state, &chunk.tokens)?;
        let mut decoder = self.model.init_mimi_state(1)?;
        let mut previous = None;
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
            // Pocket ignores early EOS and stops before decoding the last step.
            if eos.should_stop(end && step >= 6) {
                return Ok(());
            }
            let mut pcm = self.model.decode_latent(&latent, &mut decoder)?.to_vec()?;
            if step == 0 {
                // Fade in the first 5 ms after each codec reset.
                for (i, sample) in pcm.iter_mut().take(120).enumerate() {
                    *sample *= i as f32 / 119.;
                }
            }
            emit(&pcm)?;
            previous = Some(latent);
        }
        bail!("Generation limit reached")
    }
}

fn serve() -> Result<()> {
    let mut channel = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fd/4")?;
    xn::set_num_threads(4);
    let pocket = Pocket::load()?;
    channel.write_all(READY)?;
    loop {
        let mut request = [0; 8];
        channel.read_exact(&mut request)?;
        let (job, size) = parse(request);
        ensure!(
            (1..=MAX_TEXT_BYTES).contains(&(size as usize)),
            "Invalid text size"
        );
        let mut input = vec![0; size as usize];
        channel.read_exact(&mut input)?;
        let result = pocket.speak(std::str::from_utf8(&input)?, |pcm| {
            channel.write_all(&header(job, pcm.len() as u32))?;
            channel.write_all(pcm)?;
            Ok(())
        });
        if result.is_err() {
            channel.write_all(&header(job, FAILED))?;
            return result;
        }
        channel.write_all(&header(job, END))?;
        drop(input);
        channel.write_all(&header(job, IDLE))?;
    }
}

fn main() -> ExitCode {
    if serve().is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use safetensors::{
        Dtype,
        tensor::{TensorView, serialize},
    };

    #[test]
    fn stock_voices_use_the_filled_key_and_value_planes_in_every_layer() -> Result<()> {
        let mut config: TTSConfig = serde_json::from_str(include_str!("english.json"))?;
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

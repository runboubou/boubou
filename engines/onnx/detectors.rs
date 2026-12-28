//! Speech detectors on ONNX Runtime's CPU provider, both at 16 kHz:
//! Silero VAD v5 (onnx-community/silero-vad `model.onnx`) scores speech per
//! 32 ms window, and Smart Turn v3.2 (pipecat-ai/smart-turn-v3
//! `smart-turn-v3.2-cpu.onnx`) scores whether the speaker has finished.
//! Upstream inference reads both outputs as probabilities without applying
//! a sigmoid, so neither is applied here. Values outside [0, 1] fail the job.
use anyhow::{Result, bail, ensure};
use ort::{
    session::Session,
    value::{
        TensorElementType::{Float32, Int64},
        TensorRef,
    },
};
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::sync::Arc;

const RATE: i64 = 16_000;

use crate::{
    graph::graph,
    protocol::{STATE_BYTES, WINDOW},
};
/// The last samples of the previous window, prepended to the next.
const CONTEXT: usize = 64;
/// Two recurrent layers of 128 units for one stream.
const STATE: [usize; 3] = [2, 1, 128];

pub struct Silero {
    session: Session,
}

impl Silero {
    pub fn load(bytes: &[u8]) -> Result<Self> {
        let session = graph(
            "Silero",
            bytes,
            [
                &[
                    ("input", Float32, &[-1, -1]),
                    ("state", Float32, &[2, -1, 128]),
                    ("sr", Int64, &[]),
                ],
                &[
                    ("output", Float32, &[-1, 1]),
                    ("stateN", Float32, &[2, -1, 128]),
                ],
            ],
        )?;
        Ok(Self { session })
    }

    /// Recurrent state belongs to the caller. Interleaving recordings or
    /// cancelling a request leaves no state in this worker.
    pub fn scores(
        &mut self,
        prior: &[u8],
        pcm: &[i16],
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        ensure!(prior.len() == STATE_BYTES, "Invalid Silero state");
        let mut output = Vec::with_capacity(STATE_BYTES / 4 + pcm.len().div_ceil(WINDOW));
        output.extend(
            prior
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .map(f32::from_le_bytes),
        );
        ensure!(output.iter().all(|x| x.is_finite()), "Invalid Silero state");
        for window in pcm.chunks(WINDOW) {
            if cancelled() {
                return Ok(Vec::new());
            }
            let score = self.score(&mut output[..STATE_BYTES / 4], window)?;
            output.push(score);
        }
        Ok(output)
    }

    /// Scores the next window of a stream and advances its state. Only the
    /// last window may be shorter. It is zero-padded, as Silero's own
    /// `get_speech_timestamps` pads the final chunk.
    fn score(&mut self, stream: &mut [f32], window: &[i16]) -> Result<f32> {
        ensure!(
            (1..=WINDOW).contains(&window.len()),
            "Invalid Silero window"
        );
        let mut input = [0f32; CONTEXT + WINDOW];
        let (context, state) = stream.split_at_mut(CONTEXT);
        input[..CONTEXT].copy_from_slice(context);
        for (x, &s) in input[CONTEXT..].iter_mut().zip(window) {
            *x = f32::from(s) / 32768.0;
        }
        let out = self.session.run(ort::inputs![
            "input" => TensorRef::from_array_view(([1, CONTEXT + WINDOW], &input[..]))?,
            "state" => TensorRef::from_array_view((STATE, &state[..]))?,
            "sr" => TensorRef::from_array_view(((), &[RATE][..]))?,
        ])?;
        let probability = match out["output"].try_extract_tensor::<f32>()? {
            (shape, &[p]) if shape[..] == [1, 1] && (0.0..=1.0).contains(&p) => p,
            _ => bail!("Unexpected Silero output"),
        };
        let (shape, next) = out["stateN"].try_extract_tensor::<f32>()?;
        ensure!(
            shape[..] == STATE.map(|d| d as i64) && next.iter().all(|x| x.is_finite()),
            "Unexpected Silero state"
        );
        state.copy_from_slice(next);
        context.copy_from_slice(&input[WINDOW..]);
        Ok(probability)
    }
}

/// Smart Turn hears the last 8 s.
const TURN: usize = crate::protocol::TAIL;
const N_FFT: usize = 400;
const HOP: usize = 160;
const BINS: usize = N_FFT / 2 + 1;
const MELS: usize = 80;
/// The STFT yields TURN / HOP + 1 frames. Whisper drops the last.
const FRAMES: usize = TURN / HOP;

pub struct SmartTurn {
    session: Session,
    features: LogMel,
}

impl SmartTurn {
    pub fn load(bytes: &[u8]) -> Result<Self> {
        let session = graph(
            "Smart Turn",
            bytes,
            [
                &[("input_features", Float32, &[-1, MELS as i64, FRAMES as i64])],
                &[("logits", Float32, &[-1, 1])],
            ],
        )?;
        Ok(Self {
            session,
            features: LogMel::new(),
        })
    }

    /// Probability that the turn in `pcm` is complete. Stateless.
    pub fn predict(&mut self, pcm: &[i16]) -> Result<f32> {
        let features = self.features.features(pcm);
        let out = self.session.run(ort::inputs![
            "input_features" => TensorRef::from_array_view(([1, MELS, FRAMES], &*features))?,
        ])?;
        // Despite its name, the exported output is already sigmoid(logit).
        match out["logits"].try_extract_tensor::<f32>()? {
            (shape, &[p]) if shape[..] == [1, 1] && (0.0..=1.0).contains(&p) => Ok(p),
            _ => bail!("Unexpected Smart Turn output"),
        }
    }
}

/// WhisperFeatureExtractor(chunk_length=8) called with do_normalize=True,
/// as Smart Turn's inference does: 80 Slaney mels from a centred,
/// reflect-padded 400-point STFT with a periodic Hann window.
struct LogMel {
    fft: Arc<dyn Fft<f64>>,
    window: Vec<f64>,
    /// [MELS][BINS]
    filters: Vec<f64>,
}

impl LogMel {
    fn new() -> Self {
        let window = (0..N_FFT)
            .map(|n| 0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / N_FFT as f64).cos())
            .collect();
        // Slaney scale: linear to 1 kHz, logarithmic above.
        let step = 27.0 / 6.4f64.ln();
        let mel = |hz: f64| {
            if hz < 1000.0 {
                3.0 * hz / 200.0
            } else {
                15.0 + (hz / 1000.0).ln() * step
            }
        };
        let hz = |mel: f64| {
            if mel < 15.0 {
                200.0 * mel / 3.0
            } else {
                1000.0 * ((mel - 15.0) / step).exp()
            }
        };
        let spacing = mel(RATE as f64 / 2.0) / (MELS + 1) as f64;
        let edges: Vec<f64> = (0..MELS + 2).map(|i| hz(spacing * i as f64)).collect();
        let bin = RATE as f64 / 2.0 / (BINS - 1) as f64;
        let filters = edges
            .windows(3)
            .flat_map(|e| {
                // Triangles normalized to equal area.
                let (lo, mid, hi) = (e[0], e[1], e[2]);
                (0..BINS).map(move |b| {
                    let f = bin * b as f64;
                    let rise = (f - lo) / (mid - lo);
                    let fall = (hi - f) / (hi - mid);
                    rise.min(fall).max(0.0) * 2.0 / (hi - lo)
                })
            })
            .collect();
        Self {
            fft: FftPlanner::new().plan_fft_forward(N_FFT),
            window,
            filters,
        }
    }

    /// [MELS][FRAMES] for the last 8 s of `pcm`, left-padded with silence.
    /// Normalization covers the whole padded input, so it is loudness
    /// independent.
    fn features(&self, pcm: &[i16]) -> Vec<f32> {
        let tail = &pcm[pcm.len().saturating_sub(TURN)..];
        let mut audio = vec![0.0; TURN];
        for (x, &s) in audio[TURN - tail.len()..].iter_mut().zip(tail) {
            *x = f64::from(s) / 32768.0;
        }
        let mean = audio.iter().sum::<f64>() / TURN as f64;
        let variance = audio.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / TURN as f64;
        let scale = (variance + 1e-7).sqrt();
        // Centre frame t on sample t * HOP, mirroring without the edge sample.
        let pad = N_FFT / 2;
        let padded: Vec<f64> = audio[1..=pad]
            .iter()
            .rev()
            .chain(&audio)
            .chain(audio[TURN - 1 - pad..TURN - 1].iter().rev())
            .map(|x| (x - mean) / scale)
            .collect();

        let mut logs = vec![0.0; MELS * FRAMES];
        let mut buffer = vec![Complex::default(); N_FFT];
        let mut power = [0.0; BINS];
        for t in 0..FRAMES {
            let frame = &padded[t * HOP..][..N_FFT];
            for ((b, &x), &w) in buffer.iter_mut().zip(frame).zip(&self.window) {
                *b = Complex::new(x * w, 0.0);
            }
            self.fft.process(&mut buffer);
            for (p, b) in power.iter_mut().zip(&buffer) {
                *p = b.norm_sqr();
            }
            for (m, row) in self.filters.as_chunks::<BINS>().0.iter().enumerate() {
                let energy: f64 = row.iter().zip(&power).map(|(w, p)| w * p).sum();
                logs[m * FRAMES + t] = energy.max(1e-10).log10();
            }
        }
        // Clamp to 80 dB below the loudest value and scale to about [-1, 1].
        let floor = logs.iter().copied().fold(f64::MIN, f64::max) - 8.0;
        logs.into_iter()
            .map(|x| ((x.max(floor) + 4.0) / 4.0) as f32)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(features: &[f32], t: usize) -> Vec<f32> {
        (0..MELS).map(|m| features[m * FRAMES + t]).collect()
    }

    fn signal(len: usize) -> Vec<i16> {
        (0..len)
            .map(|i| ((i as f64 * 0.07).sin() * 4000.0 + (i * 7919 % 1001) as f64 - 500.0) as i16)
            .collect()
    }

    #[test]
    fn features_fill_the_graph_input_and_silence_is_flat() {
        let mel = LogMel::new();
        for len in [0, 1, TURN, 3 * TURN] {
            let features = mel.features(&vec![0; len]);
            // log10(1e-10) = -10 everywhere, then (-10 + 4) / 4.
            assert_eq!(features, vec![-1.5; MELS * FRAMES]);
        }
    }

    #[test]
    fn only_the_last_eight_seconds_count_and_shorter_input_is_left_padded() {
        let mel = LogMel::new();
        let long = signal(TURN + 2 * RATE as usize);
        assert_eq!(
            mel.features(&long),
            mel.features(&long[2 * RATE as usize..])
        );

        // One second of signal occupies only the last 100 frames.
        let short = mel.features(&signal(RATE as usize));
        assert_eq!(column(&short, 0), column(&short, 650));
        assert_ne!(column(&short, 0), column(&short, FRAMES - 1));
    }

    #[test]
    fn normalization_makes_features_independent_of_loudness() {
        let mel = LogMel::new();
        let quiet = signal(3 * RATE as usize);
        let loud: Vec<i16> = quiet.iter().map(|s| s * 2).collect();
        let (a, b) = (mel.features(&quiet), mel.features(&loud));
        assert!(a.iter().zip(&b).all(|(a, b)| (a - b).abs() < 1e-4));
    }

    #[test]
    #[ignore = "requires BOUBOU_TEST_SILERO and BOUBOU_TEST_SMART_TURN with the pinned graphs and an ONNX Runtime library"]
    fn graphs_are_checked_and_scores_are_bounded_per_job() -> Result<()> {
        let silero_graph = std::fs::read(std::env::var("BOUBOU_TEST_SILERO")?)?;
        let turn_graph = std::fs::read(std::env::var("BOUBOU_TEST_SMART_TURN")?)?;
        assert!(Silero::load(&turn_graph).is_err());
        assert!(SmartTurn::load(&silero_graph).is_err());

        let mut silero = Silero::load(&silero_graph)?;
        let blank = [0; STATE_BYTES];
        let offset = STATE_BYTES / 4;
        for (len, windows) in [(0, 0), (1, 1), (WINDOW, 1), (WINDOW + 1, 2)] {
            let output = silero.scores(&blank, &vec![0; len], || false)?;
            let scores = &output[offset..];
            assert_eq!(scores.len(), windows);
            assert!(scores.iter().all(|&p| p < 0.5));
        }
        assert!(
            silero
                .scores(&blank, &vec![0; 8 * WINDOW], || true)?
                .is_empty()
        );
        assert!(silero.scores(&[255; STATE_BYTES], &[1], || false).is_err());
        assert!(silero.scores(&[], &[1], || false).is_err());
        let pcm = signal(RATE as usize);
        let whole = silero.scores(&blank, &pcm, || false)?;
        let split = 3 * WINDOW;
        let first = silero.scores(&blank, &pcm[..split], || false)?;
        let state: Vec<_> = first[..offset]
            .iter()
            .copied()
            .flat_map(f32::to_le_bytes)
            .collect();
        assert_eq!(silero.scores(&blank, &pcm, || false)?, whole);
        let last = silero.scores(&state, &pcm[split..], || false)?;
        assert_eq!(&first[offset..], &whole[offset..offset + 3]);
        assert_eq!(&last[offset..], &whole[offset + 3..]);
        assert_eq!(&last[..offset], &whole[..offset]);

        let mut turn = SmartTurn::load(&turn_graph)?;
        assert!((0.0..=1.0).contains(&turn.predict(&signal(3 * RATE as usize))?));
        assert_eq!(turn.predict(&[])?, turn.predict(&vec![0; 2 * TURN])?);
        Ok(())
    }
}

//! Kaldi log-mel filterbank as the Zipformer2 exports were trained on: 16 kHz
//! samples in [-1, 1), 80 bins over 20 to 7600 Hz, `snip_edges=False`, no dither.
use super::{FRAMES, HOP, MELS};
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::sync::Arc;

const FRAME: usize = 400;
const N_FFT: usize = 512;
/// Kaldi leaves out the Nyquist bin.
const BINS: usize = N_FFT / 2;

pub(super) struct Fbank {
    fft: Arc<dyn Fft<f32>>,
    taper: Vec<f32>,
    /// [MELS][BINS]
    filters: Vec<f32>,
}

impl Fbank {
    pub(super) fn new() -> Self {
        // Povey window: a symmetric Hann window to the power 0.85.
        let taper = (0..FRAME)
            .map(|n| {
                let phase = std::f64::consts::TAU * n as f64 / (FRAME - 1) as f64;
                (0.5 - 0.5 * phase.cos()).powf(0.85) as f32
            })
            .collect();
        // Triangles are linear in mel, not in hertz.
        let mel = |hz: f64| 1127.0 * (1.0 + hz / 700.0).ln();
        let low = mel(20.0);
        let spacing = (mel(7600.0) - low) / (MELS + 1) as f64;
        let filters = (0..MELS)
            .flat_map(|m| {
                (0..BINS).map(move |k| {
                    let at = (mel(k as f64 * 16_000.0 / N_FFT as f64) - low) / spacing;
                    (1.0 - (at - (m + 1) as f64).abs()).max(0.0) as f32
                })
            })
            .collect();
        Self {
            fft: FftPlanner::new().plan_fft_forward(N_FFT),
            taper,
            filters,
        }
    }

    /// [FRAMES][MELS], where `start` is the index in `pcm` of the first
    /// frame's first sample. Audio before index 0 is mirrored and audio past
    /// the end is silent.
    pub(super) fn window(&self, pcm: &[i16], start: isize) -> Vec<f32> {
        let mut logs = Vec::with_capacity(FRAMES * MELS);
        let mut frame = [0.0; FRAME];
        let mut buffer = [Complex::default(); N_FFT];
        for t in 0..FRAMES {
            for (n, x) in frame.iter_mut().enumerate() {
                let at = start + (t * HOP + n) as isize;
                // Kaldi repeats the edge sample: -1 reads 0, -2 reads 1.
                let at = if at < 0 { -1 - at } else { at } as usize;
                *x = f32::from(pcm.get(at).copied().unwrap_or(0)) / 32768.0;
            }
            let mean = frame.iter().sum::<f32>() / FRAME as f32;
            // The taper is zero at the first sample, so its predecessor is moot.
            let mut last = 0.0;
            buffer.fill(Complex::default());
            for ((out, x), w) in buffer.iter_mut().zip(frame).zip(&self.taper) {
                let x = x - mean;
                out.re = (x - 0.97 * last) * w;
                last = x;
            }
            self.fft.process(&mut buffer);
            for filter in self.filters.as_chunks::<BINS>().0 {
                let energy: f32 = filter
                    .iter()
                    .zip(&buffer)
                    .map(|(w, c)| w * c.norm_sqr())
                    .sum();
                logs.push(energy.max(f32::EPSILON).ln());
            }
        }
        logs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(len: usize) -> Vec<i16> {
        (0..len)
            .map(|i| (i * 7919 % 20011) as i16 - 10005)
            .collect()
    }

    /// Values from kaldi-native-fbank 1.24.0 at a mirrored start, in the
    /// middle, and in the last frame, of which only 80 samples are audio.
    #[test]
    fn features_match_kaldi_at_both_edges() {
        let logs = Fbank::new().window(&signal(7000), -120);
        assert_eq!(logs.len(), FRAMES * MELS);
        for (t, expected) in [
            (0, [-9.7427, -1.9539, -0.2867, 1.7587, 2.8011]),
            (20, [-9.8210, -1.5477, -1.6318, 0.4399, 2.8525]),
            (44, [-13.0097, -5.8141, -5.0000, -0.6140, -0.5537]),
        ] {
            for (m, want) in [0, 20, 40, 60, 79].into_iter().zip(expected) {
                let got = logs[t * MELS + m];
                assert!((got - want).abs() < 1e-3, "{t} {m}: {got} != {want}");
            }
        }
    }

    #[test]
    fn a_resumed_job_needs_only_120_earlier_samples() {
        let (fbank, pcm) = (Fbank::new(), signal(13_000));
        assert_eq!(fbank.window(&pcm, 5000), fbank.window(&pcm[5000..], 0));
    }
}

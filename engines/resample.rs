use std::sync::OnceLock;

/// Zero crossings on each side of the low-pass sinc kernel.
const SINC_HALF_LOBES: usize = 16;
/// Kaiser window shape parameter (~77 dB stopband attenuation).
const KAISER_BETA: f64 = 7.5;
/// Cutoff placed slightly below Nyquist so the transition band stays out of the speech passband.
const CUTOFF_RATIO: f64 = 0.94;
/// Samples per sinc zero crossing in the shared half-kernel lookup table.
const TABLE_STEPS: usize = 256;
const TABLE_LEN: usize = SINC_HALF_LOBES * TABLE_STEPS;

pub(crate) fn float_to_i16(sample: f32) -> i16 {
    (sample * 32_768.0)
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

fn bessel_i0(x: f64) -> f64 {
    let half = 0.5 * x;
    let mut sum = 1.0;
    let mut term = 1.0;
    for k in 1..=32u32 {
        let factor = half / f64::from(k);
        term *= factor * factor;
        sum += term;
        if term <= sum * f64::EPSILON {
            break;
        }
    }
    sum
}

fn sinc_table() -> &'static [f32] {
    static TABLE: OnceLock<Box<[f32]>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let denom = bessel_i0(KAISER_BETA);
        let mut table = vec![0.0f32; TABLE_LEN + 1];
        table[0] = 1.0;
        for (i, slot) in table.iter_mut().enumerate().take(TABLE_LEN).skip(1) {
            let x = i as f64 / TABLE_STEPS as f64;
            let pi_x = std::f64::consts::PI * x;
            let sinc = pi_x.sin() / pi_x;
            let norm = x / SINC_HALF_LOBES as f64;
            let window = bessel_i0(KAISER_BETA * (1.0 - norm * norm).max(0.0).sqrt()) / denom;
            *slot = (sinc * window) as f32;
        }
        table.into_boxed_slice()
    })
}

/// Streaming Kaiser-windowed sinc resampler to `TARGET_RATE` with bounded lookahead state.
pub(crate) struct Resampler<const TARGET_RATE: u32> {
    src_rate: u32,
    cutoff_scale: f32,
    radius: usize,
    buf: Vec<f32>,
    /// Shifted index (`logical_index + radius`) of `buf[0]`.
    buf_origin: u64,
    total_in: u64,
    out_index: u64,
}

impl<const TARGET_RATE: u32> Resampler<TARGET_RATE> {
    pub(crate) fn new(src_rate: u32) -> Self {
        let ratio = (f64::from(TARGET_RATE) / f64::from(src_rate)).min(1.0);
        let cutoff_scale = ratio * CUTOFF_RATIO;
        let radius = (SINC_HALF_LOBES as f64 / cutoff_scale).ceil() as usize;
        // Pre-fill `radius` leading zeros so source sample 0 sits at shifted index `radius`.
        Self {
            src_rate,
            cutoff_scale: cutoff_scale as f32,
            radius,
            buf: vec![0.0; radius],
            buf_origin: 0,
            total_in: 0,
            out_index: 0,
        }
    }

    fn src_pos(&self, out_index: u64) -> f64 {
        (out_index as f64) * f64::from(self.src_rate) / f64::from(TARGET_RATE)
    }

    pub(crate) fn push(&mut self, samples: &[f32], out: &mut Vec<i16>) {
        if samples.is_empty() {
            return;
        }
        self.buf.extend_from_slice(samples);
        self.total_in += samples.len() as u64;
        let ready_end = self.total_in + self.radius as u64;
        while self.emit_if_ready(ready_end, out) {}
        self.discard_consumed();
    }

    /// Output position of the input boundary, including samples still in the filter.
    pub(crate) fn target_len(&self) -> u64 {
        (self.total_in * u64::from(TARGET_RATE) + u64::from(self.src_rate) / 2)
            / u64::from(self.src_rate)
    }

    pub(crate) fn finish(mut self, out: &mut Vec<i16>) {
        let target_len = self.target_len();
        if self.out_index >= target_len {
            return;
        }
        // Zero-pad the right tail so the final output samples have a full symmetric window.
        self.buf.resize(self.buf.len() + self.radius, 0.0);
        while self.out_index < target_len {
            let sample = self.interpolate(self.out_index);
            out.push(float_to_i16(sample));
            self.out_index += 1;
        }
    }

    fn emit_if_ready(&mut self, ready_end: u64, out: &mut Vec<i16>) -> bool {
        let center = self.src_pos(self.out_index).floor() as u64;
        if center + 2 * self.radius as u64 >= ready_end {
            return false;
        }
        let sample = self.interpolate(self.out_index);
        out.push(float_to_i16(sample));
        self.out_index += 1;
        true
    }

    fn discard_consumed(&mut self) {
        let next_center = self.src_pos(self.out_index).floor() as u64;
        let discard = next_center
            .saturating_sub(self.buf_origin)
            .min(self.buf.len() as u64) as usize;
        if discard > 0 {
            self.buf.drain(..discard);
            self.buf_origin += discard as u64;
        }
    }

    fn interpolate(&self, out_index: u64) -> f32 {
        let table = sinc_table();
        let pos = self.src_pos(out_index);
        let center = pos.floor() as u64;
        let frac = (pos - center as f64) as f32;
        let base = (center - self.buf_origin) as usize;
        let window = &self.buf[base..base + 2 * self.radius + 1];
        let step_scale = self.cutoff_scale * TABLE_STEPS as f32;
        let radius_f = self.radius as f32;
        let mut acc = 0.0f32;
        let mut weight_sum = 0.0f32;
        for (i, &sample) in window.iter().enumerate() {
            let idx_f = ((i as f32 - radius_f) - frac).abs() * step_scale;
            let idx = idx_f as usize;
            if idx < TABLE_LEN {
                let t = idx_f - idx as f32;
                let w = table[idx] + t * (table[idx + 1] - table[idx]);
                acc += w * sample;
                weight_sum += w;
            }
        }
        if weight_sum > 0.0 {
            acc / weight_sum
        } else {
            0.0
        }
    }
}

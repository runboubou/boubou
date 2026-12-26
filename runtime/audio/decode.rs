//! Bounded audio decoding to 16 kHz mono PCM16 for speech transcription.

use anyhow::{Context, Result, bail, ensure};
use std::{
    io::{Cursor, ErrorKind},
    sync::OnceLock,
};
use symphonia::{
    core::{
        audio::{AudioBuffer, AudioBufferRef, Layout},
        codecs::{
            CODEC_TYPE_FLAC, CODEC_TYPE_NULL, CODEC_TYPE_PCM_ALAW, CODEC_TYPE_PCM_F32BE,
            CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64BE, CODEC_TYPE_PCM_F64LE, CODEC_TYPE_PCM_MULAW,
            CODEC_TYPE_PCM_S8, CODEC_TYPE_PCM_S16BE, CODEC_TYPE_PCM_S16LE, CODEC_TYPE_PCM_S24BE,
            CODEC_TYPE_PCM_S24LE, CODEC_TYPE_PCM_S32BE, CODEC_TYPE_PCM_S32LE, CODEC_TYPE_PCM_U8,
            CODEC_TYPE_PCM_U16BE, CODEC_TYPE_PCM_U16LE, CODEC_TYPE_PCM_U24BE, CODEC_TYPE_PCM_U24LE,
            CODEC_TYPE_PCM_U32BE, CODEC_TYPE_PCM_U32LE, CODEC_TYPE_VORBIS, CodecType,
            DecoderOptions,
        },
        conv::IntoSample,
        errors::Error as SymphoniaError,
        formats::FormatOptions,
        io::{MediaSourceStream, MediaSourceStreamOptions},
        meta::MetadataOptions,
        probe::Hint,
        sample::Sample as SymphoniaSample,
    },
    default::{get_codecs, get_probe},
};

const TARGET_RATE: u32 = 16_000;
const MAX_RATE: u32 = 192_000;
const MAX_CHANNELS: usize = 8;
const MAX_SECONDS: u64 = 600;
const MAX_INPUT_BYTES: usize = 25 * 1024 * 1024;

/// Zero crossings on each side of the low-pass sinc kernel.
const SINC_HALF_LOBES: usize = 16;
/// Kaiser window shape parameter (~77 dB stopband attenuation).
const KAISER_BETA: f64 = 7.5;
/// Cutoff placed slightly below Nyquist so the transition band stays out of the speech passband.
const CUTOFF_RATIO: f64 = 0.94;
/// Samples per sinc zero crossing in the shared half-kernel lookup table.
const TABLE_STEPS: usize = 256;
const TABLE_LEN: usize = SINC_HALF_LOBES * TABLE_STEPS;

/// Decodes a bounded, non-empty WAV, FLAC, MP3 or Ogg Vorbis recording to 16 kHz mono PCM16.
pub fn decode(file: &[u8]) -> Result<Vec<i16>> {
    // Some codec readers assert on invalid container metadata before
    // returning a track. Reject that file without losing the request.
    std::panic::catch_unwind(|| decode_file(file))
        .map_err(|_| anyhow::anyhow!("Invalid audio metadata"))?
}

fn decode_file(file: &[u8]) -> Result<Vec<i16>> {
    ensure!(!file.is_empty(), "Audio input is empty");
    ensure!(
        file.len() <= MAX_INPUT_BYTES,
        "Audio input exceeds the {MAX_INPUT_BYTES}-byte limit"
    );

    let mss = MediaSourceStream::new(
        Box::new(Cursor::new(file.to_vec())),
        MediaSourceStreamOptions::default(),
    );
    // Keep gapless disabled: symphonia 0.5.5's MP3 reader subtracts LAME delay/padding without
    // bounds checks when gapless is enabled.
    let mut format = get_probe()
        .format(
            &Hint::new(),
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("Unsupported or invalid audio format")?
        .format;

    let track = format
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
        .context("Audio input contains no supported audio track")?;
    let track_id = track.id;
    let params = track.codec_params.clone();
    let codec = params.codec;
    let expected_n_frames = params.n_frames;

    if let Some(rate) = params.sample_rate {
        validate_rate(rate)?;
        if let Some(n_frames) = expected_n_frames
            && (is_pcm_codec(codec) || codec == CODEC_TYPE_FLAC)
        {
            ensure!(
                n_frames <= MAX_SECONDS * u64::from(rate),
                "Audio input exceeds the {MAX_SECONDS}-second limit"
            );
        }
    }
    if let Some(channels) = params
        .channels
        .or_else(|| params.channel_layout.map(Layout::into_channels))
    {
        validate_channels(channels.count())?;
    }

    let mut decoder = get_codecs()
        .make(&params, &DecoderOptions { verify: true })
        .context("Unsupported audio codec")?;

    let mut stream_spec: Option<(u32, usize)> = None;
    let mut resampler: Option<Resampler> = None;
    let mut mono = Vec::new();
    let mut out = Vec::new();
    let mut total_frames = 0u64;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(err) => return Err(err).context("Failed to read audio packet"),
        };
        if packet.track_id() != track_id {
            continue;
        }

        let decoded = decoder
            .decode(&packet)
            .context("Failed to decode audio packet")?;
        let packet_frames = decoded.frames() as u64;
        if is_pcm_codec(codec) {
            ensure!(packet_frames == packet.dur(), "Audio data is truncated");
        }
        if packet_frames == 0 {
            continue;
        }

        let spec = decoded.spec();
        let rate = spec.rate;
        let channels = spec.channels.count();
        match stream_spec {
            None => {
                validate_rate(rate)?;
                validate_channels(channels)?;
                stream_spec = Some((rate, channels));
                if rate != TARGET_RATE {
                    resampler = Some(Resampler::new(rate));
                }
            }
            Some((expected_rate, expected_channels)) => {
                ensure!(
                    rate == expected_rate && channels == expected_channels,
                    "Audio stream parameters changed mid-stream"
                );
            }
        }

        let max_source_frames = MAX_SECONDS * u64::from(rate);
        total_frames = total_frames
            .checked_add(packet_frames)
            .filter(|&frames| frames <= max_source_frames)
            .with_context(|| format!("Audio input exceeds the {MAX_SECONDS}-second limit"))?;

        downmix_buffer(&decoded, &mut mono);
        ensure!(
            mono.iter().all(|sample| sample.is_finite()),
            "Audio input contains non-finite samples"
        );

        if let Some(resampler) = resampler.as_mut() {
            resampler.push(&mono, &mut out);
        } else {
            out.extend(mono.iter().copied().map(float_to_i16));
        }
    }

    if decoder.finalize().verify_ok == Some(false) {
        bail!("Audio input failed integrity verification");
    }
    match codec {
        c if is_pcm_codec(c) => ensure!(
            expected_n_frames == Some(total_frames),
            "Audio data is truncated"
        ),
        CODEC_TYPE_FLAC => {
            if let Some(expected) = expected_n_frames {
                ensure!(total_frames == expected, "FLAC audio data is truncated");
            }
        }
        CODEC_TYPE_VORBIS => {
            let expected = expected_n_frames.context("Ogg Vorbis audio data is truncated")?;
            ensure!(
                total_frames >= expected,
                "Ogg Vorbis audio data is truncated"
            );
        }
        _ => {}
    }

    if let Some(resampler) = resampler {
        resampler.finish(&mut out);
    }

    ensure!(
        total_frames > 0 && !out.is_empty(),
        "Audio input contains no audio frames"
    );
    Ok(out)
}

fn validate_rate(rate: u32) -> Result<()> {
    ensure!(
        (1..=MAX_RATE).contains(&rate),
        "Unsupported sample rate {rate} Hz; expected 1..={MAX_RATE} Hz"
    );
    Ok(())
}

fn validate_channels(channels: usize) -> Result<()> {
    ensure!(
        (1..=MAX_CHANNELS).contains(&channels),
        "Unsupported channel count {channels}; expected 1..={MAX_CHANNELS}"
    );
    Ok(())
}

fn is_pcm_codec(codec: CodecType) -> bool {
    matches!(
        codec,
        CODEC_TYPE_PCM_S32LE
            | CODEC_TYPE_PCM_S32BE
            | CODEC_TYPE_PCM_S24LE
            | CODEC_TYPE_PCM_S24BE
            | CODEC_TYPE_PCM_S16LE
            | CODEC_TYPE_PCM_S16BE
            | CODEC_TYPE_PCM_S8
            | CODEC_TYPE_PCM_U32LE
            | CODEC_TYPE_PCM_U32BE
            | CODEC_TYPE_PCM_U24LE
            | CODEC_TYPE_PCM_U24BE
            | CODEC_TYPE_PCM_U16LE
            | CODEC_TYPE_PCM_U16BE
            | CODEC_TYPE_PCM_U8
            | CODEC_TYPE_PCM_F32LE
            | CODEC_TYPE_PCM_F32BE
            | CODEC_TYPE_PCM_F64LE
            | CODEC_TYPE_PCM_F64BE
            | CODEC_TYPE_PCM_ALAW
            | CODEC_TYPE_PCM_MULAW
    )
}

fn downmix_buffer(buf: &AudioBufferRef<'_>, out: &mut Vec<f32>) {
    match buf {
        AudioBufferRef::U8(buf) => downmix_to_mono(buf, out),
        AudioBufferRef::U16(buf) => downmix_to_mono(buf, out),
        AudioBufferRef::U24(buf) => downmix_to_mono(buf, out),
        AudioBufferRef::U32(buf) => downmix_to_mono(buf, out),
        AudioBufferRef::S8(buf) => downmix_to_mono(buf, out),
        AudioBufferRef::S16(buf) => downmix_to_mono(buf, out),
        AudioBufferRef::S24(buf) => downmix_to_mono(buf, out),
        AudioBufferRef::S32(buf) => downmix_to_mono(buf, out),
        AudioBufferRef::F32(buf) => downmix_to_mono(buf, out),
        AudioBufferRef::F64(buf) => downmix_to_mono(buf, out),
    }
}

fn downmix_to_mono<S>(buf: &AudioBuffer<S>, out: &mut Vec<f32>)
where
    S: SymphoniaSample + IntoSample<f32>,
{
    let planes = buf.planes();
    let Some((first, rest)) = planes.planes().split_first() else {
        out.clear();
        return;
    };
    out.clear();
    out.extend(first.iter().map(|&sample| sample.into_sample()));
    for plane in rest {
        for (dst, &sample) in out.iter_mut().zip(*plane) {
            *dst += sample.into_sample();
        }
    }
    if !rest.is_empty() {
        let scale = 1.0 / (rest.len() + 1) as f32;
        for sample in out.iter_mut() {
            *sample *= scale;
        }
    }
}

fn float_to_i16(sample: f32) -> i16 {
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
pub(crate) struct Resampler {
    src_rate: u32,
    cutoff_scale: f32,
    radius: usize,
    buf: Vec<f32>,
    /// Shifted index (`logical_index + radius`) of `buf[0]`.
    buf_origin: u64,
    total_in: u64,
    out_index: u64,
}

impl Resampler {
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

    pub(crate) fn finish(mut self, out: &mut Vec<i16>) {
        let target_len = (self.total_in * u64::from(TARGET_RATE) + u64::from(self.src_rate) / 2)
            / u64::from(self.src_rate);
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

#[cfg(test)]
mod tests {
    use super::*;
    use hound::{Sample as HoundSample, SampleFormat, WavSpec, WavWriter};
    use std::f64::consts::TAU;

    fn pcm16_spec(channels: u16, sample_rate: u32) -> WavSpec {
        WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        }
    }

    fn encode_wav<S: HoundSample + Copy>(spec: WavSpec, samples: &[S]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = WavWriter::new(Cursor::new(&mut bytes), spec).unwrap();
        for &sample in samples {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
        bytes
    }

    #[test]
    fn decodes_16k_mono_and_stereo_wav_across_packet_boundaries() {
        let mono_in: Vec<i16> = (0..2_500)
            .map(|i| match i {
                0 => i16::MIN,
                1 => i16::MAX,
                _ => ((i * 37) % 30_000 - 15_000) as i16,
            })
            .collect();
        let mono_wav = encode_wav(pcm16_spec(1, TARGET_RATE), &mono_in);
        assert_eq!(decode(&mono_wav).unwrap(), mono_in);

        let stereo_in: Vec<i16> = (0..2_000)
            .flat_map(|i| {
                let left = (i as i16 - 1_000) * 10;
                let right = left + 200;
                [left, right]
            })
            .collect();
        let stereo_wav = encode_wav(pcm16_spec(2, TARGET_RATE), &stereo_in);
        let decoded = decode(&stereo_wav).unwrap();
        let expected: Vec<i16> = stereo_in
            .as_chunks::<2>()
            .0
            .iter()
            .map(|frame| ((i32::from(frame[0]) + i32::from(frame[1])) / 2) as i16)
            .collect();
        assert_eq!(decoded, expected);
    }

    #[test]
    fn resamples_24k_stereo_wav_with_anti_aliasing_and_streaming_parity() {
        let rate = 24_000u32;
        let frames = 6_000usize; // 0.25s, spanning multiple 1152-frame WAV packets.
        let mut stereo = Vec::with_capacity(frames * 2);
        let mut mono_f32 = Vec::with_capacity(frames);
        for i in 0..frames {
            let phase = TAU * 1_000.0 * i as f64 / f64::from(rate);
            let tone = phase.sin();
            let left = (tone * 24_000.0).round() as i16;
            let right = (tone * 8_000.0).round() as i16;
            stereo.push(left);
            stereo.push(right);
            mono_f32.push((f32::from(left) + f32::from(right)) / (2.0 * 32_768.0));
        }

        let wav = encode_wav(pcm16_spec(2, rate), &stereo);
        let decoded = decode(&wav).unwrap();
        assert_eq!(decoded.len(), 4_000);

        let max_err = decoded[100..3_900]
            .iter()
            .enumerate()
            .map(|(offset, &actual)| {
                let i = offset + 100;
                let expected = (TAU * 1_000.0 * i as f64 / f64::from(TARGET_RATE)).sin() * 16_000.0;
                (f64::from(actual) - expected).abs()
            })
            .fold(0.0f64, f64::max);
        assert!(max_err < 16.0, "passband error too high: {max_err}");

        // Chunked streaming must match single-shot resampling bit-for-bit across packet splits.
        let mut whole = Vec::new();
        let mut single = Resampler::new(rate);
        single.push(&mono_f32, &mut whole);
        single.finish(&mut whole);
        assert_eq!(decoded, whole);

        let mut chunked = Vec::new();
        let mut streamed = Resampler::new(rate);
        let mut offset = 0;
        for size in [1, 7, 13, 199, 1_152].into_iter().cycle() {
            if offset >= mono_f32.len() {
                break;
            }
            let end = (offset + size).min(mono_f32.len());
            streamed.push(&mono_f32[offset..end], &mut chunked);
            offset = end;
        }
        streamed.finish(&mut chunked);
        assert_eq!(chunked, whole);

        // An out-of-band 10 kHz tone at 24 kHz must be strongly attenuated rather than aliased.
        let high_freq: Vec<i16> = (0..frames)
            .map(|i| {
                ((TAU * 10_000.0 * i as f64 / f64::from(rate)).sin() * 16_000.0).round() as i16
            })
            .collect();
        let aliased = decode(&encode_wav(pcm16_spec(1, rate), &high_freq)).unwrap();
        let peak = aliased[100..3_900]
            .iter()
            .map(|&sample| sample.unsigned_abs())
            .max()
            .unwrap();
        assert!(
            peak < 32,
            "insufficient anti-aliasing attenuation, peak={peak}"
        );
    }

    #[test]
    fn rejects_malformed_truncated_and_empty_inputs() {
        assert!(decode(b"").is_err());
        assert!(decode(b"not audio").is_err());
        assert!(decode(&encode_wav(pcm16_spec(1, TARGET_RATE), &[] as &[i16])).is_err());

        // One frame at 192 kHz rounds to zero output samples at 16 kHz.
        assert!(decode(&encode_wav(pcm16_spec(1, MAX_RATE), &[1_000i16])).is_err());

        // Truncated header, mid-packet payload, single dangling byte, and packet-boundary cut.
        let short = encode_wav(pcm16_spec(1, TARGET_RATE), &[100i16; 32]);
        let mut broken = short.clone();
        broken[24..32].fill(0);
        assert!(decode(&broken).is_err());
        assert!(decode(&short[..12]).is_err());
        assert!(decode(&short[..short.len() - 4]).is_err());
        assert!(decode(&short[..short.len() - 1]).is_err());

        let multi_packet = encode_wav(pcm16_spec(1, TARGET_RATE), &[100i16; 2_000]);
        assert!(decode(&multi_packet[..44 + 1_152 * 2]).is_err());

        let nan_wav = encode_wav(
            WavSpec {
                channels: 1,
                sample_rate: TARGET_RATE,
                bits_per_sample: 32,
                sample_format: SampleFormat::Float,
            },
            &[0.0f32, f32::NAN, 0.0],
        );
        assert!(decode(&nan_wav).is_err());
    }

    #[test]
    fn enforces_size_channel_rate_and_duration_limits() {
        assert!(decode(&vec![0u8; MAX_INPUT_BYTES + 1]).is_err());

        assert!(decode(&encode_wav(pcm16_spec(8, TARGET_RATE), &[400i16; 64])).is_ok());
        assert!(decode(&encode_wav(pcm16_spec(9, TARGET_RATE), &[400i16; 72])).is_err());
        assert!(decode(&encode_wav(pcm16_spec(1, MAX_RATE + 1), &[400i16; 32])).is_err());

        let mut too_long = encode_wav(pcm16_spec(1, TARGET_RATE), &[] as &[i16]);
        assert_eq!(&too_long[36..40], b"data");
        let data_bytes = u32::try_from((MAX_SECONDS * u64::from(TARGET_RATE) + 1) * 2).unwrap();
        let riff_size = data_bytes + 36;
        too_long[4..8].copy_from_slice(&riff_size.to_le_bytes());
        too_long[40..44].copy_from_slice(&data_bytes.to_le_bytes());
        let err = decode(&too_long).unwrap_err().to_string();
        assert!(err.contains("limit"), "unexpected error: {err}");
    }
}

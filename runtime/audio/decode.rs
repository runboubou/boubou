//! Bounded audio decoding to 16 kHz mono PCM16 for speech transcription.

use anyhow::{Context, Result, bail, ensure};
use std::io::{Cursor, ErrorKind};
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
pub const MAX_SECONDS: u64 = 600;
pub const MAX_INPUT_BYTES: usize = 25 * 1024 * 1024;

#[path = "../../engines/resample.rs"]
mod resample;
use resample::float_to_i16;
pub(crate) type Resampler = resample::Resampler<TARGET_RATE>;

/// Decodes a bounded, non-empty WAV, FLAC, MP3 or Ogg (Vorbis or Opus) recording to 16 kHz mono PCM16.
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
    if codec == symphonia::core::codecs::CODEC_TYPE_OPUS {
        return decode_opus(file, params.start_ts);
    }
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

// Symphonia recognizes Opus but cannot decode it. Ogg granules and pre-skip
// always count 48 kHz samples, even when the encoder used another rate.
fn decode_opus(file: &[u8], start_ts: u64) -> Result<Vec<i16>> {
    use opus_pure::{MAX_PACKET_SAMPLES, OggOpusReader, OggPacket, OpusMSDecoder, Trim};

    const RATE: u32 = 48_000;
    let mut reader = OggOpusReader::new_strict(file)?;
    let head = reader.head();
    if head.input_sample_rate != 0 {
        validate_rate(head.input_sample_rate)?;
    }
    let channels = usize::from(head.channel_count);
    validate_channels(channels)?;
    let mut decoder = OpusMSDecoder::new(RATE as i32, channels, head.mapping_family)?;
    let layout = decoder.layout();
    ensure!(
        usize::from(head.stream_count) == layout.nb_streams
            && usize::from(head.coupled_count) == layout.nb_coupled_streams
            && (head.mapping_family == 0 || head.channel_mapping == layout.mapping),
        "Unsupported Opus channel mapping"
    );
    for stream in decoder.streams_mut() {
        stream.gain_q8 = i32::from(head.output_gain_q8);
    }
    let limit = MAX_SECONDS * u64::from(RATE) + u64::from(head.pre_skip);
    let mut trim = Trim::new(head, RATE as i32, channels)?;
    let mut resampler = Resampler::new(RATE);
    let mut packet = OggPacket::default();
    let mut block = vec![0.; MAX_PACKET_SAMPLES * channels];
    let mut mono = Vec::new();
    let mut out = Vec::new();
    let start = i64::try_from(start_ts)?;
    let mut total = 0;
    let mut page_end = 0;
    while reader.read_packet_into(&mut packet)? {
        // Cropped streams can retain their original time base (RFC 7845 §4.5).
        packet.page_granule = packet.page_granule.saturating_sub(start);
        let end = u64::try_from(packet.page_granule)?;
        ensure!(
            end <= limit,
            "Audio input exceeds the {MAX_SECONDS}-second limit"
        );
        // Only the final packet may contain padding past the page granule.
        ensure!(
            page_end == end || page_end == total,
            "Invalid Ogg page duration"
        );
        page_end = end;
        let n = decoder.decode(&packet.data, MAX_PACKET_SAMPLES, &mut block)?;
        let next = total + n as u64;
        ensure!(
            next <= end || (packet.end_of_stream && total <= end),
            "Invalid Opus duration"
        );
        total = next;
        let pcm = trim.keep(&packet, &block[..n * channels]);
        mono.clear();
        mono.extend(
            pcm.chunks_exact(channels)
                .map(|frame| frame.iter().sum::<f32>() / channels as f32),
        );
        ensure!(
            mono.iter().all(|s| s.is_finite()),
            "Non-finite Opus samples"
        );
        resampler.push(&mono, &mut out);
    }
    ensure!(
        page_end <= total && reader.into_inner().is_empty(),
        "Invalid Ogg Opus stream"
    );
    resampler.finish(&mut out);
    ensure!(!out.is_empty(), "Audio input contains no audio frames");
    Ok(out)
}

pub(crate) fn validate_rate(rate: u32) -> Result<()> {
    ensure!(
        (1..=MAX_RATE).contains(&rate),
        "Unsupported sample rate {rate} Hz; expected 1..={MAX_RATE} Hz"
    );
    Ok(())
}

pub(crate) fn validate_channels(channels: usize) -> Result<()> {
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
    fn opus_skips_encoder_delay_and_padding_and_requires_a_complete_stream() {
        use opus_pure::{Application, OpusEncoder};
        let mut encoder = OpusEncoder::new(16_000, 2, Application::Voip).unwrap();
        let stereo: Vec<i16> = (0..825)
            .flat_map(|i| [(i * 173 % 20_000 - 10_000) as i16, 0])
            .collect();
        let file = encoder.encode_ogg_s16(&stereo, Vec::new()).unwrap();
        let pcm = decode(&file).unwrap();
        assert_eq!(pcm.len(), stereo.len() / 2);
        assert!(pcm.iter().any(|x| x.unsigned_abs() > 1_000));
        assert!(decode(&file[..file.len() - 1]).is_err());
        let mut broken = file;
        *broken.last_mut().unwrap() ^= 1;
        assert!(decode(&broken).is_err());
    }

    #[test]
    fn opus_checks_page_continuity_relative_to_the_first_timestamp() {
        use opus_pure::{OggOpusWriter, OpusHead};

        // One 20 ms packet of digital silence, 960 samples at 48 kHz.
        let packet = [0xf8, 0xff, 0xfe];
        let pages = |first_end| {
            let mut writer =
                OggOpusWriter::new(Vec::new(), OpusHead::new(1, 48_000).unwrap()).unwrap();
            writer.set_page_target(1);
            writer
                .write_packet_with_duration(&packet, first_end)
                .unwrap();
            writer.write_packet(&packet).unwrap();
            let boundary = writer.get_ref().unwrap().len();
            (writer.finish().unwrap(), boundary)
        };
        let (file, cut) = pages(1_920);
        assert_eq!(decode(&file).unwrap().len(), (1_920 - 312) / 3);
        assert!(decode(&file[..cut]).is_err());
        assert!(decode(&pages(959).0).is_err());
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

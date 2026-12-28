//! Bounded mono PCM16 decoding for transcription and speech references.

mod m4a;

use anyhow::{Context, Result, bail, ensure};
use std::io::{Cursor, ErrorKind};
use symphonia::{
    core::{
        audio::{AudioBuffer, AudioBufferRef, Layout},
        codecs::{
            CODEC_TYPE_AAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_NULL, CODEC_TYPE_OPUS,
            CODEC_TYPE_PCM_ALAW, CODEC_TYPE_PCM_F32BE, CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64BE,
            CODEC_TYPE_PCM_F64LE, CODEC_TYPE_PCM_MULAW, CODEC_TYPE_PCM_S8, CODEC_TYPE_PCM_S16BE,
            CODEC_TYPE_PCM_S16LE, CODEC_TYPE_PCM_S24BE, CODEC_TYPE_PCM_S24LE, CODEC_TYPE_PCM_S32BE,
            CODEC_TYPE_PCM_S32LE, CODEC_TYPE_PCM_U8, CODEC_TYPE_PCM_U16BE, CODEC_TYPE_PCM_U16LE,
            CODEC_TYPE_PCM_U24BE, CODEC_TYPE_PCM_U24LE, CODEC_TYPE_PCM_U32BE, CODEC_TYPE_PCM_U32LE,
            CODEC_TYPE_VORBIS, CodecType, Decoder, DecoderOptions,
        },
        conv::IntoSample,
        errors::Error as SymphoniaError,
        formats::{FormatOptions, FormatReader},
        io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions, ReadOnlySource},
        meta::MetadataOptions,
        probe::Hint,
        sample::Sample as SymphoniaSample,
    },
    default::{get_codecs, get_probe},
};

const TARGET_RATE: u32 = 16_000;
const MAX_RATE: u32 = 192_000;
const MAX_CHANNELS: usize = 8;
const MAX_REFERENCE_SECONDS: u64 = 30;
const MAX_TRIM_FRAMES: u64 = 16_384;
pub const MAX_SECONDS: u64 = 600;
pub const MAX_INPUT_BYTES: usize = 25 * 1024 * 1024;

#[path = "../../engines/resample.rs"]
mod resample;
use resample::float_to_i16;
pub(crate) type Resampler = resample::Resampler<TARGET_RATE>;

/// Decodes a bounded, non-empty WAV, FLAC, MP3 or Ogg (Vorbis or Opus) recording to 16 kHz mono PCM16.
pub fn decode(file: &[u8]) -> Result<Vec<i16>> {
    decode_file::<TARGET_RATE>(file, false)
}

pub(crate) fn decode_reference<const RATE: u32>(file: &[u8]) -> Result<Vec<u8>> {
    let samples = decode_file::<RATE>(file, true)?;
    let mut wav = Vec::with_capacity(44 + samples.len() * 2);
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::new(Cursor::new(&mut wav), spec)?;
    for sample in samples {
        writer.write_sample(sample)?;
    }
    writer.finalize()?;
    Ok(wav)
}

fn decode_file<const RATE: u32>(file: &[u8], reference: bool) -> Result<Vec<i16>> {
    // Some codec readers assert on invalid container metadata before
    // returning a track. Reject that file without losing the request.
    std::panic::catch_unwind(|| decode_stream::<RATE>(file, reference))
        .map_err(|_| anyhow::anyhow!("Invalid audio metadata"))?
}

fn decode_stream<const RATE: u32>(file: &[u8], reference: bool) -> Result<Vec<i16>> {
    ensure!(!file.is_empty(), "Audio input is empty");
    ensure!(
        file.len() <= MAX_INPUT_BYTES,
        "Audio input exceeds the {MAX_INPUT_BYTES}-byte limit"
    );

    let max_seconds = if reference {
        MAX_REFERENCE_SECONDS
    } else {
        MAX_SECONDS
    };
    let m4a = reference && file.get(4..8) == Some(b"ftyp");
    let mp3 = reference
        && (file.starts_with(b"ID3") || matches!(file, [0xff, b, ..] if b & 0xe6 == 0xe2));
    // A seekable MP3 without a frame count gets an unreliable duration estimate.
    // Only a declared Xing/Info or VBRI count can be used to check completeness.
    let bytes = Cursor::new(file.to_vec());
    let source: Box<dyn MediaSource> = if mp3 {
        Box::new(ReadOnlySource::new(bytes))
    } else {
        Box::new(bytes)
    };
    let mss = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
    // Keep gapless disabled: symphonia 0.5.5's MP3 reader subtracts LAME delay/padding without
    // bounds checks when gapless is enabled.
    let mut timing = None;
    let mut format: Box<dyn FormatReader> = if m4a {
        let (edits, reader) = m4a::Timing::open(file, mss)?;
        timing = Some(edits);
        Box::new(reader)
    } else {
        get_probe()
            .format(
                &Hint::new(),
                mss,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .context("Unsupported or invalid audio format")?
            .format
    };

    let track = format
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
        .context("Audio input contains no supported audio track")?;
    let track_id = track.id;
    let params = track.codec_params.clone();
    let codec = params.codec;
    if reference {
        ensure!(format.tracks().len() == 1, "Expected one audio track");
        ensure!(
            match codec {
                CODEC_TYPE_FLAC => file.starts_with(b"fLaC"),
                CODEC_TYPE_VORBIS | CODEC_TYPE_OPUS => file.starts_with(b"OggS"),
                CODEC_TYPE_MP3 => mp3,
                CODEC_TYPE_AAC => m4a && params.extra_data.as_deref().is_some_and(m4a::aac_lc),
                _ => false,
            },
            "Unsupported reference recording"
        );
    }
    if codec == CODEC_TYPE_OPUS {
        return decode_opus::<RATE>(file, params.start_ts, max_seconds, reference);
    }
    let mut expected_n_frames = params.n_frames;

    if let Some(rate) = params.sample_rate {
        validate_rate(rate)?;
        if let Some(n_frames) = expected_n_frames
            && (is_pcm_codec(codec) || codec == CODEC_TYPE_FLAC)
        {
            ensure!(
                n_frames <= max_seconds * u64::from(rate),
                "Audio input exceeds the {max_seconds}-second limit"
            );
        }
    }
    if let Some(channels) = params
        .channels
        .or_else(|| params.channel_layout.map(Layout::into_channels))
    {
        validate_channels(channels.count())?;
    }

    let options = DecoderOptions { verify: true };
    let mut decoder: Box<dyn Decoder> = if m4a {
        Box::new(symphonia_codec_aac::AacDecoder::try_new(&params, &options)?)
    } else {
        get_codecs()
            .make(&params, &options)
            .context("Unsupported audio codec")?
    };
    let (skip, padding) = if let Some(edits) = timing {
        expected_n_frames = expected_n_frames.and_then(|n| n.checked_add(edits.fragment_frames));
        edits.trim(
            format.as_mut(),
            expected_n_frames.context("Missing AAC duration")?,
        )?
    } else if reference {
        let delay = u64::from(params.delay.unwrap_or(0));
        // When all audio is on the last page the overlap is at the end.
        if codec == CODEC_TYPE_VORBIS && single_audio_page(file)? {
            (0, delay)
        } else {
            (delay, u64::from(params.padding.unwrap_or(0)))
        }
    } else {
        (0, 0)
    };
    ensure!(
        padding == 0 || expected_n_frames.is_some(),
        "Missing padded duration"
    );
    let stop = expected_n_frames
        .filter(|_| reference)
        .unwrap_or(u64::MAX)
        .checked_sub(padding)
        .context("Invalid audio padding")?;
    ensure!(skip < stop, "Invalid encoder delay");

    let mut stream_spec: Option<(u32, usize)> = None;
    let mut resampler = None;
    let mut mono = Vec::new();
    let mut out = Vec::new();
    let mut total_frames = 0u64;
    let mut mp3_tail = file;
    let mut complete = true;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(err) => return Err(err).context("Failed to read audio packet"),
        };
        if packet.track_id() != track_id {
            continue;
        }

        if reference {
            ensure!(!packet.buf().is_empty(), "Missing audio packet");
            if codec == CODEC_TYPE_FLAC {
                ensure!(packet.ts() == total_frames, "Missing FLAC frame");
            }
        }
        let decoded = decoder
            .decode(&packet)
            .context("Failed to decode audio packet")?;
        let mut packet_frames = decoded.frames() as u64;
        if m4a {
            // AAC-LC decodes a complete block even for a short final sample.
            ensure!(
                packet.ts() == total_frames
                    && (1..=packet_frames).contains(&packet.dur())
                    && (packet.dur() == packet_frames
                        || Some(total_frames + packet.dur()) == expected_n_frames),
                "Invalid AAC packet duration"
            );
            packet_frames = packet.dur();
        }
        if is_pcm_codec(codec) {
            ensure!(packet_frames == packet.dur(), "Audio data is truncated");
        }
        if reference
            && codec == CODEC_TYPE_VORBIS
            && padding == 0
            && total_frames + packet_frames > stop
        {
            // Large pages can hide the preceding timestamp from the end probe.
            ensure!(total_frames < stop, "Unexpected Vorbis packet");
            packet_frames = stop - total_frames;
        }
        if mp3 {
            // The MP3 reader silently resynchronizes after broken frames.
            // Only the first packet can be preceded by metadata.
            if total_frames == 0 {
                let offset = file
                    .windows(packet.buf().len())
                    .position(|w| w == packet.buf())
                    .context("Missing MP3 data")?;
                mp3_tail = &file[offset..];
            }
            mp3_tail = mp3_tail
                .strip_prefix(packet.buf())
                .context("Missing MP3 frame")?;
        } else if reference && codec == CODEC_TYPE_FLAC && expected_n_frames.is_none() {
            complete = file.ends_with(packet.buf());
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
                if m4a {
                    ensure!(
                        params.time_base == Some(symphonia::core::units::TimeBase::new(1, rate)),
                        "Invalid AAC time base"
                    );
                }
                if rate != RATE {
                    resampler = Some(resample::Resampler::<RATE>::new(rate));
                }
            }
            Some((expected_rate, expected_channels)) => {
                ensure!(
                    rate == expected_rate && channels == expected_channels,
                    "Audio stream parameters changed mid-stream"
                );
            }
        }

        let previous = total_frames;
        // A playback edit cannot turn a long source into unbounded decode work.
        let max_source_frames =
            max_seconds * u64::from(rate) + (skip + padding).min(MAX_TRIM_FRAMES);
        total_frames = total_frames
            .checked_add(packet_frames)
            .filter(|&frames| frames <= max_source_frames)
            .with_context(|| format!("Audio input exceeds the {max_seconds}-second limit"))?;

        downmix_buffer(&decoded, &mut mono);
        let start = skip.saturating_sub(previous).min(packet_frames) as usize;
        let end = stop.saturating_sub(previous).min(packet_frames) as usize;
        let mono = &mono[start..end];
        ensure!(
            mono.iter().all(|sample| sample.is_finite()),
            "Audio input contains non-finite samples"
        );

        if let Some(resampler) = resampler.as_mut() {
            resampler.push(mono, &mut out);
        } else {
            out.extend(mono.iter().copied().map(float_to_i16));
        }
    }

    if decoder.finalize().verify_ok == Some(false) {
        bail!("Audio input failed integrity verification");
    }
    if reference {
        let (rate, _) = stream_spec.context("Missing audio")?;
        ensure!(
            total_frames.saturating_sub(skip + padding) >= 3 * u64::from(rate),
            "Short reference"
        );
    }
    // A partial last frame and a clean end both surface as UnexpectedEof.
    ensure!(complete, "Truncated FLAC frame");
    if mp3 {
        check_mp3_tail(mp3_tail)?;
    }
    match codec {
        CODEC_TYPE_VORBIS if !reference => {
            let expected = expected_n_frames.context("Ogg Vorbis audio data is truncated")?;
            ensure!(
                total_frames >= expected,
                "Ogg Vorbis audio data is truncated"
            );
        }
        c if is_pcm_codec(c) || c == CODEC_TYPE_VORBIS => ensure!(
            expected_n_frames == Some(total_frames),
            "Audio data is truncated"
        ),
        _ if reference || codec == CODEC_TYPE_FLAC => {
            ensure!(
                expected_n_frames.is_none_or(|n| n == total_frames),
                "Incomplete recording"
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

// MP3 files may end with an APEv2 tag, an ID3v1 tag or both.
fn check_mp3_tail(mut tail: &[u8]) -> Result<()> {
    if let Some((body, tag)) = tail.split_last_chunk::<128>()
        && tag.starts_with(b"TAG")
    {
        tail = body;
    }
    if let Some((_, footer)) = tail.split_last_chunk::<32>()
        && footer.starts_with(b"APETAGEX")
    {
        let size = u32::from_le_bytes(footer[12..16].try_into()?) as usize;
        if tail.len() == size || (tail.len() == size + 32 && tail.starts_with(b"APETAGEX")) {
            return Ok(());
        }
    }
    ensure!(tail.is_empty(), "Truncated MP3 frame");
    Ok(())
}

// Vorbis can put all its audio on one page. Symphonia then reports the
// final overlap as encoder delay. Also require EOS at the actual end of the file.
fn single_audio_page(mut file: &[u8]) -> Result<bool> {
    let mut saw_audio = false;
    let serial = file.get(14..18).context("Short Ogg header")?;
    let mut sequence = 0;
    loop {
        let (header, rest) = file.split_first_chunk::<27>().context("Short Ogg page")?;
        ensure!(&header[..5] == b"OggS\0", "Invalid Ogg page");
        ensure!(
            &header[14..18] == serial && u32::from_le_bytes(header[18..22].try_into()?) == sequence,
            "Missing Ogg page"
        );
        sequence += 1;
        let (segments, rest) = rest
            .split_at_checked(usize::from(header[26]))
            .context("Short Ogg lacing")?;
        let len = segments.iter().map(|&b| usize::from(b)).sum::<usize>();
        file = rest.get(len..).context("Short Ogg payload")?;
        if header[5] & 4 != 0 {
            ensure!(file.is_empty(), "Trailing Ogg data");
            return Ok(!saw_audio);
        }
        saw_audio |= header[6..14] != [0; 8] && header[6..14] != [255; 8];
    }
}

// Symphonia recognizes Opus but cannot decode it. Ogg granules and pre-skip
// always count 48 kHz samples, even when the encoder used another rate.
fn decode_opus<const TARGET: u32>(
    file: &[u8],
    start_ts: u64,
    max_seconds: u64,
    reference: bool,
) -> Result<Vec<i16>> {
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
    let limit = max_seconds * u64::from(RATE) + u64::from(head.pre_skip);
    let mut trim = Trim::new(head, RATE as i32, channels)?;
    let mut resampler = resample::Resampler::<TARGET>::new(RATE);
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
            "Audio input exceeds the {max_seconds}-second limit"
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
    ensure!(
        !reference || trim.samples_emitted() >= 3 * u64::from(RATE),
        "Short reference"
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
    #[cfg(target_os = "macos")]
    fn reference_decoding_preserves_apple_recording_duration() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("tone.wav");
        let tone: Vec<_> = (0..144_000)
            .map(|i| ((TAU * i as f64 / 100.).sin() * 8000.) as i16)
            .collect();
        std::fs::write(&input, encode_wav(pcm16_spec(1, 48_000), &tone)).unwrap();
        for (format, codec) in [("m4af", "aac"), ("flac", "flac")] {
            let output = dir.path().join(format);
            assert!(
                std::process::Command::new("/usr/bin/afconvert")
                    .arg(&input)
                    .args(["-f", format, "-d", codec])
                    .arg(&output)
                    .status()
                    .unwrap()
                    .success()
            );
            let file = std::fs::read(output).unwrap();
            let samples = decode_file::<24_000>(&file, true).unwrap();
            assert_eq!(samples.len(), 72_000);
            assert!(samples.iter().any(|x| x.unsigned_abs() > 1000));
            assert!(decode_file::<24_000>(&file[..file.len() - 1], true).is_err());
        }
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

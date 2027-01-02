//! Bounded mono PCM16 decoding for transcription and speech references.
//!
//! # Memory bounds
//!
//! Inputs are bounded by [`MAX_INPUT_BYTES`] (25 MiB) and duration limits
//! ([`MAX_SECONDS`] = 600 s for transcription, 30 s for speech references).
//! Because `symphonia 0.5.5` ignores `MetadataOptions` limits and can allocate
//! from untrusted container tag lengths or Vorbis codebook dimensions before
//! reading bytes — causing an uncatchable process abort on OOM — this module
//! validates and neutralizes untrusted metadata and setup tables up front:
//!
//! - Leading ID3v2 headers are bounds-checked and stripped directly rather than
//!   passed to Symphonia's ID3v2 reader.
//! - WAV chunks before `data` are bounds-checked and `LIST` chunks are turned
//!   into `JUNK` so `WavReader` skips them without allocating.
//! - Native FLAC metadata blocks are bounds-checked and non-`StreamInfo` blocks
//!   (`Application`, `SeekTable`, `VorbisComment`, `Cuesheet`, `Picture`) are
//!   turned into `Padding` so `FlacReader` skips them without allocating.
//! - Ogg streams have every page validated up front and Vorbis, Opus, and Ogg
//!   FLAC comment/metadata packets blanked in place (with updated page CRCs)
//!   before `OggReader` sees them; Opus itself still decodes the original input
//!   through `opus_pure::OggOpusReader::new_strict`.
//! - Vorbis setup headers are validated before creating `VorbisDecoder`
//!   (<= 256 KiB setup packet, <= 2^18 total codewords, <= 2^22 total VQ lookup
//!   values across all codebooks).
//! - Reference M4A inputs validate MP4 box, sample-entry (`stsd`/`mp4a`/`wave`),
//!   `esds` descriptor, and sample-table lengths (rejecting `size == 0` except
//!   top-level `mdat`, and checking `hdlr` and `ilst` metadata box minimum
//!   sizes) in `m4a.rs`.
//!
//! Valid recordings carrying large ordinary tags within [`MAX_INPUT_BYTES`]
//! still decode normally (note that individual Ogg packets remain bounded by
//! Symphonia's and `opus-pure`'s 16 MiB packet cap).
//!
//! # Per-format completeness and truncation checks
//!
//! - **WAV / PCM** (`decode` only): checks pre-`data` chunk bounds, verifies
//!   every packet's decoded frame count matches `packet.dur()`, and requires
//!   `total_frames == expected_n_frames`.
//! - **FLAC** (native `fLaC` in both modes; Ogg FLAC in `decode`): checks
//!   metadata block bounds, non-empty packets, frame CRC16 and optional stream
//!   MD5 (`verify: true`), native FLAC packet timestamp continuity
//!   (`packet.ts() == total_frames`), declared total samples when present, and
//!   for native FLAC without a declared total sample count verifies that the
//!   final decoded frame ends at EOF.
//! - **Ogg Vorbis** (`decode` and `decode_reference`): validates every Ogg page
//!   (version, flags, BOS on page 0 only, single serial, contiguous sequence,
//!   continuation flags, CRC32, payload bounds, EOS on the final page, and no
//!   trailing data) so corrupted pages cannot be silently skipped by
//!   `OggReader`. Verifies non-empty packets and duration
//!   (`expected_n_frames == Some(total_frames)` for references after delay and
//!   padding trim; `total_frames >= expected` for transcription because a
//!   trimmed final granulepos on a large final page can report fewer samples
//!   than the decoded final block).
//! - **Ogg Opus** (`decode` and `decode_reference`): uses
//!   `opus_pure::OggOpusReader::new_strict` on the original bytes (CRC32,
//!   sequence continuity, BOS/EOS, continuation flags, no trailing data) plus
//!   per-page granule and end-of-stream bounds.
//! - **MP3** (`decode` and `decode_reference`): opens via `ReadOnlySource`
//!   (non-seekable) so Symphonia only populates `n_frames` from an explicit
//!   Xing/Info or VBRI header rather than estimating from bitrate. Verifies
//!   contiguous frames with no skipped gaps, verifies trailing bytes contain
//!   only optional APEv2 and/or ID3v1 tags (rejecting truncated trailing
//!   frames), and requires `total_frames == n_frames` whenever Xing/Info or
//!   VBRI declares a frame count. Note: for raw CBR/VBR MP3 files without a
//!   Xing/Info or VBRI header, truncation that cuts cleanly on a whole-frame
//!   boundary cannot be detected because the stream carries no declared
//!   duration.
//! - **M4A / AAC-LC** (`decode_reference` only): validates box and sample-table
//!   bounds, per-packet timestamps and durations, edit-list / `iTunSMPB`
//!   timing, and `total_frames == expected_n_frames`.

mod m4a;

use anyhow::{Context, Result, bail, ensure};
use std::io::{Cursor, ErrorKind};
use symphonia::{
    core::{
        audio::{AudioBuffer, AudioBufferRef, Layout},
        checksum::Crc32,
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
        io::{
            BitReaderRtl, MediaSourceStream, MediaSourceStreamOptions, Monitor, ReadBitsRtl,
            ReadOnlySource,
        },
        sample::Sample as SymphoniaSample,
    },
    default::{
        formats::{FlacReader, MpaReader, OggReader, WavReader},
        get_codecs,
    },
};

const TARGET_RATE: u32 = 16_000;
const MAX_RATE: u32 = 192_000;
const MAX_CHANNELS: usize = 8;
const MAX_REFERENCE_SECONDS: u64 = 30;
const MAX_TRIM_FRAMES: u64 = 16_384;
const MAX_VORBIS_SETUP_BYTES: usize = 256 * 1024;
const MAX_VORBIS_CODEWORDS: u64 = 1 << 18;
const MAX_VORBIS_CODEBOOK_VALUES: u64 = 1 << 22;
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
    let mut timing = None;
    let mut single_ogg_audio_page = false;
    let mut mp3 = false;
    let mut native_flac = false;
    let mut audio = file;
    let mut mp3_audio = file;

    // Keep gapless disabled: symphonia 0.5.5's MP3 reader subtracts LAME delay/padding without
    // bounds checks when gapless is enabled.
    let mut format: Box<dyn FormatReader> = if m4a {
        let mss = MediaSourceStream::new(
            Box::new(Cursor::new(file.to_vec())),
            MediaSourceStreamOptions::default(),
        );
        let (edits, reader) = m4a::Timing::open(file, mss)?;
        timing = Some(edits);
        Box::new(reader)
    } else {
        // Strip leading ID3v2 tags directly so Symphonia's ID3v2 reader never
        // allocates from untrusted frame lengths.
        let had_id3 = file.starts_with(b"ID3");
        audio = strip_id3v2(file)?;
        if audio.starts_with(b"RIFF") && audio.get(8..12) == Some(b"WAVE") {
            let mut buf = audio.to_vec();
            sanitize_wav(&mut buf)?;
            let mss = MediaSourceStream::new(
                Box::new(Cursor::new(buf)),
                MediaSourceStreamOptions::default(),
            );
            Box::new(
                WavReader::try_new(mss, &FormatOptions::default())
                    .context("Unsupported or invalid audio format")?,
            )
        } else if audio.starts_with(b"fLaC") {
            native_flac = true;
            let mut buf = audio.to_vec();
            sanitize_flac(&mut buf)?;
            let mss = MediaSourceStream::new(
                Box::new(Cursor::new(buf)),
                MediaSourceStreamOptions::default(),
            );
            Box::new(
                FlacReader::try_new(mss, &FormatOptions::default())
                    .context("Unsupported or invalid audio format")?,
            )
        } else if audio.starts_with(b"OggS") {
            let mut buf = audio.to_vec();
            single_ogg_audio_page = validate_and_sanitize_ogg(&mut buf)?;
            let mss = MediaSourceStream::new(
                Box::new(Cursor::new(buf)),
                MediaSourceStreamOptions::default(),
            );
            Box::new(
                OggReader::try_new(mss, &FormatOptions::default())
                    .context("Unsupported or invalid audio format")?,
            )
        } else {
            let mpeg = if had_id3 {
                let zeros = audio.iter().take_while(|&&b| b == 0).count();
                &audio[zeros..]
            } else {
                audio
            };
            ensure!(
                matches!(mpeg, [0xff, b, ..] if b & 0xe6 == 0xe2),
                "Unsupported or invalid audio format"
            );
            mp3 = true;
            mp3_audio = mpeg;
            // A seekable MP3 without a frame count gets an unreliable duration estimate.
            // Only a declared Xing/Info or VBRI count can be used to check completeness.
            let mss = MediaSourceStream::new(
                Box::new(ReadOnlySource::new(Cursor::new(mpeg.to_vec()))),
                MediaSourceStreamOptions::default(),
            );
            Box::new(
                MpaReader::try_new(mss, &FormatOptions::default())
                    .context("Unsupported or invalid audio format")?,
            )
        }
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
        return decode_opus::<RATE>(audio, params.start_ts, max_seconds, reference);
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

    if codec == CODEC_TYPE_VORBIS {
        validate_vorbis_setup(
            params
                .extra_data
                .as_deref()
                .context("Missing Vorbis setup header")?,
        )?;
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
        let frames = edits.frames(expected_n_frames.context("Missing AAC duration")?)?;
        expected_n_frames = Some(frames);
        edits.trim(format.as_mut(), frames)?
    } else if reference {
        let delay = u64::from(params.delay.unwrap_or(0));
        // When all audio is on the last page the overlap is at the end.
        if codec == CODEC_TYPE_VORBIS && single_ogg_audio_page {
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
    let mut mp3_tail = mp3_audio;
    let mut mp3_synced = false;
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

        ensure!(!packet.buf().is_empty(), "Missing audio packet");
        if native_flac {
            ensure!(packet.ts() == total_frames, "Missing FLAC frame");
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
            // Only the first audio packet may follow a single Xing/Info or VBRI header frame.
            if !mp3_synced {
                mp3_tail = if mp3_audio.starts_with(packet.buf()) {
                    mp3_audio
                } else if let Some(header_len) = mp3_info_frame_len(mp3_audio) {
                    &mp3_audio[header_len..]
                } else {
                    bail!("Missing MP3 frame");
                };
                mp3_synced = true;
            }
            mp3_tail = mp3_tail
                .strip_prefix(packet.buf())
                .context("Missing MP3 frame")?;
        } else if native_flac && expected_n_frames.is_none() {
            complete = audio.ends_with(packet.buf());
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
        _ => {
            ensure!(
                expected_n_frames.is_none_or(|n| n == total_frames),
                "Incomplete recording"
            );
        }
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

fn strip_id3v2(mut file: &[u8]) -> Result<&[u8]> {
    while file.starts_with(b"ID3") {
        let header = file.get(..10).context("Truncated ID3v2 header")?;
        let major = header[3];
        let minor = header[4];
        let flags = header[5];
        ensure!(
            (2..=4).contains(&major) && minor != 0xff,
            "Unsupported ID3v2 tag"
        );
        let size = decode_syncsafe_u28(&header[6..10]).context("Invalid ID3v2 tag size")?;
        let footer = if major >= 4 && flags & 0x10 != 0 {
            10
        } else {
            0
        };
        let total = 10usize
            .checked_add(size)
            .and_then(|n| n.checked_add(footer))
            .context("Invalid ID3v2 tag size")?;
        file = file.get(total..).context("Truncated ID3v2 tag")?;
    }
    Ok(file)
}

fn decode_syncsafe_u28(bytes: &[u8]) -> Option<usize> {
    let [b0, b1, b2, b3] = *bytes else {
        return None;
    };
    if (b0 | b1 | b2 | b3) & 0x80 != 0 {
        return None;
    }
    Some(
        (usize::from(b0) << 21)
            | (usize::from(b1) << 14)
            | (usize::from(b2) << 7)
            | usize::from(b3),
    )
}

// Validate pre-data RIFF chunks against actual input length and turn LIST chunks
// into JUNK so WavReader skips them without allocating from untrusted INFO lengths.
fn sanitize_wav(buf: &mut [u8]) -> Result<()> {
    let mut pos = 12usize;
    while pos + 8 <= buf.len() {
        let tag = [buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]];
        let len = u32::from_le_bytes(buf[pos + 4..pos + 8].try_into()?) as usize;
        if &tag == b"data" {
            break;
        }
        let body_start = pos + 8;
        let body_end = body_start
            .checked_add(len)
            .filter(|&end| end <= buf.len())
            .context("Truncated WAV chunk")?;
        if &tag == b"LIST" {
            buf[pos..pos + 4].copy_from_slice(b"JUNK");
        }
        let pad = len & 1;
        pos = body_end.saturating_add(pad);
    }
    Ok(())
}

// Validate FLAC metadata block bounds and turn non-StreamInfo blocks into Padding
// so FlacReader skips tags, pictures, and vendor blocks without allocating.
fn sanitize_flac(buf: &mut [u8]) -> Result<()> {
    let mut pos = 4usize;
    loop {
        ensure!(pos + 4 <= buf.len(), "Truncated FLAC metadata header");
        let hdr0 = buf[pos];
        let is_last = hdr0 & 0x80 != 0;
        let block_type = hdr0 & 0x7f;
        let block_len = u32::from_be_bytes([0, buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        let body_start = pos + 4;
        let body_end = body_start
            .checked_add(block_len)
            .filter(|&end| end <= buf.len())
            .context("Truncated FLAC metadata block")?;
        match block_type {
            0 => ensure!(block_len == 34, "Invalid FLAC stream info block"),
            1 | 7..=126 => {}
            2..=6 => buf[pos] = (hdr0 & 0x80) | 1,
            _ => bail!("Invalid FLAC metadata block"),
        }
        pos = body_end;
        if is_last {
            return Ok(());
        }
    }
}

// Returns the byte length of a leading MPEG Layer 3 Xing/Info or VBRI header frame.
fn mp3_info_frame_len(mpeg: &[u8]) -> Option<usize> {
    const BITRATES_V1_L3: [u32; 15] = [
        0, 32_000, 40_000, 48_000, 56_000, 64_000, 80_000, 96_000, 112_000, 128_000, 160_000,
        192_000, 224_000, 256_000, 320_000,
    ];
    const BITRATES_V2_L3: [u32; 15] = [
        0, 8_000, 16_000, 24_000, 32_000, 40_000, 48_000, 56_000, 64_000, 80_000, 96_000, 112_000,
        128_000, 144_000, 160_000,
    ];
    let hdr = u32::from_be_bytes(mpeg.get(..4)?.try_into().ok()?);
    if hdr & 0xffe0_0000 != 0xffe0_0000 {
        return None;
    }
    let version = (hdr >> 19) & 0x3;
    let layer = (hdr >> 17) & 0x3;
    if layer != 0b01 || version == 0b01 {
        return None;
    }
    let bitrate_idx = ((hdr >> 12) & 0xf) as usize;
    if bitrate_idx == 0 || bitrate_idx == 0xf {
        return None;
    }
    let is_mpeg1 = version == 0b11;
    let bitrate = if is_mpeg1 {
        BITRATES_V1_L3[bitrate_idx]
    } else {
        BITRATES_V2_L3[bitrate_idx]
    };
    let sample_rate = match ((hdr >> 10) & 0x3, version) {
        (0b00, 0b11) => 44_100,
        (0b01, 0b11) => 48_000,
        (0b10, 0b11) => 32_000,
        (0b00, 0b10) => 22_050,
        (0b01, 0b10) => 24_000,
        (0b10, 0b10) => 16_000,
        (0b00, 0b00) => 11_025,
        (0b01, 0b00) => 12_000,
        (0b10, 0b00) => 8_000,
        _ => return None,
    };
    let padding = usize::from((hdr >> 9) & 1 != 0);
    let factor = if is_mpeg1 { 144 } else { 72 };
    let frame_len = (factor * bitrate / sample_rate) as usize + padding;
    let frame = mpeg.get(..frame_len)?;
    let is_mono = ((hdr >> 6) & 0x3) == 0b11;
    let side_info = match (is_mpeg1, is_mono) {
        (true, true) => 17,
        (true, false) => 32,
        (false, true) => 9,
        (false, false) => 17,
    };
    let xing_offset = 4 + side_info;
    let is_xing = frame.len() >= xing_offset + 8
        && matches!(&frame[xing_offset..xing_offset + 4], b"Xing" | b"Info")
        && frame[4..xing_offset].iter().all(|&b| b == 0);
    let is_vbri =
        frame.len() >= 36 + 26 && &frame[36..40] == b"VBRI" && frame[4..36].iter().all(|&b| b == 0);
    (is_xing || is_vbri).then_some(frame_len)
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
        if size >= 32
            && (tail.len() == size
                || (size.checked_add(32) == Some(tail.len()) && tail.starts_with(b"APETAGEX")))
        {
            return Ok(());
        }
    }
    ensure!(tail.is_empty(), "Truncated MP3 frame");
    Ok(())
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum OggCodec {
    Unknown,
    Vorbis,
    Opus,
    Flac,
}

#[derive(Copy, Clone)]
struct PacketSpan {
    page_start: usize,
    page_end: usize,
    data_start: usize,
    data_len: usize,
}

fn ogg_page_crc(page: &[u8]) -> u32 {
    let mut crc = Crc32::new(0);
    crc.process_buf_bytes(&page[..22]);
    crc.process_buf_bytes(&[0; 4]);
    crc.process_buf_bytes(&page[26..]);
    crc.crc()
}

fn write_packet_bytes(
    buf: &mut [u8],
    spans: &[PacketSpan],
    mut offset: usize,
    mut data: &[u8],
    touched: &mut Vec<(usize, usize)>,
) -> Result<()> {
    for &span in spans {
        if data.is_empty() {
            break;
        }
        if offset >= span.data_len {
            offset -= span.data_len;
            continue;
        }
        let avail = span.data_len - offset;
        let take = avail.min(data.len());
        let dst = span.data_start + offset;
        buf[dst..dst + take].copy_from_slice(&data[..take]);
        if !touched.contains(&(span.page_start, span.page_end)) {
            touched.push((span.page_start, span.page_end));
        }
        data = &data[take..];
        offset = 0;
    }
    ensure!(data.is_empty(), "Short Ogg metadata packet");
    Ok(())
}

fn refresh_ogg_crcs(buf: &mut [u8], touched: &[(usize, usize)]) {
    for &(start, end) in touched {
        let crc = ogg_page_crc(&buf[start..end]);
        buf[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
    }
}

fn blank_vorbis_comment(
    buf: &mut [u8],
    spans: &[PacketSpan],
    len: usize,
    head: &[u8],
) -> Result<()> {
    ensure!(
        head.len() >= 7 && &head[..7] == b"\x03vorbis" && len >= 15,
        "Invalid Vorbis comment header"
    );
    let mut touched = Vec::new();
    if len >= 16 {
        let vendor_len = u32::try_from(len - 16).context("Oversized Vorbis comment")?;
        write_packet_bytes(buf, spans, 7, &vendor_len.to_le_bytes(), &mut touched)?;
        write_packet_bytes(buf, spans, len - 5, &0u32.to_le_bytes(), &mut touched)?;
        write_packet_bytes(buf, spans, len - 1, &[1u8], &mut touched)?;
    } else {
        write_packet_bytes(buf, spans, 7, &0u32.to_le_bytes(), &mut touched)?;
        write_packet_bytes(buf, spans, 11, &0u32.to_le_bytes(), &mut touched)?;
    }
    refresh_ogg_crcs(buf, &touched);
    Ok(())
}

fn blank_opus_tags(buf: &mut [u8], spans: &[PacketSpan], len: usize, head: &[u8]) -> Result<()> {
    ensure!(
        head.len() >= 8 && &head[..8] == b"OpusTags" && len >= 16,
        "Invalid OpusTags header"
    );
    let mut touched = Vec::new();
    let vendor_len = u32::try_from(len - 16).context("Oversized OpusTags header")?;
    write_packet_bytes(buf, spans, 8, &vendor_len.to_le_bytes(), &mut touched)?;
    write_packet_bytes(buf, spans, len - 4, &0u32.to_le_bytes(), &mut touched)?;
    refresh_ogg_crcs(buf, &touched);
    Ok(())
}

fn blank_ogg_flac_metadata(
    buf: &mut [u8],
    spans: &[PacketSpan],
    len: usize,
    head: &[u8],
) -> Result<bool> {
    ensure!(
        len >= 4 && head.len() >= 4,
        "Short Ogg FLAC metadata packet"
    );
    let first = head[0];
    let is_last = first & 0x80 != 0;
    let block_type = first & 0x7f;
    let block_len = u32::from_be_bytes([0, head[1], head[2], head[3]]) as usize;
    ensure!(block_len == len - 4, "Invalid Ogg FLAC metadata length");
    match block_type {
        1 | 7..=126 => {}
        2..=6 => {
            let mut touched = Vec::new();
            let patched = (first & 0x80) | 1;
            write_packet_bytes(buf, spans, 0, &[patched], &mut touched)?;
            refresh_ogg_crcs(buf, &touched);
        }
        _ => bail!("Invalid Ogg FLAC metadata block"),
    }
    Ok(is_last)
}

// Validate every Ogg page (framing, single serial, contiguous sequence,
// continuation flags, CRC32, EOS, and no trailing data) and blank untrusted
// comment/metadata packets in place before Symphonia's OggReader parses them.
// Returns true when all audio resides on the final page (Vorbis single-page case).
fn validate_and_sanitize_ogg(buf: &mut [u8]) -> Result<bool> {
    let mut saw_audio = false;
    let mut serial: Option<[u8; 4]> = None;
    let mut sequence = 0u32;
    let mut pending_packet = false;
    let mut codec = OggCodec::Unknown;
    let mut ogg_flac_headers_done = false;
    let mut packet_index = 0usize;
    let mut cur_len = 0usize;
    let mut cur_head = [0u8; 16];
    let mut cur_head_len = 0usize;
    let mut cur_spans: Vec<PacketSpan> = Vec::new();
    let mut vorbis_setup: Vec<u8> = Vec::new();
    let mut pos = 0usize;

    while pos < buf.len() {
        ensure!(pos + 27 <= buf.len(), "Short Ogg page");
        ensure!(&buf[pos..pos + 5] == b"OggS\0", "Invalid Ogg page");
        let flags = buf[pos + 5];
        ensure!(flags & 0xf8 == 0, "Invalid Ogg page flags");
        let continued = flags & 0x01 != 0;
        let bos = flags & 0x02 != 0;
        let eos = flags & 0x04 != 0;
        ensure!(bos == (sequence == 0), "Invalid Ogg beginning-of-stream");
        let granule: [u8; 8] = buf[pos + 6..pos + 14].try_into()?;
        let page_serial: [u8; 4] = buf[pos + 14..pos + 18].try_into()?;
        match serial {
            None => serial = Some(page_serial),
            Some(expected) => ensure!(page_serial == expected, "Unexpected Ogg serial"),
        }
        ensure!(
            u32::from_le_bytes(buf[pos + 18..pos + 22].try_into()?) == sequence,
            "Missing Ogg page"
        );
        sequence = sequence.checked_add(1).context("Ogg sequence overflow")?;
        let expected_crc = u32::from_le_bytes(buf[pos + 22..pos + 26].try_into()?);
        let n_segments = usize::from(buf[pos + 26]);
        let seg_start = pos + 27;
        let payload_start = seg_start + n_segments;
        ensure!(payload_start <= buf.len(), "Short Ogg lacing");
        let payload_len: usize = buf[seg_start..payload_start]
            .iter()
            .map(|&b| usize::from(b))
            .sum();
        let page_end = payload_start
            .checked_add(payload_len)
            .filter(|&end| end <= buf.len())
            .context("Short Ogg payload")?;
        ensure!(
            ogg_page_crc(&buf[pos..page_end]) == expected_crc,
            "Corrupted Ogg page"
        );
        ensure!(continued == pending_packet, "Invalid Ogg continuation");

        let mut seg_off = payload_start;
        for i in 0..n_segments {
            let lace = buf[seg_start + i];
            let seg_len = usize::from(lace);
            if seg_len > 0 {
                if cur_head_len < cur_head.len() {
                    let take = (cur_head.len() - cur_head_len).min(seg_len);
                    cur_head[cur_head_len..cur_head_len + take]
                        .copy_from_slice(&buf[seg_off..seg_off + take]);
                    cur_head_len += take;
                }
                let track = (packet_index == 1
                    && matches!(codec, OggCodec::Vorbis | OggCodec::Opus))
                    || (packet_index >= 1
                        && codec == OggCodec::Flac
                        && !ogg_flac_headers_done
                        && cur_spans.is_empty());
                if track {
                    if let Some(last) = cur_spans.last_mut()
                        && last.page_start == pos
                        && last.data_start + last.data_len == seg_off
                    {
                        last.data_len += seg_len;
                    } else {
                        cur_spans.push(PacketSpan {
                            page_start: pos,
                            page_end,
                            data_start: seg_off,
                            data_len: seg_len,
                        });
                    }
                } else if packet_index == 2 && codec == OggCodec::Vorbis {
                    ensure!(
                        vorbis_setup.len().saturating_add(seg_len) <= MAX_VORBIS_SETUP_BYTES,
                        "Vorbis setup header exceeds size limit"
                    );
                    vorbis_setup.extend_from_slice(&buf[seg_off..seg_off + seg_len]);
                }
                cur_len += seg_len;
                seg_off += seg_len;
            }
            if lace < 255 {
                let head = &cur_head[..cur_head_len];
                match packet_index {
                    0 => {
                        if head.len() >= 7 && &head[..7] == b"\x01vorbis" {
                            codec = OggCodec::Vorbis;
                        } else if head.len() >= 8 && &head[..8] == b"OpusHead" {
                            codec = OggCodec::Opus;
                        } else if head.len() >= 14 && &head[..5] == b"\x7fFLAC" {
                            ensure!(
                                cur_len == 51 && &head[9..13] == b"fLaC" && (head[13] & 0x7f) == 0,
                                "Invalid Ogg FLAC header"
                            );
                            ogg_flac_headers_done = head[13] & 0x80 != 0;
                            codec = OggCodec::Flac;
                        } else {
                            bail!("Unsupported Ogg codec");
                        }
                    }
                    1 => match codec {
                        OggCodec::Vorbis => blank_vorbis_comment(buf, &cur_spans, cur_len, head)?,
                        OggCodec::Opus => blank_opus_tags(buf, &cur_spans, cur_len, head)?,
                        OggCodec::Flac => {
                            if ogg_flac_headers_done {
                                ensure!(head.first() == Some(&0xff), "Unexpected Ogg FLAC packet");
                            } else {
                                ogg_flac_headers_done =
                                    blank_ogg_flac_metadata(buf, &cur_spans, cur_len, head)?;
                            }
                        }
                        OggCodec::Unknown => bail!("Unsupported Ogg codec"),
                    },
                    2 if codec == OggCodec::Vorbis => {
                        validate_vorbis_setup_packet(&vorbis_setup)?;
                        vorbis_setup.clear();
                    }
                    _ => match codec {
                        OggCodec::Vorbis if cur_len > 0 => {
                            ensure!(head[0] & 1 == 0, "Unexpected Vorbis header packet");
                        }
                        OggCodec::Flac => {
                            if ogg_flac_headers_done {
                                ensure!(head.first() == Some(&0xff), "Unexpected Ogg FLAC packet");
                            } else {
                                ogg_flac_headers_done =
                                    blank_ogg_flac_metadata(buf, &cur_spans, cur_len, head)?;
                            }
                        }
                        _ => {}
                    },
                }
                cur_len = 0;
                cur_head_len = 0;
                cur_spans.clear();
                packet_index += 1;
            }
        }

        pending_packet = n_segments > 0 && buf[payload_start - 1] == 255;
        if eos {
            ensure!(!pending_packet, "Truncated Ogg packet");
            ensure!(page_end == buf.len(), "Trailing Ogg data");
            return Ok(!saw_audio);
        }
        saw_audio |= granule != [0; 8] && granule != [255; 8];
        pos = page_end;
    }

    bail!("Missing Ogg end-of-stream page")
}

// Measure declared Vorbis setup codebooks per Vorbis I §3.2.1 before
// VorbisDecoder::try_new allocates VQ lookup tables or codeword arrays.
fn validate_vorbis_setup(extra_data: &[u8]) -> Result<()> {
    ensure!(
        extra_data.len() >= 37 && extra_data.starts_with(b"\x01vorbis"),
        "Invalid Vorbis headers"
    );
    validate_vorbis_setup_packet(&extra_data[30..])
}

fn validate_vorbis_setup_packet(setup: &[u8]) -> Result<()> {
    ensure!(
        setup.len() <= MAX_VORBIS_SETUP_BYTES,
        "Vorbis setup header exceeds size limit"
    );
    ensure!(
        setup.starts_with(b"\x05vorbis"),
        "Invalid Vorbis setup header"
    );
    let mut bs = BitReaderRtl::new(&setup[7..]);
    let count = bs.read_bits_leq32(8)? + 1;
    let mut total_codewords = 0u64;
    let mut total_values = 0u64;

    for _ in 0..count {
        ensure!(
            bs.read_bits_leq32(24)? == 0x564342,
            "Invalid Vorbis codebook sync"
        );
        let dimensions = bs.read_bits_leq32(16)?;
        let entries = bs.read_bits_leq32(24)?;
        total_codewords = total_codewords
            .checked_add(u64::from(entries))
            .filter(|&n| n <= MAX_VORBIS_CODEWORDS)
            .context("Vorbis codebook exceeds codeword limit")?;

        if !bs.read_bool()? {
            let sparse = bs.read_bool()?;
            if sparse {
                for _ in 0..entries {
                    if bs.read_bool()? {
                        bs.ignore_bits(5)?;
                    }
                }
            } else {
                let skip = entries.checked_mul(5).context("Invalid Vorbis codebook")?;
                bs.ignore_bits(skip)?;
            }
        } else {
            let mut cur_len = bs.read_bits_leq32(5)? + 1;
            let mut cur_entry = 0u32;
            while cur_entry < entries {
                ensure!(cur_len <= 32, "Invalid Vorbis codebook length");
                let bits = 32 - (entries - cur_entry).leading_zeros();
                let num = bs.read_bits_leq32(bits)?;
                cur_entry = cur_entry
                    .checked_add(num)
                    .filter(|&n| n <= entries)
                    .context("Invalid Vorbis codebook")?;
                cur_len += 1;
            }
        }

        let lookup_type = bs.read_bits_leq32(4)?;
        match lookup_type {
            0 => {}
            1 | 2 => {
                ensure!(dimensions > 0, "Invalid Vorbis codebook dimensions");
                let values = u64::from(entries) * u64::from(dimensions);
                total_values = total_values
                    .checked_add(values)
                    .filter(|&n| n <= MAX_VORBIS_CODEBOOK_VALUES)
                    .context("Vorbis codebook exceeds value limit")?;
                bs.ignore_bits(64)?;
                let value_bits = bs.read_bits_leq32(4)? + 1;
                let _sequence_p = bs.read_bool()?;
                let lookup_values = if lookup_type == 1 {
                    vorbis_lookup1_values(entries, dimensions)
                } else {
                    values
                };
                let skip_bits = lookup_values
                    .checked_mul(u64::from(value_bits))
                    .and_then(|n| u32::try_from(n).ok())
                    .context("Invalid Vorbis codebook lookup")?;
                bs.ignore_bits(skip_bits)?;
            }
            _ => bail!("Invalid Vorbis codebook lookup type"),
        }
    }
    Ok(())
}

// Vorbis I §9.2.3: largest integer v such that v^dimensions <= entries.
fn vorbis_lookup1_values(entries: u32, dimensions: u32) -> u64 {
    if entries == 0 || dimensions == 0 {
        return 0;
    }
    if dimensions == 1 {
        return u64::from(entries);
    }
    let target = u64::from(entries);
    let mut lo = 1u64;
    let mut hi = target;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if mid.checked_pow(dimensions).is_some_and(|p| p <= target) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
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

    struct BitWriterLsb {
        bytes: Vec<u8>,
        cur: u8,
        used: u8,
    }

    impl BitWriterLsb {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                used: 0,
            }
        }

        fn write(&mut self, value: u32, bits: u32) {
            for i in 0..bits {
                if (value >> i) & 1 != 0 {
                    self.cur |= 1 << self.used;
                }
                self.used += 1;
                if self.used == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.used = 0;
                }
            }
        }

        fn finish(mut self) -> Vec<u8> {
            if self.used > 0 {
                self.bytes.push(self.cur);
            }
            self.bytes
        }
    }

    fn build_ogg_page(
        flags: u8,
        granule: u64,
        serial: u32,
        seq: u32,
        packets: &[&[u8]],
    ) -> Vec<u8> {
        let mut segments = Vec::new();
        let mut payload = Vec::new();
        for pkt in packets {
            let mut rem = *pkt;
            while rem.len() >= 255 {
                segments.push(255u8);
                payload.extend_from_slice(&rem[..255]);
                rem = &rem[255..];
            }
            segments.push(rem.len() as u8);
            payload.extend_from_slice(rem);
        }
        assert!(segments.len() <= 255);
        build_ogg_page_raw(flags, granule, serial, seq, &segments, &payload)
    }

    fn build_ogg_page_raw(
        flags: u8,
        granule: u64,
        serial: u32,
        seq: u32,
        segments: &[u8],
        payload: &[u8],
    ) -> Vec<u8> {
        let mut page = Vec::with_capacity(27 + segments.len() + payload.len());
        page.extend_from_slice(b"OggS");
        page.push(0);
        page.push(flags);
        page.extend_from_slice(&granule.to_le_bytes());
        page.extend_from_slice(&serial.to_le_bytes());
        page.extend_from_slice(&seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes());
        page.push(segments.len() as u8);
        page.extend_from_slice(segments);
        page.extend_from_slice(payload);
        let crc = ogg_page_crc(&page);
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        page
    }

    fn vorbis_ident_packet(rate: u32) -> Vec<u8> {
        let mut p = Vec::with_capacity(30);
        p.extend_from_slice(b"\x01vorbis");
        p.extend_from_slice(&0u32.to_le_bytes());
        p.push(1);
        p.extend_from_slice(&rate.to_le_bytes());
        p.extend_from_slice(&0u32.to_le_bytes());
        p.extend_from_slice(&0u32.to_le_bytes());
        p.extend_from_slice(&0u32.to_le_bytes());
        p.push(0x88); // bs0 = 256, bs1 = 256
        p.push(1);
        p
    }

    fn vorbis_empty_comment_packet() -> Vec<u8> {
        let mut p = Vec::with_capacity(16);
        p.extend_from_slice(b"\x03vorbis");
        p.extend_from_slice(&0u32.to_le_bytes());
        p.extend_from_slice(&0u32.to_le_bytes());
        p.push(1);
        p
    }

    fn vorbis_valid_setup_packet() -> Vec<u8> {
        let mut bw = BitWriterLsb::new();
        bw.write(0, 8); // 1 codebook
        bw.write(0x564342, 24);
        bw.write(1, 16); // dimensions = 1
        bw.write(1, 24); // entries = 1
        bw.write(1, 1); // ordered = true
        bw.write(0, 5); // cur_len = 1
        bw.write(1, 1); // num = 1 (ilog(1) == 1)
        bw.write(0, 4); // lookup_type = 0
        bw.write(0, 6); // 1 time-domain transform
        bw.write(0, 16);
        bw.write(0, 6); // 1 floor
        bw.write(1, 16); // floor type 1
        bw.write(0, 5); // 0 partitions
        bw.write(0, 2); // multiplier - 1
        bw.write(0, 4); // rangebits
        bw.write(0, 6); // 1 residue
        bw.write(0, 16); // residue type 0
        bw.write(0, 24); // begin
        bw.write(128, 24); // end
        bw.write(15, 24); // partition_size - 1 = 15 (16)
        bw.write(0, 6); // classifications - 1 = 0 (1)
        bw.write(0, 8); // classbook = 0
        bw.write(0, 3); // low_bits = 0
        bw.write(0, 1); // has_high = false
        bw.write(0, 6); // 1 mapping
        bw.write(0, 16); // mapping type 0
        bw.write(0, 1); // submaps flag = false (1 submap)
        bw.write(0, 1); // coupling flag = false
        bw.write(0, 2); // reserved
        bw.write(0, 8); // submap reserved
        bw.write(0, 8); // submap floor = 0
        bw.write(0, 8); // submap residue = 0
        bw.write(0, 6); // 1 mode
        bw.write(0, 1); // block_flag = false (bs0 = 256)
        bw.write(0, 16); // window_type = 0
        bw.write(0, 16); // transform_type = 0
        bw.write(0, 8); // mapping = 0
        bw.write(1, 1); // framing flag
        let mut p = b"\x05vorbis".to_vec();
        p.extend_from_slice(&bw.finish());
        p
    }

    fn vorbis_hostile_codebook_ogg(entries: u32, dimensions: u16, lookup_type: u32) -> Vec<u8> {
        let mut bw = BitWriterLsb::new();
        bw.write(0, 8); // 1 codebook
        bw.write(0x564342, 24);
        bw.write(u32::from(dimensions), 16);
        bw.write(entries, 24);
        bw.write(1, 1); // ordered = true
        bw.write(0, 5); // cur_len = 1
        let num_bits = 32 - entries.leading_zeros();
        bw.write(entries, num_bits);
        bw.write(lookup_type, 4);
        bw.write(0, 32); // min_value
        bw.write(0, 32); // delta_value
        bw.write(0, 4); // value_bits = 1
        bw.write(0, 1); // sequence_p = false
        if lookup_type == 1 {
            // Supply the 1-bit multiplicand(s) needed by lookup1_values.
            let n = vorbis_lookup1_values(entries, u32::from(dimensions));
            for _ in 0..n {
                bw.write(0, 1);
            }
        }
        let mut setup = b"\x05vorbis".to_vec();
        setup.extend_from_slice(&bw.finish());

        // Use a 13-byte vendor string on the 2-page layout to match a compact 147-byte repro.
        let mut comment = b"\x03vorbis".to_vec();
        let vendor = b"vorbis-repro!";
        comment.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        comment.extend_from_slice(vendor);
        comment.extend_from_slice(&0u32.to_le_bytes());
        comment.push(1);

        let mut ogg = build_ogg_page(0x02, 0, 1, 0, &[&vorbis_ident_packet(TARGET_RATE)]);
        ogg.extend_from_slice(&build_ogg_page(
            0x04,
            128,
            1,
            1,
            &[&comment, &setup, &[0x00]],
        ));
        ogg
    }

    fn build_valid_vorbis_ogg(rate: u32, comment: &[u8], audio_pages: &[(usize, u64)]) -> Vec<u8> {
        let ident = vorbis_ident_packet(rate);
        let setup = vorbis_valid_setup_packet();
        let mut ogg = build_ogg_page(0x02, 0, 7, 0, &[&ident]);
        let mut seq = 1u32;

        // Emit comment packet across as many pages as needed, then setup on its own page.
        let mut rem = comment;
        let mut continued = false;
        loop {
            let mut segs = Vec::new();
            let mut payload = Vec::new();
            while segs.len() < 255 {
                if rem.len() >= 255 {
                    segs.push(255);
                    payload.extend_from_slice(&rem[..255]);
                    rem = &rem[255..];
                } else {
                    segs.push(rem.len() as u8);
                    payload.extend_from_slice(rem);
                    rem = &[];
                    break;
                }
            }
            let finished = segs.last().copied() != Some(255);
            let flags = if continued { 0x01 } else { 0x00 };
            let granule = if finished { 0 } else { u64::MAX };
            ogg.extend_from_slice(&build_ogg_page_raw(flags, granule, 7, seq, &segs, &payload));
            seq += 1;
            if finished {
                break;
            }
            continued = true;
        }

        ogg.extend_from_slice(&build_ogg_page(0x00, 0, 7, seq, &[&setup]));
        seq += 1;

        for (idx, &(packet_count, granule)) in audio_pages.iter().enumerate() {
            let flags = if idx + 1 == audio_pages.len() {
                0x04
            } else {
                0x00
            };
            let packets: Vec<&[u8]> = vec![&[0x00]; packet_count];
            ogg.extend_from_slice(&build_ogg_page(flags, granule, 7, seq, &packets));
            seq += 1;
        }
        ogg
    }

    fn build_flac(
        num_blocks: usize,
        declare_total_samples: bool,
        extra_meta_blocks: &[(u8, &[u8])],
        sample: i16,
    ) -> Vec<u8> {
        use symphonia::core::checksum::{Crc8Ccitt, Crc16Ansi};

        const BLOCK_SIZE: usize = 256;
        let total_samples = if declare_total_samples {
            (num_blocks * BLOCK_SIZE) as u64
        } else {
            0
        };
        let mut out = b"fLaC".to_vec();
        let stream_info_last = if extra_meta_blocks.is_empty() {
            0x80
        } else {
            0x00
        };
        out.push(stream_info_last);
        out.extend_from_slice(&34u32.to_be_bytes()[1..]);
        out.extend_from_slice(&(BLOCK_SIZE as u16).to_be_bytes());
        out.extend_from_slice(&(BLOCK_SIZE as u16).to_be_bytes());
        out.extend_from_slice(&[0; 6]); // min/max frame size unknown
        // 20-bit sample_rate (16_000), 3-bit channels-1 (0), 5-bit bps-1 (15), 36-bit total_samples.
        let packed = (u64::from(TARGET_RATE) << 44) | (15u64 << 36) | total_samples;
        out.extend_from_slice(&packed.to_be_bytes());
        out.extend_from_slice(&[0; 16]); // MD5 unset

        for (i, &(block_type, body)) in extra_meta_blocks.iter().enumerate() {
            let last = if i + 1 == extra_meta_blocks.len() {
                0x80
            } else {
                0x00
            };
            out.push(last | (block_type & 0x7f));
            let len = body.len() as u32;
            out.extend_from_slice(&len.to_be_bytes()[1..]);
            out.extend_from_slice(body);
        }

        for frame_idx in 0..num_blocks {
            let mut frame = Vec::new();
            // Fixed blocksize, 256 samples (0x8), 16-bit sample rate in header (0xd), 1ch 16-bit (0x08).
            frame.extend_from_slice(&[0xff, 0xf8, 0x8d, 0x08]);
            // UTF-8 coded frame number (supports up to 65535 frames).
            let n = frame_idx as u32;
            if n < 0x80 {
                frame.push(n as u8);
            } else if n < 0x800 {
                frame.push(0xc0 | ((n >> 6) as u8));
                frame.push(0x80 | ((n & 0x3f) as u8));
            } else {
                frame.push(0xe0 | ((n >> 12) as u8));
                frame.push(0x80 | (((n >> 6) & 0x3f) as u8));
                frame.push(0x80 | ((n & 0x3f) as u8));
            }
            frame.extend_from_slice(&(TARGET_RATE as u16).to_be_bytes());
            let mut crc8 = Crc8Ccitt::new(0);
            crc8.process_buf_bytes(&frame);
            frame.push(crc8.crc());
            // Constant subframe: 0 padding, type 0 (CONSTANT), no wasted bits, 16-bit BE sample.
            frame.push(0x00);
            frame.extend_from_slice(&sample.to_be_bytes());
            let mut crc16 = Crc16Ansi::new(0);
            crc16.process_buf_bytes(&frame);
            frame.extend_from_slice(&crc16.crc().to_be_bytes());
            out.extend_from_slice(&frame);
        }
        out
    }

    fn build_mp3(num_frames: usize, with_info_header: bool) -> Vec<u8> {
        // MPEG-1 Layer 3, 128 kbps, 44.1 kHz, mono, no padding => 417 bytes per frame, 1152 samples.
        const HEADER: [u8; 4] = [0xff, 0xfb, 0x90, 0xc4];
        const FRAME_LEN: usize = 417;
        let mut out = Vec::new();
        if with_info_header {
            let mut frame = vec![0u8; FRAME_LEN];
            frame[..4].copy_from_slice(&HEADER);
            // MPEG-1 mono side info is 17 bytes, so Info tag begins at offset 21.
            frame[21..25].copy_from_slice(b"Info");
            frame[25..29].copy_from_slice(&1u32.to_be_bytes()); // frames flag
            frame[29..33].copy_from_slice(&(num_frames as u32).to_be_bytes());
            out.extend_from_slice(&frame);
        }
        for _ in 0..num_frames {
            let mut frame = vec![0u8; FRAME_LEN];
            frame[..4].copy_from_slice(&HEADER);
            out.extend_from_slice(&frame);
        }
        out
    }

    fn encode_syncsafe_u28(size: usize) -> [u8; 4] {
        [
            ((size >> 21) & 0x7f) as u8,
            ((size >> 14) & 0x7f) as u8,
            ((size >> 7) & 0x7f) as u8,
            (size & 0x7f) as u8,
        ]
    }

    #[test]
    fn rejects_hostile_vorbis_codebook_without_abort_and_recovers() {
        // Exact 147-byte repro: type-2 lookup with 2^23 entries and 2^15 dimensions.
        // In release builds without pre-validation, (2^23 * 2^15) wraps to 0 in u32 inside
        // symphonia-codec-vorbis 0.5.5 and unpack_vq_lookup_type2 attempts a 1 TiB allocation.
        let hostile_147 = vorbis_hostile_codebook_ogg(1 << 23, 1 << 15, 2);
        assert_eq!(hostile_147.len(), 147);
        assert!(decode(&hostile_147).is_err());
        assert!(decode_file::<24_000>(&hostile_147, true).is_err());

        // Under codeword limit (2^17 <= 2^18) but over value limit (2^17 * 2^15 = 2^32 > 2^22).
        let hostile_type2_values = vorbis_hostile_codebook_ogg(1 << 17, 1 << 15, 2);
        assert!(decode(&hostile_type2_values).is_err());
        let hostile_type1_values = vorbis_hostile_codebook_ogg(1 << 17, 1 << 15, 1);
        assert!(decode(&hostile_type1_values).is_err());

        // Zero dimensions with VQ lookup and oversized setup header.
        let hostile_zero_dim = vorbis_hostile_codebook_ogg(16, 0, 1);
        assert!(decode(&hostile_zero_dim).is_err());
        let mut huge_setup = b"\x05vorbis".to_vec();
        huge_setup.resize(MAX_VORBIS_SETUP_BYTES + 1, 0);
        assert!(validate_vorbis_setup_packet(&huge_setup).is_err());

        // Subsequent valid decode succeeds normally.
        let wav = encode_wav(pcm16_spec(1, TARGET_RATE), &[500i16; 64]);
        assert_eq!(decode(&wav).unwrap(), vec![500i16; 64]);
    }

    #[test]
    fn rejects_hostile_container_tag_lengths_without_oom() {
        // Hostile ID3v2.3 tag declaring a 4 GiB TIT2 frame inside a small tag.
        let mut id3_hostile = b"ID3\x03\x00\x00".to_vec();
        id3_hostile.extend_from_slice(&encode_syncsafe_u28(20));
        id3_hostile.extend_from_slice(b"TIT2");
        id3_hostile.extend_from_slice(&0xffff_ff00u32.to_be_bytes());
        id3_hostile.extend_from_slice(&[0; 12]);
        assert!(decode(&id3_hostile).is_err());

        // Hostile ID3v2 header claiming 256 MiB on a tiny buffer.
        let mut id3_truncated = b"ID3\x03\x00\x00".to_vec();
        id3_truncated.extend_from_slice(&[0x7f, 0x7f, 0x7f, 0x7f]);
        assert!(decode(&id3_truncated).is_err());

        // Hostile WAV LIST/INFO chunk declaring a 4 GiB INAM subchunk.
        let mut wav_hostile = b"RIFF".to_vec();
        wav_hostile.extend_from_slice(&0xffff_ff00u32.to_le_bytes());
        wav_hostile.extend_from_slice(b"WAVE");
        wav_hostile.extend_from_slice(b"LIST");
        wav_hostile.extend_from_slice(&0xffff_fe00u32.to_le_bytes());
        wav_hostile.extend_from_slice(b"INFO");
        wav_hostile.extend_from_slice(b"INAM");
        wav_hostile.extend_from_slice(&0xffff_fd00u32.to_le_bytes());
        assert!(decode(&wav_hostile).is_err());

        // Hostile FLAC VorbisComment (4 GiB comment_length), Picture (4 GiB data_len),
        // and Application block with length 0 (would underflow `block_len - 4`).
        let mut bad_vc = Vec::new();
        bad_vc.extend_from_slice(&0u32.to_le_bytes()); // vendor len
        bad_vc.extend_from_slice(&1u32.to_le_bytes()); // 1 comment
        bad_vc.extend_from_slice(&u32::MAX.to_le_bytes()); // 4 GiB comment length
        let mut bad_pic = vec![0u8; 32];
        bad_pic[4..8].copy_from_slice(&u32::MAX.to_be_bytes()); // 4 GiB media_type_len
        let flac_with_hostile_meta =
            build_flac(2, true, &[(2, &[]), (4, &bad_vc), (6, &bad_pic)], 300);
        // Untrusted metadata blocks are neutralized to Padding; audio still decodes safely.
        assert_eq!(decode(&flac_with_hostile_meta).unwrap(), vec![300i16; 512]);

        // Hostile Ogg Vorbis mid-stream comment packet declaring 4 GiB comment_length.
        let mut mid_comment = b"\x03vorbis".to_vec();
        mid_comment.extend_from_slice(&bad_vc);
        let mut ogg_mid = build_ogg_page(0x02, 0, 9, 0, &[&vorbis_ident_packet(TARGET_RATE)]);
        ogg_mid.extend_from_slice(&build_ogg_page(
            0x00,
            0,
            9,
            1,
            &[&vorbis_empty_comment_packet(), &vorbis_valid_setup_packet()],
        ));
        ogg_mid.extend_from_slice(&build_ogg_page(
            0x04,
            256,
            9,
            2,
            &[&[0x00], &mid_comment, &[0x00]],
        ));
        assert!(decode(&ogg_mid).is_err());

        // Hostile Ogg Opus OpusTags declaring 4 GiB comment_length must be rejected without OOM.
        let mut opus_head = b"OpusHead".to_vec();
        opus_head.extend_from_slice(&[1, 1, 0x38, 0x01, 0x80, 0xbb, 0, 0, 0, 0, 0]);
        let mut bad_opus_tags = b"OpusTags".to_vec();
        bad_opus_tags.extend_from_slice(&bad_vc);
        let mut opus_hostile = build_ogg_page(0x02, 0, 11, 0, &[&opus_head]);
        opus_hostile.extend_from_slice(&build_ogg_page(0x00, 0, 11, 1, &[&bad_opus_tags]));
        opus_hostile.extend_from_slice(&build_ogg_page(0x04, 960, 11, 2, &[&[0xf8, 0xff, 0xfe]]));
        assert!(decode(&opus_hostile).is_err());

        // Host remains healthy afterwards.
        let wav = encode_wav(pcm16_spec(1, TARGET_RATE), &[250i16; 64]);
        assert_eq!(decode(&wav).unwrap(), vec![250i16; 64]);
    }

    #[test]
    fn decodes_valid_files_with_large_tags() {
        // 1. WAV with a 512 KiB LIST/INFO tag before `data`.
        let samples: Vec<i16> = (0..512).map(|i| (i * 19 - 4_000) as i16).collect();
        let plain_wav = encode_wav(pcm16_spec(1, TARGET_RATE), &samples);
        let mut info_body = b"INFOINAM".to_vec();
        let text_len = 512 * 1024usize;
        info_body.extend_from_slice(&(text_len as u32).to_le_bytes());
        info_body.resize(info_body.len() + text_len, b'A');
        let mut tagged_wav = Vec::new();
        let riff_payload = (plain_wav.len() - 8) + 8 + info_body.len();
        tagged_wav.extend_from_slice(b"RIFF");
        tagged_wav.extend_from_slice(&(riff_payload as u32).to_le_bytes());
        tagged_wav.extend_from_slice(&plain_wav[8..36]); // WAVE + fmt
        tagged_wav.extend_from_slice(b"LIST");
        tagged_wav.extend_from_slice(&(info_body.len() as u32).to_le_bytes());
        tagged_wav.extend_from_slice(&info_body);
        tagged_wav.extend_from_slice(&plain_wav[36..]); // data
        assert_eq!(decode(&tagged_wav).unwrap(), samples);

        // 2. FLAC with large Padding, VorbisComment, and Picture blocks (both decode and reference).
        let flac_blocks = 200; // 200 * 256 = 51_200 samples = 3.2 s at 16 kHz.
        let big_pad = vec![0u8; 256 * 1024];
        let mut big_vc = Vec::new();
        big_vc.extend_from_slice(&6u32.to_le_bytes());
        big_vc.extend_from_slice(b"boubou");
        big_vc.extend_from_slice(&1u32.to_le_bytes());
        let comment = format!("COMMENT={}", "x".repeat(256 * 1024));
        big_vc.extend_from_slice(&(comment.len() as u32).to_le_bytes());
        big_vc.extend_from_slice(comment.as_bytes());
        let mut big_pic = vec![0u8; 32 + 256 * 1024];
        big_pic[28..32].copy_from_slice(&((256 * 1024) as u32).to_be_bytes());
        let plain_flac = build_flac(flac_blocks, true, &[], 420);
        let tagged_flac = build_flac(
            flac_blocks,
            true,
            &[(1, &big_pad), (4, &big_vc), (6, &big_pic)],
            420,
        );
        let expected_flac = decode(&plain_flac).unwrap();
        assert_eq!(decode(&tagged_flac).unwrap(), expected_flac);
        assert_eq!(
            decode_file::<TARGET_RATE>(&tagged_flac, true).unwrap(),
            expected_flac
        );

        // 3. MP3 with a 512 KiB ID3v2.3 tag, trailing APEv2 tag, and trailing ID3v1 tag.
        let plain_mp3 = build_mp3(120, true); // ~3.13 s at 44.1 kHz
        let id3_body_len = 512 * 1024;
        let mut tagged_mp3 = b"ID3\x03\x00\x00".to_vec();
        tagged_mp3.extend_from_slice(&encode_syncsafe_u28(id3_body_len));
        tagged_mp3.extend_from_slice(b"COMM");
        tagged_mp3.extend_from_slice(&((id3_body_len - 10) as u32).to_be_bytes());
        tagged_mp3.extend_from_slice(&[0, 0]);
        tagged_mp3.resize(10 + id3_body_len, b'B');
        tagged_mp3.extend_from_slice(&plain_mp3);
        // Append APEv2 footer-only tag (64 bytes total) + 128-byte ID3v1 tag.
        let mut ape = vec![0u8; 32];
        ape.extend_from_slice(b"APETAGEX");
        ape.extend_from_slice(&2000u32.to_le_bytes());
        ape.extend_from_slice(&64u32.to_le_bytes());
        ape.extend_from_slice(&[0; 16]);
        tagged_mp3.extend_from_slice(&ape);
        let mut id3v1 = vec![0u8; 128];
        id3v1[..3].copy_from_slice(b"TAG");
        tagged_mp3.extend_from_slice(&id3v1);
        let expected_mp3 = decode(&plain_mp3).unwrap();
        assert_eq!(decode(&tagged_mp3).unwrap(), expected_mp3);
        assert_eq!(
            decode_file::<TARGET_RATE>(&tagged_mp3, true).unwrap(),
            decode_file::<TARGET_RATE>(&plain_mp3, true).unwrap()
        );

        // 4. Ogg Vorbis with a 200 KiB multi-page VorbisComment packet.
        let mut big_vorbis_comment = b"\x03vorbis".to_vec();
        big_vorbis_comment.extend_from_slice(&6u32.to_le_bytes());
        big_vorbis_comment.extend_from_slice(b"boubou");
        big_vorbis_comment.extend_from_slice(&1u32.to_le_bytes());
        let big_entry = format!("ARTIST={}", "y".repeat(200 * 1024));
        big_vorbis_comment.extend_from_slice(&(big_entry.len() as u32).to_le_bytes());
        big_vorbis_comment.extend_from_slice(big_entry.as_bytes());
        big_vorbis_comment.push(1);
        // 401 packets -> 400 * 128 = 51_200 samples = 3.2 s at 16 kHz across 2 audio pages.
        let plain_vorbis = build_valid_vorbis_ogg(
            TARGET_RATE,
            &vorbis_empty_comment_packet(),
            &[(201, 200 * 128), (200, 400 * 128)],
        );
        let tagged_vorbis = build_valid_vorbis_ogg(
            TARGET_RATE,
            &big_vorbis_comment,
            &[(201, 200 * 128), (200, 400 * 128)],
        );
        let expected_vorbis = decode(&plain_vorbis).unwrap();
        assert_eq!(expected_vorbis.len(), 400 * 128);
        assert_eq!(decode(&tagged_vorbis).unwrap(), expected_vorbis);
        assert_eq!(
            decode_file::<TARGET_RATE>(&tagged_vorbis, true).unwrap(),
            decode_file::<TARGET_RATE>(&plain_vorbis, true).unwrap()
        );

        // 5. Ogg Opus with a 200 KiB multi-page OpusTags packet.
        use opus_pure::{OggOpusWriter, OpusHead, OpusTags};
        let mut opus_tags = OpusTags::new();
        opus_tags.push("COMMENT", &"z".repeat(200 * 1024)).unwrap();
        let make_opus = |tags: Option<OpusTags>| {
            let mut writer = match tags {
                Some(t) => {
                    OggOpusWriter::with_tags(Vec::new(), OpusHead::new(1, 48_000).unwrap(), t)
                        .unwrap()
                }
                None => OggOpusWriter::new(Vec::new(), OpusHead::new(1, 48_000).unwrap()).unwrap(),
            };
            let silence = [0xf8, 0xff, 0xfe];
            for _ in 0..160 {
                writer.write_packet(&silence).unwrap();
            }
            writer.finish().unwrap()
        };
        let plain_opus = make_opus(None);
        let tagged_opus = make_opus(Some(opus_tags));
        assert_eq!(decode(&tagged_opus).unwrap(), decode(&plain_opus).unwrap());
        assert_eq!(
            decode_file::<TARGET_RATE>(&tagged_opus, true).unwrap(),
            decode_file::<TARGET_RATE>(&plain_opus, true).unwrap()
        );
    }

    #[test]
    fn enforces_ogg_vorbis_completeness_while_allowing_trimmed_final_granule() {
        // Multi-page Vorbis with a trimmed final granulepos (51_100 < 51_200 decoded frames).
        let trimmed = build_valid_vorbis_ogg(
            TARGET_RATE,
            &vorbis_empty_comment_packet(),
            &[(201, 200 * 128), (200, 400 * 128 - 100)],
        );
        assert_eq!(decode(&trimmed).unwrap().len(), 400 * 128);
        assert_eq!(
            decode_file::<TARGET_RATE>(&trimmed, true).unwrap().len(),
            400 * 128 - 100
        );

        // Single-page Vorbis with trimmed granulepos.
        let single_page = build_valid_vorbis_ogg(
            TARGET_RATE,
            &vorbis_empty_comment_packet(),
            &[(21, 20 * 128 - 50)],
        );
        assert_eq!(decode(&single_page).unwrap().len(), 20 * 128);

        // Bad CRC on the final page must be rejected (Symphonia's OggReader would otherwise skip it).
        let mut bad_crc = trimmed.clone();
        *bad_crc.last_mut().unwrap() ^= 0x02;
        assert!(decode(&bad_crc).is_err());
        assert!(decode_file::<TARGET_RATE>(&bad_crc, true).is_err());

        // Bad CRC on a middle audio page must also be rejected.
        let first_audio_page_offset = trimmed
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == b"OggS")
            .nth(3)
            .unwrap()
            .0;
        let mut bad_mid_crc = trimmed.clone();
        bad_mid_crc[first_audio_page_offset + 28] ^= 0x02;
        assert!(decode(&bad_mid_crc).is_err());

        // Truncated before EOS (drop final page).
        let last_page_offset = trimmed
            .windows(4)
            .enumerate()
            .rfind(|(_, w)| *w == b"OggS")
            .unwrap()
            .0;
        assert!(decode(&trimmed[..last_page_offset]).is_err());

        // EOS flag cleared on last page (with recomputed CRC) must still be rejected.
        let mut no_eos = trimmed.clone();
        no_eos[last_page_offset + 5] &= !0x04;
        let crc = ogg_page_crc(&no_eos[last_page_offset..]);
        no_eos[last_page_offset + 22..last_page_offset + 26].copy_from_slice(&crc.to_le_bytes());
        assert!(decode(&no_eos).is_err());

        // Sequence number gap (missing page) must be rejected.
        let mut seq_gap = trimmed.clone();
        let next_seq = u32::from_le_bytes(
            seq_gap[last_page_offset + 18..last_page_offset + 22]
                .try_into()
                .unwrap(),
        ) + 1;
        seq_gap[last_page_offset + 18..last_page_offset + 22]
            .copy_from_slice(&next_seq.to_le_bytes());
        let crc = ogg_page_crc(&seq_gap[last_page_offset..]);
        seq_gap[last_page_offset + 22..last_page_offset + 26].copy_from_slice(&crc.to_le_bytes());
        assert!(decode(&seq_gap).is_err());

        // Trailing garbage after EOS must be rejected.
        let mut trailing = trimmed.clone();
        trailing.extend_from_slice(b"junk");
        assert!(decode(&trailing).is_err());
    }

    #[test]
    fn enforces_mp3_and_flac_completeness_in_transcription_and_reference() {
        // MP3 without Xing/Info header: valid decodes, truncated last frame & mid-stream gap fail.
        let raw_mp3 = build_mp3(120, false);
        assert!(decode(&raw_mp3).is_ok());
        assert!(decode_file::<TARGET_RATE>(&raw_mp3, true).is_ok());
        assert!(decode(&raw_mp3[..raw_mp3.len() - 1]).is_err());
        assert!(decode(&raw_mp3[..raw_mp3.len() - 100]).is_err());
        assert!(decode_file::<TARGET_RATE>(&raw_mp3[..raw_mp3.len() - 1], true).is_err());

        let mut gapped_mp3 = raw_mp3[..417 * 10].to_vec();
        gapped_mp3.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        gapped_mp3.extend_from_slice(&raw_mp3[417 * 10..]);
        assert!(decode(&gapped_mp3).is_err());

        // MP3 with Info header: whole-frame boundary truncation is also caught.
        let info_mp3 = build_mp3(120, true);
        assert!(decode(&info_mp3).is_ok());
        assert!(decode(&info_mp3[..info_mp3.len() - 417]).is_err());
        assert!(decode_file::<TARGET_RATE>(&info_mp3[..info_mp3.len() - 417], true).is_err());

        // Corrupted/truncated leading MP3 frame before valid frames must be rejected
        // (MpaReader would otherwise resync and drop the leading frame).
        let mut corrupted_head_mp3 = vec![0xff, 0xfb, 0x90, 0xc4, 0xde, 0xad, 0xbe, 0xef];
        corrupted_head_mp3.extend_from_slice(&raw_mp3);
        assert!(decode(&corrupted_head_mp3).is_err());
        assert!(decode_file::<TARGET_RATE>(&corrupted_head_mp3, true).is_err());

        // Valid VBRI-prefixed MP3 succeeds and catches whole-frame truncation.
        let mut vbri_frame = vec![0u8; 417];
        vbri_frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0xc4]);
        vbri_frame[36..40].copy_from_slice(b"VBRI");
        vbri_frame[40..42].copy_from_slice(&1u16.to_be_bytes()); // version 1
        vbri_frame[46..50].copy_from_slice(&((120 * 417) as u32).to_be_bytes());
        vbri_frame[50..54].copy_from_slice(&120u32.to_be_bytes());
        let mut vbri_mp3 = vbri_frame;
        vbri_mp3.extend_from_slice(&raw_mp3);
        assert!(decode(&vbri_mp3).is_ok());
        assert!(decode_file::<TARGET_RATE>(&vbri_mp3, true).is_ok());
        assert!(decode(&vbri_mp3[..vbri_mp3.len() - 417]).is_err());

        // Bogus 32-byte APETAGEX footer with size == 0 must be rejected.
        let mut bad_ape = raw_mp3.clone();
        let mut footer = vec![0u8; 32];
        footer[..8].copy_from_slice(b"APETAGEX");
        footer[8..12].copy_from_slice(&2000u32.to_le_bytes());
        footer[12..16].copy_from_slice(&0u32.to_le_bytes());
        bad_ape.extend_from_slice(&footer);
        assert!(decode(&bad_ape).is_err());

        // Native FLAC with unknown total_samples (0) and unset MD5:
        // valid decodes, truncated last frame and missing middle frame are both rejected.
        let unknown_len_flac = build_flac(4, false, &[], 333);
        assert_eq!(decode(&unknown_len_flac).unwrap(), vec![333i16; 4 * 256]);
        assert!(decode(&unknown_len_flac[..unknown_len_flac.len() - 1]).is_err());

        // Remove the second FLAC frame (frame 1) so packet timestamps jump from 0 to 512.
        let frame_len = (unknown_len_flac.len() - 42) / 4;
        let mut missing_mid_flac = unknown_len_flac[..42 + frame_len].to_vec();
        missing_mid_flac.extend_from_slice(&unknown_len_flac[42 + frame_len * 2..]);
        assert!(decode(&missing_mid_flac).is_err());
    }

    #[test]
    fn enforces_ogg_flac_metadata_bounds_and_post_header_audio_packets() {
        // Build Ogg FLAC from our native FLAC builder (StreamInfo + audio frames).
        let native = build_flac(4, false, &[], 515);
        let stream_info = &native[8..42];
        let frame_len = (native.len() - 42) / 4;
        let frames: Vec<&[u8]> = (0..4)
            .map(|i| &native[42 + i * frame_len..42 + (i + 1) * frame_len])
            .collect();

        let make_ogg_flac = |meta_packets: &[Vec<u8>], audio_packets: &[&[u8]]| {
            let mut ident = Vec::with_capacity(51);
            ident.push(0x7f);
            ident.extend_from_slice(b"FLAC");
            ident.extend_from_slice(&[1, 0]); // mapping 1.0
            ident.extend_from_slice(&(meta_packets.len() as u16).to_be_bytes());
            ident.extend_from_slice(b"fLaC");
            ident.push(if meta_packets.is_empty() { 0x80 } else { 0x00 });
            ident.extend_from_slice(&34u32.to_be_bytes()[1..]);
            ident.extend_from_slice(stream_info);
            assert_eq!(ident.len(), 51);

            let mut ogg = build_ogg_page(0x02, 0, 17, 0, &[&ident]);
            let mut seq = 1u32;
            for pkt in meta_packets {
                let mut rem = pkt.as_slice();
                let mut continued = false;
                loop {
                    let mut segs = Vec::new();
                    let mut payload = Vec::new();
                    while segs.len() < 255 {
                        if rem.len() >= 255 {
                            segs.push(255);
                            payload.extend_from_slice(&rem[..255]);
                            rem = &rem[255..];
                        } else {
                            segs.push(rem.len() as u8);
                            payload.extend_from_slice(rem);
                            rem = &[];
                            break;
                        }
                    }
                    let finished = segs.last().copied() != Some(255);
                    let flags = if continued { 0x01 } else { 0x00 };
                    let granule = if finished { 0 } else { u64::MAX };
                    ogg.extend_from_slice(&build_ogg_page_raw(
                        flags, granule, 17, seq, &segs, &payload,
                    ));
                    seq += 1;
                    if finished {
                        break;
                    }
                    continued = true;
                }
            }
            ogg.extend_from_slice(&build_ogg_page(0x04, 4 * 256, 17, seq, audio_packets));
            ogg
        };

        // 1. Valid Ogg FLAC with a large VorbisComment metadata block (100 KiB) decodes cleanly.
        let mut big_vc_body = Vec::new();
        big_vc_body.extend_from_slice(&6u32.to_le_bytes());
        big_vc_body.extend_from_slice(b"boubou");
        big_vc_body.extend_from_slice(&1u32.to_le_bytes());
        let entry = format!("COMMENT={}", "q".repeat(100 * 1024));
        big_vc_body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        big_vc_body.extend_from_slice(entry.as_bytes());
        let mut big_vc_pkt = vec![0x84]; // is_last | VorbisComment
        big_vc_pkt.extend_from_slice(&(big_vc_body.len() as u32).to_be_bytes()[1..]);
        big_vc_pkt.extend_from_slice(&big_vc_body);
        let valid_ogg_flac = make_ogg_flac(&[big_vc_pkt], &frames);
        assert_eq!(decode(&valid_ogg_flac).unwrap(), vec![515i16; 4 * 256]);

        // 2. Hostile Ogg FLAC VorbisComment declaring 4 GiB comment_length is neutralized cleanly.
        let mut hostile_vc_pkt = vec![0x84, 0, 0, 12];
        hostile_vc_pkt.extend_from_slice(&0u32.to_le_bytes());
        hostile_vc_pkt.extend_from_slice(&1u32.to_le_bytes());
        hostile_vc_pkt.extend_from_slice(&u32::MAX.to_le_bytes());
        let neutralized = make_ogg_flac(&[hostile_vc_pkt], &frames);
        assert_eq!(decode(&neutralized).unwrap(), vec![515i16; 4 * 256]);

        // 3. Post-header non-0xff packets (corrupted audio or spoofed metadata) must be rejected.
        let mut bogus_meta = vec![0x04, 0, 0, 4];
        bogus_meta.extend_from_slice(&[0; 4]);
        let bad_post_meta = make_ogg_flac(&[], &[frames[0], &bogus_meta, frames[1]]);
        assert!(decode(&bad_post_meta).is_err());

        let bad_post_zero = make_ogg_flac(&[], &[frames[0], &[0x00, 0x01, 0x02], frames[1]]);
        assert!(decode(&bad_post_zero).is_err());

        // 4. Invalid metadata block length mismatch before audio must be rejected.
        let bad_meta_len = make_ogg_flac(&[vec![0x84, 0, 0, 99, 0, 0, 0, 0]], &frames);
        assert!(decode(&bad_meta_len).is_err());
    }
}

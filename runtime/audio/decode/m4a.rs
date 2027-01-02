//! Validate box and sample table lengths before Symphonia 0.5 allocates from
//! them. Its MP4 reader exposes media time but does not apply playback edits.
use anyhow::{Context, Result, bail, ensure};
use symphonia::core::{
    formats::{FormatOptions, FormatReader},
    io::{BufReader, FiniteStream, MediaSourceStream, ReadBytes},
};
use symphonia_format_isomp4::IsoMp4Reader;

// HE-AAC can advertise AAC-LC in the first five bits and signal SBR in a
// backward-compatible sync extension just after the two-byte LC config.
pub(super) fn aac_lc(config: &[u8]) -> bool {
    matches!(config, [first, _, ..] if first >> 3 == 2)
        && !matches!(config.get(2..5), Some([0x56, 0xe5, flags]) if flags & 0x80 != 0)
}

#[derive(Default)]
pub(super) struct Timing {
    timescale: u32,
    edit: Option<(u64, u64)>,
    default_duration: u32,
    initial_frames: u64,
    fragment_frames: u64,
}

impl Timing {
    pub(super) fn open(file: &[u8], stream: MediaSourceStream) -> Result<(Self, IsoMp4Reader)> {
        let mut timing = Self::default();
        timing.check(file, b"root", 0)?;
        Ok((
            timing,
            IsoMp4Reader::try_new(stream, &FormatOptions::default())?,
        ))
    }

    fn check(&mut self, data: &[u8], parent: &[u8; 4], depth: u8) -> Result<()> {
        ensure!(depth <= 10, "Invalid MP4 nesting");
        let mut boxes = BufReader::new(data);
        let mut duration = self.default_duration;
        while boxes.bytes_available() > 0 {
            let size = boxes.read_be_u32()?;
            let kind = boxes.read_quad_bytes()?;
            let len = match size {
                0 => {
                    // ISO BMFF only allows an implicit EOF-bounded box at the top level,
                    // and symphonia-format-isomp4 sets data_len = 0 for size == 0 boxes.
                    ensure!(
                        parent == b"root" && &kind == b"mdat",
                        "Unsupported MP4 box size"
                    );
                    Some(boxes.bytes_available())
                }
                1 => boxes.read_be_u64()?.checked_sub(16),
                n => u64::from(n).checked_sub(8),
            }
            .context("Short MP4 box")?;
            ensure!(len <= boxes.bytes_available(), "Truncated MP4 box");
            let payload = boxes.read_buf_bytes_ref(len as usize)?;
            let mut body = BufReader::new(payload);
            match &kind {
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"udta" | b"ilst"
                | b"moof" | b"mvex" | b"traf" | b"wave" => (),
                _ if parent == b"ilst" => (),
                // The movie may also carry QuickTime metadata without version flags.
                b"meta" if matches!(parent, b"root" | b"udta") => body.ignore_bytes(4)?,
                b"hdlr" => {
                    ensure!(body.bytes_available() >= 24, "Short MP4 handler box");
                    continue;
                }
                b"data" => {
                    ensure!(body.bytes_available() >= 8, "Short MP4 metadata box");
                    continue;
                }
                b"mean" | b"name" => {
                    ensure!(body.bytes_available() >= 4, "Short MP4 metadata box");
                    continue;
                }
                b"stsd" => {
                    self.check_stsd(body, depth)?;
                    continue;
                }
                b"esds" => {
                    check_esds(body)?;
                    continue;
                }
                b"stsz" => {
                    body.ignore_bytes(4)?;
                    let fixed = body.read_be_u32()?;
                    let count = body.read_be_u32()?;
                    // Do not allocate a packet larger than the upload itself.
                    for _ in 0..if fixed == 0 { count } else { 1 } {
                        let size = if fixed == 0 {
                            body.read_be_u32()?
                        } else {
                            fixed
                        };
                        ensure!(size != 0, "Missing AAC sample");
                        check_size(size)?;
                    }
                    continue;
                }
                b"stts" => {
                    body.ignore_bytes(4)?;
                    for _ in 0..body.read_be_u32()? {
                        let count = u64::from(body.read_be_u32()?);
                        let duration = u64::from(body.read_be_u32()?);
                        self.initial_frames = self.initial_frames.saturating_add(count * duration);
                        ensure!(self.initial_frames <= MAX_FRAMES, "Long AAC recording");
                    }
                    continue;
                }
                b"stco" | b"co64" | b"stsc" => {
                    body.ignore_bytes(4)?;
                    let n = u64::from(body.read_be_u32()?);
                    let width = match &kind {
                        b"stsc" => 12,
                        b"co64" => 8,
                        _ => 4,
                    };
                    ensure!(
                        n * width <= body.bytes_available(),
                        "Short MP4 sample table"
                    );
                    continue;
                }
                b"mvhd" => {
                    let version = body.read_be_u32()? >> 24;
                    body.ignore_bytes(if version == 1 { 16 } else { 8 })?;
                    self.timescale = body.read_be_u32()?;
                    continue;
                }
                b"elst" => {
                    let version = body.read_be_u32()? >> 24;
                    ensure!(
                        body.read_be_u32()? == 1 && self.edit.is_none(),
                        "Unsupported AAC edits"
                    );
                    self.edit = Some(match version {
                        0 => (body.read_be_u32()?.into(), body.read_be_u32()?.into()),
                        1 => (body.read_be_u64()?, body.read_be_u64()?),
                        _ => bail!("Unsupported AAC edit"),
                    });
                    ensure!(
                        body.read_be_u32()? == 1 << 16 && body.bytes_available() == 0,
                        "Invalid AAC edit"
                    );
                    continue;
                }
                // A fragmented recording stores duration and size in the runs.
                // Each run can override its track and fragment defaults.
                b"trex" => {
                    body.ignore_bytes(12)?;
                    self.default_duration = body.read_be_u32()?;
                    check_size(body.read_be_u32()?)?;
                    continue;
                }
                b"tfhd" => {
                    let flags = body.read_be_u32()?;
                    // Track ID, optional base data offset and sample description index.
                    body.ignore_bytes(4)?;
                    if flags & 1 != 0 {
                        body.ignore_bytes(8)?;
                    }
                    if flags & 2 != 0 {
                        body.ignore_bytes(4)?;
                    }
                    if flags & 8 != 0 {
                        duration = body.read_be_u32()?;
                    }
                    if flags & 16 != 0 {
                        check_size(body.read_be_u32()?)?;
                    }
                    continue;
                }
                b"trun" => {
                    self.fragment_frames += run_frames(body, duration)?;
                    ensure!(self.fragment_frames <= MAX_FRAMES, "Long AAC recording");
                    continue;
                }
                _ => continue,
            }
            self.check(body.read_buf_bytes_available_ref(), &kind, depth + 1)?;
        }
        Ok(())
    }

    fn check_stsd(&mut self, mut body: BufReader<'_>, depth: u8) -> Result<()> {
        body.ignore_bytes(4)?;
        let count = body.read_be_u32()?;
        ensure!(count == 1, "Unsupported MP4 sample descriptions");
        let entry_size = body.read_be_u32()?;
        let entry_kind = body.read_quad_bytes()?;
        let entry_len = match entry_size {
            0 => bail!("Unsupported MP4 box size"),
            1 => body.read_be_u64()?.checked_sub(16),
            n => u64::from(n).checked_sub(8),
        }
        .context("Short MP4 sample entry")?;
        ensure!(
            entry_len <= body.bytes_available(),
            "Truncated MP4 sample entry"
        );
        let entry_payload = body.read_buf_bytes_ref(entry_len as usize)?;
        if matches!(
            &entry_kind,
            b"mp4a"
                | b"alac"
                | b"fLaC"
                | b"Opus"
                | b".mp3"
                | b"lpcm"
                | b"wave"
                | b"alaw"
                | b"ulaw"
                | b"raw "
                | b"sowt"
                | b"twos"
                | b"in24"
                | b"in32"
                | b"fl32"
                | b"fl64"
        ) {
            let mut entry = BufReader::new(entry_payload);
            // 6 reserved + 2 data reference index, then 2-byte sample entry version.
            entry.ignore_bytes(8)?;
            let version = entry.read_be_u16()?;
            let version_tail = match version {
                0 => 18,
                1 => 34,
                2 => 54,
                _ => bail!("Unsupported MP4 sample entry version"),
            };
            entry.ignore_bytes(version_tail)?;
            self.check(entry.read_buf_bytes_available_ref(), &entry_kind, depth + 1)?;
        }
        Ok(())
    }

    pub(super) fn frames(&self, declared: u64) -> Result<u64> {
        // A fragmented track header can describe just the initial samples,
        // the finalized track, or an unknown duration. Count each packet once.
        let total = self.initial_frames + self.fragment_frames;
        ensure!(
            declared == total
                || (self.fragment_frames > 0
                    && (declared == self.initial_frames || matches!(declared, 0 | u64::MAX))),
            "Inconsistent AAC duration"
        );
        Ok(total)
    }

    pub(super) fn trim(self, format: &mut dyn FormatReader, frames: u64) -> Result<(u64, u64)> {
        // Explicit edits select the audio to play. Apple encoders can instead
        // signal priming and remainder for the entire original recording.
        if self.edit.is_none()
            && let Some(tag) = format.metadata().skip_to_latest().and_then(|m| {
                m.tags()
                    .iter()
                    .find(|t| t.key == "com.apple.iTunes:iTunSMPB")
            })
        {
            let text = tag.value.to_string();
            let mut fields = text.split_ascii_whitespace().skip(1);
            let mut next = || -> Result<u64> {
                Ok(u64::from_str_radix(
                    fields.next().context("Missing AAC timing")?,
                    16,
                )?)
            };
            let (start, pad, length) = (next()?, next()?, next()?);
            let tail = frames
                .checked_sub(start)
                .and_then(|n| n.checked_sub(length))
                .context("Invalid AAC timing")?;
            ensure!(tail == 0 || tail == pad, "Invalid AAC padding");
            return Ok((start, tail));
        }
        let Some((duration, start)) = self.edit else {
            return Ok((0, 0));
        };
        if duration == 0 && self.fragment_frames != 0 {
            return Ok((start, 0));
        }
        let rate = u64::from(
            format.tracks()[0]
                .codec_params
                .time_base
                .context("Missing AAC time base")?
                .denom,
        );
        let scale = u64::from(self.timescale);
        let length = duration
            .checked_mul(rate)
            .and_then(|n| n.checked_div(scale))
            .context("Invalid AAC edit duration")?;
        let available = frames.checked_sub(start).context("Invalid AAC start")?;
        // Movie time may round up by one tick relative to the audio clock.
        ensure!(
            length <= available.saturating_add(rate.div_ceil(scale)),
            "Truncated AAC edit"
        );
        Ok((start, available.saturating_sub(length)))
    }
}

const MAX_FRAMES: u64 =
    super::MAX_REFERENCE_SECONDS * super::MAX_RATE as u64 + super::MAX_TRIM_FRAMES;

fn run_frames(mut body: BufReader<'_>, duration: u32) -> Result<u64> {
    let flags = body.read_be_u32()?;
    let count = body.read_be_u32()?;
    // AAC-LC produces 1024 frames per packet except for the final one.
    ensure!(
        u64::from(count) <= MAX_FRAMES.div_ceil(1024),
        "Long AAC run"
    );
    // Optional data offset and first sample flags.
    body.ignore_bytes(4 * u64::from((flags & 5).count_ones()))?;
    let mut total = 0;
    for _ in 0..count {
        let frames = if flags & 0x100 != 0 {
            body.read_be_u32()?
        } else {
            duration
        };
        ensure!((1..=1024).contains(&frames), "Invalid AAC frame count");
        total += u64::from(frames);
        if flags & 0x200 != 0 {
            check_size(body.read_be_u32()?)?;
        }
        // Optional sample flags and composition time offset.
        body.ignore_bytes(4 * u64::from((flags & 0xc00).count_ones()))?;
    }
    Ok(total)
}

fn check_size(size: u32) -> Result<()> {
    ensure!(
        size as usize <= crate::audio::MAX_INPUT_BYTES,
        "Oversized AAC sample"
    );
    Ok(())
}

fn read_descriptor_header(reader: &mut BufReader<'_>) -> Result<(u8, u32)> {
    let tag = reader.read_u8()?;
    let mut size = 0u32;
    for _ in 0..4 {
        let val = reader.read_u8()?;
        size = (size << 7) | u32::from(val & 0x7f);
        if val & 0x80 == 0 {
            break;
        }
    }
    Ok((tag, size))
}

// Validate ESDS descriptor lengths before Symphonia parses them: its ESDS
// reader subtracts fixed descriptor headers without bounds checks and allocates
// DecoderSpecificInfo directly from the untrusted 28-bit descriptor length.
fn check_esds(mut body: BufReader<'_>) -> Result<()> {
    const MIN_DESCRIPTOR_SIZE: u64 = 2;
    const ES_DESCRIPTOR: u8 = 0x03;
    const DECODER_CONFIG_DESCRIPTOR: u8 = 0x04;
    const DECODER_SPECIFIC_DESCRIPTOR: u8 = 0x05;
    const SL_CONFIG_DESCRIPTOR: u8 = 0x06;
    const MAX_DECODER_SPECIFIC_INFO: u32 = 1024;

    body.ignore_bytes(4)?;
    let mut saw_es = false;
    while body.bytes_available() > MIN_DESCRIPTOR_SIZE {
        let (tag, desc_len) = read_descriptor_header(&mut body)?;
        ensure!(
            u64::from(desc_len) <= body.bytes_available(),
            "Truncated MP4 ESDS descriptor"
        );
        let desc_bytes = body.read_buf_bytes_ref(desc_len as usize)?;
        if tag != ES_DESCRIPTOR {
            continue;
        }
        saw_es = true;
        ensure!(desc_len >= 3, "Short MP4 ES descriptor");
        let es_flags = desc_bytes[2];
        // Symphonia's ESDescriptor reader consumes optional flag fields without
        // subtracting their lengths from its scoped window.
        ensure!(es_flags & 0xe0 == 0, "Unsupported MP4 ES descriptor flags");
        let mut es = BufReader::new(&desc_bytes[3..]);
        while es.bytes_available() > MIN_DESCRIPTOR_SIZE {
            let (sub_tag, sub_len) = read_descriptor_header(&mut es)?;
            ensure!(
                u64::from(sub_len) <= es.bytes_available(),
                "Truncated MP4 ES sub-descriptor"
            );
            let sub_bytes = es.read_buf_bytes_ref(sub_len as usize)?;
            if sub_tag == SL_CONFIG_DESCRIPTOR {
                // Symphonia's SLDescriptor reader ignores `_len` and always reads
                // exactly one byte, so any other length desynchronizes the stream.
                ensure!(sub_len == 1, "Invalid MP4 SL config descriptor");
                continue;
            }
            if sub_tag != DECODER_CONFIG_DESCRIPTOR {
                continue;
            }
            ensure!(sub_len >= 13, "Short MP4 decoder config descriptor");
            let mut dc = BufReader::new(&sub_bytes[13..]);
            while dc.bytes_available() > MIN_DESCRIPTOR_SIZE {
                let (cfg_tag, cfg_len) = read_descriptor_header(&mut dc)?;
                ensure!(
                    u64::from(cfg_len) <= dc.bytes_available(),
                    "Truncated MP4 decoder specific info"
                );
                if cfg_tag == DECODER_SPECIFIC_DESCRIPTOR {
                    ensure!(
                        cfg_len <= MAX_DECODER_SPECIFIC_INFO,
                        "Oversized MP4 decoder specific info"
                    );
                }
                dc.ignore_bytes(u64::from(cfg_len))?;
            }
        }
    }
    ensure!(saw_es, "Missing MP4 ES descriptor");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_duration_counts_initial_audio_only_once() {
        let track = Timing {
            initial_frames: 1024,
            fragment_frames: 2560,
            ..Timing::default()
        };
        for declared in [0, u64::MAX, 1024, 3584] {
            assert_eq!(track.frames(declared).unwrap(), 3584);
        }
        assert!(track.frames(4096).is_err());
    }

    #[test]
    fn fragmented_audio_uses_run_durations_and_checks_each_sample() {
        let frames = |words: &[u32]| {
            let bytes: Vec<_> = words.iter().copied().flat_map(u32::to_be_bytes).collect();
            run_frames(BufReader::new(&bytes), 1024)
        };
        // Only packet sizes are present. Both packets use the fragment default.
        assert_eq!(frames(&[0x200, 2, 42, 30]).unwrap(), 2048);
        // Data offset, then a duration and size per packet. The last one is short.
        let run = [0x301, 2, 100, 1024, 42, 256, 30];
        assert_eq!(frames(&run).unwrap(), 1280);
        assert!(frames(&run[..6]).is_err());
        assert!(frames(&[0x200, 1, u32::MAX]).is_err());
    }

    #[test]
    fn rejects_short_hdlr_and_ilst_metadata_boxes() {
        let box_bytes = |kind: &[u8; 4], payload: &[u8]| {
            let mut out = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out
        };

        // hdlr shorter than 24 bytes would underflow `data_len - 24` in symphonia-format-isomp4.
        let short_hdlr = box_bytes(
            b"moov",
            &box_bytes(b"trak", &box_bytes(b"mdia", &box_bytes(b"hdlr", &[0; 16]))),
        );
        let mut timing = Timing::default();
        assert!(timing.check(&short_hdlr, b"root", 0).is_err());

        // ilst/data shorter than 8 bytes and mean/name shorter than 4 bytes would underflow.
        let wrap_ilst = |inner: Vec<u8>| {
            let mut meta = vec![0; 4];
            meta.extend_from_slice(&box_bytes(b"ilst", &box_bytes(b"----", &inner)));
            box_bytes(b"meta", &meta)
        };
        assert!(
            Timing::default()
                .check(&wrap_ilst(box_bytes(b"data", &[0; 4])), b"root", 0)
                .is_err()
        );
        assert!(
            Timing::default()
                .check(&wrap_ilst(box_bytes(b"mean", &[0; 2])), b"root", 0)
                .is_err()
        );
        assert!(
            Timing::default()
                .check(&wrap_ilst(box_bytes(b"name", &[0; 3])), b"root", 0)
                .is_err()
        );
        // Valid lengths pass.
        let mut valid_ilst = box_bytes(b"mean", &[0; 8]);
        valid_ilst.extend_from_slice(&box_bytes(b"name", &[0; 8]));
        valid_ilst.extend_from_slice(&box_bytes(b"data", &[0; 12]));
        assert!(
            Timing::default()
                .check(&wrap_ilst(valid_ilst), b"root", 0)
                .is_ok()
        );
    }

    #[test]
    fn rejects_zero_size_and_hostile_stsd_esds_boxes_end_to_end() {
        use std::io::Cursor;
        use symphonia::core::io::MediaSourceStreamOptions;

        let box_bytes = |kind: &[u8; 4], payload: &[u8]| {
            let mut out = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out
        };
        let zero_box = |kind: &[u8; 4], payload: &[u8]| {
            let mut out = 0u32.to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out
        };
        let ftyp = box_bytes(b"ftyp", b"M4A \x00\x00\x00\x00M4A isom");
        let check_end_to_end = |body: &[u8]| {
            let mut file = ftyp.clone();
            file.extend_from_slice(body);
            let mss = MediaSourceStream::new(
                Box::new(Cursor::new(file.clone())),
                MediaSourceStreamOptions::default(),
            );
            assert!(Timing::open(&file, mss).is_err());
            assert!(super::super::decode_file::<24_000>(&file, true).is_err());
        };

        // size == 0 on data, mean, name, meta, and hdlr must be rejected before IsoMp4Reader
        // sees data_len = 0 and underflows in release builds.
        let wrap_meta = |ilst_child: Vec<u8>| {
            let mut meta_payload = vec![0; 4];
            meta_payload.extend_from_slice(&box_bytes(b"ilst", &box_bytes(b"----", &ilst_child)));
            box_bytes(b"meta", &meta_payload)
        };
        check_end_to_end(&wrap_meta(zero_box(b"data", &[0; 8])));
        check_end_to_end(&wrap_meta(zero_box(b"mean", &[0; 8])));
        check_end_to_end(&wrap_meta(zero_box(b"name", &[0; 8])));
        check_end_to_end(&zero_box(b"meta", &[0; 16]));
        check_end_to_end(&box_bytes(
            b"moov",
            &box_bytes(b"trak", &box_bytes(b"mdia", &zero_box(b"hdlr", &[0; 24]))),
        ));

        // Wrap an stsd payload inside moov/trak/mdia/minf/stbl/stsd.
        let wrap_stsd = |stsd_payload: Vec<u8>| {
            box_bytes(
                b"moov",
                &box_bytes(
                    b"trak",
                    &box_bytes(
                        b"mdia",
                        &box_bytes(
                            b"minf",
                            &box_bytes(b"stbl", &box_bytes(b"stsd", &stsd_payload)),
                        ),
                    ),
                ),
            )
        };
        let make_stsd = |entry: Vec<u8>| {
            let mut p = vec![0; 4]; // version/flags
            p.extend_from_slice(&1u32.to_be_bytes()); // entry count = 1
            p.extend_from_slice(&entry);
            wrap_stsd(p)
        };

        // Short mp4a sample entries (v0 < 28, v1 < 44, v2 < 64) and size == 0 mp4a.
        check_end_to_end(&make_stsd(box_bytes(b"mp4a", &[0; 20])));
        let mut short_v1 = vec![0; 36];
        short_v1[8..10].copy_from_slice(&1u16.to_be_bytes());
        check_end_to_end(&make_stsd(box_bytes(b"mp4a", &short_v1)));
        let mut short_v2 = vec![0; 56];
        short_v2[8..10].copy_from_slice(&2u16.to_be_bytes());
        check_end_to_end(&make_stsd(box_bytes(b"mp4a", &short_v2)));
        check_end_to_end(&make_stsd(zero_box(b"mp4a", &[0; 32])));

        // Short esds (< 4) and size == 0 esds.
        let mp4a_with_child = |child: Vec<u8>| {
            let mut p = vec![0; 28];
            p.extend_from_slice(&child);
            make_stsd(box_bytes(b"mp4a", &p))
        };
        check_end_to_end(&mp4a_with_child(box_bytes(b"esds", &[0; 2])));
        check_end_to_end(&mp4a_with_child(zero_box(b"esds", &[0; 16])));

        // Tiny M4A whose esds DecoderSpecificInfo declares 256 MiB (0x0FFF_FFFF) via 4 bytes.
        let mut hostile_esds = vec![0; 4]; // FullBox version/flags
        // ES_Descriptor (tag 0x03, len = 25)
        hostile_esds.extend_from_slice(&[0x03, 25, 0x00, 0x01, 0x00]);
        // DecoderConfigDescriptor (tag 0x04, len = 19): 13 header bytes + 0x05 + 4-byte 256 MiB len
        hostile_esds.extend_from_slice(&[0x04, 19, 0x40, 0x15]);
        hostile_esds.extend_from_slice(&[0; 11]);
        hostile_esds.extend_from_slice(&[0x05, 0xff, 0xff, 0xff, 0x7f, 0x12]);
        // SLConfigDescriptor
        hostile_esds.extend_from_slice(&[0x06, 0x01, 0x02]);
        check_end_to_end(&mp4a_with_child(box_bytes(b"esds", &hostile_esds)));
        // Same hostile esds wrapped inside QuickTime wave atom.
        check_end_to_end(&mp4a_with_child(box_bytes(
            b"wave",
            &box_bytes(b"esds", &hostile_esds),
        )));

        // Short ES_Descriptor (< 3) and short DecoderConfigDescriptor (< 13).
        let mut short_es = vec![0; 4];
        short_es.extend_from_slice(&[0x03, 2, 0x00, 0x01]);
        check_end_to_end(&mp4a_with_child(box_bytes(b"esds", &short_es)));
        let mut short_dc = vec![0; 4];
        short_dc.extend_from_slice(&[0x03, 12, 0x00, 0x01, 0x00, 0x04, 7]);
        short_dc.extend_from_slice(&[0; 7]);
        check_end_to_end(&mp4a_with_child(box_bytes(b"esds", &short_dc)));

        // Smuggled 256 MiB DecoderSpecificInfo inside an oversized SL_CONFIG_DESCRIPTOR (0x06).
        let mut smuggled_256m = vec![0; 4];
        smuggled_256m.extend_from_slice(&[0x03, 29, 0x00, 0x01, 0x00, 0x06, 24, 0x02]);
        smuggled_256m.extend_from_slice(&[0x04, 19, 0x40, 0x15]);
        smuggled_256m.extend_from_slice(&[0; 11]);
        smuggled_256m.extend_from_slice(&[0x05, 0xff, 0xff, 0xff, 0x7f, 0x12, 0x00, 0x00]);
        check_end_to_end(&mp4a_with_child(box_bytes(b"esds", &smuggled_256m)));

        // Smuggled short DecoderConfigDescriptor (len = 0 -> underflow) inside 0x06.
        let mut smuggled_short_dc = vec![0; 4];
        smuggled_short_dc.extend_from_slice(&[0x03, 21, 0x00, 0x01, 0x00, 0x06, 16, 0x02, 0x04, 0]);
        smuggled_short_dc.extend_from_slice(&[0; 13]);
        check_end_to_end(&mp4a_with_child(box_bytes(b"esds", &smuggled_short_dc)));

        // Zero-length SL_CONFIG_DESCRIPTOR (0x06, len = 0) would desynchronize by 1 byte.
        let mut zero_sl = vec![0; 4];
        zero_sl.extend_from_slice(&[0x03, 8, 0x00, 0x01, 0x00, 0x06, 0, 0x02, 0x00, 0x00]);
        check_end_to_end(&mp4a_with_child(box_bytes(b"esds", &zero_sl)));

        // Valid mp4a + esds passes Timing::check.
        let mut valid_esds = vec![0; 4];
        valid_esds.extend_from_slice(&[
            0x03, 25, 0x00, 0x01, 0x00, // ES_Descriptor
            0x04, 17, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // DecoderConfigDescriptor
            0x05, 2, 0x12, 0x10, // DecoderSpecificInfo (2-byte AAC-LC config)
            0x06, 1, 0x02, // SLConfigDescriptor
        ]);
        let valid_mp4a = mp4a_with_child(box_bytes(b"esds", &valid_esds));
        assert!(Timing::default().check(&valid_mp4a, b"root", 0).is_ok());
    }
}

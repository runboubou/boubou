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
                0 => Some(boxes.bytes_available()),
                1 => boxes.read_be_u64()?.checked_sub(16),
                n => u64::from(n).checked_sub(8),
            }
            .context("Short MP4 box")?;
            ensure!(len <= boxes.bytes_available(), "Truncated MP4 box");
            let payload = boxes.read_buf_bytes_ref(len as usize)?;
            let mut body = BufReader::new(payload);
            match &kind {
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"udta" | b"ilst"
                | b"moof" | b"mvex" | b"traf" => (),
                _ if parent == b"ilst" => (),
                // The movie may also carry QuickTime metadata without version flags.
                b"meta" if matches!(parent, b"root" | b"udta") => body.ignore_bytes(4)?,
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
}

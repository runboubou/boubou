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
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"udta" | b"ilst" => (),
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
                        ensure!(
                            (1..=crate::audio::MAX_INPUT_BYTES).contains(&(size as usize)),
                            "Invalid AAC sample size"
                        );
                    }
                    continue;
                }
                b"stco" | b"co64" | b"stts" | b"stsc" => {
                    body.ignore_bytes(4)?;
                    let n = u64::from(body.read_be_u32()?);
                    let width = match &kind {
                        b"stsc" => 12,
                        b"co64" | b"stts" => 8,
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
                b"moof" | b"mvex" => bail!("Expected a complete M4A recording"),
                _ => continue,
            }
            self.check(body.read_buf_bytes_available_ref(), &kind, depth + 1)?;
        }
        Ok(())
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

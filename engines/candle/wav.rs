//! The gateway and the worker must decode the same reference samples.
use anyhow::{Context, Result, ensure};
use std::io::Read;

pub(super) fn reader(wav: &[u8]) -> Result<hound::WavReader<impl Read + '_>> {
    const INVALID: &str = "Invalid reference WAV";
    let mut rest = wav;
    ensure!(
        hound::read_wave_header(&mut rest)? == wav.len() as u64,
        INVALID
    );

    // Hound stops at data and skips unknown chunks without their RIFF padding.
    // Walk the complete container, then expose just fmt and data to the decoder.
    let mut format = None;
    let mut data = None;
    while !rest.is_empty() {
        let (kind, body) = rest.split_first_chunk::<4>().context(INVALID)?;
        let (size, body) = body.split_first_chunk::<4>().context(INVALID)?;
        let size = u32::from_le_bytes(*size) as usize;
        let (payload, tail) = body.split_at_checked(size).context(INVALID)?;
        let chunk = &rest[..8 + size];
        match kind {
            b"fmt " => {
                ensure!(format.is_none() && size >= 16, INVALID);
                let frame = u16::from_le_bytes([payload[12], payload[13]]);
                format = Some((chunk, frame));
            }
            b"data" => {
                ensure!(format.is_some() && data.is_none(), INVALID);
                data = Some(chunk);
            }
            _ => {}
        }
        rest = if size % 2 == 1 && !tail.is_empty() {
            &tail[1..]
        } else {
            tail
        };
    }
    let (format, frame) = format.context(INVALID)?;
    let data = data.context(INVALID)?;
    let reader = hound::WavReader::new(wav[..12].chain(format).chain(data))?;
    ensure!(
        u64::from(frame) * u64::from(reader.duration()) == (data.len() - 8) as u64,
        INVALID
    );
    Ok(reader)
}

//! The gateway and the worker must decode the same reference samples.
use anyhow::{Context, Result, ensure};
use std::io::{Cursor, Read};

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
                ensure!(format.is_none() && (16..=40).contains(&size), INVALID);
                let frame = u16::from_le_bytes([payload[12], payload[13]]);
                let mut header = chunk.to_vec();
                if payload.starts_with(&0xfffe_u16.to_le_bytes()) {
                    ensure!(size == 40, INVALID);
                    let bits = u16::from_le_bytes([payload[14], payload[15]]);
                    let valid = u16::from_le_bytes([payload[18], payload[19]]);
                    ensure!(valid <= bits, INVALID);
                    // Extensible PCM is left-aligned. Have Hound read and scale
                    // the full container instead of keeping its low bits.
                    if payload[24..26] == 1_u16.to_le_bytes() {
                        header[8 + 18..8 + 20].copy_from_slice(&bits.to_le_bytes());
                    }
                }
                format = Some((Cursor::new(header), frame));
            }
            // A fact chunk must contain the sample count even if we do not use it.
            b"fact" => ensure!(size >= 4, INVALID),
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

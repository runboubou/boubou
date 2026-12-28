//! Private registrations and the local voice library share the same reference checks.
use crate::{models::catalog::Reference, profiles::Reader};
use anyhow::{Context, Result, ensure};
use std::io::{self, Read};

#[cfg(unix)]
mod inspect;
#[cfg(unix)]
mod library;
#[cfg(unix)]
pub mod quality;
#[cfg(unix)]
pub use inspect::{inspect, read, recording};
#[cfg(unix)]
pub use library::*;
pub mod registry;

/// The reference words sent to a reader must be nonblank and at most 500 characters.
pub fn reference_text(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty() && text.chars().nth(500).is_none()).then_some(text)
}

/// Local voices pin file identities. A transient reference never enters the library.
#[derive(Clone)]
pub struct Pinned {
    pub language: (&'static str, &'static str),
    pub reader: Reader,
    source: Source,
}

#[derive(Clone)]
enum Source {
    #[cfg(unix)]
    Files(Box<inspect::Files>),
    Sample(Vec<u8>, String),
}

impl Pinned {
    /// Check a consented recording or editor preview without creating files.
    pub fn sample(binding: &Reference, wav: &[u8], text: &str, language: &str) -> Result<Self> {
        ensure!(
            wav.len() <= crate::audio::MAX_INPUT_BYTES,
            "Use a WAV file of at most 25 MiB."
        );
        let text = reference_text(text).context("Expected 1 to 500 reference characters.")?;
        ensure!(
            binding.languages().any(|code| code == language),
            "Unsupported reference language"
        );
        let &language = crate::profiles::LANGUAGES
            .iter()
            .find(|&&(code, _)| code == language)
            .context("Unsupported reference language")?;
        check_recording(wav)?;
        Ok(Self {
            language,
            reader: binding.reader,
            source: Source::Sample(wav.to_vec(), text.to_owned()),
        })
    }

    pub fn reader_name(&self) -> &'static str {
        reader_name(self.reader)
    }

    /// Whether a file is no longer the one that was read, or cannot be found.
    pub fn changed(&self) -> bool {
        match &self.source {
            #[cfg(unix)]
            Source::Files(files) => files.changed(),
            Source::Sample(_, _) => false,
        }
    }

    /// Return only the exact bytes pinned at consent.
    pub(crate) fn reference(&self) -> Result<(Vec<u8>, String)> {
        match &self.source {
            #[cfg(unix)]
            Source::Files(files) => files.reference(),
            Source::Sample(wav, text) => Ok((wav.clone(), text.clone())),
        }
    }
}

fn reader_name(reader: Reader) -> &'static str {
    match reader {
        Reader::Qwen => "Qwen3-TTS",
        Reader::VoxCpm => "VoxCPM2",
        Reader::OmniVoice => "OmniVoice",
    }
}

/// Read the header and check for a WAV of 3 to 30 seconds.
fn wav_reader(wav: impl Read) -> Result<hound::WavReader<impl Read>> {
    let reader = hound::WavReader::new(io::BufReader::new(wav))
        .context("Boubou cannot read this WAV file. Export it again as a 16-bit WAV.")?;
    // The source rate bounds the resampling filter width. Duration bounds output samples.
    let spec = reader.spec();
    crate::audio::validate_rate(spec.sample_rate)?;
    crate::audio::validate_channels(usize::from(spec.channels))?;
    let seconds = f64::from(reader.duration()) / f64::from(spec.sample_rate);
    ensure!(
        (3.0..=30.0).contains(&seconds),
        "It lasts {seconds:.0} s. Give 3 to 30 seconds of one voice."
    );
    Ok(reader)
}

fn check_recording(bytes: &[u8]) -> Result<()> {
    const INVALID: &str =
        "Incomplete or invalid WAV. Restore the complete recording and try again.";
    let mut samples = wav_reader(bytes)?;
    // Hound stops at the first data chunk. Check the entire container, including
    // trailing metadata, and compare the declared frame size with what it decodes.
    let mut rest = bytes;
    ensure!(
        hound::read_wave_header(&mut rest)? == bytes.len() as u64,
        INVALID
    );
    let mut expected = None;
    let mut audio = false;
    while !rest.is_empty() {
        let (kind, body) = rest.split_first_chunk::<4>().context(INVALID)?;
        let (size, body) = body.split_first_chunk::<4>().context(INVALID)?;
        let size = u32::from_le_bytes(*size);
        let (chunk, tail) = body.split_at_checked(size as usize).context(INVALID)?;
        match kind {
            b"fmt " => {
                ensure!(expected.is_none() && chunk.len() >= 16, INVALID);
                let frame = u16::from_le_bytes([chunk[12], chunk[13]]);
                expected = Some(u64::from(frame) * u64::from(samples.duration()));
            }
            b"data" => {
                ensure!(!audio && expected == Some(u64::from(size)), INVALID);
                audio = true;
            }
            _ => {}
        }
        // A pad byte separates an odd-sized chunk from the next one.
        rest = if size % 2 == 1 && !tail.is_empty() {
            &tail[1..]
        } else {
            tail
        };
    }
    ensure!(
        audio
            && match samples.spec().sample_format {
                hound::SampleFormat::Int => samples.samples::<i32>().all(|s| s.is_ok()),
                hound::SampleFormat::Float => samples
                    .samples::<f32>()
                    .all(|s| s.is_ok_and(f32::is_finite)),
            },
        INVALID
    );
    Ok(())
}

/// Writes a voice for tests: three seconds of a tone, and its words in `language`.
#[cfg(any(test, feature = "test-support"))]
pub fn keep(folder: &std::path::Path, name: &str, language: &str) {
    use std::fs;
    fs::create_dir_all(folder).unwrap();
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 24000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::create(folder.join(format!("{name}.wav")), spec).unwrap();
    for i in 0..72000 {
        // A different tone for each name, so their recordings differ.
        let pitch = 200 + name.bytes().map(usize::from).sum::<usize>() % 50 * 10;
        let phase = i as f32 * pitch as f32 / 24000.0;
        wav.write_sample((phase.sin() * 8000.0) as i16).unwrap();
    }
    wav.finalize().unwrap();
    let words = serde_json::json!({"text": "Hello.", "language": language});
    fs::write(folder.join(format!("{name}.json")), words.to_string()).unwrap();
}

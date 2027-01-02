use super::*;
use crate::speaker::{RATE, Speaker};
use boubou_runtime::tts::Reading;
use std::io::{BufWriter, Cursor, Seek};

pub(super) const TOO_LONG: &str = "Speech input exceeds 4096 characters.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Destination<'a> {
    Play,
    Wav,
    File(&'a Path),
}

impl<'a> Destination<'a> {
    pub(super) fn select(output: Option<&'a Path>, terminal: bool) -> Result<Self> {
        match output {
            Some(path) if path != Path::new("-") => Ok(Self::File(path)),
            Some(_) if terminal => bail!(Usage::new("Redirect stdout to use -o -.")),
            None if terminal => Ok(Self::Play),
            _ => Ok(Self::Wav),
        }
    }
}

pub(super) fn prompt(
    check: &dyn Fn() -> Result<()>,
    speak: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    lines(
        || {
            stderr(">>> ")?;
            read(None, MAX_INPUT_CHARS * 4, true, check)
        },
        speak,
    )
}

fn lines(
    mut read_line: impl FnMut() -> Result<Vec<u8>>,
    mut speak: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    stderr("Enter text to speak (/bye to exit)\n")?;
    loop {
        let bytes = read_line()?;
        let raw = bytes
            .strip_suffix(b"\r\n")
            .or_else(|| bytes.strip_suffix(b"\n"))
            .unwrap_or(&bytes);
        // A bounded read can split the last code point of an oversized line.
        if raw.len() > MAX_INPUT_CHARS * 4 {
            stderr(format!("{TOO_LONG}\n"))?;
            continue;
        }
        let line = str::from_utf8(raw).map_err(|_| Usage::new("Use UTF-8 text."))?;
        if bytes.is_empty() || line.trim() == "/bye" {
            return Ok(());
        }
        if line.chars().count() > MAX_INPUT_CHARS {
            stderr(format!("{TOO_LONG}\n"))?;
        } else if !line.trim().is_empty() {
            match speak(line) {
                Err(e) if matches!(e.downcast_ref(), Some(InferenceError::InvalidInput)) => {
                    stderr(format!("{UNREADABLE_INPUT}\n"))?;
                }
                result => result?,
            }
        }
    }
}

pub(super) fn speak<'a>(
    output: Destination<'_>,
    out: &mut Emit<'_>,
    check: &dyn Fn() -> Result<()>,
    start: impl FnOnce() -> Result<Reading<'a>>,
) -> Result<()> {
    let path = match output {
        Destination::Play => {
            let speaker = Speaker::open().context("To save without playback, use -o PATH")?;
            let mut reading = start()?;
            while let Some(frame) = reading.next_pcm(check)? {
                speaker.wait(RATE as usize / 2, check)?;
                speaker.push(
                    frame
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .copied()
                        .map(i16::from_le_bytes),
                );
            }
            return speaker.wait(0, check);
        }
        Destination::Wav => {
            let mut wav = Vec::new();
            encode(start()?, Cursor::new(&mut wav), check)?;
            check()?;
            return out(wav);
        }
        Destination::File(path) => super::new_output(path, "Choose a file for the WAV output.")?,
    };
    let dir = path.parent().context("Missing output directory")?;
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::PermissionsExt;
        let file = tempfile::NamedTempFile::new_in(dir)?;
        ensure!(
            file.as_file().metadata()?.permissions().mode() & 0o077 == 0,
            "Choose a directory that supports private WAV files"
        );
        file
    };
    #[cfg(windows)]
    let file = tempfile::Builder::new().make_in(dir, |path| {
        boubou_runtime::platform::files::private::create(path)
            .map_err(|e| e.downcast::<io::Error>().unwrap_or_else(io::Error::other))
    })?;
    // The private Windows handle denies sharing. Close it before renaming
    // or removing the path, even when opening the worker fails.
    let (file, temp) = file.into_parts();
    let writer = BufWriter::new(file);
    encode(start()?, writer, check)?;
    check()?;
    temp.persist_noclobber(&path)
        .map_err(|e| e.error)
        .context("Cannot save WAV")?;
    let mut bytes = path.into_os_string().into_encoded_bytes();
    bytes.push(b'\n');
    out(bytes)
}

fn encode(
    mut reading: Reading<'_>,
    dest: impl Write + Seek,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let mut wav = hound::WavWriter::new(
        dest,
        hound::WavSpec {
            channels: 1,
            sample_rate: RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        },
    )?;
    while let Some(frame) = reading.next_pcm(check)? {
        for &sample in frame.as_chunks::<2>().0 {
            wav.write_sample(i16::from_le_bytes(sample))?;
        }
    }
    Ok(wav.finalize()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boubou_runtime::{
        models::{POCKET_SPEECH_PROFILE, catalog},
        test_support::{isolated_host, loaded_reader, responding_to_speech},
    };
    use std::fs;

    #[test]
    fn stdout_selects_playback_unless_a_file_was_requested() {
        use Destination::*;
        assert_eq!(Destination::select(None, true).unwrap(), Play);
        assert_eq!(Destination::select(None, false).unwrap(), Wav);
        let dash = Path::new("-");
        assert!(Destination::select(Some(dash), true).is_err());
        assert_eq!(Destination::select(Some(dash), false).unwrap(), Wav);
        let path = Path::new("voice.wav");
        for tty in [true, false] {
            assert_eq!(Destination::select(Some(path), tty).unwrap(), File(path));
        }
    }

    #[test]
    fn auditions_read_literal_lines_until_bye_or_eof() -> Result<()> {
        for end in ["/bye\r\n", ""] {
            let mut split = "🎙".repeat(MAX_INPUT_CHARS + 1).into_bytes();
            split.truncate(MAX_INPUT_CHARS * 4 + 2);
            let mut input = [
                b" \n".to_vec(),
                b"One?\n".to_vec(),
                split,
                b"reject\n".to_vec(),
                b"Two.\r\n".to_vec(),
                end.as_bytes().to_vec(),
            ]
            .into_iter();
            let mut heard = Vec::new();
            lines(
                || Ok(input.next().unwrap()),
                |line| {
                    ensure!(line != "reject", InferenceError::InvalidInput);
                    heard.push(line.to_owned());
                    Ok(())
                },
            )?;
            assert_eq!(heard, ["One?", "Two."]);
        }
        Ok(())
    }

    #[test]
    fn only_a_finalized_private_wav_is_published_and_never_over_another_file() -> Result<()> {
        if responding_to_speech()? {
            return Ok(());
        }
        // Only this subprocess changes its working directory.
        let Some(home) = isolated_host()? else {
            return Ok(());
        };
        #[cfg(target_os = "linux")]
        let dir = {
            use std::os::unix::ffi::OsStrExt;
            home.join(std::ffi::OsStr::from_bytes(b"audio-\xff"))
        };
        #[cfg(not(target_os = "linux"))]
        let dir = home.join("audio");
        fs::create_dir(&dir)?;
        std::env::set_current_dir(&dir)?;
        let voice = catalog::speech(POCKET_SPEECH_PROFILE, None).unwrap();
        let runtime = Runtime::with_workers(
            &home,
            vec![(Model::Speech(voice.clone()), loaded_reader()?)],
        );
        let speak = |text: &str,
                     output: Destination,
                     emit: &mut Emit<'_>,
                     check: &dyn Fn() -> Result<()>| {
            super::speak(output, emit, check, || runtime.speak(&voice, text, check))
        };
        fs::write("boubou.wav", "keep")?;
        let mut out = Vec::new();
        let mut emit = |bytes| {
            out.extend(bytes);
            Ok(())
        };
        speak(
            "split",
            Destination::File(Path::new("voice.wav")),
            &mut emit,
            &|| Ok(()),
        )?;
        let path = std::env::current_dir()?.join("voice.wav");
        assert_eq!(out, [path.as_os_str().as_encoded_bytes(), b"\n"].concat());
        assert_eq!(fs::read("boubou.wav")?, b"keep");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        }
        #[cfg(windows)]
        boubou_runtime::platform::files::private::verify(&File::open(&path)?)?;

        let mut wav = Vec::new();
        speak(
            "split",
            Destination::Wav,
            &mut |bytes| {
                wav = bytes;
                Ok(())
            },
            &|| Ok(()),
        )?;
        assert_eq!(wav, fs::read(&path)?);
        let reader = hound::WavReader::new(wav.as_slice())?;
        let spec = reader.spec();
        assert_eq!(
            (spec.channels, spec.sample_rate, spec.bits_per_sample),
            (1, 24_000, 16)
        );
        assert!(reader.into_samples::<i16>().map(Result::unwrap).eq(0..1921));

        let other = Path::new("race.wav");
        let mut unexpected = |_| panic!("published interrupted output");
        let result = speak("split", Destination::File(other), &mut unexpected, &|| {
            if !other.exists() {
                fs::write(other, "another writer")?;
            }
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(other)?, b"another writer");
        // The fixture sends a frame, then waits for cancellation or reports failure.
        let until = std::time::Instant::now() + Duration::from_millis(100);
        let stop = || {
            ensure!(std::time::Instant::now() < until, boubou_runtime::Cancelled);
            Ok(())
        };
        let error = speak(
            "cooperate",
            Destination::File(Path::new("cancelled.wav")),
            &mut unexpected,
            &stop,
        )
        .unwrap_err();
        assert!(error.is::<boubou_runtime::Cancelled>());
        let error = speak("failed", Destination::Wav, &mut unexpected, &|| Ok(())).unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(InferenceError::Failed)));
        assert_eq!(fs::read_dir(".")?.count(), 3);
        Ok(())
    }
}

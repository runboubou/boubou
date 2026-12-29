use super::*;
use boubou_runtime::{models::catalog::Speech, tts::Reading};
use std::io::{BufWriter, Cursor, Seek};

pub(super) fn speak(
    runtime: &Runtime,
    voice: &'static Speech,
    text: &str,
    output: Option<&Path>,
    out: &mut Emit<'_>,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    ensure!(
        text.chars().count() <= MAX_INPUT_CHARS,
        Usage("Speech input exceeds 4096 characters.")
    );
    if output == Some(Path::new("-")) {
        let mut wav = Vec::new();
        encode(
            runtime.speak(voice, text, check)?,
            Cursor::new(&mut wav),
            check,
        )?;
        check()?;
        return out(wav);
    }

    let destination = output.unwrap_or(Path::new("boubou.wav"));
    ensure!(
        !destination.as_os_str().is_empty()
            && !destination
                .to_string_lossy()
                .ends_with(std::path::is_separator),
        Usage("Choose a file for the WAV output.")
    );
    let path = std::path::absolute(destination)?;
    if output.is_some() {
        match path.symlink_metadata() {
            Ok(_) => bail!("Output already exists. Choose a new path."),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error).context("Cannot check the output path"),
        }
    }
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
    encode(runtime.speak(voice, text, check)?, writer, check)?;
    let path = publish(temp, path, output.is_none(), check)?;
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
            sample_rate: 24000,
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

fn publish(
    mut temp: tempfile::TempPath,
    mut path: PathBuf,
    numbered: bool,
    check: &dyn Fn() -> Result<()>,
) -> Result<PathBuf> {
    let mut next = 2;
    loop {
        check()?;
        match temp.persist_noclobber(&path) {
            Ok(()) => return Ok(path),
            Err(e) if numbered && e.error.kind() == io::ErrorKind::AlreadyExists => {
                temp = e.path;
                path.set_file_name(format!("boubou-{next}.wav"));
                next += 1;
            }
            Err(e) => return Err(e.error).context("Cannot save WAV"),
        }
    }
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
        let runtime = Runtime::with_workers(&home, vec![(Model::Speech(voice), loaded_reader()?)]);
        fs::write("boubou.wav", "keep")?;
        let mut out = Vec::new();
        let mut emit = |bytes| {
            out.extend(bytes);
            Ok(())
        };
        speak(&runtime, voice, "split", None, &mut emit, &|| Ok(()))?;
        let path = std::env::current_dir()?.join("boubou-2.wav");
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
            &runtime,
            voice,
            "split",
            Some(Path::new("-")),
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
        let result = speak(
            &runtime,
            voice,
            "split",
            Some(other),
            &mut unexpected,
            &|| {
                if !other.exists() {
                    fs::write(other, "another writer")?;
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(other)?, b"another writer");
        // The fixture sends a frame, then waits for cancellation or reports failure.
        let until = std::time::Instant::now() + Duration::from_millis(100);
        let stop = || {
            ensure!(std::time::Instant::now() < until, boubou_runtime::Cancelled);
            Ok(())
        };
        let error = speak(&runtime, voice, "cooperate", None, &mut unexpected, &stop).unwrap_err();
        assert!(error.is::<boubou_runtime::Cancelled>());
        let error =
            speak(&runtime, voice, "failed", None, &mut unexpected, &|| Ok(())).unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(InferenceError::Failed)));
        assert_eq!(fs::read_dir(".")?.count(), 3);
        Ok(())
    }
}

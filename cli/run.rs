//! A direct Runtime caller. Only `serve` owns a listener.
mod chat;
mod speech;

use crate::{models, pin};
use anyhow::{Context, Result, bail, ensure};
use boubou_runtime::{
    InferenceError, Runtime, Unavailable, audio, check_cancel, generation,
    models::{
        MAX_INPUT_CHARS,
        catalog::{Model, Selection, Unsupported},
        pin::{GgufAction, Record, alias, hub::Local},
    },
    vad::Detection,
};
use serde_json::json;
use std::{
    borrow::Cow,
    ffi::{OsStr, OsString},
    fmt,
    fs::File,
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread,
    time::Duration,
};

#[derive(clap::Args)]
pub struct Run {
    /// Model ID, short alias, @pin.json, bd1. ID, or Hugging Face source.
    model: String,
    /// Text or an audio path. Use - for stdin. Omit for piped input or interactive chat.
    input: Option<OsString>,
    /// Require this model's exact backend.
    #[arg(long, value_name = "ID")]
    backend: Option<String>,
    /// Choose a speech voice (or Label=SOURCE with a base model).
    #[arg(long, value_name = "NAME")]
    voice: Option<String>,
    /// Use cached files only. Never download.
    #[arg(long)]
    offline: bool,
    /// Write speech to a new WAV file, or use - for redirected stdout.
    #[arg(short, value_name = "PATH")]
    output: Option<PathBuf>,
}

#[derive(Debug)]
pub struct Usage(Cow<'static, str>);

impl Usage {
    pub const fn new(message: &'static str) -> Self {
        Self(Cow::Borrowed(message))
    }

    pub fn dynamic(message: String) -> Self {
        Self(Cow::Owned(message))
    }
}

impl fmt::Display for Usage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Usage {}

type Emit<'a> = dyn FnMut(Vec<u8>) -> Result<()> + 'a;

// The cache progress callback is process-wide and can run on a download thread.
type Reporter = dyn Fn(Vec<u8>) -> Result<()> + Send + Sync;
static STDERR: OnceLock<Box<Reporter>> = OnceLock::new();

pub fn stderr(message: impl Into<Vec<u8>>) -> Result<()> {
    let bytes = message.into();
    match STDERR.get() {
        Some(write) => write(bytes),
        None => Ok(io::stderr().write_all(&bytes)?),
    }
}

pub(crate) fn interruptible() -> Result<impl Fn() -> Result<()>> {
    let stopped = crate::interrupted()?;
    let flag = stopped.clone();
    let report = writer(io::stderr(), move || check_cancel(&flag))?;
    let _ = STDERR.set(Box::new(report));
    Ok(move || check_cancel(&stopped))
}

impl Run {
    pub fn execute(mut self, cache: &Path) -> Result<()> {
        let check = interruptible()?;
        let name = pin::hub_name(cache, &self.model, self.voice.as_deref())?;
        let saved = match &name {
            Some(name) => pin::lookup(name, cache, self.offline)?,
            None => None,
        };
        self.offline |= saved.is_some();
        let runtime = Runtime::new(cache, self.offline);
        let mut out = writer(io::stdout(), &check)?;
        let result = self.infer(
            &runtime,
            cache,
            &mut out,
            &check,
            name.as_ref(),
            saved.as_ref(),
        );
        check()?;
        if let Err(error) = result {
            if matches!(error.downcast_ref(), Some(Unavailable::Capacity)) {
                return Err(error).context("Choose a smaller model or free memory");
            }
            return match error.downcast_ref() {
                Some(InferenceError::InvalidInput) => {
                    Err(Usage::new("The model cannot read this input.").into())
                }
                Some(InferenceError::MissingFiles) => {
                    if let Some(record) = saved {
                        return Err(pin::repair(error, &record.id, cache));
                    }
                    Err(error).context("Run online to fetch the selected files")
                }
                _ => Err(error),
            };
        }
        Ok(())
    }

    fn infer(
        self,
        runtime: &Runtime,
        cache: &Path,
        out: &mut Emit<'_>,
        check: &dyn Fn() -> Result<()>,
        name: Option<&Local>,
        saved: Option<&Record>,
    ) -> Result<()> {
        let source = alias(&self.model);
        let backend = self.backend.as_deref();
        // A Hub name already selects a speaker, including a user-defined label.
        let voice = self.voice.as_deref().filter(|_| name.is_none());
        if source == "phonon:31m-en" && voice.is_some_and(pin::is_hub_source) {
            bail!(Usage::new(
                "Give the speaker a name with --voice NAME=hf.co/owner/repo/voices/ID.safetensors."
            ));
        }
        let trial = if let Some(name) = name.filter(|_| saved.is_none()) {
            let prompt = self.input.as_deref() != Some(OsStr::new("-"));
            let mut manifest = pin::resolve_hub("run", name.request(), prompt, check)?;
            if manifest.reader == "gguf" {
                ensure!(self.output.is_none(), SPEECH_ONLY);
                ensure!(
                    backend.is_none_or(|value| value == "llama.cpp"),
                    Usage::new("Unsupported backend for this model.")
                );
                let summary = pin::summary(&manifest);
                let ready = runtime.prepare_gguf(&mut manifest, check, |selection| {
                    let Some(first) = chat::first(selection, self.input, check)? else {
                        return Ok(GgufAction::Cancel);
                    };
                    stderr(summary)?;
                    Ok(GgufAction::Open(first))
                })?;
                let Some((selection, session, first)) = ready else {
                    return Ok(());
                };
                let id = manifest.record()?.id;
                pin::remember(name, &id, check)?;
                chat::chat(&selection, session, first, out, check)?;
                return stderr(pin::reproduction(&manifest, &id, cache));
            }
            Some(manifest)
        } else {
            None
        };
        let record = match (&trial, saved) {
            (Some(manifest), _) => Some(manifest.record()?),
            (_, Some(record)) => Some(record.clone()),
            _ => pin::local_record(runtime, cache, source, check)?,
        };
        let mut model = if let Some(record) = &record {
            record.model(backend, None).map_err(|error| {
                if backend.is_some() && record.model(None, None).is_ok() {
                    Usage::new("Unsupported backend for this model.").into()
                } else {
                    error
                }
            })?
        } else {
            models::builtin(source, backend).map_err(|reason| match reason {
                Unsupported::Hardware(_) if voice.is_some() || self.output.is_some() => {
                    SPEECH_ONLY.into()
                }
                Unsupported::Hardware(reason) => anyhow::anyhow!(reason),
                Unsupported::Backend => Usage::new("Unsupported backend for this model.").into(),
                _ => Usage::new("Unknown model. See boubou list.").into(),
            })?
        };
        if let (Model::Speech(binding), Some(label)) = (&mut model, voice) {
            *binding = binding
                .with_voice(Some(label))
                .map_err(|_| Usage::new("Unsupported voice for this model and backend."))?;
        }

        // A saved name is checked by the worker launch path. Never re-download on a hit.
        let prepare = || -> Result<()> {
            if let Some(record) = saved {
                stderr(pin::summary(&record.manifest()?))?;
            } else if let Some(manifest) = &trial {
                stderr(pin::summary(manifest))?;
            }
            model.check_capacity()?;
            if record.is_some() && !self.offline {
                runtime.prepare(&model, check)?;
                if let Some(name) = name {
                    pin::remember(name, model.id(), check)?;
                }
            }
            Ok(())
        };
        match &model {
            Model::Reference(_) => bail!(Usage::new(
                "This model needs a reference recording. Use the /v1/audio/speech API."
            )),
            Model::Speech(binding) => {
                ensure!(
                    self.output.as_deref() != Some(Path::new("-")) || !io::stdout().is_terminal(),
                    Usage::new("Redirect stdout to use -o -.")
                );
                let text = text(self.input, MAX_INPUT_CHARS * 4, check)?;
                ensure!(
                    text.chars().count() <= MAX_INPUT_CHARS,
                    Usage::new("Speech input exceeds 4096 characters.")
                );
                speech::speak(self.output.as_deref(), out, check, || {
                    prepare()?;
                    runtime.speak(binding, &text, check)
                })?;
            }
            _ if voice.is_some() || self.output.is_some() => bail!(SPEECH_ONLY),
            Model::Recognition(binding) => {
                let bytes = recording(self.input, check)?;
                let pcm = audio::decode(&bytes).map_err(|_| {
                    Usage::new("Use a valid WAV, FLAC, MP3 or Ogg recording up to 600 seconds.")
                })?;
                prepare()?;
                let transcript = runtime.recognize(binding, &pcm, None, check)?;
                check()?;
                out(format!("{transcript}\n").into_bytes())?;
            }
            Model::Detector(binding) => {
                let bytes = recording(self.input, check)?;
                if record.is_some() {
                    validate_wav(&bytes)?;
                }
                prepare()?;
                let id = binding.id();
                let result = match runtime.detect(binding, &bytes, check) {
                    Ok(Detection::Speech(segments)) => json!({"model":id, "segments":segments}),
                    Ok(Detection::Turn(probability)) => {
                        json!({"model":id,"probability":probability})
                    }
                    Err(e) if matches!(e.downcast_ref(), Some(InferenceError::InvalidInput)) => {
                        bail!(INVALID_WAV)
                    }
                    Err(e) => return Err(e),
                };
                check()?;
                out(format!("{result}\n").into_bytes())?;
            }
            Model::Generation(llm) => {
                let selection = Selection::from(llm.clone());
                let Some(first) = chat::first(&selection, self.input, check)? else {
                    return Ok(());
                };
                prepare()?;
                let session = runtime.open(selection.clone(), check)?;
                chat::chat(&selection, session, first, out, check)?;
            }
        }
        if let Some(manifest) = trial {
            stderr(pin::reproduction(&manifest, model.id(), cache))?;
        }
        Ok(())
    }
}

const SPEECH_ONLY: Usage = Usage::new("Only speech models accept --voice or -o.");
const INVALID_WAV: Usage = Usage::new("Use a mono 16 kHz PCM16 WAV up to 600 seconds.");

fn validate_wav(bytes: &[u8]) -> Result<()> {
    let reader = hound::WavReader::new(bytes).map_err(|_| INVALID_WAV)?;
    let spec = reader.spec();
    let samples = u64::from(reader.duration());
    ensure!(
        spec.channels == 1
            && spec.sample_rate == 16_000
            && spec.bits_per_sample == 16
            && spec.sample_format == hound::SampleFormat::Int
            && samples <= boubou_runtime::vad::MAX_SECONDS * 16_000
            && samples * 2 <= reader.into_inner().len() as u64,
        INVALID_WAV
    );
    Ok(())
}

pub(crate) fn new_output(destination: &Path, message: &'static str) -> Result<PathBuf> {
    ensure!(
        !destination.as_os_str().is_empty()
            && !destination
                .to_string_lossy()
                .ends_with(std::path::is_separator),
        Usage::new(message)
    );
    let path = std::path::absolute(destination)?;
    match path.symlink_metadata() {
        Ok(_) => bail!("Output already exists. Choose a new path."),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error).context("Cannot check the output path"),
    }
    Ok(path)
}

fn recording(input: Option<OsString>, check: &dyn Fn() -> Result<()>) -> Result<Vec<u8>> {
    ensure!(
        !input.as_ref().is_some_and(|s| s.is_empty()),
        Usage::new("Provide an audio file.")
    );
    let bytes = read(input, audio::MAX_INPUT_BYTES, false, check)?;
    ensure!(
        bytes.len() <= audio::MAX_INPUT_BYTES,
        Usage::new("Audio input exceeds 25 MiB.")
    );
    Ok(bytes)
}

fn text(input: Option<OsString>, limit: usize, check: &dyn Fn() -> Result<()>) -> Result<String> {
    let bytes = match input {
        Some(value) if value != "-" => value.into_encoded_bytes(),
        other => read(other, limit, false, check)?,
    };
    ensure!(
        bytes.len() <= limit,
        Usage::new("Text exceeds the input limit.")
    );
    let text = String::from_utf8(bytes).map_err(|_| Usage::new("Use UTF-8 text."))?;
    ensure!(
        !text.trim().is_empty(),
        Usage::new("Provide nonblank text.")
    );
    Ok(text)
}

// A reader can stop consuming without closing the pipe. Wait for every
// write and flush, but keep the owner free to drop the session on Ctrl-C.
pub(crate) fn writer(
    mut out: impl Write + Send + 'static,
    check: impl Fn() -> Result<()>,
) -> Result<impl Fn(Vec<u8>) -> Result<()>> {
    let (send, queue) = mpsc::channel::<(Vec<u8>, mpsc::Sender<_>)>();
    thread::Builder::new().spawn(move || {
        for (bytes, ack) in queue {
            let _ = ack.send(out.write_all(&bytes).and_then(|_| out.flush()));
        }
    })?;
    Ok(move |bytes| {
        let (ack, done) = mpsc::channel();
        send.send((bytes, ack))?;
        wait(&done, &check)
    })
}

// A terminal, an open pipe and even a named file can block indefinitely.
// Let the main thread release the session on Ctrl-C without another keystroke.
pub(crate) fn read(
    input: Option<OsString>,
    limit: usize,
    line: bool,
    check: &dyn Fn() -> Result<()>,
) -> Result<Vec<u8>> {
    ensure!(
        line || input.is_some() || !io::stdin().is_terminal(),
        Usage::new("Provide input or use - for stdin.")
    );
    let (tx, rx) = mpsc::channel();
    thread::Builder::new().spawn(move || {
        let read = || -> io::Result<_> {
            let mut bytes = Vec::new();
            let max = limit as u64 + 1;
            if line {
                let mut stdin = io::stdin().lock();
                stdin.by_ref().take(max + 1).read_until(b'\n', &mut bytes)?;
                if bytes.len() as u64 == max + 1 && !bytes.ends_with(b"\n") {
                    stdin.skip_until(b'\n')?;
                }
            } else if let Some(path) = input.filter(|s| s != "-") {
                File::open(path)?.take(max).read_to_end(&mut bytes)?;
            } else {
                io::stdin().take(max).read_to_end(&mut bytes)?;
            }
            Ok(bytes)
        };
        let _ = tx.send(read());
    })?;
    wait(&rx, check).context("Cannot read input")
}

fn wait<T>(rx: &Receiver<io::Result<T>>, check: &dyn Fn() -> Result<()>) -> Result<T> {
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(result) => return Ok(result?),
            Err(RecvTimeoutError::Timeout) => check()?,
            Err(e) => return Err(e).context("I/O thread stopped"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn interruption_does_not_need_the_pipe_reader_to_resume() -> Result<()> {
        let (_reader, pipe) = io::pipe()?;
        let waiting = Cell::new(false);
        let write = writer(pipe, || {
            ensure!(!waiting.replace(true), boubou_runtime::Cancelled);
            Ok(())
        })?;
        let error = write(vec![0; 2 << 20]).unwrap_err();
        assert!(error.is::<boubou_runtime::Cancelled>());
        Ok(())
    }
}

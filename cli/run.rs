//! A direct Runtime caller. Only `serve` owns a listener.
mod chat;
mod speech;

use anyhow::{Context, Result, bail, ensure};
use boubou_runtime::{
    InferenceError, Runtime, Unavailable, audio, check_cancel, generation,
    models::{
        MAX_INPUT_CHARS,
        catalog::{Model, Selection},
    },
    vad::Detection,
};
use serde_json::json;
use std::{
    ffi::OsString,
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
    /// Model ID from boubou list.
    model: String,
    /// Text or an audio path. Use - for stdin. Omit for piped input or interactive chat.
    input: Option<OsString>,
    /// Require this model's exact backend.
    #[arg(long, value_name = "ID")]
    backend: Option<String>,
    /// Choose a built-in speech voice.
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
pub struct Usage(&'static str);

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

impl Run {
    pub fn execute(self, cache: &Path) -> Result<()> {
        let stopped = crate::interrupted()?;
        let flag = stopped.clone();
        let report = writer(io::stderr(), move || check_cancel(&flag))?;
        let _ = STDERR.set(Box::new(report));
        let check = || check_cancel(&stopped);
        let runtime = Runtime::new(cache, self.offline);
        let mut out = writer(io::stdout(), check)?;
        let result = self.infer(&runtime, &mut out, &check);
        check()?;
        if let Err(error) = result {
            if matches!(error.downcast_ref(), Some(Unavailable::Capacity)) {
                return Err(error).context("Choose a smaller model or free memory");
            }
            return match error.downcast_ref() {
                Some(InferenceError::InvalidInput) => {
                    Err(Usage("The model cannot read this input.").into())
                }
                Some(InferenceError::MissingFiles) => {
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
        out: &mut Emit<'_>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let mut operation = None;
        let mut selected = None;
        for model in Model::supported().filter(|m| m.id() == self.model) {
            ensure!(
                operation.is_none_or(|op| op == model.operation()),
                Usage("This model ID names more than one task.")
            );
            operation = Some(model.operation());
            if self
                .backend
                .as_deref()
                .is_none_or(|id| id == model.backend())
            {
                selected.get_or_insert(model);
            }
        }
        ensure!(
            operation.is_none() || selected.is_some(),
            Usage("Unsupported backend for this model.")
        );
        let speech_options = self.voice.is_some() || self.output.is_some();
        const SPEECH_ONLY: Usage = Usage("Only speech models accept --voice or -o.");
        match selected {
            Some(Model::Reference(_)) => bail!(Usage(
                "This model needs a reference recording. Use the /v1/audio/speech API."
            )),
            Some(Model::Speech(s)) => {
                let voice = s
                    .with_voice(self.voice.as_deref())
                    .map_err(|_| Usage("Unsupported voice for this model and backend."))?;
                ensure!(
                    self.output.as_deref() != Some(Path::new("-")) || !io::stdout().is_terminal(),
                    Usage("Redirect stdout to use -o -.")
                );
                let text = text(self.input, MAX_INPUT_CHARS * 4, check)?;
                speech::speak(runtime, voice, &text, self.output.as_deref(), out, check)
            }
            Some(_) if speech_options => bail!(SPEECH_ONLY),
            Some(Model::Recognition(model)) => {
                let bytes = recording(self.input, check)?;
                let pcm = audio::decode(&bytes).map_err(|_| {
                    Usage("Use a valid WAV, FLAC, MP3 or Ogg recording up to 600 seconds.")
                })?;
                let transcript = runtime.recognize(model, &pcm, None, check)?;
                check()?;
                out(format!("{transcript}\n").into_bytes())
            }
            Some(Model::Detector(binding)) => {
                let bytes = recording(self.input, check)?;
                let model = binding.model;
                let result = match runtime.detect(binding, &bytes, check) {
                    Ok(Detection::Speech(segments)) => json!({"model":model, "segments":segments}),
                    Ok(Detection::Turn(probability)) => {
                        json!({"model":model, "probability":probability})
                    }
                    Err(e) if matches!(e.downcast_ref(), Some(InferenceError::InvalidInput)) => {
                        bail!(Usage("Use a mono 16 kHz PCM16 WAV up to 600 seconds."))
                    }
                    Err(e) => return Err(e),
                };
                check()?;
                out(format!("{result}\n").into_bytes())
            }
            // Discovery omits unavailable generators. Resolution still distinguishes
            // a missing device or driver from an invalid model or backend.
            Some(Model::Generation(_)) | None => {
                let fields = [("llm", self.model.as_str())]
                    .into_iter()
                    .chain(self.backend.as_deref().map(|id| ("llm_backend", id)));
                let selection = Selection::resolve(fields).map_err(|e| match e.hardware {
                    Some(_) if speech_options => SPEECH_ONLY.into(),
                    Some(reason) => anyhow::anyhow!(reason),
                    None if e.field == "llm_backend" => {
                        Usage("Unsupported backend for this model.").into()
                    }
                    None => Usage("Unknown model. See boubou list.").into(),
                })?;
                chat::chat(runtime, selection, self.input, out, check)
            }
        }
    }
}

fn recording(input: Option<OsString>, check: &dyn Fn() -> Result<()>) -> Result<Vec<u8>> {
    ensure!(
        !input.as_ref().is_some_and(|s| s.is_empty()),
        Usage("Provide an audio file.")
    );
    let bytes = read(input, audio::MAX_INPUT_BYTES, false, check)?;
    ensure!(
        bytes.len() <= audio::MAX_INPUT_BYTES,
        Usage("Audio input exceeds 25 MiB.")
    );
    Ok(bytes)
}

fn text(input: Option<OsString>, limit: usize, check: &dyn Fn() -> Result<()>) -> Result<String> {
    let bytes = match input {
        Some(value) if value != "-" => value.into_encoded_bytes(),
        other => read(other, limit, false, check)?,
    };
    ensure!(bytes.len() <= limit, Usage("Text exceeds the input limit."));
    let text = String::from_utf8(bytes).map_err(|_| Usage("Use UTF-8 text."))?;
    ensure!(!text.trim().is_empty(), Usage("Provide nonblank text."));
    Ok(text)
}

// A reader can stop consuming without closing the pipe. Wait for every
// write and flush, but keep the owner free to drop the session on Ctrl-C.
fn writer(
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
fn read(
    input: Option<OsString>,
    limit: usize,
    line: bool,
    check: &dyn Fn() -> Result<()>,
) -> Result<Vec<u8>> {
    ensure!(
        line || input.is_some() || !io::stdin().is_terminal(),
        Usage("Provide input or use - for stdin.")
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

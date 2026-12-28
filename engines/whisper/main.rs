//! Private speech recognition worker.
#[path = "../recognition.rs"]
mod audio;
#[path = "../frames.rs"]
mod frames;
mod protocol;
mod recognition;
#[path = "../worker.rs"]
mod worker;

fn main() -> std::process::ExitCode {
    use anyhow::{Context, ensure};
    worker::main(|| {
        let mut args = std::env::args().skip(1);
        let languages = args.next().context("Missing language count")?.parse()?;
        let recognizer =
            recognition::Recognizer::load(&worker::asset(&mut args, true)?.1, languages)?;
        ensure!(args.next().is_none(), "Unexpected recognition resource");
        audio::serve(protocol::READY, |pcm, hint, job| {
            recognizer.recognize(pcm, hint, job)
        })
    })
}

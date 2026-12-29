//! Private speech recognition worker.
#[path = "../frames.rs"]
mod frames;
mod ggml;
mod protocol;
mod recognition;
#[path = "../recognition_io.rs"]
mod recognition_io;
#[path = "../worker.rs"]
mod worker;

fn main() -> std::process::ExitCode {
    use anyhow::{Context, ensure};
    worker::main(|| {
        let mut args = worker::arguments();
        let languages = args.next().context("Missing language count")?.parse()?;
        let recognizer =
            recognition::Recognizer::load(&worker::asset(&mut args, true)?.1, languages)?;
        ensure!(args.next().is_none(), "Unexpected recognition resource");
        recognition_io::serve(protocol::ready(worker::pinned()), |pcm, hint, job| {
            recognizer.recognize(pcm, hint, job)
        })
    })
}

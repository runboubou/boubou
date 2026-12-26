//! Private Metal speech recognition worker.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "../frames.rs"]
mod frames;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod protocol;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod recognition;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "../worker.rs"]
mod worker;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    use anyhow::{Context, ensure};
    worker::main(|| {
        let mut args = std::env::args().skip(1);
        let recognizer = recognition::Recognizer::load(
            &worker::asset(&mut args, true)?.1,
            args.next().context("Missing language count")?.parse()?,
        )?;
        ensure!(args.next().is_none(), "Unexpected recognition resource");
        worker::serve(
            protocol::READY,
            4 + 2 * protocol::MAX_AUDIO,
            |request, job| {
                let mut parts = request.splitn(2, |&b| b == 0);
                let hint = str::from_utf8(parts.next().unwrap())?;
                let (samples, tail) = parts.next().context("Missing audio")?.as_chunks::<2>();
                ensure!(
                    tail.is_empty() && !samples.is_empty() && samples.len() <= protocol::MAX_AUDIO,
                    "Invalid PCM"
                );
                let pcm: Vec<_> = samples.iter().copied().map(i16::from_le_bytes).collect();
                let text = recognizer.recognize(&pcm, (!hint.is_empty()).then_some(hint), job)?;
                if !text.is_empty() && !job.cancelled() {
                    job.send(text.as_bytes())?;
                }
                Ok(())
            },
        )
    })
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::FAILURE
}

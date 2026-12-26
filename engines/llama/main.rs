//! Private Metal text generation worker.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "../frames.rs"]
mod frames;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod generation;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod protocol;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "../worker.rs"]
mod worker;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> std::process::ExitCode {
    use protocol::{Output, Prompt};
    worker::main(|| {
        let mut args = std::env::args().skip(1);
        let path = worker::asset(&mut args, false)?.0;
        anyhow::ensure!(args.next().is_none(), "Unexpected generation resource");
        let model = generation::Model::load(&path)?;
        let mut generator = model.generator()?;
        worker::serve(protocol::READY, protocol::MAX_PROMPT, |request, job| {
            let (count, prompt): (bool, Prompt) = serde_json::from_slice(request)?;
            let send = |output| job.send(&serde_json::to_vec(&output)?);
            if count {
                return send(Output::Count(generator.count(&prompt)?));
            }
            let finish = generator.generate(
                &prompt,
                |text| send(Output::Text(text.into())),
                || job.cancelled(),
            )?;
            send(Output::Done(finish))
        })
    })
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::FAILURE
}

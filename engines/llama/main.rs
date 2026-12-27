//! Private text generation worker.
#[path = "../frames.rs"]
mod frames;
mod generation;
#[path = "../json.rs"]
mod json;
mod protocol;
#[path = "../worker.rs"]
mod worker;

fn main() -> std::process::ExitCode {
    use anyhow::Context;
    use protocol::{Output, Prompt};
    worker::main(|| {
        let mut args = std::env::args().skip(1);
        let billions: u32 = args.next().context("Missing model size")?.parse()?;
        let maximum = args.next().context("Missing context capacity")?.parse()?;
        let initial = args.next().context("Missing initial context")?.parse()?;
        let cuda = args.next().context("Missing placement")?.parse()?;
        let path = worker::asset(&mut args, false)?.0;
        anyhow::ensure!(args.next().is_none(), "Unexpected generation resource");
        let model = generation::Model::load(&path, maximum, billions, cuda)?;
        let mut generator = model.generator(initial)?;
        worker::serve(
            protocol::ready(cuda),
            protocol::MAX_PROMPT,
            |request, job| {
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
                match finish {
                    Some(finish) => send(Output::Done(finish)),
                    None => send(Output::ContextLimit),
                }
            },
        )
    })
}

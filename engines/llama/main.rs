//! Private text generation worker.
mod alloc;
#[path = "../frames.rs"]
mod frames;
mod gguf;
#[path = "../limit.rs"]
mod limit;
mod model;
mod protocol;
#[path = "../worker.rs"]
mod worker;

fn main() -> std::process::ExitCode {
    use anyhow::Context;
    use model::Reader;
    use protocol::{Output, Prompt};
    #[cfg(unix)]
    if worker::pinned() {
        // Chat templates use local dates. Load the system time zone before
        // isolation makes the zone files unavailable.
        unsafe extern "C" {
            fn tzset();
        }
        // SAFETY: the worker is still single-threaded with a fixed environment.
        unsafe { tzset() };
    }
    worker::main(|| {
        let mut args = worker::arguments();
        let billions: u32 = args.next().context("Missing model size")?.parse()?;
        let maximum = args.next().context("Missing context capacity")?.parse()?;
        let initial = args.next().context("Missing initial context")?.parse()?;
        let cuda: bool = args.next().context("Missing placement")?.parse()?;
        let expected = if worker::pinned() {
            Some((
                args.next().context("Missing reader")?,
                args.next().context("Missing GGUF variant")?,
            ))
        } else {
            None
        };
        let text = expected
            .as_ref()
            .is_some_and(|(kind, _)| matches!(kind.as_str(), "text" | "probe"));
        if text {
            let version: u32 = args
                .next()
                .context("Missing text reader version")?
                .parse()?;
            anyhow::ensure!(
                version == protocol::TEXT_VERSION,
                "Incompatible text reader"
            );
        }
        let path = worker::asset(&mut args, false)?.0;
        anyhow::ensure!(args.next().is_none(), "Unexpected generation resource");
        let reader = if let Some((kind, variant)) = expected {
            let mut file = std::fs::File::open(&path)?;
            if text {
                let layout = gguf::layout(&mut file)?;
                anyhow::ensure!(
                    !cuda && layout.context == maximum && layout == gguf::Layout::parse(&variant)?,
                    "Unexpected GGUF layout"
                );
                let probe = kind == "probe";
                if probe {
                    limit::memory(protocol::PROBE_MEMORY)?;
                }
                Reader::Text {
                    probe,
                    hybrid: layout.recurrent != 0,
                    layers: layout.layers,
                }
            } else {
                let stored = gguf::inspect(&mut file, &kind)?;
                anyhow::ensure!(
                    stored == variant.parse::<u32>()?,
                    "Unexpected GGUF quantization"
                );
                Reader::Qwen
            }
        } else {
            Reader::Catalog(billions)
        };
        let model = model::Model::load(&path, maximum, initial, cuda, reader);
        if matches!(reader, Reader::Text { probe: true, .. }) {
            let status = match model {
                Ok(_) => protocol::PROBE_READY,
                Err(e) if e.is::<protocol::AmbiguousReasoning>() => protocol::PROBE_AMBIGUOUS,
                Err(_) => protocol::PROBE_INVALID,
            };
            return worker::serve(status, 0, |_, _| anyhow::bail!("Inspection only"));
        }
        let model = model?;
        let mut generator = model.generator(initial)?;
        worker::serve(
            protocol::ready(cuda),
            protocol::MAX_PROMPT,
            |request, job| {
                let (count, prompt): (bool, Prompt) = serde_json::from_slice(request)?;
                let send = |output| job.send(&serde_json::to_vec(&output)?);
                if count {
                    return send(Output::Count(generator.count(&prompt, || job.cancelled())?));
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

#[cfg(test)]
mod tests {
    use super::gguf;
    use llama_cpp_sys_2 as sys;

    #[test]
    fn host_tensor_sizes_match_the_linked_reader() {
        for kind in 0..sys::GGML_TYPE_COUNT {
            // SAFETY: in-range IDs index the library's static type table.
            let ty = unsafe { &*sys::ggml_get_type_traits(kind) };
            let weight = kind == sys::GGML_TYPE_F32 || ty.to_float.is_some();
            let expected = weight.then_some((ty.blck_size as u64, ty.type_size as u64));
            assert_eq!(gguf::tensor_block(kind as _), expected, "GGML type {kind}");
        }
    }
}

//! Author public Hub selections and replay immutable records.
use crate::run::{self, Usage, read, stderr};
use anyhow::{Context, Result, bail, ensure};
use boubou_runtime::{
    InferenceError, Runtime,
    models::pin::{
        self, Manifest, Part, Record,
        hub::{Candidate, Choice, Local},
    },
};
use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

#[derive(clap::Args)]
pub struct Pin {
    /// Hugging Face source, base model with --voice, or stored bd1. ID.
    source: String,
    /// Speaker ID or Label=SOURCE. Repeat to bundle several voices in order.
    #[arg(long = "voice", value_name = "VOICE")]
    voices: Vec<String>,
    /// Write the JSON record to a new file instead of stdout.
    #[arg(short, value_name = "PATH")]
    output: Option<PathBuf>,
}

impl Pin {
    pub fn stored(&self) -> bool {
        pin::valid_id(pin::alias(&self.source))
    }

    pub fn execute(self, cache: &Path) -> Result<()> {
        let source = pin::alias(&self.source);
        let stored = self.stored();
        ensure!(
            stored || is_hub_source(source) || source == "phonon:31m-en",
            Usage::new(
                "Provide a public hf.co/ source, phonon:31m-en with --voice, or a stored bd1. ID."
            )
        );
        ensure!(
            !stored || self.voices.is_empty(),
            Usage::new("Cannot combine --voice with a pinned record ID.")
        );
        let check = run::interruptible()?;
        let destination = self
            .output
            .as_deref()
            .filter(|path| *path != Path::new("-"))
            .map(|output| -> Result<_> {
                let path = run::new_output(output, "Choose a file for the pin record.")?;
                let dir = path.parent().context("Missing output directory")?;
                let builder = &mut tempfile::Builder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // Public metadata follows the user's umask, as with stdout redirection.
                    builder.permissions(std::fs::Permissions::from_mode(0o666));
                }
                let temp = builder.tempfile_in(dir)?;
                Ok((path, temp))
            })
            .transpose()?;
        let runtime = Runtime::new(cache, stored);
        let record = if stored {
            let record = stored_record(&runtime, cache, source)?;
            stderr(summary(&record.manifest()?))?;
            record
        } else {
            let request = Choice {
                source: source.to_owned(),
                voices: self.voices,
            };
            if request.voices.len() > 1 {
                prepare(&runtime, "pin", &request, None, &check)?
            } else {
                let name = Local::open(cache, request).map_err(usage)?;
                if let Some(saved) = lookup(&name, cache, false)? {
                    stderr(summary(&saved.manifest()?))?;
                    runtime
                        .verify(&saved.model(None, None)?, &check)
                        .map_err(|e| repair(e, &saved.id, cache))?;
                    saved
                } else {
                    let record = prepare(&runtime, "pin", name.request(), None, &check)?;
                    remember(&name, &record.id, &check)?;
                    record
                }
            }
        };
        check()?;
        let mut bytes = serde_json::to_vec(&record)?;
        bytes.push(b'\n');
        if let Some((path, file)) = destination {
            let (mut file, temp) = file.into_parts();
            file.write_all(&bytes)?;
            file.flush()?;
            drop(file);
            check()?;
            temp.persist_noclobber(&path)
                .map_err(|e| e.error)
                .context("Cannot save pin record")?;
            stderr(format!("Pinned {} to {}\n", record.id, path.display()))
        } else {
            run::writer(io::stdout(), &check)?(bytes)?;
            stderr(format!("Pinned {}\n", record.id))
        }
    }
}

pub fn is_hub_source(source: &str) -> bool {
    source.starts_with("hf.co/")
        || source.starts_with("https://huggingface.co/")
        || source.starts_with("https://hf.co/")
}

pub fn hub_name(cache: &Path, source: &str, voice: Option<&str>) -> Result<Option<Local>> {
    let source = pin::alias(source);
    let external = source == "phonon:31m-en" && voice.is_some_and(|v| v.contains('='));
    if !is_hub_source(source) && !external {
        return Ok(None);
    }
    let choice = Choice {
        source: source.to_owned(),
        voices: voice.map(String::from).into_iter().collect(),
    };
    Local::open(cache, choice).map(Some).map_err(usage)
}

pub fn usage(error: anyhow::Error) -> anyhow::Error {
    if matches!(
        error.downcast_ref(),
        Some(boubou_runtime::models::catalog::Unsupported::Backend)
    ) {
        return Usage::new("Unsupported backend for this model.").into();
    }
    match error.downcast::<pin::hub::Invalid>() {
        Ok(invalid) => Usage::dynamic(invalid.to_string()).into(),
        Err(error) => error,
    }
}

pub fn lookup(name: &Local, cache: &Path, offline: bool) -> Result<Option<Record>> {
    let hint = || {
        format!(
            "Run `boubou pull {}{}` while online",
            arguments(name.request()),
            cache_option(cache)
        )
    };
    match name.saved().map_err(usage) {
        Ok(None) if offline => bail!("No local selection for this name. {}", hint()),
        Err(e) if matches!(e.downcast_ref(), Some(InferenceError::MissingFiles)) => {
            Err(e).with_context(hint)
        }
        result => result,
    }
}

pub fn repair(error: anyhow::Error, target: &str, cache: &Path) -> anyhow::Error {
    // A lossy path could send the repair to a different directory.
    if cache.to_str().is_some()
        && matches!(error.downcast_ref(), Some(InferenceError::MissingFiles))
    {
        error.context(format!(
            "Run `boubou pull {target}{}` to repair this exact version",
            cache_option(cache)
        ))
    } else {
        error
    }
}

/// A verified model can still run or be exported if this cache cannot save another name.
pub fn remember(name: &Local, id: &str, check: &dyn Fn() -> Result<()>) -> Result<()> {
    match name.remember(id, check) {
        Err(e) if !e.is::<boubou_runtime::Cancelled>() => {
            stderr(format!("Could not save the Hub name for {id}. {e:#}\n"))
        }
        result => result,
    }
}

pub fn pull(
    runtime: &Runtime,
    name: &Local,
    backend: Option<&str>,
    check: &dyn Fn() -> Result<()>,
) -> Result<Record> {
    let record = match name.saved().map_err(usage) {
        Ok(Some(saved)) => {
            let request = name.request().for_update(&saved.manifest()?)?;
            prepare(runtime, "pull", &request, backend, check).map_err(|e| {
                let message = format!(
                    "Could not update {}. Kept {}",
                    arguments(&request),
                    saved.id
                );
                if e.is::<Usage>() {
                    anyhow::anyhow!("{message}. {e}")
                } else {
                    e.context(message)
                }
            })?
        }
        Ok(None) => prepare(runtime, "pull", name.request(), backend, check)?,
        Err(error) if matches!(error.downcast_ref(), Some(InferenceError::MissingFiles)) => {
            stderr("Rebuilding the missing or damaged model selection.\n")?;
            prepare(runtime, "pull", name.request(), backend, check)?
        }
        Err(error) => return Err(error),
    };
    name.remember(&record.id, check)?;
    Ok(record)
}

fn prepare(
    runtime: &Runtime,
    command: &str,
    request: &Choice,
    backend: Option<&str>,
    check: &dyn Fn() -> Result<()>,
) -> Result<Record> {
    let selected = resolve_hub(command, request, backend, true, check)?;
    stderr(summary(selected.manifest()))?;
    let prepared = runtime.prepare_hub(&selected, check)?;
    if let Some(chat) = crate::models::chat_capability(prepared.model()) {
        stderr(format!("Chat: {chat}\n"))?;
    }
    Ok(prepared.record())
}

fn stored_record(runtime: &Runtime, cache: &Path, id: &str) -> Result<Record> {
    runtime.record(id).map_err(|error| {
        if error.is::<pin::Incompatible>() {
            return error;
        }
        let target = cache_option(cache);
        anyhow::anyhow!(
            "Cannot read the record of {id}. Restore it with `boubou pull @file{target}`, or `boubou pull --offline @file{target}` if the files are cached. {}",
            error.root_cause()
        )
    })
}

pub fn local_record(
    runtime: &Runtime,
    cache: &Path,
    target: &str,
    check: &dyn Fn() -> Result<()>,
) -> Result<Option<Record>> {
    if let Some(path) = target.strip_prefix('@') {
        ensure!(
            !path.is_empty(),
            Usage::new("Provide a pin record path after @.")
        );
        let file = std::path::absolute(path)?;
        let bytes = read(Some(file.into_os_string()), pin::MAX_RECORD, false, check)
            .context("Cannot read pin record")?;
        let record = Record::parse(&bytes)
            .map_err(|e| Usage::dynamic(format!("Invalid pin record. {e}")))?;
        Ok(Some(record))
    } else if pin::valid_id(target) {
        stored_record(runtime, cache, target).map(Some)
    } else {
        Ok(None)
    }
}

pub fn resolve_hub(
    command: &str,
    choice: &Choice,
    backend: Option<&str>,
    allow_prompt: bool,
    check: &dyn Fn() -> Result<()>,
) -> Result<Candidate> {
    let Choice { source, voices } = choice;
    let interactive = allow_prompt
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && io::stderr().is_terminal();
    let mut choose = |choices: &[Choice]| {
        choose_from(
            command,
            choices,
            interactive,
            || read(None, 64, true, check),
            |text| stderr(text.as_bytes()),
            check,
        )
    };
    pin::hub::resolve(source, voices, backend, &mut choose, check).map_err(usage)
}

fn choose_from(
    command: &str,
    choices: &[Choice],
    interactive: bool,
    mut read_line: impl FnMut() -> Result<Vec<u8>>,
    mut write_err: impl FnMut(&str) -> Result<()>,
    check: &dyn Fn() -> Result<()>,
) -> Result<usize> {
    check()?;
    const PAGE: usize = 8;
    let same_file = choices.iter().all(|c| c.source == choices[0].source);
    let description = if same_file { "speaker" } else { "model" };
    if !interactive {
        if same_file {
            let voices = choices
                .iter()
                .flat_map(|c| &c.voices)
                .map(|v| quote(v))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(Usage::dynamic(format!(
                "Choose a speaker with --voice.\n  boubou {command} {}\nChoose from {voices}.",
                arguments(&choices[0])
            )));
        }
        let mut msg = format!("Multiple matching {description}s found. Choose one explicitly:\n");
        for choice in choices.iter().take(PAGE) {
            msg.push_str(&format!("  boubou {command} {}\n", arguments(choice)));
        }
        if choices.len() > PAGE {
            msg.push_str(&format!(
                "  … and {} more. Use an exact file or run in a terminal to browse.\n",
                choices.len() - PAGE
            ));
        }
        msg.pop();
        bail!(Usage::dynamic(msg));
    }
    let mut start = 0;
    loop {
        check()?;
        let end = (start + PAGE).min(choices.len());
        for (i, choice) in choices.iter().enumerate().take(end).skip(start) {
            let display = if same_file {
                choice.voices.join(", ")
            } else {
                let path = choice.source.splitn(4, '/').nth(3);
                path.unwrap_or_default().to_owned()
            };
            write_err(&format!("  {}. {display}\n", i + 1))?;
        }
        let more = if choices.len() > PAGE {
            ", n next, p previous"
        } else {
            ""
        };
        write_err(&format!(
            "Choose a {description} [1-{}{more}, q cancel]: ",
            choices.len()
        ))?;
        let bytes = read_line()?;
        check()?;
        if bytes.is_empty() {
            bail!(Usage::new("Selection cancelled."));
        }
        let line = std::str::from_utf8(&bytes)
            .map(str::trim)
            .unwrap_or_default();
        match line {
            "q" => bail!(Usage::new("Selection cancelled.")),
            "n" if end < choices.len() => {
                start = end;
                continue;
            }
            "p" if start > 0 => {
                start -= PAGE;
                continue;
            }
            _ => {}
        }
        if let Ok(index) = line.parse::<usize>()
            && (1..=choices.len()).contains(&index)
        {
            return Ok(index - 1);
        }
        write_err(&format!("Enter a number from 1 to {}.\n", choices.len()))?;
    }
}

pub fn summary(manifest: &Manifest) -> String {
    let total: u64 = manifest.files.iter().map(|f| f.size).sum();
    let paths = manifest
        .files
        .iter()
        .map(|f| f.path.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let size = if total >= 1 << 30 {
        format!("{:.2} GiB", total as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.1} MiB", total as f64 / (1u64 << 20) as f64)
    };
    let mut text = if manifest.reader == "gguf" {
        format!("Selected GGUF · {paths} · {size}")
    } else {
        format!(
            "Selected {}/{} · {paths} · {size}",
            manifest.reader, manifest.variant
        )
    };
    if let Some(voice) = manifest.voices.first() {
        text.push_str(&format!(" · voice {voice}"));
    }
    for origin in &manifest.sources {
        text.push_str(&format!(" · {}@{:.12}", origin.repo, origin.revision));
    }
    text.push('\n');
    text
}

pub fn quote(value: &str) -> String {
    // An unquoted leading '=' triggers command expansion in zsh.
    if !value.starts_with('=')
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-/+:=@ ".contains(&c))
    {
        if value.contains(' ') {
            format!("\"{value}\"")
        } else {
            value.to_owned()
        }
    } else {
        let quote = if cfg!(windows) { "''" } else { "'\\''" };
        format!("'{}'", value.replace('\'', quote))
    }
}

/// Attach a value with a leading hyphen, so the command line does not read it as an option.
pub fn option(name: &str, value: &str) -> String {
    let separator = if value.starts_with('-') { '=' } else { ' ' };
    format!(" --{name}{separator}{}", quote(value))
}

fn cache_option(cache: &Path) -> String {
    if std::env::var_os("BOUBOU_HOME").is_none()
        && boubou_runtime::models::cache::account_root().is_ok_and(|root| root == cache)
    {
        String::new()
    } else {
        option("cache-dir", &cache.to_string_lossy())
    }
}

/// The arguments that select `choice` in a shell.
fn arguments(choice: &Choice) -> String {
    let mut text = quote(&choice.source);
    for voice in &choice.voices {
        text.push_str(&option("voice", voice));
    }
    text
}

/// A trial can be reproduced on another machine, including its speaker labels and order.
/// The local ID is stored only in the cache that ran the trial.
pub fn reproduction(manifest: &Manifest, id: &str, cache: &Path) -> String {
    let source = |part: &Part| {
        let origin = &manifest.sources[part.source];
        format!("hf.co/{}@{}/{}", origin.repo, origin.revision, part.path)
    };
    let speakers = manifest.files.iter().filter(|f| f.role == "voice");
    let voices = manifest.voices.iter().zip(speakers).map(|(label, part)| {
        if manifest.reader == "kokoro" {
            let stem = part
                .path
                .rsplit('/')
                .next()
                .unwrap()
                .strip_suffix(".bin")
                .unwrap();
            if label == stem {
                label.clone()
            } else {
                format!("{label}={stem}")
            }
        } else {
            format!("{label}={}", source(part))
        }
    });
    let exact = Choice {
        source: if manifest.reader == "phonon" {
            "phonon:31m-en".into()
        } else {
            source(&manifest.files[0])
        },
        voices: voices.collect(),
    };
    let arguments = arguments(&exact);
    let cache = cache_option(cache);
    format!(
        "Reproduce: boubou pin {arguments} -o model.json\nLocal copy: boubou pin {id} -o model.json{cache}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pin::Origin;

    #[test]
    fn scripts_leave_input_alone_and_terminal_choices_can_be_cancelled() -> Result<()> {
        let choices = ["first", "sub dir/second"].map(|path| Choice {
            source: format!("hf.co/owner/export@rev/{path}"),
            voices: vec!["af_sol".into(), "It's me=am_bob".into()],
        });
        let message = choose_from(
            "run",
            &choices,
            false,
            || panic!("read stdin"),
            |_| panic!("printed a prompt"),
            &|| Ok(()),
        )
        .unwrap_err();
        assert!(message.is::<Usage>());
        let quoted = if cfg!(windows) {
            "'It''s me=am_bob'"
        } else {
            r"'It'\''s me=am_bob'"
        };
        for source in [
            "hf.co/owner/export@rev/first",
            "\"hf.co/owner/export@rev/sub dir/second\"",
        ] {
            let command = format!("  boubou run {source} --voice af_sol --voice {quoted}");
            assert!(message.to_string().lines().any(|line| line == command));
        }
        let mut lines = ["text", "0", "3", "2"].into_iter();
        let mut prompts = String::new();
        let index = choose_from(
            "run",
            &choices,
            true,
            || Ok(lines.next().unwrap_or("").as_bytes().to_vec()),
            |line| {
                prompts.push_str(line);
                Ok(())
            },
            &|| Ok(()),
        )?;
        assert_eq!(index, 1);
        assert!(prompts.starts_with("  1. first\n  2. sub dir/second\nChoose a model"));
        let cancelled = choose_from(
            "run",
            &choices,
            true,
            || panic!("read after cancellation"),
            |_| Ok(()),
            &|| Err(boubou_runtime::Cancelled.into()),
        )
        .unwrap_err();
        assert!(cancelled.is::<boubou_runtime::Cancelled>());
        assert!(
            choose_from(
                "run",
                &choices,
                true,
                || Ok(Vec::new()),
                |_| Ok(()),
                &|| Ok(())
            )
            .unwrap_err()
            .is::<Usage>()
        );
        Ok(())
    }

    #[test]
    fn long_lists_show_a_page_of_speakers_without_repeating_the_source() -> Result<()> {
        let choices: Vec<_> = (1..=18)
            .map(|i| Choice {
                source: "hf.co/a/b@rev/file".into(),
                voices: vec![format!("af_{i}")],
            })
            .collect();
        let mut lines = ["n", "p", "n", "11"].into_iter();
        let mut output = String::new();
        assert_eq!(
            choose_from(
                "run",
                &choices,
                true,
                || Ok(lines.next().unwrap_or_default().as_bytes().to_vec()),
                |line| {
                    output.push_str(line);
                    Ok(())
                },
                &|| Ok(())
            )?,
            10
        );
        assert!(output.contains("11. af_11"));
        assert!(!output.contains("af_17") && !output.contains("hf.co/"));

        let hint = choose_from(
            "pin",
            &choices,
            false,
            || panic!("read stdin"),
            |_| panic!("printed a prompt"),
            &|| Ok(()),
        )
        .unwrap_err()
        .to_string();
        assert!(hint.contains("boubou pin hf.co/a/b@rev/file --voice af_1"));
        assert!(hint.contains("af_18"));
        assert_eq!(hint.matches("hf.co/").count(), 1);
        Ok(())
    }

    #[test]
    fn trial_replay_includes_pinned_files_and_ordered_voice_bindings() {
        let origin = |repo: &str, byte: &str| Origin {
            repo: repo.into(),
            revision: byte.repeat(40),
        };
        let part = |source, role: &str, path: &str| Part {
            source,
            role: role.into(),
            path: path.into(),
            size: 123,
            sha256: "1".repeat(64),
        };
        let mut manifest = Manifest {
            reader: "phonon".into(),
            variant: "31m-en".into(),
            sources: vec![origin("org/base", "a"), origin("org/speakers", "b")],
            files: vec![
                part(0, "config", "config.json"),
                part(0, "tokenizer", "tokenizer.json"),
                part(0, "weights", "model.safetensors"),
                part(1, "index", "voices.jsonl"),
                part(1, "voice", "voices/x.safetensors"),
                part(1, "voice", "voices/y.safetensors"),
            ],
            voices: vec!["Dr Lee".into(), "Sam".into()],
        };
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let cache = Path::new("local");
        let text = reproduction(&manifest, "bd1.test", cache);
        let expected = format!(
            "boubou pin phonon:31m-en \
            --voice \"Dr Lee=hf.co/org/speakers@{b}/voices/x.safetensors\" \
            --voice Sam=hf.co/org/speakers@{b}/voices/y.safetensors -o model.json"
        );
        assert!(text.contains(&expected));
        assert!(text.ends_with("boubou pin bd1.test -o model.json --cache-dir local\n"));
        manifest.reader = "kokoro".into();
        manifest.files = vec![
            part(0, "graph", "sub dir/onnx/model.onnx"),
            part(0, "voice", "voices/af_sol.bin"),
        ];
        manifest.voices = vec!["Dr Lee".into()];
        assert!(reproduction(&manifest, "bd1.test", cache).contains(&format!(
            "boubou pin \"hf.co/org/base@{a}/sub dir/onnx/model.onnx\" --voice \"Dr Lee=af_sol\""
        )));
        manifest.voices = vec!["-Lee".into()];
        let text = reproduction(&manifest, "bd1.test", Path::new("my cache"));
        assert!(text.contains("--voice=-Lee=af_sol -o"));
        assert!(text.ends_with("boubou pin bd1.test -o model.json --cache-dir \"my cache\"\n"));
    }
}

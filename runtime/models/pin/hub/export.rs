use super::{Choice, Choose, Invalid, Repo, Source};
use anyhow::{Result, ensure};

pub(super) struct Export<'a> {
    pub reader: &'static str,
    pub variant: &'static str,
    pub files: Vec<(&'static str, String)>,
    quant: &'static str,
    family: Option<&'a str>,
}

impl<'a> Export<'a> {
    fn new(reader: &'static str, variant: &'static str, role: &'static str, path: &str) -> Self {
        Self {
            reader,
            variant,
            files: vec![(role, path.into())],
            quant: "",
            family: None,
        }
    }

    fn candidate(repo: &Repo, path: &'a str, voices: &[(&str, &str)]) -> Option<Self> {
        let (dir, name) = path.split_at(path.rfind('/').map_or(0, |i| i + 1));
        if let Some(stem) = name.strip_suffix(".gguf") {
            return Self::qwen(repo, path, stem);
        }
        if let Some((variant, quant, _)) = super::super::whisper_export(name) {
            let mut export = Self::new("whisper", variant, "weights", path);
            export.quant = quant;
            return Some(export);
        }
        let tagged = |tag| repo.tags.iter().any(|t| t == tag);
        let export = match name {
            "nemo128.onnx" => {
                let mut tdt = Self::new("tdt", "int8", "features", path);
                tdt.files.extend([
                    ("encoder", format!("{dir}encoder-model.int8.onnx")),
                    ("decoder", format!("{dir}decoder_joint-model.int8.onnx")),
                    ("vocab", format!("{dir}vocab.txt")),
                ]);
                tdt
            }
            "config.json" if tagged("phonon") && tagged("en") => {
                let mut phonon = Self::new("phonon", "31m-en", "config", path);
                phonon.files.extend([
                    ("tokenizer", format!("{dir}tokenizer.json")),
                    ("weights", format!("{dir}model.safetensors")),
                ]);
                phonon
            }
            name if name.ends_with(".onnx")
                && name
                    .strip_prefix("silero_vad")
                    .is_some_and(|s| s.starts_with(['.', '_', '-'])) =>
            {
                Self::new("silero", "16k", "graph", path)
            }
            name if name.ends_with(".onnx")
                && (name == "model.onnx" || name.starts_with("model_")) =>
            {
                if tagged("voice-activity-detection") {
                    return Some(Self::new("silero", "16k", "graph", path));
                }
                let root = dir.strip_suffix("onnx/")?;
                if !root.is_empty() && !root.ends_with('/') {
                    return None;
                }
                if voices.is_empty() {
                    repo.kokoro_voices(root).next()?;
                } else if voices
                    .iter()
                    .any(|&(_, id)| !repo.kokoro_voices(root).any(|(speaker, _)| speaker == id))
                {
                    return None;
                }
                let mut kokoro = Self::new("kokoro", "en", "graph", path);
                kokoro
                    .files
                    .push(("tokenizer", format!("{root}tokenizer.json")));
                kokoro
            }
            _ => {
                let siblings = super::super::zipformer_siblings(path)?;
                let mut zipformer = Self::new("zipformer2", "int8", "encoder", path);
                zipformer.files.extend(siblings);
                zipformer
            }
        };
        export
            .files
            .iter()
            .all(|(_, p)| repo.contains(p))
            .then_some(export)
    }

    // The Hub's GGUF summary describes one file. Keep distinct directories, sizes and
    // fine-tunes separate, even when the repository advertises one architecture.
    fn qwen(repo: &Repo, path: &'a str, stem: &str) -> Option<Self> {
        let upper = stem.to_ascii_uppercase();
        let quant = ["Q4_K_M", "Q5_K_M", "Q8_0"].into_iter().find(|q| {
            upper
                .strip_suffix(q)
                .is_some_and(|p| p.is_empty() || p.ends_with(['-', '.', '_']))
        })?;
        let family =
            path[..path.len() - quant.len() - ".gguf".len()].trim_end_matches(['-', '.', '_']);
        let lower = family.to_ascii_lowercase();
        if lower
            .split(['-', '.', '_', '/', ' '])
            .any(|s| matches!(s, "ud" | "mmproj" | "imatrix" | "projector" | "adapter"))
        {
            return None;
        }
        let summary = repo.gguf.as_ref();
        let mut tokens = lower.split(['-', '_', '/', ' ']);
        match summary.and_then(|gguf| gguf.architecture.as_deref()) {
            Some("qwen35") => (),
            None if tokens.clone().any(|s| matches!(s, "qwen3.5" | "qwen35")) => (),
            _ => return None,
        }
        let size = tokens.find(|s| s.ends_with('b') && s.starts_with(|c: char| c.is_ascii_digit()));
        let variant = match size {
            Some("0.8b") => "0.8b",
            Some("2b") => "2b",
            Some("4b") if quant == "Q4_K_M" => "4b",
            Some("9b") if quant == "Q4_K_M" => "9b",
            Some(_) => return None,
            // A fine-tune can omit the size label. Use the Hub's parameter count
            // only as a hint for the reader, which still checks the actual tensors.
            None => match summary?.total? {
                750_000_000..850_000_000 => "0.8b",
                1_500_000_000..2_500_000_000 => "2b",
                3_800_000_000..4_600_000_000 if quant == "Q4_K_M" => "4b",
                8_500_000_000..9_500_000_000 if quant == "Q4_K_M" => "9b",
                _ => return None,
            },
        };
        let mut export = Self::new("qwen35", variant, "weights", path);
        export.quant = quant;
        export.family = Some(family);
        Some(export)
    }
}

pub(super) fn select<'a>(
    repo: &'a Repo,
    source: &Source,
    voices: &[(&str, &str)],
    choose: &mut Choose<'_>,
) -> Result<Export<'a>> {
    let mut options: Vec<_> = repo
        .paths()
        .filter_map(|path| Export::candidate(repo, path, voices))
        .filter(|e| e.files.iter().any(|(_, p)| source.matches(p)))
        .filter(|e| source.quant.as_ref().is_none_or(|q| e.quant == q))
        .filter(|e| voices.is_empty() || matches!(e.reader, "kokoro" | "phonon"))
        .collect();

    let first = options.first().ok_or_else(|| Invalid(
        "No compatible export. Select a supported file or complete bundle and check the quantization and voice.".into()
    ))?;
    if options.len() == 1 {
        return Ok(options.remove(0));
    }
    if first.family.is_some() && options.iter().all(|e| e.family == first.family) {
        let mut defaults = options
            .iter()
            .enumerate()
            .filter(|(_, e)| e.quant == "Q4_K_M");
        if let (Some((index, _)), None) = (defaults.next(), defaults.next()) {
            return Ok(options.remove(index));
        }
    }
    let voices: Vec<_> = voices
        .iter()
        .map(|&(label, id)| {
            if label == id {
                id.to_owned()
            } else {
                format!("{label}={id}")
            }
        })
        .collect();
    let choices: Vec<_> = options
        .iter()
        .map(|e| Choice {
            source: repo.source(&e.files[0].1),
            voices: voices.clone(),
        })
        .collect();
    let index = choose(&choices)?;
    ensure!(index < options.len(), "Invalid model choice.");
    Ok(options.swap_remove(index))
}

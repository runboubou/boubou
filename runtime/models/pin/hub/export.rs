use super::{Choice, Choose, Invalid, Repo, Source};
use anyhow::{Result, ensure};

const SEPARATORS: [char; 4] = ['-', '.', '_', ' '];

fn boundary(c: char) -> bool {
    c == '/' || SEPARATORS.contains(&c)
}

pub(super) struct Export<'a> {
    pub reader: &'static str,
    pub variant: &'static str,
    pub files: Vec<(&'static str, String)>,
    quant: Option<u32>,
    base: Option<&'a str>,
}

impl<'a> Export<'a> {
    fn new(reader: &'static str, variant: &'static str, role: &'static str, path: &str) -> Self {
        Self {
            reader,
            variant,
            files: vec![(role, path.into())],
            quant: None,
            base: None,
        }
    }

    fn candidate(
        repo: &Repo,
        path: &'a str,
        source: &Source,
        voices: &[(&str, &str)],
    ) -> Option<Self> {
        if let Some((base, label)) = split_gguf(path) {
            return Self::gguf(path, base, label, source);
        }
        let (dir, name) = path.split_at(path.rfind('/').map_or(0, |i| i + 1));
        if let Some((variant, quant)) = super::super::whisper_export(name) {
            let mut export = Self::new("whisper", variant, "weights", path);
            export.quant = Some(quant);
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

    // Keep the directory, size and fine-tune in the base. Only a quantization label is
    // stripped, so vendor mixes stay with their model without becoming its default.
    fn gguf(path: &'a str, base: &'a str, label: &str, source: &Source) -> Option<Self> {
        let lower = path.to_ascii_lowercase();
        // Only directories below the selected folder are discovery hints.
        let exact = path == source.path;
        let stem = &lower[..base.len()];
        let relative = if exact {
            stem.rsplit('/').next()?
        } else {
            stem.get(source.path.len()..)?
        };
        let tokens: Vec<_> = relative.split(boundary).collect();
        let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        if matches!(tokens[..], [.., part, "of", count] if number(part) && number(count))
            || tokens.iter().any(|t| matches!(*t, "mmproj" | "projector"))
        {
            return None;
        }
        if !exact {
            // A complete model can mention MTP, calibration or a merged
            // LoRA. Skip common companion filenames, not every occurrence.
            let name = lower.rsplit('/').next().unwrap();
            let first = name.split(SEPARATORS).next()?;
            let draft = matches!(first, "mtp" | "eagle3" | "dflash" | "dspark");
            let training_file = label.is_empty()
                && (matches!(first, "imatrix" | "lora")
                    || matches!(tokens[..], [.., "imatrix" | "lora"])
                    || matches!(tokens[..], [.., "lora", r] if r.strip_prefix('r').is_some_and(number)));
            if draft || training_file || tokens.contains(&"adapter") {
                return None;
            }
        }
        let mut export = Self::new("gguf", "", "weights", path);
        export.quant = file_type(label);
        export.base = Some(base);
        Some(export)
    }
}

/// The llama.h `general.file_type` for a conventional quantization name.
pub(super) fn file_type(label: &str) -> Option<u32> {
    let label = match label {
        "" => return None,
        s if s.eq_ignore_ascii_case("FP32") => "F32",
        s if s.eq_ignore_ascii_case("FP16") => "F16",
        other => other,
    };
    super::super::inspect::gguf::FILE_TYPES
        .iter()
        .position(|name| name.eq_ignore_ascii_case(label))
        .map(|id| id as u32)
}

/// Split a GGUF path into its model and longest trailing quantization label, if any.
pub(super) fn split_gguf(path: &str) -> Option<(&str, &str)> {
    let (stem, extension) = path.rsplit_once('.')?;
    if !extension.eq_ignore_ascii_case("gguf") {
        return None;
    }
    let start = std::iter::once(0)
        .chain(stem.match_indices(boundary).map(|(i, _)| i + 1))
        .find(|&i| stem.len() - i <= 24 && quant_label(&stem[i..]))
        .unwrap_or(stem.len());
    let (base, label) = stem.split_at(start);
    Some((base.trim_end_matches(SEPARATORS), label))
}

/// Recognize alternate quantizations without treating them as standard exports.
fn quant_label(label: &str) -> bool {
    let lower = label.to_ascii_lowercase();
    let mix = lower
        .split_once(SEPARATORS)
        .and_then(|(prefix, rest)| matches!(prefix, "ud" | "qad").then_some(rest))
        .unwrap_or(&lower);
    file_type(mix).is_some()
        || matches!(mix, "mxfp4" | "iq4_nl_4_4" | "iq4_nl_4_8" | "iq4_nl_8_8")
        || mix.split_once('_').is_some_and(|(bits, rest)| {
            matches!(bits.as_bytes(), [b'q', b'1'..=b'8'])
                && (rest == "k_p"
                    || rest
                        .split('_')
                        .all(|s| matches!(s, "k" | "s" | "m" | "l" | "xl" | "0" | "4" | "8")))
        })
}

pub(super) fn select<'a>(
    repo: &'a Repo,
    source: &Source,
    voices: &[(&str, &str)],
    choose: &mut Choose<'_>,
) -> Result<Export<'a>> {
    let mut options: Vec<_> = repo
        .paths()
        .filter_map(|path| Export::candidate(repo, path, source, voices))
        .filter(|e| e.files.iter().any(|(_, p)| source.matches(p)))
        .filter(|e| source.quant.is_none_or(|q| e.quant == Some(q)))
        .filter(|e| voices.is_empty() || matches!(e.reader, "kokoro" | "phonon"))
        .collect();

    let first = options.first().ok_or_else(|| Invalid(
        "No compatible export. Select a supported file or complete bundle and check the quantization and voice.".into()
    ))?;
    if options.len() == 1 {
        return Ok(options.remove(0));
    }
    if first.base.is_some() && options.iter().all(|e| e.base == first.base) {
        let mut defaults = options
            .iter()
            .enumerate()
            .filter(|(_, e)| e.quant == file_type("Q4_K_M"));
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

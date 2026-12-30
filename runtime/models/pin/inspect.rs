//! Check the bytes in the verified handles before storing a selection.
//! Workers repeat the relevant checks on their own handles before native load.
#[path = "../../../engines/llama/gguf.rs"]
pub(super) mod gguf;
#[path = "../../../engines/onnx/inspect.rs"]
mod onnx;
#[path = "../../../engines/pocket/phonon.rs"]
pub(super) mod phonon;
#[path = "../../../engines/whisper/ggml.rs"]
mod whisper;

use super::{Asset, Pin, hub};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{Read, Seek},
};

/// A refused layout has a different remedy from a damaged download.
#[derive(Debug)]
pub struct Incompatible;
impl std::fmt::Display for Incompatible {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The selected files do not match this reader")
    }
}
impl std::error::Error for Incompatible {}

pub(crate) fn files(
    pin: &Pin,
    files: &mut [(Asset<&str>, File)],
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let manifest = pin.record().manifest()?;
    let mut bytes = |i: usize| -> Result<Vec<u8>> {
        let (asset, file) = &mut files[i];
        let size = usize::try_from(asset.size)?;
        let mut data = Vec::new();
        data.try_reserve_exact(size)?;
        while data.len() < size {
            check()?;
            let n = (size - data.len()).min(1 << 20);
            let offset = data.len();
            data.resize(offset + n, 0);
            file.read_exact(&mut data[offset..])?;
        }
        file.rewind()?;
        Ok(data)
    };
    let graph = |file: &mut File, role: &str| {
        onnx::stream(file, role, check).or_else(|error| {
            check()?;
            Err(error).context(Incompatible)
        })
    };
    match manifest.reader.as_str() {
        "gguf" => {
            let layout = gguf::layout(&mut files[0].1).context(Incompatible)?;
            ensure!(layout.variant() == manifest.variant, Incompatible);
        }
        "qwen35" => {
            let quant = gguf::inspect(&mut files[0].1, &manifest.variant).context(Incompatible)?;
            ensure!(
                quant == super::quant(&manifest.files[0].path)?,
                Incompatible
            );
        }
        "whisper" => {
            let file = &mut files[0].1;
            let (_, precision) =
                whisper::scan(std::io::BufReader::new(&mut *file), &manifest.variant)
                    .context(Incompatible)?;
            file.rewind()?;
            if let Some((variant, kind)) = super::whisper_export(&manifest.files[0].path) {
                ensure!(
                    variant == manifest.variant && precision == kind,
                    Incompatible
                );
            }
        }
        "silero" => {
            graph(&mut files[0].1, "silero")?;
        }
        "tdt" => {
            let vocab = bytes(3)?;
            graph(&mut files[0].1, "features")?;
            graph(&mut files[1].1, "encoder")?;
            let joint = graph(&mut files[2].1, "decoder")?;
            onnx::vocabulary(joint, &vocab).context(Incompatible)?;
        }
        "zipformer2" => {
            onnx::zipformer_tokens(&bytes(3)?).context(Incompatible)?;
            graph(&mut files[0].1, "zipformer_encoder")?;
            graph(&mut files[1].1, "zipformer_decoder")?;
            graph(&mut files[2].1, "zipformer_joiner")?;
        }
        "kokoro" => {
            let (tokenizer, duplicate) = crate::parse_json(&bytes(1)?).context(Incompatible)?;
            ensure!(duplicate.is_none(), Incompatible);
            onnx::symbols(&tokenizer).context(Incompatible)?;
            onnx::styles(&bytes(2)?).context(Incompatible)?;
            graph(&mut files[0].1, "kokoro")?;
        }
        "phonon" => {
            hub::check_phonon_index(&bytes(3)?, &manifest.files[4..]).context(Incompatible)?;
            phonon::speaker(&bytes(4)?).context(Incompatible)?;
        }
        _ => bail!(Incompatible),
    }
    check()
}

pub(crate) fn speaker(reader: crate::models::catalog::Synth, data: &[u8]) -> Result<()> {
    use crate::models::catalog::Synth;
    match reader {
        Synth::Kokoro => onnx::styles(data).map(drop),
        Synth::Phonon => phonon::speaker(data),
        _ => bail!(Incompatible),
    }
    .context(Incompatible)
}

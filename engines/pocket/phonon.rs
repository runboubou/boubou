//! Phonon 31M English voices. Both the host and worker check the exact speaker data.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;

const MAX_HEADER: usize = 64 << 10;
const WIDTH: usize = 512;
const MAX_FRAMES: usize = 512;
pub const MAX_BYTES: usize = 8 + MAX_HEADER + MAX_FRAMES * WIDTH * size_of::<f32>();

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    speaker_wavs: Tensor,
    #[serde(rename = "__metadata__", default)]
    metadata: Metadata,
}

#[derive(Deserialize, Default)]
struct Metadata {
    sig: Option<String>,
    epoch: Option<String>,
    model_ext: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tensor {
    dtype: String,
    shape: [usize; 3],
    data_offsets: [usize; 2],
}

pub fn speaker(data: &[u8]) -> Result<()> {
    ensure!(data.len() <= MAX_BYTES, "Oversized Phonon speaker");
    let (prefix, bytes) = data
        .split_first_chunk::<8>()
        .context("Missing speaker header")?;
    let len = usize::try_from(u64::from_le_bytes(*prefix))?;
    ensure!(
        (1..=MAX_HEADER).contains(&len),
        "Invalid speaker header length"
    );
    let (header, payload) = bytes
        .split_at_checked(len)
        .context("Truncated speaker header")?;
    let Header {
        speaker_wavs,
        metadata,
    } = serde_json::from_slice(header)?;
    // The fixed base config names ba7a5a45@300. Some files split this tag.
    ensure!(
        metadata.model_ext.is_none_or(|s| s == "ba7a5a45@300")
            && metadata.sig.is_none_or(|s| s == "ba7a5a45")
            && metadata.epoch.is_none_or(|s| s == "300"),
        "Speaker belongs to a different Phonon base"
    );
    let [batch, width, frames] = speaker_wavs.shape;
    ensure!(
        batch == 1
            && width == WIDTH
            && (1..=MAX_FRAMES).contains(&frames)
            && speaker_wavs.dtype == "F32"
            && speaker_wavs.data_offsets == [0, payload.len()]
            && payload.len() == frames * WIDTH * size_of::<f32>()
            && payload
                .as_chunks::<4>()
                .0
                .iter()
                .all(|b| f32::from_le_bytes(*b).is_finite()),
        "Incompatible Phonon speaker"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_shape_and_origin_must_match_before_loading() {
        let file = |frames: usize, ext: &str| {
            let mut bytes = vec![0; frames * WIDTH * 4];
            let header = serde_json::to_vec(&serde_json::json!({
                "speaker_wavs":{"shape":[1,WIDTH,frames],"dtype":"F32","data_offsets":[0,bytes.len()]},
                "__metadata__":{"model_ext":ext}
            })).unwrap();
            let mut file = (header.len() as u64).to_le_bytes().to_vec();
            file.extend(header);
            file.append(&mut bytes);
            file
        };
        let valid = "ba7a5a45@300";
        assert!(speaker(&file(0, valid)).is_err());
        assert!(speaker(&file(1, "wrong")).is_err());
        assert!(speaker(&file(MAX_FRAMES + 1, valid)).is_err());
        let mut last = file(MAX_FRAMES, valid);
        assert!(speaker(&last).is_ok());
        last.truncate(last.len() - 4);
        last.extend(f32::NAN.to_le_bytes());
        assert!(speaker(&last).is_err());
    }
}

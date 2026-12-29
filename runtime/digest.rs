use anyhow::Result;
use sha2::{Digest, Sha256};
use std::io::Read;

pub(crate) fn sha256(reader: impl Read) -> Result<String> {
    hash(reader, &|| Ok(()))
}

pub(crate) fn hash(mut reader: impl Read, check: &dyn Fn() -> Result<()>) -> Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        check()?;
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hex(&hash.finalize()))
}

/// Lowercase hexadecimal, as used in SHA-256 manifests.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

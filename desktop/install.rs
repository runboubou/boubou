//! Installation checks common to the native installers. A normal launch
//! needs neither a network connection nor access to the release authority.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use boubou_runtime::{models::cache::account_root, sha256};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    time::Duration,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DOWNLOAD: &str =
    "This installer is no longer valid. Check runboubou.com/download for a new version.";
pub const VERIFY: &str = "BouBou could not verify this version. Check your connection or get a new installer at runboubou.com/download.";

/// A valid release offer excludes this installer. Retrying the same file won't help.
#[derive(Debug)]
pub struct Unavailable;

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(DOWNLOAD)
    }
}

/// A debug-only Velopack recovery test deliberately has no workers or signing
/// service. Neither an installed setting nor an invocation can select it.
#[cfg(windows)]
const SETUP_FIXTURE: bool = cfg!(debug_assertions) && option_env!("BOUBOU_SETUP_FIXTURE").is_some();

/// Called only by the candidate's bounded startup check. Never touch the
/// account's files, open a microphone, or ask for a model.
pub fn trial() -> Result<()> {
    let scratch = tempfile::tempdir()?;
    boubou_server::check_startup(scratch.path())?;
    #[cfg(windows)]
    if SETUP_FIXTURE {
        return Ok(());
    }
    boubou_runtime::verify_workers()
}

#[derive(Deserialize)]
struct Envelope {
    signed: String,
    signature: String,
}

#[derive(Deserialize)]
struct Offer {
    sequence: u64,
    version: String,
    artifacts: BTreeMap<String, Artifact>,
    withdrawn: Vec<String>,
}

#[derive(Deserialize)]
struct Artifact {
    sha256: String,
    /// Hash of the signed app executable (Mac), inventory (Linux) or Setup
    /// itself (Windows). This identifies the same bytes after extraction.
    payload_sha256: String,
}

#[cfg(target_os = "macos")]
const TARGET: &str = "macos-arm64";
#[cfg(target_os = "linux")]
const TARGET: &str = "linux-x64";
#[cfg(windows)]
const TARGET: &str = "windows-x64";

/// The caller holds the installation writer lock, and has verified the
/// contents of the staged tree. Trust is part of the build, not the download.
pub fn authorize(payload: &Path) -> Result<()> {
    #[cfg(windows)]
    if SETUP_FIXTURE {
        // The unsigned Setup test can withdraw its candidate while the trial runs.
        ensure!(
            !payload.with_extension("withdrawn").try_exists()?,
            Unavailable
        );
        return Ok(());
    }
    let key = option_env!("BOUBOU_RELEASE_KEY").context("Missing BouBou release key")?;
    let hash = sha256(File::open(payload)?)?;
    let bytes = offer()?;
    ensure!(bytes.len() <= 65536, "Invalid release metadata");
    verify(&bytes, &B64.decode(key)?, &hash, VERSION, &account_root()?)
}

fn offer() -> Result<Vec<u8>> {
    // Isolated installer tests use a local, signed offer. Neither command-line
    // options nor the environment of a running app can change the channel.
    #[cfg(debug_assertions)]
    if let Some(path) = option_env!("BOUBOU_TEST_OFFER") {
        return Ok(fs::read(path)?);
    }
    let response = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?
        .get("https://dl.runboubou.com/stable.json")
        .header("Cache-Control", "no-cache")
        .send()?
        .error_for_status()?;
    ensure!(
        response.status().is_success(),
        "Release metadata unavailable"
    );
    let mut bytes = Vec::new();
    response.take(65537).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn verify(bytes: &[u8], key: &[u8], hash: &str, version: &str, data: &Path) -> Result<()> {
    let envelope: Envelope = serde_json::from_slice(bytes)?;
    let signed = B64.decode(envelope.signed)?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&signed, &B64.decode(envelope.signature)?)
        .map_err(|_| anyhow::anyhow!("Invalid BouBou release signature"))?;
    let offer: Offer = serde_json::from_slice(&signed)?;
    ensure!(offer.sequence > 0, "Invalid release sequence");
    // Remember even a withdrawal. A previous offer must not become valid
    // again just because the new one has no download for this platform.
    let mut root = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut root, 0o700);
    root.recursive(true).create(data)?;
    ensure!(
        boubou_runtime::platform::files::is_folder(data)?,
        "Invalid BouBou data folder."
    );
    let record = data.join("release.json");
    if let Ok(meta) = record.symlink_metadata() {
        ensure!(
            meta.is_file() && boubou_runtime::platform::files::ordinary(&meta),
            "Invalid release record."
        );
    }
    let current = (offer.sequence, sha256(&signed[..])?);
    match fs::read(&record) {
        Ok(bytes) => {
            let previous: (u64, String) = serde_json::from_slice(&bytes)?;
            ensure!(
                previous.0 < current.0 || previous == current,
                "Stale release offer"
            );
            if previous != current {
                remember(&record, &current)?;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => remember(&record, &current)?,
        Err(e) => return Err(e.into()),
    }
    let artifact = offer.artifacts.get(TARGET).context(Unavailable)?;
    ensure!(
        offer.version == version
            && artifact.payload_sha256 == hash
            && (!cfg!(windows) || artifact.sha256 == hash)
            && !offer
                .withdrawn
                .iter()
                .any(|h| h == hash || h == &artifact.sha256),
        Unavailable
    );
    Ok(())
}

fn remember(path: &Path, record: &(u64, String)) -> Result<()> {
    let mut next = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    next.write_all(&serde_json::to_vec(record)?)?;
    next.as_file().sync_all()?;
    next.persist(path)?;
    #[cfg(unix)]
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;

    #[test]
    fn only_a_current_offer_authorizes_the_exact_payload_and_withdrawals_stick() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let key = Ed25519KeyPair::from_seed_unchecked(&[5; 32]).unwrap();
        let hash = "ab".repeat(32);
        let files = json!({ (TARGET): { "sha256": hash, "payload_sha256": hash } });
        let sign = |sequence: u64,
                    version: &str,
                    artifacts: &serde_json::Value,
                    withdrawn: &[&str]| {
            let offer = json!({
                "version": version, "sequence": sequence, "artifacts": artifacts, "withdrawn": withdrawn
            })
            .to_string();
            json!({"signed": B64.encode(&offer), "signature": B64.encode(key.sign(offer.as_bytes()))}).to_string()
        };
        let available = |sequence, version| sign(sequence, version, &files, &[]);
        let check = |offer: &str, payload: &str| {
            verify(
                offer.as_bytes(),
                key.public_key().as_ref(),
                payload,
                VERSION,
                dir.path(),
            )
        };
        let unavailable = |result: Result<()>| result.unwrap_err().is::<Unavailable>();
        let original = available(1, VERSION);
        assert!(!unavailable(verify(
            original.as_bytes(),
            &[0; 32],
            &hash,
            VERSION,
            dir.path()
        )));
        assert!(!unavailable(check(&available(0, VERSION), &hash)));
        assert!(unavailable(check(&original, "different")));
        check(&original, &hash)?;
        let withdrawal = sign(2, VERSION, &json!({}), &[&hash]);
        assert!(unavailable(check(&withdrawal, &hash)));
        assert!(!unavailable(check(&original, &hash)));
        assert!(!unavailable(check(&available(2, VERSION), &hash)));
        let revoked = sign(3, VERSION, &files, &[&hash]);
        assert!(unavailable(check(&revoked, &hash)));
        assert!(unavailable(check(&available(4, "99.0.0"), &hash)));
        Ok(())
    }

    /// The fixture is sealed by `.github/scripts/release_offer.py`.
    #[test]
    fn a_published_offer_authorizes_only_its_payload_and_version() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bytes = include_bytes!("../.github/fixtures/stable.json");
        let key = B64.decode(include_str!("../.github/fixtures/release-key.txt").trim())?;
        let envelope: Envelope = serde_json::from_slice(bytes)?;
        let offer: Offer = serde_json::from_slice(&B64.decode(envelope.signed)?)?;
        let hash = &offer.artifacts[TARGET].payload_sha256;
        let check = |hash: &str, version: &str| verify(bytes, &key, hash, version, dir.path());
        assert!(check(&"0".repeat(64), "1.2.3").is_err());
        assert!(check(hash, "1.2.4").is_err());
        check(hash, "1.2.3")
    }
}

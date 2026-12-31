//! Installation checks common to the native installers. A normal launch
//! needs neither a network connection nor access to the release authority.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use boubou_runtime::{models::cache::account_root, platform::files, sha256};
use ring::signature::{ED25519, UnparsedPublicKey};
use semver::Version;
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

impl std::error::Error for Unavailable {}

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
    /// Only updates download from here. Local installer checks omit both.
    #[serde(default)]
    url: String,
    #[serde(default)]
    size: u64,
    sha256: String,
    /// Hash of the signed app executable (Mac), inventory (Linux) or Setup
    /// itself (Windows). This identifies the same bytes after extraction.
    payload_sha256: String,
}

#[cfg(target_os = "macos")]
const TARGET: &str = "macos-arm64";
#[cfg(target_os = "macos")]
const INSTALLER: &str = "BouBou.dmg";
#[cfg(target_os = "linux")]
const TARGET: &str = "linux-x64";
#[cfg(target_os = "linux")]
const INSTALLER: &str = "BouBou-linux-x64.tar.gz";
#[cfg(windows)]
const TARGET: &str = "windows-x64";
#[cfg(windows)]
const INSTALLER: &str = "BouBou-Setup.exe";

/// A complete installer newer than this build, from the current signed offer.
#[derive(Debug)]
pub struct Update {
    pub version: Version,
    pub url: String,
    pub size: u64,
    /// Hash of the download itself.
    pub sha256: String,
    #[cfg(target_os = "linux")]
    pub payload_sha256: String,
}

/// Fetches the current offer. `None` when it has nothing newer for this
/// platform. Check again before activating a finished download.
pub fn update() -> Result<Option<Update>> {
    let key = release_key()?;
    let offer = accept(&offer(Duration::from_secs(3))?, &key, &account_root()?)?;
    newer(&offer, &Version::parse(VERSION)?)
}

fn newer(offer: &Offer, installed: &Version) -> Result<Option<Update>> {
    let version = Version::parse(&offer.version)?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty(),
        "Invalid stable version"
    );
    let Some(artifact) = offer.artifacts.get(TARGET) else {
        return Ok(None);
    };
    if version <= *installed || offer.withdraws(artifact) {
        return Ok(None);
    }
    let digest = |hash: &str| {
        hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    ensure!(
        artifact.url
            == format!(
                "https://dl.runboubou.com/{}/{version}/{INSTALLER}",
                std::env::consts::OS
            )
            && artifact.size > 0
            && digest(&artifact.sha256)
            && digest(&artifact.payload_sha256)
            && (!cfg!(windows) || artifact.sha256 == artifact.payload_sha256),
        "Invalid release download"
    );
    Ok(Some(Update {
        version,
        url: artifact.url.clone(),
        size: artifact.size,
        sha256: artifact.sha256.clone(),
        #[cfg(target_os = "linux")]
        payload_sha256: artifact.payload_sha256.clone(),
    }))
}

impl Offer {
    fn withdraws(&self, artifact: &Artifact) -> bool {
        self.withdrawn
            .iter()
            .any(|h| h == &artifact.payload_sha256 || h == &artifact.sha256)
    }
}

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
    let key = release_key()?;
    let hash = sha256(File::open(payload)?)?;
    verify(
        &offer(Duration::from_secs(15))?,
        &key,
        &hash,
        VERSION,
        &account_root()?,
    )
}

fn release_key() -> Result<Vec<u8>> {
    let key = option_env!("BOUBOU_RELEASE_KEY").context("Missing BouBou release key")?;
    Ok(B64.decode(key)?)
}

fn offer(timeout: Duration) -> Result<Vec<u8>> {
    // Isolated installer tests use a local, signed offer. Neither command-line
    // options nor the environment of a running app can change the channel.
    #[cfg(debug_assertions)]
    if let Some(path) = option_env!("BOUBOU_TEST_OFFER") {
        return Ok(fs::read(path)?);
    }
    let response = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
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
    let offer = accept(bytes, key, data)?;
    let artifact = offer.artifacts.get(TARGET).context(Unavailable)?;
    ensure!(
        offer.version == version
            && artifact.payload_sha256 == hash
            && (!cfg!(windows) || artifact.sha256 == hash)
            && !offer.withdraws(artifact),
        Unavailable
    );
    Ok(())
}

/// Checks the signature and refuses an offer older than any seen before.
fn accept(bytes: &[u8], key: &[u8], data: &Path) -> Result<Offer> {
    ensure!(bytes.len() <= 65536, "Invalid release metadata");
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
    // An installer and the running app can check at the same time. Hold this
    // only while comparing and replacing the record, never during a download.
    let lock = files::managed_file(&data.join("release.lock"), true)?;
    lock.lock()?;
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
    Ok(offer)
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
    use serde_json::{Value, json};
    use std::thread;

    fn key() -> Ed25519KeyPair {
        Ed25519KeyPair::from_seed_unchecked(&[5; 32]).unwrap()
    }

    fn seal(offer: &Value) -> String {
        let offer = offer.to_string();
        let signature = key().sign(offer.as_bytes());
        json!({"signed": B64.encode(&offer), "signature": B64.encode(signature)}).to_string()
    }

    #[test]
    fn only_a_current_offer_authorizes_the_exact_payload_and_withdrawals_stick() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let key = key();
        let hash = "ab".repeat(32);
        let files = json!({ (TARGET): { "sha256": hash, "payload_sha256": hash } });
        let sign = |sequence: u64, version: &str, artifacts: &Value, withdrawn: &[&str]| {
            seal(&json!({
                "version": version, "sequence": sequence, "artifacts": artifacts, "withdrawn": withdrawn
            }))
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

    #[test]
    fn a_published_offer_updates_only_older_versions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bytes = include_bytes!("../.github/fixtures/stable.json");
        let key = B64.decode(include_str!("../.github/fixtures/release-key.txt").trim())?;
        let offer = accept(bytes, &key, dir.path())?;
        let artifact = &offer.artifacts[TARGET];
        let update = newer(&offer, &Version::new(1, 2, 2))?.unwrap();
        assert_eq!(update.version, Version::new(1, 2, 3));
        assert_eq!(update.url, artifact.url);
        assert_eq!(update.size, artifact.size);
        assert_eq!(update.sha256, artifact.sha256);
        for installed in [Version::new(1, 2, 3), Version::new(1, 10, 0)] {
            assert!(newer(&offer, &installed)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn an_update_needs_a_complete_stable_download_that_was_not_withdrawn() -> Result<()> {
        let hash = "ab".repeat(32);
        let url = format!(
            "https://dl.runboubou.com/{}/2.0.0/{INSTALLER}",
            std::env::consts::OS
        );
        let good = json!({
            "version": "2.0.0", "sequence": 1, "withdrawn": [], "artifacts": {
                (TARGET): { "url": url, "size": 1, "sha256": hash, "payload_sha256": hash }
            }
        });
        let check = |path: &str, value: Value| -> Result<Option<Update>> {
            let mut offer = good.clone();
            *offer.pointer_mut(path).unwrap() = value;
            newer(&serde_json::from_value(offer)?, &Version::new(1, 0, 0))
        };
        assert!(check("/sequence", json!(2))?.is_some());
        assert!(check("/withdrawn", json!([hash]))?.is_none());
        assert!(check("/artifacts", json!({}))?.is_none());

        let artifact = format!("/artifacts/{TARGET}");
        let local = json!({ "sha256": hash, "payload_sha256": hash });
        for (path, value) in [
            ("/version".into(), json!("2.0.0-beta.1")),
            ("/version".into(), json!("2.0.1")),
            (artifact.clone(), local),
            (format!("{artifact}/url"), json!(format!("{url}?"))),
            (format!("{artifact}/size"), json!(0)),
            (format!("{artifact}/sha256"), json!("AB".repeat(32))),
            (format!("{artifact}/payload_sha256"), json!("ab")),
        ] {
            assert!(check(&path, value).is_err(), "{path}");
        }
        Ok(())
    }

    #[test]
    fn a_waiting_check_cannot_replace_a_newer_record() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lock = File::create(dir.path().join("release.lock"))?;
        lock.lock()?;
        let older = seal(&json!({
            "version": VERSION, "sequence": 1, "artifacts": {}, "withdrawn": []
        }));
        thread::scope(|scope| -> Result<()> {
            let check =
                scope.spawn(|| accept(older.as_bytes(), key().public_key().as_ref(), dir.path()));
            thread::sleep(Duration::from_millis(100));
            remember(&dir.path().join("release.json"), &(2, "newer".into()))?;
            drop(lock);
            let error = check.join().unwrap().err().unwrap();
            assert_eq!(error.to_string(), "Stale release offer");
            Ok(())
        })?;
        let record: (u64, String) =
            serde_json::from_slice(&fs::read(dir.path().join("release.json"))?)?;
        assert_eq!(record.0, 2);
        Ok(())
    }
}

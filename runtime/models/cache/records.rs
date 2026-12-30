//! Pin records by ID, so a host can find the exact files after a restart.
use super::{account, download, integrity, waiting};
use crate::{
    InferenceError,
    models::{
        catalog::Model,
        pin::{MAX_RECORD, Record, lower_hex, valid_id},
    },
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

const MAX_TOTAL: u64 = 16 << 20;
const ID_LEN: usize = 47;
const REF_LEN: usize = ID_LEN + 32; // bd1. ID and a checksum binding it to the name.
const MERGED: &str = "locks/account-records";

// Read-only commands must work before the first migration. Once collection
// finishes, an absent mapping can mean the user explicitly forgot it.
fn previous(root: &Path) -> Result<Vec<PathBuf>> {
    let stores = account::previous(root);
    if stores.is_empty() || root.join(MERGED).try_exists()? {
        return Ok(Vec::new());
    }
    let mut sources = Vec::new();
    for old in stores {
        let dir = old.join("records");
        // An optional, older store must not redirect or disable the current one.
        if !dir.is_dir() || integrity::safe_destination(&old, Path::new("records/new")).is_err() {
            continue;
        }
        let entries = match fs::read_dir(dir) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied => continue,
            other => other?,
        };
        for entry in entries {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| lower_hex(name, 64) || name_key(name).is_some())
                && entry.file_type()?.is_file()
            {
                sources.push(old);
                break;
            }
        }
    }
    Ok(sources)
}

fn read(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    download::open(path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == ErrorKind::PermissionDenied)
}

// An existing selection wins a conflict. A damaged copy cannot hide an
// intact one, even for a read-only command before migration.
fn readable(
    root: &Path,
    path: &Path,
    stores: &[PathBuf],
    valid: impl Fn(&[u8]) -> bool,
    limit: usize,
) -> Result<PathBuf> {
    let intact = |source: &Path| -> Result<bool> {
        match read(source, limit) {
            // Never overwrite an unreadable current choice with a legacy one.
            Err(e) if denied(&e) => Ok(source == path),
            bytes => Ok(valid(&bytes?)),
        }
    };
    let mut selected = path.to_owned();
    let relative = path.strip_prefix(root)?;
    for old in stores {
        let present = selected.try_exists()?;
        if present && intact(&selected)? {
            break;
        }
        if integrity::safe_destination(old, relative).is_err() {
            continue;
        }
        let source = old.join(relative);
        if source.try_exists()? && (!present || intact(&source)?) {
            selected = source;
        }
    }
    Ok(selected)
}

fn parse(id: &str, bytes: &[u8]) -> Result<Record> {
    let record = Record::parse(bytes)?;
    ensure!(record.id == id, "The record belongs to another model");
    Ok(record)
}

/// IDs are case sensitive, but some file systems are not. Name the file by the digest in hex.
fn location(root: &Path, id: &str) -> Result<PathBuf> {
    ensure!(valid_id(id), "Invalid model ID");
    let digest = URL_SAFE_NO_PAD.decode(&id["bd1.".len()..])?;
    let relative = Path::new("records").join(crate::digest::hex(&digest));
    integrity::safe_destination(root, &relative)?;
    Ok(root.join(relative))
}

/// Never writes, not even a lock. A rename publishes each record whole.
pub(crate) fn load(root: &Path, id: &str) -> Result<Record> {
    let path = readable(
        root,
        &location(root, id)?,
        &previous(root)?,
        |bytes| parse(id, bytes).is_ok(),
        MAX_RECORD,
    )?;
    match read(&path, MAX_RECORD).and_then(|bytes| parse(id, &bytes)) {
        Err(error) if error.is::<crate::models::pin::Incompatible>() => Err(error),
        result => result
            .context(InferenceError::MissingFiles)
            .with_context(|| {
                format!("The record of {id} is missing or corrupt. Prepare its original pin again.")
            }),
    }
}

// Use a versioned local reference to the exact pin. Older hosts can still
// read the original record, and forgetting a pin releases all its references.
fn probe_key(record: &Record) -> Result<Option<String>> {
    if record.manifest()?.reader != "gguf" {
        return Ok(None);
    }
    let digest = Sha256::new()
        .chain_update(b"gguf-probe")
        .chain_update(crate::protocol::llama::TEXT_VERSION.to_le_bytes())
        .chain_update(&record.id)
        .finalize();
    Ok(Some(crate::digest::hex(&digest)))
}

fn missing_probe(root: &Path, record: &Record) -> Result<Option<String>> {
    if let Some(key) = probe_key(record)?
        && target(root, &key)?.as_deref() != Some(&pointer(&key, &record.id))
    {
        return Ok(Some(key));
    }
    Ok(None)
}

pub(super) fn prepared(root: &Path, id: &str) -> Result<Record> {
    let record = load(root, id)?;
    ensure!(
        missing_probe(root, &record)?.is_none(),
        InferenceError::MissingFiles
    );
    Ok(record)
}

/// Include damaged records so their IDs can still be forgotten.
pub(crate) fn ids(root: &Path) -> Result<Vec<String>> {
    let mut ids = local_ids(root)?;
    for old in previous(root)? {
        ids.extend(local_ids(&old)?);
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

fn local_ids(root: &Path) -> Result<Vec<String>> {
    integrity::safe_destination(root, Path::new("records/new"))?;
    let dir = match fs::read_dir(root.join("records")) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut ids = Vec::new();
    for entry in dir {
        let entry = entry?;
        let name = entry.file_name();
        let Some(hex) = name.to_str().filter(|s| lower_hex(s, 64)) else {
            continue;
        };
        if entry.file_type()?.is_file() {
            let mut bytes = [0u8; 32];
            for (i, byte) in bytes.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16)?;
            }
            ids.push(format!("bd1.{}", URL_SAFE_NO_PAD.encode(bytes)));
        }
    }
    Ok(ids)
}

pub(crate) fn forget(root: &Path, id: &str, check: &dyn Fn() -> Result<()>) -> Result<()> {
    let path = location(root, id)?;
    ensure!(path.try_exists()?, "This cache has no record for {id}");
    let _lock = download::preparation(root, "records", check)?;
    let mut names = Vec::new();
    for entry in fs::read_dir(root.join("records"))? {
        check()?;
        let entry = entry?;
        if let Some(key) = entry.file_name().to_str().and_then(name_key)
            && entry.file_type()?.is_file()
            && target(root, key)?.as_deref() == Some(&pointer(key, id))
        {
            names.push(entry.path());
        }
    }
    // Release names first, so an interruption never leaves one without its record.
    for name in names {
        fs::remove_file(name).context("Cannot release a saved name")?;
    }
    fs::remove_file(path).context("Cannot remove this model record")
}

pub(super) fn name_key(file: &str) -> Option<&str> {
    file.strip_suffix(".ref").filter(|key| lower_hex(key, 64))
}

/// `key` is the SHA-256 of a normalized name or a local probe, in lowercase hex.
fn reference(root: &Path, key: &str) -> Result<PathBuf> {
    let relative = Path::new("records").join(format!("{key}.ref"));
    integrity::safe_destination(root, &relative)?;
    Ok(root.join(relative))
}

fn pointer(key: &str, id: &str) -> Vec<u8> {
    let check = Sha256::new().chain_update(key).chain_update(id).finalize();
    [id.as_bytes(), &check].concat()
}

/// Only an absent name is a cache miss. Keep the original bytes for a conditional write.
pub(crate) fn target(root: &Path, key: &str) -> Result<Option<Vec<u8>>> {
    let path = readable(
        root,
        &reference(root, key)?,
        &previous(root)?,
        |bytes| pointer_id(key, bytes).is_some(),
        REF_LEN,
    )?;
    path.try_exists()?.then(|| read(&path, REF_LEN)).transpose()
}

fn pointer_id<'a>(key: &str, bytes: &'a [u8]) -> Option<&'a str> {
    bytes
        .get(..ID_LEN)
        .and_then(|s| std::str::from_utf8(s).ok())
        .filter(|id| valid_id(id) && pointer(key, id) == bytes)
}

pub(crate) fn named(root: &Path, key: &str, bytes: &[u8]) -> Result<Record> {
    let id = pointer_id(key, bytes)
        .context(InferenceError::MissingFiles)
        .context("Damaged Hub name")?;
    load(root, id)
}

/// Preserve existing names on conflict. Both immutable IDs remain available.
/// Keep damaged IDs forgettable. Validation still happens on use.
pub(super) fn migrate(root: &Path, check: &dyn Fn() -> Result<()>) -> Result<()> {
    let old = previous(root)?;
    if old.is_empty() {
        return Ok(());
    }
    let wait = Duration::from_secs(300);
    let waiting = waiting(wait, check);
    let _sources = old
        .iter()
        .map(|dir| download::previous(dir, "records", &waiting))
        .collect::<Result<Vec<_>>>()?;
    let _writer = download::preparation(root, "records", &waiting)?;
    let marker = root.join(MERGED);
    if marker.try_exists()? {
        return Ok(());
    }
    // Plan both former stores before publishing either. File names can overlap
    // between them, and together they must obey the ordinary records limit.
    let mut entries = std::collections::BTreeMap::new();
    let mut stage = |path: PathBuf, valid: &dyn Fn(&[u8]) -> bool, limit: usize| -> Result<()> {
        check()?;
        let from = readable(root, &path, &old, valid, limit)?;
        if from != path {
            let size = from.symlink_metadata()?.len().min(limit as u64 + 1);
            entries.insert(path, (from, size));
        }
        Ok(())
    };
    for source in &old {
        for id in local_ids(source)? {
            stage(
                location(root, &id)?,
                &|bytes| parse(&id, bytes).is_ok(),
                MAX_RECORD,
            )?;
        }
        for entry in fs::read_dir(source.join("records"))? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(key) = name.to_str().and_then(name_key)
                && entry.file_type()?.is_file()
            {
                stage(
                    reference(root, key)?,
                    &|bytes| pointer_id(key, bytes).is_some(),
                    REF_LEN,
                )?;
            }
        }
    }
    let mut needed = 0u64;
    for (path, (_, size)) in &entries {
        let current = if path.try_exists()? {
            path.metadata()?.len()
        } else {
            0
        };
        needed = needed.saturating_add(size.saturating_sub(current));
    }
    if needed != 0
        && let Err(error) = check_total(root, needed, check)
    {
        ensure!(
            !error.is::<download::NoSpace>(),
            "The combined model records exceed 16 MiB. Use --cache-dir with the previous store to list and forget unused pins, then try again."
        );
        return Err(error);
    }
    for (path, (from, size)) in entries {
        check()?;
        let mut file = match download::open(&from) {
            // An unreadable old pin must not block startup or hide a healthy copy.
            // Preserve its ID for repair or explicit removal, never its contents.
            Err(e) if denied(&e) => {
                write(&path, &[], wait, check)?;
                continue;
            }
            file => file?,
        };
        let mut bytes = vec![0; size as usize];
        file.read_exact(&mut bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Never copy unrecognized content from an alias of a private file.
            if file.metadata()?.nlink() != 1 {
                let name = path.file_name().unwrap().to_str().unwrap();
                if !name_key(name).is_some_and(|key| pointer_id(key, &bytes).is_some())
                    && Record::parse(&bytes).is_err()
                {
                    bytes.clear();
                }
            }
        }
        write(&path, &bytes, wait, check)?;
    }
    check()?;
    fs::File::create_new(marker)?.sync_all()?;
    #[cfg(unix)]
    fs::File::open(root.join("locks"))?.sync_all()?;
    Ok(())
}

/// Compare under the record lock so a late first use or a slow pull cannot undo an update.
pub(crate) fn remember(
    root: &Path,
    key: &str,
    previous: Option<&[u8]>,
    id: &str,
    check: &dyn Fn() -> Result<()>,
) -> Result<()> {
    let next = pointer(key, id);
    if previous == Some(&next) && target(root, key)?.as_ref() == Some(&next) {
        return Ok(());
    }
    let wait = Duration::from_secs(300);
    let _writer = download::preparation(root, "records", &waiting(wait, check))?;
    check()?;
    let current = target(root, key)?;
    if current.as_ref() == Some(&next) {
        return Ok(());
    }
    ensure!(
        current.as_deref() == previous,
        "Another command changed this Hub name. Try again."
    );
    load(root, id)?;
    if current.is_none() {
        check_total(root, REF_LEN as u64, check)?;
    }
    write(&reference(root, key)?, &next, wait, check)
}

/// A preparation holds off cleanup from the first verification until publication.
/// An already valid mapping requires no writable lock or record directory.
pub(super) struct Pending<'a> {
    root: &'a Path,
    records: Vec<Record>,
    wait: Duration,
    _keep: Option<fs::File>,
}

impl<'a> Pending<'a> {
    pub(super) fn begin(
        root: &'a Path,
        models: &[Model],
        wait: Duration,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        let mut records: Vec<Record> = Vec::new();
        for pin in models.iter().filter_map(Model::pin) {
            if !records.iter().any(|r| r.id == pin.id) {
                records.push(pin.record());
            }
        }
        Self::new(root, records, wait, check)
    }

    fn new(
        root: &'a Path,
        records: Vec<Record>,
        wait: Duration,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<Self> {
        let keep = if records
            .iter()
            .all(|r| prepared(root, &r.id).is_ok_and(|stored| stored == *r))
        {
            None
        } else {
            for record in &records {
                record.manifest()?;
            }
            let guard = download::retain(root, &waiting(wait, check))?;
            check_room(root, &records, check)?;
            Some(guard)
        };
        Ok(Self {
            root,
            records,
            wait,
            _keep: keep,
        })
    }

    pub(super) fn publish(self, check: &dyn Fn() -> Result<()>) -> Result<()> {
        // Without the guard, a record found at the start can be gone by now.
        if self
            .records
            .iter()
            .all(|r| prepared(self.root, &r.id).is_ok())
        {
            return Ok(());
        }
        let _writer = download::preparation(self.root, "records", &waiting(self.wait, check))?;
        // The preflight did not reserve storage against other preparers.
        check()?;
        check_room(self.root, &self.records, check)?;
        for record in self.records {
            if load(self.root, &record.id).is_err() {
                let path = location(self.root, &record.id)?;
                write(&path, &serde_json::to_vec(&record)?, self.wait, check)?;
            }
            if let Some(key) = missing_probe(self.root, &record)? {
                let path = reference(self.root, &key)?;
                write(&path, &pointer(&key, &record.id), self.wait, check)?;
            }
        }
        Ok(())
    }
}

fn check_room(root: &Path, records: &[Record], check: &dyn Fn() -> Result<()>) -> Result<()> {
    let mut needed = 0u64;
    for record in records {
        // Corrupt entries can be repaired even when the store is full.
        if !location(root, &record.id)?.try_exists()? {
            needed += serde_json::to_vec(record)?.len() as u64;
        }
        if let Some(key) = probe_key(record)?
            && !reference(root, &key)?.try_exists()?
        {
            needed += REF_LEN as u64;
        }
    }
    if needed == 0 {
        return Ok(());
    }
    check_total(root, needed, check)
}

fn check_total(root: &Path, mut needed: u64, check: &dyn Fn() -> Result<()>) -> Result<()> {
    match fs::read_dir(root.join("records")) {
        Err(e) if e.kind() == ErrorKind::NotFound => (),
        entries => {
            for entry in entries? {
                check()?;
                let entry = entry?;
                if entry.file_name() != "new.part" {
                    match entry.metadata() {
                        // The preflight runs beside `forget`.
                        Err(e) if e.kind() == ErrorKind::NotFound => (),
                        meta => needed = needed.saturating_add(meta?.len()),
                    }
                }
            }
        }
    }
    ensure!(needed <= MAX_TOTAL, download::NoSpace::Records);
    Ok(())
}

/// Publish one entry whole. The caller holds the writer lock.
fn write(path: &Path, bytes: &[u8], wait: Duration, check: &dyn Fn() -> Result<()>) -> Result<()> {
    let dir = path.parent().context("Missing record directory")?;
    fs::create_dir_all(dir)?;
    let partial = dir.join("new.part");
    match fs::remove_file(&partial) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    download::check_space(dir, bytes.len() as u64)?;
    let mut options = fs::File::options();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.write(true).create_new(true).open(&partial)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    check()?;
    crate::platform::files::replace(&partial, path, &waiting(wait, check))?;
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::pin::{Manifest, Origin, Part};
    use std::thread;

    fn save(root: &Path, record: &Record, check: &dyn Fn() -> Result<()>) -> Result<()> {
        Pending::new(root, vec![record.clone()], Duration::MAX, check)?.publish(check)
    }

    fn record(size: u64) -> Record {
        Manifest {
            reader: "silero".into(),
            variant: "16k".into(),
            sources: vec![Origin {
                repo: "owner/vad".into(),
                revision: "a".repeat(40),
            }],
            files: vec![Part {
                role: "graph".into(),
                source: 0,
                path: "onnx/model.onnx".into(),
                size,
                sha256: "b".repeat(64),
            }],
            voices: Vec::new(),
        }
        .record()
        .unwrap()
    }

    fn root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("boubou-records-{name}-{}", std::process::id()))
    }

    fn stored(root: &Path) -> Vec<PathBuf> {
        fs::read_dir(root.join("records"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    #[test]
    fn an_older_probe_keeps_the_pin_but_cannot_establish_readiness() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let record = crate::test_support::gguf().record()?;
        let model = record.model(None, None)?;
        let files = super::super::Inventory::new(root);
        let path = location(&files.root, &record.id)?;
        fs::create_dir_all(path.parent().unwrap())?;
        let original = serde_json::to_vec_pretty(&record)?;
        fs::write(&path, &original)?;
        assert_eq!(load(&files.root, &record.id)?, record);
        assert!(files.check_probe(&model).is_err());
        let check = || Ok(());
        let key = probe_key(&record)?.unwrap();
        let space = MAX_TOTAL - original.len() as u64 - REF_LEN as u64;
        let filler = fs::File::create(files.root.join("records/filler"))?;
        filler.set_len(space + 1)?;
        assert!(
            save(&files.root, &record, &check)
                .unwrap_err()
                .is::<download::NoSpace>()
        );
        assert!(target(&files.root, &key)?.is_none());
        filler.set_len(space)?;
        save(&files.root, &record, &check)?;
        files.check_probe(&model)?;
        fs::write(reference(&files.root, &key)?, vec![0; REF_LEN])?;
        assert!(files.check_probe(&model).is_err());
        save(&files.root, &record, &check)?;
        files.check_probe(&model)?;
        assert_eq!(fs::read(&path)?, original);
        forget(&files.root, &record.id, &check)?;
        assert!(target(&files.root, &key)?.is_none());
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn forgetting_is_explicit_and_only_removes_the_chosen_record() -> Result<()> {
        let root = root("forget");
        let (one, two) = (record(1), record(2));
        let check = || Ok(());
        save(&root, &one, &check)?;
        save(&root, &two, &check)?;
        let active = load(&root, &one.id)?;
        assert_eq!(ids(&root)?.len(), 2);
        assert!(forget(&root, "../wrong", &check).is_err());
        assert!(forget(&root, &one.id, &|| Err(crate::Cancelled.into())).is_err());
        assert_eq!(load(&root, &one.id)?, one);
        forget(&root, &one.id, &check)?;
        assert!(load(&root, &one.id).is_err());
        assert_eq!(ids(&root)?, std::slice::from_ref(&two.id));
        assert_eq!(load(&root, &two.id)?, two);
        assert_eq!(active.manifest()?, one.manifest()?);
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn late_writers_cannot_undo_an_update_or_forget() -> Result<()> {
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let cache = root("names");
        let root = cache.join("qwen");
        let [name, other] = ["a", "c"].map(|c| c.repeat(64));
        let (one, two) = (record(1), record(2));
        let check = || Ok(());
        let read = || target(&root, &name);
        let first = read()?;
        assert!(first.is_none() && !root.exists());
        assert!(remember(&root, &name, None, &one.id, &check).is_err());

        save(&root, &one, &check)?;
        save(&root, &two, &check)?;
        remember(&root, &name, None, &one.id, &check)?;
        remember(&root, &other, None, &one.id, &check)?;
        let old = read()?.unwrap();
        let update = |id: &str, check: &dyn Fn() -> Result<()>| {
            remember(&root, &name, Some(&old), id, check)
        };
        let cancelled = || Err(crate::Cancelled.into());
        assert!(update(&two.id, &cancelled).is_err());
        assert_eq!(named(&root, &name, &read()?.unwrap())?, one);
        update(&two.id, &check)?;
        assert!(update(&one.id, &check).is_err());
        assert!(remember(&root, &name, first.as_deref(), &one.id, &check).is_err());
        assert_eq!(named(&root, &name, &read()?.unwrap())?, two);
        assert_eq!(ids(&root)?.len(), 2);

        forget(&root, &one.id, &check)?;
        assert!(target(&root, &other)?.is_none());
        assert_eq!(named(&root, &name, &read()?.unwrap())?, two);
        forget(&root, &two.id, &check)?;
        assert!(update(&two.id, &check).is_err());
        assert!(read()?.is_none());

        let user = root.join("records/notes.ref");
        fs::write(&user, "keep")?;
        fs::write(reference(&root, &name)?, b"damaged")?;
        crate::models::cache::remove_models(&cache)?;
        assert_eq!(stored(&root), [user]);
        fs::remove_dir_all(cache)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn account_migration_keeps_both_choices_and_cannot_undo_forget() -> Result<()> {
        let Some(home) = crate::test_support::isolated_host()? else {
            return Ok(());
        };
        let cache = account::account_root()?;
        let root = cache.join("qwen");
        let old = dirs::cache_dir().unwrap().join("boubou/qwen");
        assert!(cache.starts_with(&home) && old.starts_with(&home));
        let check = || Ok(());
        let (one, two, damaged) = (record(1), record(2), record(3));
        let [name, conflict, broken, repair] = ["a", "b", "c", "d"].map(|c| c.repeat(64));
        save(&root, &two, &check)?;
        remember(&root, &conflict, None, &two.id, &check)?;
        fs::create_dir_all(&old)?;
        std::os::unix::fs::symlink(root.join("records"), old.join("records"))?;
        account::migrate(&cache, &check)?;
        assert!(!root.join(MERGED).exists());
        fs::remove_file(old.join("records"))?;
        save(&old, &one, &check)?;
        for key in [&name, &conflict, &repair] {
            remember(&old, key, None, &one.id, &check)?;
        }
        let original = serde_json::to_vec_pretty(&one)?;
        fs::write(location(&old, &one.id)?, &original)?;
        fs::write(location(&old, &damaged.id)?, b"broken")?;
        fs::write(reference(&old, &broken)?, b"unknown")?;
        fs::write(old.join("records/notes"), b"keep")?;
        fs::write(old.join("api-key"), b"keep")?;
        let link = location(&old, &record(4).id)?;
        std::os::unix::fs::symlink(old.join("api-key"), &link)?;
        let lookup = |store: &Path, key: &str| named(store, key, &target(store, key)?.unwrap());
        assert_eq!(lookup(&root, &name)?, one);
        assert_eq!(ids(&root)?.len(), 3);
        assert!(!location(&root, &one.id)?.exists());
        assert!(!reference(&root, &name)?.exists());

        fs::write(location(&root, &one.id)?, b"broken")?;
        fs::write(reference(&root, &repair)?, pointer(&name, &two.id))?;
        assert_eq!(lookup(&root, &repair)?, one);

        use std::os::unix::fs::PermissionsExt;
        let current = reference(&root, &conflict)?;
        fs::set_permissions(&current, fs::Permissions::from_mode(0o000))?;
        let unreadable = record(5).id;
        let hidden = location(&old, &unreadable)?;
        fs::write(&hidden, b"private")?;
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000))?;
        let filler = root.join("records/filler");
        fs::File::create(&filler)?.set_len(MAX_TOTAL)?;
        let error = account::migrate(&cache, &check).unwrap_err();
        assert!(error.to_string().contains("--cache-dir"));
        assert!(!root.join(MERGED).exists());
        assert_eq!(lookup(&root, &name)?, one);
        fs::remove_file(filler)?;
        assert!(
            account::migrate(&cache, &|| Err(crate::Cancelled.into()))
                .unwrap_err()
                .is::<crate::Cancelled>()
        );
        assert!(!root.join(MERGED).exists());
        thread::scope(|scope| -> Result<()> {
            let first = scope.spawn(|| account::migrate(&cache, &check));
            account::migrate(&cache, &check)?;
            first.join().unwrap()
        })?;
        fs::set_permissions(&current, fs::Permissions::from_mode(0o600))?;
        assert_eq!(lookup(&root, &name)?, one);
        assert_eq!(lookup(&root, &conflict)?, two);
        assert!(lookup(&root, &broken).is_err());
        assert_eq!(lookup(&root, &repair)?, one);
        assert_eq!(fs::read(location(&root, &one.id)?)?, original);
        assert_eq!(target(&root, &broken)?.unwrap(), b"unknown");
        assert_eq!(fs::read(location(&root, &damaged.id)?)?, b"broken");
        assert!(!location(&root, &record(4).id)?.exists());
        assert!(load(&root, &damaged.id).is_err());
        assert!(!root.join("records/notes").exists() && !root.join("api-key").exists());
        if fs::File::open(&hidden).is_err() {
            assert!(fs::read(location(&root, &unreadable)?)?.is_empty());
        }
        forget(&root, &unreadable, &check)?;
        forget(&root, &damaged.id, &check)?;
        forget(&root, &one.id, &check)?;
        account::migrate(&cache, &check)?;
        assert_eq!(ids(&root)?, [two.id]);
        assert!(target(&root, &name)?.is_none());
        assert!(load(&root, &one.id).is_err());
        assert_eq!(lookup(&old, &name)?, one);
        assert_eq!(lookup(&old, &conflict)?, one);
        Ok(())
    }

    #[test]
    fn a_damaged_or_misdirected_name_can_be_repaired_in_a_full_store() -> Result<()> {
        let root = root("damaged-name");
        let first = record(1);
        let name = "a".repeat(64);
        let check = || Ok(());
        save(&root, &first, &check)?;
        fs::File::create(root.join("records/filler"))?.set_len(MAX_TOTAL)?;
        let path = reference(&root, &name)?;
        for damaged in [
            vec![],
            vec![0; REF_LEN + 2],
            pointer("another", &first.id),
            pointer(&name, &record(2).id),
        ] {
            fs::write(&path, damaged)?;
            let old = target(&root, &name)?.unwrap();
            assert!(named(&root, &name, &old).is_err());
            remember(&root, &name, Some(&old), &first.id, &check)?;
            assert_eq!(named(&root, &name, &target(&root, &name)?.unwrap())?, first);
        }
        let error = remember(&root, &"c".repeat(64), None, &first.id, &check).unwrap_err();
        assert!(error.is::<download::NoSpace>());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn a_record_removed_during_preparation_is_stored_again() -> Result<()> {
        // A concurrent fork can keep the just-released writer locked until exec.
        #[cfg(unix)]
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let root = root("removed");
        let first = record(1);
        let check = || Ok(());
        save(&root, &first, &check)?;
        let pending = Pending::new(&root, vec![first.clone()], Duration::ZERO, &check)?;
        forget(&root, &first.id, &check)?;
        pending.publish(&check)?;
        assert_eq!(load(&root, &first.id)?, first);
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn a_record_forgotten_during_the_room_check_frees_its_space() -> Result<()> {
        #[cfg(unix)]
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let root = root("freed");
        let old = record(1);
        save(&root, &old, &|| Ok(()))?;
        let forgetting = || match load(&root, &old.id) {
            Ok(_) => forget(&root, &old.id, &|| Ok(())),
            Err(_) => Ok(()),
        };
        Pending::new(&root, vec![record(2)], Duration::ZERO, &forgetting)?.publish(&|| Ok(()))?;
        assert_eq!(ids(&root)?, [record(2).id]);
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn stores_once_and_reads_without_writing() -> Result<()> {
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let root = root("store");
        let first = record(1);
        let missing = load(&root, &first.id).unwrap_err();
        assert!(matches!(
            missing.downcast_ref(),
            Some(InferenceError::MissingFiles)
        ));
        assert!(load(&root, "bd1.../../outside").is_err());
        let mut mismatched = first.clone();
        mismatched.id = record(2).id;
        assert!(save(&root, &mismatched, &|| Ok(())).is_err());
        assert!(!root.exists());

        save(&root, &first, &|| Ok(()))?;
        let [path] = &stored(&root)[..] else {
            panic!("expected one record")
        };
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name.len() == 64 && !name.contains(|c: char| c.is_ascii_uppercase()));

        // A cleanup holds the whole cache. Reuse needs no lock, a new record waits.
        let cleanup = download::preparation_lock(&root)?;
        assert_eq!(load(&root, &first.id)?, first);
        let cancelled = || Err(crate::Cancelled.into());
        save(&root, &first, &cancelled)?;
        let error = save(&root, &record(2), &cancelled).unwrap_err();
        assert!(error.is::<crate::Cancelled>());
        assert_eq!(stored(&root).len(), 1);
        drop(cleanup);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn a_full_store_repairs_records_but_refuses_new_ones() -> Result<()> {
        let root = root("full");
        let first = record(1);
        save(&root, &first, &|| Ok(()))?;
        let path = stored(&root).remove(0);
        let filler = fs::File::create(root.join("records/filler"))?;
        filler.set_len(MAX_TOTAL)?;
        let oversized = vec![b' '; MAX_RECORD + 1];
        let other = serde_json::to_vec(&record(2))?;
        for damaged in [&b""[..], b"{\"id\":", &other, &oversized] {
            fs::write(&path, damaged)?;
            assert!(load(&root, &first.id).is_err());
            // An interrupted write neither blocks a repair nor counts as storage.
            fs::write(root.join("records/new.part"), &oversized)?;
            save(&root, &first, &|| Ok(()))?;
            assert_eq!(load(&root, &first.id)?, first);
            assert_eq!(stored(&root).len(), 2);
        }
        assert!(save(&root, &record(2), &|| Ok(())).is_err());

        // Two writers compete for room that fits one record.
        let size = path.metadata()?.len();
        filler.set_len(MAX_TOTAL - 2 * size)?;
        drop(filler);
        let request = Pending::new(
            &root,
            vec![record(2), record(3)],
            Duration::ZERO,
            &|| Ok(()),
        );
        assert!(request.err().unwrap().is::<download::NoSpace>());
        let saved = thread::scope(|scope| {
            [2, 3]
                .map(|n| {
                    scope.spawn({
                        let root = &root;
                        move || save(root, &record(n), &|| Ok(()))
                    })
                })
                .map(|writer| writer.join().unwrap().is_ok())
        });
        assert_eq!(saved.iter().filter(|&&ok| ok).count(), 1);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn publishing_observes_the_writer_deadline_and_checks_space_again() -> Result<()> {
        #[cfg(unix)]
        if crate::test_support::passed_alone() {
            return Ok(());
        }
        let root = root("writer");
        let begin = || Pending::new(&root, vec![record(1)], Duration::ZERO, &|| Ok(()));
        let first = begin()?;
        let writer = download::preparation(&root, "records", &|| Ok(()))?;
        let error = first.publish(&|| Ok(())).unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(crate::Unavailable::Busy)
        ));
        drop(writer);

        let second = begin()?;
        fs::create_dir(root.join("records"))?;
        fs::File::create(root.join("records/filler"))?.set_len(MAX_TOTAL)?;
        assert!(
            second
                .publish(&|| Ok(()))
                .unwrap_err()
                .is::<download::NoSpace>()
        );
        assert!(load(&root, &record(1).id).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn concurrent_writers_never_expose_a_partial_record() -> Result<()> {
        let root = root("concurrent");
        let records: Vec<_> = (1..5).map(record).collect();
        thread::scope(|scope| {
            for turn in 0..16 {
                let (root, records) = (&root, &records);
                scope.spawn(move || {
                    for step in 0..records.len() {
                        let record = &records[(turn + step) % records.len()];
                        save(root, record, &|| Ok(())).unwrap();
                        assert_eq!(&load(root, &record.id).unwrap(), record);
                    }
                });
            }
        });
        assert_eq!(stored(&root).len(), records.len());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn links_never_redirect_a_read_or_write() -> Result<()> {
        use std::os::unix::fs::symlink;
        let root = root("links");
        let first = record(1);
        save(&root, &first, &|| Ok(()))?;
        let path = stored(&root).remove(0);
        let outside = root.join("outside");
        fs::rename(&path, &outside)?;
        let original = fs::read(&outside)?;

        symlink(&outside, root.join("records/new.part"))?;
        save(&root, &first, &|| Ok(()))?;
        assert!(path.symlink_metadata()?.is_file());

        fs::write(&outside, "private")?;
        fs::remove_file(&path)?;
        symlink(&outside, &path)?;
        assert!(load(&root, &first.id).is_err());
        assert!(save(&root, &first, &|| Ok(())).is_err());
        assert_eq!(fs::read(&outside)?, b"private");

        fs::remove_file(&path)?;
        fs::write(&path, &original)?;
        let name = "a".repeat(64);
        fs::write(&outside, &first.id)?;
        let link = root.join(format!("records/{name}.ref"));
        symlink(&outside, &link)?;
        assert!(target(&root, &name).is_err());
        assert!(remember(&root, &name, None, &first.id, &|| Ok(())).is_err());
        forget(&root, &first.id, &|| Ok(()))?;
        assert!(link.symlink_metadata()?.is_symlink());
        assert_eq!(fs::read(&outside)?, first.id.as_bytes());
        save(&root, &first, &|| Ok(()))?;
        fs::rename(root.join("records"), root.join("moved"))?;
        symlink("moved", root.join("records"))?;
        assert!(load(&root, &first.id).is_err());
        assert!(save(&root, &first, &|| Ok(())).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}

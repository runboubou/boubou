//! The files of one Linux release, listed in the `inventory.json` that `stage.py` writes.
//!
//! Only listed files are read, copied or deleted, and no link inside a release is followed.

use anyhow::{Context, Result, ensure};
use boubou_runtime::sha256;
use semver::Version;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    io::{self, ErrorKind},
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

const INVENTORY: &str = "inventory.json";

#[derive(Clone)]
pub(super) struct Inventory {
    pub version: Version,
    /// SHA-256 of `inventory.json`, which identifies the whole release.
    pub digest: String,
    files: BTreeMap<String, String>,
}

/// Unknown fields are ignored, so an earlier installer can still read a later release.
#[derive(Deserialize)]
struct Manifest {
    version: String,
    files: BTreeMap<String, String>,
}

impl Inventory {
    /// Checks the list itself. Call `verify` for the files.
    pub(super) fn read(folder: &Path) -> Result<Self> {
        let bytes = fs::read(ordinary(folder, INVENTORY)?)?;
        let Manifest { version, files } =
            serde_json::from_slice(&bytes).context("Invalid inventory.json")?;
        for (name, hash) in &files {
            ensure!(
                name.split('/').all(|part| !matches!(part, "" | "." | ".."))
                    && hash.len() == 64
                    && hash
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
                "Invalid inventory.json entry {name:?}"
            );
        }
        for name in ["BouBou", "boubou-cli"] {
            ensure!(
                files.contains_key(name),
                "inventory.json does not list {name}"
            );
        }
        Ok(Self {
            version: Version::parse(&version).context("Invalid inventory.json version")?,
            digest: sha256(&bytes[..])?,
            files,
        })
    }

    /// Unlisted files are allowed.
    pub(super) fn verify(&self, folder: &Path) -> Result<()> {
        for (name, hash) in self.entries() {
            self.check(folder, name, hash)?;
        }
        Ok(())
    }

    pub(super) fn check_host(&self, folder: &Path) -> Result<()> {
        self.check(folder, "BouBou", &self.files["BouBou"])
    }

    fn check(&self, folder: &Path, name: &str, hash: &str) -> Result<()> {
        let path = ordinary(folder, name)?;
        ensure!(
            sha256(File::open(&path)?)? == hash,
            "{} has changed",
            path.display()
        );
        ensure!(
            !is_program(name) || path.metadata()?.mode() & 0o100 != 0,
            "{} is not executable",
            path.display()
        );
        Ok(())
    }

    /// Fills an empty folder that only this user can change. It is verified and on disk on return.
    /// After an error the caller discards it.
    pub(super) fn copy(&self, source: &Path, target: &Path) -> Result<()> {
        ensure!(
            fs::read_dir(target)?.next().is_none(),
            "{} is not empty",
            target.display()
        );
        for (name, _) in self.entries() {
            let mut from = File::open(ordinary(source, name)?)?;
            let path = target.join(name);
            DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(path.parent().unwrap())?;
            let mut to = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(if is_program(name) { 0o755 } else { 0o644 })
                .open(path)?;
            io::copy(&mut from, &mut to)?;
        }
        self.verify(target)?;
        // One call covers hundreds of license files and their folders.
        if unsafe { libc::syncfs(File::open(target)?.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    /// Deletes listed files that still have their listed contents, then folders left empty.
    /// The inventory goes last, so an interrupted removal can be repeated.
    pub(super) fn remove(&self, folder: &Path) -> Result<()> {
        ensure!(
            folder.symlink_metadata()?.is_dir(),
            "{} is not a folder",
            folder.display()
        );
        for (name, hash) in &self.files {
            delete(folder, name, hash)?;
        }
        let folders: BTreeSet<&Path> = self
            .files
            .keys()
            .flat_map(|name| Path::new(name).ancestors().skip(1))
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        // A parent sorts before its contents.
        for name in folders.into_iter().rev() {
            if let Some((path, meta)) = find(folder, name)?
                && meta.is_dir()
            {
                remove_empty(&path)?;
            }
        }
        delete(folder, INVENTORY, &self.digest)?;
        Ok(remove_empty(folder)?)
    }

    fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        let files = self
            .files
            .iter()
            .map(|(name, hash)| (name.as_str(), hash.as_str()));
        // A stopped copy still has a verifiable list of its own files.
        std::iter::once((INVENTORY, self.digest.as_str())).chain(files)
    }
}

/// `stage.py` puts the desktop, the CLI and every worker directly in the release folder.
fn is_program(name: &str) -> bool {
    name == "BouBou" || (name.starts_with("boubou-") && !name.contains('/'))
}

/// `None` if nothing is there or a parent inside `folder` is a link.
fn find(folder: &Path, name: &Path) -> io::Result<Option<(PathBuf, Metadata)>> {
    let path = folder.join(name);
    let mut parents = path
        .ancestors()
        .skip(1)
        .take_while(|parent| *parent != folder);
    if parents.any(Path::is_symlink) {
        return Ok(None);
    }
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some((path, meta))),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(e),
    }
}

fn ordinary(folder: &Path, name: &str) -> Result<PathBuf> {
    find(folder, Path::new(name))?
        .filter(|(_, meta)| meta.is_file())
        .map(|(path, _)| path)
        .with_context(|| format!("{} is missing or a link", folder.join(name).display()))
}

fn delete(folder: &Path, name: &str, hash: &str) -> Result<()> {
    if let Some((path, meta)) = find(folder, Path::new(name))?
        && meta.is_file()
        && sha256(File::open(&path)?)? == hash
    {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn remove_empty(folder: &Path) -> io::Result<()> {
    match fs::remove_dir(folder) {
        Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const LICENSE: &str = "licenses/dependencies/a-1.0.0/LICENSE";
    const FILES: [&str; 5] = ["BouBou", "boubou-cli", "boubou-onnx", "boubou.png", LICENSE];

    fn release() -> (tempfile::TempDir, PathBuf, Inventory) {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("José release");
        fs::create_dir_all(folder.join(LICENSE).parent().unwrap()).unwrap();
        let mut files = BTreeMap::new();
        for name in FILES {
            fs::write(folder.join(name), name).unwrap();
            let mode = if is_program(name) { 0o755 } else { 0o644 };
            fs::set_permissions(folder.join(name), fs::Permissions::from_mode(mode)).unwrap();
            files.insert(name, sha256(name.as_bytes()).unwrap());
        }
        let manifest = json!({"version": "1.2.3-beta.4", "files": files});
        fs::write(folder.join(INVENTORY), manifest.to_string()).unwrap();
        let inventory = Inventory::read(&folder).unwrap();
        (root, folder, inventory)
    }

    #[test]
    fn rejects_unsafe_or_incomplete_lists() {
        let folder = tempfile::tempdir().unwrap();
        let read = |version: &str, name: &str, hash: &str| {
            let good = "0".repeat(64);
            let manifest = json!({"version": version, "later": 1,
                "files": {"BouBou": good, "boubou-cli": good, name: hash}});
            fs::write(folder.path().join(INVENTORY), manifest.to_string()).unwrap();
            Inventory::read(folder.path())
        };
        let hash = "a1".repeat(32);
        read("1.0.0", "licenses/a", &hash).unwrap();
        for name in [
            "",
            "/etc/a",
            "../a",
            "licenses/../../a",
            "./a",
            "licenses//a",
            "a/",
        ] {
            assert!(read("1.0.0", name, &hash).is_err(), "{name}");
        }
        for hash in ["a1", &"A1".repeat(32), &"é".repeat(32)] {
            assert!(read("1.0.0", "a", hash).is_err(), "{hash}");
        }
        assert!(read("1.0", "a", &hash).is_err());
        fs::write(
            folder.path().join(INVENTORY),
            r#"{"version":"1.0.0","files":{}}"#,
        )
        .unwrap();
        assert!(Inventory::read(folder.path()).is_err());
    }

    #[test]
    fn copies_only_listed_files() {
        let (root, source, inventory) = release();
        fs::write(source.join("notes"), "mine").unwrap();
        let target = root.path().join("target");
        fs::create_dir(&target).unwrap();
        inventory.copy(&source, &target).unwrap();
        let copied = Inventory::read(&target).unwrap();
        assert_eq!(copied.version, Version::parse("1.2.3-beta.4").unwrap());
        assert_eq!(
            copied.digest,
            sha256(File::open(source.join(INVENTORY)).unwrap()).unwrap()
        );
        assert!(!target.join("notes").exists());
        assert_eq!(
            target.join("boubou.png").metadata().unwrap().mode() & 0o111,
            0
        );
        // Never into a folder that already has contents.
        assert!(inventory.copy(&source, &target).is_err());
    }

    #[test]
    fn damage_and_links_fail_verification_and_copying() {
        type Damage = fn(&Path);
        let damages: [Damage; 4] = [
            |folder| fs::write(folder.join("boubou-onnx"), "changed").unwrap(),
            |folder| fs::remove_file(folder.join(LICENSE)).unwrap(),
            |folder| {
                fs::rename(folder.join("BouBou"), folder.join("moved")).unwrap();
                symlink("moved", folder.join("BouBou")).unwrap();
            },
            |folder| {
                fs::rename(folder.join("licenses"), folder.join("moved")).unwrap();
                symlink("moved", folder.join("licenses")).unwrap();
            },
        ];
        for (index, damage) in damages.into_iter().enumerate() {
            let (root, folder, inventory) = release();
            inventory.verify(&folder).unwrap();
            damage(&folder);
            assert!(inventory.verify(&folder).is_err(), "{index}");
            let target = root.path().join("target");
            fs::create_dir(&target).unwrap();
            assert!(inventory.copy(&folder, &target).is_err(), "{index}");
        }
        let (_root, folder, inventory) = release();
        let worker = folder.join("boubou-onnx");
        fs::set_permissions(worker, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(inventory.verify(&folder).is_err());
    }

    #[test]
    fn removal_can_resume_and_leaves_nothing_managed() {
        let (_root, folder, inventory) = release();
        fs::remove_file(folder.join("BouBou")).unwrap();
        fs::remove_dir_all(folder.join("licenses/dependencies")).unwrap();
        inventory.remove(&folder).unwrap();
        assert!(!folder.exists());
    }

    #[test]
    fn removal_keeps_changed_unknown_and_linked_files() {
        let (root, folder, inventory) = release();
        let outside = root.path().join("outside");
        // The same contents and an empty folder behind links are still not BouBou's.
        fs::rename(folder.join("licenses"), &outside).unwrap();
        symlink(&outside, folder.join("licenses")).unwrap();
        fs::rename(folder.join("boubou-cli"), root.path().join("cli")).unwrap();
        symlink(root.path().join("cli"), folder.join("boubou-cli")).unwrap();
        fs::write(folder.join("BouBou"), "changed").unwrap();
        fs::write(folder.join("notes"), "mine").unwrap();
        inventory.remove(&folder).unwrap();
        let mut left: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["BouBou", "boubou-cli", "licenses", "notes"]);
        assert!(root.path().join("cli").exists());
        let license = outside.join("dependencies/a-1.0.0/LICENSE");
        assert!(license.exists());

        fs::remove_file(&license).unwrap();
        inventory.remove(&folder).unwrap();
        assert!(license.parent().unwrap().exists());

        let link = root.path().join("link");
        symlink(&folder, &link).unwrap();
        assert!(inventory.remove(&link).is_err());
    }
}

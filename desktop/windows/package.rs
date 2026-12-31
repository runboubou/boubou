//! Velopack removes the entire program directory. Check its own installed package
//! before letting it do so. Archive names are only compared, never extracted.
use anyhow::{Result, ensure};
use boubou_runtime::{
    platform::files::{is_folder, ordinary},
    sha256,
};
use std::{
    collections::HashSet,
    fs::{self, File},
    path::{Path, PathBuf},
};

fn file(path: &Path) -> Result<File> {
    let info = path.symlink_metadata()?;
    ensure!(ordinary(&info) && info.is_file());
    Ok(File::open(path)?)
}

pub(super) fn check(root: &Path, version: &str, removing: bool) -> Result<()> {
    ensure!(
        is_folder(root)? && is_folder(&root.join("packages"))? && is_folder(&root.join("current"))?
    );
    let package = PathBuf::from(format!("packages/BouBouApp-{version}-full.nupkg"));
    let mut archive = zip::ZipArchive::new(file(&root.join(&package))?)?;
    let mut matches = |member: &str, installed: &str| -> Result<()> {
        let actual = file(&root.join(installed))?;
        let expected = archive.by_name(member)?;
        ensure!(
            actual.metadata()?.len() == expected.size() && sha256(actual)? == sha256(expected)?
        );
        Ok(())
    };
    matches("lib/app/Squirrel.exe", "Update.exe")?;
    if !removing {
        matches("lib/app/BouBou_ExecutionStub.exe", "BouBou.exe")?;
        for name in [
            "boubou-launcher.exe",
            "boubou-desktop.exe",
            "boubou-cli.exe",
        ] {
            matches(&format!("lib/app/{name}"), &format!("current/{name}"))?;
        }
        return Ok(());
    }
    let mut files = HashSet::from([package, "Update.exe".into(), "BouBou.exe".into()]);
    for entry in archive.file_names() {
        if let Some(name) = entry?.strip_prefix("lib/app/")
            && !matches!(name, "Squirrel.exe" | "BouBou_ExecutionStub.exe")
        {
            files.insert(Path::new("current").join(name));
        }
    }
    check_contents(root, root, &files)
}

fn check_contents(root: &Path, folder: &Path, files: &HashSet<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        let name = path.strip_prefix(root)?;
        let info = path.symlink_metadata()?;
        ensure!(ordinary(&info));
        if info.is_dir() {
            ensure!(
                files
                    .iter()
                    .any(|file| file != name && file.starts_with(name))
            );
            check_contents(root, &path, files)?;
        } else {
            ensure!(
                info.is_file()
                    && (files.contains(name)
                        || (name == Path::new("packages/.velopack_lock") && info.len() == 0))
            );
        }
    }
    Ok(())
}

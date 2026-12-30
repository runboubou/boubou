//! The shared account directory and the previous Unix defaults.
use super::{integrity, records, root};
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

/// Resolve the account data directory without creating it or taking a lock.
pub fn account_root() -> Result<PathBuf> {
    #[cfg(windows)]
    let data = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("Cannot locate LocalAppData.")?
        .join("BouBou");
    #[cfg(target_os = "macos")]
    let data = {
        let parent = dirs::data_dir()
            .context("Cannot locate Application Support.")?
            .join("boubou");
        integrity::safe_destination(&parent, Path::new("desktop/qwen/install.lock"))?;
        parent.join("desktop")
    };
    #[cfg(target_os = "linux")]
    let data = linux::resolve(&linux::launcher()?)?;
    #[cfg(target_os = "linux")]
    integrity::safe_destination(&data, Path::new("qwen/install.lock"))?;
    Ok(data)
}

/// Before the first write to the default store, pin its location and import
/// the small selection records. Larger files are verified at use.
pub fn migrate(cache: &Path, check: &dyn Fn() -> Result<()>) -> Result<()> {
    ensure!(
        account_root()? == cache,
        "The BouBou data location changed. Try again."
    );
    #[cfg(target_os = "linux")]
    linux::claim(&linux::launcher()?, cache, check)?;
    records::migrate(&root(cache), check)
}

// Only the new default can read the old defaults. Preserve the previous
// writer order (CLI, Desktop) and never lock the same directory twice.
pub(super) fn previous(store: &Path) -> Vec<PathBuf> {
    let mut previous = Vec::new();
    if cfg!(windows) || !account_root().is_ok_and(|data| root(&data) == store) {
        return previous;
    }
    let cli = dirs::cache_dir().map(|dir| dir.join("boubou"));
    let desktop = store
        .parent()
        .filter(|dir| cfg!(target_os = "linux") && dir.ends_with("boubou"))
        .map(|dir| dir.join("desktop"));
    let current = store.canonicalize().ok();
    for cache in cli.into_iter().chain(desktop) {
        let path = root(&cache);
        if path.is_dir()
            // The old CLI allowed the cache parent to point to another disk.
            && integrity::safe_destination(&path, Path::new("install.lock")).is_ok()
            && let Ok(path) = path.canonicalize()
            && current.as_ref() != Some(&path)
            && !previous.contains(&path)
        {
            previous.push(path);
        }
    }
    previous
}

#[cfg(any(target_os = "linux", all(test, unix)))]
mod linux {
    use super::super::{download, waiting};
    use super::*;
    use std::{
        fs,
        io::{Read, Write},
        time::Duration,
    };

    pub(super) fn launcher() -> Result<PathBuf> {
        Ok(dirs::home_dir()
            .context("Cannot locate the home directory.")?
            .join(".local/opt/boubou"))
    }

    fn path(text: &str) -> Result<&Path> {
        let path = Path::new(text);
        ensure!(
            path.is_absolute() && text.len() < 4096 && !text.contains(['\0', '\r', '\n']),
            "Invalid BouBou data location."
        );
        Ok(path)
    }

    pub(super) fn resolve(dir: &Path) -> Result<PathBuf> {
        integrity::safe_destination(dir, Path::new("location"))?;
        let file = dir.join("location");
        if !file.try_exists()? {
            return Ok(dirs::data_dir()
                .context("Cannot locate XDG data.")?
                .join("boubou"));
        }
        let mut text = String::new();
        download::open(&file)?
            .take(4097)
            .read_to_string(&mut text)?;
        Ok(path(text.strip_suffix('\n').unwrap_or(&text))?.to_owned())
    }

    pub(super) fn claim(dir: &Path, cache: &Path, check: &dyn Fn() -> Result<()>) -> Result<()> {
        let file = dir.join("location");
        let partial = dir.join("location.part");
        let writer = if file.try_exists()? {
            None
        } else {
            Some(download::lock(
                &partial,
                true,
                &waiting(Duration::from_secs(30), check),
            )?)
        };
        // A concurrent first launch may have published a different XDG root.
        ensure!(
            resolve(dir)? == cache,
            "The BouBou data location changed. Try again."
        );
        if let Some(mut output) = writer
            && !file.try_exists()?
        {
            let text = cache.to_str().context("BouBou needs a UTF-8 data path.")?;
            path(text)?;
            output.set_len(0)?;
            writeln!(output, "{text}")?;
            output.sync_all()?;
            fs::rename(&partial, file)?;
            fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    #[test]
    fn account_location_is_read_only_until_claimed_and_survives_an_xdg_change() -> Result<()> {
        let Some(home) = crate::test_support::isolated_host()? else {
            return Ok(());
        };
        let dir = launcher()?;
        assert!(dir.starts_with(home));
        let first = resolve(&dir)?;
        assert!(!dir.exists());
        std::thread::scope(|scope| -> Result<()> {
            let other = scope.spawn(|| claim(&dir, &first, &|| Ok(())));
            claim(&dir, &first, &|| Ok(()))?;
            other.join().unwrap()
        })?;
        let file = dir.join("location");
        assert_eq!(fs::read_to_string(&file)?, format!("{}\n", first.display()));
        let other = dir.join("数据 files ");
        fs::write(&file, other.to_str().unwrap())?;
        assert_eq!(resolve(&dir)?, other);
        assert!(claim(&dir, &first, &|| Ok(())).is_err());
        assert_eq!(resolve(&dir)?, other);
        for text in [
            "",
            "relative",
            "/first\n/second",
            "/first\n\n",
            "/invalid\0",
        ] {
            fs::write(&file, text)?;
            assert!(resolve(&dir).is_err());
        }
        fs::remove_file(&file)?;
        std::os::unix::fs::symlink("outside", file)?;
        assert!(resolve(&dir).is_err());
        Ok(())
    }
}

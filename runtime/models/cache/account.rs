//! The default data root shared by the local clients and host.
use anyhow::{Context, Result};
use std::path::PathBuf;

/// Read the account location without creating files or taking a lock.
pub fn account_root() -> Result<PathBuf> {
    #[cfg(windows)]
    return std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .context("Cannot locate LocalAppData.")
        .map(|dir| dir.join("BouBou"));
    #[cfg(target_os = "macos")]
    return Ok(dirs::data_dir()
        .context("Cannot locate Application Support.")?
        .join("boubou"));
    #[cfg(target_os = "linux")]
    linux::resolve(&linux::state_dir()?, false)
}

/// A graphical login and a terminal may have different XDG settings.
#[cfg(target_os = "linux")]
pub fn claim() -> Result<PathBuf> {
    linux::resolve(&linux::state_dir()?, true)
}

#[cfg(any(target_os = "linux", all(test, unix)))]
mod linux {
    use super::super::{download, integrity, waiting};
    use super::*;
    use anyhow::ensure;
    use std::{
        fs,
        io::{Read, Write},
        path::Path,
        time::Duration,
    };

    pub(super) fn state_dir() -> Result<PathBuf> {
        Ok(dirs::home_dir()
            .context("Cannot locate the home directory.")?
            .join(".local/state/boubou"))
    }

    fn path(text: &str) -> Result<&Path> {
        let path = Path::new(text);
        ensure!(
            path.is_absolute() && text.len() < 4096 && !text.contains(['\0', '\r', '\n']),
            "Invalid BouBou data location."
        );
        Ok(path)
    }

    pub(super) fn resolve(dir: &Path, claim: bool) -> Result<PathBuf> {
        integrity::safe_destination(dir, Path::new("location"))?;
        let file = dir.join("location");
        let partial = dir.join("location.part");
        let writer = if claim && !file.try_exists()? {
            Some(download::lock(
                &partial,
                true,
                &waiting(Duration::from_secs(30), &|| Ok(())),
            )?)
        } else {
            None
        };
        // Another first launch can publish its choice while we wait.
        if file.try_exists()? {
            let mut text = String::new();
            download::open(&file)?
                .take(4097)
                .read_to_string(&mut text)?;
            return Ok(path(text.strip_suffix('\n').unwrap_or(&text))?.to_owned());
        }
        let data = dirs::data_dir()
            .context("Cannot locate XDG data.")?
            .join("boubou");
        if let Some(mut output) = writer {
            let text = data.to_str().context("BouBou needs a UTF-8 data path.")?;
            path(text)?;
            output.set_len(0)?;
            writeln!(output, "{text}")?;
            output.sync_all()?;
            fs::rename(partial, file)?;
            fs::File::open(dir)?.sync_all()?;
        }
        Ok(data)
    }

    #[test]
    fn account_location_is_read_only_until_claimed_and_survives_an_xdg_change() -> Result<()> {
        let Some(home) = crate::test_support::isolated_host()? else {
            return Ok(());
        };
        let dir = state_dir()?;
        assert!(dir.starts_with(home));
        let first = resolve(&dir, false)?;
        assert!(!dir.exists());
        std::thread::scope(|scope| -> Result<()> {
            let other = scope.spawn(|| resolve(&dir, true));
            assert_eq!(resolve(&dir, true)?, first);
            assert_eq!(other.join().unwrap()?, first);
            Ok(())
        })?;
        let file = dir.join("location");
        assert_eq!(fs::read_to_string(&file)?, format!("{}\n", first.display()));
        let other = dir.join("数据 files ");
        fs::write(&file, other.to_str().unwrap())?;
        assert_eq!(resolve(&dir, false)?, other);
        assert_eq!(resolve(&dir, true)?, other);
        for text in [
            "",
            "relative",
            "/first\n/second",
            "/first\n\n",
            "/invalid\0",
        ] {
            fs::write(&file, text)?;
            assert!(resolve(&dir, false).is_err());
        }
        fs::remove_file(&file)?;
        std::os::unix::fs::symlink("outside", file)?;
        assert!(resolve(&dir, false).is_err());
        Ok(())
    }
}

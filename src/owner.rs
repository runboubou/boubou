//! Per-user ownership that the CLI and the desktop app share. Only the owner of the mailbox
//! writer lock answers games for this OS user. Another copy leaves every mailbox untouched and
//! still works on its own.

use anyhow::{Context, Result};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    path::Path,
};

/// Held while this process may reply on a game's mailbox. The OS releases it when the process
/// ends, however it ends.
pub(crate) struct MailboxWriter {
    _lock: File,
}

impl MailboxWriter {
    /// Claims the right to answer games for this OS user. `None` when another BouBou holds it.
    pub(crate) fn claim() -> Result<Option<Self>> {
        let folder = dirs::data_local_dir()
            .context("Cannot find a folder for BouBou's data")?
            .join("boubou");
        Self::claim_in(&folder)
    }

    fn claim_in(folder: &Path) -> Result<Option<Self>> {
        fs::create_dir_all(folder)
            .with_context(|| format!("Cannot create {}", folder.display()))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(folder.join("link.lock"))
            .context("Cannot open the game link lock")?;
        match lock.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { _lock: lock })),
            // Windows reports a held lock as a lock violation rather than WouldBlock.
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                Ok(None)
            }
            Err(error) => Err(error).context("Cannot lock the game link"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A fresh folder for one test, removed when it ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("boubou-owner-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn one_writer_at_a_time_and_the_next_claims_after_it_ends() {
        // A program that Windows starts gets no copy of the lock.
        #[cfg(unix)]
        if crate::test_support::passed_alone() {
            return;
        }
        let folder = Scratch::new("writer");
        let first = MailboxWriter::claim_in(&folder.0).unwrap();
        assert!(first.is_some());
        assert!(MailboxWriter::claim_in(&folder.0).unwrap().is_none());
        assert!(MailboxWriter::claim_in(&folder.0).unwrap().is_none());
        drop(first);
        let second = MailboxWriter::claim_in(&folder.0).unwrap();
        assert!(second.is_some());
        let names: Vec<_> = fs::read_dir(&folder.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["link.lock"]);
    }

    #[test]
    fn a_missing_folder_is_created_for_the_lock() {
        let parent = Scratch::new("missing");
        let folder = parent.0.join("data/boubou");
        assert!(MailboxWriter::claim_in(&folder).unwrap().is_some());
        assert!(folder.join("link.lock").is_file());
    }
}

fn trial_of_a_failure() {
    let unused = 1;
}

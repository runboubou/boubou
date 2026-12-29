//! The signed host pins BUILD.json. Share its large, write-protected libraries
//! only while a worker still holds them and no launch has failed.
use crate::{digest::sha256, models::catalog::Model, platform::files::open};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

const DLLS: &[&str] = &[
    "msvcp140.dll",
    "msvcp140_1.dll",
    "vcruntime140.dll",
    "vcruntime140_1.dll",
    "onnxruntime.dll",
    #[cfg(feature = "cuda")]
    "cudart64_12.dll",
    #[cfg(feature = "cuda")]
    "cublas64_12.dll",
    #[cfg(feature = "cuda")]
    "cublasLt64_12.dll",
];

struct Libraries {
    folder: PathBuf,
    digest: String,
    _held: Vec<File>,
}

static ACTIVE: Mutex<Weak<Libraries>> = Mutex::new(Weak::new());

pub(in crate::workers) struct Guard {
    _executable: File,
    libraries: Arc<Libraries>,
    loading: AtomicBool,
}

fn verified(path: &Path, expected: &Value) -> Result<File> {
    let file = open(path)?;
    ensure!(
        expected == &Value::String(sha256(&file)?),
        "Worker build mismatch"
    );
    Ok(file)
}

impl Guard {
    pub(in crate::workers) fn verify(model: &Model, command: &Command) -> Result<Option<Self>> {
        let exe = Path::new(command.get_program());
        let pin = option_env!("BOUBOU_WINDOWS_WORKERS_SHA256");
        if pin.is_none()
            && !exe.with_file_name("BUILD.json").try_exists()?
            && !exe.with_file_name("SHA256SUMS").try_exists()?
        {
            // Unpackaged Cargo build. Model verification remains mandatory.
            return Ok(None);
        }
        Self::acquire(exe, model.worker(), pin).map(Some)
    }

    fn acquire(exe: &Path, worker: &str, pin: Option<&str>) -> Result<Self> {
        // A failed check forgets the shared files. Existing workers retain
        // their own handles until their jobs have exited.
        let mut active = ACTIVE.lock().unwrap();
        let previous = std::mem::take(&mut *active).upgrade();
        let folder = exe.parent().context("Missing worker folder")?;
        let mut file = open(&folder.join("BUILD.json"))?;
        ensure!(file.metadata()?.len() <= 65536, "Invalid build receipt");
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        let digest = sha256(data.as_slice())?;
        ensure!(pin.is_none_or(|p| p == digest), "Worker receipt changed");
        let build: Value = serde_json::from_slice(&data)?;
        let dlls = build["dlls"]
            .as_object()
            .context("Missing library inventory")?;
        ensure!(
            dlls.len() == DLLS.len() && DLLS.iter().all(|name| dlls.contains_key(*name)),
            "Unexpected Windows library inventory"
        );
        let executable = verified(exe, &build[format!("{worker}_sha256")])?;
        let libraries =
            if let Some(held) = previous.filter(|h| h.digest == digest && h.folder == folder) {
                held
            } else {
                let mut held = vec![file];
                for name in DLLS {
                    held.push(verified(&folder.join(name), &dlls[*name])?);
                }
                Arc::new(Libraries {
                    folder: folder.to_owned(),
                    digest,
                    _held: held,
                })
            };
        Self::verify_names(folder)?;
        *active = Arc::downgrade(&libraries);
        Ok(Self {
            _executable: executable,
            libraries,
            loading: AtomicBool::new(true),
        })
    }

    /// Repeat immediately before CreateProcessW, after any model downloads.
    pub(in crate::workers) fn check_names(&self) -> Result<()> {
        Self::verify_names(&self.libraries.folder)
    }

    fn verify_names(folder: &Path) -> Result<()> {
        let mut count = 0;
        for entry in fs::read_dir(folder)? {
            let name = entry?.file_name();
            let lower = name.to_string_lossy().to_ascii_lowercase();
            ensure!(
                !lower.ends_with(".exe.local"),
                "Worker DLL redirection is unsupported"
            );
            if lower.ends_with(".dll") {
                ensure!(DLLS.iter().any(|dll| name == *dll), "Unlisted worker DLL");
                count += 1;
            }
        }
        ensure!(count == DLLS.len(), "Missing worker DLL");
        Ok(())
    }

    pub(in crate::workers) fn loaded(&self) {
        self.loading.store(false, Ordering::Relaxed);
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if self.loading.load(Ordering::Relaxed) {
            let mut active = ACTIVE.lock().unwrap();
            if active.ptr_eq(&Arc::downgrade(&self.libraries)) {
                *active = Weak::new();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_live_verified_build_can_share_dll_handles() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "boubou-build-{}",
            crate::platform::random_hex::<16>()?
        ));
        fs::create_dir(&dir)?;
        let exe = dir.join("boubou-pocket.exe");
        fs::write(&exe, b"worker")?;
        let mut build = serde_json::json!({"pocket_sha256": sha256(&b"worker"[..])?, "dlls": {}});
        for &name in DLLS {
            fs::write(dir.join(name), name)?;
            build["dlls"][name] = sha256(name.as_bytes())?.into();
        }
        let data = serde_json::to_vec(&build)?;
        fs::write(dir.join("BUILD.json"), &data)?;
        let pin = sha256(data.as_slice())?;
        let acquire = || Guard::acquire(&exe, "pocket", Some(&pin));
        let first = acquire()?;
        first.loaded();
        assert!(fs::write(&exe, b"new").is_err());
        assert!(fs::write(dir.join(DLLS[0]), b"new").is_err());
        let second = acquire()?;
        assert!(Arc::ptr_eq(&first.libraries, &second.libraries));
        drop(second); // Failed to load.
        let third = acquire()?;
        assert!(!Arc::ptr_eq(&first.libraries, &third.libraries));
        third.loaded();
        let extra = dir.join("other.DLL");
        fs::write(&extra, b"unexpected")?;
        assert!(acquire().is_err());
        fs::remove_file(extra)?;
        let alias = dir.join("boubou-pocket.exe.local");
        fs::create_dir(&alias)?;
        assert!(third.check_names().is_err());
        fs::remove_dir(alias)?;
        assert!(Guard::acquire(&exe, "pocket", Some("wrong")).is_err());
        drop((first, third));
        fs::write(dir.join(DLLS[0]), b"corrupt")?;
        assert!(acquire().is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}

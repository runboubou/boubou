//! Remove only the managed files of the installed account. Never follow links
//! or ask a manual service to give up its identity.
use crate::unix::Busy;
use anyhow::Result;
use std::{
    fs::{self, File},
    net::Ipv4Addr,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

fn owned(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.nlink() == 1)
}

fn clear(folder: &Path, names: &[&str]) -> Result<()> {
    for name in names {
        let path = folder.join(name);
        if owned(&path) {
            fs::remove_file(path)?;
        }
    }
    let _ = fs::remove_dir(folder);
    Ok(())
}

pub(crate) fn reserve(data: &Path, keep_models: bool) -> Result<crate::Removal> {
    crate::Removal::reserve(data, keep_models).map_err(|error| {
        if crate::Removal::busy(&error) {
            Busy.into()
        } else {
            error
        }
    })
}

#[cfg(test)]
fn remove(data: &Path, keep_models: bool) -> Result<()> {
    let removal = reserve(data, keep_models)?;
    after_claim(data, removal)
}

pub(crate) fn after_claim(data: &Path, removal: crate::Removal) -> Result<()> {
    if !data.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    let service = data.join("serve");
    let lock = service.join("lock");
    let claim = if service.symlink_metadata().is_ok_and(|m| m.is_dir()) && owned(&lock) {
        let folder = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&service)?;
        folder.try_lock().map_err(|_| Busy)?;
        let start = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(lock)?;
        start.try_lock().map_err(|_| Busy)?;
        Some((folder, start))
    } else {
        None
    };

    drop(removal.manual);
    if let Some(models) = removal.models {
        models.remove()?;
    }
    if claim.is_some() {
        for entry in fs::read_dir(&service)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path();
            if !owned(&path.join("lock")) {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            match name {
                "127.0.0.1" => clear(
                    &path,
                    &[
                        "key.der",
                        "key.der.new",
                        "certificate.pem",
                        "certificate.pem.new",
                        "lock",
                    ],
                )?,
                "name" => clear(
                    &path,
                    &["key.der", "certificate.json", "certificate.partial", "lock"],
                )?,
                ip if ip.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_private()) => clear(
                    &path,
                    &[
                        "key.der",
                        "key.der.new",
                        "certificate.der",
                        "certificate.der.new",
                        "lock",
                    ],
                )?,
                _ => {}
            }
        }
        clear(
            &service,
            &[
                "key",
                "key.new",
                "connection.json",
                "connection.json.new",
                "manual.lock",
                "lock",
            ],
        )?;
    }
    // Worker charges can belong to other running tools, even in custom
    // stores. They have no content or identity and are reused at next start.
    clear(
        data,
        &[
            "release.json",
            "release.lock",
            "update.target",
            "update.failed",
            "update.part",
            "updates.off",
            "update.lock",
            "update.tar.gz",
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::symlink,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    #[test]
    fn cleanup_leaves_links_unknowns_and_older_layouts_and_keeps_models_by_default() -> Result<()> {
        let root = tempfile::tempdir()?;
        let data = root.path().join(".boubou 语音");
        let model = "models/hub/models--ggerganov--whisper.cpp/snapshots/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.bin";
        let managed = [
            "update.tar.gz",
            "update.target",
            "updates.off",
            "update.part",
            "serve/key",
            "serve/lock",
            "serve/connection.json",
            "serve/127.0.0.1/lock",
            "serve/127.0.0.1/key.der",
            "serve/192.168.1.2/lock",
            "serve/192.168.1.2/certificate.der",
            "serve/name/lock",
            "serve/name/certificate.json",
        ];
        let others = [
            "installed-mac",
            "update.dmg",
            "models/proof.gguf",
            "qwen/mine",
            "serve/notes",
            "serve/127.0.0.1/notes",
            "serve/8.8.8.8/key.der",
            "custom/models/install.lock",
        ];
        for file in managed
            .iter()
            .chain(&others)
            .chain(&[model, "models/install.lock"])
        {
            let path = data.join(file);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"keep")?;
        }
        let outside = root.path().join("elsewhere");
        fs::write(&outside, b"external")?;
        symlink(&outside, data.join("serve/127.0.0.1/certificate.pem"))?;
        symlink(&data, root.path().join("linked"))?;
        remove(&root.path().join("linked"), false)?;
        assert!(data.join("serve/key").exists());
        remove(&data, true)?;
        assert!(data.join(model).is_file());
        for file in managed {
            assert!(!data.join(file).exists(), "{file}");
        }
        remove(&data, false)?;
        assert!(!data.join(model).exists());
        for file in others {
            assert_eq!(fs::read(data.join(file))?, b"keep");
        }
        assert!(data.join("serve/127.0.0.1/certificate.pem").is_symlink());
        assert_eq!(fs::read(outside)?, b"external");
        Ok(())
    }

    #[test]
    fn a_manual_service_on_any_port_keeps_its_credentials() -> Result<()> {
        if boubou_runtime::test_support::passed_alone() {
            return Ok(());
        }
        let data = tempfile::tempdir()?;
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        let root = data.path().to_owned();
        let handle = thread::spawn(move || {
            let options = boubou_server::Options {
                port: 0,
                offline: true,
                apis: None,
                lan: false,
                self_signed: true,
            };
            boubou_server::serve(&root, &options, &flag)
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let pem = data.path().join("serve/127.0.0.1/certificate.pem");
        while !pem.is_file() {
            assert!(!handle.is_finished() && Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let key = fs::read(data.path().join("serve/key"))?;
        assert!(boubou_server::reserve_removal(data.path()).is_err());
        let result = remove(data.path(), false);
        stopped.store(true, Ordering::SeqCst);
        handle.join().unwrap()?;
        assert!(result.unwrap_err().is::<Busy>());
        assert_eq!(fs::read(data.path().join("serve/key"))?, key);
        remove(data.path(), true)?;
        assert!(!pem.exists());
        Ok(())
    }
}

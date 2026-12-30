//! Use only account-owned local files for the API and loopback certificate.
use anyhow::{Context, Result, ensure};
use boubou_runtime::platform::files;
use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};

pub(in crate::http) fn lock_file(folder: &Path) -> Result<File> {
    let parent = folder.parent().context("Missing service directory.")?;
    fs::create_dir_all(parent)?;
    files::local(parent)?;
    files::private::directory(folder)?;
    let path = folder.join("lock");
    // The directory is private. Lock the ordinary file through a shared
    // handle so concurrent launches can wait on the same Windows file lock.
    if !path.try_exists()? {
        match files::private::create(&path) {
            Ok(file) => drop(file),
            Err(error) if path.try_exists()? => drop(error),
            Err(error) => return Err(error),
        }
    }
    // Another process may still hold the exclusive creation handle.
    let until = std::time::Instant::now() + crate::http::credentials::HOLDING;
    let file = loop {
        match files::open(&path) {
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .and_then(|e| e.raw_os_error())
                    == Some(windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32)
                    && std::time::Instant::now() < until =>
            {
                std::thread::sleep(crate::http::WAITING);
            }
            result => break result?,
        }
    };
    files::private::verify(&file)?;
    Ok(file)
}

pub(in crate::http) fn read_secret(path: &Path) -> Result<Vec<u8>> {
    let mut file = files::open(path)?;
    files::private::verify(&file)?;
    let size = file.metadata()?.len();
    ensure!(size <= 65536, "Invalid credential file.");
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 == size,
        "Credential changed while reading."
    );
    Ok(data)
}

pub(in crate::http) fn read_key(path: &Path) -> Result<String> {
    let mut text = String::from_utf8(read_secret(path)?).context("Invalid API key file.")?;
    ensure!(
        text.len() == 65 && text.pop() == Some('\n') && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid API key file."
    );
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::credentials::key;
    use boubou_runtime::platform::random_hex;

    #[test]
    fn only_an_unlinked_private_key_survives_restart() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("boubou-key-{}", random_hex::<16>()?));
        fs::create_dir(&dir)?;
        use std::io::Write;
        let previous = random_hex::<32>()?;
        writeln!(files::private::create(&dir.join("api-key"))?, "{previous}")?;
        let first = key(&dir)?;
        assert!(first == previous);
        let path = dir.join("serve/key");
        assert!(key(&dir)? == first);
        let alias = dir.join("alias");
        fs::hard_link(&path, &alias)?;
        assert!(key(&dir).is_err());
        fs::remove_file(alias)?;
        fs::remove_file(&path)?;
        fs::write(&path, format!("{}\n", "0".repeat(64)))?;
        assert!(key(&dir).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}

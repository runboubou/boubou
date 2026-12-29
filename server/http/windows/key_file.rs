//! Keep the same per-user credential across restarts of the loopback service.
use anyhow::{Context, Result, ensure};
use boubou_runtime::platform::{files, random_hex};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

fn read(path: &Path) -> Result<String> {
    let mut file = files::open(path)?;
    files::private::verify(&file).context("API key permissions are not private.")?;
    ensure!(file.metadata()?.len() == 65, "Invalid API key file.");
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    ensure!(
        text.pop() == Some('\n') && text.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid API key file."
    );
    Ok(text)
}

pub(in crate::http) fn local_key(dir: &Path) -> Result<(PathBuf, String)> {
    let path = dir.join("api-key");
    if path.try_exists()? {
        let key = read(&path)?;
        return Ok((path, key));
    }
    let key = random_hex::<32>()?;
    let mut file = files::private::create(&path).context("Cannot create the API key file.")?;
    file.write_all(key.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .map_err(|_| anyhow::anyhow!("Cannot write the API key file."))?;
    Ok((path, key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_an_unlinked_private_key_survives_restart() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("boubou-key-{}", random_hex::<16>()?));
        fs::create_dir(&dir)?;
        let (path, key) = local_key(&dir)?;
        assert!(local_key(&dir)?.1 == key);
        let alias = dir.join("alias");
        fs::hard_link(&path, &alias)?;
        assert!(local_key(&dir).is_err());
        fs::remove_file(alias)?;
        fs::remove_file(&path)?;
        fs::write(&path, format!("{}\n", "0".repeat(64)))?;
        assert!(local_key(&dir).is_err());
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}

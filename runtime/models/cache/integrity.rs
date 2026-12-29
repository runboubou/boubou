use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path},
};

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    #[cfg(windows)]
    if let Err(error) = crate::platform::files::local(path) {
        return match error.downcast_ref::<std::io::Error>() {
            Some(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            _ => Err(error),
        };
    }
    match fs::symlink_metadata(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Cannot inspect {}", path.display())),
    }
}

pub fn safe_destination(root: &Path, relative: &Path) -> Result<()> {
    ensure!(
        relative.file_name().is_some()
            && relative
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "Invalid model asset path: {}",
        relative.display()
    );
    // BOUBOU_HOME may itself be on a mounted volume. Check only the model cache.
    let mut destination = root.to_owned();
    for part in relative {
        ensure!(
            metadata(&destination)?.is_none_or(|m| m.is_dir()),
            "Expected a directory at {}. Remove the conflicting model cache entry.",
            destination.display()
        );
        destination.push(part);
    }
    let mut partial = destination.as_os_str().to_owned();
    partial.push(".part");
    for path in [destination.as_path(), Path::new(&partial)] {
        if let Some(m) = metadata(path)? {
            ensure!(
                m.is_file(),
                "Expected a regular file at {}. Remove the conflicting model cache entry.",
                path.display()
            );
            #[cfg(windows)]
            if path != destination {
                crate::platform::files::validate(&fs::File::open(path)?)?;
            }
            #[cfg(unix)]
            if path != destination {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    m.nlink() == 1,
                    "Remove the hard-linked partial download at {}",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_redirected_files_and_downloads() -> Result<()> {
        let root = std::env::temp_dir().join(format!("boubou-download-{}", std::process::id()));
        let path = Path::new("model/config.json");
        let target = root.join(path);
        let partial = target.with_file_name("config.json.part");
        fs::create_dir_all(target.parent().unwrap())?;
        assert!(safe_destination(&root, Path::new("../outside")).is_err());
        assert!(safe_destination(&root, &target).is_err());
        fs::write(&target, "{}")?;
        safe_destination(&root, path)?;
        fs::hard_link(&target, &partial)?;
        assert!(safe_destination(&root, path).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::remove_file(&partial)?;
            symlink("config.json", &partial)?;
            assert!(safe_destination(&root, path).is_err());
            fs::remove_file(&partial)?;
            symlink("config.json", target.with_file_name("redirect"))?;
            assert!(safe_destination(&root, Path::new("model/redirect")).is_err());
            symlink("model", root.join("redirect"))?;
            assert!(safe_destination(&root, Path::new("redirect/config.json")).is_err());
        }
        fs::remove_dir_all(root)?;
        Ok(())
    }
}

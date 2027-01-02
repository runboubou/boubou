//! The `boubou` command in the user's own bin directory on macOS and Linux.

use std::{
    env,
    ffi::OsStr,
    fs::{self, DirBuilder, Metadata},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink},
    path::{Path, PathBuf},
};

const DEFAULT_BIN: &str = ".local/bin";
/// An exact copy of this line is what BouBou owns in a shell profile. It goes first, where an
/// unfinished last line cannot absorb it and removing it restores every other byte.
const LINE: &str = r#"case ":$PATH:" in *":$HOME/.local/bin:"*) ;; *) export PATH="$PATH:$HOME/.local/bin" ;; esac # BouBou PATH"#;
#[cfg(any(test, target_os = "linux"))]
const PROFILES: [&str; 4] = [".bashrc", ".bash_profile", ".bash_login", ".profile"];

/// Links `boubou` to `target` and returns the link. Repeating it changes nothing, and another
/// command of that name is an error. With `allow_profile`, new stock shells also find the link.
/// Call this before the invoking shell changes its own `PATH`.
pub(crate) fn register(home: &Path, target: &Path, allow_profile: bool) -> io::Result<PathBuf> {
    let mac = cfg!(target_os = "macos");
    let mut path = env::var_os("PATH").unwrap_or_default();
    if mac {
        // A Desktop launch has a shorter PATH than a terminal.
        path.push(":/opt/homebrew/bin");
    }
    register_on(
        mac,
        home,
        target,
        allow_profile && stock_profile(home, mac),
        &path,
    )
}

fn stock_profile(home: &Path, mac: bool) -> bool {
    let stock = OsStr::new(if mac { "zsh" } else { "bash" });
    env::var_os("SHELL").is_none_or(|shell| Path::new(&shell).file_name() == Some(stock))
        && !(mac && env::var_os("ZDOTDIR").is_some_and(|folder| Path::new(&folder) != home))
}

#[cfg(target_os = "macos")]
pub(crate) fn needs_path(home: &Path, link: &Path) -> bool {
    stock_profile(home, true)
        && link == home.join(".local/bin/boubou")
        && !env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .any(|bin| link.parent() == Some(&bin))
        && !profile_bytes(&home.join(".zprofile")).is_ok_and(|(text, _)| {
            text.split(|b| *b == b'\n')
                .any(|line| line == LINE.as_bytes())
        })
}

fn register_on(
    mac: bool,
    home: &Path,
    target: &Path,
    edit_profile: bool,
    path: &OsStr,
) -> io::Result<PathBuf> {
    check_home(home)?;
    if mac {
        follow_move(home, Path::new("/Applications"), target)?;
        // Homebrew's own link already serves the command.
        if let Some(link) = env::split_paths(path)
            .filter(|bin| !bin.starts_with(home))
            .map(|bin| bin.join("boubou"))
            .find(|link| links_to(link, target))
        {
            return Ok(link);
        }
    }
    let on_path = |bin: &Path| env::split_paths(path).any(|entry| entry == bin);
    let default = home.join(DEFAULT_BIN);
    // A Desktop launch has a shorter PATH than a terminal, so an earlier link comes first.
    let bin = bins(mac, home)
        .find(|bin| links_to(&bin.join("boubou"), target))
        .or_else(|| bins(mac, home).find(|bin| on_path(bin) && check_bin(home, bin).is_ok()))
        .unwrap_or_else(|| default.clone());
    if bin == default {
        for folder in [home.join(".local"), default.clone()] {
            match DirBuilder::new().mode(0o755).create(&folder) {
                Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            }
            check_bin(home, &folder)?;
        }
    }
    check_bin(home, &bin)?;

    let link = bin.join("boubou");
    if let Err(error) = symlink(target, &link)
        && !links_to(&link, target)
    {
        return Err(io::Error::new(
            error.kind(),
            format!(
                "Could not link {} to {}: {error}. Move any other command there, then retry.",
                link.display(),
                target.display()
            ),
        ));
    }
    if edit_profile && bin == default && !on_path(&bin) {
        if mac {
            edit(home, ".zprofile", true)?;
        } else {
            // A Bash login reads only the first of these. Creating an earlier one would hide
            // a later `.profile`.
            let login = [".bash_profile", ".bash_login"]
                .into_iter()
                .find(|name| home.join(name).is_file())
                .unwrap_or(".profile");
            edit(home, ".bashrc", true)?;
            edit(home, login, true)?;
        }
    }
    Ok(link)
}

#[cfg(any(test, target_os = "linux"))]
pub(crate) fn unregister(home: &Path, target: &Path) -> io::Result<()> {
    check_home(home)?;
    for bin in bins(cfg!(target_os = "macos"), home) {
        let link = bin.join("boubou");
        if check_bin(home, &bin).is_ok() && links_to(&link, target) {
            fs::remove_file(link)?;
        }
    }
    // One protected profile must not keep the line in the others.
    let mut result = Ok(());
    for name in PROFILES {
        result = result.and(edit(home, name, false));
    }
    result
}

/// Updates links left dangling when `BouBou.app` moves between `~/Applications` and `shared`.
fn follow_move(home: &Path, shared: &Path, target: &Path) -> io::Result<()> {
    let cli = "BouBou.app/Contents/MacOS/boubou-cli";
    let local = home.join("Applications").join(cli);
    let system = shared.join(cli);
    let old = if target == local {
        system
    } else if target == system {
        local
    } else {
        return Ok(());
    };
    if !matches!(old.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound) {
        return Ok(());
    }
    for bin in bins(true, home) {
        let link = bin.join("boubou");
        if links_to(&link, &old) && check_bin(home, &bin).is_ok() {
            let temp = tempfile::tempdir_in(bin)?;
            let next = temp.path().join("boubou");
            symlink(target, &next)?;
            fs::rename(next, link)?;
        }
    }
    Ok(())
}

/// `~/bin` is a common choice on a Mac, used only when already on `PATH`.
fn bins(mac: bool, home: &Path) -> impl Iterator<Item = PathBuf> {
    [DEFAULT_BIN, "bin"]
        .into_iter()
        .take(if mac { 2 } else { 1 })
        .map(|bin| home.join(bin))
}

fn links_to(link: &Path, target: &Path) -> bool {
    fs::read_link(link).is_ok_and(|found| found == target)
}

fn user() -> u32 {
    unsafe { libc::geteuid() }
}

fn check_home(home: &Path) -> io::Result<()> {
    if user() == 0 || home.metadata()?.uid() != user() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "Run BouBou as the user who owns {}, without sudo.",
                home.display()
            ),
        ));
    }
    Ok(())
}

/// Nobody else may be able to swap the command.
fn check_bin(home: &Path, bin: &Path) -> io::Result<()> {
    // Mac accounts share one group. On Linux each user commonly has their own.
    let others = if cfg!(target_os = "macos") {
        0o022
    } else {
        0o002
    };
    for folder in bin.ancestors().take_while(|folder| *folder != home) {
        let meta = folder.symlink_metadata()?;
        if !meta.is_dir() || meta.uid() != user() || meta.mode() & others != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "Make {} a folder that only you can change, not a link, then retry.",
                    folder.display()
                ),
            ));
        }
    }
    Ok(())
}

// A login profile may be a link or even a pipe. It must never block GUI startup.
fn profile_bytes(path: &Path) -> io::Result<(Vec<u8>, Option<Metadata>)> {
    let mut file = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((Vec::new(), None)),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != user() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok((bytes, Some(meta)))
}

/// Adds or removes [`LINE`], replacing the profile in one step so an interruption keeps it whole.
fn edit(home: &Path, name: &str, add: bool) -> io::Result<()> {
    let profile = home.join(name);
    let (before, current) = match profile_bytes(&profile) {
        Ok(contents) => contents,
        // A link or unrelated profile cannot contain an edit made by this installer.
        Err(_) if !add => return Ok(()),
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!("{}: {e}", profile.display()),
            ));
        }
    };
    let is_ours = |line: &&[u8]| line.strip_suffix(b"\n").unwrap_or(line) == LINE.as_bytes();
    let lines = || before.split_inclusive(|byte| *byte == b'\n');
    if lines().any(|line| is_ours(&line)) == add {
        return Ok(());
    }
    let after = if add {
        [LINE.as_bytes(), b"\n", &before].concat()
    } else {
        lines()
            .filter(|line| !is_ours(line))
            .collect::<Vec<_>>()
            .concat()
    };

    if current
        .as_ref()
        .is_some_and(|meta| meta.mode() & 0o200 == 0)
    {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "BouBou left {} unchanged because it is a link, protected or not yours. {} this \
                 line yourself: {LINE}",
                profile.display(),
                if add { "Add" } else { "Remove" }
            ),
        ));
    }

    let mut next = tempfile::NamedTempFile::new_in(home)?;
    if let Some(meta) = current {
        next.as_file().set_permissions(meta.permissions())?;
    }
    next.write_all(&after)?;
    next.as_file().sync_all()?;
    if profile_bytes(&profile)?.0 != before {
        return Err(io::Error::other(format!(
            "{} changed. Retry.",
            profile.display()
        )));
    }
    next.persist(profile)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const USER: &[u8] = b"export KEEP='caf\xc3\xa9'\nlast \\";

    /// A home and its target. The accent stands for any non-ASCII account name.
    fn home() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("José home");
        let target = home.join("app/boubou-cli");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "").unwrap();
        (root, home, target)
    }

    fn with_line(rest: &[u8]) -> Vec<u8> {
        [LINE.as_bytes(), b"\n", rest].concat()
    }

    #[test]
    fn repeats_without_changes_and_restores_profiles() {
        for (mac, names) in [
            (true, &[".zprofile"][..]),
            (false, &[".bashrc", ".bash_login"]),
        ] {
            let (_root, home, target) = home();
            for name in names {
                fs::write(home.join(name), USER).unwrap();
                fs::set_permissions(home.join(name), fs::Permissions::from_mode(0o600)).unwrap();
            }
            fs::write(home.join(".profile"), USER).unwrap();
            for _ in 0..2 {
                let link = register_on(mac, &home, &target, true, OsStr::new("/bin")).unwrap();
                assert_eq!(link, home.join(".local/bin/boubou"));
                assert_eq!(fs::read_link(link).unwrap(), target);
                for name in names {
                    let profile = home.join(name);
                    assert_eq!(fs::read(&profile).unwrap(), with_line(USER));
                    assert_eq!(profile.metadata().unwrap().mode() & 0o777, 0o600);
                }
                assert_eq!(fs::read(home.join(".profile")).unwrap(), USER);
            }
            if mac {
                continue;
            }
            for _ in 0..2 {
                unregister(&home, &target).unwrap();
                assert!(!home.join(".local/bin/boubou").is_symlink());
                for name in names {
                    assert_eq!(fs::read(home.join(name)).unwrap(), USER);
                }
            }
        }
    }

    #[test]
    fn new_stock_shells_add_the_folder_once() {
        let (_root, home, target) = home();
        let run = |shell: &str, flags: &str| {
            let output = std::process::Command::new(shell)
                .args([flags, r#"printf '\n%s' "$PATH""#])
                .env_clear()
                .env("HOME", &home)
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            let path = String::from_utf8(output.stdout).unwrap();
            let bin = home.join(DEFAULT_BIN);
            env::split_paths(path.lines().last().unwrap())
                .filter(|entry| *entry == bin)
                .count()
        };
        assert_eq!(run("/bin/bash", "-lc"), 0);
        register_on(false, &home, &target, true, OsStr::new("/bin")).unwrap();
        assert_eq!(run("/bin/bash", "-lc"), 1);
        assert_eq!(run("/bin/bash", "-lic"), 1);
        assert_eq!(run("/bin/bash", "-ic"), 1);
        if cfg!(target_os = "macos") {
            assert_eq!(run("/bin/zsh", "-lc"), 0);
            register_on(true, &home, &target, true, OsStr::new("/bin")).unwrap();
            assert_eq!(run("/bin/zsh", "-lc"), 1);
        }
    }

    #[test]
    fn profiles_change_only_when_allowed_and_needed() {
        let (_root, home, target) = home();
        let bin = home.join(DEFAULT_BIN);
        register_on(true, &home, &target, false, OsStr::new("/bin")).unwrap();
        register_on(true, &home, &target, true, bin.as_os_str()).unwrap();
        assert!(!home.join(".zprofile").exists());
    }

    #[test]
    fn mac_keeps_using_a_safe_bin_found_on_path() {
        let (_root, home, target) = home();
        let bin = home.join("bin");
        fs::create_dir(&bin).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o777)).unwrap();
        let link = register_on(true, &home, &target, false, bin.as_os_str()).unwrap();
        assert_eq!(link, home.join(".local/bin/boubou"));
        fs::remove_file(link).unwrap();

        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        for path in [bin.as_os_str(), OsStr::new("/bin")] {
            let link = register_on(true, &home, &target, true, path).unwrap();
            assert_eq!(link, bin.join("boubou"));
        }
        assert!(!home.join(".zprofile").exists());
    }

    #[test]
    fn mac_leaves_the_command_to_an_exact_homebrew_link() {
        let (root, home, target) = home();
        let brew = root.path().join("homebrew/bin");
        fs::create_dir_all(&brew).unwrap();
        let link = brew.join("boubou");
        let register = || register_on(true, &home, &target, true, brew.as_os_str()).unwrap();
        symlink(&target, &link).unwrap();
        assert_eq!(register(), link);
        assert!(!home.join(".local").exists() && !home.join(".zprofile").exists());
        // Another command there does not stand in for this app.
        fs::remove_file(&link).unwrap();
        symlink("/elsewhere/boubou", &link).unwrap();
        assert_eq!(register(), home.join(".local/bin/boubou"));
        assert_eq!(
            fs::read_link(&link).unwrap(),
            Path::new("/elsewhere/boubou")
        );
    }

    #[test]
    fn mac_links_follow_a_moved_app() {
        let (root, home, _) = home();
        let shared = root.path().join("shared");
        let cli = "BouBou.app/Contents/MacOS/boubou-cli";
        let local = home.join("Applications").join(cli);
        let system = shared.join(cli);
        for bin in bins(true, &home) {
            let link = bin.join("boubou");
            fs::create_dir_all(&bin).unwrap();
            for (old, new) in [(&local, &system), (&system, &local)] {
                fs::create_dir_all(old.parent().unwrap()).unwrap();
                fs::write(old, "").unwrap();
                symlink(old, &link).unwrap();
                follow_move(&home, &shared, new).unwrap();
                assert_eq!(fs::read_link(&link).unwrap(), *old);

                fs::create_dir_all(new.parent().unwrap()).unwrap();
                fs::rename(old, new).unwrap();
                follow_move(&home, &shared, new).unwrap();
                assert_eq!(fs::read_link(&link).unwrap(), *new);
                assert!(link.is_file());
                let found = register_on(true, &home, new, false, OsStr::new("/bin")).unwrap();
                assert_eq!(found, link);
                fs::remove_file(&link).unwrap();
            }
            // Exercise the normal registration path. Only the link in this temp home changes.
            fs::remove_file(&local).unwrap();
            symlink(&local, &link).unwrap();
            let destination = Path::new("/Applications").join(cli);
            let found = register_on(true, &home, &destination, false, OsStr::new("/bin")).unwrap();
            assert_eq!(found, link);
            assert_eq!(fs::read_link(&link).unwrap(), destination);
            fs::remove_file(&link).unwrap();
            symlink("/missing/boubou", &link).unwrap();
            follow_move(&home, &shared, &local).unwrap();
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("/missing/boubou"));
            fs::remove_file(&link).unwrap();
        }
    }

    #[test]
    fn foreign_commands_and_linked_folders_stay() {
        let (_root, home, target) = home();
        let bin = home.join(DEFAULT_BIN);
        let link = bin.join("boubou");
        fs::create_dir_all(&bin).unwrap();
        fs::write(&link, "foreign").unwrap();
        let error = register_on(false, &home, &target, true, OsStr::new("")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        unregister(&home, &target).unwrap();
        assert_eq!(fs::read(&link).unwrap(), b"foreign");

        fs::remove_file(&link).unwrap();
        symlink("/missing/boubou", &link).unwrap();
        register_on(false, &home, &target, true, OsStr::new("")).unwrap_err();
        unregister(&home, &target).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("/missing/boubou"));
        assert!(!home.join(".bashrc").exists());

        fs::remove_file(&link).unwrap();
        fs::rename(&bin, home.join("elsewhere")).unwrap();
        symlink(home.join("elsewhere"), &bin).unwrap();
        register_on(false, &home, &target, true, OsStr::new("")).unwrap_err();
        assert!(!home.join("elsewhere/boubou").is_symlink());
    }

    #[test]
    fn linked_and_protected_profiles_stay() {
        let (_root, home, target) = home();
        let register = || register_on(true, &home, &target, true, OsStr::new(""));
        let profile = home.join(".zprofile");
        let shared = home.join("shared");
        // A link whose file is missing must survive too.
        symlink(&shared, &profile).unwrap();
        register().unwrap_err();
        fs::write(&shared, USER).unwrap();
        register().unwrap_err();
        assert_eq!(fs::read_link(&profile).unwrap(), shared);
        assert_eq!(fs::read(&shared).unwrap(), USER);
        // Even an apparently managed line in a linked profile belongs to the user.
        fs::write(&shared, with_line(USER)).unwrap();
        register().unwrap_err();
        symlink(&shared, home.join(".profile")).unwrap();
        fs::write(home.join(".bashrc"), with_line(USER)).unwrap();
        unregister(&home, &target).unwrap();
        assert_eq!(fs::read(&shared).unwrap(), with_line(USER));
        assert_eq!(fs::read(home.join(".bashrc")).unwrap(), USER);

        fs::remove_file(&profile).unwrap();
        let fifo = std::ffi::CString::new(profile.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: the path is NUL terminated and remains live for the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        register().unwrap_err();
        fs::remove_file(&profile).unwrap();
        fs::write(&profile, USER).unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o400)).unwrap();
        register().unwrap_err();
        assert_eq!(fs::read(&profile).unwrap(), USER);
    }

    #[test]
    fn removal_keeps_edited_lines_and_unrelated_files() {
        let (_root, home, target) = home();
        let edited = format!("echo before\n{LINE} mine\n");
        fs::write(home.join(".bashrc"), &edited).unwrap();
        fs::write(home.join(".boubou-path-1.tmp"), "partial").unwrap();
        fs::write(home.join(".boubou-path-notes.tmp"), "foreign").unwrap();
        symlink(&target, home.join(".boubou-path-2.tmp")).unwrap();
        unregister(&home, &target).unwrap();
        assert_eq!(fs::read_to_string(home.join(".bashrc")).unwrap(), edited);
        assert!(home.join(".boubou-path-1.tmp").exists());
        assert!(home.join(".boubou-path-notes.tmp").exists());
        assert!(home.join(".boubou-path-2.tmp").is_symlink());
    }
}

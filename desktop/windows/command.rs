//! The `boubou` command for new terminals: a launcher in a folder of its own, and that folder on
//! this user's PATH. Both go again on uninstall. A `boubou.exe` or a PATH entry of someone else
//! stays as it is.

use super::startup::{Keys, delete, delete_empty, read, wide, write};
use boubou_runtime::platform::files::{is_folder, ordinary};
use std::{
    fs,
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    ptr,
};
use windows_sys::Win32::{
    Foundation::ERROR_UNSUPPORTED_TYPE,
    Security::{
        GetTokenInformation, IsWellKnownSid, TOKEN_ELEVATION_TYPE, TOKEN_INFORMATION_CLASS,
        TOKEN_USER, TokenElevationType, TokenElevationTypeFull, TokenUser, WinLocalServiceSid,
        WinLocalSystemSid, WinNetworkServiceSid,
    },
    System::Registry::{
        REG_DWORD, REG_EXPAND_SZ, REG_SZ, RRF_NOEXPAND, RRF_RT_ANY, RRF_RT_REG_EXPAND_SZ,
        RRF_RT_REG_SZ,
    },
    UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    },
};

/// `MARK` in `launcher.rs`.
const MARK: &[u8] = b"BouBou command launcher";
/// In the data folder. A slash also works in Windows.
const COMMAND: &str = "bin/boubou.exe";
const ENVIRONMENT: &str = "Environment";
const PATH: &str = "Path";

/// Makes `boubou` start the installed CLI. `AlreadyExists` if the place of the launcher is taken by
/// something else. Then nothing has changed.
pub(crate) fn register(data: &Path, current: &Path) -> io::Result<()> {
    let folder = data.join("bin");
    let entry = folder.to_str().ok_or(ErrorKind::InvalidFilename)?;
    install(data, &current.join("boubou-launcher.exe"))?;
    if add(ENVIRONMENT, &record(), entry)? {
        announce();
    }
    Ok(())
}

pub(crate) fn unregister(data: &Path) -> io::Result<()> {
    let folder = data.join("bin");
    let entry = folder.to_str().ok_or(ErrorKind::InvalidFilename)?;
    // First, because it fails while the launcher runs.
    uninstall(data)?;
    if remove(ENVIRONMENT, &record(), entry)? {
        announce();
    }
    delete_empty(&Keys::user().own)
}

/// Whether this program has the rights and the registry of the person who uses it. Not if it runs
/// as administrator beside an ordinary sign-in, or as a service. An account that is always
/// administrator, as without UAC, has no other rights and counts.
pub(crate) fn ordinary_user() -> io::Result<bool> {
    fn query<T>(class: TOKEN_INFORMATION_CLASS, value: &mut T) -> io::Result<()> {
        // `GetCurrentProcessToken` in the Windows SDK, which needs no closing.
        let token = -4isize as _;
        let size = size_of::<T>() as u32;
        // SAFETY: `value` is writable for `size` bytes.
        match unsafe {
            GetTokenInformation(token, class, ptr::from_mut(value).cast(), size, &mut 0)
        } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
    let mut elevation: TOKEN_ELEVATION_TYPE = 0;
    query(TokenElevationType, &mut elevation)?;
    // Aligned for `TOKEN_USER`, with room for the longest SID after it.
    let mut user = [0usize; 16];
    query(TokenUser, &mut user)?;
    // SAFETY: the query wrote a `TOKEN_USER`, whose SID is also in `user`.
    let service = unsafe {
        let sid = (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        [WinLocalSystemSid, WinLocalServiceSid, WinNetworkServiceSid]
            .into_iter()
            .any(|kind| IsWellKnownSid(sid, kind) != 0)
    };
    Ok(elevation != TokenElevationTypeFull && !service)
}

/// The launcher in the data folder and its bytes. `None` if nothing is there, and `AlreadyExists`
/// if it is not ours.
fn installed(data: &Path) -> io::Result<Option<(PathBuf, Vec<u8>)>> {
    let find = || -> io::Result<_> {
        let path = data.join(COMMAND);
        if is_folder(&data.join("bin"))? {
            let info = path.symlink_metadata()?;
            if info.is_file() && ordinary(&info) {
                let bytes = fs::read(&path)?;
                if ours(&bytes) {
                    return Ok(Some((path, bytes)));
                }
            }
        }
        Err(ErrorKind::AlreadyExists.into())
    };
    match find() {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        result => result,
    }
}

fn ours(program: &[u8]) -> bool {
    program.starts_with(b"MZ") && program.windows(MARK.len()).any(|part| part == MARK)
}

fn install(data: &Path, launcher: &Path) -> io::Result<()> {
    let launcher = fs::read(launcher)?;
    // Otherwise no later version could replace or remove it.
    if !ours(&launcher) {
        return Err(ErrorKind::InvalidData.into());
    }
    if installed(data)?.is_some_and(|(_, bytes)| bytes == launcher) {
        return Ok(());
    }
    fs::create_dir_all(data.join("bin"))?;
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    file.write_all(&launcher)?;
    file.as_file().sync_all()?;
    file.persist(data.join(COMMAND)).map_err(|e| e.error)?;
    Ok(())
}

fn uninstall(data: &Path) -> io::Result<()> {
    match installed(data) {
        Ok(Some((path, _))) => fs::remove_file(path)?,
        Ok(None) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(()),
        Err(error) => return Err(error),
    }
    // It stays while anything is in it.
    let _ = fs::remove_dir(data.join("bin"));
    Ok(())
}

/// The key that holds each entry BouBou added to PATH as the name of a value. An entry that someone
/// else added is not in it, and so stays.
fn record() -> String {
    format!(r"{}\Path", Keys::user().own)
}

/// Adds the entry at the end of PATH, unless PATH has that folder already. Returns whether it did.
fn add(environment: &str, record: &str, entry: &str) -> io::Result<bool> {
    let (kind, path) = value(environment)?.unwrap_or((REG_EXPAND_SZ, String::new()));
    // Without `RRF_NOEXPAND`, Windows fills in the variables.
    let expanded = read(environment, PATH, RRF_RT_REG_SZ)?.unwrap_or_default();
    if text(&expanded)?.split(';').any(|other| same(other, entry)) {
        return Ok(false);
    }
    // The record comes first: cut off after it, the next try still adds the entry.
    write(record, entry, REG_DWORD, &1u32.to_ne_bytes())?;
    // `remove` turns each of these back into what it was.
    let path = match path.as_str() {
        "" => entry.to_owned(),
        path if path.ends_with(';') => format!("{path}{entry};"),
        path => format!("{path};{entry}"),
    };
    store(environment, kind, &path)?;
    Ok(true)
}

/// Removes the entry if BouBou added it and nobody has changed it since. Returns whether it did.
fn remove(environment: &str, record: &str, entry: &str) -> io::Result<bool> {
    if read(record, entry, RRF_RT_ANY)?.is_none() {
        return Ok(false);
    }
    let mut removed = false;
    if let Some((kind, path)) = value(environment)? {
        let mut entries: Vec<_> = path.split(';').collect();
        if let Some(own) = entries
            .iter()
            .rposition(|other| other.eq_ignore_ascii_case(entry))
        {
            entries.remove(own);
            match entries.join(";").as_str() {
                "" => delete(environment, PATH)?,
                path => store(environment, kind, path)?,
            }
            removed = true;
        }
    }
    delete(record, entry)?;
    delete_empty(record)?;
    Ok(removed)
}

/// Whether two entries name one folder, however they are written.
fn same(one: &str, other: &str) -> bool {
    let plain = |entry: &str| {
        let entry = entry.replace('"', "").replace('/', r"\").to_lowercase();
        entry.trim().trim_end_matches('\\').to_owned()
    };
    plain(one) == plain(other)
}

/// PATH as it is stored, with its registry type. An error if it is no text, so nobody writes it.
fn value(environment: &str) -> io::Result<Option<(u32, String)>> {
    for (kind, only) in [
        (REG_SZ, RRF_RT_REG_SZ),
        (REG_EXPAND_SZ, RRF_RT_REG_EXPAND_SZ),
    ] {
        match read(environment, PATH, only | RRF_NOEXPAND) {
            Ok(None) => return Ok(None),
            Ok(Some(data)) => return Ok(Some((kind, text(&data)?))),
            Err(error) if error.raw_os_error() == Some(ERROR_UNSUPPORTED_TYPE as i32) => {}
            Err(error) => return Err(error),
        }
    }
    Err(ErrorKind::InvalidData.into())
}

fn text(data: &[u8]) -> io::Result<String> {
    let units: Vec<_> = (data.as_chunks::<2>().0.iter())
        .map(|&pair| u16::from_ne_bytes(pair))
        .collect();
    let text = String::from_utf16(&units).map_err(|_| ErrorKind::InvalidData)?;
    Ok(text.trim_end_matches('\0').to_owned())
}

fn store(environment: &str, kind: u32, path: &str) -> io::Result<()> {
    let data: Vec<_> = (wide(path).into_iter())
        .flat_map(u16::to_ne_bytes)
        .collect();
    write(environment, PATH, kind, &data)
}

/// Tells Explorer, so that the terminals it opens from now on have the new PATH. If a window does
/// not answer, PATH counts from the next sign-in.
fn announce() {
    // SAFETY: the name is NUL-terminated and outlives the call, which may leave out the answer.
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            wide(ENVIRONMENT).as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            5000,
            ptr::null_mut(),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::super::startup::tests::Scratch;
    use super::*;
    use windows_sys::Win32::System::Registry::REG_BINARY;

    const ENTRY: &str = r"C:\Users\Zoë\AppData\Local\BouBou\bin";

    #[test]
    fn path_gets_its_own_entry_and_then_is_as_before() {
        let scratch = Scratch::new("path");
        let environment = &scratch.keys.own;
        let record = &format!(r"{environment}\Path");
        assert!(add(environment, record, ENTRY).unwrap());
        assert_eq!(
            value(environment).unwrap(),
            Some((REG_EXPAND_SZ, ENTRY.into()))
        );
        assert!(remove(environment, record, &ENTRY.to_ascii_lowercase()).unwrap());
        assert_eq!(value(environment).unwrap(), None);

        for kind in [REG_SZ, REG_EXPAND_SZ] {
            for before in [r"C:\a", r"C:\a;", r#"%USERPROFILE%\go;;"C:\b c\";D:/é"#] {
                store(environment, kind, before).unwrap();
                assert!(add(environment, record, ENTRY).unwrap());
                assert!(!add(environment, record, ENTRY).unwrap());
                let (_, path) = value(environment).unwrap().unwrap();
                assert_eq!(path.matches(ENTRY).count(), 1);
                assert!(remove(environment, record, ENTRY).unwrap());
                assert!(!remove(environment, record, ENTRY).unwrap());
                assert_eq!(value(environment).unwrap(), Some((kind, before.to_owned())));
                assert_eq!(read(record, ENTRY, RRF_RT_ANY).unwrap(), None);
            }
        }
    }

    #[test]
    fn an_entry_of_someone_else_is_neither_repeated_nor_removed() {
        let scratch = Scratch::new("path-foreign");
        let environment = &scratch.keys.own;
        let record = &format!(r"{environment}\Path");
        let local = std::env::var("LOCALAPPDATA").unwrap();
        let entry = &format!(r"{local}\BouBou\bin");
        for (kind, before) in [
            (REG_SZ, entry.clone()),
            (REG_SZ, format!(r#"C:\a;"{entry}\";C:\b"#)),
            (REG_SZ, entry.to_uppercase().replace('\\', "/") + "/"),
            (REG_EXPAND_SZ, r"C:\a;%LocalAppData%\BouBou\bin\".into()),
        ] {
            store(environment, kind, &before).unwrap();
            assert!(!add(environment, record, entry).unwrap(), "{before}");
            assert!(!remove(environment, record, entry).unwrap());
            assert_eq!(value(environment).unwrap(), Some((kind, before)));
        }

        // What others did to PATH after BouBou stays too.
        store(environment, REG_SZ, r"C:\a").unwrap();
        add(environment, record, entry).unwrap();
        store(environment, REG_SZ, &format!(r"C:\new;{entry};C:\b")).unwrap();
        assert!(remove(environment, record, entry).unwrap());
        let path = value(environment).unwrap();
        assert_eq!(path, Some((REG_SZ, r"C:\new;C:\b".into())));

        write(environment, PATH, REG_BINARY, &[1, 2]).unwrap();
        assert!(add(environment, record, entry).is_err());
        let path = read(environment, PATH, RRF_RT_ANY).unwrap();
        assert_eq!(path, Some(vec![1, 2]));
    }

    #[test]
    fn only_a_launcher_of_boubou_is_replaced_or_removed() {
        let root = std::env::temp_dir().join(format!("boubou-command-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (data, source) = (root.join("BouBou"), root.join("boubou-launcher.exe"));
        let command = data.join(COMMAND);
        fs::create_dir_all(&data).unwrap();
        assert!(!ours(include_bytes!("../launcher.rs")));
        for version in ["one", "two"] {
            let launcher = [b"MZ".as_slice(), MARK, version.as_bytes()].concat();
            fs::write(&source, &launcher).unwrap();
            fs::write(data.join("boubou-launcher.new"), "mine").unwrap();
            install(&data, &source).unwrap();
            assert_eq!(fs::read(&command).unwrap(), launcher);
            assert_eq!(fs::read(data.join("boubou-launcher.new")).unwrap(), b"mine");
        }
        uninstall(&data).unwrap();
        uninstall(&data).unwrap();
        assert!(!data.join("bin").exists());

        fs::create_dir(data.join("bin")).unwrap();
        fs::write(&command, MARK).unwrap();
        let error = install(&data, &source).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        uninstall(&data).unwrap();
        assert_eq!(fs::read(&command).unwrap(), MARK);

        fs::write(&source, "no launcher").unwrap();
        fs::remove_file(&command).unwrap();
        assert!(install(&data, &source).is_err());
        assert!(!command.exists());
        fs::remove_dir_all(&root).unwrap();
    }
}

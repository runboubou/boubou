//! Start with Windows, through this user's `Run` key. It is on after the first launch, and
//! later launches never turn it back on. Windows Startup apps can disable the entry without
//! removing it; then the choice belongs to Windows settings.

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions, TryLockError},
    io, mem,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::PathBuf,
    ptr,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, ERROR_UNSUPPORTED_TYPE, WIN32_ERROR,
    },
    System::Registry::{
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_ROUTINE_FLAGS, REG_SZ, RRF_NOEXPAND, RRF_RT_ANY,
        RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegCloseKey, RegDeleteKeyValueW, RegDeleteKeyW,
        RegEnumValueW, RegGetValueW, RegOpenKeyExW, RegQueryInfoKeyW, RegSetKeyValueW,
    },
};

/// The value name in `Run` and in Startup apps' approvals.
const NAME: &str = "BouBou";
/// Windows starts BouBou with this alone, and so does Setup if nobody asked. No window opens then.
pub(super) const BACKGROUND: &str = "--background";
/// The last command offered. Only that exact entry may follow a moved copy.
pub(super) const OFFERED: &str = "StartWithWindowsOffered";

/// Where the choice lives, relative to `HKEY_CURRENT_USER`.
pub(super) struct Keys {
    run: String,
    approved: String,
    pub(super) own: String,
    lock_folder: Option<PathBuf>,
}

impl Keys {
    pub(super) fn user() -> Self {
        const VERSION: &str = r"Software\Microsoft\Windows\CurrentVersion";
        Self {
            run: format!(r"{VERSION}\Run"),
            approved: format!(r"{VERSION}\Explorer\StartupApproved\Run"),
            own: r"Software\BouBou".into(),
            // HKCU is shared even when desktop owners use different LOCALAPPDATA overrides.
            lock_folder: dirs::data_local_dir().map(|dir| dir.join("BouBou")),
        }
    }

    /// Serializes BouBou's mutations, not writes by other programs. Held only for the
    /// registry operation, so uninstall need not wait for or reveal the desktop owner.
    fn lock_run(&self) -> io::Result<File> {
        let folder = self.lock_folder.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "Local AppData is unavailable")
        })?;
        fs::create_dir_all(folder)?;
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(folder.join("startup.lock"))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                boubou_runtime::trace::trace("startup.lock.contended", format_args!(""));
                file.lock()?;
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
        Ok(file)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Startup {
    Off,
    On,
    /// Registered, but turned off in Windows Startup apps.
    Disabled,
}

/// The command that Windows runs at sign-in.
pub(super) fn command() -> io::Result<String> {
    let exe = std::env::current_exe()?;
    Ok(format!("\"{}\" {BACKGROUND}", exe.display()))
}

/// Turns Start with Windows on at this user's first launch. Later, while it stays registered,
/// points it at `command`, so a moved or updated copy still starts.
/// Returns whether to introduce the tray icon on this launch.
pub(super) fn launch(keys: &Keys, command: &str) -> io::Result<bool> {
    let _lock = keys.lock_run()?;
    let previous = read(&keys.own, OFFERED, RRF_RT_REG_SZ | RRF_NOEXPAND)?;
    if let Some(previous) = previous {
        if previous != bytes(command) && runs(keys, &previous)? {
            set_run(keys, command)?;
        }
        Ok(false)
    } else {
        // A name already in use still counts as an offer. Never retry it at login.
        write_text(&keys.own, OFFERED, command)?;
        if vacant(keys)? {
            write_text(&keys.run, NAME, command)?;
        }
        Ok(true)
    }
}

pub(super) fn state(keys: &Keys) -> io::Result<Startup> {
    if !runs(keys, &bytes(command()?))? {
        return Ok(Startup::Off);
    }
    // Startup apps keeps a flag byte first: odd when the person turned the entry off.
    Ok(match read(&keys.approved, NAME, RRF_RT_REG_BINARY)? {
        Some(flags) if flags.first().is_some_and(|flag| flag & 1 == 1) => Startup::Disabled,
        _ => Startup::On,
    })
}

pub(super) fn turn_on(keys: &Keys, command: &str) -> io::Result<()> {
    let _lock = keys.lock_run()?;
    if !vacant(keys)? && !runs(keys, &bytes(command))? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    set_run(keys, command)
}

pub(super) fn turn_off(keys: &Keys) -> io::Result<()> {
    remove_if_current(keys, &command()?)
}

fn vacant(keys: &Keys) -> io::Result<bool> {
    Ok(read(&keys.run, NAME, RRF_RT_ANY | RRF_NOEXPAND)?.is_none())
}

fn set_run(keys: &Keys, command: &str) -> io::Result<()> {
    // If the move fails, keep the old command so the next launch can retry it.
    write_text(&keys.run, NAME, command)?;
    write_text(&keys.own, OFFERED, command)
}

fn bytes(text: impl AsRef<OsStr>) -> Vec<u8> {
    text.as_ref()
        .encode_wide()
        .chain([0])
        .flat_map(u16::to_ne_bytes)
        .collect()
}

pub(super) fn write_text(key: &str, name: &str, text: impl AsRef<OsStr>) -> io::Result<()> {
    write(key, name, REG_SZ, &bytes(text))
}

/// Removes the value, if there is one.
pub(super) fn delete(key: &str, name: &str) -> io::Result<()> {
    // SAFETY: both names are NUL-terminated and outlive the call.
    let status =
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(key).as_ptr(), wide(name).as_ptr()) };
    match status {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        error => Err(os(error)),
    }
}

/// Removes the key if nothing is in it.
pub(super) fn delete_empty(key: &str) -> io::Result<()> {
    let key = wide(key);
    let (mut open, mut keys, mut values) = (ptr::null_mut(), 0, 0);
    // SAFETY: the name is NUL-terminated and outlives the calls. The handle is closed once, and
    // the counts are writable.
    let status = unsafe {
        match RegOpenKeyExW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut open,
        ) {
            ERROR_SUCCESS => {}
            ERROR_FILE_NOT_FOUND => return Ok(()),
            error => return Err(os(error)),
        }
        let status = RegQueryInfoKeyW(
            open,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null(),
            &mut keys,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut values,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        );
        RegCloseKey(open);
        if status == ERROR_SUCCESS && (keys, values) == (0, 0) {
            RegDeleteKeyW(HKEY_CURRENT_USER, key.as_ptr())
        } else {
            status
        }
    };
    match status {
        ERROR_SUCCESS => Ok(()),
        error => Err(os(error)),
    }
}

/// Keep the offer and any choice in Windows Startup apps. A sibling can own a different command.
pub(super) fn remove_if_current(keys: &Keys, command: &str) -> io::Result<()> {
    // The lock would bring back the data folder that BouBou's own uninstall has just removed.
    let command = bytes(command);
    if !runs(keys, &command)? {
        return Ok(());
    }
    let _lock = keys.lock_run()?;
    if runs(keys, &command)? {
        delete(&keys.run, NAME)?;
    }
    Ok(())
}

fn runs(keys: &Keys, command: &[u8]) -> io::Result<bool> {
    match read(&keys.run, NAME, RRF_RT_REG_SZ | RRF_NOEXPAND) {
        Ok(data) => Ok(data.as_deref() == Some(command)),
        Err(error) if error.raw_os_error() == Some(ERROR_UNSUPPORTED_TYPE as i32) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The value's bytes, or `None` when the key or value is missing.
pub(super) fn read(key: &str, name: &str, kind: REG_ROUTINE_FLAGS) -> io::Result<Option<Vec<u8>>> {
    let (key, name) = (wide(key), wide(name));
    loop {
        let mut size = 0u32;
        // SAFETY: a null buffer asks only for the size, written to `size`.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                kind,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut size,
            )
        };
        match status {
            ERROR_SUCCESS => {}
            ERROR_FILE_NOT_FOUND => return Ok(None),
            error => return Err(os(error)),
        }
        let mut data = vec![0u8; size as usize];
        // SAFETY: `data` holds `size` writable bytes.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                kind,
                ptr::null_mut(),
                data.as_mut_ptr().cast(),
                &mut size,
            )
        };
        match status {
            ERROR_SUCCESS => {
                data.truncate(size as usize);
                return Ok(Some(data));
            }
            ERROR_FILE_NOT_FOUND => return Ok(None),
            // The value grew between the two calls.
            ERROR_MORE_DATA => continue,
            error => return Err(os(error)),
        }
    }
}

/// Every text value of a key. One of another type or without a plain name is left out.
pub(super) fn texts(key: &str) -> io::Result<Vec<(String, OsString)>> {
    let mut open = ptr::null_mut();
    // SAFETY: the name is NUL-terminated and outlives the call, which writes a key handle.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut open,
        )
    };
    match status {
        ERROR_SUCCESS => {}
        ERROR_FILE_NOT_FOUND => return Ok(Vec::new()),
        error => return Err(os(error)),
    }
    let mut names = Vec::new();
    // The longest name that Windows allows, with its NUL.
    let mut name = vec![0; 16_384];
    loop {
        let mut length = name.len() as u32;
        // SAFETY: the key is open, and `length` is the size of `name`. It becomes the length of the
        // name without its NUL.
        let status = unsafe {
            RegEnumValueW(
                open,
                names.len() as u32,
                name.as_mut_ptr(),
                &mut length,
                ptr::null(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            break;
        }
        names.push(String::from_utf16(&name[..length as usize]));
    }
    // SAFETY: the key was opened above and is not used again.
    unsafe { RegCloseKey(open) };
    let text = |name: String| {
        let data = read(key, &name, RRF_RT_REG_SZ | RRF_NOEXPAND).ok()??;
        let units: Vec<_> = (data.as_chunks::<2>().0.iter())
            .map(|&pair| u16::from_ne_bytes(pair))
            .take_while(|&unit| unit != 0)
            .collect();
        Some((name, OsString::from_wide(&units)))
    };
    Ok(names.into_iter().flatten().filter_map(text).collect())
}

/// Writes the value, creating its key if needed.
pub(super) fn write(key: &str, name: &str, kind: u32, data: &[u8]) -> io::Result<()> {
    // SAFETY: the names are NUL-terminated and `data` is readable for its length.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            kind,
            data.as_ptr().cast(),
            mem::size_of_val(data) as u32,
        )
    };
    match status {
        ERROR_SUCCESS => Ok(()),
        error => Err(os(error)),
    }
}

fn os(error: WIN32_ERROR) -> io::Error {
    io::Error::from_raw_os_error(error as i32)
}

pub(super) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::{REG_BINARY, RegDeleteTreeW};

    /// Keys under a private branch of this user's registry, removed afterwards.
    pub(in super::super) struct Scratch {
        root: String,
        pub(in super::super) keys: Keys,
    }

    impl Scratch {
        pub(in super::super) fn new(test: &str) -> Self {
            let name = format!("BouBou-test-{}-{test}", std::process::id());
            let root = format!(r"Software\{name}");
            let scratch = Self {
                keys: Keys {
                    run: format!(r"{root}\Run"),
                    approved: format!(r"{root}\Approved"),
                    own: format!(r"{root}\Own"),
                    lock_folder: Some(std::env::temp_dir().join(name)),
                },
                root,
            };
            scratch.remove();
            scratch
        }

        fn remove(&self) {
            // SAFETY: the name is NUL-terminated; a missing key only fails.
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.root).as_ptr()) };
        }

        fn command(&self) -> Option<String> {
            let data = read(&self.keys.run, NAME, RRF_RT_REG_SZ).unwrap()?;
            let units: Vec<u16> = data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_ne_bytes(pair))
                .take_while(|&unit| unit != 0)
                .collect();
            Some(String::from_utf16(&units).unwrap())
        }

        fn approve(&self, flag: u8) {
            let mut flags = [0u8; 12];
            flags[0] = flag;
            write(&self.keys.approved, NAME, REG_BINARY, &flags).unwrap();
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            self.remove();
            let folder = self.keys.lock_folder.as_ref().unwrap();
            let _ = fs::remove_file(folder.join("startup.lock"));
            let _ = fs::remove_dir(folder);
        }
    }

    #[test]
    fn the_first_launch_turns_it_on_and_later_launches_follow_the_executable() {
        let scratch = Scratch::new("first");
        let keys = &scratch.keys;
        assert_eq!(state(keys).unwrap(), Startup::Off);
        let here = command().unwrap();
        assert!(launch(keys, r#""C:\one\boubou-desktop.exe" --background"#).unwrap());
        assert!(!launch(keys, &here).unwrap());
        assert_eq!(scratch.command(), Some(here));
        assert_eq!(state(keys).unwrap(), Startup::On);
    }

    #[test]
    fn a_later_launch_never_turns_it_back_on() {
        let scratch = Scratch::new("off");
        let keys = &scratch.keys;
        let here = command().unwrap();
        launch(keys, &here).unwrap();
        turn_off(keys).unwrap();
        turn_off(keys).unwrap();
        launch(keys, &here).unwrap();
        assert_eq!(state(keys).unwrap(), Startup::Off);
        assert_eq!(scratch.command(), None);
        turn_on(keys, &here).unwrap();
        assert_eq!(state(keys).unwrap(), Startup::On);
    }

    #[test]
    fn uninstall_removes_only_its_command_and_keeps_startup_choices() {
        let scratch = Scratch::new("remove");
        let keys = &scratch.keys;
        let installed = &command().unwrap();
        let other = r#""C:\elsewhere\boubou-desktop.exe" --background"#;
        remove_if_current(keys, installed).unwrap();
        assert_eq!(state(keys).unwrap(), Startup::Off);
        // Velopack's uninstall calls this after BouBou has removed its folder.
        assert!(!keys.lock_folder.as_ref().unwrap().exists());
        launch(keys, other).unwrap();
        scratch.approve(0x03);
        remove_if_current(keys, installed).unwrap();
        assert_eq!(scratch.command().as_deref(), Some(other));
        assert_eq!(state(keys).unwrap(), Startup::Off);
        let expanded = bytes(installed);
        let kind = windows_sys::Win32::System::Registry::REG_EXPAND_SZ;
        write(&keys.run, NAME, kind, &expanded).unwrap();
        launch(keys, installed).unwrap();
        assert!(turn_on(keys, installed).is_err());
        assert_eq!(state(keys).unwrap(), Startup::Off);
        remove_if_current(keys, installed).unwrap();
        assert_eq!(
            read(&keys.run, NAME, RRF_RT_ANY | RRF_NOEXPAND).unwrap(),
            Some(expanded)
        );
        delete(&keys.run, NAME).unwrap();
        turn_on(keys, installed).unwrap();
        remove_if_current(keys, installed).unwrap();
        launch(keys, installed).unwrap();
        assert_eq!(state(keys).unwrap(), Startup::Off);
        turn_on(keys, installed).unwrap();
        assert_eq!(state(keys).unwrap(), Startup::Disabled);
    }

    #[test]
    fn a_foreign_command_is_never_ours_even_if_it_appears_after_launch() {
        let here = command().unwrap();
        let bare = here.strip_suffix(" --background").unwrap();
        for foreign in [
            bare,
            r#""C:\other\boubou-desktop.exe" --background"#,
            "custom",
            "",
        ] {
            for first in [true, false] {
                let scratch = Scratch::new("foreign");
                let keys = &scratch.keys;
                if !first {
                    launch(keys, &here).unwrap();
                }
                write_text(&keys.run, NAME, foreign).unwrap();
                launch(keys, &here).unwrap();
                launch(keys, "moved").unwrap();
                assert_eq!(state(keys).unwrap(), Startup::Off);
                assert!(turn_on(keys, &here).is_err());
                turn_off(keys).unwrap();
                remove_if_current(keys, &here).unwrap();
                assert_eq!(scratch.command().as_deref(), Some(foreign));
            }
        }
    }

    #[test]
    fn windows_startup_apps_can_disable_and_approve_it() {
        let scratch = Scratch::new("approved");
        let keys = &scratch.keys;
        let here = command().unwrap();
        launch(keys, "previous").unwrap();
        scratch.approve(0x03);
        // A later launch keeps the path current without overriding the person's choice.
        launch(keys, &here).unwrap();
        assert_eq!(state(keys).unwrap(), Startup::Disabled);
        assert_eq!(scratch.command(), Some(here));
        scratch.approve(0x02);
        assert_eq!(state(keys).unwrap(), Startup::On);
    }
}

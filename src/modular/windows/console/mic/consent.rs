//! What the registry says about desktop apps and the microphone (#181 §3.6).
//! Microsoft documents the group policy and the switches in Windows Settings,
//! but not where Settings keeps the switches. `denies` therefore takes only an
//! explicit denial from here. This only reads: it never opens the microphone,
//! changes a setting or shows a prompt.

use super::denies;
use std::ptr;
use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_ROUTINE_FLAGS, RRF_RT_REG_DWORD,
    RRF_RT_REG_SZ, RegGetValueW,
};

/// The key of the group policy "Let Windows apps access the microphone".
const POLICY: &str = r"Software\Policies\Microsoft\Windows\AppPrivacy";
/// The PC's "Microphone access", and a user's "Let apps access your microphone".
const APPS: &str =
    r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";

/// A registry key, and the path below it where a hive starts.
type Hive<'a> = (HKEY, &'a str);

struct Hives<'a> {
    machine: Hive<'a>,
    user: Hive<'a>,
}

/// The real hives. Tests put both below a key of their own.
const WINDOWS: Hives<'static> = Hives {
    machine: (HKEY_LOCAL_MACHINE, ""),
    user: (HKEY_CURRENT_USER, ""),
};

/// Whether Windows explicitly keeps the microphone from desktop apps, for this
/// user or for the whole PC. Reads the settings on every call.
pub(in crate::windows) fn denied() -> bool {
    WINDOWS.denied()
}

impl Hives<'_> {
    fn denied(&self) -> bool {
        let name = "LetAppsAccessMicrophone";
        let policy = read(self.machine, POLICY, name, RRF_RT_REG_DWORD)
            .and_then(|data| data.try_into().ok())
            .map(u32::from_ne_bytes);
        // "Let desktop apps access your microphone".
        let desktop_apps = format!(r"{APPS}\NonPackaged");
        denies(
            policy,
            &[
                switch(self.machine, APPS),
                switch(self.user, APPS),
                switch(self.user, &desktop_apps),
            ],
        )
    }
}

/// The text Windows Settings keeps for a switch.
fn switch(hive: Hive, key: &str) -> Option<String> {
    let data = read(hive, key, "Value", RRF_RT_REG_SZ)?;
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_ne_bytes(pair))
        .take_while(|&unit| unit != 0)
        .collect();
    String::from_utf16(&units).ok()
}

/// The value's bytes. `None` when it is missing, unreadable, of another type, or
/// too long to be a setting: `Prompt`, the longest text seen, takes 14 bytes.
fn read((root, top): Hive, key: &str, name: &str, kind: REG_ROUTINE_FLAGS) -> Option<Vec<u8>> {
    let (key, name) = (wide(&format!("{top}{key}")), wide(name));
    let mut data = vec![0u8; 16];
    let mut size = data.len() as u32;
    // SAFETY: the names are NUL-terminated, and `data` holds `size` writable bytes.
    let status = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            name.as_ptr(),
            kind,
            ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut size,
        )
    };
    data.truncate(size as usize);
    (status == ERROR_SUCCESS).then_some(data)
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Registry::{
        REG_BINARY, REG_DWORD, REG_SZ, RegDeleteTreeW, RegSetKeyValueW,
    };

    // Written out in full, so that a wrong path in the code fails a test.
    const STORE: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";
    const NON_PACKAGED: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone\NonPackaged";
    const APP_PRIVACY: &str = r"Software\Policies\Microsoft\Windows\AppPrivacy";
    /// The hive and the key of each switch in Windows Settings.
    const SWITCHES: [(&str, &str); 3] = [("pc", STORE), ("user", STORE), ("user", NON_PACKAGED)];

    /// Both hives under a private branch of this user's registry, removed afterwards.
    struct Scratch {
        root: String,
    }

    impl Scratch {
        fn new(test: &str) -> Self {
            let root = format!(r"Software\BouBou-test-{}-mic-{test}", std::process::id());
            let scratch = Self { root };
            scratch.remove();
            scratch
        }

        fn remove(&self) {
            // SAFETY: the name is NUL-terminated; a missing key only fails.
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide(&self.root).as_ptr()) };
        }

        fn denied(&self) -> bool {
            let [pc, user] = ["pc", "user"].map(|hive| format!(r"{}\{hive}\", self.root));
            let hives = Hives {
                machine: (HKEY_CURRENT_USER, &pc),
                user: (HKEY_CURRENT_USER, &user),
            };
            hives.denied()
        }

        fn write(&self, (hive, key): (&str, &str), name: &str, kind: u32, data: &[u8]) {
            let key = format!(r"{}\{hive}\{key}", self.root);
            // SAFETY: the names are NUL-terminated and `data` is readable for its length.
            let status = unsafe {
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    wide(&key).as_ptr(),
                    wide(name).as_ptr(),
                    kind,
                    data.as_ptr().cast(),
                    data.len() as u32,
                )
            };
            assert_eq!(status, ERROR_SUCCESS, "{key}");
        }

        fn switch(&self, at: (&str, &str), text: &str) {
            self.write(at, "Value", REG_SZ, &bytes(text));
        }

        fn policy(&self, kind: u32, value: u32) {
            let at = ("pc", APP_PRIVACY);
            self.write(at, "LetAppsAccessMicrophone", kind, &value.to_ne_bytes());
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            self.remove();
        }
    }

    fn bytes(text: &str) -> Vec<u8> {
        wide(text)
            .iter()
            .flat_map(|unit| unit.to_ne_bytes())
            .collect()
    }

    #[test]
    fn every_switch_in_windows_settings_denies_on_its_own() {
        let scratch = Scratch::new("switch");
        // A PC that has none of the settings yet.
        assert!(!scratch.denied());
        for at in SWITCHES {
            scratch.switch(at, "Deny");
            assert!(scratch.denied(), "{at:?}");
            scratch.switch(at, "Allow");
            assert!(!scratch.denied(), "{at:?}");
        }
    }

    #[test]
    fn the_group_policy_is_read_and_outranks_the_switches() {
        let scratch = Scratch::new("policy");
        scratch.policy(REG_DWORD, 2);
        assert!(scratch.denied());
        scratch.switch(("user", NON_PACKAGED), "Deny");
        scratch.policy(REG_DWORD, 1);
        assert!(!scratch.denied());
        scratch.policy(REG_DWORD, 0);
        assert!(scratch.denied());
    }

    #[test]
    fn a_setting_of_the_wrong_kind_denies_nothing() {
        let scratch = Scratch::new("kind");
        scratch.policy(REG_BINARY, 2);
        assert!(!scratch.denied());
        for at in SWITCHES {
            scratch.write(at, "Value", REG_BINARY, &bytes("Deny"));
            assert!(!scratch.denied(), "{at:?}");
            // Cut off at its NUL, this would read as a denial.
            scratch.switch(at, "Deny\0 and more than a setting holds");
            assert!(!scratch.denied(), "{at:?}");
        }
    }

    #[test]
    fn the_real_settings_are_this_pcs_and_this_users() {
        assert_eq!(WINDOWS.machine, (HKEY_LOCAL_MACHINE, ""));
        assert_eq!(WINDOWS.user, (HKEY_CURRENT_USER, ""));
    }
}

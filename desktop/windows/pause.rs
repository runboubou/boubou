//! Whether the person paused the setup of the runner, kept beside the choice about Start with
//! Windows, so a later launch does not go on by itself.

use super::startup::{Keys, read, write};
use std::io;
use windows_sys::Win32::System::Registry::{REG_DWORD, RRF_RT_REG_DWORD};

pub(super) const NAME: &str = "SetupPaused";

/// Paused too if the stored choice cannot be read, because going on can start a large download.
pub(super) fn stored(keys: &Keys) -> bool {
    match read(&keys.own, NAME, RRF_RT_REG_DWORD) {
        Ok(None) => false,
        Ok(Some(choice)) => choice != 0u32.to_ne_bytes(),
        Err(_) => true,
    }
}

pub(super) fn store(keys: &Keys, paused: bool) -> io::Result<()> {
    write(&keys.own, NAME, REG_DWORD, &u32::from(paused).to_ne_bytes())
}

#[cfg(test)]
mod tests {
    use super::super::startup::tests::Scratch;
    use super::*;
    use windows_sys::Win32::System::Registry::REG_SZ;

    #[test]
    fn it_goes_on_until_the_person_pauses_it_and_a_broken_choice_is_a_pause() {
        let scratch = Scratch::new("pause");
        let keys = &scratch.keys;
        assert!(!stored(keys));
        for paused in [true, false, true] {
            store(keys, paused).unwrap();
            assert_eq!(stored(keys), paused);
        }
        store(keys, false).unwrap();
        // The text "0".
        write(&keys.own, NAME, REG_SZ, &[b'0', 0, 0, 0]).unwrap();
        assert!(stored(keys));
    }
}

//! The person's choice about action assistance, kept beside the one about Start with Windows. It
//! is on until they turn it off.

use super::startup::{Keys, read, write};
use std::io;
use windows_sys::Win32::System::Registry::{REG_DWORD, RRF_RT_REG_DWORD};

pub(super) const NAME: &str = "ActionAssistance";

/// Off too if the stored choice cannot be read, because on can start a large download.
pub(super) fn allowed(keys: &Keys) -> bool {
    match read(&keys.own, NAME, RRF_RT_REG_DWORD) {
        Ok(None) => true,
        Ok(Some(choice)) => choice == 1u32.to_ne_bytes(),
        Err(_) => false,
    }
}

pub(super) fn allow(keys: &Keys, on: bool) -> io::Result<()> {
    write(&keys.own, NAME, REG_DWORD, &u32::from(on).to_ne_bytes())
}

#[cfg(test)]
mod tests {
    use super::super::startup::tests::Scratch;
    use super::*;
    use windows_sys::Win32::System::Registry::REG_SZ;

    #[test]
    fn it_is_on_until_the_person_turns_it_off_and_a_broken_choice_is_off() {
        let scratch = Scratch::new("assistance");
        let keys = &scratch.keys;
        assert!(allowed(keys));
        for on in [false, true, false] {
            allow(keys, on).unwrap();
            assert_eq!(allowed(keys), on);
        }
        write(&keys.own, NAME, REG_DWORD, &2u32.to_ne_bytes()).unwrap();
        assert!(!allowed(keys));
        // The text "1".
        write(&keys.own, NAME, REG_SZ, &[b'1', 0, 0, 0]).unwrap();
        assert!(!allowed(keys));
    }
}

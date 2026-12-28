//! Which app a mailbox belongs to, and the key it names.

use serde::{Deserialize, Serialize};

/// The app of a conversation. Where its mailbox is decides the kind, and nothing in a `hello` can
/// change that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum App<'a> {
    /// An app in the shared folder, by the app ID that its folder there is named after.
    Shared(&'a str),
    /// An app in a shipped or given folder, by the `game` of its `hello`.
    Named(&'a str),
}

impl<'a> App<'a> {
    pub(super) fn of(origin: &'a super::MailboxKind, game: &'a str) -> Self {
        match origin {
            super::MailboxKind::Shared(id) => Self::Shared(id),
            super::MailboxKind::Mod { id, .. } => Self::Named(id),
            super::MailboxKind::Fixed => Self::Named(game),
        }
    }
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
pub(crate) fn shared_input(id: &str) -> Option<std::path::PathBuf> {
    // The home directory can itself have aliases. No component below it
    // may redirect the mailbox that grants access to the microphone.
    #[cfg(debug_assertions)]
    if let Some(apps) = std::env::var_os("BOUBOU_TEST_APPS") {
        let folder = std::path::PathBuf::from(apps).canonicalize().ok()?.join(id);
        let input = folder.join("to_boubou.txt");
        return (input.canonicalize().ok()? == input && input.is_file()).then_some(folder);
    }
    let folder = dirs::home_dir()?
        .canonicalize()
        .ok()?
        .join(".boubou/apps")
        .join(id);
    let input = folder.join("to_boubou.txt");
    (input.canonicalize().ok()? == input && input.is_file()).then_some(folder)
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
impl super::Game {
    // A shared mailbox can follow a redirect for typing. Never let its resolved
    // destination acquire microphone authority if the named folder later changes.
    pub(crate) fn direct_input(&self) -> bool {
        let Some((folder, _)) = &self.mailbox else {
            return false;
        };
        match &self.link.origin {
            super::MailboxKind::Shared(id) => shared_input(id).as_ref() == Some(folder),
            super::MailboxKind::Mod { .. } => {
                folder
                    .join("to_boubou.txt")
                    .symlink_metadata()
                    .is_ok_and(|meta| meta.is_file())
                    && super::finder::still_a_mod(folder, folder.canonicalize().ok().as_deref())
            }
            super::MailboxKind::Fixed => false,
        }
    }
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
#[test]
fn replacing_a_redirect_does_not_grant_voice_to_the_old_destination() {
    use super::{Game, MailboxKind};
    use std::{fs, os::unix::fs::symlink, path::Path};

    if crate::test_support::passed_alone() {
        return;
    }
    let id = "org.example.game";
    let home = dirs::home_dir().unwrap().canonicalize().unwrap();
    let apps = home.join(".boubou/apps");
    let name = apps.join(id);
    let target = home.join("old");
    fs::create_dir_all(&apps).unwrap();
    fs::create_dir(&target).unwrap();
    symlink(&target, &name).unwrap();
    let open = |folder: &Path| {
        fs::write(folder.join("to_boubou.txt"), "").unwrap();
        let mut game = Game::at(folder.into(), MailboxKind::Shared(id.into())).unwrap();
        game.wait().unwrap();
        game
    };
    let old = open(&target);
    fs::remove_file(&name).unwrap();
    fs::create_dir(&name).unwrap();
    let current = open(&name);
    assert!(!old.direct_input());
    assert!(current.direct_input());
    let input = name.join("to_boubou.txt");
    fs::remove_file(&input).unwrap();
    symlink(target.join("to_boubou.txt"), input).unwrap();
    assert!(!current.direct_input());
}

/// A key or mouse button of the computer, whatever the keyboard layout calls it.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    /// The scan code, plus 128 for a key with the E0 prefix.
    Key(u8),
    /// 1 to 5: left, right, middle, back and forward.
    Mouse(u8),
}

pub(crate) fn is_app_id(name: &str) -> bool {
    name.len() <= 64
        && name.split(['.', '_', '-']).all(|group| {
            !group.is_empty()
                && (group.bytes()).all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

#[test]
fn an_app_id_is_groups_of_lowercase_letters_and_digits() {
    for name in ["a", "com.example.reader", "my-app_2", "7", &"x".repeat(64)] {
        assert!(is_app_id(name), "{name}");
    }
    for name in [
        "",
        ".",
        "..",
        ".a",
        "a.",
        "a..b",
        "a.-b",
        "-",
        "A",
        "Com.example",
        "a b",
        "a/b",
        "é",
        "a\n",
        "\u{1b}[2J",
        &"x".repeat(65),
    ] {
        assert!(!is_app_id(name), "{name:?}");
    }
}

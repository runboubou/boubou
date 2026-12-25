//! Which app a mailbox belongs to, and the key it names.

use serde::{Deserialize, Serialize};

/// The app of a conversation. Where its mailbox is decides the kind, and nothing in a `hello` can
/// change that.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum App<'a> {
    /// An app in the shared folder, by the app ID that its folder there is named after.
    Shared(&'a str),
    /// An app in a shipped or given folder, by the `game` of its `hello`.
    Named(&'a str),
}

#[cfg(any(windows, test))]
impl<'a> App<'a> {
    pub(super) fn of(origin: &'a super::MailboxKind, game: &'a str) -> Self {
        match origin {
            super::MailboxKind::Shared(id) => Self::Shared(id),
            super::MailboxKind::Mod { id, .. } => Self::Named(id),
            super::MailboxKind::Fixed => Self::Named(game),
        }
    }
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

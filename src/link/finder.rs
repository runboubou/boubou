//! Finds the mailboxes to watch: fixed places, and the folders that apps create in
//! `~/.boubou/apps`, each named after its app ID.
use super::{HEARTBEAT, folders, is_recent};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

/// The most entries read in the shared folder at a time, and the most mailboxes watched.
const LISTED: usize = 256;

struct Mailbox {
    folder: PathBuf,
    /// Its name in the shared folder, which `hello.game` must equal.
    app_id: Option<String>,
}

pub(crate) struct Mailboxes {
    /// The fixed places, then the others in the order they were found.
    watched: Vec<Mailbox>,
    /// The shared folder. It may not exist.
    apps: Option<PathBuf>,
    /// When to list the shared folder again.
    due: Instant,
    /// The size and time of each `to_boubou.txt` at the last listing.
    stamps: Option<HashMap<OsString, (u64, SystemTime)>>,
    /// Folders whose names were called invalid.
    noted: HashSet<OsString>,
}

/// Only these fixed places, without the shared folder.
impl From<Vec<PathBuf>> for Mailboxes {
    fn from(fixed: Vec<PathBuf>) -> Self {
        let watched = fixed.into_iter().map(|folder| Mailbox {
            folder,
            app_id: None,
        });
        Self {
            watched: watched.collect(),
            apps: None,
            due: Instant::now(),
            stamps: None,
            noted: HashSet::new(),
        }
    }
}

impl Mailboxes {
    /// The shipped places, those of each `given` folder and the shared folder of this user.
    pub fn new(given: Vec<PathBuf>) -> Self {
        Self::shared(dirs::home_dir(), folders(given))
    }

    pub(super) fn shared(home: Option<PathBuf>, fixed: Vec<PathBuf>) -> Self {
        Self {
            apps: home.map(|home| home.join(".boubou").join("apps")),
            ..fixed.into()
        }
    }

    pub fn folders(&self) -> impl Iterator<Item = &Path> {
        self.watched.iter().map(|mailbox| mailbox.folder.as_path())
    }

    /// Every watched place, for the player.
    pub fn places(&self) -> Vec<String> {
        let apps = self.apps.iter().map(|apps| apps.join("<app ID>"));
        let folders = self.folders().map(Path::to_owned).chain(apps);
        folders.map(|place| place.display().to_string()).collect()
    }

    /// The app ID that a watched folder requires. A given folder may have appeared in the shared
    /// one since the last listing, so list that again before trusting that there is none.
    pub fn app_id(&mut self, folder: &Path, notes: &mut Vec<String>) -> Option<String> {
        let id = |watched: &[Mailbox]| {
            let mailbox = watched.iter().find(|mailbox| mailbox.folder == folder)?;
            mailbox.app_id.clone()
        };
        id(&self.watched).or_else(|| {
            notes.extend(self.list());
            id(&self.watched)
        })
    }

    /// Once a second, watches the mailboxes in the shared folder that came into use. Returns
    /// notes for the player, which can hold any file name.
    pub fn look(&mut self, now: Instant) -> Vec<String> {
        if now < self.due {
            return Vec::new();
        }
        self.due = now + HEARTBEAT;
        self.list()
    }

    fn list(&mut self) -> Vec<String> {
        let mut notes = Vec::new();
        let Some(shared) = &self.apps else {
            return notes;
        };
        let before = self.stamps.replace(HashMap::new());
        let stamps = self.stamps.get_or_insert_default();
        let (Ok(entries), Ok(apps)) = (fs::read_dir(shared), shared.canonicalize()) else {
            return notes;
        };
        let real = |mailbox: &Mailbox| mailbox.folder.canonicalize().ok();
        let mut watched: Vec<_> = self.watched.iter().map(real).collect();
        for entry in entries.take(LISTED).flatten() {
            let (name, folder) = (entry.file_name(), entry.path());
            let Ok(meta) = fs::metadata(folder.join("to_boubou.txt")) else {
                continue;
            };
            let (true, Ok(modified), Ok(real)) =
                (meta.is_file(), meta.modified(), folder.canonicalize())
            else {
                continue;
            };
            let stamp = (meta.len(), modified);
            let changed = (before.as_ref()).is_some_and(|old| old.get(&name) != Some(&stamp));
            stamps.insert(name.clone(), stamp);

            let id = name.to_str().filter(|name| is_app_id(name));
            let itself = real == apps.join(&name);
            let mut known = false;
            for (mailbox, _) in (self.watched.iter_mut().zip(&watched))
                .filter(|(_, watched)| watched.as_ref() == Some(&real))
            {
                known = true;
                // A folder in the shared one needs its ID, even if it was also given.
                if mailbox.app_id.is_none() && (itself || is_entry(&mailbox.folder, &apps, &name)) {
                    mailbox.app_id = id.map(Into::into);
                }
            }
            if known {
                continue;
            }
            if let Some(id) = id {
                // A link to a folder beside it is not another app.
                let alias = !itself && real.parent() == Some(&apps);
                if (changed || is_recent(modified)) && !alias && self.watched.len() < LISTED {
                    self.watched.push(Mailbox {
                        folder,
                        app_id: Some(id.into()),
                    });
                    watched.push(Some(real));
                }
            } else if self.noted.len() < LISTED && self.noted.insert(name) {
                notes.push(format!(
                    "Ignored {}. Its name must be an app ID: up to 64 lowercase ASCII letters \
                     and digits, in groups joined by a single \".\", \"_\" or \"-\".",
                    folder.display()
                ));
            }
        }
        notes
    }
}

/// Whether `folder` is the entry `name` of `apps`, which may be a link to somewhere else.
fn is_entry(folder: &Path, apps: &Path, name: &OsString) -> bool {
    folder.file_name() == Some(name)
        && (folder.parent()).is_some_and(|parent| parent.canonicalize().is_ok_and(|p| p == apps))
}

fn is_app_id(name: &str) -> bool {
    name.len() <= 64
        && name.split(['.', '_', '-']).all(|group| {
            !group.is_empty()
                && (group.bytes()).all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

#[cfg(test)]
impl Mailboxes {
    /// Lets the next look list the shared folder at once.
    pub(super) fn expire(&mut self) {
        self.due = Instant::now();
    }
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

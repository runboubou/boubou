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
pub(super) const LISTED: usize = 256;

struct Mailbox {
    folder: PathBuf,
    /// Where it was at the last listing, without links if the system could resolve them. `None` if
    /// it did not exist.
    real: Option<PathBuf>,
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
            real: None,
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
        let all = Self::shared(dirs::home_dir(), folders(given));
        // Windows does not take the home folder from an environment variable.
        #[cfg(debug_assertions)]
        if let Some(apps) = std::env::var_os("BOUBOU_TEST_APPS") {
            return Self {
                apps: Some(apps.into()),
                ..all
            };
        }
        all
    }

    /// Only this folder, which requires `app_id` if there is one.
    #[cfg(any(target_os = "macos", windows, test))]
    pub(super) fn one(folder: PathBuf, app_id: Option<String>) -> Self {
        let mut one = Self::from(vec![folder]);
        one.watched[0].app_id = app_id;
        one
    }

    /// Whether these are `one` of this folder and app ID.
    #[cfg(any(target_os = "macos", windows, test))]
    pub(super) fn is_one(&self, folder: &Path, app_id: Option<&str>) -> bool {
        matches!(&self.watched[..], [one] if one.folder == folder && one.app_id.as_deref() == app_id)
    }

    /// The `real` folder of each mailbox that existed at the last listing, and the app ID that it
    /// requires.
    #[cfg(any(target_os = "macos", windows, test))]
    pub(super) fn found(&self) -> impl Iterator<Item = (&Path, Option<&str>)> {
        (self.watched.iter())
            .filter_map(|mailbox| Some((mailbox.real.as_deref()?, mailbox.app_id.as_deref())))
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

    /// The app ID that a watched folder requires, if any, or `None` if it is not watched. A given
    /// folder may have appeared in the shared one since the last listing, so list that again
    /// before trusting that there is no ID.
    pub fn app_id(&mut self, folder: &Path, notes: &mut Vec<String>) -> Option<Option<String>> {
        let id = |watched: &[Mailbox]| {
            let mailbox = watched.iter().find(|mailbox| mailbox.folder == folder)?;
            Some(mailbox.app_id.clone())
        };
        id(&self.watched).filter(Option::is_some).or_else(|| {
            notes.extend(self.list());
            id(&self.watched)
        })
    }

    /// Whether the next `look` lists the folders.
    pub fn due(&self, now: Instant) -> bool {
        now >= self.due
    }

    /// Once a second, watches the mailboxes in the shared folder that came into use. Returns
    /// notes for the player, which can hold any file name.
    pub fn look(&mut self, now: Instant) -> Vec<String> {
        if !self.due(now) {
            return Vec::new();
        }
        self.due = now + HEARTBEAT;
        self.list()
    }

    fn list(&mut self) -> Vec<String> {
        let mut notes = Vec::new();
        for mailbox in &mut self.watched {
            let folder = &mailbox.folder;
            // Some Windows volumes cannot resolve the path of a folder that works.
            mailbox.real =
                (folder.canonicalize().ok()).or_else(|| folder.is_dir().then(|| folder.clone()));
        }
        let Some(shared) = &self.apps else {
            return notes;
        };
        let before = self.stamps.replace(HashMap::new());
        let stamps = self.stamps.get_or_insert_default();
        let Ok(apps) = shared.canonicalize() else {
            return notes;
        };
        let mut ignore = |name: OsString| {
            if self.noted.len() < LISTED && !self.noted.contains(&name) {
                notes.push(format!(
                    "Ignored {}. Its name must be an app ID: up to 64 lowercase ASCII letters \
                     and digits, in groups joined by a single \".\", \"_\" or \"-\".",
                    shared.join(&name).display()
                ));
                self.noted.insert(name);
            }
        };
        // A folder in the shared one goes by its name there, even if it was given or its app was
        // renamed.
        let mut watched: Vec<Option<PathBuf>> = Vec::new();
        self.watched.retain_mut(|mailbox| {
            if let Some(real) = &mailbox.real
                && let Some(name) = name_in(&apps, real, &mailbox.folder)
            {
                let Some(id) = name.to_str().filter(|name| is_app_id(name)) else {
                    ignore(name);
                    return false;
                };
                if watched.contains(real) {
                    return false;
                }
                mailbox.folder = shared.join(id);
                mailbox.app_id = Some(id.into());
            }
            watched.extend(mailbox.real.clone());
            true
        });
        let Ok(entries) = fs::read_dir(shared) else {
            return notes;
        };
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

            if watched.contains(&real) {
                continue;
            }
            if let Some(id) = name.to_str().filter(|name| is_app_id(name)) {
                // A link to a folder beside it is not another app.
                let alias = real != apps.join(id) && real.parent() == Some(&apps);
                if (changed || is_recent(modified)) && !alias && self.watched.len() < LISTED {
                    self.watched.push(Mailbox {
                        folder,
                        real: Some(real.clone()),
                        app_id: Some(id.into()),
                    });
                    watched.push(real);
                }
            } else {
                ignore(name);
            }
        }
        notes
    }
}

/// The name in `apps` of a folder there, or of a link there to a `real` folder elsewhere.
fn name_in(apps: &Path, real: &Path, folder: &Path) -> Option<OsString> {
    if real.parent() == Some(apps) {
        return real.file_name().map(Into::into);
    }
    let parent = folder.parent()?.canonicalize().ok()?;
    (folder.file_name().filter(|_| parent == apps)).map(Into::into)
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

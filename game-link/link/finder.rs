//! Discover direct children of app and game storage folders, alongside fixed mailboxes.
use super::{HEARTBEAT, app::is_app_id, is_recent};
use serde::Deserialize;
use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::{Instant, SystemTime},
};

/// Bound both the work per folder and the number of active dynamic mailboxes.
pub(super) const LISTED: usize = 256;

fn direct_directory(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    meta.is_dir()
}

/// A discovered mod keeps its identity only while both it and its storage root are direct.
pub(super) fn still_a_mod(folder: &Path, real: Option<&Path>) -> bool {
    real == Some(folder)
        && folder.parent().is_some_and(direct_directory)
        && direct_directory(folder)
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum MailboxKind {
    Fixed,
    Shared(String),
    /// A game owns all mods in this storage folder. A mod's own name is opaque.
    Mod {
        id: String,
        log: Option<PathBuf>,
    },
}

struct Mailbox {
    folder: PathBuf,
    real: Option<PathBuf>,
    origin: MailboxKind,
    fixed: bool,
}

#[derive(Clone, Deserialize)]
struct Game {
    id: String,
    storage: Option<String>,
    /// One log relative to the game home. Mods cannot grant themselves access to other files.
    log: Option<String>,
}

struct Root {
    path: PathBuf,
    /// The game for a mod directory, or None for the shared app directory.
    game: Option<Game>,
    cursor: Option<fs::ReadDir>,
    /// Old mailboxes to check for a second write on the next heartbeat.
    stale: Vec<(PathBuf, (u64, SystemTime))>,
}

pub(crate) struct Mailboxes {
    watched: Vec<Mailbox>,
    roots: Vec<Root>,
    due: Instant,
    noted: HashSet<OsString>,
}

/// Only these fixed places, without discovery.
impl From<Vec<PathBuf>> for Mailboxes {
    fn from(fixed: Vec<PathBuf>) -> Self {
        Self {
            watched: fixed
                .into_iter()
                .map(|folder| Mailbox {
                    folder,
                    real: None,
                    origin: MailboxKind::Fixed,
                    fixed: true,
                })
                .collect(),
            roots: Vec::new(),
            due: Instant::now(),
            noted: HashSet::new(),
        }
    }
}

impl Mailboxes {
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
    pub fn new(given: Vec<PathBuf>) -> Self {
        let all = Self::configured(include_str!("mailboxes.json"), dirs::home_dir(), given);
        // Windows does not take the home folder from an environment variable.
        #[cfg(debug_assertions)]
        if let Some(apps) = std::env::var_os("BOUBOU_TEST_APPS") {
            let mut all = all;
            all.roots.retain(|r| r.game.is_some());
            all.root(apps.into(), None);
            return all;
        }
        all
    }

    pub(super) fn configured(shipped: &str, home: Option<PathBuf>, given: Vec<PathBuf>) -> Self {
        #[derive(Deserialize)]
        struct Shipped {
            folder: String,
            mailboxes: Vec<String>,
            #[serde(default)]
            apps: Vec<Game>,
        }
        let shipped: Vec<Shipped> = serde_json::from_str(shipped).expect("valid mailbox list");
        let mut all = Self::from(Vec::new());
        let mut fixed = Vec::new();
        let mut add = |folder: &Path, spec: &Shipped, fixed: &mut Vec<PathBuf>| {
            for game in &spec.apps {
                if let Some(storage) = &game.storage {
                    all.root(folder.join(storage), Some(game.clone()));
                }
            }
            for path in &spec.mailboxes {
                fixed.push(folder.join(path));
            }
        };
        if let Some(home) = &home {
            for game in &shipped {
                add(
                    &home.join(game.folder.trim_start_matches("~/")),
                    game,
                    &mut fixed,
                );
            }
        }
        for folder in given {
            for game in &shipped {
                add(&folder, game, &mut fixed);
            }
            fixed.push(folder);
        }
        if let Some(home) = home {
            all.root(home.join(".boubou/apps"), None);
        }
        let mut seen = HashSet::new();
        fixed.retain(|p| seen.insert(p.clone()));
        Self {
            roots: all.roots,
            ..fixed.into()
        }
    }

    fn root(&mut self, path: PathBuf, game: Option<Game>) {
        if !self.roots.iter().any(|r| r.path == path) {
            self.roots.push(Root {
                path,
                game,
                cursor: None,
                stale: Vec::new(),
            });
        }
    }

    #[cfg(any(target_os = "macos", windows, test))]
    pub(super) fn one(folder: PathBuf, origin: MailboxKind) -> Self {
        let mut one = Self::from(vec![folder]);
        one.watched[0].origin = origin;
        one
    }

    pub(super) fn is_mod(&self) -> bool {
        matches!(&self.watched[..], [m] if matches!(m.origin, MailboxKind::Mod { .. }))
    }

    #[cfg(any(target_os = "macos", windows, test))]
    pub(super) fn is_one(&self, folder: &Path, origin: &MailboxKind) -> bool {
        matches!(&self.watched[..], [one] if one.folder == folder && &one.origin == origin)
    }

    #[cfg(any(target_os = "macos", windows, test))]
    pub(super) fn found(&self) -> impl Iterator<Item = (&Path, &MailboxKind)> {
        self.watched
            .iter()
            .filter_map(|mailbox| Some((mailbox.real.as_deref()?, &mailbox.origin)))
    }

    pub fn folders(&self) -> impl Iterator<Item = &Path> {
        self.watched.iter().map(|mailbox| mailbox.folder.as_path())
    }

    /// A desktop discovery pass already chose this game and rechecks its location.
    pub(super) fn bound(&self) -> bool {
        self.roots.is_empty() && self.watched.len() == 1
    }

    pub(super) fn newest(&self) -> Option<PathBuf> {
        self.folders()
            .filter_map(|folder| {
                let changed = fs::metadata(folder.join("to_boubou.txt"))
                    .ok()?
                    .modified()
                    .ok()?;
                Some((changed, folder))
            })
            .max()
            .map(|(_, folder)| folder.to_owned())
    }

    pub fn places(&self) -> Vec<String> {
        let roots = self.roots.iter().map(|r| {
            r.path.join(if r.game.is_some() {
                "<mod ID>"
            } else {
                "<app ID>"
            })
        });
        self.folders()
            .map(Path::to_owned)
            .chain(roots)
            .map(|p| p.display().to_string())
            .collect()
    }

    /// A given folder may have appeared in the shared directory since the last listing.
    pub(super) fn origin(&mut self, folder: &Path, notes: &mut Vec<String>) -> Option<MailboxKind> {
        let kind = |watched: &[Mailbox]| {
            let mailbox = watched.iter().find(|m| m.folder == folder)?;
            Some(mailbox.origin.clone())
        };
        let origin = kind(&self.watched)?;
        if matches!(origin, MailboxKind::Fixed) && !self.roots.is_empty() {
            notes.extend(self.list());
            return kind(&self.watched);
        }
        Some(origin)
    }

    pub fn due(&self, now: Instant) -> bool {
        now >= self.due
    }

    pub fn look(&mut self, now: Instant) -> Vec<String> {
        if !self.due(now) {
            return Vec::new();
        }
        self.due = now + HEARTBEAT;
        self.list()
    }

    fn list(&mut self) -> Vec<String> {
        let mut notes = Vec::new();
        let shared = self.roots.iter().find(|r| r.game.is_none());
        let apps = shared.and_then(|r| r.path.canonicalize().ok());
        let noted = &mut self.noted;
        let mut ignore = |path: &Path, name: OsString| {
            if noted.len() < LISTED && noted.insert(name) {
                notes.push(format!(
                    "Ignored {}. Its name must be an app ID: up to 64 lowercase ASCII letters \
                     and digits, in groups joined by a single \".\", \"_\" or \"-\".",
                    path.display()
                ));
            }
        };
        let mut watched = HashSet::new();
        let full = self.watched.len() >= LISTED;
        self.watched.retain_mut(|m| {
            // Some Windows volumes cannot resolve a given folder that works.
            m.real = m
                .folder
                .canonicalize()
                .ok()
                .or_else(|| (m.fixed && m.folder.is_dir()).then(|| m.folder.clone()));
            let Some(real) = &m.real else { return m.fixed };
            if !m.fixed {
                if matches!(m.origin, MailboxKind::Mod { .. })
                    && !still_a_mod(&m.folder, Some(real))
                {
                    return false;
                }
                let path = m.folder.join("to_boubou.txt");
                if !fs::symlink_metadata(path).is_ok_and(|meta| {
                    meta.is_file() && (!full || meta.modified().is_ok_and(is_recent))
                }) {
                    return false;
                }
            }
            // A shared app goes by its own ID even if also given directly, linked or renamed.
            if let (Some(shared), Some(apps)) = (shared, &apps)
                && let Some(name) = name_in(apps, real, &m.folder)
            {
                let Some(id) = name.to_str().filter(|name| is_app_id(name)) else {
                    ignore(&m.folder, name);
                    return false;
                };
                if watched.contains(real) {
                    return false;
                }
                m.folder = shared.path.join(id);
                m.origin = MailboxKind::Shared(id.into());
            }
            watched.insert(real.clone());
            true
        });
        'next_root: for root in &mut self.roots {
            // An explicit game home may be linked, but its storage directory must be direct.
            if root.game.is_some() && !direct_directory(&root.path) {
                continue;
            }
            let Ok(base) = root.path.canonicalize() else {
                continue;
            };
            if root.game.is_some() && apps.as_ref().is_some_and(|a| base.starts_with(a)) {
                continue;
            }
            let Some(mut entries) = root.cursor.take().or_else(|| fs::read_dir(&base).ok()) else {
                continue;
            };
            // A directory can span many heartbeats. Compare old files once before
            // advancing the cursor, charging both visits to the same listing budget.
            let mut stale = std::mem::take(&mut root.stale).into_iter();
            for _ in 0..LISTED {
                let (folder, before) = if let Some((folder, stamp)) = stale.next() {
                    (folder, Some(stamp))
                } else {
                    let Some(entry) = entries.next() else {
                        continue 'next_root;
                    };
                    let Ok(entry) = entry else { continue };
                    (entry.path(), None)
                };
                // The entry may be from a previous pass. Skip links before inspecting a mod.
                if folder.parent() != Some(&base)
                    || root.game.is_some() && !direct_directory(&folder)
                {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(folder.join("to_boubou.txt")) else {
                    continue;
                };
                let (true, Ok(modified), Ok(real)) =
                    (meta.is_file(), meta.modified(), folder.canonicalize())
                else {
                    continue;
                };
                if watched.contains(&real) {
                    continue;
                }
                let Some(name) = folder.file_name() else {
                    continue;
                };
                let origin = if let Some(game) = &root.game {
                    // Never follow another mod's link, including a junction on Windows.
                    if real != folder {
                        continue;
                    }
                    MailboxKind::Mod {
                        id: game.id.clone(),
                        log: game
                            .log
                            .as_ref()
                            .and_then(|log| Some(base.parent()?.join(log))),
                    }
                } else if let Some(id) = name.to_str().filter(|name| is_app_id(name)) {
                    if real != folder && real.parent() == Some(&base) {
                        continue;
                    }
                    MailboxKind::Shared(id.into())
                } else {
                    ignore(&folder, name.into());
                    continue;
                };
                if !is_recent(modified) {
                    let stamp = (meta.len(), modified);
                    let Some(old) = before else {
                        root.stale.push((folder, stamp));
                        continue;
                    };
                    if old == stamp {
                        continue;
                    }
                }
                if self.watched.len() < LISTED {
                    self.watched.push(Mailbox {
                        folder,
                        real: Some(real.clone()),
                        origin,
                        fixed: false,
                    });
                    watched.insert(real);
                }
            }
            root.cursor = Some(entries);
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

#[cfg(test)]
impl Mailboxes {
    /// Lets the next look list the shared folder at once.
    pub(super) fn expire(&mut self) {
        self.due = Instant::now();
    }
}

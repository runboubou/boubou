//! Which program the host approved for which app in the shared folder: with an option at the start,
//! or in the menu at any time. Nothing that an app writes in that folder gets here.

use crate::shared::link::app::is_app_id;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The real path of the approved program, by app ID.
pub(crate) type Approved = BTreeMap<String, PathBuf>;

/// One approved program. Withdrawing it also ends it for those who already use it, without a lock.
#[derive(Debug)]
pub(in crate::windows) struct Approval {
    program: PathBuf,
    /// It came with an option, so the menu cannot change it.
    pub(in crate::windows) given: bool,
    withdrawn: AtomicBool,
}

impl Approval {
    pub(super) fn stands(&self) -> bool {
        !self.withdrawn.load(Ordering::SeqCst)
    }

    /// Whether this is the program at the path `real`. Windows ignores case in it.
    pub(super) fn covers(&self, real: &Path) -> bool {
        real.as_os_str().eq_ignore_ascii_case(&self.program) && self.stands()
    }
}

/// All approvals of this launch. The menu changes them while the key thread and the game link use
/// them. No path is resolved under the lock.
#[derive(Debug, Default)]
pub(crate) struct Approvals {
    programs: Mutex<BTreeMap<String, Arc<Approval>>>,
    changed: AtomicBool,
}

impl Approvals {
    /// `given` comes from the options and wins over what is `stored`.
    pub(crate) fn new(given: Approved, stored: Approved) -> Self {
        let approvals = Self::default();
        for (programs, given) in [(stored, false), (given, true)] {
            for (app_id, program) in programs {
                approvals.put(&app_id, program, given);
            }
        }
        // Nobody has used the ones before yet.
        approvals.take_changed();
        approvals
    }

    fn programs(&self) -> MutexGuard<'_, BTreeMap<String, Arc<Approval>>> {
        self.programs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn put(&self, app_id: &str, program: PathBuf, given: bool) {
        let approval = Approval {
            program,
            given,
            withdrawn: AtomicBool::new(false),
        };
        self.replace(app_id, Some(approval.into()));
    }

    fn replace(&self, app_id: &str, approval: Option<Arc<Approval>>) {
        let mut programs = self.programs();
        let before = match approval {
            Some(approval) => programs.insert(app_id.into(), approval),
            None => programs.remove(app_id),
        };
        if let Some(before) = before {
            before.withdrawn.store(true, Ordering::SeqCst);
        }
        self.changed.store(true, Ordering::SeqCst);
    }

    pub(in crate::windows) fn of(&self, app_id: &str) -> Option<Arc<Approval>> {
        self.programs().get(app_id).cloned()
    }

    /// Approves the program that the person chose for this app, and returns its real path. If it
    /// breaks a rule, everything stays as it is. `windows` is the Windows folder.
    pub(crate) fn approve(
        &self,
        app_id: &str,
        program: &Path,
        windows: &Path,
    ) -> Result<PathBuf, Refused> {
        let real = approvable(program, windows)?;
        self.put(app_id, real.clone(), false);
        Ok(real)
    }

    pub(crate) fn withdraw(&self, app_id: &str) {
        self.replace(app_id, None);
    }

    /// Whether anything has changed since the last call.
    pub(in crate::windows) fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::SeqCst)
    }
}

/// Why a program cannot be approved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Not the full path of an `.exe` file that exists.
    File,
    Runtime,
    /// In the Windows folder.
    System,
}

impl Refused {
    /// The rule, for the person who chose the program.
    pub(crate) fn rule(self) -> &'static str {
        match self {
            Self::File => "Choose an .exe file that BouBou can find.",
            Self::Runtime => {
                "BouBou cannot use a shared runtime, such as java.exe or python.exe, because it \
                 can run any app."
            }
            Self::System => "BouBou cannot use a program in the Windows folder.",
        }
    }
}

/// Programs that run other people's code, so one in front says nothing about the app.
const RUNTIMES: [&str; 6] = [
    "java.exe",
    "javaw.exe",
    "python.exe",
    "pythonw.exe",
    "node.exe",
    "dotnet.exe",
];

/// Reads each `<APP ID>=<PATH TO EXE>`. `None` if one breaks a rule or repeats an ID. `windows` is
/// the Windows folder.
pub(crate) fn from_options(options: &[OsString], windows: &Path) -> Option<Approved> {
    let mut approved = Approved::new();
    for option in options {
        let (id, program) = option.to_str()?.split_once('=')?;
        let program = approvable(Path::new(program), windows).ok()?;
        if !is_app_id(id) || approved.insert(id.into(), program).is_some() {
            return None;
        }
    }
    Some(approved)
}

/// Keeps the stored approvals that still follow the rules. Each path was a real one, with or without
/// the `\\?\` that Windows puts before it, so one that now leads somewhere else is another program.
pub(crate) fn from_stored(
    stored: impl IntoIterator<Item = (String, PathBuf)>,
    windows: &Path,
) -> Approved {
    let valid = |(app_id, program): (String, PathBuf)| {
        let real = approvable(&program, windows).ok()?;
        let plain = real.to_str().and_then(|real| real.strip_prefix(r"\\?\"));
        let same = real.as_os_str().eq_ignore_ascii_case(&program)
            || plain.is_some_and(|plain| program.as_os_str().eq_ignore_ascii_case(plain));
        (is_app_id(&app_id) && same).then_some((app_id, real))
    };
    stored.into_iter().filter_map(valid).collect()
}

/// The real path of a program that may be approved for an app.
fn approvable(program: &Path, windows: &Path) -> Result<PathBuf, Refused> {
    if !program.is_absolute() {
        return Err(Refused::File);
    }
    let real = program.canonicalize().map_err(|_| Refused::File)?;
    let name = real.file_name().ok_or(Refused::File)?;
    let exe = (real.extension()).is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    if !exe || !real.is_file() {
        return Err(Refused::File);
    }
    if (RUNTIMES.iter()).any(|runtime| name.eq_ignore_ascii_case(runtime)) {
        return Err(Refused::Runtime);
    }
    let windows = windows.canonicalize().map_err(|_| Refused::System)?;
    let mut parts = real.components();
    let in_windows = windows.components().all(|folder| {
        (parts.next()).is_some_and(|part| part.as_os_str().eq_ignore_ascii_case(folder))
    });
    if in_windows {
        return Err(Refused::System);
    }
    Ok(real)
}

#[cfg(test)]
pub(crate) mod tests;

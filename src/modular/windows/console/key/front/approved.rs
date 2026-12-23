//! Which program the host approved for which app in the shared folder. Nothing that an app writes
//! gets here.

use crate::shared::link::app::is_app_id;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The real path of the approved program, by app ID.
pub(crate) type Approved = BTreeMap<String, PathBuf>;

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
        let program = approvable(Path::new(program), windows)?;
        if !is_app_id(id) || approved.insert(id.into(), program).is_some() {
            return None;
        }
    }
    Some(approved)
}

/// The real path of a program that may be approved for an app.
fn approvable(program: &Path, windows: &Path) -> Option<PathBuf> {
    if !program.is_absolute() {
        return None;
    }
    let real = program.canonicalize().ok()?;
    let windows = windows.canonicalize().ok()?;
    let name = real.file_name()?;
    let mut parts = real.components();
    let in_windows = windows.components().all(|folder| {
        (parts.next()).is_some_and(|part| part.as_os_str().eq_ignore_ascii_case(folder))
    });
    let runtime = (RUNTIMES.iter()).any(|runtime| name.eq_ignore_ascii_case(runtime));
    let exe = (real.extension()).is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    (exe && real.is_file() && !runtime && !in_windows).then_some(real)
}

#[cfg(test)]
pub(crate) mod tests;

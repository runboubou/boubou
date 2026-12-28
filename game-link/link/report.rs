//! Reports are local, explicit, and never read the mailbox as a log.
use super::*;

const LOG_TAIL: usize = 4000;

#[derive(serde::Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Report {
    note: String,
    requests: Vec<u64>,
    mods: Vec<String>,
    log: Option<PathBuf>,
}

impl Report {
    fn bundle(&self, setup: &Setup, folder: &Path, origin: &MailboxKind) -> String {
        let mut text = format!(
            "Report: {}\nRequests: {:?}\nBouBou {} on {} {}\nGame: {}\nModels: {}\nMods: {}\n",
            self.note,
            self.requests,
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            setup.game,
            setup.models.fields(),
            self.mods.join(", ")
        );
        if let Some(log) = &self.log
            && !log.is_absolute()
            && let Ok(path) = folder.join(log).canonicalize()
            && let Some(name) = path.file_name().and_then(|name| name.to_str())
            && !["to_boubou.txt", "to_game.json", "to_game.json.tmp"]
                .iter()
                .any(|file| name.eq_ignore_ascii_case(file))
            && (matches!(origin, MailboxKind::Mod { log: Some(allowed), .. } if allowed == &path)
                || path.starts_with(folder))
            && path.is_file()
            && let Ok(log) = tail(&path)
        {
            text += &format!("\nGame log {name}, end:\n{log}\n");
        }
        anonymous(&text)
    }

    pub fn save(&self, setup: &Setup, folder: &Path, origin: &MailboxKind) -> Result<()> {
        use std::io::Write;
        let time = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos();
        let path = reports_folder()?.join(format!("game-link-{time}.txt"));
        let mut out = fs::File::create_new(path)?;
        out.write_all(self.bundle(setup, folder, origin).as_bytes())?;
        Ok(())
    }
}

/// The last `LOG_TAIL` characters of a file.
fn tail(path: &Path) -> std::io::Result<String> {
    use std::io::{Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    // Four bytes hold any character, so the read covers the tail even if a cut splits one.
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(4 * LOG_TAIL as u64)))?;
    let mut bytes = Vec::new();
    file.take(4 * LOG_TAIL as u64).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let skip = text.chars().count().saturating_sub(LOG_TAIL);
    Ok(text.chars().skip(skip).collect())
}

/// Replaces the home folder and the user name in `text`. On Windows both can also appear
/// under the short name the file system keeps for older programs, such as `JOHNSM~1`.
fn anonymous(text: &str) -> String {
    let Some(home) = dirs::home_dir() else {
        return text.into();
    };
    let text = without(text, &home);
    #[cfg(windows)]
    let text = match short(&home) {
        Some(short) if short != home => without(&text, &short),
        _ => text,
    };
    text
}

/// The short 8.3 form of an existing path. It equals `path` where Windows keeps none.
#[cfg(windows)]
fn short(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    let path: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut short = vec![0; 32_768];
    // SAFETY: path is terminated, and the buffer's capacity is in UTF-16 code units.
    let length =
        unsafe { GetShortPathNameW(path.as_ptr(), short.as_mut_ptr(), short.len() as u32) };
    let short = short.get(..length as usize).filter(|s| !s.is_empty())?;
    Some(std::ffi::OsString::from_wide(short).into())
}

fn without(text: &str, home: &Path) -> String {
    let text = text.replace(&*home.to_string_lossy(), "~");
    let Some(user) = home
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return text;
    };
    // Whole words in any case, so a short name does not cut into other words. ASCII case
    // changes keep byte offsets, so positions in `lower` hold in `text`.
    let (lower, user) = (text.to_ascii_lowercase(), user.to_ascii_lowercase());
    let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    let mut out = String::new();
    let mut from = 0;
    while let Some(at) = lower[from..].find(&user).map(|at| from + at) {
        let end = at + user.len();
        let whole = !word(text[..at].chars().next_back()) && !word(text[end..].chars().next());
        out += &text[from..at];
        out += if whole { "<user>" } else { &text[at..end] };
        from = end;
    }
    out + &text[from..]
}
/// The folder that reports are saved in. It is created if it is missing.
pub fn reports_folder() -> Result<PathBuf> {
    let folder = dirs::data_local_dir()
        .context("Cannot find a folder for reports")?
        .join("boubou")
        .join("reports");
    fs::create_dir_all(&folder)?;
    Ok(folder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::tests::{Folder, GAME, LLM};

    #[test]
    fn a_requested_report_can_include_the_declared_log_but_not_private_mail_or_other_folders() {
        let home = Folder::new();
        let folder = home.0.join("mod_storage/mod");
        fs::create_dir_all(&folder).unwrap();
        let log = home.0.join("console.txt");
        fs::write(
            &log,
            format!("old line\n{}\nlast line", "a".repeat(LOG_TAIL)),
        )
        .unwrap();
        fs::write(home.0.join("other.txt"), "private").unwrap();
        for name in ["to_boubou.txt", "to_game.json", "to_game.json.tmp"] {
            fs::write(folder.join(name), "private").unwrap();
        }
        let origin = MailboxKind::Mod {
            id: GAME.into(),
            log: Some(log),
        };
        let setup = Setup::parse(
            json!({"game":GAME,"llm":LLM,"instructions":"private"}),
            &origin,
        )
        .unwrap();
        for name in [
            "../../console.txt",
            "../../other.txt",
            "to_boubou.txt",
            "to_game.json",
            "to_game.json.tmp",
        ] {
            let Request::Report(report)=serde_json::from_value(json!({
                "type":"report","log":name,"note":"A turn stalled.","requests":[3],"mods":["Example"]
            })).unwrap() else {panic!()};
            let text = report.bundle(&setup, &folder, &origin);
            assert!(
                text.contains(LLM) && text.contains("Example") && text.contains("A turn stalled.")
            );
            assert_eq!(text.contains("last line"), name == "../../console.txt");
            assert!(!text.contains("old line") && !text.contains("private"));
        }
        #[cfg(unix)]
        {
            let log = home.0.join("console.txt");
            fs::remove_file(&log).unwrap();
            std::os::unix::fs::symlink("other.txt", log).unwrap();
            let report = Report {
                log: Some("../../console.txt".into()),
                ..Report::default()
            };
            assert!(!report.bundle(&setup, &folder, &origin).contains("private"));
        }
        assert_eq!(
            without("Test user in /home/user/log", Path::new("/home/user")),
            "Test <user> in ~/log"
        );
    }
}

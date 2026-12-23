use super::*;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A folder with programs, removed at the end.
pub(crate) struct Folder(pub(crate) PathBuf);

impl Folder {
    pub(crate) fn new() -> Self {
        static MADE: AtomicUsize = AtomicUsize::new(0);
        let made = MADE.fetch_add(1, Ordering::Relaxed);
        let name = format!("boubou-programs-{}-{made}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    /// Makes a file at this path in the folder.
    pub(crate) fn add(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "").unwrap();
        path
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn option(id: &str, program: &Path) -> OsString {
    format!("{id}={}", program.display()).into()
}

#[test]
fn each_app_id_gets_the_real_path_of_its_program() {
    let folder = Folder::new();
    // Only the first `=` ends the ID.
    let (reader, game) = (folder.add("Reader.exe"), folder.add("a=b/GAME.EXE"));
    let windows = folder.0.join("Windows");
    fs::create_dir(&windows).unwrap();
    // Not in the Windows folder, whose name it only begins with.
    let beside = folder.add("Windows Tools/tool.exe");
    let options = [
        option("com.example.reader", &folder.0.join("a=b/../Reader.exe")),
        option("projectzomboid", &game),
        option("tool", &beside),
    ];
    let approved = from_options(&options, &windows).unwrap();
    let real = |path: &Path| path.canonicalize().unwrap();
    let expected = [
        ("com.example.reader", &reader),
        ("projectzomboid", &game),
        ("tool", &beside),
    ];
    let expected = expected.map(|(id, path)| (id.to_owned(), real(path)));
    assert_eq!(approved, Approved::from(expected));
    assert_eq!(from_options(&[], &windows), Some(Approved::new()));
}

#[test]
fn an_option_that_breaks_a_rule_approves_nothing() {
    let folder = Folder::new();
    let windows = folder.0.join("Windows");
    let good = option("com.example.reader", &folder.add("Reader.exe"));
    let mut wrong = vec![
        // The same ID again, even with the same program.
        good.clone(),
        option("Reader", &folder.0.join("Reader.exe")),
        option("", &folder.0.join("Reader.exe")),
        option("a", Path::new("Reader.exe")),
        option("a", &folder.0.join("Absent.exe")),
        option("a", &folder.add("Reader")),
        option("a", &folder.add("Reader.exe.bak")),
        option("a", &folder.add("Windows/System32/cmd.exe")),
        "com.example.other".into(),
        folder.0.join("Reader.exe").into(),
        "a=".into(),
        "".into(),
    ];
    // As Windows would find it, in any case.
    let spelled = folder.add("WINDOWS/explorer.exe");
    wrong.push(option("a", &spelled));
    fs::create_dir_all(folder.0.join("Folder.exe")).unwrap();
    wrong.push(option("a", &folder.0.join("Folder.exe")));
    for name in ["java", "JAVAW", "python", "pythonw", "node", "dotnet"] {
        wrong.push(option("a", &folder.add(&format!("{name}.exe"))));
    }
    let one = std::slice::from_ref(&good);
    assert!(from_options(one, &windows).is_some());
    for wrong in wrong {
        let options = [good.clone(), wrong];
        assert_eq!(from_options(&options, &windows), None, "{options:?}");
    }
    // Without the Windows folder, no program is known to be outside it.
    assert_eq!(from_options(one, &folder.0.join("absent")), None);
}

#[cfg(unix)]
#[test]
fn a_relative_path_is_refused_even_if_it_leads_to_a_program() {
    let folder = Folder::new();
    let program = folder.add("Reader.exe");
    let here = std::env::current_dir().unwrap();
    let mut relative: PathBuf = here.components().skip(1).map(|_| "..").collect();
    relative.push(program.strip_prefix("/").unwrap());
    assert!(relative.is_file());
    for (path, approves) in [(&program, true), (&relative, false)] {
        let approved = from_options(&[option("a", path)], &here);
        assert_eq!(approved.is_some(), approves, "{path:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_link_counts_as_the_program_that_it_leads_to() {
    let folder = Folder::new();
    let windows = folder.0.join("Windows");
    let system = folder.add("Windows/explorer.exe");
    let link = |to: &Path, name: &str| {
        let link = folder.0.join(name);
        std::os::unix::fs::symlink(to, &link).unwrap();
        option("a", &link)
    };
    let reader = folder.add("Reader.exe");
    let approved = from_options(&[link(&reader, "Link.exe")], &windows).unwrap();
    assert_eq!(approved["a"], reader.canonicalize().unwrap());
    for wrong in [
        link(&folder.add("java.exe"), "Game.exe"),
        link(&system, "Tool.exe"),
    ] {
        assert_eq!(from_options(&[wrong], &windows), None);
    }
}

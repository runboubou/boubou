//! The Applications shortcut, session autostart and systemd user service of this account.
//!
//! All of them run the stable launcher, so updates and changed XDG settings never leave one behind.
//! A file that BouBou did not write stays as it is, and so does any link in its place.

use anyhow::{Context, Result, anyhow, ensure};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs,
    io::{self, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::symlink,
    },
    path::{Path, PathBuf},
    process::{Command, Output},
};

const RECORD: &[u8] = b"BouBou desktop entries\0";
const ENTRY: &str = "com.runboubou.boubou.desktop";
const SERVICE: &str = "boubou.service";
const UNIT: &str = include_str!("boubou.service");
/// In every file that BouBou writes and may later replace or remove.
const MARK: &str = "X-BouBou-Managed=true";

const PANEL: &str = "--panel";
const HIDDEN: &str = "--hidden";
const REFRESH: &str = "--refresh-shortcut";

/// Installs or repairs the shortcut and service without starting anything. After a graphical
/// install or deliberate open, later logins start the hidden panel. After a headless install, the
/// next graphical login only repairs the shortcut. A disabled login stays disabled. A headless
/// install can defer desktop entries in read-only directories until the next repair.
pub(super) fn register(graphical: bool) -> Result<()> {
    Places::user()?.register(graphical)
}

/// Repairs the shortcut for this session and removes the one-time entry that asked for it.
pub(super) fn refresh() -> Result<()> {
    Places::user()?.refresh()
}

/// Removes what BouBou registered, also under earlier XDG settings. Stop the host first.
pub(super) fn unregister() -> Result<()> {
    Places::user()?.unregister()?;
    // Without a user manager there is nothing to reload.
    let _ = systemctl(&["daemon-reload"]);
    Ok(())
}

/// Whether BouBou opens at login. Disabling it in desktop settings or systemd counts.
pub(super) fn login() -> bool {
    Places::user().is_ok_and(|places| places.login())
}

pub(super) fn set_login(enabled: bool) -> Result<()> {
    Places::user()?.set_login(enabled)
}

/// Starts the managed service. Returns `false` without a user manager, or if it would run a
/// service that BouBou did not install.
pub(super) fn start() -> Result<bool> {
    start_with(systemctl)
}

fn systemctl(args: &[&str]) -> io::Result<Output> {
    Command::new("systemctl").arg("--user").args(args).output()
}

fn start_with(systemctl: impl Fn(&[&str]) -> io::Result<Output>) -> Result<bool> {
    if !systemctl(&["daemon-reload"]).is_ok_and(|output| output.status.success()) {
        return Ok(false);
    }
    let found = systemctl(&["show", "--property=FragmentPath", "--value", SERVICE])?;
    let unit = OsString::from_vec(found.stdout.trim_ascii_end().to_vec());
    if ours(Path::new(&unit)).is_none() {
        return Ok(false);
    }
    let started = systemctl(&["start", SERVICE])?;
    ensure!(
        started.status.success(),
        "systemd could not start BouBou: {}",
        String::from_utf8_lossy(&started.stderr).trim_end()
    );
    Ok(true)
}

struct Places {
    /// `~/.local/opt/boubou`, wherever XDG settings point.
    program: PathBuf,
    /// `~/.config`, `$XDG_CONFIG_HOME` and the recorded folders that still exist. The user manager,
    /// an SSH shell and the desktop session can each see another value, but share one login setting.
    configs: Vec<PathBuf>,
    data: PathBuf,
}

impl Places {
    fn user() -> Result<Self> {
        let home = dirs::home_dir().context("This account has no home folder")?;
        let config = dirs::config_dir().context("This account has no config folder")?;
        let data = dirs::data_dir().context("This account has no data folder")?;
        Ok(Self::new(&home, config, data))
    }

    fn new(home: &Path, config: PathBuf, data: PathBuf) -> Self {
        let mut places = Self {
            program: home.join(".local/opt/boubou"),
            configs: vec![home.join(".config")],
            data,
        };
        let recorded = places.record().into_iter().filter_map(|path| {
            // The one-time autostart is gone after refresh, but its unit
            // still carries this account's login choice.
            let config = if path.ends_with(unit(Path::new(""))) {
                path.ancestors().nth(3)?
            } else if path.ends_with(autostart(Path::new(""))) {
                path.ancestors().nth(2)?
            } else {
                return None;
            };
            config.is_dir().then(|| config.to_owned())
        });
        for config in [config].into_iter().chain(recorded) {
            if !places.configs.contains(&config) {
                places.configs.push(config);
            }
        }
        places
    }

    fn register(&self, graphical: bool) -> Result<()> {
        self.record_bytes()?;
        // A blocked entry stays out of the record, where a missing autostart means disabled.
        let place = |path: PathBuf, text: String| {
            desktop_entry(graphical, write(&path, &text).map(|()| path))
        };
        let mut written = Vec::from_iter(place(self.shortcut(), self.entry(PANEL)?)?);
        // An unreadable choice must neither disable an existing service nor prevent its repair.
        let off = desktop_entry(graphical, self.off())?;
        for config in &self.configs {
            let (unit, autostart) = (unit(config), autostart(config));
            if !exists(&unit) && off != Some(true) {
                // Before the unit, because a unit without its link means that login is disabled.
                enable(&unit)?;
            }
            write(&unit, UNIT)?;
            if off == Some(true) && ours(&unit).is_some() {
                disable(&unit)?;
            }
            written.push(unit);
            if off == Some(false) {
                let hidden = graphical || ours(&autostart).is_some_and(|text| runs(&text, HIDDEN));
                let entry = self.entry(if hidden { HIDDEN } else { REFRESH })?;
                written.extend(place(autostart, entry)?);
            }
        }
        self.note(written)
    }

    fn refresh(&self) -> Result<()> {
        write(&self.shortcut(), &self.entry(PANEL)?)?;
        let mut record = self.record();
        let mut done = record.clone();
        done.extend(self.configs.iter().map(|config| autostart(config)));
        done.retain(|path| ours(path).is_some_and(|text| runs(&text, REFRESH)));
        // Forgotten before they go, because a recorded entry that is missing was disabled.
        record.retain(|path| !done.contains(path));
        record.insert(self.shortcut());
        self.save(&record)?;
        for path in done {
            remove(&path)?;
        }
        Ok(())
    }

    fn unregister(&self) -> Result<()> {
        let mut paths = self.record();
        paths.insert(self.shortcut());
        for config in &self.configs {
            paths.extend([unit(config), autostart(config)]);
        }
        for path in paths {
            if ours(&path).is_some() {
                if path.ends_with(SERVICE) {
                    disable(&path)?;
                }
                remove(&path)?;
            }
        }
        let record = self.program.join("registered");
        if !self.record().is_empty() {
            remove(&record)?;
        }
        Ok(())
    }

    fn login(&self) -> bool {
        matches!(self.off(), Ok(false))
            && self.configs.iter().any(|config| {
                ours(&unit(config)).is_some()
                    || ours(&autostart(config)).is_some_and(|text| runs(&text, HIDDEN))
            })
    }

    fn set_login(&self, enabled: bool) -> Result<()> {
        ensure!(
            !enabled || !self.configs.iter().any(|config| masked(&unit(config))),
            "{SERVICE} is masked. Run `systemctl --user unmask {SERVICE}` first."
        );
        for config in &self.configs {
            let (unit, autostart) = (unit(config), autostart(config));
            let managed = ours(&unit).is_some();
            if enabled {
                if managed {
                    enable(&unit)?;
                }
                write(&autostart, &self.entry(HIDDEN)?)?;
            } else {
                if managed {
                    disable(&unit)?;
                }
                if ours(&autostart).is_some() {
                    remove(&autostart)?;
                }
            }
        }
        self.note(self.configs.iter().map(|config| autostart(config)))
    }

    /// Whether the person turned login off anywhere: here, in systemd, or in desktop settings,
    /// which either edit the autostart entry or delete it.
    fn off(&self) -> Result<bool> {
        let record = self.record();
        for config in &self.configs {
            let (unit, autostart) = (unit(config), autostart(config));
            if masked(&unit) || ours(&unit).is_some() && !exists(&wants(&unit)) {
                return Ok(true);
            }
            if let Some(text) = ours(&autostart) {
                if disabled(&text) {
                    return Ok(true);
                }
            } else if record.contains(&autostart)
                && let Err(error) = autostart.symlink_metadata()
            {
                if error.kind() == io::ErrorKind::NotFound {
                    return Ok(true);
                }
                return Err(error).with_context(|| format!("Cannot check {}", autostart.display()));
            }
        }
        Ok(false)
    }

    /// The files that BouBou wrote and did not take back itself.
    fn record(&self) -> BTreeSet<PathBuf> {
        self.record_bytes()
            .unwrap_or_default()
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| OsString::from_vec(path.to_vec()).into())
            .collect()
    }

    /// A foreign record cannot authorize a new shortcut or a deletion.
    fn record_bytes(&self) -> Result<Vec<u8>> {
        let path = self.program.join("registered");
        if !exists(&path) {
            return Ok(Vec::new());
        }
        ensure!(
            path.symlink_metadata()?.is_file(),
            "{} is not a file.",
            path.display()
        );
        let bytes = fs::read(&path)?;
        ensure!(
            bytes.starts_with(RECORD),
            "Cannot replace {}.",
            path.display()
        );
        Ok(bytes[RECORD.len()..].to_vec())
    }

    fn note(&self, paths: impl IntoIterator<Item = PathBuf>) -> Result<()> {
        let mut record = self.record();
        record.extend(
            paths
                .into_iter()
                .filter(|path| ours(path).is_some() || !exists(path)),
        );
        self.save(&record)
    }

    fn save(&self, record: &BTreeSet<PathBuf>) -> Result<()> {
        self.record_bytes()?;
        if *record == self.record() {
            return Ok(());
        }
        let paths: Vec<_> = record
            .iter()
            .map(|path| path.as_os_str().as_bytes())
            .collect();
        replace(
            &self.program.join("registered"),
            &[RECORD, &paths.join(&0)].concat(),
        )
    }

    fn shortcut(&self) -> PathBuf {
        self.data.join("applications").join(ENTRY)
    }

    fn entry(&self, option: &str) -> Result<String> {
        let path = |name| {
            (self.program.join(name).into_os_string().into_string())
                .map_err(|path| anyhow!("A desktop entry cannot name {}", path.display()))
        };
        // Exec has its own quoting, below the escapes that all values share.
        let mut launcher = String::new();
        for character in path("boubou")?.chars() {
            match character {
                '"' | '`' | '$' | '\\' => launcher.extend(['\\', character]),
                '%' => launcher.push_str("%%"),
                _ => launcher.push(character),
            }
        }
        let value = |text: &str| text.replace('\\', r"\\").replace('\n', r"\n");
        let launcher = value(&launcher);
        let icon = value(&path("current/boubou.png")?);
        Ok(format!(
            "[Desktop Entry]\nType=Application\nName=BouBou\nExec=\"{launcher}\" {option}\n\
             Icon={icon}\nTerminal=false\nCategories=Utility;\n{MARK}\n"
        ))
    }
}

fn unit(config: &Path) -> PathBuf {
    config.join("systemd/user").join(SERVICE)
}

/// The link that `systemctl --user enable` makes and `disable` removes.
fn wants(unit: &Path) -> PathBuf {
    unit.with_file_name("default.target.wants").join(SERVICE)
}

fn autostart(config: &Path) -> PathBuf {
    config.join("autostart").join(ENTRY)
}

fn runs(entry: &str, option: &str) -> bool {
    entry
        .lines()
        .any(|line| line.starts_with("Exec=") && line.ends_with(option))
}

fn disabled(entry: &str) -> bool {
    entry
        .lines()
        .filter_map(|line| line.split_once('='))
        .any(|(key, value)| match key.trim() {
            "Hidden" => value.trim() == "true",
            // GNOME, Cinnamon and MATE each keep their own switch.
            key => key.ends_with("-Autostart-enabled") && value.trim() == "false",
        })
}

fn masked(unit: &Path) -> bool {
    fs::read_link(unit).is_ok_and(|target| target == Path::new("/dev/null"))
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// The text of a file that BouBou wrote. A link never counts, even one to such a file.
fn ours(path: &Path) -> Option<String> {
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    text.lines()
        .any(|line| line.strip_prefix("# ").unwrap_or(line) == MARK)
        .then_some(text)
}

fn disable(unit: &Path) -> Result<()> {
    let link = wants(unit);
    if fs::read_link(&link).is_ok_and(|target| target == unit) {
        remove(&link)?;
    }
    Ok(())
}

fn enable(unit: &Path) -> Result<()> {
    let link = wants(unit);
    if !exists(&link) {
        fs::create_dir_all(unit.with_file_name("default.target.wants"))?;
        symlink(unit, &link).with_context(|| format!("Could not create {}", link.display()))?;
    }
    Ok(())
}

fn desktop_entry<T>(graphical: bool, result: Result<T>) -> Result<Option<T>> {
    match result {
        Err(error)
            if !graphical
                && matches!(
                    super::kind(&error),
                    Some(io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem)
                ) =>
        {
            eprintln!("BouBou: {error:#}");
            Ok(None)
        }
        result => result.map(Some),
    }
}

/// Writes BouBou's file unless someone else's stands there.
fn write(path: &Path, text: &str) -> Result<()> {
    if exists(path) && ours(path).is_none_or(|old| old == text) {
        return Ok(());
    }
    replace(path, text.as_bytes())
}

fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let folder = path.parent().context("The file has no folder")?;
    let save = || -> io::Result<()> {
        fs::create_dir_all(folder)?;
        let mut file = tempfile::NamedTempFile::new_in(folder)?;
        file.write_all(bytes)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    };
    save().with_context(|| format!("Could not write {}", path.display()))
}

fn remove(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("Could not remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        os::unix::{fs::PermissionsExt, process::ExitStatusExt},
        process::ExitStatus,
    };

    fn places(home: &Path, xdg: Option<&str>) -> Places {
        let config = xdg.map_or(home.join(".config"), |name| home.join(name).join("config"));
        let data = home.join(xdg.unwrap_or(".local")).join("share");
        Places::new(home, config, data)
    }

    fn line(path: &Path, key: &str) -> String {
        let text = fs::read_to_string(path).unwrap();
        let value = text.lines().find_map(|line| line.strip_prefix(key));
        value.unwrap().to_owned()
    }

    #[test]
    fn a_graphical_install_registers_the_launcher_under_any_home() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("Zoë 家 100% $a\\b");
        let places = places(&home, None);
        places.register(true).unwrap();
        assert!(places.login());

        let quoted = format!(
            "{}/Zoë 家 100%% \\\\$a\\\\\\\\b/.local/opt/boubou/boubou",
            root.path().display()
        );
        let (config, shortcut) = (&places.configs[0], places.shortcut());
        assert_eq!(line(&shortcut, "Exec="), format!("\"{quoted}\" --panel"));
        assert_eq!(
            line(&autostart(config), "Exec="),
            format!("\"{quoted}\" --hidden")
        );
        assert_eq!(
            line(&shortcut, "Icon="),
            format!(
                "{}/Zoë 家 100% $a\\\\b/.local/opt/boubou/current/boubou.png",
                root.path().display()
            )
        );
        assert_eq!(
            line(&unit(config), "ExecStart="),
            "%h/.local/opt/boubou/boubou --host --login"
        );
        assert_eq!(fs::read_link(wants(&unit(config))).unwrap(), unit(config));

        // A headless repair keeps the hidden panel.
        fs::remove_file(&shortcut).unwrap();
        places.register(false).unwrap();
        assert!(exists(&shortcut));
        assert!(runs(&ours(&autostart(config)).unwrap(), HIDDEN));
    }

    #[test]
    fn a_headless_install_repairs_the_shortcut_once_in_a_changed_session() {
        let home = tempfile::tempdir().unwrap();
        places(home.path(), Some("ssh")).register(false).unwrap();
        let session = places(home.path(), Some("session"));
        let entry = autostart(&session.configs[0]);
        assert!(runs(&ours(&entry).unwrap(), REFRESH));

        session.refresh().unwrap();
        assert!(exists(&session.shortcut()));
        assert!(!exists(&entry));
        assert!(!exists(&autostart(&home.path().join("ssh/config"))));

        // A new process must also see the original unit, even after the entry is gone.
        let original = unit(&home.path().join("ssh/config"));
        disable(&original).unwrap();
        assert!(!places(home.path(), Some("session")).login());
        enable(&original).unwrap();
        let session = places(home.path(), Some("session"));
        assert!(session.login());
        session.register(true).unwrap();
        assert!(runs(&ours(&entry).unwrap(), HIDDEN));
        // The hidden panel is not the one-time entry.
        session.refresh().unwrap();
        assert!(exists(&entry));

        places(home.path(), None).unregister().unwrap();
        for place in ["ssh", "session"] {
            let old = places(home.path(), Some(place));
            assert!(!exists(&old.shortcut()));
            for config in &old.configs {
                assert!(!exists(&unit(config)) && !exists(&wants(&unit(config))));
                assert!(!exists(&autostart(config)));
            }
        }
        assert!(!exists(&session.program.join("registered")));
    }

    #[test]
    fn only_headless_installs_can_defer_unwritable_desktop_entries() {
        // SAFETY: geteuid has no preconditions. Root can write to these directories.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let places = places(home.path(), None);
        let config = &places.configs[0];
        let entries = [places.shortcut(), autostart(config)];
        let allow = |path: &Path, mode| {
            let folder = path.parent().unwrap();
            fs::create_dir_all(folder).unwrap();
            fs::set_permissions(folder, fs::Permissions::from_mode(mode)).unwrap();
        };
        for path in &entries {
            allow(path, 0o500);
        }
        for _ in 0..2 {
            places.register(false).unwrap();
            assert!(places.login() && exists(&wants(&unit(config))));
            assert!(entries.iter().all(|path| !exists(path)));
        }
        for path in &entries {
            assert!(places.register(true).is_err());
            allow(path, 0o700);
        }
        places.register(false).unwrap();
        assert!(places.login() && entries.iter().all(|path| ours(path).is_some()));

        for path in &entries {
            allow(path, 0);
        }
        places.register(false).unwrap();
        assert!(!places.login(), "do not start until the choice is known");
        fs::remove_file(unit(config)).unwrap();
        allow(&unit(config), 0o500);
        assert!(places.register(false).is_err());
        allow(&unit(config), 0o700);
        places.register(false).unwrap();
        assert!(ours(&unit(config)).is_some());
        for path in &entries {
            allow(path, 0o700);
        }
        assert!(places.login() && exists(&wants(&unit(config))));
        allow(&wants(&unit(config)), 0);
        assert!(!places.login());
        allow(&wants(&unit(config)), 0o700);
    }

    #[test]
    fn a_broken_data_path_still_fails_a_headless_install() {
        let home = tempfile::tempdir().unwrap();
        let places = places(home.path(), None);
        fs::create_dir_all(places.data.parent().unwrap()).unwrap();
        fs::write(&places.data, "not a folder").unwrap();
        assert!(places.register(false).is_err());
    }

    #[test]
    fn login_stays_disabled_however_it_was_turned_off() {
        fn edit(config: &Path, line: &str) {
            let entry = autostart(config);
            let text = fs::read_to_string(&entry).unwrap();
            fs::write(entry, format!("{text}{line}\n")).unwrap();
        }
        type Way = (&'static str, fn(&Places, &Path));
        let ways: [Way; 5] = [
            ("BouBou", |places, _| places.set_login(false).unwrap()),
            ("systemctl disable", |_, config| {
                fs::remove_file(wants(&unit(config))).unwrap()
            }),
            ("Hidden", |_, config| edit(config, "Hidden=true")),
            ("GNOME", |_, config| {
                edit(config, "X-GNOME-Autostart-enabled=false")
            }),
            ("KDE", |_, config| {
                fs::remove_file(autostart(config)).unwrap()
            }),
        ];
        for (way, disable) in ways {
            let home = tempfile::tempdir().unwrap();
            let first = places(home.path(), None);
            first.register(true).unwrap();
            disable(&first, &first.configs[0]);
            // Changed XDG settings do not turn it back on either.
            for places in [first, places(home.path(), Some("other"))] {
                places.register(true).unwrap();
                places.register(false).unwrap();
                assert!(!places.login(), "{way}");
            }
            let other = places(home.path(), Some("other"));
            assert!(!exists(&autostart(&other.configs[1])), "{way}");
            assert!(!exists(&wants(&unit(&other.configs[1]))), "{way}");
            other.set_login(true).unwrap();
            other.register(true).unwrap();
            assert!(other.login(), "{way}");
        }
    }

    #[test]
    fn disabling_and_removing_login_leave_foreign_wants_entries() {
        for linked in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let places = places(home.path(), None);
            let entry = wants(&unit(&places.configs[0]));
            fs::create_dir_all(entry.parent().unwrap()).unwrap();
            if linked {
                symlink(home.path().join("manual"), &entry).unwrap();
            } else {
                fs::write(&entry, "mine").unwrap();
            }
            places.register(true).unwrap();
            places.set_login(false).unwrap();
            places.unregister().unwrap();
            assert!(exists(&entry));
        }
    }

    #[test]
    fn foreign_files_and_links_are_kept() {
        let home = tempfile::tempdir().unwrap();
        let places = places(home.path(), None);
        let config = &places.configs[0];
        let manual = "[Service]\nExecStart=%h/.local/opt/boubou/boubou serve --headless\n";
        let target = home.path().join("dotfiles.desktop");
        fs::write(&target, places.entry(HIDDEN).unwrap()).unwrap();
        for path in [unit(config), autostart(config), places.shortcut()] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::write(unit(config), manual).unwrap();
        enable(&unit(config)).unwrap();
        symlink(&target, autostart(config)).unwrap();
        symlink(home.path().join("missing"), places.shortcut()).unwrap();

        places.register(true).unwrap();
        places.set_login(false).unwrap();
        places.set_login(true).unwrap();
        places.refresh().unwrap();
        places.unregister().unwrap();
        assert_eq!(fs::read_to_string(unit(config)).unwrap(), manual);
        assert!(exists(&wants(&unit(config))));
        assert_eq!(fs::read_link(autostart(config)).unwrap(), target);
        assert!(ours(&target).is_some());
        assert!(exists(&places.shortcut()));
    }

    #[test]
    fn a_masked_service_disables_login_until_it_is_unmasked() {
        let home = tempfile::tempdir().unwrap();
        let places = places(home.path(), None);
        let config = &places.configs[0];
        fs::create_dir_all(unit(config).parent().unwrap()).unwrap();
        symlink("/dev/null", unit(config)).unwrap();
        places.register(true).unwrap();
        assert!(!places.login() && !exists(&autostart(config)));
        assert!(places.set_login(true).is_err());
        assert!(masked(&unit(config)));
    }

    #[test]
    fn only_the_managed_service_starts_and_only_under_a_user_manager() {
        let home = tempfile::tempdir().unwrap();
        let managed = home.path().join("managed ü.service");
        let manual = home.path().join("manual.service");
        fs::write(&managed, UNIT).unwrap();
        fs::write(&manual, "[Service]\n").unwrap();
        let start = |unit: &Path, fails: &str| {
            let calls = RefCell::new(Vec::new());
            let result = start_with(|args| {
                calls.borrow_mut().push(args[0].to_owned());
                let mut stdout = unit.as_os_str().as_bytes().to_vec();
                stdout.push(b'\n');
                Ok(Output {
                    status: ExitStatus::from_raw(if args[0] == fails { 1 << 8 } else { 0 }),
                    stdout,
                    stderr: b"no launcher\n".to_vec(),
                })
            });
            (result, calls.into_inner())
        };
        let (started, calls) = start(&managed, "");
        assert!(started.unwrap());
        assert_eq!(calls, ["daemon-reload", "show", "start"]);
        for (unit, fails) in [(&managed, "daemon-reload"), (&manual, "")] {
            let (started, calls) = start(unit, fails);
            assert!(!started.unwrap());
            assert!(!calls.contains(&"start".to_owned()));
        }
        let error = start(&managed, "start").0.unwrap_err().to_string();
        assert!(error.ends_with("no launcher"), "{error}");
        assert!(!start_with(|_| Err(io::ErrorKind::NotFound.into())).unwrap());
    }

    #[test]
    fn the_host_turns_login_off_and_on_for_a_session_with_another_config_folder() {
        let home = tempfile::tempdir().unwrap();
        let session = || places(home.path(), Some("session"));
        let host = || places(home.path(), None);
        session().register(true).unwrap();
        let entry = autostart(&session().configs[1]);

        host().set_login(false).unwrap();
        assert!(!exists(&entry), "the session still opens the hidden panel");
        session().register(true).unwrap();
        assert!(!session().login() && !exists(&entry));

        host().set_login(true).unwrap();
        assert!(session().login(), "the session still counts as disabled");
        assert!(exists(&entry));
    }

    #[test]
    fn a_refresh_through_a_linked_config_folder_succeeds() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".config")).unwrap();
        fs::create_dir_all(home.path().join("alias")).unwrap();
        symlink(
            home.path().join(".config"),
            home.path().join("alias/config"),
        )
        .unwrap();
        let session = places(home.path(), Some("alias"));
        session.register(false).unwrap();
        session.refresh().unwrap();
        assert!(session.login());
    }
}

//! The disk image and terminal command start the same signed application.
//! Trial on the destination volume first. The installed app never depends on
//! the mounted image and can start offline from read-only Applications.
use super::bundle::{self, cli, executable, programs};
use crate::{unix, unix_path};
use anyhow::{Context, Result, ensure};
use boubou_desktop::{Action, Menu, Page, Row, install::VERSION};
use boubou_runtime::{installation, models::cache::account_root, sha256};
use std::{
    env,
    ffi::{CString, c_char},
    fs::{self, File},
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

unsafe extern "C" {
    fn bou_error(text: *const c_char);
    fn bou_login() -> bool;
    fn bou_running(bundle: *const c_char, stop: bool) -> bool;
    fn bou_trash(bundle: *const c_char) -> bool;
}

/// Who started this copy of BouBou.
#[derive(Clone, Copy)]
pub(super) enum Mode {
    /// The user, who sees any error.
    Open,
    /// The terminal command, which may also add `boubou` to PATH.
    Silent,
    /// An installed BouBou. Without `stop`, a running host defers the update.
    Update { stop: bool, background: bool },
}

pub(super) fn report(error: &anyhow::Error, silent: bool) {
    eprintln!("BouBou: {error:#}");
    if !silent {
        let text = unix::message(error);
        // SAFETY: shown from the main thread, outside the active menu callbacks.
        unsafe { bou_error(CString::new(text).unwrap_or_default().as_ptr()) };
    }
}

fn destination(home: &Path, shared: &Path) -> Result<PathBuf> {
    let system = shared.join("BouBou.app");
    let local = home.join("Applications/BouBou.app");
    if local.try_exists()? {
        return Ok(local);
    }
    if system.try_exists()? {
        return Ok(system);
    }
    if writable(shared)? {
        Ok(system)
    } else {
        fs::create_dir_all(local.parent().unwrap())?;
        Ok(local)
    }
}

/// Only a hint. The installation itself reports a refused write.
fn writable(folder: &Path) -> Result<bool> {
    let folder = CString::new(folder.as_os_str().as_bytes())?;
    // SAFETY: the path is valid for this call.
    Ok(unsafe { libc::access(folder.as_ptr(), libc::W_OK) } == 0)
}

// A precommitted digest lets either side of an interrupted atomic exchange
// launch without the network. A new file dragged in by hand needs its own trial.
fn remember(data: &Path, app: &Path, digest: &str, previous: Option<&str>) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(data)?;
    writeln!(file, "{digest} {}", sha256(File::open(cli(app))?)?)?;
    if let Some(old) = previous
        && let Some(command) = installation::accepted_cli(data, old)
    {
        writeln!(file, "{old} {command}")?;
    }
    file.as_file().sync_all()?;
    file.persist(data.join("installed-mac"))?;
    File::open(data)?.sync_all()?;
    Ok(())
}

fn accepted(data: &Path, digest: &str) -> bool {
    installation::accepted_cli(data, digest).is_some()
}

/// With `stop`, sends a normal AppKit termination request, which a busy app refuses.
fn running(app: &Path, stop: bool) -> Result<bool> {
    let path = CString::new(app.canonicalize()?.as_os_str().as_bytes())?;
    // SAFETY: the absolute path is valid for this call.
    Ok(unsafe { bou_running(path.as_ptr(), stop) })
}

/// With `new`, a process that is still leaving cannot stand in for the new version.
fn open(bundle: &Path, silent: bool, new: bool) -> Result<()> {
    let mut command = Command::new("/usr/bin/open");
    // Request this specific copy even though the disk image has the same identifier.
    if silent {
        command.args(["-g", "-j"]);
    }
    if !new && running(bundle, false)? {
        if silent {
            return Ok(());
        }
    } else {
        command.arg("-n");
    }
    command
        .arg(bundle)
        .arg("--args")
        .arg(if new { "--updated" } else { "--installed" });
    if silent {
        command.arg("--background");
    }
    ensure!(
        command.status()?.success(),
        "Cannot open the installed BouBou."
    );
    Ok(())
}

/// A reinstall may repair a failed trial. An ordinary launch of an accepted
/// app needs neither a trial nor the network.
fn ready(
    data: &Path,
    app: &Path,
    digest: &str,
    reinstall: bool,
    authorize: impl Fn(&Path) -> Result<()>,
) -> Result<bool> {
    let known = accepted(data, digest);
    let program = executable(app);
    if !known {
        authorize(&program)?;
    } else if !reinstall {
        return Ok(true);
    }
    if let Err(error) = unix::run(&program, "--setup-check") {
        return if reinstall { Ok(false) } else { Err(error) };
    }
    if !known {
        ensure!(
            sha256(File::open(&program)?)? == digest,
            "BouBou changed during startup."
        );
        authorize(&program)?;
        remember(data, app, digest, None)?;
    }
    Ok(true)
}

fn previous(app: &Path) -> PathBuf {
    app.with_file_name(".BouBou-previous.app")
}

fn discard_backup(app: &Path) -> Result<()> {
    let backup = previous(app);
    if backup.try_exists()? {
        bundle::verified(&backup)?;
        let _commands = unix::reserve(&programs(&backup))?;
        let _program = unix::reserve(&executable(&backup))?;
        let path = CString::new(backup.as_os_str().as_bytes())?;
        // SAFETY: return this verified previous app to the Trash without touching settings.
        ensure!(
            unsafe { bou_trash(path.as_ptr()) },
            "Cannot retire the previous BouBou."
        );
    }
    Ok(())
}

fn install(source: &Path, app: &Path, data: &Path, mode: Mode, gate: File) -> Result<()> {
    let home = unix::home()?;
    let parent = app.parent().unwrap();
    let exists = app.try_exists()?;
    ensure!(
        exists || !matches!(mode, Mode::Update { .. }),
        "BouBou is no longer installed."
    );
    let own = semver::Version::parse(VERSION)?;
    let launch = |installed: bool| {
        if matches!(mode, Mode::Silent) && installed {
            register(&home, app, true);
        }
        drop(gate);
        let quiet = match mode {
            Mode::Open => false,
            Mode::Silent => true,
            Mode::Update { background, .. } => background,
        };
        let new = installed && matches!(mode, Mode::Update { .. });
        open(app, quiet || !installed, new)?;
        if new {
            // Launch Services acknowledges the request before the new app
            // has verified its bundle. Keep rollback available until it has
            // claimed the bundle and released its startup gate.
            let owner = File::open(app)?;
            let startup = File::open(data)?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                if matches!(owner.try_lock_shared(), Err(fs::TryLockError::WouldBlock))
                    && startup.try_lock_shared().is_ok()
                {
                    break;
                }
                owner.unlock()?;
                ensure!(
                    std::time::Instant::now() < deadline,
                    "BouBou did not start."
                );
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        Ok(())
    };
    let mut old = None;
    let mut rollback = false;
    if exists {
        ensure!(
            app.symlink_metadata()?.is_dir(),
            "Unexpected application link."
        );
        let hash = sha256(File::open(executable(app))?)?;
        match bundle::verified(app) {
            Ok(version) => {
                ensure!(
                    version <= own || accepted(data, &hash),
                    "Open the installed BouBou to verify this newer version."
                );
                if version >= own && ready(data, app, &hash, true, unix::authorize)? {
                    return launch(true);
                }
                ensure!(version <= own, "Repair needs a newer installer.");
                rollback = true;
            }
            // Only the previously accepted executable may authorize in-place
            // repair of a bundle that lost a helper.
            Err(e) if !accepted(data, &hash) => return Err(e),
            Err(_) => {}
        }
        // A damaged app cannot be a rollback target, but a failed exchange
        // must leave its receipt valid for another repair.
        old = Some(hash);
    }
    let staging = tempfile::Builder::new()
        .prefix(".BouBou-")
        .tempdir_in(parent)
        .with_context(|| format!("Cannot install in {}.", parent.display()))?;
    let staged = staging.path().join("BouBou.app");
    bundle::stage(source, &staged)?;
    let program = executable(&staged);
    unix::authorize(&program)?;
    unix::run(&program, "--setup-check")?;
    let digest = sha256(File::open(&program)?)?;
    let commands = if exists {
        Some(unix::reserve(&programs(app))?)
    } else {
        None
    };
    if let Some(hash) = &old {
        ensure!(
            sha256(File::open(executable(app))?)? == *hash,
            "BouBou changed during installation."
        );
    }
    unix::authorize(&program)?;
    let mut stopped = false;
    let may_stop = !matches!(mode, Mode::Update { stop: false, .. });
    let owner = if exists {
        Some(match unix::reserve(&executable(app)) {
            Ok(pin) => pin,
            Err(e) if e.is::<unix::Busy>() && may_stop => {
                if !running(app, true)? {
                    return Err(e);
                }
                stopped = true;
                match unix::wait(&executable(app)) {
                    Ok(pin) => pin,
                    Err(error) => {
                        drop(commands);
                        let _ = launch(false);
                        return Err(error);
                    }
                }
            }
            Err(e) => return Err(e),
        })
    } else {
        None
    };
    let switch = || -> Result<()> {
        let from = if rollback {
            discard_backup(app)?;
            // Exchange the two final names. Even a crash immediately after
            // the swap leaves the previous release at its recovery path.
            let backup = previous(app);
            bundle::place(&staged, &backup, false)?;
            File::open(parent)?.sync_all()?;
            backup
        } else {
            staged.clone()
        };
        remember(data, &from, &digest, old.as_deref())?;
        bundle::place(&from, app, exists)?;
        Ok(())
    };
    if let Err(error) = switch() {
        drop((commands, owner));
        if stopped {
            let _ = launch(false);
        }
        return Err(error);
    }
    if exists && !rollback {
        // A damaged bundle may contain unrelated files. Never delete it recursively.
        let _ = staging.keep();
        let path = CString::new(staged.as_os_str().as_bytes())?;
        unsafe { bou_trash(path.as_ptr()) };
        let _ = fs::remove_dir(staged.parent().unwrap());
    }
    File::open(parent)?.sync_all()?;
    drop((commands, owner));
    if let Err(error) = launch(true) {
        if rollback {
            let guard = File::open(data)?;
            guard.try_lock().map_err(|_| unix::Busy)?;
            let _commands = unix::reserve(&programs(app))?;
            let _owner = unix::reserve(&executable(app))?;
            ensure!(
                sha256(File::open(executable(app))?)? == digest,
                "BouBou changed after installation."
            );
            let previous = previous(app);
            bundle::verified(&previous)?;
            bundle::place(&previous, app, true)?;
            drop((guard, _commands, _owner));
            // A failed candidate may still be showing a launch error at
            // this path. Always start the restored bundle itself.
            open(app, true, true)?;
        }
        return Err(error);
    }
    Ok(())
}

fn register(home: &Path, app: &Path, terminal: bool) -> bool {
    let target = cli(app);
    match unix_path::register(home, &target, terminal) {
        Ok(link) => unix_path::needs_path(home, &link),
        Err(error) => {
            eprintln!("{error}\nCommand: {}", target.display());
            false
        }
    }
}

/// Only prepare an update where we can install and restore the app
/// without administrator access.
fn replaceable(app: &Path) -> Result<bool> {
    // SAFETY: geteuid has no preconditions.
    let user = unsafe { libc::geteuid() };
    let backup = previous(app);
    Ok(writable(app.parent().unwrap())?
        && app.symlink_metadata()?.uid() == user
        && (!backup.try_exists()? || backup.symlink_metadata()?.uid() == user))
}

fn unattended(app: &Path) -> Result<bool> {
    if !replaceable(app)? {
        return Ok(false);
    }
    for path in [programs(app), executable(app)] {
        match unix::reserve(&path) {
            Err(e) if e.is::<unix::Busy>() => return Ok(false),
            result => drop(result?),
        }
    }
    Ok(true)
}

/// Whether the same update can succeed later without a new download.
pub(super) fn deferred(error: &anyhow::Error) -> bool {
    error.is::<unix::Busy>() || error.to_string() == boubou_desktop::install::VERIFY
}

/// Runs the installer in a verified disk image. An automatic update finishes
/// before this returns. The caller must hold no installation lock.
pub(crate) fn apply_update(file: &Path, automatic: bool, background: bool) -> Result<bool> {
    let exe = env::current_exe()?.canonicalize()?;
    let app = exe.ancestors().nth(3).context("Missing BouBou.app.")?;
    if automatic && !unattended(app)? {
        return Ok(false);
    }
    let mount = tempfile::Builder::new().prefix("BouBou-").tempdir()?;
    ensure!(
        Command::new("/usr/bin/hdiutil")
            .args(["attach", "-quiet", "-readonly", "-nobrowse", "-noautoopen"])
            .arg("-mountpoint")
            .arg(mount.path())
            .arg(file)
            .stdin(Stdio::null())
            .status()?
            .success(),
        "Cannot open the disk image."
    );
    if let Err(error) = bundle::verified(&mount.path().join("BouBou.app")) {
        let _ = Command::new("/usr/bin/hdiutil")
            .args(["detach", "-quiet", "-force"])
            .arg(mount.path())
            .status();
        return Err(error);
    }
    run_installer(&mount.keep(), automatic, background)
}

/// The shell outlives a host that quits, and then removes the mount.
fn run_installer(mount: &Path, automatic: bool, background: bool) -> Result<bool> {
    const RUN: &str = r#"
"$0/BouBou.app/Contents/MacOS/BouBou" "$@"; status=$?
/usr/bin/hdiutil detach -quiet -force "$0"; /bin/rmdir "$0"
exit $status"#;
    let mut command = Command::new("/bin/sh");
    command.args(["-c", RUN]).arg(mount).arg("--update");
    if !automatic {
        command.arg("--stop");
    }
    if background {
        command.arg("--background");
    }
    let status = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()?;
    if status.code() == Some(2) {
        return Ok(false);
    }
    ensure!(status.success(), "Installation did not finish.");
    Ok(true)
}

fn lock_account() -> Result<(PathBuf, File)> {
    let data = account_root()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&data)?;
    ensure!(
        data.symlink_metadata()?.is_dir(),
        "Invalid BouBou data folder."
    );
    let gate = File::open(&data)?;
    gate.try_lock().map_err(|_| unix::Busy)?;
    Ok((data, gate))
}

/// Homebrew can adopt the same app. `--force` must not replace another one,
/// and a copy in the other Applications folder would be a duplicate.
fn check_destination(home: &Path, shared: &Path, app: &Path, digest: &str) -> Result<()> {
    let local = home.join("Applications/BouBou.app");
    let system = shared.join("BouBou.app");
    let other = if app == system {
        local
    } else if app == local {
        system
    } else {
        anyhow::bail!("Install BouBou in Applications or your own Applications folder.");
    };
    ensure!(
        !other.try_exists()?,
        "BouBou is already installed at {}. Uninstall that copy first.",
        other.display()
    );
    // An upgrade can leave an empty bundle folder here.
    let program = executable(app);
    if program.try_exists()? {
        let _commands = unix::reserve(&programs(app))?;
        let owner = unix::reserve(&program)?;
        ensure!(
            sha256(&owner)? == digest,
            "A different BouBou is already installed at {}. Uninstall that copy first.",
            app.display()
        );
    }
    Ok(())
}

/// Homebrew replays the old cask's installer when it rolls back an upgrade.
/// Its version directory survives rollback but not uninstall or reinstall.
fn approve(
    data: &Path,
    app: &Path,
    destination: &Path,
    digest: &str,
    authorize: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    let marker = app
        .parent()
        .context("Missing cask directory.")?
        .join(".boubou-activated");
    if marker.symlink_metadata().is_ok_and(|entry| entry.is_file())
        && !executable(destination).try_exists()?
        && installation::accepted_cli(data, digest) == Some(sha256(File::open(cli(app))?)?)
    {
        return Ok(());
    }
    let program = executable(app);
    authorize(&program)?;
    unix::run(&program, "--setup-check")?;
    ensure!(
        sha256(File::open(&program)?)? == digest,
        "BouBou changed during startup."
    );
    authorize(&program)?;
    File::create_new(marker)?;
    remember_cask(data, app, digest)
}

// Homebrew can stop the newly installed app as part of a late rollback.
// Keep the other accepted pair until the next version is admitted.
fn remember_cask(data: &Path, app: &Path, digest: &str) -> Result<()> {
    let receipt = data.join("installed-mac");
    let previous = if receipt
        .symlink_metadata()
        .is_ok_and(|entry| entry.is_file())
    {
        fs::read_to_string(receipt)?
    } else {
        String::new()
    };
    let old = previous
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(host, _)| host)
        .find(|host| *host != digest);
    remember(data, app, digest, old)
}

/// Homebrew moves this staged app to `app` next. The receipt covers the same
/// bytes there, so the command works before the first launch.
pub(super) fn activate(app: &Path) -> Result<()> {
    let exe = env::current_exe()?.canonicalize()?;
    let source = exe.ancestors().nth(3).context("Missing BouBou.app.")?;
    ensure!(
        exe == executable(source) && bundle::verified(source)?.to_string() == VERSION,
        "Unexpected application bundle."
    );
    let home = unix::home()?;
    let (data, _gate) = lock_account()?;
    let digest = sha256(File::open(&exe)?)?;
    check_destination(&home, Path::new("/Applications"), app, &digest)?;
    approve(&data, source, app, &digest, unix::authorize).inspect_err(|_| {
        // A failed reinstall can leave Homebrew's empty placeholder in the
        // way of a retry. rmdir never removes a nonempty bundle.
        let _ = fs::remove_dir(app);
    })
}

/// Homebrew runs this in the installed app before an uninstall, upgrade or
/// reinstall, without saying which. Keep everything a launch cannot restore.
pub(super) fn stop() -> Result<()> {
    let exe = env::current_exe()?.canonicalize()?;
    let app = exe.ancestors().nth(3).context("Missing BouBou.app.")?;
    ensure!(exe == executable(app), "Unexpected application bundle.");
    let home = unix::home()?;
    let (data, gate) = lock_account()?;
    release(&home, &data, app, gate)
}

fn release(home: &Path, data: &Path, app: &Path, gate: File) -> Result<()> {
    let program = executable(app);
    let mut stopped = false;
    let result = (|| {
        let _commands = unix::reserve(&programs(app))?;
        let _owner = match unix::reserve(&program) {
            Err(e) if e.is::<unix::Busy>() && running(app, true)? => {
                stopped = true;
                unix::wait(&program)?
            }
            owner => owner?,
        };
        // The running host may hold this lock for a background download.
        let _update = crate::updates::reserve(data)?;
        discard_backup(app)?;
        // A rollback may have restored the second entry. Pin the actual app
        // as the next rollback target without approving any new bytes.
        let digest = sha256(File::open(&program)?)?;
        if let Some(command) = installation::accepted_cli(data, &digest)
            && sha256(File::open(cli(app))?)? == command
        {
            remember_cask(data, app, &digest)?;
        }
        unix_path::unlink(home, &cli(app))?;
        Ok(())
    })();
    drop(gate);
    if result.is_err() && stopped {
        let _ = open(app, true, false);
    }
    result
}

pub(super) fn trial() -> Result<()> {
    let exe = env::current_exe()?.canonicalize()?;
    let app = exe.ancestors().nth(3).context("Missing BouBou.app.")?;
    ensure!(
        exe == executable(app) && bundle::verified(app)?.to_string() == VERSION,
        "Unexpected application bundle."
    );
    unix::trial()
}

pub(super) struct Installed {
    home: PathBuf,
    app: PathBuf,
    _owner: File,
    needs_path: bool,
}

// An ordinary second launch leaves the existing owner alone. A launch
// requested by the installer must outwait its brief shared lock probe.
fn claim(app: &Path, relaunched: bool) -> Result<Option<File>> {
    let acquire = if relaunched {
        unix::wait
    } else {
        unix::reserve
    };
    match acquire(app) {
        Err(e) if e.is::<unix::Busy>() => Ok(None),
        result => result.map(Some),
    }
}

// A rejected launch must release its pin before the installer can restore
// the backup. Hand it to workers only after the bundle passes verification.
fn verify_launch(app: &Path, data: &Path) -> Result<()> {
    let pin = installation::pin_reader(&executable(app))?;
    let digest = sha256(&pin)?;
    // Verify nested workers too. The receipt only establishes whether
    // this account needs online activation.
    ensure!(
        bundle::verified(app)?.to_string() == VERSION,
        "Unexpected version."
    );
    ready(data, app, &digest, false, unix::authorize)?;
    Ok(installation::pin_desktop(&pin)?)
}

impl Installed {
    pub(super) fn start(mode: Mode, relaunched: bool) -> Result<Option<Self>> {
        let exe = env::current_exe()?.canonicalize()?;
        let source = exe
            .ancestors()
            .nth(3)
            .context("Missing application bundle.")?;
        ensure!(exe == executable(source), "Open BouBou.app.");
        let home = unix::home()?;
        let (data, mut gate) = lock_account()?;
        let app = destination(&home, Path::new("/Applications"))?;
        if !app.canonicalize().is_ok_and(|p| p == source) {
            // If Launch Services redirected the installed app to a temporary
            // location, do not recursively open that copy or strip quarantine.
            ensure!(
                !relaunched,
                "Move BouBou to Applications or your own Applications folder, then open it there."
            );
            ensure!(
                bundle::verified(source)?.to_string() == VERSION,
                "The installer does not match its files."
            );
            install(source, &app, &data, mode, gate)?;
            return Ok(None);
        }
        if matches!(mode, Mode::Open) && !relaunched {
            // The installer of an update needs this lock.
            drop(gate);
            // AppKit reports a login launch only once its event loop runs. Stay
            // quiet after an update whenever this could be one.
            // SAFETY: read the login item on the main thread.
            if crate::updates::on_launch(unsafe { bou_login() }) {
                return Ok(None);
            }
            gate = File::open(&data)?;
            gate.try_lock().map_err(|_| unix::Busy)?;
        }
        let admission = File::open(programs(&app))?;
        admission.try_lock_shared().map_err(|_| unix::Busy)?;
        let Some(owner) = claim(&app, relaunched)? else {
            return Ok(None);
        };
        verify_launch(&app, &data)?;
        let needs_path = register(&home, &app, matches!(mode, Mode::Silent));
        Ok(Some(Self {
            home,
            app,
            _owner: owner,
            needs_path,
        }))
    }

    pub(super) fn start_updates(&self) {
        if replaceable(&self.app).unwrap_or(false) {
            crate::updates::start();
        }
    }

    pub(super) fn settings(&self, menu: &mut Menu) {
        if self.needs_path {
            menu.settings.push(Row::item(
                "Add boubou to PATH…",
                Action::Show(Page::ConfirmPath),
            ));
        }
    }

    pub(super) fn add_path(&mut self) -> Result<()> {
        let link = unix_path::register(&self.home, &cli(&self.app), true)?;
        self.needs_path = unix_path::needs_path(&self.home, &link);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boubou_runtime::test_support::passed_alone;

    #[test]
    fn a_dragged_copy_needs_a_current_offer_after_its_trial() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir()?;
        let data = temp.path();
        let app = data.join("BouBou.app");
        let program = executable(&app);
        fs::create_dir_all(programs(&app))?;
        fs::write(cli(&app), "cli")?;
        fs::write(
            &program,
            "#!/bin/sh\n[ \"$1\" = --setup-check ] && : > \"$0.ran\" && [ ! -f \"$0.fail\" ]\n",
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
        let digest = sha256(File::open(&program)?)?;
        let verify = |path: &Path| {
            ensure!(
                !path.with_extension("ran").exists(),
                boubou_desktop::install::Unavailable
            );
            Ok(())
        };
        for reinstall in [false, true] {
            let withdrawn = |_: &Path| anyhow::bail!(boubou_desktop::install::Unavailable);
            assert!(ready(data, &app, &digest, reinstall, withdrawn).is_err());
            assert!(!program.with_extension("ran").exists());
            let error = ready(data, &app, &digest, reinstall, verify).unwrap_err();
            assert!(error.is::<boubou_desktop::install::Unavailable>());
            assert!(!accepted(data, &digest));
            fs::remove_file(program.with_extension("ran"))?;
        }
        assert!(ready(data, &app, &digest, false, |_| Ok(()))?);
        let offline = |_: &Path| panic!("accepted launch went online");
        fs::write(program.with_extension("fail"), "")?;
        assert!(ready(data, &app, &digest, false, offline)?);
        assert!(!ready(data, &app, &digest, true, offline)?);
        Ok(())
    }

    #[test]
    fn the_installer_probe_cannot_turn_a_relaunch_into_a_duplicate() -> Result<()> {
        let app = tempfile::tempdir()?;
        let probe = File::open(app.path())?;
        probe.try_lock_shared()?;
        assert!(claim(app.path(), false)?.is_none());
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(probe);
        });
        let owner = claim(app.path(), true)?;
        release.join().unwrap();
        assert!(owner.is_some());
        assert!(claim(app.path(), false)?.is_none());
        Ok(())
    }

    #[test]
    fn a_rejected_launch_releases_the_executable_for_rollback() -> Result<()> {
        if passed_alone() {
            return Ok(());
        }
        // The kernel must recognize this process, but the incomplete
        // bundle must fail the subsequent verification.
        let image = env::current_exe()?;
        let folder = tempfile::tempdir_in(image.parent().unwrap())?;
        let app = folder.path().join("BouBou.app");
        fs::create_dir_all(programs(&app))?;
        let program = executable(&app);
        fs::hard_link(image, &program)?;
        drop(installation::pin_reader(&program)?);
        assert!(verify_launch(&app, folder.path()).is_err());
        drop(unix::reserve(&program)?);
        Ok(())
    }

    #[test]
    fn an_automatic_update_defers_to_running_programs_and_protected_folders() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if passed_alone() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let app = temp.path().join("BouBou.app");
        fs::create_dir_all(programs(&app))?;
        fs::write(executable(&app), "host")?;
        assert!(unattended(&app)?);
        for path in [programs(&app), executable(&app)] {
            let running = File::open(path)?;
            running.try_lock_shared()?;
            assert!(!unattended(&app)?);
        }
        assert!(unattended(&app)?);
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o555))?;
        let protected = unattended(&app);
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755))?;
        assert!(!protected?);
        Ok(())
    }

    #[test]
    fn homebrew_can_restore_the_previous_app_after_repeated_failed_upgrades() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if passed_alone() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let data = temp.path();
        let stage = |version: &str| -> Result<(PathBuf, String)> {
            let app = data.join(version).join("BouBou.app");
            fs::create_dir_all(programs(&app))?;
            fs::write(cli(&app), version)?;
            let program = executable(&app);
            fs::write(&program, format!("#!/bin/sh\n# {version}\n"))?;
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700))?;
            Ok((app, sha256(File::open(program)?)?))
        };
        let offline = |_: &Path| anyhow::bail!("offline");
        let (old, digest) = stage("1")?;
        let target = data.join("BouBou.app");
        approve(data, &old, &target, &digest, |_| Ok(()))?;
        // A fresh staging of the same version still checks for withdrawal.
        let fresh = data.join("fresh/BouBou.app");
        fs::create_dir_all(programs(&fresh))?;
        fs::copy(executable(&old), executable(&fresh))?;
        fs::copy(cli(&old), cli(&fresh))?;
        assert!(approve(data, &fresh, &target, &digest, offline).is_err());
        fs::write(cli(&old), "different")?;
        assert!(approve(data, &old, &target, &digest, offline).is_err());
        fs::write(cli(&old), "1")?;
        for version in ["2", "3"] {
            let (new, next) = stage(version)?;
            assert!(approve(data, &new, &target, &next, offline).is_err());
            assert!(!accepted(data, &next) && accepted(data, &digest));
            // Homebrew can also fail after a successful activation.
            approve(data, &new, &target, &next, |_| Ok(()))?;
            assert!(accepted(data, &next));
            assert!(accepted(data, &digest));
            // Homebrew may stop the new app before replaying the old cask.
            release(data, data, &new, File::open(data)?)?;
            approve(data, &old, &target, &digest, offline)?;
            // The next upgrade stops the restored app first.
            release(data, data, &old, File::open(data)?)?;
        }
        Ok(())
    }

    #[test]
    fn an_update_cannot_recreate_an_uninstalled_app() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let target = root.join("BouBou.app");
        let mode = Mode::Update {
            stop: false,
            background: true,
        };
        let error = install(root, &target, root, mode, File::open(root)?).unwrap_err();
        assert_eq!(error.to_string(), "BouBou is no longer installed.");
        assert!(!target.exists());
        Ok(())
    }

    #[test]
    fn homebrew_cannot_add_a_second_app_or_replace_a_different_one() -> Result<()> {
        if passed_alone() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("home");
        let shared = temp.path().join("shared");
        let local = home.join("Applications/BouBou.app");
        let system = shared.join("BouBou.app");
        let digest = sha256(&b"same"[..])?;
        let check = |app: &Path| check_destination(&home, &shared, app, &digest);
        assert!(check(&temp.path().join("BouBou.app")).is_err());
        for (app, other) in [(&local, &system), (&system, &local)] {
            check(app)?;
            fs::create_dir_all(programs(app))?;
            check(app)?;
            fs::write(executable(app), "same")?;
            check(app)?;
            assert!(check(other).is_err());
            fs::write(executable(app), "different")?;
            assert!(!check(app).unwrap_err().is::<unix::Busy>());
            fs::remove_dir_all(app)?;
        }
        Ok(())
    }

    #[test]
    fn stopping_refuses_an_app_in_use_and_then_removes_only_its_link() -> Result<()> {
        use std::os::unix::fs::symlink;
        if passed_alone() {
            return Ok(());
        }
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let app = home.join("Applications/BouBou.app");
        fs::create_dir_all(programs(&app))?;
        fs::write(executable(&app), "host")?;
        fs::write(cli(&app), "cli")?;
        let link = unix_path::register(home, &cli(&app), false)?;
        let other = home.join("bin/boubou");
        fs::create_dir(home.join("bin"))?;
        symlink("/elsewhere/boubou", &other)?;
        fs::write(home.join(".zprofile"), "profile")?;
        for pinned in [programs(&app), executable(&app)] {
            let pin = File::open(pinned)?;
            pin.try_lock_shared()?;
            let error = release(home, home, &app, File::open(home)?).unwrap_err();
            assert!(error.is::<unix::Busy>());
            assert!(link.is_symlink());
        }
        let updating = crate::updates::reserve(home)?;
        let error = release(home, home, &app, File::open(home)?).unwrap_err();
        assert!(error.is::<unix::Busy>() && link.is_symlink());
        drop(updating);
        // Do not trash an unrelated folder at the backup path.
        fs::create_dir(previous(&app))?;
        assert!(release(home, home, &app, File::open(home)?).is_err());
        assert!(link.is_symlink() && previous(&app).is_dir());
        fs::remove_dir(previous(&app))?;
        release(home, home, &app, File::open(home)?)?;
        assert!(!link.is_symlink());
        assert!(other.is_symlink() && cli(&app).is_file());
        assert_eq!(fs::read(home.join(".zprofile"))?, b"profile");
        Ok(())
    }

    #[test]
    fn an_existing_install_wins_even_after_permissions_change() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let shared = temp.path().join("shared");
        let home = temp.path().join("home");
        fs::create_dir(&home)?;
        let local = home.join("Applications/BouBou.app");
        assert_eq!(destination(&home, &shared)?, local);
        fs::create_dir_all(&local)?;
        fs::create_dir(&shared)?;
        assert_eq!(destination(&home, &shared)?, local);
        fs::remove_dir(&local)?;
        fs::create_dir(shared.join("BouBou.app"))?;
        assert_eq!(destination(&home, &shared)?, shared.join("BouBou.app"));
        let system = shared.join("BouBou.app");
        fs::set_permissions(&system, std::os::unix::fs::PermissionsExt::from_mode(0o555))?;
        fs::set_permissions(&shared, std::os::unix::fs::PermissionsExt::from_mode(0o555))?;
        assert_eq!(destination(&home, &shared)?, system);
        fs::set_permissions(&shared, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        fs::create_dir_all(cli(&local).parent().unwrap())?;
        fs::write(cli(&local), b"cli")?;
        remember(&home, &local, "old", Some("other"))?;
        assert!(!accepted(&home, "other"));
        // A failed exchange must allow repair of the old app even if it lost its CLI.
        fs::remove_file(cli(&local))?;
        let staged = home.join("staged.app");
        fs::create_dir_all(programs(&staged))?;
        fs::write(cli(&staged), b"new cli")?;
        remember(&home, &staged, "new", Some("old"))?;
        assert!(accepted(&home, "new") && accepted(&home, "old") && !accepted(&home, "other"));
        Ok(())
    }
}

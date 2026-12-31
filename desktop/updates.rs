//! Only the installed desktop checks for updates. The timer can stage bytes,
//! never restart an app. Activation goes through the platform's installer.
use anyhow::{Result, ensure};
use boubou_desktop::{
    Action, Menu, Row,
    install::{self, Update},
};
use boubou_runtime::{models::cache::account_root, platform::files, sha256};
use reqwest::{StatusCode, blocking::Client, header};
use semver::Version;
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
        mpsc,
    },
    thread,
    time::Duration,
};

#[cfg(target_os = "linux")]
use crate::linux::apply_update;
#[cfg(target_os = "macos")]
use crate::macos::apply_update;
#[cfg(windows)]
use crate::windows::apply_update;

#[cfg(windows)]
const PACKAGE: &str = "update.exe";
#[cfg(target_os = "macos")]
const PACKAGE: &str = "update.dmg";
#[cfg(target_os = "linux")]
const PACKAGE: &str = "update.tar.gz";

const OFF: &str = "updates.off";
const PART: &str = "update.part";
const TARGET: &str = "update.target";
const FAILED: &str = "update.failed";

struct Settings {
    root: PathBuf,
    ready: AtomicBool,
    wake: mpsc::SyncSender<()>,
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

fn enabled(root: &Path) -> bool {
    matches!(root.join(OFF).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

pub(crate) fn settings(menu: &mut Menu) {
    let Some(settings) = SETTINGS.get() else {
        return;
    };
    add_settings(menu, enabled(&settings.root), settings.ready.load(Relaxed));
}

fn add_settings(menu: &mut Menu, active: bool, ready: bool) {
    menu.updates = Some(active);
    if active && ready {
        menu.settings
            .push(Row::item("Update Now", Action::UpdateNow));
    }
}

pub(crate) fn toggle() {
    let Some(settings) = SETTINGS.get() else {
        return;
    };
    let path = settings.root.join(OFF);
    if enabled(&settings.root) {
        if File::create_new(path).is_err() {
            return;
        }
    } else if clear(&settings.root, &[OFF]).is_err() {
        return;
    }
    refresh();
}

pub(crate) fn refresh() {
    if let Some(settings) = SETTINGS.get() {
        settings.ready.store(false, Relaxed);
        let _ = settings.wake.try_send(());
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn now(report: fn(&str), busy: &'static str) {
    let Some(settings) = SETTINGS.get() else {
        return;
    };
    if settings.ready.swap(false, Relaxed) {
        let _ = thread::Builder::new()
            .name("install update".into())
            .spawn(move || {
                let message = match activate(&settings.root, false, false) {
                    Ok(true) => return,
                    Ok(false) => busy,
                    Err(error) if error.is::<install::Unavailable>() => install::DOWNLOAD,
                    Err(_) => install::VERIFY,
                };
                refresh();
                report(message);
            });
    }
}

pub(crate) fn start() {
    if option_env!("BOUBOU_RELEASE_KEY").is_none() {
        return;
    }
    let Ok(root) = account_root() else { return };
    let (wake, changes) = mpsc::sync_channel(1);
    let settings = Settings {
        root,
        ready: AtomicBool::new(false),
        wake,
    };
    if SETTINGS.set(settings).is_err() {
        return;
    }
    let _ = thread::Builder::new()
        .name("updates".into())
        .spawn(move || {
            let settings = SETTINGS.get().unwrap();
            let mut retry = 0;
            loop {
                let result = if enabled(&settings.root) {
                    stage(&settings.root)
                } else {
                    Ok(false)
                };
                settings.ready.store(matches!(result, Ok(true)), Relaxed);
                let wait = if result.is_err() && retry < 2 {
                    retry += 1;
                    Duration::from_secs(60 * retry)
                } else {
                    retry = 0;
                    Duration::from_secs(12 * 3600)
                };
                if changes.recv_timeout(wait).is_ok() {
                    retry = 0;
                }
            }
        });
}

fn write(path: &Path, body: &str) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    tmp.write_all(body.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

fn clear(root: &Path, names: &[&str]) -> Result<()> {
    for name in names {
        let path = root.join(name);
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            meta => {
                let meta = meta?;
                ensure!(meta.is_file() && files::ordinary(&meta));
                fs::remove_file(path)?;
            }
        }
    }
    Ok(())
}

fn id(item: &Update) -> String {
    format!("{} {}", item.version, item.sha256)
}

fn target(root: &Path) -> Result<String> {
    let mut contents = String::new();
    files::managed_file(&root.join(TARGET), false)?
        .take(128)
        .read_to_string(&mut contents)?;
    Ok(contents)
}

fn matches_file(path: &Path, item: &Update) -> Result<bool> {
    let info = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    ensure!(info.is_file() && files::ordinary(&info));
    Ok(info.len() == item.size && sha256(files::managed_file(path, false)?)? == item.sha256)
}

fn stage(root: &Path) -> Result<bool> {
    let current = install::update()?;
    let lock = files::managed_file(&root.join("update.lock"), true)?;
    lock.try_lock()?;
    let Some(item) = current else {
        if root.join(TARGET).try_exists()? {
            clear(root, &[PACKAGE, PART, FAILED, TARGET])?;
        }
        return Ok(false);
    };
    prepare(root, &item)
}

fn prepare(root: &Path, item: &Update) -> Result<bool> {
    let package = root.join(PACKAGE);
    let part = root.join(PART);
    if !target(root).is_ok_and(|v| v == id(item)) {
        clear(root, &[PACKAGE, PART, FAILED])?;
        write(&root.join(TARGET), &id(item))?;
    } else if matches_file(&package, item)? {
        return Ok(true);
    }
    clear(root, &[PACKAGE])?;
    // stage holds update.lock through verification and rename. A child
    // may still hold the previous partial file descriptor until exec.
    let mut file = files::managed_file(&part, true)?;
    let bytes = file.metadata()?.len();
    if bytes != item.size {
        let offset = if bytes < item.size { bytes } else { 0 };
        ensure!(fs2::available_space(root)? >= item.size - offset);
        download(item, &mut file, offset, root)?;
        file.sync_all()?;
    }
    drop(file);
    if !matches_file(&part, item)? {
        clear(root, &[PART])?;
        anyhow::bail!("Invalid update download");
    }
    fs::rename(&part, &package)?;
    Ok(true)
}

fn download(item: &Update, file: &mut File, offset: u64, root: &Path) -> Result<()> {
    #[cfg(all(debug_assertions, not(test)))]
    if let Some(path) = option_env!("BOUBOU_TEST_OFFER") {
        let input = Path::new(path).with_file_name(item.url.rsplit('/').next().unwrap());
        return copy(File::open(input)?, file, 0, item.size, root);
    }
    let client = Client::builder();
    #[cfg(test)]
    let client = client.no_proxy();
    let client = client
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        // Blocking Response::read applies this limit to each read. Large
        // downloads can take longer while bytes continue to arrive.
        .timeout(Duration::from_secs(90))
        .build()?;
    let mut request = client.get(&item.url);
    if offset != 0 {
        request = request.header(header::RANGE, format!("bytes={offset}-"));
    }
    let response = request.send()?.error_for_status()?;
    let start = match response.status() {
        StatusCode::OK => 0,
        StatusCode::PARTIAL_CONTENT if offset > 0 => {
            let range = format!("bytes {offset}-{}/{}", item.size - 1, item.size);
            ensure!(
                response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .is_some_and(|v| v == &range)
            );
            offset
        }
        _ => anyhow::bail!("Update unavailable"),
    };
    ensure!(
        response
            .content_length()
            .is_none_or(|n| n == item.size - start)
    );
    copy(response, file, start, item.size, root)
}

fn copy(mut input: impl Read, file: &mut File, offset: u64, size: u64, root: &Path) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    file.set_len(offset)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut remaining = size - offset;
    let mut chunk = vec![0; 256 * 1024];
    while remaining != 0 {
        ensure!(enabled(root));
        let n = input.read(&mut chunk)?;
        ensure!(n > 0 && n as u64 <= remaining);
        file.write_all(&chunk[..n])?;
        remaining -= n as u64;
    }
    Ok(())
}

/// An installed program with no staged update does not wait for a connection.
pub(crate) fn on_launch(background: bool) -> bool {
    option_env!("BOUBOU_RELEASE_KEY").is_some()
        && account_root()
            .and_then(|root| activate(&root, true, background))
            .unwrap_or(false)
}

#[cfg(target_os = "macos")]
pub(crate) fn reserve(root: &Path) -> Result<File> {
    let lock = files::managed_file(&root.join("update.lock"), true)?;
    ensure!(try_activation(&lock)?, crate::unix::Busy);
    Ok(lock)
}

fn try_activation(lock: &File) -> Result<bool> {
    match lock.try_lock() {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

pub(crate) fn activate(root: &Path, automatic: bool, _background: bool) -> Result<bool> {
    let package = root.join(PACKAGE);
    let failed = root.join(FAILED);
    if !files::is_folder(root)? || !enabled(root) || !package.is_file() {
        return Ok(false);
    }
    let lock = files::managed_file(&root.join("update.lock"), true)?;
    // The Linux login service and graphical session can arrive together.
    // The second launch must wait before it pins the old release.
    #[cfg(target_os = "linux")]
    if automatic {
        if crate::linux::running() {
            return Ok(false);
        }
        lock.lock()?;
    } else if !try_activation(&lock)? {
        return Ok(false);
    }
    #[cfg(not(target_os = "linux"))]
    if !try_activation(&lock)? {
        return Ok(false);
    }
    if automatic && failed.try_exists()? {
        return Ok(false);
    }
    let target = target(root)?;
    let Some((version, _)) = target.split_once(' ') else {
        return Ok(false);
    };
    if Version::parse(version)? <= Version::parse(install::VERSION)? {
        return Ok(false);
    }
    let item = install::update()?.ok_or(install::Unavailable)?;
    ensure!(target == id(&item), install::Unavailable);
    // Windows must not replace or modify the executable between the
    // final digest check and CreateProcess. Share only read access.
    #[cfg(windows)]
    let input = files::open(&package)?;
    #[cfg(unix)]
    let input = files::managed_file(&package, false)?;
    ensure!(input.metadata()?.len() == item.size && sha256(&input)? == item.sha256);
    ensure!(enabled(root));
    ensure!(fs2::available_space(root)? >= item.size);
    #[cfg(target_os = "linux")]
    {
        // The service waits for its child. Logout can kill both processes,
        // which is not evidence that the new release failed its trial.
        let result = apply_update(input, &item.payload_sha256, automatic);
        if result.is_err() {
            write(&failed, &item.sha256)?;
        }
        result
    }
    #[cfg(not(target_os = "linux"))]
    {
        // The installer can outlive this process. Record the attempt first
        // so a rollback cannot repeatedly relaunch a broken installer.
        write(&failed, &item.sha256)?;
        let installed = apply_update(&package, automatic, _background)?;
        if !installed {
            clear(root, &[FAILED])?;
        }
        Ok(installed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
    };

    fn update() -> Update {
        Update {
            version: Version::new(1, 2, 3),
            url: String::new(),
            size: 6,
            sha256: sha256(&b"abcdef"[..]).unwrap(),
            #[cfg(target_os = "linux")]
            payload_sha256: String::new(),
        }
    }

    #[test]
    fn more_only_offers_a_verified_enabled_update() {
        use boubou_desktop::{Kind, Page};
        for (active, ready) in [(true, false), (true, true), (false, true)] {
            let mut menu = Menu::desktop(Page::More, true);
            add_settings(&mut menu, active, ready);
            let rows = menu.rows();
            let actions: Vec<_> = rows.iter().filter_map(|row| row.action).collect();
            assert_eq!(rows[1].kind, Kind::Check(true));
            assert_eq!(rows[2].kind, Kind::Check(active));
            let mut expected = vec![Action::Show(Page::Home), Action::Login, Action::Updates];
            if active && ready {
                expected.push(Action::UpdateNow);
            }
            expected.push(Action::Docs);
            assert_eq!(actions, expected);
        }
    }

    #[test]
    fn a_partial_update_resumes_and_only_verified_bytes_become_visible() -> Result<()> {
        let data = tempfile::tempdir()?;
        let root = data.path();
        let mut item = update();
        let listener = TcpListener::bind("127.0.0.1:0")?;
        item.url = format!("http://{}/installer", listener.local_addr()?);
        let package = root.join(PACKAGE);
        write(&root.join(TARGET), &id(&item))?;
        assert!(
            copy(
                &b"abc"[..],
                &mut File::create(root.join(PART))?,
                0,
                item.size,
                root
            )
            .is_err()
        );
        let serve = thread::spawn(move || -> Result<()> {
            for (range, reply) in [
                (
                    "bytes=3-",
                    "206 Partial Content\r\nContent-Range: bytes 2-5/6\r\nContent-Length: 3\r\n\r\ndef",
                ),
                (
                    "bytes=3-",
                    "206 Partial Content\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef",
                ),
                ("", "200 OK\r\nContent-Length: 6\r\n\r\nbroken"),
            ] {
                let (mut stream, _) = listener.accept()?;
                let mut actual = String::new();
                for line in BufReader::new(&stream).lines() {
                    let line = line?;
                    if line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_lowercase().strip_prefix("range: ") {
                        actual = value.to_string();
                    }
                }
                assert_eq!(actual, range);
                write!(stream, "HTTP/1.1 {reply}")?;
            }
            Ok(())
        });
        {
            assert!(prepare(root, &item).is_err());
            assert!(!package.exists());
            assert_eq!(fs::read(root.join(PART))?, b"abc");
        }
        assert!(prepare(root, &item)?);
        assert_eq!(fs::read(&package)?, b"abcdef");
        assert!(prepare(root, &item)?);
        fs::write(&package, b"broken")?;
        assert!(prepare(root, &item).is_err());
        assert!(!package.exists() && !root.join(PART).exists());
        serve.join().unwrap()
    }

    #[test]
    fn opt_out_and_failed_trials_block_automatic_activation() -> Result<()> {
        let data = tempfile::tempdir()?;
        let root = data.path();
        assert!(enabled(root));
        let item = update();
        write(&root.join(TARGET), &id(&item))?;
        fs::write(root.join(PACKAGE), b"abcdef")?;
        fs::write(root.join(OFF), [])?;
        assert!(!enabled(root));
        assert!(!activate(root, true, false)?);
        fs::remove_file(root.join(OFF))?;
        write(&root.join(FAILED), &item.sha256)?;
        assert!(!activate(root, true, false)?);
        assert_eq!(fs::read(root.join(PACKAGE))?, b"abcdef");
        Ok(())
    }

    #[test]
    fn a_new_offer_discards_old_partial_bytes_without_touching_link_targets() -> Result<()> {
        let data = tempfile::tempdir()?;
        let root = data.path();
        let item = update();
        let user = root.join("unrelated");
        fs::write(&user, b"abcdef")?;
        fs::hard_link(&user, root.join(PART))?;
        write(&root.join(TARGET), &id(&item))?;
        assert!(prepare(root, &item).is_err());
        assert_eq!(fs::read(&user)?, b"abcdef");
        write(&root.join(TARGET), "old offer")?;
        write(&root.join(FAILED), "old hash")?;
        assert!(prepare(root, &item).is_err());
        assert!(!root.join(FAILED).exists());
        assert_eq!(target(root)?, id(&item));
        assert_eq!(fs::read(user)?, b"abcdef");
        Ok(())
    }
}

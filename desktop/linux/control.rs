//! The managed API host and the private channel that shows its menu in the panel.
//! Only the installed program, run by the same account, may use either end.

use super::panel::Event;
use crate::activity::{Navigation, current, menu};
use anyhow::{Context, Result, bail, ensure};
use boubou_desktop::{Action, DOCS, Page, Row};
use boubou_runtime::{
    Runtime,
    activity::{Activity, Maintenance},
    trace::trace,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    mem,
    net::Shutdown,
    os::{
        fd::AsRawFd,
        linux::{fs::MetadataExt, net::SocketAddrExt},
        unix::net::{SocketAddr, UnixListener, UnixStream},
    },
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    thread,
    time::Duration,
};

/// A panel that sends nothing for this long loses its controls, even while hidden.
const LEASE: Duration = Duration::from_secs(10);
/// How long the panel's window waits for the host.
const REPLY: Duration = Duration::from_secs(5);
const MESSAGE_LIMIT: u64 = 256 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(remote = "Event")]
enum EventDef {
    Open,
    Tick,
    Close,
    Click(usize),
}

#[derive(Serialize, Deserialize)]
enum Request {
    Panel(#[serde(with = "EventDef")] Event),
    Stop,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Rows {
        rows: Vec<Row>,
        /// What the panel opens in the person's own session.
        open: Option<String>,
    },
    Remove(bool),
    Hidden,
    /// Another panel is attached. Opening this one shows that one.
    Attached,
    Busy,
    Stopping,
}

/// One JSON message per line. A timeout or a broken message ends the connection.
struct Wire(BufReader<UnixStream>);

impl Wire {
    fn new(stream: UnixStream, wait: Duration) -> io::Result<Self> {
        verify(&stream)?;
        stream.set_read_timeout(Some(wait))?;
        stream.set_write_timeout(Some(REPLY))?;
        Ok(Self(BufReader::new(stream)))
    }

    fn send(&mut self, message: &impl Serialize) -> Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        Ok(self.0.get_mut().write_all(&line)?)
    }

    fn receive<T: DeserializeOwned>(&mut self) -> Result<T> {
        let mut line = Vec::new();
        (&mut self.0)
            .take(MESSAGE_LIMIT)
            .read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Err(io::Error::from(ErrorKind::UnexpectedEof).into());
        }
        ensure!(line.ends_with(b"\n"), "The panel message is too long.");
        Ok(serde_json::from_slice(&line)?)
    }
}

/// Compares the open program files, so a replaced installation never matches the new one.
fn verify(stream: &UnixStream) -> io::Result<()> {
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the socket is open, and `peer` and `size` describe one writable ucred.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut peer).cast(),
            &mut size,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    let program = |process: &str| {
        fs::metadata(format!("/proc/{process}/exe")).map(|file| (file.st_dev(), file.st_ino()))
    };
    // SAFETY: geteuid has no preconditions.
    if peer.uid != unsafe { libc::geteuid() } || program(&peer.pid.to_string())? != program("self")?
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn name() -> String {
    // SAFETY: geteuid has no preconditions.
    format!("boubou-desktop-{}", unsafe { libc::geteuid() })
}

/// Serves the local API and its panel until Quit, `stop` or a termination signal.
/// Fails with `AddrInUse` if this account already has a host.
pub(super) fn serve(root: &Path, admission: fs::File) -> Result<()> {
    let runtime = Arc::new(Runtime::desktop(root));
    let host = Arc::new(Host::new(runtime.activity.clone()));
    let signalled = host.clone();
    ctrlc::set_handler(move || signalled.stopped.store(true, SeqCst))?;
    listen(&name(), host.clone())?;
    drop(admission);
    boubou_server::desktop(root, runtime, &host.stopped)
}

struct Host {
    activity: Activity,
    stopped: AtomicBool,
    attached: AtomicBool,
    reveal: AtomicBool,
}

impl Host {
    fn new(activity: Activity) -> Self {
        activity.set_controls_available(false);
        Self {
            activity,
            stopped: AtomicBool::new(false),
            attached: AtomicBool::new(false),
            reveal: AtomicBool::new(false),
        }
    }
}

/// The abstract name leaves no file behind and is free again once the process ends.
fn listen(name: &str, host: Arc<Host>) -> io::Result<()> {
    let listener = UnixListener::bind_addr(&SocketAddr::from_abstract_name(name)?)?;
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                thread::sleep(Duration::from_millis(100));
                continue;
            };
            let host = host.clone();
            thread::spawn(move || attend(&host, stream));
        }
    });
    Ok(())
}

fn attend(host: &Host, stream: UnixStream) -> Result<()> {
    let mut wire = Wire::new(stream, LEASE)?;
    let mut panel = None;
    loop {
        let event = match wire.receive()? {
            Request::Stop => {
                let claim = match host.activity.maintenance() {
                    Ok(claim) => claim,
                    Err(_) => return wire.send(&Reply::Busy),
                };
                wire.send(&Reply::Stopping)?;
                claim.commit();
                host.stopped.store(true, SeqCst);
                // The kernel closes it when this process ends, which is what `stop` waits for.
                mem::forget(wire);
                return Ok(());
            }
            Request::Panel(event) => event,
        };
        if host.stopped.load(SeqCst) {
            return Ok(());
        }
        if panel.is_none() {
            panel = Panel::attach(host);
        }
        let Some(panel) = &mut panel else {
            if matches!(event, Event::Open) {
                host.reveal.store(true, SeqCst);
            }
            return wire.send(&Reply::Attached);
        };
        let (reply, quit) = panel.event(event);
        wire.send(&reply)?;
        if let Some(claim) = quit {
            claim.commit();
            host.stopped.store(true, SeqCst);
            return Ok(());
        }
    }
}

/// The one attached panel, visible or hidden. Its end withdraws open questions.
struct Panel<'a> {
    host: &'a Host,
    navigation: Navigation,
    visible: bool,
    shown: Vec<Option<Action>>,
}

impl<'a> Panel<'a> {
    fn attach(host: &'a Host) -> Option<Self> {
        if host.attached.swap(true, SeqCst) {
            return None;
        }
        host.reveal.store(false, SeqCst);
        host.activity.set_controls_available(true);
        Some(Self {
            host,
            navigation: Navigation::default(),
            visible: false,
            shown: Vec::new(),
        })
    }

    fn open(&mut self) {
        self.navigation.open(&self.host.activity.snapshot());
        self.visible = true;
    }

    fn rows(&mut self) -> Vec<Row> {
        let page = self.navigation.page;
        let login = page == Page::More && super::integration::login();
        let mut menu = menu(self.host.activity.snapshot(), page, login, None);
        // Only Game Link writes reports, and Linux does not have it yet.
        menu.settings
            .retain(|row| row.action != Some(Action::Reports));
        menu.settings.push(Row::item(
            "Uninstall BouBou…",
            Action::Show(Page::Uninstall {
                keep: true,
                shared: false,
            }),
        ));
        self.navigation.rows(menu, &[])
    }

    fn event(&mut self, event: Event) -> (Reply, Option<Maintenance>) {
        let mut open = None;
        match event {
            Event::Open => {
                self.host.reveal.store(false, SeqCst);
                self.open();
            }
            Event::Tick => {
                if self.host.reveal.swap(false, SeqCst) {
                    self.open();
                }
            }
            Event::Close => self.visible = false,
            Event::Click(row) => {
                let action = self.shown.get(row).copied().flatten();
                match action.and_then(|action| current(&self.rows(), action)) {
                    Some(action) if !self.navigation.activate(&self.host.activity, action) => {
                        match action {
                            Action::Login => {
                                if let Err(error) =
                                    super::integration::set_login(!super::integration::login())
                                {
                                    trace("login_failed", format_args!("{error:#}"));
                                }
                            }
                            Action::Docs => open = Some(DOCS.into()),
                            Action::Licenses => {
                                open = std::env::current_exe().ok().and_then(|exe| {
                                    let folder = exe.with_file_name("licenses");
                                    folder.into_os_string().into_string().ok()
                                });
                            }
                            Action::Uninstall(keep) => {
                                self.navigation.page = Page::Notice(crate::unix::BUSY);
                                return (Reply::Remove(keep), None);
                            }
                            Action::Quit => match self.host.activity.maintenance() {
                                Ok(claim) => return (Reply::Stopping, Some(claim)),
                                Err(_) => self.navigation.page = Page::Notice(crate::unix::BUSY),
                            },
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }
        if !self.visible {
            self.shown.clear();
            return (Reply::Hidden, None);
        }
        let rows = self.rows();
        self.shown = rows.iter().map(|row| row.action).collect();
        (Reply::Rows { rows, open }, None)
    }
}

impl Drop for Panel<'_> {
    fn drop(&mut self) {
        self.host.activity.set_controls_available(false);
        self.host.attached.store(false, SeqCst);
    }
}

/// The panel's end. Send a `Tick` every second or so, also while the window is hidden.
pub(super) struct Session(Wire, pub(super) Option<fs::File>);

/// Fails with `ConnectionRefused` if no host runs, and `PermissionDenied` if it is not ours.
pub(super) fn connect() -> io::Result<Session> {
    connect_to(&name())
}

fn connect_to(name: &str) -> io::Result<Session> {
    let stream = UnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?)?;
    Wire::new(stream, REPLY).map(|wire| Session(wire, None))
}

impl Session {
    /// An empty menu hides the panel. `None` ends it. An error ends the session, and the panel exits. It is
    /// `AlreadyExists` if another panel is attached, which `Open` has then asked to appear.
    pub(super) fn event(&mut self, event: Event) -> Result<Option<Vec<Row>>> {
        self.exchange(event).inspect_err(|_| {
            // A late reply must never pair the rows on screen with newer actions.
            let _ = self.0.0.get_ref().shutdown(Shutdown::Both);
        })
    }

    fn exchange(&mut self, event: Event) -> Result<Option<Vec<Row>>> {
        self.0.send(&Request::Panel(event))?;
        match self.0.receive()? {
            Reply::Rows { rows, open } => {
                if let Some(target) = open {
                    show(&target);
                }
                Ok(Some(rows))
            }
            Reply::Remove(keep) => {
                // The host accepts only the confirmation it just displayed.
                // A refusal leaves this panel attached and shows the reason.
                match super::install::uninstall(keep, &mut self.1) {
                    Ok(()) => Ok(None),
                    Err(e) if e.is::<crate::unix::Busy>() && self.1.is_some() => {
                        self.exchange(Event::Tick)
                    }
                    Err(e) => Err(e),
                }
            }
            Reply::Hidden => Ok(Some(Vec::new())),
            Reply::Stopping => Ok(None),
            Reply::Attached => Err(io::Error::from(ErrorKind::AlreadyExists).into()),
            Reply::Busy => bail!("Unexpected reply from BouBou."),
        }
    }
}

fn show(target: &str) {
    let opener = Command::new("xdg-open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match opener {
        Ok(mut opener) => {
            thread::spawn(move || opener.wait());
        }
        Err(error) => trace("open_failed", format_args!("{error}")),
    }
}

/// Ends an idle host and waits for its process. A busy one keeps running.
pub(super) fn stop() -> Result<()> {
    stop_at(&name())
}

fn stop_at(name: &str) -> Result<()> {
    let Session(mut wire, _) = match connect_to(name) {
        Ok(session) => session,
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => return Ok(()),
        Err(error) => return Err(error).context("Cannot verify the running BouBou."),
    };
    wire.send(&Request::Stop)?;
    match wire.receive()? {
        Reply::Stopping => {}
        _ => return Err(crate::unix::Busy.into()),
    }
    let stream = wire.0.get_mut();
    stream.set_read_timeout(Some(boubou_server::SHUTDOWN_WAIT))?;
    ensure!(stream.read(&mut [0])? == 0, "BouBou is busy.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use boubou_runtime::activity::Source;
    use std::{
        os::unix::process::CommandExt,
        process::{ChildStdout, id},
    };

    fn host(label: &str) -> (String, Arc<Host>) {
        let name = format!("boubou-test-{label}-{}", id());
        let host = Arc::new(Host::new(Activity::default()));
        listen(&name, host.clone()).unwrap();
        (name, host)
    }

    #[test]
    fn clicks_follow_the_rows_on_screen_and_quit_waits_for_work() {
        let (name, host) = host("click");
        let mut panel = connect_to(&name).unwrap();
        assert!(panel.event(Event::Tick).unwrap().unwrap().is_empty());
        let home = panel.event(Event::Open).unwrap().unwrap();
        let quit = home.len() - 1;

        // The new row moves Quit down, and the same place now holds More.
        let work = host.activity.admit(Source::Http, Some("Reader".into()));
        let confirm = panel.event(Event::Click(quit)).unwrap().unwrap();
        assert_eq!(confirm[0].title, "Quit BouBou?");
        assert!(confirm[0].action.is_none());
        let refused = panel.event(Event::Click(confirm.len() - 1));
        assert_eq!(refused.unwrap().unwrap()[0].title, crate::unix::BUSY);
        drop(work);

        assert!(panel.event(Event::Close).unwrap().unwrap().is_empty());
        assert!(panel.event(Event::Click(quit)).unwrap().unwrap().is_empty());
        assert!(!host.stopped.load(SeqCst));
        panel.event(Event::Open).unwrap().unwrap();
        assert!(panel.event(Event::Click(quit)).unwrap().is_none());
        assert!(panel.event(Event::Tick).is_err());
        assert!(host.stopped.load(SeqCst));
    }

    #[test]
    fn a_second_open_reveals_the_attached_panel() {
        let (name, host) = host("reveal");
        assert!(!host.activity.controls_available());
        let mut hidden = connect_to(&name).unwrap();
        assert!(hidden.event(Event::Tick).unwrap().unwrap().is_empty());
        assert!(host.activity.controls_available());
        for (event, revealed) in [(Event::Tick, false), (Event::Open, true)] {
            let error = connect_to(&name).unwrap().event(event).unwrap_err();
            let error = error.downcast::<io::Error>().unwrap();
            assert_eq!(error.kind(), ErrorKind::AlreadyExists);
            assert_eq!(
                !hidden.event(Event::Tick).unwrap().unwrap().is_empty(),
                revealed
            );
        }
        drop(hidden);
        while host.attached.load(SeqCst) {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!host.activity.controls_available());
        let mut next = connect_to(&name).unwrap();
        assert!(next.event(Event::Open).unwrap().is_some());
    }

    #[test]
    fn another_program_is_refused() {
        let name = format!("boubou-test-other-{}", id());
        let address = SocketAddr::from_abstract_name(&name).unwrap();
        let listener = UnixListener::bind_addr(&address).unwrap();
        let fd = listener.as_raw_fd();
        let mut command = Command::new("sleep");
        // Listening again makes the child, soon another program, the socket's peer.
        // SAFETY: listen is async-signal-safe and the descriptor is open until exec.
        unsafe {
            command.pre_exec(move || match libc::listen(fd, 1) {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            });
        }
        let mut other = command.arg("30").spawn().unwrap();
        let refused = connect_to(&name).err().map(|error| error.kind());
        let stopped = stop_at(&name);
        other.kill().unwrap();
        other.wait().unwrap();
        assert_eq!(refused, Some(ErrorKind::PermissionDenied));
        assert!(stopped.is_err());
    }

    #[test]
    fn stopping_spares_a_busy_host_and_waits_for_an_idle_one() {
        const HOST: &str = "BOUBOU_TEST_CONTROL_HOST";
        if let Ok(name) = std::env::var(HOST) {
            let host = Arc::new(Host::new(Activity::default()));
            let work = host.activity.admit(Source::Http, None);
            listen(&name, host.clone()).unwrap();
            println!("busy");
            io::stdin().read_exact(&mut [0]).unwrap();
            drop(work);
            println!("idle");
            while !host.stopped.load(SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            return;
        }
        let name = format!("boubou-test-stop-{}", id());
        stop_at(&name).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
            .env(HOST, &name)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut reaches = |state: &str| {
            let lines: &mut io::Lines<BufReader<ChildStdout>> = &mut output;
            assert!(lines.any(|line| line.unwrap().ends_with(state)));
        };
        reaches("busy");
        assert!(stop_at(&name).is_err());
        child.stdin.take().unwrap().write_all(b"1").unwrap();
        reaches("idle");
        stop_at(&name).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(connect_to(&name).is_err());
    }
}

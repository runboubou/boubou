//! Native UI review. This example owns no service, files, devices or preferences.
mod model;

#[cfg(any(test, windows, target_os = "macos"))]
use model::Kind;
use model::{Action, Activity, Client, Download, Menu, Page, Row};
use std::{env, io, process::ExitCode};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

struct Preview {
    menu: Menu,
    closed: bool,
}

// This is the single-client input available on the current desktop. One-shot
// clients and pending downloads in the preview are illustrative, not inferred.
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
fn game_link(status: Status) -> Option<Client> {
    use Activity::*;
    let activity = match status {
        Status::Ready | Status::Standby | Status::Removed => return None,
        Status::Connected(name) => return Some(Client::new(&name, Connected)),
        Status::Checking | Status::Loading => Checking,
        Status::WaitingForMemory => WaitingForMemory,
        Status::Paused => Paused,
        Status::Download(done, total) => Transfer {
            done,
            total,
            paused: false,
        },
        Status::DiskSpace(_) => LowSpace,
        Status::ModelFailed => Failed("Retry"),
        Status::Interrupted => Failed("The conversation stopped."),
    };
    Some(Client::new("Local App", activity))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use boubou_game_link::macos::Status;
#[cfg(windows)]
use boubou_game_link::windows::Status;

const SCENES: &str = "menu, idle, game, more, checking, setup-paused, consent, download, transfers, paused, offline, storage, empty, disk, memory, microphone, disconnected, unavailable, quit";
const FILES: u64 = 4_300_000_000;
const TRANSFER: Activity = Activity::Transfer {
    done: 1_200_000_000,
    total: FILES,
    paused: false,
};

fn game() -> Client {
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
    return game_link(Status::Connected("Project Zomboid".into())).unwrap();
    #[cfg(not(any(windows, all(target_os = "macos", target_arch = "aarch64"))))]
    Client::new("Project Zomboid", Activity::Connected)
}

impl Preview {
    fn new(scene: &str) -> Option<Self> {
        use Activity::*;
        let mut menu = Menu {
            status: "Ready",
            clients: vec![],
            page: Page::Home,
            login: true,
            updates: true,
            microphone_blocked: false,
            downloads: vec![Download {
                name: "Voice Notes",
                bytes: 600_000_000,
                selected: false,
            }],
        };
        let reader = |activity| Client::new("Audiobook Reader", activity);
        match scene {
            "menu" | "more" | "quit" | "disconnected" => {
                menu.clients = vec![game(), Client::new("Dictation", Active), reader(TRANSFER)];
                match scene {
                    "more" => menu.page = Page::More,
                    "quit" => menu.page = Page::Quit,
                    "disconnected" => menu.clients[0].activity = Disconnected,
                    _ => {}
                }
            }
            "checking" => menu.clients.push(Client::new("", Checking)),
            "setup-paused" => menu.clients.push(Client::new("", Paused)),
            "game" | "microphone" => {
                menu.clients.push(game());
                menu.microphone_blocked = scene == "microphone";
            }
            "consent" => {
                menu.clients.push(reader(Permission(FILES)));
                menu.page = Page::Consent(0);
            }
            "download" => menu.clients.push(reader(TRANSFER)),
            "paused" | "transfers" => {
                menu.clients.push(reader(Transfer {
                    done: 1_200_000_000,
                    total: FILES,
                    paused: true,
                }));
                if scene == "transfers" {
                    menu.clients.push(Client::new(
                        "Local App",
                        Transfer {
                            done: 150_000_000,
                            total: 600_000_000,
                            paused: false,
                        },
                    ));
                }
            }
            "offline" => menu.clients.push(reader(Failed("Offline · Retry"))),
            "disk" => menu.clients.push(reader(LowSpace)),
            "memory" => menu.clients.push(reader(WaitingForMemory)),
            "unavailable" => {
                menu.status = "Needs attention";
                menu.clients
                    .push(Client::new("Local service", Failed("Retry")));
            }
            "idle" | "storage" | "empty" => {
                if scene == "empty" {
                    menu.downloads.clear();
                } else {
                    menu.downloads.insert(
                        0,
                        Download {
                            name: "Radio · Project Zomboid",
                            bytes: 2_400_000_000,
                            selected: false,
                        },
                    );
                }
                if scene != "idle" {
                    menu.page = Page::Storage;
                }
            }
            _ => return None,
        }
        Some(Self {
            menu,
            closed: false,
        })
    }

    fn rows(&self) -> Vec<Row> {
        self.menu.rows()
    }

    fn closed(&self) -> bool {
        self.closed
    }

    // Only actions from the displayed snapshot can affect this in-memory example.
    fn activate(&mut self, action: Action) {
        if !self.rows().iter().any(|r| r.action == Some(action)) {
            return;
        }
        use Action::*;
        use Activity::*;
        let m = &mut self.menu;
        match action {
            Show(page) => {
                if page == Page::Home {
                    for d in &mut m.downloads {
                        d.selected = false;
                    }
                }
                m.page = page;
            }
            Login => m.login = !m.login,
            Updates => m.updates = !m.updates,
            Docs => m.page = Page::Notice("runboubou.com/docs/"),
            Toggle(i) => m.downloads[i].selected = !m.downloads[i].selected,
            Remove => {
                m.downloads.retain(|d| !d.selected);
                m.page = Page::Notice("Preview only. No files were removed.");
            }
            Pause(i) => {
                if let Transfer { paused, .. } = &mut m.clients[i].activity {
                    *paused = true;
                }
            }
            Resume(i) => match &mut m.clients[i].activity {
                Transfer { paused, .. } => *paused = false,
                _ => m.clients[i].activity = Checking,
            },
            Cancel(i) => {
                m.clients.remove(i);
                m.page = Page::Home;
            }
            Download(i) => {
                m.clients[i].activity = TRANSFER;
                m.page = Page::Home;
            }
            Reconnect(i) => m.clients[i].activity = Connected,
            Retry(i) => {
                if m.status == "Needs attention" {
                    m.clients.remove(i);
                    m.status = "Ready";
                } else {
                    m.clients[i].activity = TRANSFER;
                }
            }
            Microphone => {
                m.page =
                    Page::Notice("Allow microphone access in system settings. Typing still works.")
            }
            Quit => self.closed = true,
        }
    }
}

fn run() -> io::Result<()> {
    let mut args = env::args().skip(1);
    let first = args.next();
    let dump = first.as_deref() == Some("--dump");
    let scene = if dump { args.next() } else { first };
    let Some(app) =
        Preview::new(scene.as_deref().unwrap_or("menu")).filter(|_| dump || args.next().is_none())
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Choose one scene: {SCENES}"),
        ));
    };
    if dump {
        let mut app = app;
        for title in args {
            let action = app
                .rows()
                .into_iter()
                .find(|r| r.title == title)
                .and_then(|r| r.action)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("No such menu action: {title}"),
                    )
                })?;
            app.activate(action);
            if app.closed() {
                return Ok(());
            }
        }
        for row in app.rows() {
            println!("{:?}\t{}\t{}", row.kind, row.title, row.detail);
        }
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    macos::run(app);
    #[cfg(windows)]
    windows::run(app)?;
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Use --dump to inspect the menu without a desktop.",
        ))
    }
    #[cfg(any(target_os = "macos", windows))]
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;

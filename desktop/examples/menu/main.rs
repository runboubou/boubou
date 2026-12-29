//! Native UI review. This example owns no service, files, devices or preferences.
use boubou_desktop::{Action, Activity, App, Client, Download, Kind, Menu, Page, Row};
use std::{env, io, process::ExitCode};

struct Preview {
    menu: Menu,
    closed: bool,
}

const SCENES: &str = "menu, idle, game, more, checking, setup-paused, consent, download, transfers, paused, offline, storage, empty, disk, memory, microphone, disconnected, unavailable, interrupted, failed, unknown, quit";
const FILES: u64 = 4_300_000_000;
const TRANSFER: Activity = Activity::Transfer {
    done: 1_200_000_000,
    total: FILES,
    paused: false,
};

fn game() -> Client {
    Client::new(1, "Project Zomboid", Activity::Connected)
}

impl Preview {
    fn new(scene: &str) -> Option<Self> {
        use Activity::*;
        let mut menu = Menu {
            login: true,
            updates: Some(true),
            can_cancel: true,
            can_remove: true,
            downloads: vec![Download {
                id: 1,
                name: "Voice Notes".into(),
                bytes: 600_000_000,
                selected: false,
            }],
            ..Menu::default()
        };
        let reader = |activity| Client::new(3, "Audiobook Reader", activity);
        match scene {
            "menu" | "more" | "quit" | "disconnected" => {
                menu.clients = vec![
                    game(),
                    Client::new(2, "Dictation", Active),
                    reader(TRANSFER),
                ];
                match scene {
                    "more" => menu.page = Page::More,
                    "quit" => menu.page = Page::Quit,
                    "disconnected" => menu.clients[0].activity = Disconnected,
                    _ => {}
                }
            }
            "checking" => menu.clients.push(Client::new(1, "", Checking)),
            "setup-paused" => menu.clients.push(Client::new(1, "", Paused)),
            "game" | "microphone" => {
                menu.clients.push(game());
                if scene == "microphone" {
                    menu.details
                        .push(Row::item("Open Microphone Settings…", Action::Microphone));
                }
            }
            "consent" => {
                menu.clients.push(reader(Permission(FILES)));
                menu.page = Page::Consent(3);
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
                        4,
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
            "interrupted" | "failed" => {
                menu.status = "Needs attention";
                let reason = if scene == "interrupted" {
                    "The conversation stopped."
                } else {
                    "Could not prepare the selected models. Try again."
                };
                menu.details.push(Row::new(Kind::Text, reason, ""));
                menu.details.push(Row::item("Retry", Action::Retry(1)));
            }
            "unknown" => {
                menu.status = "Local service";
                menu.details
                    .push(Row::new(Kind::Text, "Activity unavailable", ""));
                menu.confirm_quit = true;
            }
            "unavailable" => {
                menu.status = "Needs attention";
                menu.clients
                    .push(Client::new(5, "Local service", Failed("Retry")));
            }
            "idle" | "storage" | "empty" => {
                if scene == "empty" {
                    menu.downloads.clear();
                } else {
                    menu.downloads.insert(
                        0,
                        Download {
                            id: 2,
                            name: "Radio · Project Zomboid".into(),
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
}

impl App for Preview {
    fn back(&mut self) -> bool {
        self.menu.back()
    }

    fn quit(&mut self) {
        match self.menu.quit_action() {
            Action::Show(page) => self.menu.navigate(page),
            _ => self.closed = true,
        }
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
            Show(page) => m.navigate(page),
            Login => m.login = !m.login,
            Updates => m.updates = m.updates.map(|enabled| !enabled),
            Docs => m.page = Page::Notice("runboubou.com/docs/"),
            Toggle(id) => {
                if let Some(file) = m.downloads.iter_mut().find(|d| d.id == id) {
                    file.selected = !file.selected;
                }
            }
            Remove => {
                m.downloads.retain(|d| !d.selected);
                if let Some(client) = m.clients.iter_mut().find(|c| c.activity == LowSpace) {
                    client.activity = Failed("Retry");
                }
                m.page = Page::Notice("Preview only. No files were removed.");
            }
            Cancel(id) => {
                m.clients.retain(|c| c.id != id);
                m.page = Page::Home;
            }
            Retry(_) if m.status == "Needs attention" => {
                m.details.clear();
                m.clients.clear();
                m.status = "Ready";
            }
            Pause(id) | Resume(id) | Download(id) | Reconnect(id) | Retry(id) => {
                let Some(client) = m.clients.iter_mut().find(|client| client.id == id) else {
                    return;
                };
                client.activity = match (action, client.activity) {
                    (Pause(_) | Resume(_), Transfer { done, total, .. }) => Transfer {
                        done,
                        total,
                        paused: matches!(action, Pause(_)),
                    },
                    (Pause(_), _) => Paused,
                    (Resume(_), _) => Checking,
                    (Reconnect(_), _) => Connected,
                    _ => TRANSFER,
                };
                m.page = Page::Home;
            }
            Reports | Licenses | Voice => unreachable!("No system actions in samples"),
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
    let Some(mut app) =
        Preview::new(scene.as_deref().unwrap_or("menu")).filter(|_| dump || args.next().is_none())
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Choose one scene: {SCENES}"),
        ));
    };
    if dump {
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
    boubou_desktop::macos::run(&mut app, true);
    #[cfg(windows)]
    boubou_desktop::windows::run(&mut app)?;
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

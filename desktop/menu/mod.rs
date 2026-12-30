//! The menu renders a host snapshot. It never selects a model or opens a device.

#[path = "../install.rs"]
pub mod install;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

/// The native controls call back on the UI thread. An action always belongs to
/// the rows that were drawn, even if the host has since sent a different set.
pub trait App {
    fn rows(&mut self) -> Vec<Row>;
    #[cfg(target_os = "macos")]
    fn open(&mut self) {
        while self.back() {}
    }
    #[cfg(target_os = "macos")]
    fn more(&self) -> Vec<Row>;
    fn activate(&mut self, action: Action);
    fn closed(&self) -> bool;
    fn back(&mut self) -> bool;
    #[cfg(target_os = "macos")]
    fn shutdown(&mut self) {}
    #[cfg(target_os = "macos")]
    fn can_stop(&mut self) -> bool {
        true
    }
}

pub const DOCS: &str = "https://runboubou.com/docs/";

/// Opaque within the current host. A replacement operation needs a new id.
pub type Id = u64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(target_os = "linux", derive(serde::Serialize, serde::Deserialize))]
pub enum Kind {
    Header,
    Connected,
    Active,
    Transfer { percent: u8, paused: bool },
    Text,
    Item,
    More,
    Check(bool),
    Destructive,
    Disabled,
    Separator,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg_attr(target_os = "linux", derive(serde::Serialize, serde::Deserialize))]
pub enum Page {
    #[default]
    Home,
    More,
    Storage,
    ConfirmRemoval,
    Cancel(Id),
    Consent {
        token: Id,
        operation: Id,
    },
    Quit,
    #[cfg(unix)]
    Uninstall {
        keep: bool,
        shared: bool,
    },
    #[cfg(target_os = "macos")]
    ConfirmPath,
    #[cfg_attr(target_os = "linux", serde(skip))]
    Notice(#[cfg_attr(target_os = "linux", serde(skip))] &'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(target_os = "linux", derive(serde::Serialize, serde::Deserialize))]
pub enum Action {
    Show(Page),
    Login,
    Updates,
    Docs,
    Toggle(Id),
    Remove,
    Pause {
        token: Id,
        operation: Id,
    },
    Resume {
        token: Id,
        operation: Id,
    },
    PauseGame,
    ResumeGame,
    Cancel(Id),
    Download(Id),
    Reconnect(Id),
    Retry(Id),
    Microphone,
    Reports,
    Licenses,
    Voice,
    Setup,
    #[cfg(target_os = "macos")]
    AddPath,
    #[cfg(unix)]
    Uninstall(bool),
    Quit,
}

impl Action {
    // Focus follows the operation. Only the current token can perform the action.
    pub fn same_control(self, other: Self) -> bool {
        use Action::{Pause, Resume};
        match (self, other) {
            (
                Pause { operation: a, .. } | Resume { operation: a, .. },
                Pause { operation: b, .. } | Resume { operation: b, .. },
            ) => a == b,
            _ => self == other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(target_os = "linux", derive(serde::Serialize, serde::Deserialize))]
pub struct Row {
    pub kind: Kind,
    pub title: String,
    pub detail: String,
    pub action: Option<Action>,
}

impl Row {
    pub fn new(kind: Kind, title: &str, detail: &str) -> Self {
        Self {
            kind,
            title: title.into(),
            detail: detail.into(),
            action: None,
        }
    }

    pub fn on(mut self, action: Action) -> Self {
        self.action = Some(action);
        self
    }

    pub fn item(title: &str, action: Action) -> Self {
        Self::new(Kind::Item, title, "").on(action)
    }

    pub fn retry(title: &str, id: Id) -> Self {
        Self::new(Kind::Item, title, "Retry").on(Action::Retry(id))
    }

    pub fn microphone() -> Self {
        Self::new(Kind::Item, "Microphone", "Settings…").on(Action::Microphone)
    }

    pub fn separator() -> Self {
        Self::new(Kind::Separator, "", "")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Connected,
    Active,
    Disconnected,
    Checking,
    WaitingForMemory,
    Waiting,
    Permission(u64),
    Transfer { done: u64, total: u64, paused: bool },
    Paused,
    Failed,
    LowSpace,
}

pub struct Client {
    pub id: Id,
    pub name: String,
    pub activity: Activity,
    /// Stable across new pause and resume tokens. None for a read-only row.
    pub operation: Option<Id>,
}

impl Client {
    pub fn new(id: Id, label: &str, activity: Activity) -> Self {
        let name = label
            .split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        Self {
            id,
            name: if name.is_empty() {
                "Local App".into()
            } else {
                name
            },
            activity,
            operation: Some(id),
        }
    }

    fn cancellable(&self) -> bool {
        self.operation.is_some()
            && matches!(
                self.activity,
                Activity::Permission(_)
                    | Activity::Transfer { .. }
                    | Activity::Paused
                    | Activity::Waiting
            )
    }

    fn row(&self) -> Row {
        let id = self.id;
        use Activity::*;
        let name = &self.name;
        match self.activity {
            Connected => Row::new(Kind::Connected, name, ""),
            Active => Row::new(Kind::Active, name, ""),
            Disconnected => Row::new(Kind::Item, name, "Reconnect").on(Action::Reconnect(id)),
            Checking => Row::new(Kind::Text, name, "Preparing…"),
            Waiting => Row::new(Kind::Text, name, ""),
            WaitingForMemory => Row::new(Kind::Text, name, "Waiting"),
            Permission(bytes) => {
                let row = Row::new(Kind::Item, name, &format!("Download {}…", size(bytes)));
                let Some(operation) = self.operation else {
                    return row;
                };
                row.on(Action::Show(Page::Consent {
                    token: id,
                    operation,
                }))
            }
            Transfer {
                done,
                total,
                paused,
            } => {
                let progress = if total == 0 {
                    if paused {
                        "Resume".into()
                    } else {
                        "Pause".into()
                    }
                } else {
                    let done = done.min(total);
                    if total < 1_000_000_000 {
                        let (scale, unit) = match total {
                            0..=999 => (1, "B"),
                            1_000..=999_999 => (1_000, "KB"),
                            _ => (1_000_000, "MB"),
                        };
                        format!("{} / {} {unit}", done / scale, total.div_ceil(scale))
                    } else {
                        format!("{:.1} / {:.1} GB", done as f64 / 1e9, total as f64 / 1e9)
                    }
                };
                let percent = if done >= total {
                    100
                } else {
                    ((u128::from(done) * 100 + u128::from(total) / 2) / u128::from(total)).min(99)
                        as u8
                };
                let kind = if total == 0 {
                    Kind::Item
                } else {
                    Kind::Transfer { percent, paused }
                };
                let row = Row::new(kind, name, &progress);
                let Some(operation) = self.operation else {
                    return row;
                };
                row.on(if paused {
                    Action::Resume {
                        token: id,
                        operation,
                    }
                } else {
                    Action::Pause {
                        token: id,
                        operation,
                    }
                })
            }
            Paused => {
                let row = Row::new(Kind::Item, name, "Resume");
                let Some(operation) = self.operation else {
                    return row;
                };
                row.on(Action::Resume {
                    token: id,
                    operation,
                })
            }
            Failed => Row::retry(name, id),
            LowSpace => {
                Row::new(Kind::Item, name, "Free Up Space…").on(Action::Show(Page::Storage))
            }
        }
    }
}

/// Each option is a host-approved group of removable AI downloads.
/// Its size excludes shared, active, incomplete and unattributed files.
pub struct Download {
    pub id: Id,
    pub name: String,
    pub bytes: u64,
    pub selected: bool,
}

fn size(bytes: u64) -> String {
    if bytes < 1_000 {
        format!("{bytes} B")
    } else if bytes < 1_000_000 {
        format!("{} KB", bytes.div_ceil(1_000))
    } else if bytes < 1_000_000_000 {
        format!("{} MB", bytes.div_ceil(1_000_000))
    } else {
        let gb = format!("{:.2}", bytes as f64 / 1e9);
        format!("{} GB", gb.trim_end_matches('0').trim_end_matches('.'))
    }
}

#[derive(Default)]
pub struct Menu {
    pub offline: bool,
    pub clients: Vec<Client>,
    pub details: Vec<Row>,
    pub settings: Vec<Row>,
    pub login: bool,
    pub updates: Option<bool>,
    pub can_remove: bool,
    pub downloads: Vec<Download>,
    pub page: Page,
}

impl Menu {
    fn client(&self, id: Id) -> Option<&Client> {
        self.clients.iter().find(|c| c.id == id)
    }

    fn quit_action(&self) -> Action {
        if !self.clients.is_empty() {
            Action::Show(Page::Quit)
        } else {
            Action::Quit
        }
    }

    pub fn navigate(&mut self, page: Page) {
        if !matches!(page, Page::Storage | Page::ConfirmRemoval) {
            for download in &mut self.downloads {
                download.selected = false;
            }
        }
        self.page = page;
    }

    pub fn back(&mut self) -> bool {
        let page = match self.page {
            Page::Home => return false,
            Page::ConfirmRemoval => Page::Storage,
            _ => Page::Home,
        };
        self.navigate(page);
        true
    }

    pub fn rows(&self) -> Vec<Row> {
        self.rows_on(self.page)
    }

    pub fn rows_on(&self, page: Page) -> Vec<Row> {
        use Action::Show;
        use Kind::*;
        use Page::*;

        let back = || Row::item("Back", Show(Home));
        let header = |title| Row::new(Header, title, "");
        let device = if cfg!(target_os = "macos") {
            "Mac"
        } else {
            "PC"
        };
        match page {
            Home => {
                let mut rows = vec![
                    Row::new(
                        Header,
                        "BouBou",
                        if self.offline { "Offline" } else { "Ready" },
                    ),
                    Row::separator(),
                ];
                rows.extend(self.clients.iter().map(Client::row));
                rows.extend_from_slice(&self.details);
                if rows.len() > 2 {
                    rows.push(Row::separator());
                }
                rows.push(Row::new(Kind::More, "More", "").on(Show(Page::More)));
                let quit = self.quit_action();
                let busy = quit == Show(Quit);
                let title = if busy {
                    "Quit BouBou…"
                } else {
                    "Quit BouBou"
                };
                let keys = if cfg!(target_os = "macos") {
                    "⌘Q"
                } else {
                    ""
                };
                rows.push(Row::new(Item, title, keys).on(quit));
                rows
            }
            Page::More => {
                let mut rows = vec![
                    back(),
                    Row::new(Check(self.login), "Open at Login", "").on(Action::Login),
                ];
                if let Some(enabled) = self.updates {
                    rows.push(
                        Row::new(Check(enabled), "Automatic Updates", "").on(Action::Updates),
                    );
                }
                if self.can_remove {
                    rows.push(Row::item("Free Up Space…", Show(Storage)));
                }
                rows.extend_from_slice(&self.settings);
                let transfers = self.clients.iter().filter(|c| c.cancellable());
                let multiple = transfers.clone().nth(1).is_some();
                for client in transfers {
                    let detail = if multiple { &client.name[..] } else { "" };
                    rows.push(
                        Row::new(Item, "Cancel Download…", detail).on(Show(Cancel(client.id))),
                    );
                }
                rows.push(Row::separator());
                rows.push(Row::item("Build Your Own App", Action::Docs));
                rows
            }
            Storage => {
                if self.downloads.is_empty() {
                    return vec![
                        header("No Downloads to Remove"),
                        Row::item("Done", Show(Home)),
                    ];
                }
                let mut rows = vec![
                    header(&format!("AI Downloads on This {device}")),
                    Row::separator(),
                ];
                for file in &self.downloads {
                    rows.push(
                        Row::new(Check(file.selected), &file.name, &size(file.bytes))
                            .on(Action::Toggle(file.id)),
                    );
                }
                rows.push(Row::separator());
                rows.push(Row::item("Cancel", Show(Home)));
                let bytes = self.selected_bytes();
                rows.push(if bytes == 0 {
                    Row::new(Disabled, "Remove…", "")
                } else {
                    Row::new(Destructive, &format!("Remove {}…", size(bytes)), "")
                        .on(Show(ConfirmRemoval))
                });
                rows
            }
            ConfirmRemoval => {
                if self.selected_bytes() == 0 {
                    return vec![Row::item("Back", Show(Storage))];
                }
                let names = self
                    .downloads
                    .iter()
                    .filter(|d| d.selected)
                    .map(|d| d.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                vec![
                    header(&format!(
                        "Remove {} of AI files?",
                        size(self.selected_bytes())
                    )),
                    Row::new(
                        Text,
                        &format!("You’ll need to download them again to use {names} offline."),
                        "",
                    ),
                    Row::item("Back", Show(Storage)),
                    Row::new(Destructive, "Remove", "").on(Action::Remove),
                ]
            }
            Consent {
                token: id,
                operation,
            } => {
                let Some(client) = self.client(id).filter(|c| c.operation == Some(operation))
                else {
                    return self.rows_on(Home);
                };
                let Activity::Permission(bytes) = client.activity else {
                    return self.rows_on(Home);
                };
                vec![
                    header(&format!("AI files for {} · {}", client.name, size(bytes))),
                    Row::item("Download", Action::Download(id)),
                    Row::separator(),
                    back(),
                ]
            }
            Cancel(id) => {
                let Some(client) = self.client(id).filter(|c| c.cancellable()) else {
                    return self.rows_on(Home);
                };
                vec![
                    header(&format!("Cancel the download for {}?", client.name)),
                    Row::new(Text, "Other apps will keep working.", ""),
                    Row::item("Go Back", Show(Home)),
                    Row::new(Destructive, "Cancel Download", "").on(Action::Cancel(id)),
                ]
            }
            Quit => vec![
                header("Quit BouBou?"),
                Row::new(
                    Text,
                    if self.clients.iter().any(|client| {
                        matches!(
                            client.activity,
                            Activity::Transfer { .. } | Activity::Paused
                        )
                    }) {
                        "Connected apps will lose access to BouBou. Download progress will be saved."
                    } else {
                        "Connected apps will lose access to BouBou."
                    },
                    "",
                ),
                Row::item("Keep Running", Show(Home)),
                Row::new(Destructive, "Quit BouBou", "").on(Action::Quit),
            ],
            #[cfg(target_os = "macos")]
            ConfirmPath => vec![
                header("Add boubou to PATH?"),
                Row::new(
                    Text,
                    "Add ~/.local/bin to ~/.zprofile for new zsh terminals.",
                    "",
                ),
                Row::item("Cancel", Show(Home)),
                Row::item("Add to PATH", Action::AddPath),
            ],
            #[cfg(unix)]
            Uninstall { keep, shared } => vec![
                header("Uninstall BouBou?"),
                Row::new(
                    Text,
                    if shared {
                        "This removes the app for everyone on this Mac. Only your settings and local API credentials will be removed."
                    } else {
                        "This removes the app, settings and local API credentials."
                    },
                    "",
                ),
                Row::new(Check(keep), "Keep downloaded models", "").on(Show(Uninstall {
                    keep: !keep,
                    shared,
                })),
                Row::item("Cancel", Show(Home)),
                Row::new(Destructive, "Uninstall", "").on(Action::Uninstall(keep)),
            ],
            Notice(message) => vec![Row::new(Text, message, ""), Row::item("Done", Show(Home))],
        }
    }

    pub fn selected_bytes(&self) -> u64 {
        self.downloads
            .iter()
            .filter(|d| d.selected)
            .map(|d| d.bytes)
            .sum()
    }

    /// Only offer actions the current desktop can perform.
    pub fn desktop(page: Page, login: bool) -> Self {
        Self {
            page,
            login,
            settings: vec![
                Row::item("Open reports folder", Action::Reports),
                Row::item("Licenses", Action::Licenses),
            ],
            ..Self::default()
        }
    }
}

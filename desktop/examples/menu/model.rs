//! The menu renders a host snapshot. It never selects a model or opens a device.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
    Reconnect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Page {
    Home,
    More,
    Storage,
    ConfirmRemoval,
    Cancel(usize),
    Consent(usize),
    Quit,
    Notice(&'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Show(Page),
    Login,
    Updates,
    Docs,
    Toggle(usize),
    Remove,
    Pause(usize),
    Resume(usize),
    Cancel(usize),
    Download(usize),
    Reconnect(usize),
    Retry(usize),
    Microphone,
    Quit,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Row {
    pub kind: Kind,
    pub title: String,
    pub detail: String,
    pub action: Option<Action>,
}

impl Row {
    fn new(kind: Kind, title: &str, detail: &str) -> Self {
        Self {
            kind,
            title: title.into(),
            detail: detail.into(),
            action: None,
        }
    }

    fn on(mut self, action: Action) -> Self {
        self.action = Some(action);
        self
    }

    fn item(title: &str, action: Action) -> Self {
        Self::new(Kind::Item, title, "").on(action)
    }

    fn separator() -> Self {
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
    Permission(u64),
    Transfer { done: u64, total: u64, paused: bool },
    Paused,
    Failed(&'static str),
    LowSpace,
}

pub struct Client {
    pub name: String,
    pub activity: Activity,
}

impl Client {
    pub fn new(label: &str, activity: Activity) -> Self {
        let name = label.split_whitespace().collect::<Vec<_>>().join(" ");
        Self {
            name: if name.is_empty() {
                "Local App".into()
            } else {
                name
            },
            activity,
        }
    }

    fn row(&self, id: usize) -> Row {
        use Activity::*;
        let name = &self.name;
        match self.activity {
            Connected => Row::new(Kind::Connected, name, ""),
            Active => Row::new(Kind::Active, name, ""),
            Disconnected => Row::new(Kind::Reconnect, name, "Reconnect").on(Action::Reconnect(id)),
            Checking => Row::new(Kind::Text, name, "Preparing…"),
            WaitingForMemory => Row::new(Kind::Text, name, "Waiting for memory"),
            Permission(bytes) => Row::new(Kind::Item, name, &format!("Download {}…", size(bytes)))
                .on(Action::Show(Page::Consent(id))),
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
                    let done = size(done.min(total));
                    let total = size(total);
                    let left = done
                        .strip_suffix(if total.ends_with(" GB") { " GB" } else { " MB" })
                        .unwrap_or(&done);
                    format!("{left} / {total}")
                };
                let percent = ((u128::from(done.min(total)) * 100 + u128::from(total) / 2)
                    / u128::from(total.max(1))) as u8;
                let kind = if total == 0 {
                    Kind::Item
                } else {
                    Kind::Transfer { percent, paused }
                };
                Row::new(kind, name, &progress).on(if paused {
                    Action::Resume(id)
                } else {
                    Action::Pause(id)
                })
            }
            Paused => Row::new(Kind::Item, name, "Resume").on(Action::Resume(id)),
            Failed(reason) => Row::new(Kind::Item, name, reason).on(Action::Retry(id)),
            LowSpace => {
                Row::new(Kind::Item, name, "Free Up Space…").on(Action::Show(Page::Storage))
            }
        }
    }
}

/// Each option is a host-approved group of removable AI downloads.
/// Its size excludes shared, active, incomplete and unattributed files.
pub struct Download {
    pub name: &'static str,
    pub bytes: u64,
    pub selected: bool,
}

pub fn size(bytes: u64) -> String {
    if bytes < 1_000_000_000 {
        format!("{} MB", bytes.div_ceil(1_000_000))
    } else {
        let tenths = bytes / 100_000_000;
        if tenths.is_multiple_of(10) {
            format!("{} GB", tenths / 10)
        } else {
            format!("{}.{} GB", tenths / 10, tenths % 10)
        }
    }
}

pub struct Menu {
    pub status: &'static str,
    pub clients: Vec<Client>,
    pub microphone_blocked: bool,
    pub login: bool,
    pub updates: bool,
    pub downloads: Vec<Download>,
    pub page: Page,
}

impl Menu {
    pub fn rows(&self) -> Vec<Row> {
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
        match self.page {
            Home => {
                let mut rows = vec![Row::new(Header, "BouBou", self.status), Row::separator()];
                for (id, client) in self.clients.iter().enumerate() {
                    rows.push(client.row(id));
                }
                if self.microphone_blocked {
                    rows.push(Row::item("Open Microphone Settings…", Action::Microphone));
                }
                if rows.len() > 2 {
                    rows.push(Row::separator());
                }
                rows.push(Row::new(Kind::More, "More", "").on(Show(Page::More)));
                let busy = !self.clients.is_empty();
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
                let quit = if busy { Show(Quit) } else { Action::Quit };
                rows.push(Row::new(Item, title, keys).on(quit));
                rows
            }
            Page::More => {
                let mut rows = vec![
                    back(),
                    Row::new(Check(self.login), "Open at Login", "").on(Action::Login),
                    Row::new(Check(self.updates), "Automatic Updates", "").on(Action::Updates),
                    Row::item("Free Up Space…", Show(Storage)),
                ];
                let transfers = self
                    .clients
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| matches!(c.activity, Activity::Transfer { .. }));
                let multiple = transfers.clone().nth(1).is_some();
                for (id, client) in transfers {
                    let detail = if multiple { &client.name[..] } else { "" };
                    rows.push(Row::new(Item, "Cancel Download…", detail).on(Show(Cancel(id))));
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
                for (id, file) in self.downloads.iter().enumerate() {
                    rows.push(
                        Row::new(Check(file.selected), file.name, &size(file.bytes))
                            .on(Action::Toggle(id)),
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
                let names = self
                    .downloads
                    .iter()
                    .filter(|d| d.selected)
                    .map(|d| d.name)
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
            Consent(id) => {
                let client = &self.clients[id];
                let Activity::Permission(bytes) = client.activity else {
                    return vec![back()];
                };
                vec![
                    header(&format!("Download {}?", size(bytes))),
                    Row::new(
                        Text,
                        &format!("{} needs AI files on this {device}.", client.name),
                        "",
                    ),
                    Row::item("Not Now", Show(Home)),
                    Row::item("Download", Action::Download(id)),
                ]
            }
            Cancel(id) => vec![
                header("Cancel this download?"),
                Row::new(Text, &self.clients[id].name, ""),
                Row::item("Go Back", Show(Home)),
                Row::new(Destructive, "Cancel Download", "").on(Action::Cancel(id)),
            ],
            Quit => vec![
                header("Quit BouBou?"),
                Row::new(Text, "Connected apps will lose access to BouBou.", ""),
                Row::item("Keep Running", Show(Home)),
                Row::new(Destructive, "Quit BouBou", "").on(Action::Quit),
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
}

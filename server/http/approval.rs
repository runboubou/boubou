//! Consent for a direct, keyless Realtime connection on the LAN, which the person running
//! Boubou gives with keys that the caller reads.

use super::{Ink, WAITING, lock_file};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{ErrorKind, Read, Write},
    net::{Ipv4Addr, Shutdown, TcpStream},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Ws,
    Wss,
}

/// The same scope, address and transport identify a prompt and any resulting decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "lowercase", deny_unknown_fields)]
pub enum Robot {
    Realtime { peer: Ipv4Addr, transport: Protocol },
}

impl Robot {
    pub(super) const fn realtime(peer: Ipv4Addr, encrypted: bool) -> Self {
        let transport = if encrypted {
            Protocol::Wss
        } else {
            Protocol::Ws
        };
        Self::Realtime { peer, transport }
    }

    pub(super) fn peer(self) -> Ipv4Addr {
        let Self::Realtime { peer, .. } = self;
        peer
    }

    pub fn question(self, ink: &Ink) -> String {
        let asks = ink.event('?', &format!("{self} requests access without the key."));
        let Self::Realtime { transport, .. } = self;
        let warning = match transport {
            Protocol::Ws => {
                "     WS is unencrypted. Others on the network may hear the conversation.\r\n     Prefer WSS.\r\n"
            }
            Protocol::Wss => "",
        };
        format!(
            "{asks}\r\n     If this address is reassigned, another device can use the approval.\r\n\
             {warning}     {MANAGE}\r\n     {}{CHOICES}{} ",
            ink.bold, ink.reset
        )
    }
}

impl fmt::Display for Robot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::Realtime { peer, transport } = self;
        let protocol = match transport {
            Protocol::Ws => "WS",
            Protocol::Wss => "WSS",
        };
        write!(f, "{peer} over {protocol} (Realtime only)")
    }
}

pub(super) const CHOICES: &str = "Deny (Enter)   Allow until exit (Y)   Remember until revoked (R)";
pub const MANAGE: &str = "Press L to list or revoke robot approvals.";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Decision {
    Deny,
    UntilExit,
    Remember,
}

impl Decision {
    pub(super) fn allows(self) -> bool {
        matches!(self, Self::UntilExit | Self::Remember)
    }
}

/// Each admission carries the exact decision it received, even if the same robot
/// is revoked and approved again before its request reaches the runner.
pub(super) struct Approval {
    pub(super) decision: Decision,
    generation: u64,
    // One visitor can hold the model. Only its relay keeps these sockets alive.
    // None permanently retires this decision, including answers still in flight.
    session: Mutex<Option<Weak<[TcpStream; 2]>>>,
}

impl Approval {
    fn new(decision: Decision, generation: u64) -> Arc<Self> {
        Arc::new(Self {
            decision,
            generation,
            session: Mutex::new(Some(Weak::new())),
        })
    }

    pub(super) fn allows(&self) -> bool {
        self.decision.allows() && self.session.lock().unwrap().is_some()
    }

    /// Register both ends before sending even the upgrade or any early frames.
    pub(super) fn attach(
        &self,
        client: &TcpStream,
        runner: &TcpStream,
    ) -> Result<Arc<[TcpStream; 2]>> {
        let sockets = Arc::new([client.try_clone()?, runner.try_clone()?]);
        let mut session = self.session.lock().unwrap();
        let Some(slot) = session.as_mut() else {
            anyhow::bail!("Robot approval revoked");
        };
        *slot = Arc::downgrade(&sockets);
        Ok(sockets)
    }

    fn revoke(&self) {
        if let Some(sockets) = self
            .session
            .lock()
            .unwrap()
            .take()
            .and_then(|s| s.upgrade())
        {
            for socket in sockets.iter() {
                let _ = socket.shutdown(Shutdown::Both);
            }
        }
    }
}

/// A report can contain menu keys or end in R. Track control sequences across
/// reads and prompts. Match paste delimiters without retaining the pasted text.
#[derive(Default)]
pub(super) enum Input {
    #[default]
    Plain,
    Escape,
    Control(&'static [u8]),
    Report,
    Paste(&'static [u8]),
}

#[derive(Debug, Eq, PartialEq)]
pub enum Key {
    Plain(u8),
    Menu,
    Ignore,
}

impl Key {
    pub fn decision(self) -> Option<Decision> {
        match self {
            Self::Plain(b'y' | b'Y') => Some(Decision::UntilExit),
            Self::Plain(b'r' | b'R') => Some(Decision::Remember),
            Self::Plain(b'\x1b' | b'\x03') | Self::Menu | Self::Ignore => None,
            Self::Plain(_) => Some(Decision::Deny),
        }
    }
}

impl Input {
    /// `sharing` says whether W is a command too.
    pub(super) fn read(
        &mut self,
        keys: &[u8],
        sharing: bool,
        mut manage: impl FnMut(u8) -> bool,
    ) -> Key {
        if keys.contains(&b'\x03') {
            return Key::Plain(b'\x03');
        }
        let mut action = Key::Ignore;
        let escape = keys == b"\x1b" && matches!(self, Self::Plain | Self::Escape);
        for (index, &key) in keys.iter().enumerate() {
            let plain = match self {
                Self::Plain => !matches!(key, b'\x1b' | 0x9b | 0x8f),
                // Esc pauses a phone. Keep watching for a split CSI or SS3,
                // but allow the owner to resume, list or stop sharing after a standalone Esc.
                Self::Escape => {
                    matches!(key, b'\r' | b'\n' | b'l' | b'L')
                        || sharing && matches!(key, b'w' | b'W')
                }
                _ => false,
            };
            let advance = |rest: &'static [u8]| rest.strip_prefix(&[key]).unwrap_or_default();
            *self = match (&*self, key) {
                (Self::Paste(_), b'\x1b') => Self::Paste(b"[201~"),
                (Self::Paste(_), 0x9b) => Self::Paste(b"201~"),
                (Self::Paste([b'~']), b'~') => Self::Plain,
                (Self::Paste(rest), _) => Self::Paste(advance(rest)),
                // OSC and other text reports end with BEL or ST (Esc backslash).
                (_, b'\x1b') => Self::Escape,
                (Self::Report, 7 | 0x9c) => Self::Plain,
                (Self::Report, _) | (Self::Escape, b']' | b'P' | b'X' | b'^' | b'_') => {
                    Self::Report
                }
                (_, 0x9b) | (Self::Escape, b'[') => Self::Control(b"200~"),
                (_, 0x8f) | (Self::Escape, b'O') => Self::Control(&[]),
                (Self::Control([b'~']), b'~') => Self::Paste(&[]),
                (Self::Control(rest), 0x20..=0x3f) => Self::Control(advance(rest)),
                _ => Self::Plain,
            };
            // Only a menu command can consume more than the first key. In
            // particular, typeahead after an answer must not start a revocation.
            if plain && (index == 0 || action == Key::Menu) && manage(key) {
                action = Key::Menu;
            } else if index == 0 && (plain || escape) {
                // Only the first fresh key can answer. A control sequence, menu
                // selection or second answer never spills into another prompt.
                action = Key::Plain(key);
            }
        }
        action
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Row {
    robot: Robot,
    lifetime: Decision,
    generation: u64,
}

/// Numbers refer to the displayed snapshot, even if another instance edits the
/// file before Enter. A temporary and a saved approval may share an address.
#[derive(Default)]
pub(super) struct Menu {
    rows: Option<Vec<Row>>,
    number: String,
}

impl Menu {
    pub(super) fn open(&self) -> bool {
        self.rows.is_some()
    }

    pub(super) fn key(
        &mut self,
        key: u8,
        approvals: &Approvals,
        active: bool,
        mut say: impl FnMut(&str),
    ) -> bool {
        if matches!(key, b'l' | b'L') {
            self.number.clear();
            say("Robot approvals");
            let rows = approvals.list(active, &mut say);
            if rows.is_empty() {
                say("No approvals to list. Press Enter to return.");
            } else {
                say("Type a number and press Enter to revoke. Enter alone cancels.");
            }
            self.rows = Some(rows);
            return true;
        }
        if !self.open() {
            return false;
        }
        match key {
            b'\r' | b'\n' => self.submit(approvals, say),
            8 | 127 => {
                self.number.pop();
                say(&format!("Selected [{}]", self.number));
            }
            b'0'..=b'9' if self.number.len() < 20 => {
                self.number.push(key.into());
                say(&format!("Selected [{}]", self.number));
            }
            _ => self.number = "?".into(),
        }
        true
    }

    fn submit(&mut self, approvals: &Approvals, mut say: impl FnMut(&str)) {
        let rows = self.rows.take().unwrap();
        if self.number.is_empty() {
            say("No approval changed.");
            return;
        }
        let choice = self
            .number
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1));
        let Some(&row) = choice.and_then(|i| rows.get(i)) else {
            say("Unknown number. No approval changed. Press L to try again.");
            return;
        };
        let robot = row.robot;
        match approvals.revoke_row(row) {
            Ok(false) => say("This approval has changed. Press L to refresh the list."),
            Err(error) => {
                say(&format!(
                    "The remembered approval for {robot} is inactive here."
                ));
                say(
                    "Could not remove it from serve/grants.json. It may still work elsewhere or after restart.",
                );
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == ErrorKind::WouldBlock)
                {
                    say("The cache is busy. Press L to retry.");
                } else {
                    say("Check the file and its owner-only permissions, then press L to retry.");
                }
            }
            Ok(true) => {
                let name = if row.lifetime == Decision::Remember {
                    "remembered"
                } else {
                    "temporary"
                };
                say(&format!("Revoked the {name} approval for {robot}."));
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    version: u8,
    grants: Vec<Record>,
}

// A second server can miss a removal entirely if the address is approved
// again between checks. Keep the same identity until this entry is removed.
#[derive(Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    robot: Robot,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation: Option<u64>,
}

enum Edit {
    Remember,
    Revoke(u64),
}

impl Saved {
    const VERSION: u8 = 2;

    fn read(folder: &Path) -> Result<BTreeMap<Robot, u64>> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(folder.join("grants.json"));
        let mut file = match file {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(BTreeMap::new());
            }
            other => other?,
        };
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
            "Expected an owner-only approvals file"
        );
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let saved: Self = serde_json::from_str(&text)?;
        // Serde also accepts positional arrays and {"ws":null}. Require the same
        // JSON shapes we write, regardless of spacing or object key order.
        ensure!(
            matches!(saved.version, 1 | Self::VERSION)
                && saved.grants.iter().all(|r| r.robot.peer().is_private()
                    && r.generation.is_some() == (saved.version == Self::VERSION))
                && serde_json::to_value(&saved)?
                    == serde_json::from_str::<serde_json::Value>(&text)?,
            "Invalid or unsupported approvals"
        );
        // A version 1 grant keeps generation zero on unrelated updates.
        let mut grants = BTreeMap::new();
        for entry in saved.grants {
            let previous = grants.insert(entry.robot, entry.generation.unwrap_or_default());
            ensure!(previous.is_none(), "Duplicate approval");
        }
        Ok(grants)
    }

    /// Return the generation remaining on disk, if any. An old menu selection
    /// must never withdraw a replacement approved in another terminal.
    fn update(
        folder: &Path,
        robot: Robot,
        edit: Edit,
        live: impl Fn() -> bool,
    ) -> Result<Option<u64>> {
        // Merge with other starts under the same lock as the key. Never write the
        // in-memory map: it includes denials and approvals for this process only.
        let lock = lock_file(folder)?;
        let mut retried = false;
        while let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
            // Give an overlapping save one poll interval to finish. A longer
            // wait for removal would stall the phone or the next question.
            if error.kind() != ErrorKind::WouldBlock || (matches!(edit, Edit::Revoke(_)) && retried)
            {
                return Err(error.into());
            }
            // A stalled writer must not keep the terminal busy after cancellation.
            ensure!(live(), "The robot left");
            std::thread::sleep(WAITING);
            retried = true;
        }
        let mut grants = Self::read(folder)?;
        let current = grants.get(&robot).copied();
        match edit {
            Edit::Remember => {
                if current.is_some() {
                    ensure!(live(), "The robot left");
                    return Ok(current);
                }
                let mut bytes = [0; 8];
                fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
                grants.insert(robot, u64::from_ne_bytes(bytes).max(1));
            }
            Edit::Revoke(expected) => {
                if current != Some(expected) {
                    return Ok(current);
                }
                grants.remove(&robot);
            }
        }
        let remaining = grants.get(&robot).copied();
        let bytes = serde_json::to_vec_pretty(&Self {
            version: Self::VERSION,
            grants: grants
                .into_iter()
                .map(|(robot, generation)| Record {
                    robot,
                    generation: Some(generation),
                })
                .collect(),
        })?;
        let partial = folder.join("grants.partial");
        // Discard any interrupted write and create a fresh owner-only file.
        let _ = fs::remove_file(&partial);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&partial)?;
        let mut commit = || -> Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            // The last caller may have left or timed out during the write.
            ensure!(live(), "The robot left");
            fs::rename(&partial, folder.join("grants.json"))?;
            Ok(())
        };
        let result = commit();
        if result.is_err() {
            let _ = fs::remove_file(partial);
        }
        result.map(|()| remaining)
    }
}

pub(super) struct Approvals {
    folder: PathBuf,
    invalid: bool,
    decisions: Mutex<BTreeMap<Robot, Arc<Approval>>>,
}

impl Approvals {
    pub(super) fn load(cache: &Path) -> Self {
        let folder = cache.join("serve");
        let saved = Saved::read(&folder);
        let invalid = saved.is_err();
        let decisions = saved
            .unwrap_or_default()
            .into_iter()
            .map(|(robot, generation)| (robot, Approval::new(Decision::Remember, generation)))
            .collect();
        Self {
            folder,
            invalid,
            decisions: Mutex::new(decisions),
        }
    }

    pub(super) fn startup(&self, active: bool) -> Vec<String> {
        let mut lines = Vec::new();
        if self.folder.join("allowed").exists() {
            lines.push(
                "Old address-only approvals are ignored. WS and WSS now need separate consent."
                    .into(),
            );
        }
        if self.invalid {
            lines.push(
                "Saved approvals ignored. Check serve/grants.json and its owner-only permissions."
                    .into(),
            );
        }
        let status = if active { "" } else { ", inactive this run" };
        for (robot, approval) in self.decisions.lock().unwrap().iter() {
            if approval.decision == Decision::Remember {
                lines.push(format!("Saved approval for {robot}{status}."));
            }
        }
        lines
    }

    fn list(&self, active: bool, say: &mut impl FnMut(&str)) -> Vec<Row> {
        let mut rows = BTreeMap::new();
        match self.refresh() {
            Ok(stored) => {
                for (robot, generation) in stored {
                    rows.insert(
                        Row {
                            robot,
                            lifetime: Decision::Remember,
                            generation,
                        },
                        false,
                    );
                }
            }
            Err(_) => say("Could not read serve/grants.json. Showing this process only."),
        }
        for (&robot, approval) in self.decisions.lock().unwrap().iter() {
            if approval.decision.allows() {
                rows.insert(
                    Row {
                        robot,
                        lifetime: approval.decision,
                        generation: approval.generation,
                    },
                    active,
                );
            }
        }
        for (index, (row, enabled)) in rows.iter().enumerate() {
            let label = match row.lifetime {
                Decision::Deny => unreachable!(),
                Decision::UntilExit => "temporary until exit",
                Decision::Remember => "remembered until revoked",
            };
            let status = if *enabled { "" } else { ", inactive this run" };
            say(&format!("{}. {} · {label}{status}", index + 1, row.robot));
        }
        rows.into_keys().collect()
    }

    #[cfg(test)]
    pub(super) fn get(&self, robot: Robot) -> Option<Decision> {
        self.lookup(robot).map(|approval| approval.decision)
    }

    pub(super) fn lookup(&self, robot: Robot) -> Option<Arc<Approval>> {
        let approval = self.decisions.lock().unwrap().get(&robot).cloned()?;
        if approval.decision == Decision::Remember {
            self.refresh().ok()?;
            if !approval.allows() {
                return None;
            }
        }
        Some(approval)
    }

    /// Honor removals made by another serve process. Never silently activate
    /// additions that were neither shown at startup nor approved in this terminal.
    pub(super) fn refresh(&self) -> Result<BTreeMap<Robot, u64>> {
        let mut decisions = self.decisions.lock().unwrap();
        let stored = Saved::read(&self.folder)?;
        decisions.retain(|robot, approval| {
            if approval.decision != Decision::Remember
                || stored.get(robot) == Some(&approval.generation)
            {
                return true;
            }
            approval.revoke();
            false
        });
        Ok(stored)
    }

    pub(super) fn record(
        &self,
        robot: Robot,
        decision: Decision,
        live: impl Fn() -> bool,
    ) -> Result<Arc<Approval>> {
        let generation = if decision == Decision::Remember {
            Saved::update(&self.folder, robot, Edit::Remember, live)?
                .expect("remember returns a generation")
        } else {
            ensure!(live(), "The robot left");
            0
        };
        let approval = Approval::new(decision, generation);
        if let Some(old) = self
            .decisions
            .lock()
            .unwrap()
            .insert(robot, approval.clone())
        {
            old.revoke();
        }
        Ok(approval)
    }

    /// Withdraw local access first. A failed disk update must never leave the
    /// old connection or an in-flight admission authorized in this process.
    fn revoke_row(&self, row: Row) -> Result<bool> {
        let mut decisions = self.decisions.lock().unwrap();
        if let Some(approval) = decisions.get(&row.robot)
            && approval.decision == row.lifetime
            && approval.generation == row.generation
        {
            approval.revoke();
            decisions.remove(&row.robot);
        }
        drop(decisions);
        if row.lifetime == Decision::Remember {
            let edit = Edit::Revoke(row.generation);
            return Ok(Saved::update(&self.folder, row.robot, edit, || true)?.is_none());
        }
        Ok(true)
    }

    #[cfg(test)]
    pub(super) fn revoke(&self, robot: Robot, lifetime: Decision) -> Result<()> {
        if let Some(row) = self
            .list(true, &mut |_| {})
            .into_iter()
            .find(|r| r.robot == robot && r.lifetime == lifetime)
        {
            ensure!(self.revoke_row(row)?, "The approval changed");
        }
        Ok(())
    }
}

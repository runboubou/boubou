//! Terminal consent for a direct, keyless Realtime connection on the LAN.

use super::{Ink, WAITING, lock_file};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{ErrorKind, Read, Write},
    net::Ipv4Addr,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Protocol {
    Ws,
    Wss,
}

/// The same scope, address and transport identify a prompt and any resulting decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "lowercase", deny_unknown_fields)]
pub(super) enum Robot {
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

    pub(super) fn question(self, ink: &Ink) -> String {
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
             {warning}     {}{CHOICES}{} ",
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Decision {
    Deny,
    UntilExit,
    Remember,
}

impl Decision {
    pub(super) fn allows(self) -> bool {
        matches!(self, Self::UntilExit | Self::Remember)
    }
}

/// A cursor position report or F3 can end in R. Track both the escape and
/// single-byte forms of CSI and SS3 across reads, even across prompts.
#[derive(Default)]
pub(super) enum Input {
    #[default]
    Plain,
    Escape,
    Control,
}

impl Input {
    pub(super) fn read(&mut self, keys: &[u8]) -> Option<Decision> {
        let &first = keys.first()?;
        let plain = matches!(self, Self::Plain) && !matches!(first, b'\x1b' | 0x9b | 0x8f);
        for &key in keys {
            *self = match (&*self, key) {
                (_, b'\x1b') => Self::Escape,
                (_, 0x9b | 0x8f) | (Self::Escape, b'[' | b'O') | (Self::Control, 0x20..=0x3f) => {
                    Self::Control
                }
                _ => Self::Plain,
            };
        }
        // Never carry a second key over to the next question.
        plain.then_some(match first {
            b'y' | b'Y' => Decision::UntilExit,
            b'r' | b'R' => Decision::Remember,
            _ => Decision::Deny,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    version: u8,
    grants: Vec<Robot>,
}

impl Saved {
    const VERSION: u8 = 1;

    fn read(folder: &Path) -> Result<Self> {
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(folder.join("grants.json"));
        let mut file = match file {
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(Self {
                    version: Self::VERSION,
                    grants: Vec::new(),
                });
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
            saved.version == Self::VERSION
                && saved.grants.iter().all(|robot| robot.peer().is_private())
                && serde_json::to_value(&saved)?
                    == serde_json::from_str::<serde_json::Value>(&text)?,
            "Invalid or unsupported approvals"
        );
        Ok(saved)
    }

    fn remember(folder: &Path, robot: Robot, live: impl Fn() -> bool) -> Result<()> {
        // Merge with other starts under the same lock as the key. Never write the
        // in-memory map: it includes denials and approvals for this process only.
        let lock = lock_file(folder)?;
        while let Err(error) = fs2::FileExt::try_lock_exclusive(&lock) {
            if error.kind() != ErrorKind::WouldBlock {
                return Err(error.into());
            }
            // A stalled writer must not keep the terminal busy after cancellation.
            ensure!(live(), "The robot left");
            std::thread::sleep(WAITING);
        }
        let mut saved = Self::read(folder)?;
        saved.grants.push(robot);
        saved.grants.sort_unstable();
        saved.grants.dedup();
        let bytes = serde_json::to_vec_pretty(&saved)?;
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
        result
    }
}

pub(super) struct Approvals {
    folder: PathBuf,
    invalid: bool,
    decisions: Mutex<BTreeMap<Robot, Decision>>,
}

impl Approvals {
    pub(super) fn load(cache: &Path) -> Self {
        let folder = cache.join("serve");
        let saved = Saved::read(&folder);
        let invalid = saved.is_err();
        let decisions = saved
            .into_iter()
            .flat_map(|s| s.grants)
            .map(|robot| (robot, Decision::Remember))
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
        for (robot, decision) in self.decisions.lock().unwrap().iter() {
            if *decision == Decision::Remember {
                lines.push(format!("Saved approval for {robot}{status}."));
            }
        }
        lines
    }

    pub(super) fn get(&self, robot: Robot) -> Option<Decision> {
        self.decisions.lock().unwrap().get(&robot).copied()
    }

    pub(super) fn record(
        &self,
        robot: Robot,
        decision: Decision,
        live: impl Fn() -> bool,
    ) -> Result<Decision> {
        if decision == Decision::Remember {
            Saved::remember(&self.folder, robot, live)?;
        } else {
            ensure!(live(), "The robot left");
        }
        self.decisions.lock().unwrap().insert(robot, decision);
        Ok(decision)
    }
}

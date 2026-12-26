//! Where `boubou serve` listens, and the styles for what the gateway prints.

use crate::{
    serve::{self, Beside, DEFAULT_PORT, Ink},
    tui,
};
use std::io;

/// Where `boubou serve` listens.
#[derive(clap::Args)]
pub struct Listen {
    /// The port to listen on.
    #[arg(long, default_value_t = DEFAULT_PORT)]
    pub port: u16,
    /// Accept connections from this computer only.
    #[arg(long)]
    pub local: bool,
    /// Require a Bearer token on every public API request, including local requests.
    #[arg(long)]
    pub require_key: bool,
    /// Use a self-signed certificate without contacting lan.runboubou.com.
    #[arg(long)]
    pub self_signed: bool,
    /// Serve unattended with stdin closed. Required with --lan.
    #[arg(long)]
    pub headless: bool,
    /// With --headless, also listen on this computer's private network address. Apps there need
    /// the key over HTTPS or WSS.
    #[arg(long, requires = "headless", conflicts_with = "local")]
    pub lan: bool,
}

impl Listen {
    /// The gateway's options. `offline` contacts no names service, as `--offline` promises no
    /// network. `files` limits the file operations when `--apis` is present.
    pub fn options(&self, offline: bool, files: Option<Beside>) -> serve::Options {
        serve::Options {
            port: self.port,
            local: self.local,
            require_key: self.require_key,
            self_signed: self.self_signed || offline,
            headless: self.headless,
            lan: self.lan,
            files,
            ink: ink(),
        }
    }
}

/// Styles for what `serve` prints under the checklist. All empty where stderr takes no escape
/// codes, so the same lines read well in a log.
pub fn ink() -> Ink {
    if !tui::interactive(&io::stderr()) {
        return Ink::default();
    }
    Ink {
        bold: tui::BOLD,
        dim: tui::DIM,
        reset: tui::RESET,
        accent: tui::Paint::detect().fg(tui::ACCENT),
    }
}

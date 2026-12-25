//! The local voice editor.
use crate::progress;
use anyhow::{Context, Result};
use boubou_runtime::{
    assets,
    models::{catalog::Model, install},
    voices as library,
};
use boubou_server::host::{CLONE, OMNIVOICE, Server, VOXCPM, Voices, base, prepare, release_dir};
use std::{fs, path::Path, process::Command, time::Duration};
/// Open the local editor until Ctrl+C.
pub fn clone(cache: &Path, voices: &Path, setup: &Voices) -> Result<()> {
    use std::{io::Read, sync::atomic::Ordering};

    library::ready(voices)?;
    let installed = prepare(CLONE, setup, cache, false)?;
    let stopped = crate::unix::interrupted()?;
    // Only the browser Boubou opens holds the key to what the page does.
    let mut key = [0; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
    let key = assets::hex(&key);
    let mut command = Server::command(installed.join("bin/python3"));
    command
        .args(["-I", "-B"])
        .arg(release_dir()?.join("mac.py"))
        .args(["clone", CLONE])
        .arg(cache.join("qwen"))
        .arg(release_dir()?.join("models.json"))
        .env("BOUBOU_VOICES", voices)
        .env(
            "BOUBOU_CLONER",
            base(library::model()).context("No Base weights clone here.")?,
        )
        // Fetched by `boubou voices --prepare` when a voice they read first speaks.
        .env("BOUBOU_VOXCPM", VOXCPM)
        .env("BOUBOU_OMNIVOICE", OMNIVOICE)
        .env("BOUBOU_BIN", std::env::current_exe()?)
        .env("BOUBOU_KEY", &key);
    install::reserve(&mut command, Model::Realtime(CLONE), cache)?;
    let (mut server, _) = Server::launch(command, Duration::from_secs(300), &stopped)?;
    let link = format!("http://127.0.0.1:{}/#{key}", server.address.port());
    let opened = Command::new("open").arg(&link).status();
    let note = if opened.is_ok_and(|status| status.success()) {
        "Opened the voice page in your browser."
    } else {
        "Open the voice page in a browser:"
    };
    if !progress::finish(note) {
        eprintln!("{note}");
    }
    eprintln!("  {link}\n  Press Ctrl+C when you are done.");
    while !stopped.load(Ordering::SeqCst) {
        server.check()?;
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

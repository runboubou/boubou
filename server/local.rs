//! Both the menu and the CLI listen through the same gateway.
use crate::http::{Beside, DEFAULT_PORT, Door, Options, Service};
use anyhow::Result;
use boubou_runtime::Runtime;
use std::{
    io,
    path::Path,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

pub fn desktop(cache: &Path, stopped: &AtomicBool) -> Result<()> {
    serve(cache, false, &loopback(DEFAULT_PORT), stopped)
}

fn loopback(port: u16) -> Options {
    Options {
        port,
        local: true,
        headless: true,
        lan: false,
        require_key: false,
        self_signed: true,
        beside: Beside::ALL,
        ink: Default::default(),
    }
}

/// Do not send credentials to another process merely because it has the default port.
fn running(port: u16) -> bool {
    let Ok(client) = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return false;
    };
    let Ok(reply) = client
        .get(format!("http://127.0.0.1:{port}/v1/capabilities"))
        .send()
    else {
        return false;
    };
    if !reply.status().is_success() {
        return false;
    }
    use std::io::Read;
    serde_json::from_reader::<_, serde_json::Value>(reply.take(65536))
        .is_ok_and(|v| v["service"] == "boubou" && v["selection"] == "request")
}

pub fn serve(cache: &Path, offline: bool, options: &Options, stopped: &AtomicBool) -> Result<()> {
    let runtime = Arc::new(Runtime::new(cache, offline));
    let door = match Door::open(options, cache, Service::Local(runtime.clone())) {
        Ok(door) => door,
        Err(error)
            if options.port == DEFAULT_PORT
                && !options.require_key
                && !options.lan
                && !offline
                && error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::AddrInUse)
                && running(options.port) =>
        {
            eprintln!("BouBou is already serving at http://127.0.0.1:{DEFAULT_PORT}/v1");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    eprintln!("{}", door.ready());
    let mut last = Instant::now();
    door.wait(stopped, || {
        if last.elapsed() >= Duration::from_secs(10) {
            last = Instant::now();
            runtime.expire(last);
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_service_is_discoverable_before_any_model_loads() {
        let cache = std::env::temp_dir().join(format!("boubou-desktop-api-{}", std::process::id()));
        let runtime = Arc::new(Runtime::new(&cache, false));
        let door = Door::open(&loopback(0), &cache, Service::Local(runtime)).unwrap();
        let port = door
            .ready()
            .split_once("127.0.0.1:")
            .unwrap()
            .1
            .split_once("/v1")
            .unwrap()
            .0
            .parse()
            .unwrap();
        assert!(running(port));
        assert!(!cache.join("qwen").exists());
        drop(door);
        std::fs::remove_dir_all(cache).unwrap();
    }
}

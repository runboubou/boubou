//! Both the menu and the CLI listen through the same gateway.
use crate::http::{DEFAULT_PORT, Door, Options};
use anyhow::Result;
use boubou_runtime::{Runtime, activity::Listener};
#[cfg(unix)]
use std::net::{Ipv4Addr, TcpStream};
use std::{
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// How long the desktop leaves a taken port alone before it looks again.
const RETRY: Duration = Duration::from_millis(500);

/// Serves the default port until `stopped` is set. While another process has the port, such as
/// `boubou serve`, apps keep using that one and the desktop takes over once it closes.
pub fn desktop(cache: &Path, runtime: Arc<Runtime>, stopped: &AtomicBool) -> Result<()> {
    let pause = || thread::sleep(RETRY);
    match claim(cache, &runtime, DEFAULT_PORT, stopped, pause) {
        Some(door) => attend(&door, &runtime, stopped),
        None => Ok(()),
    }
}

/// Opens `port` once no one else listens there, or returns nothing if `stopped` is set first.
fn claim(
    cache: &Path,
    runtime: &Arc<Runtime>,
    port: u16,
    stopped: &AtomicBool,
    mut pause: impl FnMut(),
) -> Option<Door> {
    let mut reported = false;
    while !stopped.load(Ordering::SeqCst) {
        match Door::open(&Options::loopback(port), cache, runtime.clone()) {
            Ok(door) => {
                runtime.activity.set_listener(Listener::Listening);
                return Some(door);
            }
            Err(error) if taken(&error) => runtime.activity.set_listener(Listener::Occupied),
            Err(_) => {
                runtime.activity.set_listener(Listener::Failed);
                if !reported {
                    boubou_runtime::trace::trace("local_server_failed", format_args!(""));
                    reported = true;
                }
            }
        }
        // Game Link can own sessions even when the local API cannot start.
        runtime.expire(Instant::now());
        pause();
    }
    None
}

/// Binding alone cannot tell: macOS lets a loopback listener take local traffic from one on every
/// address, such as `boubou serve --lan`.
#[cfg(unix)]
pub(crate) fn vacant(port: u16) -> bool {
    TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), RETRY)
        .is_err_and(|error| error.kind() == io::ErrorKind::ConnectionRefused)
}

fn taken(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::AddrInUse)
}

#[cfg(unix)]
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
        .is_ok_and(|v| offers_all(&v, supports_generation()))
}

#[cfg(unix)]
fn supports_generation() -> bool {
    use boubou_runtime::models::catalog::Model;
    Model::supported().any(|m| matches!(m, Model::Generation(_)))
}

#[cfg(unix)]
fn offers_all(v: &serde_json::Value, generator: bool) -> bool {
    // A failed CUDA probe can leave audio available. Distinguish an explicit
    // null from an older host that has never offered plain generation.
    v["service"] == "boubou"
        && v["selection"] == "request"
        && v["api_version"] == 3
        && (v["generation"]["path"] == crate::http::GENERATE
            || !generator && v.get("generation").is_some_and(|g| g.is_null()))
        && ["speech", "transcription", "detection", "realtime"]
            .into_iter()
            .all(|operation| v[operation].is_object())
}

pub fn serve(cache: &Path, offline: bool, options: &Options, stopped: &AtomicBool) -> Result<()> {
    let runtime = Arc::new(Runtime::new(cache, cfg!(windows) || offline));
    let door = match Door::open(options, cache, runtime.clone()) {
        Ok(door) => door,
        #[cfg(unix)]
        Err(error)
            if options
                .apis
                .is_none_or(|apis| apis == crate::http::Apis::ALL)
                && options.port == DEFAULT_PORT
                && !options.require_key
                && !options.lan
                && !offline
                && dirs::cache_dir().is_some_and(|p| p.join("boubou") == cache)
                && taken(&error)
                && running(options.port) =>
        {
            eprintln!("BouBou is already serving at http://127.0.0.1:{DEFAULT_PORT}/v1");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    eprintln!("{}", door.ready());
    attend(&door, &runtime, stopped)
}

fn attend(door: &Door, runtime: &Runtime, stopped: &AtomicBool) -> Result<()> {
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
    use std::net::{Ipv4Addr, TcpListener};

    fn port(door: &Door) -> u16 {
        let (_, address) = door.ready().split_once("127.0.0.1:").unwrap();
        address.split_once("/v1").unwrap().0.parse().unwrap()
    }

    #[test]
    fn the_desktop_serves_once_the_other_boubou_closes() {
        let cache = std::env::temp_dir().join(format!("boubou-handover-{}", std::process::id()));
        let runtime = Arc::new(Runtime::new(&cache, false));
        let other = Door::open(&Options::loopback(0), &cache, runtime.clone()).unwrap();
        let port = port(&other);
        let mut other = Some(other);
        let door = claim(&cache, &runtime, port, &AtomicBool::new(false), || {
            #[cfg(unix)]
            assert!(running(port));
            assert_eq!(runtime.activity.snapshot().listener, Listener::Occupied);
            drop(other.take().expect("the port is free after one wait"));
        });
        assert_eq!(runtime.activity.snapshot().listener, Listener::Listening);
        assert!(other.is_none(), "the desktop did not wait");
        #[cfg(unix)]
        assert!(running(port));
        drop(door);
        std::fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn the_desktop_retries_after_a_local_setup_failure() {
        let cache = std::env::temp_dir().join(format!("boubou-unready-{}", std::process::id()));
        let runtime = Arc::new(Runtime::new(&cache, true));
        std::fs::write(&cache, []).unwrap();
        let door = claim(&cache, &runtime, 0, &AtomicBool::new(false), || {
            assert_eq!(runtime.activity.snapshot().listener, Listener::Failed);
            std::fs::remove_file(&cache).expect("only one failed start");
        })
        .unwrap();
        assert_eq!(runtime.activity.snapshot().listener, Listener::Listening);
        #[cfg(unix)]
        assert!(running(port(&door)));
        drop(door);
        std::fs::remove_dir_all(cache).unwrap();
    }

    #[test]
    fn a_stopped_desktop_leaves_a_listener_on_every_address_alone() {
        let cache = std::env::temp_dir().join(format!("boubou-waiting-{}", std::process::id()));
        let runtime = Arc::new(Runtime::new(&cache, false));
        let other = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = other.local_addr().unwrap().port();
        let stopped = AtomicBool::new(false);
        let door = claim(&cache, &runtime, port, &stopped, || {
            stopped.store(true, Ordering::SeqCst);
        });
        assert!(door.is_none());
        #[cfg(unix)]
        assert!(!vacant(port));
        let result = serve(&cache, true, &Options::loopback(port), &stopped);
        assert!(taken(&result.unwrap_err()));
    }

    #[cfg(unix)]
    #[test]
    fn default_reuse_distinguishes_a_missing_generator_from_an_old_host() {
        let mut host = serde_json::json!({
            "service": "boubou", "selection": "request", "api_version": 3,
            "speech": {}, "transcription": {}, "detection": {}, "realtime": {}
        });
        assert!(!offers_all(&host, false));
        host["generation"] = serde_json::Value::Null;
        assert!(offers_all(&host, false));
        assert!(!offers_all(&host, true));
        host["generation"] = serde_json::json!({"path": "/api/generate"});
        assert!(offers_all(&host, true));
        host["generation"]["path"] = "/other".into();
        assert!(!offers_all(&host, true));
    }

    #[cfg(unix)]
    #[test]
    fn the_default_probe_distinguishes_a_restricted_listener_before_model_load() {
        let cache = std::env::temp_dir().join(format!("boubou-desktop-api-{}", std::process::id()));
        let runtime = Arc::new(Runtime::new(&cache, false));
        use crate::http::Apis;
        for apis in [
            None,
            Some(Apis {
                speech: true,
                ..Apis::default()
            }),
            Some(Apis {
                realtime: true,
                ..Apis::default()
            }),
            Some(Apis {
                generation: false,
                ..Apis::ALL
            }),
            Some(Apis::ALL),
        ] {
            let options = Options {
                apis,
                ..Options::loopback(0)
            };
            let door = Door::open(&options, &cache, runtime.clone()).unwrap();
            assert_eq!(
                running(port(&door)),
                apis.is_none_or(|mut apis| {
                    apis.generation |= !supports_generation();
                    apis == Apis::ALL
                })
            );
        }
        assert!(!cache.join("qwen").exists());
        std::fs::remove_dir_all(cache).unwrap();
    }
}

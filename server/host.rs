//! Both the menu and the CLI listen through the same gateway.
use crate::{DEFAULT_PORT, Options, http::Door};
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

/// Verify that the installed host can initialize its private TLS service.
/// The installer supplies an empty temporary directory. Port 2682 can stay in use.
pub fn check_startup(scratch: &Path) -> Result<()> {
    let runtime = Arc::new(Runtime::desktop(scratch));
    let _listener = Door::open(&Options::loopback(0), scratch, runtime)?;
    Ok(())
}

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

/// The service must prove its identity before receiving even a local API key.
fn running(cache: &Path, port: u16) -> bool {
    let Ok(owner) = crate::http::local_listener(cache, port) else {
        return false;
    };
    let Ok((certificate, key)) = crate::http::local_credentials(cache) else {
        return false;
    };
    let Ok(client) = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .redirect(reqwest::redirect::Policy::none())
        .tls_built_in_root_certs(false)
        .add_root_certificate(certificate)
        .build()
    else {
        return false;
    };
    let Ok(reply) = client
        .get(format!("https://127.0.0.1:{port}/v1/capabilities"))
        .bearer_auth(key)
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
        // An offline service can take over with the same credentials and capabilities.
        && crate::http::local_listener(cache, port).is_ok_and(|now| now == owner)
}

fn supports_generation() -> bool {
    use boubou_runtime::models::catalog::Model;
    Model::supported().any(|m| matches!(m, Model::Generation(_)))
}

fn offers_all(v: &serde_json::Value, generator: bool) -> bool {
    // A failed CUDA probe can leave audio available. Distinguish an explicit
    // null from an older host that has never offered plain generation.
    v["service"] == "boubou"
        && v["selection"] == "request"
        && v["api_version"] == 3
        && (v["generation"]["path"] == crate::routes::GENERATE
            || !generator && v.get("generation").is_some_and(|g| g.is_null()))
        && ["speech", "transcription", "detection", "realtime"]
            .into_iter()
            .all(|operation| v[operation].is_object())
}

pub fn serve(cache: &Path, options: &Options, stopped: &AtomicBool) -> Result<()> {
    let _manual = crate::http::manual_service(cache)?;
    let runtime = Arc::new(Runtime::new(cache, cfg!(windows) || options.offline));
    let door = match Door::open(options, cache, runtime.clone()) {
        Ok(door) => door,
        Err(error)
            if taken(&error)
                && options.default_serve()
                && boubou_runtime::models::cache::account_root().is_ok_and(|dir| dir == cache)
                && running(cache, options.port) =>
        {
            eprintln!("BouBou is already serving at https://127.0.0.1:{DEFAULT_PORT}/v1");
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
    fn only_standalone_services_exclude_removal_before_the_desktop_stops() -> Result<()> {
        #[cfg(unix)]
        if boubou_runtime::test_support::passed_alone() {
            return Ok(());
        }
        use crate::http::{manual_service, reserve_removal};
        let cache = &std::env::temp_dir().join(format!("boubou-removal-{}", std::process::id()));
        assert!(reserve_removal(cache)?.is_none());
        let desktop = Door::open(
            &Options::loopback(0),
            cache,
            Arc::new(Runtime::desktop(cache)),
        )?;
        let removing = reserve_removal(cache)?.unwrap();
        assert!(manual_service(cache).is_err());
        drop(removing);
        let first = manual_service(cache)?;
        let second = manual_service(cache)?;
        assert!(reserve_removal(cache).is_err());
        drop(first);
        assert!(reserve_removal(cache).is_err());
        drop(second);
        assert!(reserve_removal(cache)?.is_some());
        manual_service(cache)?;
        drop(desktop);
        std::fs::remove_dir_all(cache)?;
        Ok(())
    }

    #[test]
    fn the_desktop_serves_once_the_other_boubou_closes() {
        let cache = std::env::temp_dir().join(format!("boubou-handover-{}", std::process::id()));
        let runtime = Arc::new(Runtime::new(&cache, false));
        let other = Door::open(&Options::loopback(0), &cache, runtime.clone()).unwrap();
        let port = port(&other);
        let mut other = Some(other);
        let until = Instant::now() + Duration::from_secs(5);
        let door = claim(&cache, &runtime, port, &AtomicBool::new(false), || {
            assert_eq!(runtime.activity.snapshot().listener, Listener::Occupied);
            if let Some(owner) = other.take() {
                assert!(running(&cache, port));
                drop(owner);
            } else {
                // A connection can keep the listener busy briefly after close.
                assert!(Instant::now() < until, "the owner did not release the port");
                thread::sleep(Duration::from_millis(10));
            }
        });
        assert_eq!(runtime.activity.snapshot().listener, Listener::Listening);
        assert!(other.is_none(), "the desktop did not wait");
        assert!(running(&cache, port));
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
        assert!(running(&cache, port(&door)));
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
        let result = serve(&cache, &Options::loopback(port), &stopped);
        assert!(taken(&result.unwrap_err()));
    }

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

    #[test]
    fn the_default_probe_distinguishes_a_restricted_listener_before_model_load() {
        let cache = std::env::temp_dir().join(format!("boubou-desktop-api-{}", std::process::id()));
        let runtime = Arc::new(Runtime::new(&cache, false));
        use crate::Apis;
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
                running(&cache, port(&door)),
                apis.is_none_or(|mut apis| {
                    apis.generation |= !supports_generation();
                    apis == Apis::ALL
                })
            );
        }
        assert!(!cache.join("models").exists());
        std::fs::remove_dir_all(cache).unwrap();
    }
}

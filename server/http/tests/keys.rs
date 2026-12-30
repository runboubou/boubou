use super::credentials::{DAY, HOLDING, hold, identity};
use super::*;
use std::time::SystemTime;

#[test]
fn only_the_account_inherits_its_previous_key_and_lan_identity() -> Result<()> {
    let Some(home) = boubou_runtime::test_support::isolated_host()? else {
        return Ok(());
    };
    let store = boubou_runtime::models::cache::account_root()?;
    let old = dirs::cache_dir().unwrap().join("boubou");
    assert!(old.starts_with(&home) && store.starts_with(&home));
    let key = credentials::key(&old)?;
    let lan = Ipv4Addr::new(192, 168, 0, 7);
    identity(&old, lan, None)?;
    let address = lan.to_string();
    let file = Path::new("serve").join(&address).join("certificate.der");
    let expected = fs::read(old.join(&file))?;

    let separate = home.join("custom");
    assert!(credentials::key(&separate)? != key);
    credentials::inherit_lan(&separate, &address, "certificate.der")?;
    assert!(!separate.join(&file).exists());

    let door = offline(&store);
    assert!(credentials::key(&store)? == key);
    assert!(!store.join(&file).exists());
    drop(door);
    credentials::inherit_lan(&store, &address, "certificate.der")?;
    identity(&store, lan, None)?;
    assert_eq!(fs::read(store.join(&file))?, expected);
    assert_eq!(fs::read(old.join(&file))?, expected);
    Ok(())
}

#[test]
fn a_lan_listener_keeps_loopback_exclusive() {
    let network = credentials::network_address();
    let listeners = listen(0, network).unwrap();
    let here = listeners[0].local_addr().unwrap();
    assert!(here.ip().is_loopback());
    if let Some(network) = network {
        assert_eq!(
            listeners[1].local_addr().unwrap(),
            SocketAddr::from((network, here.port()))
        );
    }
    assert_eq!(
        TcpListener::bind(here).unwrap_err().kind(),
        ErrorKind::AddrInUse
    );
}

#[test]
fn a_service_offers_the_api_on_loopback_without_a_terminal_or_the_phone_page() {
    let cache = cache();
    let door = offline(&cache);
    let links = &door.links;
    assert!(links.network.is_none());
    let link = &links.here;
    let key = self::key(link).to_owned();
    assert!(request(link, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404 "));
    let talk = format!("GET /talk?key={key} HTTP/1.1\r\n{UPGRADE}\r\n");
    assert!(request(link, &talk).starts_with("HTTP/1.1 404 "));
    let models = format!("GET /v1/models HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n");
    assert!(request(link, &models).starts_with("HTTP/1.1 200 "));
    // With no terminal to read, the wait keeps the model alive until a stop request.
    let stopped = AtomicBool::new(false);
    let mut ticks = 0;
    let waited = door.wait(&stopped, || {
        ticks += 1;
        stopped.store(ticks == 3, Ordering::SeqCst);
        Ok(())
    });
    waited.unwrap();
    assert_eq!(ticks, 3);
    let stored = cache.join("serve/key");
    assert!(
        door.ready()
            .contains(&format!("https://{}/v1", address(link)))
    );
    assert!(door.ready().contains(stored.to_str().unwrap()));
    let certificate = cache.join("serve/127.0.0.1/certificate.pem");
    assert!(door.ready().contains(certificate.to_str().unwrap()));
    assert!(!door.ready().contains(&key));
    drop(door);

    let lan = Ipv4Addr::LOCALHOST;
    let door = Door::bind(
        &Options::loopback(0),
        &cache,
        local_service(&cache),
        Some(lan),
        None,
    )
    .unwrap();
    let own = cache.join(format!("serve/{lan}/certificate.pem"));
    assert!(own.is_file());
    let ready = door.ready();
    assert!(ready.contains(&format!("https://{}/v1", address(&door.links.here))));
    assert!(ready.contains(own.to_str().unwrap()));
    assert!(!ready.contains(&key));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_stalled_holder_of_the_key_folder_names_one_step() {
    let cache = cache();
    let folder = cache.join("serve");
    let lock = hold(&folder).unwrap();
    let started = Instant::now();
    let error = credentials::key(&cache).unwrap_err();
    assert!(started.elapsed() >= HOLDING);
    assert!(started.elapsed() < HOLDING + Duration::from_secs(1));
    assert_eq!(
        format!("{error:#}"),
        format!(
            "Stop the other Boubou that uses {}, then retry. It has kept that folder locked for 1 seconds.",
            folder.display()
        )
    );
    // A short hold, like another start writing its files, only delays the key.
    let release = std::thread::spawn(move || {
        std::thread::sleep(HOLDING / 4);
        drop(lock);
    });
    credentials::key(&cache).unwrap();
    release.join().unwrap();
    // The certificate's folder too, with no second step that would delete a live folder.
    let address = cache.join("serve/127.0.0.1");
    let certificate = hold(&address).unwrap();
    let error = Door::bind(
        &Options::loopback(0),
        &cache,
        local_service(&cache),
        Some(Ipv4Addr::LOCALHOST),
        None,
    )
    .err()
    .unwrap();
    assert!(
        format!("{error:#}").starts_with(&format!(
            "Stop the other Boubou that uses {}",
            address.display()
        )),
        "{error:#}"
    );
    drop(certificate);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_damaged_key_file_names_one_step() {
    use std::os::unix::fs::PermissionsExt;
    let cache = cache();
    let stored = cache.join("serve/key");
    let step = format!(
        "The key in {} is damaged. Delete that file and retry.",
        stored.display()
    );
    credentials::key(&cache).unwrap();
    let hex = "0123456789abcdef".repeat(2);
    for content in [&b"short"[..], &[b'z'; 32], &[0xff; 32]] {
        fs::write(&stored, content).unwrap();
        let error = credentials::key(&cache).unwrap_err();
        assert_eq!(format!("{error:#}"), step);
    }
    fs::write(&stored, format!("{hex}\n")).unwrap();
    assert_eq!(credentials::key(&cache).unwrap(), hex);
    // Something that cannot be read as a file at all.
    fs::remove_file(&stored).unwrap();
    fs::create_dir(&stored).unwrap();
    fs::set_permissions(&stored, fs::Permissions::from_mode(0o700)).unwrap();
    {
        let error = credentials::key(&cache).unwrap_err();
        assert!(format!("{error:#}").starts_with(&step), "{error:#}");
    }
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_key_file_without_read_access_is_not_called_damaged() {
    use std::os::unix::fs::PermissionsExt;
    // Root can read every file.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let cache = cache();
    let made = credentials::key(&cache).unwrap();
    let stored = cache.join("serve/key");
    fs::set_permissions(&stored, fs::Permissions::from_mode(0o000)).unwrap();
    {
        let error = credentials::key(&cache).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Boubou cannot read the key in {}. Make sure the user running Boubou owns \
                 that file and has read access to it, then retry.",
                stored.display()
            )
        );
    }
    fs::set_permissions(&stored, fs::Permissions::from_mode(0o600)).unwrap();
    // Another user can own the lock beside the key, or the whole folder. The early check
    // reports both.
    let folder = cache.join("serve");
    for (path, usual) in [(folder.join("lock"), 0o600), (folder.clone(), 0o700)] {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let error = credentials::key(&cache).unwrap_err();
        fs::set_permissions(&path, fs::Permissions::from_mode(usual)).unwrap();
        assert_eq!(
            error.to_string(),
            format!(
                "Boubou cannot use the folder {}. Make sure the user running Boubou owns \
                 that folder and everything in it, then retry.",
                folder.display()
            )
        );
    }
    assert_eq!(credentials::key(&cache).unwrap(), made);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_service_refuses_a_key_file_that_other_users_can_read() {
    use std::os::unix::fs::PermissionsExt;
    let cache = cache();
    let made = credentials::key(&cache).unwrap();
    let stored = cache.join("serve/key");
    assert_eq!(
        fs::metadata(&stored).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(&stored, fs::Permissions::from_mode(0o644)).unwrap();
    let error = credentials::key(&cache).unwrap_err().to_string();
    assert!(
        error.contains(&format!("chmod 600 {}", stored.display())),
        "{error}"
    );
    assert!(!error.contains(&made));
    fs::remove_file(&stored).unwrap();
    let target = cache.join("another");
    fs::write(&target, made).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&target, &stored).unwrap();
    assert!(credentials::key(&cache).is_err());
    fs::remove_file(&stored).unwrap();
    fs::hard_link(&target, &stored).unwrap();
    let original = fs::read(&target).unwrap();
    assert!(credentials::key(&cache).is_err());
    assert!(credentials::private(&stored).is_err());
    assert!(credentials::read_secret(&stored).is_err());
    assert_eq!(fs::read(&target).unwrap(), original);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn service_keys_do_not_follow_a_replaced_folder() {
    let cache = cache();
    let target = cache.join("other");
    fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, cache.join("serve")).unwrap();
    assert!(credentials::key(&cache).is_err());
    assert_eq!(fs::read_dir(target).unwrap().count(), 0);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn the_network_connects_over_https_with_a_certificate_that_lasts() {
    let cache = cache();
    // Loopback stands in for the Wi-Fi address.
    let network = Ipv4Addr::LOCALHOST;
    let door = Door::bind(
        &Options::loopback(0),
        &cache,
        local_service(&cache),
        Some(network),
        None,
    )
    .unwrap();
    let links = &door.links;
    let link = links.network.as_deref().unwrap();
    assert!(link.starts_with("https://127.0.0.1:"), "{link}");

    // A client that trusts only this certificate checks its address, dates and purpose.
    let stored = cache.join("serve/127.0.0.1/certificate.pem");
    let certificate = credentials::certificate(&stored, network).unwrap();
    let port = address(link).parse::<SocketAddr>().unwrap().port();
    let stream = client(&certificate, IpAddr::from(network).into(), port);
    let models = models(link);
    assert!(exchange(stream, &models).starts_with("HTTP/1.1 200 "));

    // Loopback uses the same key over its pinned TLS connection.
    assert_eq!(key(&links.here), key(link));
    assert!(request(&links.here, &models).starts_with("HTTP/1.1 200 "));

    // A later start presents the same certificate and key, so a browser's trust and a
    // saved link carry over.
    let later = Door::bind(
        &Options::loopback(0),
        &cache,
        local_service(&cache),
        Some(network),
        None,
    )
    .unwrap();
    assert_eq!(
        credentials::certificate(&stored, network).unwrap(),
        certificate
    );
    assert_eq!(key(&later.links.here), key(link));
    for secret in ["serve/127.0.0.1/key.der", "serve/key"] {
        let file = fs::metadata(cache.join(secret)).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::mode(&file.permissions());
        assert_eq!(mode & 0o077, 0, "Only the owner may read {secret}");
    }
    fs::write(cache.join("serve/key"), "not a key").unwrap();
    let damaged = Door::bind(
        &Options::loopback(0),
        &cache,
        local_service(&cache),
        Some(network),
        None,
    );
    assert!(damaged.is_err());
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn starts_at_the_same_time_agree_on_the_key_and_the_certificate() {
    let cache = cache();
    let address = Ipv4Addr::LOCALHOST;
    let start = || -> Result<String> {
        identity(&cache, address, None)?;
        credentials::key(&cache)
    };
    let keys: Vec<_> = thread::scope(|scope| {
        let starts: Vec<_> = (0..8).map(|_| scope.spawn(start)).collect();
        starts
            .into_iter()
            .map(|start| start.join().unwrap().unwrap())
            .collect()
    });
    assert!(keys.iter().all(|key| *key == keys[0]));
    // Loading checks that the stored key belongs to the stored certificate.
    identity(&cache, address, None).unwrap();
    let other = rcgen::KeyPair::generate().unwrap();
    fs::write(cache.join("serve/127.0.0.1/key.der"), other.serialize_der()).unwrap();
    assert!(identity(&cache, address, None).is_err());
    fs::remove_dir_all(cache).unwrap();
}

/// A stand-in for the names service: `authority` certifies what each request asks for,
/// once the request is checked the way the service checks it. Counts the requests.
fn names_service(
    authority: rcgen::Issuer<'static, rcgen::KeyPair>,
) -> (String, mpsc::Receiver<()>) {
    use rcgen::PublicKeyData;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (asked, requests) = mpsc::channel();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = Vec::new();
            let body = loop {
                let mut chunk = [0; 4096];
                let read = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&request).to_lowercase();
                let Some(head) = text.find("\r\n\r\n") else {
                    continue;
                };
                let length = text.split("content-length: ").nth(1).unwrap();
                let length: usize = length.split("\r\n").next().unwrap().parse().unwrap();
                if request.len() >= head + 4 + length {
                    break request[head + 4..].to_vec();
                }
            };
            asked.send(()).unwrap();
            let csr = rcgen::CertificateSigningRequestParams::from_der(&body.into()).unwrap();
            let id = names::id(&csr.public_key.subject_public_key_info());
            let wildcard = format!("*.{id}.{}", names::ZONE).try_into().unwrap();
            assert_eq!(
                csr.params.subject_alt_names,
                [rcgen::SanType::DnsName(wildcard)]
            );
            let certificate = csr.signed_by(&authority).unwrap();
            let now = SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let answer = serde_json::json!({
                "certificate": certificate.pem(),
                "renew": now.as_secs() + 60 * DAY.as_secs(),
                "expires": now.as_secs() + 90 * DAY.as_secs(),
            })
            .to_string();
            let length = answer.len();
            let response = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\n\r\n{answer}");
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    (format!("http://{address}/v1/certificate"), requests)
}

/// Lists the models with the key in `link`.
fn models(link: &str) -> String {
    let key = key(link);
    format!("GET /v1/models HTTP/1.1\r\nAuthorization: Bearer {key}\r\n\r\n")
}

#[test]
fn the_network_reaches_the_api_by_a_name_browsers_trust() {
    let cache = cache();
    let network = Ipv4Addr::LOCALHOST;
    let authority_key = rcgen::KeyPair::generate().unwrap();
    let mut authority = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    authority.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let root = authority
        .self_signed(&authority_key)
        .unwrap()
        .der()
        .to_vec();
    let (service, requests) = names_service(rcgen::Issuer::new(authority, authority_key));

    let door = Door::bind(
        &Options::loopback(0),
        &cache,
        local_service(&cache),
        Some(network),
        Some(&service),
    )
    .unwrap();
    let links = &door.links;
    assert!(requests.try_recv().is_ok());
    let link = links.network.as_deref().unwrap();
    let name = address(link).split(':').next().unwrap().to_owned();
    let id = name.split('.').nth(1).unwrap();
    assert_eq!(name, format!("127-0-0-1.{id}.{}", names::ZONE));
    let port: u16 = address(link).split(':').nth(1).unwrap().parse().unwrap();
    // Where the router will not point names at local addresses, the address still works.
    assert!(
        door.ready()
            .contains(&format!("https://127.0.0.1:{port}/v1"))
    );

    // A client that asks for the name gets the certificate for it.
    let stream = client(&root, name.clone().try_into().unwrap(), port);
    assert!(exchange(stream, &models(link)).starts_with("HTTP/1.1 200 "));
    // One that asks for the address gets Boubou's own certificate for it.
    let own =
        credentials::certificate(&cache.join("serve/127.0.0.1/certificate.pem"), network).unwrap();
    let stream = client(&own, IpAddr::from(network).into(), port);
    assert!(exchange(stream, &models(link)).starts_with("HTTP/1.1 200 "));

    // A later start uses the kept certificate without asking again, also when the service
    // is gone.
    let gone = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let gone = format!("http://{gone}/v1/certificate");
    let later = Door::bind(
        &Options::loopback(0),
        &cache,
        local_service(&cache),
        Some(network),
        Some(&gone),
    )
    .unwrap();
    assert!(requests.try_recv().is_err());
    assert!(later.links.network.as_ref().unwrap().contains(&name));
    let kept = fs::metadata(cache.join("serve/name/key.der")).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&kept.permissions()) & 0o077,
        0
    );

    // Without a certificate, and the service gone, apps are sent to the address.
    fs::remove_file(cache.join("serve/name/certificate.json")).unwrap();
    let alone = Door::bind(
        &Options::loopback(0),
        &cache,
        local_service(&cache),
        Some(network),
        Some(&gone),
    )
    .unwrap();
    assert!(
        alone
            .links
            .network
            .as_ref()
            .unwrap()
            .starts_with("https://127.0.0.1:")
    );
    assert!(!alone.ready().contains(names::ZONE));
    fs::remove_dir_all(cache).unwrap();
}

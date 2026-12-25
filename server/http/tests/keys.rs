use super::*;

#[test]
fn a_service_offers_the_api_on_loopback_without_a_terminal_or_the_phone_page() {
    let cache = cache();
    let runner = TcpListener::bind("127.0.0.1:0").unwrap();
    let service = Service::Modular(offers(runner.local_addr().unwrap()).unwrap());
    let door = Door::bind(0, &cache, None, service, None, false, true, Ink::default()).unwrap();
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
    let ready = links.ready("kokoro:82m", None, &cache);
    let expected = format!(
        "Ready. Serving kokoro:82m at {}. Apps read the API key from {}.",
        links.api_here,
        stored.display()
    );
    assert_eq!(ready, expected);
    assert!(!ready.contains(&key));
    drop(door);

    // On the network it adds the HTTPS address and the certificate that apps there trust.
    let lan = Ipv4Addr::LOCALHOST;
    let service = Service::Modular(offers(runner.local_addr().unwrap()).unwrap());
    let _door = Door::bind(
        0,
        &cache,
        Some(lan),
        service,
        None,
        false,
        true,
        Ink::default(),
    )
    .unwrap();
    let links = &_door.links;
    assert!(links.bare.is_none() && links.fallback.is_none());
    let own = cache.join(format!("serve/{lan}/certificate.der"));
    assert!(own.is_file());
    let ready = links.ready("kokoro:82m", Some(lan), &cache);
    let expected = format!(
        "Ready. Serving kokoro:82m at {} and {}, with the certificate in {}. Apps read the API key from {}.",
        links.api_here,
        links.api_elsewhere,
        own.display(),
        stored.display()
    );
    assert_eq!(ready, expected);
    assert!(links.api_elsewhere.starts_with("https://") && !ready.contains(&key));
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_stalled_holder_of_the_key_folder_names_one_step() {
    let cache = cache();
    let folder = cache.join("serve");
    let lock = hold(&folder).unwrap();
    let started = Instant::now();
    let error = crate::http::key(&cache, true).unwrap_err();
    assert!(started.elapsed() >= HOLDING);
    assert!(started.elapsed() < HOLDING + Duration::from_secs(1));
    assert_eq!(
        format!("{error:#}"),
        format!(
            "Stop the other Boubou that uses {}, then retry. It has kept that folder locked for 1 seconds.",
            folder.display()
        )
    );
    // The certificate's folder too, with no second step that would delete a live folder.
    let address = cache.join("serve/127.0.0.1");
    let certificate = hold(&address).unwrap();
    let error = Door::bind(
        0,
        &cache,
        Some(Ipv4Addr::LOCALHOST),
        echo(),
        None,
        false,
        false,
        Ink::default(),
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
    // A short hold, like another start writing its files, only delays the key.
    let release = std::thread::spawn(move || {
        std::thread::sleep(HOLDING / 4);
        drop(lock);
    });
    crate::http::key(&cache, true).unwrap();
    release.join().unwrap();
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
    crate::http::key(&cache, true).unwrap();
    let hex = "0123456789abcdef".repeat(2);
    for content in [&b"short"[..], &[b'z'; 32], &[0xff; 32]] {
        fs::write(&stored, content).unwrap();
        for owner_only in [false, true] {
            let error = crate::http::key(&cache, owner_only).unwrap_err();
            assert_eq!(format!("{error:#}"), step);
        }
    }
    fs::write(&stored, format!("{hex}\n")).unwrap();
    assert_eq!(crate::http::key(&cache, true).unwrap(), hex);
    // Something that cannot be read as a file at all.
    fs::remove_file(&stored).unwrap();
    fs::create_dir(&stored).unwrap();
    fs::set_permissions(&stored, fs::Permissions::from_mode(0o700)).unwrap();
    for owner_only in [false, true] {
        let error = crate::http::key(&cache, owner_only).unwrap_err();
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
    let made = crate::http::key(&cache, true).unwrap();
    let stored = cache.join("serve/key");
    fs::set_permissions(&stored, fs::Permissions::from_mode(0o000)).unwrap();
    for owner_only in [false, true] {
        let error = crate::http::key(&cache, owner_only).unwrap_err();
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
    let options = Options {
        port: 0,
        local: true,
        require_key: false,
        self_signed: true,
        headless: true,
        lan: false,
        ink: Ink::default(),
        beside: Beside::ALL,
    };
    for (path, usual) in [(folder.join("lock"), 0o600), (folder.clone(), 0o700)] {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let error = options.check(&cache, true).unwrap_err();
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
    assert_eq!(crate::http::key(&cache, true).unwrap(), made);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn a_service_refuses_a_key_file_that_other_users_can_read() {
    use std::os::unix::fs::PermissionsExt;
    let cache = cache();
    let made = crate::http::key(&cache, true).unwrap();
    let stored = cache.join("serve/key");
    assert_eq!(
        fs::metadata(&stored).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::set_permissions(&stored, fs::Permissions::from_mode(0o644)).unwrap();
    let error = crate::http::key(&cache, true).unwrap_err().to_string();
    assert!(
        error.contains(&format!("chmod 600 {}", stored.display())),
        "{error}"
    );
    assert!(!error.contains(&made));
    // An interactive start prints the key anyway, so it does not insist.
    assert_eq!(crate::http::key(&cache, false).unwrap(), made);
    fs::remove_dir_all(cache).unwrap();
}

#[test]
fn the_page_is_public_and_everything_else_is_missing() {
    let (_door, link) = local();
    let page = request(&link, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
    assert!(page.contains("Cache-Control: no-store"));
    assert!(page.ends_with(PAGE));
    assert!(!page.contains(key(&link)), "The key stays in the link");
    let mut picture = TcpStream::connect(address(&link)).unwrap();
    picture
        .write_all(b"GET /character.webp HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let mut answer = Vec::new();
    picture.read_to_end(&mut answer).unwrap();
    let (head, body) = answer.split_at(answer.len() - CHARACTER.len());
    let head = String::from_utf8_lossy(head);
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(head.contains("Content-Type: image/webp\r\n"), "{head}");
    assert_eq!(body, CHARACTER);
    assert!(CHARACTER.starts_with(b"RIFF") && &CHARACTER[8..12] == b"WEBP");
    assert!(PAGE.contains("'/character.webp'"));
    let mut icon = TcpStream::connect(address(&link)).unwrap();
    icon.write_all(b"GET /icon.png HTTP/1.1\r\n\r\n").unwrap();
    let mut answer = Vec::new();
    icon.read_to_end(&mut answer).unwrap();
    assert!(answer.starts_with(b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\n"));
    assert!(answer.ends_with(ICON) && ICON.starts_with(b"\x89PNG"));
    assert!(PAGE.contains(r#"<link rel="icon" href="/icon.png">"#));
    for other in [
        "GET /talk HTTP/1.1\r\n\r\n",
        "POST / HTTP/1.1\r\n\r\n",
        "GET /favicon.ico HTTP/1.1\r\n\r\n",
    ] {
        assert!(
            request(&link, other).starts_with("HTTP/1.1 404 "),
            "{other}"
        );
    }
    let unfinished = format!("GET / HTTP/1.1\r\nCookie: {}", "x".repeat(9000));
    api_refusal(&request(&link, &unfinished), 400, "invalid_request");
}

#[test]
fn the_network_talks_over_https_with_a_certificate_that_lasts() {
    let cache = cache();
    // Loopback stands in for the Wi-Fi address.
    let network = Ipv4Addr::LOCALHOST;
    let door = Door::bind(
        0,
        &cache,
        Some(network),
        echo(),
        None,
        false,
        false,
        Ink::default(),
    )
    .unwrap();
    let links = &door.links;
    let link = links.network.as_deref().unwrap();
    assert!(link.starts_with("https://127.0.0.1:"), "{link}");

    // A client that trusts only this certificate checks its address, dates and purpose.
    let stored = cache.join("serve/127.0.0.1/certificate.der");
    let certificate = fs::read(&stored).unwrap();
    let port = address(link).parse::<SocketAddr>().unwrap().port();
    let stream = client(&certificate, IpAddr::from(network).into(), port);
    let url = format!("wss://{}/v1/realtime?key={}", address(link), key(link));
    let mut socket = handshake(url, stream).unwrap();
    assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
    socket.send("hello".into()).unwrap();
    assert_eq!(socket.read().unwrap().to_text().unwrap(), "hello");
    drop(socket);

    // This computer still reaches the same door without encryption.
    assert_eq!(key(&links.here), key(link));
    assert!(request(&links.here, "GET / HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 200 "));

    // A later start presents the same certificate and key, so a browser's trust and a
    // saved link carry over.
    let later = Door::bind(
        0,
        &cache,
        Some(network),
        echo(),
        None,
        false,
        false,
        Ink::default(),
    )
    .unwrap();
    assert_eq!(fs::read(&stored).unwrap(), certificate);
    assert_eq!(key(&later.links.here), key(link));
    for secret in ["serve/127.0.0.1/key.der", "serve/key"] {
        let file = fs::metadata(cache.join(secret)).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::mode(&file.permissions());
        assert_eq!(mode & 0o077, 0, "Only the owner may read {secret}");
    }
    fs::write(cache.join("serve/key"), "not a key").unwrap();
    let damaged = Door::bind(
        0,
        &cache,
        Some(network),
        echo(),
        None,
        false,
        false,
        Ink::default(),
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
        crate::http::key(&cache, false)
    };
    let keys: Vec<_> = thread::scope(|scope| {
        let starts: Vec<_> = (0..8).map(|_| scope.spawn(start)).collect();
        starts
            .into_iter()
            .map(|start| start.join().unwrap().unwrap())
            .collect()
    });
    assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
    // Loading checks that the stored key belongs to the stored certificate.
    identity(&cache, address, None).unwrap();
    let other = rcgen::KeyPair::generate().unwrap();
    fs::write(cache.join("serve/127.0.0.1/key.der"), other.serialize_der()).unwrap();
    assert!(identity(&cache, address, None).is_err());
    fs::remove_dir_all(cache).unwrap();
}

/// A stand-in for the names service: `authority` certifies what each request asks for,
/// once the request is checked the way the service checks it. Counts the requests.
fn names_service(authority: rcgen::Issuer<'static, rcgen::KeyPair>) -> (String, Receiver<()>) {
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

/// A TLS client that trusts only `root` and asks for `name`.
#[test]
fn phones_reach_the_page_by_a_name_browsers_trust() {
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
        0,
        &cache,
        Some(network),
        echo(),
        Some(&service),
        false,
        false,
        Ink::default(),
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
    let fallback = links.fallback.as_deref().unwrap();
    assert_eq!(fallback, format!("https://127.0.0.1:{port}/#{}", key(link)));

    // A client that asks for the name gets the certificate for it, and talks.
    let stream = client(&root, name.clone().try_into().unwrap(), port);
    let url = format!("wss://{}/v1/realtime?key={}", address(link), key(link));
    let mut socket = handshake(url, stream).unwrap();
    assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
    drop(socket);
    // One that asks for the address gets Boubou's own certificate for it.
    let own = fs::read(cache.join("serve/127.0.0.1/certificate.der")).unwrap();
    let mut stream = client(&own, IpAddr::from(network).into(), port);
    stream.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
    let mut page = String::new();
    let _ = stream.read_to_string(&mut page);
    assert!(page.starts_with("HTTP/1.1 200 "), "{page}");

    // A later start uses the kept certificate without asking again, also when the service
    // is gone.
    let gone = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let gone = format!("http://{gone}/v1/certificate");
    let later = Door::bind(
        0,
        &cache,
        Some(network),
        echo(),
        Some(&gone),
        false,
        false,
        Ink::default(),
    )
    .unwrap();
    assert!(requests.try_recv().is_err());
    assert!(later.links.network.as_ref().unwrap().contains(&name));
    let kept = fs::metadata(cache.join("serve/name/key.der")).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&kept.permissions()) & 0o077,
        0
    );

    // Without a certificate, and the service gone, phones are sent to the address.
    fs::remove_file(cache.join("serve/name/certificate.json")).unwrap();
    let alone = Door::bind(
        0,
        &cache,
        Some(network),
        echo(),
        Some(&gone),
        false,
        false,
        Ink::default(),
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
    assert!(alone.links.fallback.is_none());
    fs::remove_dir_all(cache).unwrap();
}

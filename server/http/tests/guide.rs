use super::*;

#[test]
fn a_service_with_a_certified_name_also_reports_the_address_and_its_certificate() {
    let links = Links {
        here: "http://127.0.0.1:2682/#key".into(),
        guide: Guide {
            key: "key".into(),
            require_key: false,
            bare: None,
            voice: None,
            reads_aloud: true,
        },
        network: Some("https://name:2682/#key".into()),
        fallback: Some("https://192.168.1.20:2682/#key".into()),
        api_here: "http://127.0.0.1:2682/v1".into(),
        api_elsewhere: "https://name:2682/v1".into(),
    };
    let cache = Path::new("/cache");
    let ready = links.ready("kokoro:82m", Some(Ipv4Addr::new(192, 168, 1, 20)), cache);
    let expected = "Ready. Serving kokoro:82m at http://127.0.0.1:2682/v1 and https://name:2682/v1 or https://192.168.1.20:2682/v1, with the certificate for the address in /cache/serve/192.168.1.20/certificate.der. Apps read the API key from /cache/serve/key.";
    assert_eq!(ready, expected);
}

#[test]
fn the_guide_sets_the_phone_apart_from_what_a_robot_types() {
    let links = Links {
        here: "http://127.0.0.1:2682/#key".into(),
        guide: Guide {
            key: "key".into(),
            require_key: false,
            bare: Some((Ipv4Addr::new(192, 168, 1, 20), 2682)),
            voice: Some("serena".into()),
            reads_aloud: true,
        },
        network: Some("https://name:2682/#key".into()),
        fallback: Some("https://192.168.1.20:2682/#key".into()),
        api_here: "http://127.0.0.1:2682/v1".into(),
        api_elsewhere: "https://name:2682/v1".into(),
    };
    // In a log: the same sections, without escape codes or a code to scan.
    let plain = links.guide(&Ink::default(), 80, &[]).join("\n");
    assert!(!plain.contains('\x1b'));
    let at = |title: &str| plain.find(&format!("\n  {title}\n")).expect(title);
    let order = ["Phone", "Realtime", APP_HERE, APP_ELSEWHERE, HERE];
    assert!(order.map(at).is_sorted(), "{plain}");
    assert!(plain.contains("\n     Address   192.168.1.20\n     Port      2682\n"));
    assert!(plain.contains("API key   leave blank or enter DUMMY"));
    assert!(plain.contains("prefer WSS"));
    assert!(plain.contains("others on the network may hear"));
    assert!(plain.contains(approval::CHOICES));
    assert!(plain.contains("LAN WSS   wss://name:2682/v1/realtime\n"));
    assert!(plain.contains("wss://name:2682/v1/realtime?key=key\n"));
    // An app on this computer gets every value its voice settings ask for, and no question.
    let app = "\n     API URL   http://127.0.0.1:2682/v1\n     Model     boubou\n     Voice     serena\n     API key   leave blank or enter unused\n";
    assert!(plain.contains(app), "{plain}");
    // A web app, or one on another device, gets the address by name and the key.
    let elsewhere = "\n     API URL   https://name:2682/v1\n     API key   key\n";
    assert!(plain.contains(elsewhere), "{plain}");

    // On a terminal the code sits under Phone, and the two values to type stand out.
    let ink = Ink {
        bold: "<b>",
        accent: "<accent>".into(),
        ..Ink::default()
    };
    let styled = links.guide(&ink, 80, &["<code>".into()]).join("\n");
    assert!(at("Phone") < styled.find("\n\n  <code>\n\n").unwrap());
    assert!(styled.contains("Address   <b><accent>192.168.1.20\n"));
    assert!(styled.contains("Port      <b><accent>2682\n"));

    // A model without an API for robots offers them nothing.
    let page = Links {
        guide: Guide {
            bare: None,
            voice: None,
            ..links.guide
        },
        ..links
    };
    let offered = page.guide(&ink, 80, &[]).concat();
    // Without speech, no app is told to set up a voice that would read nothing aloud.
    let talk_only = Links {
        guide: Guide {
            voice: Some("serena".into()),
            reads_aloud: false,
            ..page.guide
        },
        ..page
    };
    let only = talk_only.guide(&ink, 80, &[]).concat();
    assert!(only.contains("Local WS") && only.contains("API key"));
    assert!(only.contains("   Model     ") && !only.contains("   Voice     "));
    assert!(!only.contains(APP_HERE) && !only.contains(APP_ELSEWHERE));
    assert!(!offered.contains("Realtime") && !offered.contains(APP_HERE));
    assert!(!offered.contains(APP_ELSEWHERE));
}

#[test]
fn the_guide_keeps_api_keys_off_plaintext_links_and_respects_require_key() {
    let cache = cache();
    let lan = Some(Ipv4Addr::LOCALHOST);
    for (network, require_key) in [(None, true), (lan, true), (None, false), (lan, false)] {
        let _door = Door::bind(
            0,
            &cache,
            network,
            echo(),
            None,
            require_key,
            false,
            Ink::default(),
        )
        .unwrap();
        let links = &_door.links;
        let guide = links.guide(&Ink::default(), 80, &[]).join("\n");
        let key = key(&links.here);
        assert!(guide.contains(&format!("API key   {key}")));
        assert!(guide.contains("Bearer"));
        if require_key {
            for hint in [
                "leave blank",
                "unused",
                "DUMMY",
                approval::CHOICES,
                GUIDE,
                APPS,
            ] {
                assert!(!guide.contains(hint), "{hint}");
            }
        }
        let host = address(&links.here);
        assert!(guide.contains(&format!("API URL   http://{host}/v1")));
        assert_eq!(
            guide.contains(&format!("https://{host}/v1")),
            network.is_some()
        );
        assert_eq!(guide.contains("self-signed certificate"), network.is_some());
        for url in guide.split_whitespace().filter(|url| url.contains("?key=")) {
            assert!(url.starts_with("wss://"));
        }
        assert!(guide.contains(&format!("Local WS  ws://{host}/v1/realtime\n")));
        assert!(guide.contains("realtime and openai-insecure-api-key.<key>"));
        if let Some(address) = network {
            let url = format!("wss://{host}/v1/realtime?key={key}");
            assert!(guide.contains(&url));
            let cert = fs::read(cache.join("serve/127.0.0.1/certificate.der")).unwrap();
            let port = host.parse::<SocketAddr>().unwrap().port();
            let tls = client(&cert, IpAddr::from(address).into(), port);
            let mut socket = handshake(url, tls).unwrap();
            assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
        } else {
            assert!(!guide.contains("?key="));
            let mut socket = realtime(&links.here, "", Some(key), None).unwrap();
            assert_eq!(socket.read().unwrap().to_text().unwrap(), "created");
        }
    }
    fs::remove_dir_all(cache).unwrap();
}

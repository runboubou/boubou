use super::*;

#[test]
fn repeated_or_unsupported_stage_selectors_are_refused_before_loading() {
    let refused = |fields: &str, key: &str| {
        let mailbox = Mailbox::new();
        let mut game = Game::at(mailbox.0.clone(), MailboxKind::Fixed).unwrap();
        let greeting = v2(hello("k3h9x0qa")).to_string();
        let line = format!("{{{fields},{}\n", &greeting[1..]);
        let now = Instant::now();
        game.link.read(&line, now);
        let mail: Value = serde_json::from_str(&game.link.file(now)).unwrap();
        assert_eq!(mail[0]["error"]["code"], "invalid_request", "{mail}");
        assert_eq!(mail[0]["error"]["field"], key);
        assert!(game.selection().is_none());
    };
    refused(r#""stt":"other","stt":"whisper-base""#, "stt");
    refused(r#""llm":"requested","llm":null"#, "llm");
    refused(r#""top_p":0.2,"top_p":0.5"#, "top_p");
    refused(
        r#""context_budget":{},"context_budget":{}"#,
        "context_budget",
    );
    refused(
        r#""stt":"whisper-base","stt_backend":"other","stt\u005fbackend":"whisper.cpp""#,
        "stt_backend",
    );

    // A host with fixed models must not substitute its default for any stage.
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    for key in STAGES {
        refused(&format!(r#""{key}":"requested""#), key);
    }
}

fn budget_hello(epoch: &str, budget: Value) -> Value {
    let mut hello = v2(hello(epoch));
    hello["context_budget"] = budget;
    hello
}

#[test]
fn each_epoch_gets_its_own_context_budget_or_the_range() {
    let mailbox = Mailbox::new();
    let mut host = Scripted {
        maximum: Some(32768),
        ..Scripted::default()
    };
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    for (epoch, asked, total) in [
        ("k3h9x0q1", Some(json!({"total_tokens": 33002})), None),
        (
            "k3h9x0q2",
            Some(json!({"total_tokens": 32768})),
            Some(32768),
        ),
        ("k3h9x0q3", Some(json!({"total_tokens": 2000})), Some(2000)),
        ("k3h9x0q4", Some(json!({})), Some(8192)),
        ("k3h9x0q5", None, None),
    ] {
        mailbox.app(&[match &asked {
            Some(asked) => budget_hello(epoch, asked.clone()),
            None => v2(hello(epoch)),
        }]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["e"] == epoch && m["error"]["code"] != "not_ready"
        });
        let settings = &host.sent.last().unwrap()["session"];
        assert_eq!(settings.get("context_budget"), asked.as_ref());
        let refused = asked.is_some() && total.is_none();
        if refused {
            let error = &welcome["error"];
            assert_eq!(
                *error,
                json!({"code": "unsupported_setting", "fix": error["fix"],
                    "field": "context_budget.total_tokens", "minimum": 257, "maximum": 32768})
            );
            Message::parse_for(&welcome.to_string(), 2).unwrap();
        } else {
            let confirmed =
                total.map(|total| json!({"total_tokens": total, "maximum_tokens": 32768}));
            assert_eq!(welcome.get("context_budget"), confirmed.as_ref());
        }
        mailbox.app(&[
            v2(status(epoch, 2, welcome["s"].as_u64().unwrap())),
            first_turn(epoch),
        ]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["e"] == epoch
                && if refused {
                    m["t"] == "status" && m["ack"] == 3
                } else {
                    m["t"] == "say" && m["final"] == true
                }
        });
        assert_eq!(game.linked(), !refused);
    }
    // The refused epoch gave the runner back.
    assert_eq!(host.restarts, [true, false, true, true, true, true]);
}

#[test]
fn a_bad_context_budget_is_refused_once_even_after_not_ready() {
    for budget in [
        json!({"total_tokens": 0}),
        json!({"total_tokens": -1}),
        json!({"total_tokens": 1.5}),
        json!({"total_tokens": "4000"}),
        json!({"total_tokens": null}),
        json!({"total_tokens": 256}),
        json!(null),
        json!(4000),
    ] {
        for late in [false, true] {
            let mailbox = Mailbox::new();
            let mut host = Scripted {
                loading: late,
                maximum: Some(32768),
                ..Scripted::default()
            };
            let ready = if late {
                Ready::waiting()
            } else {
                Ready::windows(false)
            };
            let mut game = Game::new(vec![mailbox.0.clone()], ready).unwrap();
            mailbox.app(&[budget_hello("k3h9x0qa", budget.clone())]);
            if late {
                let wait = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
                assert_eq!(wait["error"]["code"], "not_ready");
                mailbox.app(&[v2(status("k3h9x0qa", 2, 1))]);
                host.loading = false;
                game.activate(Ready::windows(false));
            }
            let refused = until(&mut game, &mut host, &mailbox, |m| {
                m["error"]["code"] == "unsupported_setting"
            });
            assert_eq!(refused["error"]["minimum"], 257);
            assert_eq!(host.sent[0]["session"]["context_budget"], budget);
            // Only heartbeats follow, whatever becomes ready later.
            mailbox.app(&[v2(status("k3h9x0qa", 3, refused["s"].as_u64().unwrap()))]);
            game.activate(Ready::windows(false));
            game.offer_voice(|_| true);
            until(&mut game, &mut host, &mailbox, |m| m["ack"] == 3);
            for _ in 0..3 {
                game.tick_with(&mut host, false).unwrap();
            }
            assert!(mailbox.host().iter().all(|m| m["t"] == "status"));
            assert!(!game.linked() && !game.configuring());
            assert_eq!(
                (host.sent.len(), &host.restarts[..]),
                (1, &[true, false][..])
            );
        }
    }
}

#[test]
fn an_older_runner_that_echoes_a_context_budget_confirms_nothing() {
    let mailbox = Mailbox::new();
    let mut host = Scripted::default();
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    mailbox.app(&[budget_hello("k3h9x0qa", json!({"total_tokens": 4000}))]);
    let welcome = until(&mut game, &mut host, &mailbox, |m| m["text"] == true);
    assert!(welcome.get("context_budget").is_none());
    mailbox.app(&[
        v2(status("k3h9x0qa", 2, welcome["s"].as_u64().unwrap())),
        first_turn("k3h9x0qa"),
    ]);
    let say = until(&mut game, &mut host, &mailbox, |m| m["final"] == true);
    assert_eq!(say["text"], "Hello.");
}

#[test]
fn a_desktop_game_can_ask_again_after_its_context_budget_is_refused() {
    let mailbox = Mailbox::new();
    let mut group = desktop::DesktopGroup::new(vec![mailbox.0.clone()], |_| true);
    let mut host = Scripted {
        maximum: Some(8192),
        ..Scripted::default()
    };
    let mut answer = |epoch: &str, total: u64| {
        mailbox.app(&[budget_hello(epoch, json!({"total_tokens": total}))]);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut s = 1;
        let welcome = loop {
            group_tick(&mut group, &mut host, false).unwrap();
            let mail = mailbox.host();
            if let Some(found) = mail.iter().find(|m| {
                m["t"] == "welcome" && m["e"] == epoch && m["error"]["code"] != "not_ready"
            }) {
                break found.clone();
            }
            assert!(Instant::now() < deadline, "{mail:?}");
            s += 1;
            mailbox.app(&[v2(status(epoch, s, 0))]);
            std::thread::sleep(Duration::from_millis(5));
        };
        for _ in 0..3 {
            group_tick(&mut group, &mut host, false).unwrap();
        }
        (welcome, group.selected_lease().is_some())
    };
    let (refused, leased) = answer("k3h9x0qa", 33002);
    assert_eq!(refused["error"]["maximum"], 8192);
    assert!(!leased);
    let (welcome, leased) = answer("k3h9x0qb", 8192);
    assert_eq!(welcome["context_budget"]["total_tokens"], 8192);
    assert!(leased);
}

#[test]
fn each_epoch_gets_its_own_reply_limit_or_the_range() {
    let mailbox = Mailbox::new();
    let mut host = Scripted {
        maximum: Some(32768),
        ..Scripted::default()
    };
    let mut game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
    for (epoch, limit, budget, most) in [
        ("k3h9x0q1", Some(60), None, None),
        ("k3h9x0q2", Some(8192), None, Some(8191)),
        ("k3h9x0q3", Some(2000), None, None),
        ("k3h9x0q4", None, None, None),
        ("k3h9x0q5", Some(2000), Some(2000), Some(1999)),
        ("k3h9x0q6", Some(8192), Some(10_000), None),
    ] {
        let mut greeting = v2(hello(epoch));
        if let Some(limit) = limit {
            greeting["max_output_tokens"] = json!(limit);
        }
        if let Some(total) = budget {
            greeting["context_budget"] = json!({"total_tokens": total});
        }
        mailbox.app(&[greeting]);
        let welcome = until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "welcome" && m["e"] == epoch && m["error"]["code"] != "not_ready"
        });
        let asked = limit.map(|limit| json!(limit));
        let settings = &host.sent.last().unwrap()["session"];
        assert_eq!(settings.get("max_output_tokens"), asked.as_ref());
        Message::parse_for(&welcome.to_string(), 2).unwrap();
        if let Some(most) = most {
            let error = &welcome["error"];
            assert_eq!(
                *error,
                json!({"code": "unsupported_setting", "fix": error["fix"],
                    "field": "max_output_tokens", "minimum": 1, "maximum": most})
            );
            let fix = error["fix"].as_str().unwrap();
            assert!(fix.contains(&format!("max_output_tokens of 1 to {most} tokens")));
            assert!(welcome.get("max_output_tokens").is_none());
        } else {
            assert_eq!(welcome.get("max_output_tokens"), asked.as_ref());
        }
        mailbox.app(&[
            v2(status(epoch, 2, welcome["s"].as_u64().unwrap())),
            first_turn(epoch),
        ]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["e"] == epoch
                && if most.is_some() {
                    m["t"] == "status" && m["ack"] == 3
                } else {
                    m["t"] == "say" && m["final"] == true
                }
        });
        assert_eq!(game.linked(), most.is_none());
    }
}

fn timeout_hello(epoch: &str) -> Value {
    let mut hello = v2(hello(epoch));
    hello["ask_timeout"] = json!(true);
    hello
}

#[test]
fn each_epoch_learns_from_its_own_runner_whether_it_can_set_an_ask_timeout() {
    for late in [false, true] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = if late {
            waiting(&mailbox)
        } else {
            let game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
            (game, Scripted::default())
        };
        for (epoch, asked, patient) in [
            ("k3h9x0q1", true, true),
            ("k3h9x0q2", false, true),
            ("k3h9x0q3", true, false),
            ("k3h9x0q4", true, true),
        ] {
            host.patient = patient;
            mailbox.app(&[if asked {
                timeout_hello(epoch)
            } else {
                v2(hello(epoch))
            }]);
            if host.loading {
                let wait = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
                assert_eq!(wait["error"]["code"], "not_ready");
                assert!(wait.get("ask_timeout").is_none());
                mailbox.app(&[v2(status(epoch, 2, 1))]);
                host.loading = false;
                game.activate(Ready::windows(false));
            }
            let welcome = until(&mut game, &mut host, &mailbox, |m| {
                m["e"] == epoch && m["text"] == true
            });
            let confirmed = asked && patient;
            assert_eq!(welcome.get("ask_timeout").is_some(), confirmed, "{epoch}");
            let request = |s: u64, timeout: Option<u64>| {
                let mut ask = json!({"v": 2, "e": epoch, "s": s, "t": "ask", "id": s.to_string(),
                    "instructions": "Count.", "input": "Two."});
                if let Some(timeout) = timeout {
                    ask["timeout_ms"] = json!(timeout);
                }
                ask
            };
            mailbox.app(&[
                v2(status(epoch, 3, welcome["s"].as_u64().unwrap())),
                request(4, Some(60_000)),
            ]);
            until(&mut game, &mut host, &mailbox, |m| {
                m["e"] == epoch && m["t"] == "status" && m["ack"] == 4
            });
            // Without the confirmation the host drops the request, as an older one does.
            mailbox.app(&[request(5, None)]);
            until(&mut game, &mut host, &mailbox, |m| m["id"] == "5");
            let answers: Vec<_> = (mailbox.host().iter())
                .filter(|m| m["t"] == "answer")
                .map(|m| (m["id"].clone(), m["status"].clone()))
                .collect();
            let done = |id: &str| (json!(id), json!("done"));
            if confirmed {
                assert_eq!(answers, [done("4"), done("5")]);
            } else {
                assert_eq!(answers, [done("5")]);
            }
        }
        assert!(!json!(host.sent).to_string().contains("timeout"));
    }
}

#[test]
fn each_epoch_learns_from_its_own_runner_whether_it_changes_the_prompt() {
    for (flag, late) in [
        ("exact_instructions", false),
        ("exact_instructions", true),
        ("app_reply_length", false),
        ("app_reply_length", true),
    ] {
        let mailbox = Mailbox::new();
        let (mut game, mut host) = if late {
            waiting(&mailbox)
        } else {
            let game = Game::new(vec![mailbox.0.clone()], Ready::windows(false)).unwrap();
            (game, Scripted::default())
        };
        for (epoch, asked, confirms) in [
            ("k3h9x0q1", true, true),
            ("k3h9x0q2", false, true),
            ("k3h9x0q3", true, false),
            ("k3h9x0q4", true, true),
        ] {
            host.prompts = confirms;
            host.sent.clear();
            let mut greeting = v2(hello(epoch));
            if asked {
                greeting[flag] = json!(true);
            }
            mailbox.app(&[greeting]);
            if host.loading {
                let wait = until(&mut game, &mut host, &mailbox, |m| m["t"] == "welcome");
                assert_eq!(wait["error"]["code"], "not_ready");
                assert!(wait.get(flag).is_none());
                mailbox.app(&[v2(status(epoch, 2, 1))]);
                host.loading = false;
                game.activate(Ready::windows(false));
            }
            let welcome = until(&mut game, &mut host, &mailbox, |m| {
                m["e"] == epoch && m["text"] == true
            });
            let expected = |yes: bool| yes.then_some(json!(true));
            assert_eq!(host.sent[0]["session"].get(flag).cloned(), expected(asked));
            assert_eq!(
                welcome.get(flag).cloned(),
                expected(asked && confirms),
                "{flag} {epoch}"
            );
            let instructions = "  Réponds en français, texte brut.\n";
            mailbox.app(&[
                v2(status(epoch, 3, welcome["s"].as_u64().unwrap())),
                json!({"v": 2, "e": epoch, "s": 4, "t": "ask", "id": "a",
                    "instructions": instructions, "input": "Two."}),
            ]);
            until(&mut game, &mut host, &mailbox, |m| m["id"] == "a");
            let ask = &host.sent.last().unwrap()["response"];
            assert_eq!(ask["instructions"], instructions);
            assert!(ask.get(flag).is_none());
        }
    }
}

#[test]
fn a_desktop_app_that_joins_later_can_set_an_ask_timeout() {
    let (a, b) = (Mailbox::new(), Mailbox::new());
    // The program of the first app still runs, so its runner stays loaded.
    let mut group = desktop::DesktopGroup::new(vec![a.0.clone(), b.0.clone()], |_| true);
    let mut host = Scripted {
        patient: true,
        ..Scripted::default()
    };
    let mut s = 1;
    let mut welcomed = |mailbox: &Mailbox, epoch: &str, hello: Value, expire: bool| {
        if expire {
            // The first app's last status may be left unread until its welcome is recorded. Read
            // later, it would make the silent app live again.
            shared_folder::written(&mut group);
            group_tick(&mut group, &mut host, false).unwrap();
        }
        mailbox.app(&[hello]);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut leave = expire;
        loop {
            group_tick(&mut group, &mut host, leave).unwrap();
            leave = false;
            let mail = mailbox.host();
            if let Some(found) = mail.iter().find(|m| m["text"] == true) {
                assert_eq!(found["e"], epoch);
                return found.clone();
            }
            for early in mail.iter().filter(|m| m["t"] == "welcome") {
                assert!(early.get("ask_timeout").is_none(), "{early}");
            }
            assert!(Instant::now() < deadline, "{mail:?}");
            s += 1;
            mailbox.app(&[v2(status(epoch, s, 0))]);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let first = welcomed(&a, "k3h9x0qa", v2(hello("k3h9x0qa")), false);
    assert!(first.get("ask_timeout").is_none());
    let second = welcomed(&b, "m4j0y1rb", timeout_hello("m4j0y1rb"), true);
    assert_eq!(second["ask_timeout"]["maximum_ms"], 2_147_483_647);
}

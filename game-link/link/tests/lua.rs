//! Drive the shipped Lua client against the Rust desktop adapter using actual
//! single-writer files. Each command returns the callbacks consumed by Lua.
use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdout, Stdio},
};

struct Lua {
    child: Child,
    stdout: BufReader<ChildStdout>,
    game: Game,
    _folder: Folder,
    sample: desktop::key::Sample,
}

impl Drop for Lua {
    fn drop(&mut self) {
        self.child.stdin.take();
        let _ = self.child.wait();
    }
}

impl Lua {
    fn bind(mode: &str) -> Self {
        let folder = Folder::new();
        let mut child = std::process::Command::new("lua5.1")
            .arg("lua/tests/host.lua")
            .arg(&folder.0)
            .args([GAME, mode])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let game = Game::at(
            folder.0.clone(),
            MailboxKind::Mod {
                id: GAME.into(),
                log: None,
            },
        )
        .unwrap();
        let mut sample = desktop::key::Sample::now().unwrap();
        let ago = Duration::from_millis(900);
        sample.before -= ago;
        sample.after -= ago;
        sample.wall -= ago;
        let mut lua = Self {
            child,
            stdout,
            game,
            _folder: folder,
            sample,
        };
        lua.tick(0);
        assert_eq!(lua.app()["config"]["game"], GAME);
        lua.game.wait().unwrap();
        let host = read(&lua.game)["host"].clone();
        assert_eq!(lua.tick(30)["state"]["ready"], false);
        let echoed = lua.app();
        assert_eq!(echoed["host"], host);
        assert!(echoed.get("config").is_none());
        lua.game.wait().unwrap();
        lua
    }

    fn open(mode: &str) -> (Self, Player) {
        let mut lua = Self::bind(mode);
        let mut player = Player::new(lua.game.selection().unwrap());
        lua.game.activate(|_| true);
        lua.host(&mut player);
        let state = lua.tick(70);
        assert_eq!(state["state"]["ready"], true, "{state}");
        if matches!(mode, "all" | "stt") {
            lua.host(&mut player);
            assert!(lua.tick(120)["state"]["grant"].is_string());
            lua.host(&mut player);
            assert_eq!(lua.tick(160)["state"]["armed"], true);
            assert!(lua.game.binding.as_mut().unwrap().voice.arm_at(lua.sample));
        }
        (lua, player)
    }

    fn command(&mut self, cmd: &str) -> Value {
        writeln!(self.child.stdin.as_mut().unwrap(), "{cmd}").unwrap();
        let mut reply = String::new();
        assert_ne!(self.stdout.read_line(&mut reply).unwrap(), 0, "{cmd}");
        let result: Value = serde_json::from_str(&reply).unwrap();
        assert!(result.get("error").is_none(), "{cmd}: {result}");
        result
    }

    fn tick(&mut self, ms: u64) -> Value {
        self.command(&format!(
            "tick {}",
            self.sample.wall.as_millis() as u64 + ms
        ))
    }

    fn host(&mut self, player: &mut Player) -> Value {
        self.game.tick_with(player, false).unwrap();
        read(&self.game)
    }

    fn app(&self) -> Value {
        let bytes = fs::read(self.game.folder.join("to_boubou.txt")).unwrap();
        assert!(bytes.is_ascii() && bytes.len() <= APP_BYTES && bytes.ends_with(b"\n"));
        serde_json::from_slice(&bytes).unwrap()
    }
}

#[test]
#[ignore = "requires Lua 5.1"]
fn file_setup_never_becomes_play_and_leave_ends_a_binding() {
    let mut lua = Lua::bind("prepare");
    assert!(!lua.game.eligible());
    lua.command("pause");
    for (ms, phase, status) in [
        (350, Waiting::Consent, "awaiting_approval"),
        (800, Waiting::FilesReady, "files_ready"),
    ] {
        lua.game.waiting = phase;
        lua.game.wait().unwrap();
        read(&lua.game);
        let state = &lua.tick(ms)["state"];
        assert_eq!(state["status"], status);
        assert_eq!(state["ready"], false);
    }
    lua.command("resume");
    lua.game.wait().unwrap();
    assert!(!lua.game.eligible());
    lua.command("leave");
    lua.game.wait().unwrap();
    assert!(lua.game.binding.is_none());
}

#[test]
#[ignore = "requires Lua 5.1"]
fn real_lua_consumes_the_unicode_terminal_once_and_reopens_after_host_loss() {
    let (mut lua, mut player) = Lua::open("llm");
    lua.command("ask Where? 你好 😀");
    let app = lua.app();
    assert_eq!(app["records"][0]["response"]["user_text"], "Where? 你好 😀");
    assert_eq!(lua.host(&mut player)["through"], 1);
    let (count, Work::Count(prompt)) = player.job() else {
        panic!()
    };
    assert_eq!(prompt.messages[0]["content"], "Where? 你好 😀");
    count.send(ResultPart::Count(Some(10)));
    lua.host(&mut player);
    let (generate, Work::Generate(_)) = player.job() else {
        panic!()
    };
    let text = "🛶".repeat(9000);
    generate.send(ResultPart::Text(text.clone()));
    generate.send(ResultPart::Finished(Decoded::Stop));
    let host = lua.host(&mut player);
    assert_eq!(record(&host, 1, "done")["text"], text);
    let reply = lua.tick(240);
    assert_eq!(reply["events"][0]["type"], "input");
    assert_eq!(reply["events"][1]["text"], text);
    assert_eq!(reply["events"][1]["completed"], true);
    assert_eq!(lua.app()["through"], 2);
    assert_eq!(lua.host(&mut player)["records"], json!([]));
    assert_eq!(lua.tick(380)["events"], json!([]));
    lua.command("ask Replacement");
    let previous = lua.app();
    lua.game.reset();
    assert_eq!(read(&lua.game)["state"]["status"], "reset");
    assert_eq!(lua.tick(500)["events"][0]["type"], "lost");
    assert_ne!(lua.app()["load"], previous["load"]);
    assert_eq!(lua.app()["records"], json!([]));
}

#[test]
#[ignore = "requires Lua 5.1"]
fn lua_keeps_a_verified_proposal_without_claiming_speech_succeeded() {
    let (mut lua, mut player) = Lua::open("all");
    lua.command("tool Check.");
    lua.host(&mut player);
    let (count, Work::Count(_)) = player.job() else {
        panic!()
    };
    count.send(ResultPart::Count(Some(12)));
    lua.host(&mut player);
    let (g, Work::Generate(_)) = player.job() else {
        panic!()
    };
    g.send(ResultPart::Text("Checking now. One moment.".into()));
    lua.host(&mut player);
    let (voice, Work::Speak(..)) = player.job() else {
        panic!()
    };
    voice.send(ResultPart::Failed);
    lua.host(&mut player);
    g.send(ResultPart::Finished(Decoded::Calls(vec![(
        "look".into(),
        json!({}),
    )])));
    lua.host(&mut player);
    let app = lua.tick(260);
    let event = &app["events"][1];
    assert_eq!(event["status"], "failed");
    assert_eq!(event["field"], "tts");
    assert_eq!(event["completed"], false);
    assert_eq!(event["calls"][0]["name"], "look");
    assert_eq!(lua.tick(400)["events"], json!([]));
}

#[test]
#[ignore = "requires Lua 5.1"]
fn supplied_line_uses_the_open_position_and_stop_preserves_the_correction() {
    let (mut lua, mut player) = Lua::open("tts");
    let position = read(&lua.game)["state"]["position"].clone();
    lua.command("say Welcome home.");
    let app = lua.app();
    assert_eq!(app["records"][0]["response"]["after"], position);
    assert!(app["state"].get("key").is_none());
    lua.host(&mut player);
    let (job, Work::Speak(_, _, line)) = player.job() else {
        panic!()
    };
    assert_eq!(line, "Welcome home.");
    job.send(ResultPart::Pcm(vec![1; 24000]));
    job.send(ResultPart::Spoken);
    lua.host(&mut player);
    assert_eq!(lua.tick(220)["events"][0]["status"], "completed");
    lua.command("stop");
    player.heard = 12000;
    assert_eq!(lua.host(&mut player)["cut"], 1);
    let report = lua.tick(340);
    assert_eq!(report["events"][0]["type"], "playback");
    assert_eq!(report["events"][0]["samples"], 12000);
    assert_eq!(report["events"][0]["status"], "interrupted");
}

#[test]
#[ignore = "requires Lua 5.1"]
fn late_playback_cannot_answer_a_newly_recorded_question() {
    for (before, separate) in [(false, true), (true, false), (false, false)] {
        let (mut lua, mut player) = Lua::open("all");
        lua.command("announce Inventory full.");
        lua.host(&mut player);
        let (voice, Work::Speak(..)) = player.job() else {
            panic!()
        };
        voice.send(ResultPart::Pcm(vec![1; 24000]));
        voice.send(ResultPart::Spoken);
        lua.host(&mut player);
        assert_eq!(lua.tick(230)["events"][0]["completed"], true);

        lua.command("follow Try again.");
        lua.command("record Where?");
        if before {
            player.reports.push(player.items.pop_front().unwrap());
        }
        lua.host(&mut player);
        let (count, Work::Count(_)) = player.job() else {
            panic!()
        };
        count.send(ResultPart::Count(Some(10)));
        let mut host = lua.host(&mut player);
        if separate {
            assert_eq!(lua.tick(380)["events"][0]["type"], "recorded");
        }
        if !before {
            player.reports.push(player.items.pop_front().unwrap());
            host = lua.host(&mut player);
        }
        let playback = record(&host, 1, "playback");
        assert!(playback.get("position").is_none());
        let reply = lua.tick(500);
        let events = &reply["events"];
        let play = usize::from(!before && !separate);
        assert_eq!(events[play]["type"], "playback");
        assert_eq!(
            events[play + 1],
            json!({"type":"follow","sent":false,"error":"no_position"})
        );
        if !separate {
            assert_eq!(events[if before { 2 } else { 0 }]["type"], "recorded");
        }
        let app = lua.app();
        assert_eq!(app["through"], 3);
        assert_eq!(app["records"], json!([]));
        assert_eq!(lua.tick(620)["events"], json!([]));

        lua.command("reply");
        lua.host(&mut player);
        let (count, Work::Count(_)) = player.job() else {
            panic!()
        };
        count.send(ResultPart::Count(Some(10)));
        lua.host(&mut player);
        let (generate, Work::Generate(prompt)) = player.job() else {
            panic!()
        };
        assert_eq!(
            prompt.messages,
            vec![json!({"role":"user","content":"Where?"})]
        );
        generate.send(ResultPart::Text("Here.".into()));
        generate.send(ResultPart::Finished(Decoded::Stop));
        lua.host(&mut player);
        let answer = lua.tick(790);
        assert_eq!(answer["events"][0]["completed"], true);
        assert_eq!(answer["events"][0]["text"], "Here.");
    }
}

#[test]
#[ignore = "requires Lua 5.1"]
fn held_speech_is_standalone_until_the_app_returns_an_eligible_source() {
    for (mode, pause) in [("stt", false), ("all", false), ("stt", true)] {
        let (mut lua, mut player) = Lua::open(mode);
        lua.tick(210);
        lua.command(&format!("down {}", lua.sample.wall.as_millis() + 240));
        assert_eq!(lua.app()["records"][0]["type"], "press");
        lua.host(&mut player);
        let at = lua.sample.before + Duration::from_millis(225);
        lua.game
            .claim_talk_key(Some(at - Duration::from_millis(4)), at, None)
            .unwrap();
        assert!(lua.game.accept_press(&mut player).unwrap());
        lua.game.mic_opening();
        let opening = read(&lua.game);
        assert_eq!(opening["state"]["mic"]["status"], "preparing");
        if pause {
            lua.command("pause");
            lua.command("resume");
            assert_eq!(lua.app()["state"]["paused"], false);
            let mail = lua.host(&mut player);
            assert_ne!(mail["state"]["grant"], opening["state"]["grant"]);
            assert_eq!(record(&mail, 1, "done")["status"], "cancelled");
            lua.game.capture_limit();
            lua.game.commit(player.session(), vec![3; 16000]).unwrap();
            assert!(player.jobs.next().is_none());
            assert_eq!(lua.tick(300)["events"][0]["status"], "cancelled");
            assert_eq!(lua.app()["through"], 1);
            continue;
        }
        if mode == "stt" {
            lua.game.capture_limit();
            lua.host(&mut player);
            assert_eq!(
                lua.tick(275)["events"],
                json!([{"type":"capture_limit","request":1}])
            );
            assert_eq!(lua.tick(280)["events"], json!([]));
        }
        lua.command("up");
        lua.game.commit(player.session(), vec![3; 16000]).unwrap();
        let (job, Work::Recognize(..)) = player.job() else {
            panic!()
        };
        job.send(ResultPart::Transcript("Hello.".into(), Some("en".into())));
        let host = lua.host(&mut player);
        assert_eq!(record(&host, 1, "transcript")["text"], "Hello.");
        let app = lua.tick(300);
        assert_eq!(app["events"][0]["text"], "Hello.");
        assert_eq!(app["events"][0]["language"], "en");
        assert_eq!(lua.app()["through"], if mode == "stt" { 2 } else { 1 });
        assert!(player.jobs.next().is_none());
        if mode == "stt" {
            assert_eq!(lua.app()["records"], json!([]));
        } else {
            assert_eq!(lua.app()["records"][0]["source"], 1);
            lua.host(&mut player);
            assert!(matches!(player.job().1, Work::Count(_)));
        }
    }
}

#[test]
#[ignore = "requires Lua 5.1"]
fn queued_questions_keep_both_replies_and_the_first_caption() {
    let (mut lua, mut player) = Lua::open("queue");
    lua.command("ask First?");
    lua.host(&mut player);
    lua.command("ask Second?");
    lua.host(&mut player);
    for words in ["One.", "Two."] {
        let (count, Work::Count(prompt)) = player.job() else {
            panic!()
        };
        assert!(!count.cancelled());
        if words == "Two." {
            assert_eq!(prompt.messages[1]["content"], "One.");
            assert_eq!(prompt.messages[2]["content"], "Second?");
        }
        count.send(ResultPart::Count(Some(10)));
        lua.host(&mut player);
        let (answer, Work::Generate(_)) = player.job() else {
            panic!()
        };
        answer.send(ResultPart::Text(words.into()));
        lua.host(&mut player);
        if words == "One." {
            assert_eq!(lua.tick(220)["state"]["caption"]["text"], words);
        }
        answer.send(ResultPart::Finished(Decoded::Stop));
        lua.host(&mut player);
    }
    let result = lua.tick(390);
    assert_eq!(result["events"][0]["text"], "One.");
    assert_eq!(result["events"][2]["text"], "Two.");
}

#[test]
#[ignore = "requires Lua 5.1"]
fn two_stops_between_reads_keep_only_the_new_question_actionable() {
    let (mut lua, mut player) = Lua::open("llm");
    lua.command("ask First?");
    lua.host(&mut player);
    let (first, Work::Count(_)) = player.job() else {
        panic!()
    };
    lua.command("stop");
    lua.command("ask Second?");
    lua.command("stop");
    lua.command("ask Third?");
    let app = lua.app();
    assert_eq!(app["cut"], 2);
    assert_eq!(app["records"].as_array().unwrap().len(), 3);
    let mail = lua.host(&mut player);
    assert_eq!(mail["cut"], 2);
    assert_eq!(mail["through"], 3);
    assert!(first.cancelled());
    for seq in 1..=2 {
        assert_eq!(record(&mail, seq, "done")["status"], "cancelled");
    }
    let (count, Work::Count(prompt)) = player.job() else {
        panic!()
    };
    assert_eq!(
        prompt.messages,
        vec![json!({"role":"user","content":"Third?"})]
    );
    count.send(ResultPart::Count(Some(10)));
    lua.host(&mut player);
    let (answer, Work::Generate(_)) = player.job() else {
        panic!()
    };
    answer.send(ResultPart::Text("Yes.".into()));
    answer.send(ResultPart::Finished(Decoded::Stop));
    lua.host(&mut player);
    let reply = lua.tick(240);
    let events = reply["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| e["request"] == 3));
    assert_eq!(events[1]["text"], "Yes.");
    assert_eq!(lua.app()["through"], 4);
    assert_eq!(lua.host(&mut player)["records"], json!([]));
}

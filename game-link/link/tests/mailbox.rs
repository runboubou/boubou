use super::*;
use std::sync::mpsc::{Receiver, Sender, channel};

#[test]
fn the_live_link_reports_runner_loss_once_even_while_an_ask_waits() {
    let folder = std::env::temp_dir().join(format!("boubou-link-loss-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    for waiting in [false, true] {
        let mut game = Game::new(talk(), vec![text_reply("Discard.")]);
        if waiting {
            game.link.speech(game.now);
        }
        game.ask("a");
        if !waiting {
            for _ in 0..2 {
                game.link
                    .runner_event(&game.runner.events.pop_front().unwrap(), game.now);
            }
        }
        let mut live = LiveGame::new(vec![folder.clone()], talk()).unwrap();
        live.mailbox = Some((folder.clone(), None));
        live.link = game.link;
        live.runner_failed(game.now);
        let file = fs::read_to_string(folder.join("to_game.json")).unwrap();
        let mail: Vec<Value> = serde_json::from_str(&file).unwrap();
        assert_eq!(mail.len(), 2);
        assert_eq!(
            mail[1],
            json!({"v":1,"e":"k3h9x0qa","s":2,"t":"answer","id":"a","status":"failed","reason":"error"})
        );
        // A restart reads the old file but never runs its earlier ask again.
        let mut link = Link::new("nextboot".into(), talk());
        assert_eq!(link.read(&game.file, game.now), [1]);
        link.tick(game.now);
        assert!(link.out.runner.is_empty());
        assert!(link.session().is_none());
        let mail: Vec<Value> = serde_json::from_str(&link.file(game.now)).unwrap();
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0]["t"], "welcome");
        assert_eq!(mail[0]["b"], "nextboot");
    }
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn losing_the_runner_while_sending_a_reading_still_writes_the_subtitle() {
    let folder = std::env::temp_dir().join(format!("boubou-link-say-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    let game = failed_turn();
    let mut live = LiveGame::new(vec![folder.clone()], talk()).unwrap();
    live.mailbox = Some((folder.clone(), None));
    live.link = game.link;
    live.runner_failed(game.now);
    let file = fs::read_to_string(folder.join("to_game.json")).unwrap();
    fs::remove_dir_all(folder).unwrap();
    let mail: Vec<Value> = serde_json::from_str(&file).unwrap();
    assert_eq!(mail[1]["text"], "Say that again?");
    assert_eq!(mail[1]["final"], true);
    assert!(!file.contains(&live.runner_key));
}

#[test]
fn losing_the_runner_right_after_assistance_also_writes_the_newest_welcome() {
    let examples = vectors("v2.json");
    let mut game = v2_pending(&examples, vec![text_reply("Unfinished.")]);
    game.step(0);
    game.send(examples["offer"].clone());
    game.ask("a");
    game.runner.events.clear();
    game.runner.lose();
    game.runner.deliver(&mut game.link, game.now);

    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let path = folder.join("to_game.json");
    let mut live = watching(vec![folder.clone()]);
    live.mailbox = Some((folder, None));
    live.link = game.link;
    live.runner_failed(game.now);
    let mail = read_host_mail(&path).unwrap();
    let mut welcome = examples["loss"].clone();
    (welcome["s"], welcome["boubou"]) = (json!(3), mail[0]["boubou"].clone());
    let answer = json!({"v":2,"e":"k3h9x0qa","s":4,"t":"answer","id":"a","status":"failed","reason":"error"});
    assert_eq!(mail, json!([welcome, answer]));
}

struct Quiet {
    fail_clear: bool,
}

impl Host for Quiet {
    fn talking(&self) -> bool {
        false
    }
    fn send_event(&mut self, _event: Value) -> Result<()> {
        unreachable!()
    }
    fn read(&mut self) -> Result<Option<Value>> {
        unreachable!()
    }
    fn restart(&mut self, _linked: bool) -> Result<()> {
        unreachable!()
    }
    fn silence(&mut self) -> Result<Vec<Value>> {
        anyhow::ensure!(!self.fail_clear, "test audio clear failed");
        Ok(vec![])
    }
}

fn live_tick(live: &mut LiveGame, fail_clear: bool) -> Result<bool> {
    live.tick_with(&mut Quiet { fail_clear }, false)
}

fn watching(folders: Vec<PathBuf>) -> LiveGame {
    let mut live = LiveGame::new(folders, talk()).unwrap();
    live.beat = Instant::now() + Duration::from_secs(60);
    live
}

const WATCHDOG: Duration = Duration::from_secs(5);

fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + WATCHDOG;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn greet(folder: &Path) {
    fs::write(
        folder.join("to_boubou.txt"),
        format!("{}\n", vectors("valid.json")[0]),
    )
    .unwrap();
}

fn welcome_at(path: &Path) -> bool {
    fs::read_to_string(path)
        .ok()
        .and_then(|line| serde_json::from_str::<Value>(&line).ok())
        .is_some_and(|mail| mail[0]["t"] == "welcome" && mail[0]["s"] == 1)
}

fn append_app_mail(folder: &Path, batch: &[Value]) {
    use std::io::Write as _;

    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(folder.join("to_boubou.txt"))
        .unwrap();
    for message in batch {
        writeln!(file, "{message}").unwrap();
    }
}

fn read_host_mail(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

#[test]
fn the_first_usable_status_is_acknowledged_on_the_reading_tick() {
    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let path = folder.join("to_game.json");
    let mut live = watching(vec![folder.clone()]);
    greet(&folder);
    live.beat = Instant::now();
    live_tick(&mut live, false).unwrap();
    assert!(wait_for(|| welcome_at(&path)));
    let initial = read_host_mail(&path).unwrap();
    let boot = &initial[0]["b"];
    assert_eq!(
        initial[1],
        json!({"v":1,"e":"k3h9x0qa","s":2,"t":"status","b":boot,"mode":"idle","ack":1}),
    );

    let distant = Instant::now() + Duration::from_secs(60);
    live.beat = distant;
    append_app_mail(
        &folder,
        &[
            app_status(2, 2, false, &[]),
            json!({"v":1,"e":"k3h9x0qa","s":4,"t":"status","ack":2}),
        ],
    );
    live.tick_with(&mut Quiet { fail_clear: false }, true)
        .unwrap();
    let epoch = live.link.epoch.as_ref().unwrap();
    let expected =
        json!([{"v":1,"e":"k3h9x0qa","s":3,"t":"status","b":boot,"mode":"listening","ack":4}]);
    assert_eq!(serde_json::to_value(&epoch.sent).unwrap(), expected);
    let next_s = epoch.next_s;
    assert_eq!(next_s, 4);
    let state = epoch.game.as_ref().unwrap();
    assert!(state.offered.is_empty());
    assert_eq!(live.beat, state.at + HEARTBEAT);
    assert!(wait_for(
        || read_host_mail(&path).as_ref() == Some(&expected)
    ));

    live.beat = distant;
    live_tick(&mut live, false).unwrap();
    assert_eq!(live.link.epoch.as_ref().unwrap().next_s, next_s);
    assert_eq!(live.beat, distant);
    append_app_mail(&folder, &[app_status(5, 3, false, &["follow"])]);
    live_tick(&mut live, false).unwrap();
    assert_eq!(live.link.epoch.as_ref().unwrap().next_s, next_s);
    assert_eq!(live.beat, distant);

    live.beat = Instant::now();
    live_tick(&mut live, false).unwrap();
    let epoch = live.link.epoch.as_ref().unwrap();
    assert_eq!(epoch.next_s, 5);
    assert_eq!(
        serde_json::to_value(&epoch.sent).unwrap(),
        json!([{"v":1,"e":"k3h9x0qa","s":4,"t":"status","b":boot,"mode":"idle","ack":5}]),
    );
}

#[test]
fn each_successful_welcome_waits_for_its_own_unpaused_status() {
    let root = TestMailbox::new();
    let folder = root.folder("Lua/Someone");
    let path = folder.join("to_game.json");
    let mut live = watching(vec![folder.clone()]);
    let distant = live.beat;
    greet(&folder);
    live_tick(&mut live, false).unwrap();
    assert!(wait_for(|| welcome_at(&path)));
    let epoch = live.link.epoch.as_ref().unwrap();
    let Body::Welcome(welcome) = epoch.sent[0].body.clone() else {
        panic!("expected the initial welcome");
    };
    assert!(welcome.error.is_none());
    let boot = &welcome.b;

    let tick_with = |live: &mut LiveGame, batch: &[Value], next_s| {
        if !batch.is_empty() {
            append_app_mail(&folder, batch);
        }
        live_tick(live, false).unwrap();
        assert_eq!(
            live.link.epoch.as_ref().unwrap().next_s,
            next_s,
            "after app batch {batch:?}",
        );
    };
    tick_with(&mut live, &[app_status(2, 0, false, &[])], 2);
    tick_with(
        &mut live,
        &[app_status(3, 1, false, &[]), app_status(4, 1, true, &[])],
        2,
    );
    live.beat = Instant::now();
    tick_with(&mut live, &[app_status(5, 1, false, &["follow"])], 3);
    let epoch = live.link.epoch.as_ref().unwrap();
    assert_eq!(
        serde_json::to_value(&epoch.sent).unwrap(),
        json!([{"v":1,"e":"k3h9x0qa","s":2,"t":"status","b":boot,"mode":"idle","ack":5}]),
    );
    assert_eq!(live.beat, epoch.game.as_ref().unwrap().at + HEARTBEAT);

    live.beat = distant;
    tick_with(&mut live, &[app_status(6, 2, false, &[])], 3);
    tick_with(&mut live, &[app_status(7, 3, false, &[])], 3);
    let mut text_only = welcome.clone();
    text_only.voice = Some(false);
    text_only.text = Some(true);
    live.link
        .epoch
        .as_mut()
        .unwrap()
        .queue(Body::Welcome(text_only));
    tick_with(&mut live, &[], 4);
    tick_with(&mut live, &[], 4);
    tick_with(&mut live, &[app_status(8, 4, false, &[])], 4);
    tick_with(
        &mut live,
        &[app_status(9, 3, false, &[]), app_status(10, 2, false, &[])],
        4,
    );
    tick_with(&mut live, &[app_status(11, 3, true, &[])], 4);
    tick_with(&mut live, &[app_status(12, 3, false, &[])], 5);
    let expected =
        json!([{"v":1,"e":"k3h9x0qa","s":4,"t":"status","b":boot,"mode":"idle","ack":12}]);
    let epoch = live.link.epoch.as_ref().unwrap();
    assert_eq!(serde_json::to_value(&epoch.sent).unwrap(), expected);
    assert!(wait_for(
        || read_host_mail(&path).as_ref() == Some(&expected)
    ));

    live.beat = distant;
    live.link
        .epoch
        .as_mut()
        .unwrap()
        .queue(Body::Welcome(welcome.clone()));
    tick_with(&mut live, &[app_status(13, 4, false, &[])], 6);
    let [message] = live.link.epoch.as_ref().unwrap().sent.as_slice() else {
        panic!("expected only the replacement welcome");
    };
    assert_eq!(message.s, 5);
    assert!(matches!(&message.body, Body::Welcome(body) if body == &welcome));
    let expected = json!([message]);
    assert!(wait_for(
        || read_host_mail(&path).as_ref() == Some(&expected)
    ));

    let Body::Welcome(mut pending) = Message::parse_for(&vectors("valid.json")[6].to_string(), 1)
        .unwrap()
        .body
    else {
        panic!("expected the pending welcome fixture");
    };
    pending.b.clone_from(boot);
    live.link
        .epoch
        .as_mut()
        .unwrap()
        .queue(Body::Welcome(pending.clone()));
    tick_with(&mut live, &[app_status(14, 5, false, &[])], 7);
    let [message] = live.link.epoch.as_ref().unwrap().sent.as_slice() else {
        panic!("expected only the pending welcome");
    };
    assert_eq!(message.s, 6);
    assert!(matches!(&message.body, Body::Welcome(body) if body == &pending));
    assert_eq!(live.beat, distant);
    tick_with(&mut live, &[app_status(15, 6, false, &[])], 7);
    assert_eq!(live.beat, distant);
}

fn write_notices(live: &LiveGame) -> usize {
    live.link
        .out
        .log
        .iter()
        .filter(|line| line.contains(" Could not write to_game.json"))
        .count()
}

#[test]
fn failed_mailbox_replacements_recover_without_a_heartbeat() {
    let mut unrecovered = Vec::new();
    for (layout, name) in [
        ("mod_storage/someone", "to_game.json.tmp"),
        ("Lua/Someone", "to_game.json"),
    ] {
        let root = TestMailbox::new();
        let folder = root.folder(layout);
        let path = folder.join("to_game.json");
        let temporary = folder.join("to_game.json.tmp");
        let obstruction = folder.join(name);
        let mut live = watching(vec![folder.clone()]);
        greet(&folder);
        live_tick(&mut live, false).unwrap();
        assert!(wait_for(|| welcome_at(&path)));
        assert!(live.link.session().is_some());
        let greeting = fs::read_to_string(&path).unwrap();

        live.link.close("test disconnect");
        if obstruction == path {
            fs::remove_file(&path).unwrap();
        }
        fs::create_dir(&obstruction).unwrap();
        live_tick(&mut live, false).unwrap();
        assert!(wait_for(|| {
            live_tick(&mut live, false).unwrap();
            write_notices(&live) > 0
        }));
        for _ in 0..3 {
            live_tick(&mut live, false).unwrap();
        }
        assert_eq!(write_notices(&live), 1);
        assert!(live.link.session().is_none());
        if obstruction == temporary {
            assert_eq!(fs::read_to_string(&path).unwrap(), greeting);
        } else {
            assert!(path.is_dir());
        }
        fs::remove_dir(&obstruction).unwrap();
        if !wait_for(|| fs::read_to_string(&path).as_deref().ok() == Some("[]\n")) {
            unrecovered.push(name);
            continue;
        }
        assert!(!temporary.exists());
        assert!(live.link.session().is_none());
        // Deleting the delivered file witnesses whether an identical tick writes again.
        fs::remove_file(&path).unwrap();
        live_tick(&mut live, false).unwrap();
        drop(live);
        assert!(!path.exists());
    }
    assert!(
        unrecovered.is_empty(),
        "empty snapshot never replaced {unrecovered:?}"
    );
}

struct StageGate {
    reached: Receiver<()>,
    resume: Sender<()>,
    completed: Receiver<(PathBuf, String, bool)>,
}

fn gated_writer(pause_at: usize, admitted: bool) -> (Writer, StageGate) {
    let (signal, reached) = channel();
    let (resume, permit) = channel();
    let (completed, results) = channel();
    let mut attempts = 0;
    let worker = Writer::start(move |folder, contents, current| {
        attempts += 1;
        let result = writer::attempt(folder, contents, &|| {
            let admission = admitted && current();
            if attempts == pause_at {
                signal.send(()).unwrap();
                permit.recv_timeout(WATCHDOG).unwrap();
            }
            if admitted { admission } else { current() }
        });
        if let Ok(replaced) = result {
            let _ = completed.send((folder.to_owned(), contents.to_owned(), replaced));
        }
        result
    })
    .unwrap();
    (
        worker,
        StageGate {
            reached,
            resume,
            completed: results,
        },
    )
}

#[test]
fn a_blocked_mailbox_stage_yields_to_the_latest_epoch_or_folder() {
    for move_folder in [false, true] {
        let root = TestMailbox::new();
        let old = root.folder("mod_storage/someone");
        let other = root.folder("Lua/Someone");
        let (worker, gate) = gated_writer(1, false);
        let mut live = watching(vec![old.clone(), other.clone()]);
        live.writer = worker;
        greet(&old);
        live_tick(&mut live, false).unwrap();
        gate.reached.recv_timeout(WATCHDOG).unwrap();

        live.beat = Instant::now();
        live_tick(&mut live, false).unwrap();
        let epoch = live.link.epoch.as_ref().unwrap();
        assert!(matches!(epoch.sent[1].body, Body::Status(_)));
        assert_eq!(epoch.sent[1].s, 2);
        let mut hello = vectors("valid.json")[0].clone();
        let folder = if move_folder {
            fs::remove_file(old.join("to_boubou.txt")).unwrap();
            &other
        } else {
            hello["e"] = json!("p8d2w6mf");
            hello["name"] = json!("Another player");
            &old
        };
        fs::write(folder.join("to_boubou.txt"), format!("{hello}\n")).unwrap();
        live_tick(&mut live, false).unwrap();
        assert_eq!(live.link.session(), hello["e"].as_str());
        assert!(!old.join("to_game.json").exists());
        gate.resume.send(()).unwrap();

        let (first_folder, _, replaced) = gate.completed.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(first_folder, old);
        assert!(!replaced);
        let (target, line, replaced) = gate.completed.recv_timeout(WATCHDOG).unwrap();
        assert_eq!(target, *folder);
        assert!(replaced);
        let mail: Vec<Value> = serde_json::from_str(&line).unwrap();
        assert_eq!(mail.len(), 1);
        assert_eq!(mail[0]["t"], "welcome");
        assert_eq!(mail[0]["s"], 1);
        assert_eq!(mail[0]["e"], hello["e"]);
        assert_eq!(
            fs::read_to_string(folder.join("to_game.json")).unwrap(),
            line
        );
        if move_folder {
            assert!(!old.join("to_game.json").exists());
        }
        drop(live);
        assert!(gate.completed.try_recv().is_err());
        assert!(!old.join("to_game.json.tmp").exists());
        assert!(!folder.join("to_game.json.tmp").exists());
    }
}

#[test]
fn the_latest_snapshot_replaces_a_rename_already_admitted() {
    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let (mut worker, gate) = gated_writer(2, true);
    worker.select(&folder);
    let a = "[]\n";
    let b = "[1]\n";
    worker.submit(a.into());
    assert_eq!(
        gate.completed.recv_timeout(WATCHDOG).unwrap(),
        (folder.clone(), a.into(), true)
    );
    worker.submit(b.into());
    gate.reached.recv_timeout(WATCHDOG).unwrap();
    for i in 2..2002 {
        worker.submit(format!("[{i}]\n"));
    }
    worker.submit(a.into());
    gate.resume.send(()).unwrap();
    for line in [b, a] {
        assert_eq!(
            gate.completed.recv_timeout(WATCHDOG).unwrap(),
            (folder.clone(), line.into(), true)
        );
    }
    assert_eq!(fs::read_to_string(folder.join("to_game.json")).unwrap(), a);
    worker.submit(a.into());
    assert!(worker.finish().is_none());
    assert!(gate.completed.try_recv().is_err());
}

#[test]
fn retrying_a_mailbox_greeting_preserves_the_numbered_line() {
    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let path = folder.join("to_game.json");
    let temporary = folder.join("to_game.json.tmp");
    fs::create_dir(&temporary).unwrap();
    let mut live = watching(vec![folder.clone()]);
    greet(&folder);
    assert!(wait_for(|| {
        live_tick(&mut live, false).unwrap();
        write_notices(&live) == 1
    }));
    let epoch = live.link.epoch.as_ref().unwrap();
    let greeting = ascii(&epoch.sent) + "\n";
    let heard = epoch.heard;
    assert!(!path.exists());
    fs::remove_dir(&temporary).unwrap();
    assert!(wait_for(|| welcome_at(&path)));
    assert_eq!(fs::read_to_string(&path).unwrap(), greeting);
    let epoch = live.link.epoch.as_ref().unwrap();
    assert_eq!(epoch.heard, heard);
    assert_eq!(epoch.handled, 1);
    assert_eq!(epoch.next_s, 2);
}

#[test]
fn a_mailbox_failure_burst_keeps_the_latest_line_and_one_notice() {
    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let path = folder.join("to_game.json");
    let temporary = folder.join("to_game.json.tmp");
    let mut live = watching(vec![folder.clone()]);
    let (failed, failures) = channel();
    live.writer = Writer::start(move |folder, contents, current| {
        let result = writer::attempt(folder, contents, current);
        if result.is_err() {
            let _ = failed.send(());
        }
        result
    })
    .unwrap();
    greet(&folder);
    live_tick(&mut live, false).unwrap();
    assert!(wait_for(|| welcome_at(&path)));
    let greeting = fs::read_to_string(&path).unwrap();
    fs::create_dir(&temporary).unwrap();
    live.beat = Instant::now();
    assert!(wait_for(|| {
        live_tick(&mut live, false).unwrap();
        write_notices(&live) == 1
    }));
    for i in 0..2000 {
        publish(&live.writer, &mut live.link, format!("[{i}]\n"));
    }
    live.link.close("test disconnect");
    live_tick(&mut live, false).unwrap();
    for _ in 0..3 {
        failures.recv_timeout(WATCHDOG).unwrap();
        live_tick(&mut live, false).unwrap();
        assert_eq!(write_notices(&live), 1);
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), greeting);
    fs::remove_dir(&temporary).unwrap();
    assert!(wait_for(
        || fs::read_to_string(&path).as_deref().ok() == Some("[]\n")
    ));
    assert_eq!(write_notices(&live), 1);
    assert!(!temporary.exists());
}

#[test]
fn a_mailbox_close_survives_an_early_error() {
    for (close, runner_failed) in [
        ("deadline", false),
        ("deadline", true),
        ("receipt", true),
        ("new epoch", true),
    ] {
        let root = TestMailbox::new();
        let folder = root.folder("mod_storage/someone");
        let path = folder.join("to_game.json");
        let mut live = watching(vec![folder.clone()]);
        greet(&folder);
        live_tick(&mut live, false).unwrap();
        assert!(wait_for(|| welcome_at(&path)));
        live.linked = live.link.session().map(str::to_owned);
        let first = &mut live.link.epoch.as_mut().unwrap().receipts[0];
        if close == "receipt" {
            let event = json!({"type":"error","error":{"event_id":first.id,"type":"test"}});
            assert!(
                LiveGame::runner_output(&live.writer, &mut live.link, &event, Instant::now())
                    .is_none()
            );
        } else {
            if close == "new epoch" {
                let mut hello = vectors("valid.json")[0].clone();
                hello["e"] = json!("p8d2w6mf");
                hello["name"] = json!("Another player");
                fs::write(folder.join("to_boubou.txt"), format!("{hello}\n")).unwrap();
            } else {
                first.deadline = Instant::now();
            }
            let error = live_tick(&mut live, true).unwrap_err();
            assert_eq!(error.to_string(), "test audio clear failed");
        }
        assert_eq!(
            live.link.session(),
            (close == "new epoch").then_some("p8d2w6mf")
        );
        if runner_failed {
            live.runner_failed(Instant::now());
            assert_eq!(fs::read_to_string(&path).unwrap(), "[]\n");
        }
        drop(live);
        assert_eq!(fs::read_to_string(&path).unwrap(), "[]\n");
    }
}

// Allow initial attempts through the real filesystem, then hold any staged line until it retires.
fn retiring_writer(initial_attempts: usize) -> (Writer, Receiver<()>) {
    let (staged, reached) = channel();
    let mut attempts = 0;
    let worker = Writer::start(move |folder, contents, current| {
        attempts += 1;
        writer::attempt(folder, contents, &|| {
            if attempts <= initial_attempts {
                return current();
            }
            let _ = staged.send(());
            assert!(wait_for(|| !current()), "stage was never retired");
            false
        })
    })
    .unwrap();
    (worker, reached)
}

#[test]
fn runner_loss_delivers_numbered_terminal_mail_after_a_write_failure() {
    let mut answer = Game::new(talk(), vec![text_reply("41")]);
    answer.ask("a");
    answer.step(0);
    for (mut game, kind, voice) in [
        (failed_turn(), "say", true),
        (answer, "answer", true),
        (failed_turn(), "say", false),
    ] {
        let contents = game.link.file(game.now);
        let epoch = game.link.epoch.as_ref().unwrap();
        assert!(!epoch.waiting.iter().any(terminal));
        let original = epoch.sent.iter().find(|msg| terminal(&msg.body)).unwrap();
        let original = serde_json::to_value(original).unwrap();
        assert_eq!(original["t"], kind);

        let root = TestMailbox::new();
        let folder = root.folder("mod_storage/someone");
        let path = folder.join("to_game.json");
        let temporary = folder.join("to_game.json.tmp");
        let mut live = watching(vec![folder.clone()]);
        live.writer = retiring_writer(1).0;
        live.writer.select(&folder);
        live.mailbox = Some((folder, None));
        live.link = game.link;
        fs::create_dir(&temporary).unwrap();
        publish(&live.writer, &mut live.link, contents.clone());
        assert!(wait_for(|| {
            publish(&live.writer, &mut live.link, contents.clone());
            write_notices(&live) == 1
        }));
        fs::remove_dir(&temporary).unwrap();
        if !voice {
            // The newer welcome has no number yet when the runner fails.
            live.voice_lost();
        }
        live.runner_failed(game.now);
        let file = fs::read_to_string(&path).unwrap();
        let mail: Vec<Value> = serde_json::from_str(&file).unwrap();
        assert_eq!(mail.len(), 2, "{file}");
        let welcome = mail.iter().find(|m| m["t"] == "welcome").unwrap();
        assert_eq!(welcome["voice"], voice);
        assert!(mail.contains(&original));
        assert!(!file.contains(&live.runner_key));
        drop(live);
        assert_eq!(fs::read_to_string(&path).unwrap(), file);
        assert!(!temporary.exists());
    }
}

#[test]
fn a_live_mailbox_finishes_without_sending_an_action_proposal() {
    let examples = vectors("valid.json");
    let body = |kind, s| {
        let value = examples
            .as_array()
            .unwrap()
            .iter()
            .find(|value| value["t"] == kind && value["s"] == s)
            .unwrap();
        Message::parse_for(&value.to_string(), 1).unwrap().body
    };
    let cases = [
        (true, false, true, true),
        (false, false, true, true),
        (true, true, true, true),
        (false, true, true, true),
        (true, false, false, true),
        (true, true, false, true),
        (false, true, false, true),
        (true, false, false, false),
        (false, false, false, false),
    ];
    for ((loss, paused, numbered, answer), published) in cases
        .into_iter()
        .flat_map(|case| [(case, false), (case, true)])
    {
        let root = TestMailbox::new();
        let folder = root.folder("Lua/Someone");
        let path = folder.join("to_game.json");
        let (worker, staged) = retiring_writer(if published { 2 } else { 1 });
        let mut live = watching(vec![folder.clone()]);
        live.writer = worker;
        greet(&folder);
        live_tick(&mut live, false).unwrap();
        assert!(wait_for(|| welcome_at(&path)));
        let greeting = fs::read_to_string(&path).unwrap();
        let now = Instant::now();
        live.link.heartbeat(false, false);
        let epoch = live.link.epoch.as_mut().unwrap();
        epoch.queue(body("act", 4));
        epoch.queue(body("say", 2)); // Partial subtitle.
        if numbered {
            epoch.queue(body("answer", 3));
        }
        let contents = epoch.file(now);
        epoch.game = Some(GameStatus {
            at: now,
            ack: 0,
            paused,
            state: Flat::default(),
            offered: Vec::new(),
            talk_key: None,
        });
        if answer && !numbered {
            epoch.queue(body("answer", 3));
        }
        publish(&live.writer, &mut live.link, contents);
        if published {
            live.writer.wait_delivered(Instant::now() + WATCHDOG);
            assert!(!live.writer.pending());
            assert!(fs::read_to_string(&path).unwrap().contains("\"act\""));
        } else {
            staged.recv_timeout(WATCHDOG).unwrap();
        }

        let expect_answer = numbered || (loss && answer && !paused);
        let check_file = || {
            let file = fs::read_to_string(&path).unwrap();
            if expect_answer {
                let mail: Vec<Value> = serde_json::from_str(&file).unwrap();
                assert_eq!(
                    mail,
                    [
                        serde_json::from_str::<Value>(&greeting).unwrap()[0].clone(),
                        json!({"v":1,"e":"k3h9x0qa","s":5,"t":"answer","id":"a1","status":"done","text":"41"}),
                    ]
                );
            } else {
                assert_eq!(file, greeting);
            }
            assert!(!folder.join("to_game.json.tmp").exists());
        };
        if loss {
            live.runner_failed(now);
            check_file();
            fs::write(&path, "sentinel").unwrap();
            drop(live);
            assert_eq!(fs::read_to_string(&path).unwrap(), "sentinel");
        } else {
            drop(live);
            check_file();
        }
    }
}

#[test]
fn dropping_a_live_mailbox_joins_the_worker_and_delivers_a_safe_pending_snapshot() {
    let root = TestMailbox::new();
    let folder = root.folder("mod_storage/someone");
    let path = folder.join("to_game.json");
    let (worker, staged) = retiring_writer(0);
    let mut live = watching(vec![folder.clone()]);
    live.writer = worker;
    greet(&folder);
    live_tick(&mut live, false).unwrap();
    staged.recv_timeout(WATCHDOG).unwrap();
    let expected = ascii(&live.link.epoch.as_ref().unwrap().sent) + "\n";
    assert!(!path.exists());
    drop(live);
    assert_eq!(fs::read_to_string(path).unwrap(), expected);
    assert!(!folder.join("to_game.json.tmp").exists());
}

#[test]
fn the_shipped_and_given_game_folders_are_each_watched_once() {
    let home = PathBuf::from("/home");
    let given = ["one", "one", "two"].map(PathBuf::from);
    let mailboxes = Mailboxes::configured(
        include_str!("../mailboxes.json"),
        Some(home.clone()),
        given.into(),
    );
    assert_eq!(
        mailboxes.folders().collect::<Vec<_>>(),
        [
            home.join("Zomboid/Lua/Someone"),
            "one/Lua/Someone".into(),
            "one".into(),
            "two/Lua/Someone".into(),
            "two".into(),
        ]
    );
}

#[test]
fn a_shipped_folder_has_its_own_mailboxes_and_a_given_one_has_them_all() {
    let shipped = r#"[
        {"folder": "~/Orchard", "mailboxes": ["shared", "basket"]},
        {"folder": "~/Harbor", "mailboxes": ["anchor", "shared"]}
    ]"#;
    let places = |home| {
        Mailboxes::configured(shipped, home, vec!["given".into()])
            .folders()
            .map(Path::to_owned)
            .collect::<Vec<_>>()
    };
    let given = ["given/shared", "given/basket", "given/anchor", "given"].map(PathBuf::from);
    let all = places(Some("/home".into()));
    assert_eq!(
        all[..4],
        [
            "/home/Orchard/shared",
            "/home/Orchard/basket",
            "/home/Harbor/anchor",
            "/home/Harbor/shared",
        ]
        .map(PathBuf::from)
    );
    assert_eq!(all[4..], given);
    // Without a home folder, the given ones still have every path.
    assert_eq!(places(None), given);
}

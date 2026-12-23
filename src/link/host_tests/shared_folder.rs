//! Apps that make their own folder in `~/.boubou/apps`, under a home folder of the test's own.
use super::*;

const READER: &str = "com.example.reader";

struct Home(Mailbox);

impl Home {
    fn new() -> Self {
        Self(Mailbox::new())
    }

    fn apps(&self) -> PathBuf {
        self.0.0.join(".boubou/apps")
    }

    fn add(&self, name: &str) -> Mailbox {
        let folder = self.apps().join(name);
        fs::create_dir_all(&folder).unwrap();
        Mailbox(folder)
    }

    fn watch(&self, given: &[&Path]) -> Mailboxes {
        let given = given.iter().map(|folder| folder.to_path_buf()).collect();
        let home = Some(self.0.0.clone());
        Mailboxes::shared(
            home.clone(),
            places(include_str!("../mailboxes.json"), home, given),
        )
    }

    fn game(&self, given: &[&Path], ready: Ready) -> Game {
        Game::new(self.watch(given), ready).unwrap()
    }
}

fn hello_as(game: &str, epoch: &str) -> Value {
    let mut greeting = hello(epoch);
    greeting["game"] = json!(game);
    greeting
}

fn welcomed(epoch: &str) -> impl Fn(&Value) -> bool {
    move |m| m["t"] == "welcome" && m["e"] == epoch && m["text"] == true
}

/// Lists the shared folder again now, not only a second after the last time.
fn list(game: &mut Game, host: &mut Scripted) {
    game.mailboxes.expire();
    game.tick_with(host, false).unwrap();
}

/// How many mailboxes of the shared folder, or linked from it, are watched.
fn found(game: &Game) -> usize {
    let shipped = 2;
    game.mailboxes.folders().count() - shipped
}

#[cfg(unix)]
fn link(folder: &Path, at: &Path) {
    std::os::unix::fs::symlink(folder, at).unwrap();
}

/// A junction needs no special right, unlike a symbolic link. `mklink` takes no "/" in a path.
#[cfg(windows)]
fn link(folder: &Path, at: &Path) {
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([at, folder].map(|path| path.components().collect::<PathBuf>()))
        .status();
    assert!(made.unwrap().success());
}

#[test]
fn an_app_that_makes_its_folder_later_completes_a_typed_turn() {
    for version in [1, 2] {
        let home = Home::new();
        let mut host = Scripted::default();
        let mut game = home.game(&[], Ready::t1(false));
        game.tick_with(&mut host, false).unwrap();
        assert!(host.shown[0].contains("<app ID>"), "{:?}", host.shown);
        // BouBou leaves the folder to the apps.
        assert_eq!(fs::read_dir(&home.0.0).unwrap().count(), 0);

        let reader = home.add(READER);
        app(&reader, version, [hello_as(READER, "k3h9x0qa")]);
        let began = Instant::now();
        let welcome = until(&mut game, &mut host, &reader, welcomed("k3h9x0qa"));
        assert!(began.elapsed() < 4 * HEARTBEAT);
        let ack = welcome["s"].as_u64().unwrap();
        app(&reader, version, [status("k3h9x0qa", 2, ack), turn(3)]);
        let say = until(&mut game, &mut host, &reader, |m| {
            m["t"] == "say" && m["final"] == true
        });
        assert_eq!(
            (&say["text"], &say["v"]),
            (&json!("Hello."), &json!(version))
        );
    }
}

#[test]
fn a_leftover_file_in_the_shared_folder_opens_nothing_until_it_changes() {
    let home = Home::new();
    let reader = home.add(READER);
    reader.app(&[hello_as(READER, "k3h9x0qa")]);
    reader.date(-2 * SILENT.as_millis() as i64);
    let mut host = Scripted::default();
    let mut game = home.game(&[], Ready::t1(false));
    for _ in 0..3 {
        list(&mut game, &mut host);
        assert!(found(&game) == 0 && game.link.epoch.is_none());
    }
    assert!(!reader.0.join("to_game.json").exists());

    // A new write counts even if the clock behind its time is wrong.
    reader.app(&[hello_as(READER, "k3h9x0qa")]);
    reader.date(-2 * SILENT.as_millis() as i64);
    list(&mut game, &mut host);
    assert!(found(&game) == 1 && game.link.epoch.is_none());
    reader.app(&[hello_as(READER, "m4j0y1rb")]);
    until(&mut game, &mut host, &reader, welcomed("m4j0y1rb"));
}

#[test]
fn an_app_must_say_the_name_of_its_folder_even_while_the_runner_loads() {
    for loading in [false, true] {
        let home = Home::new();
        let reader = home.add(READER);
        let mut host = Scripted {
            loading,
            ..Scripted::default()
        };
        let ready = if loading {
            Ready::waiting()
        } else {
            Ready::t1(false)
        };
        let mut game = home.game(&[], ready);
        let mut refused = |game: &mut Game, version, epoch: &'static str| {
            app(&reader, version, [hello_as("projectzomboid", epoch)]);
            until(game, &mut host, &reader, |m| {
                m["t"] == "welcome" && m["e"] == epoch
            })["error"]
                .clone()
        };
        let error = refused(&mut game, 2, "k3h9x0qa");
        assert_eq!(
            error,
            json!({"code": "update_mod", "fix": "Set game to com.example.reader, the name of this app's mailbox folder."})
        );
        let too_new = refused(&mut game, VERSION + 2, "m4j0y1rb");
        assert_eq!(too_new["code"], "update_boubou");
        refused(&mut game, 1, "p8d2w6mf");

        // The runner is up now, which opens nothing for a refused app.
        host.loading = false;
        game.activate(Ready::t1(false));
        reader.app(&[status("p8d2w6mf", 2, 1)]);
        game.tick_with(&mut host, false).unwrap();
        assert!(!game.linked() && host.restarts.is_empty() && host.sent.is_empty());
        reader.app(&[hello_as(READER, "k3h9x0qb")]);
        until(&mut game, &mut host, &reader, welcomed("k3h9x0qb"));
    }
}

#[test]
fn a_fixed_place_still_takes_any_game() {
    let home = Home::new();
    let given = Mailbox::new();
    let shipped = Mailbox(home.0.0.join("Zomboid/Lua/Someone"));
    fs::create_dir_all(&shipped.0).unwrap();
    let mut host = Scripted::default();
    let mut game = home.game(&[&given.0], Ready::t1(false));
    let order: Vec<_> = game.mailboxes.folders().map(Path::to_owned).collect();
    assert_eq!(
        order,
        places(
            include_str!("../mailboxes.json"),
            Some(home.0.0.clone()),
            vec![given.0.clone()]
        )
    );
    for (mailbox, epoch) in [(&given, "k3h9x0qa"), (&shipped, "m4j0y1rb")] {
        mailbox.app(&[hello_as("anything", epoch)]);
        mailbox.date(1_000);
        until(&mut game, &mut host, mailbox, welcomed(epoch));
        away(&mut game, SILENT.as_millis() as u64);
    }
}

#[test]
fn other_entries_of_the_shared_folder_are_not_answered() {
    let home = Home::new();
    let wrong = home.add("Reader");
    wrong.app(&[hello_as("Reader", "k3h9x0qa")]);
    home.add("Empty_One");
    let nested = home.add("com.example.nested/x");
    nested.app(&[hello_as("x", "k3h9x0qa")]);
    fs::write(home.apps().join("to_boubou.txt"), "{}\n").unwrap();
    // Not a file, so it could hold a reader up.
    fs::create_dir_all(home.apps().join("com.example.folder/to_boubou.txt")).unwrap();

    let mut host = Scripted::default();
    let mut game = home.game(&[], Ready::t1(false));
    for _ in 0..3 {
        list(&mut game, &mut host);
        wrong.app(&[hello_as("Reader", "k3h9x0qa")]);
    }
    assert_eq!(found(&game), 0);
    assert!(wrong.host().is_empty() && nested.host().is_empty());
    assert!(!wrong.0.join("to_game.json").exists());
    let notes: Vec<_> = (host.shown.iter())
        .filter(|note| note.starts_with("Ignored"))
        .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("Reader") && notes[0].contains("64 lowercase ASCII"));
}

#[test]
fn a_linked_folder_is_watched_once_under_its_name_in_the_shared_folder() {
    let (home, elsewhere) = (Home::new(), Mailbox::new());
    fs::create_dir_all(home.apps()).unwrap();
    link(&elsewhere.0, &home.apps().join(READER));
    elsewhere.app(&[hello_as(READER, "k3h9x0qa")]);
    let mut host = Scripted::default();
    let mut game = home.game(&[], Ready::t1(false));
    until(&mut game, &mut host, &elsewhere, welcomed("k3h9x0qa"));

    // Neither a second link to it nor one to a folder beside it is another app.
    link(&elsewhere.0, &home.apps().join("com.example.again"));
    let writer = home.add("com.example.writer");
    link(&writer.0, &home.apps().join("com.example.alias"));
    writer.app(&[hello_as("com.example.writer", "m4j0y1rb")]);
    list(&mut game, &mut host);
    assert_eq!(found(&game), 2);
    away(&mut game, SILENT.as_millis() as u64);
    writer.app(&[hello_as("com.example.writer", "m4j0y1rb")]);
    until(&mut game, &mut host, &writer, welcomed("m4j0y1rb"));
}

#[test]
fn a_given_folder_keeps_its_place_but_one_in_the_shared_folder_needs_its_name() {
    // Given from elsewhere: any game links, although the shared folder links there too.
    let (home, elsewhere) = (Home::new(), Mailbox::new());
    fs::create_dir_all(home.apps()).unwrap();
    link(&elsewhere.0, &home.apps().join(READER));
    elsewhere.app(&[hello("k3h9x0qa")]);
    let mut host = Scripted::default();
    let mut game = home.game(&[&elsewhere.0], Ready::t1(false));
    let before = game.mailboxes.folders().count();
    until(&mut game, &mut host, &elsewhere, welcomed("k3h9x0qa"));
    assert_eq!(game.mailboxes.folders().count(), before);

    // Given by its place in the shared folder, by a link to there, and as such a link.
    for case in 0..3 {
        let (home, outside) = (Home::new(), Mailbox::new());
        let place = home.apps().join(READER);
        let given = if case == 1 {
            outside.0.join("link")
        } else {
            place.clone()
        };
        let mut host = Scripted::default();
        let mut game = home.game(&[&given], Ready::t1(false));
        let before = game.mailboxes.folders().count();
        // The app comes just after a listing.
        game.tick_with(&mut host, false).unwrap();
        if case == 2 {
            fs::create_dir_all(home.apps()).unwrap();
            link(&outside.0, &place);
        } else {
            fs::create_dir_all(&place).unwrap();
        }
        if case == 1 {
            link(&place, &given);
        }
        let reader = Mailbox(place);
        reader.app(&[hello("k3h9x0qa")]);
        let welcome = until(&mut game, &mut host, &reader, |m| m["t"] == "welcome");
        assert_eq!(welcome["error"]["code"], "update_mod", "{case}");
        assert_eq!(game.mailboxes.folders().count(), before);
    }
}

#[test]
fn a_given_folder_with_an_invalid_name_in_the_shared_folder_is_not_answered() {
    for (made_later, linked) in [(false, false), (true, false), (false, true), (true, true)] {
        let (home, outside) = (Home::new(), Mailbox::new());
        let place = home.apps().join("Reader");
        let mut host = Scripted::default();
        let mut game = home.game(&[&place], Ready::t1(false));
        if made_later {
            game.tick_with(&mut host, false).unwrap();
        }
        if linked {
            fs::create_dir_all(home.apps()).unwrap();
            link(&outside.0, &place);
        } else {
            fs::create_dir_all(&place).unwrap();
        }
        let reader = Mailbox(place);
        for _ in 0..3 {
            reader.app(&[hello("k3h9x0qa")]);
            game.tick_with(&mut host, false).unwrap();
            list(&mut game, &mut host);
        }
        assert!(game.mailbox.is_none() && !reader.0.join("to_game.json").exists());
        let ignored = |note: &&String| note.starts_with("Ignored");
        assert_eq!(host.shown.iter().filter(ignored).count(), 1);
    }
}

#[test]
fn an_app_whose_folder_was_renamed_goes_by_the_new_name() {
    let home = Home::new();
    let old = home.add("com.example.old");
    old.app(&[hello_as("com.example.old", "k3h9x0qa")]);
    let mut host = Scripted::default();
    let mut game = home.game(&[], Ready::t1(false));
    until(&mut game, &mut host, &old, welcomed("k3h9x0qa"));

    let new = home.apps().join(READER);
    fs::rename(&old.0, &new).unwrap();
    link(&new, &old.0);
    away(&mut game, SILENT.as_millis() as u64);
    let new = Mailbox(new);
    new.app(&[hello_as(READER, "m4j0y1rb")]);
    list(&mut game, &mut host);
    until(&mut game, &mut host, &new, welcomed("m4j0y1rb"));
    assert_eq!(found(&game), 1);
}

#[test]
fn apps_that_talk_one_after_the_other_get_only_their_own_settings() {
    let home = Home::new();
    let mut host = Scripted::default();
    let mut game = home.game(&[], Ready::t1(false));
    for (id, epoch, voice) in [
        (READER, "k3h9x0qa", "alba"),
        ("com.example.writer", "m4j0y1rb", "marius"),
    ] {
        let mailbox = home.add(id);
        let mut greeting = hello_as(id, epoch);
        greeting["instructions"] = json!(format!("You are {id}."));
        greeting["voices"] = json!({"pocket-tts": voice});
        greeting["tools"] = json!([{"name": voice, "description": "Act.",
            "parameters": {"type": "object", "properties": {}}}]);
        host.sent.clear();
        mailbox.app(&[greeting]);
        let welcome = until(&mut game, &mut host, &mailbox, welcomed(epoch));
        let mut words = turn(3);
        words["e"] = json!(epoch);
        words["offered"] = json!([voice]);
        let ack = welcome["s"].as_u64().unwrap();
        app(&mailbox, 1, [status(epoch, 2, ack), words]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "say" && m["final"] == true
        });
        let first = &host.sent[0]["session"];
        assert_eq!(first["instructions"], format!("You are {id}."));
        assert_eq!(first["audio"]["output"]["voice"], voice);
        let tools: Vec<_> = (host.sent.iter())
            .flat_map(|event| [&event["session"]["tools"], &event["response"]["tools"]])
            .filter_map(Value::as_array)
            .flatten()
            .collect();
        assert!(!tools.is_empty() && tools.iter().all(|tool| tool["name"] == voice));
        // It leaves, and the next one comes.
        away(&mut game, SILENT.as_millis() as u64);
        game.tick_with(&mut host, false).unwrap();
        assert!(game.link.epoch.is_none());
    }
    assert_eq!(host.restarts, [true, false, true, false]);
}

#[test]
fn a_report_from_the_shared_folder_reads_no_log_outside_the_apps_own() {
    let (home, elsewhere) = (Home::new(), Mailbox::new());
    let other = home.add("com.example.writer");
    fs::create_dir_all(home.apps()).unwrap();
    link(&elsewhere.0, &home.apps().join(READER));
    let reader = home.apps().join(READER);
    fs::write(other.0.join("app.log"), "secret").unwrap();
    fs::create_dir(reader.join("logs")).unwrap();
    fs::write(reader.join("logs/app.log"), "mine").unwrap();
    link(&other.0, &reader.join("other"));
    let mut link = Link::new("m2p7r4tz".into(), Ready::t1(false));
    let bundle = |link: &Link, folder: &Path, log: &str| {
        let report = json!({"note": "It broke.", "turns": [], "mods": [], "log": log});
        link.bundle(&serde_json::from_value(report).unwrap(), folder)
    };
    link.app_id = Some(READER.into());
    assert!(bundle(&link, &reader, "logs/app.log").contains("mine"));
    assert!(!bundle(&link, &reader, "other/app.log").contains("Game log"));
    link.app_id = Some("com.example.writer".into());
    fs::write(home.apps().join("near.log"), "secret").unwrap();
    assert!(!bundle(&link, &other.0, "../near.log").contains("Game log"));
    // A fixed place keeps both levels.
    link.app_id = None;
    assert!(bundle(&link, &reader, "other/app.log").contains("secret"));
    assert!(bundle(&link, &other.0, "../near.log").contains("secret"));
}

#[test]
fn a_huge_shared_folder_is_read_and_watched_only_in_part() {
    let home = Home::new();
    let fill = |prefixes: &[&str]| {
        for name in (0..200).flat_map(|n| prefixes.iter().map(move |p| format!("{p}{n}"))) {
            let folder = home.apps().join(name);
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join("to_boubou.txt"), "").unwrap();
        }
    };
    let mut mailboxes = home.watch(&[]);
    let shipped = mailboxes.folders().count();
    fill(&["app", "App_"]);
    let notes = mailboxes.look(Instant::now() + HEARTBEAT).len();
    assert_eq!(mailboxes.folders().count() - shipped + notes, 256);

    // A given folder needs its app ID, wherever it is in the listing.
    let given: Vec<_> = (0..200)
        .map(|n| home.apps().join(format!("app{n}")))
        .collect();
    let mut all = home.watch(&given.iter().map(PathBuf::as_path).collect::<Vec<_>>());
    all.look(Instant::now() + HEARTBEAT);
    for folder in &given {
        let id = folder.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            all.app_id(folder, &mut Vec::new()),
            Some(Some(id.to_owned()))
        );
    }

    for prefix in ["later", "last"] {
        fs::remove_dir_all(home.apps()).unwrap();
        fill(&[prefix]);
        mailboxes.expire();
        mailboxes.look(Instant::now() + HEARTBEAT);
    }
    assert_eq!(mailboxes.folders().count(), 256);
}

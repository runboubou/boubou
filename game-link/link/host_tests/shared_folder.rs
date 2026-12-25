//! Apps that make their own folder in `~/.boubou/apps`, under a home folder of the test's own.
use super::{desktop::DesktopGroup, *};

pub(super) const READER: &str = "com.example.reader";

pub(super) struct Home(Mailbox);

impl Home {
    pub(super) fn new() -> Self {
        Self(Mailbox::new())
    }

    fn apps(&self) -> PathBuf {
        self.0.0.join(".boubou/apps")
    }

    pub(super) fn add(&self, name: &str) -> Mailbox {
        let folder = self.apps().join(name);
        fs::create_dir_all(&folder).unwrap();
        Mailbox(folder)
    }

    pub(super) fn watch(&self, given: &[&Path]) -> Mailboxes {
        let given = given.iter().map(|folder| folder.to_path_buf()).collect();
        let home = Some(self.0.0.clone());
        Mailboxes::configured(include_str!("../mailboxes.json"), home, given)
    }

    fn game(&self, given: &[&Path], ready: Ready) -> Game {
        Game::new(self.watch(given), ready).unwrap()
    }
}

pub(super) fn hello_as(game: &str, epoch: &str) -> Value {
    let mut greeting = hello(epoch);
    greeting["game"] = json!(game);
    greeting
}

pub(super) fn welcomed(epoch: &str) -> impl Fn(&Value) -> bool {
    move |m| m["t"] == "welcome" && m["e"] == epoch && m["text"] == true
}

/// Waits until no write is on its way, so that a folder can be removed or a welcome is recorded.
pub(super) fn written(group: &mut DesktopGroup) {
    for game in &mut group.games {
        game.writer
            .wait_delivered(Instant::now() + Duration::from_secs(5));
        assert!(!game.writer.pending());
    }
}

/// Lists the shared folder again now, not only a second after the last time.
fn list(game: &mut Game, host: &mut Scripted) {
    game.mailboxes.expire();
    game.tick_with(host, false).unwrap();
}

/// How many mailboxes of the shared folder, or linked from it, are watched.
fn found(game: &Game) -> usize {
    let shipped = 1;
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
        let mut game = home.game(&[], Ready::windows(false));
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
    let mut game = home.game(&[], Ready::windows(false));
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
            Ready::windows(false)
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
        game.activate(Ready::windows(false));
        reader.app(&[status("p8d2w6mf", 2, 1)]);
        game.tick_with(&mut host, false).unwrap();
        assert!(!game.linked() && host.restarts.is_empty() && host.sent.is_empty());
        reader.app(&[hello_as(READER, "k3h9x0qb")]);
        until(&mut game, &mut host, &reader, welcomed("k3h9x0qb"));
    }
}

#[test]
fn a_second_mod_in_game_storage_connects_without_registration() {
    for custom in [false, true] {
        let home = Home::new();
        let game = home.0.0.join(if custom { "My saves" } else { "Zomboid" });
        let given = if custom { vec![game.as_path()] } else { vec![] };
        let mut group = DesktopGroup::new(home.watch(&given), |_| false);
        let mut host = Scripted::default();
        desktop_pass(&mut group, &mut host);
        let storage = game.join("mod_storage");
        for (name, epoch) in [("someone", "k3h9x0qa"), ("Camp Radio_2", "m4j0y1rb")] {
            let mailbox = Mailbox(storage.join(name));
            fs::create_dir_all(&mailbox.0).unwrap();
            group.mailboxes.expire();
            let hello = hello_as("projectzomboid", epoch);
            let ack = desktop_link(&mut group, &mut host, &mailbox, 2, hello);
            // The game can see the welcome before the writer records its delivery.
            written(&mut group);
            app(&mailbox, 2, [status(epoch, 3, ack)]);
            desktop_pass(&mut group, &mut host);
            assert_eq!(group.connected(), Some(App::Named("projectzomboid")));
            assert_eq!(
                group.selected_lease().unwrap().0,
                mailbox.0.canonicalize().unwrap()
            );
            written(&mut group);
            for game in &mut group.games {
                away(game, SILENT.as_millis() as u64);
            }
            desktop_pass(&mut group, &mut host);
            written(&mut group);
        }
    }
}

#[test]
fn a_mod_with_an_old_file_clock_is_seen_among_more_than_one_page_of_leftovers() {
    let home = Home::new();
    let storage = home.0.0.join("Zomboid/mod_storage");
    let mailboxes: Vec<_> = (0..=finder::LISTED)
        .map(|n| {
            let mailbox = Mailbox(storage.join(format!("Mod {n}")));
            fs::create_dir_all(&mailbox.0).unwrap();
            mailbox.app(&[hello_as("projectzomboid", "k3h9x0qa")]);
            mailbox.date(-20_000);
            mailbox
        })
        .collect();
    let mut group = DesktopGroup::new(home.watch(&[]), |_| false);
    let mut host = Scripted::default();
    // The directory's order is unspecified. Only one mod keeps writing.
    let live = &mailboxes[0];
    for _ in 0..6 {
        live.app(&[hello_as("projectzomboid", "k3h9x0qa")]);
        live.date(-20_000);
        desktop_pass(&mut group, &mut host);
    }
    assert_eq!(watching(&group), [true]);
    assert_eq!(group.selected_lease(), None);
    desktop_link(
        &mut group,
        &mut host,
        live,
        2,
        hello_as("projectzomboid", "m4j0y1rb"),
    );
    assert_eq!(
        group.selected_lease().unwrap().0,
        live.0.canonicalize().unwrap()
    );
}

#[test]
fn mod_storage_only_accepts_direct_game_mailboxes() {
    let home = Home::new();
    let storage = home.0.0.join("Zomboid/mod_storage");
    let nested = Mailbox(storage.join("nested/child"));
    fs::create_dir_all(&nested.0).unwrap();
    let outside = Mailbox::new();
    link(&outside.0, &storage.join("alias"));
    for mailbox in [&nested, &outside] {
        mailbox.app(&[hello_as("projectzomboid", "k3h9x0qa")]);
    }
    let mut group = DesktopGroup::new(home.watch(&[]), |_| false);
    let mut host = Scripted::default();
    desktop_pass(&mut group, &mut host);
    assert!(group.games.is_empty());

    let wrong = Mailbox(storage.join("WrongGame"));
    fs::create_dir(&wrong.0).unwrap();
    wrong.app(&[hello_as(READER, "m4j0y1rb")]);
    desktop_pass(&mut group, &mut host);
    let welcome = desktop_until(&mut group, &mut host, &wrong, |m| m["t"] == "welcome");
    assert_eq!(welcome["error"]["code"], "update_mod");
    assert_eq!(group.selected_lease(), None);
}

#[test]
fn a_linked_storage_root_cannot_grant_another_folder_a_game_identity() {
    let home = Home::new();
    let game = home.0.0.join("Zomboid");
    fs::create_dir(&game).unwrap();
    let outside = Mailbox::new();
    let mailbox = Mailbox(outside.0.join("Radio"));
    fs::create_dir(&mailbox.0).unwrap();
    mailbox.app(&[hello_as("projectzomboid", "k3h9x0qa")]);
    link(&outside.0, &game.join("mod_storage"));
    let mut group = DesktopGroup::new(home.watch(&[]), |_| false);
    desktop_pass(&mut group, &mut Scripted::default());
    assert!(group.games.is_empty());
}

#[test]
fn a_recreated_mod_folder_does_not_inherit_a_session() {
    let home = Home::new();
    let mailbox = Mailbox(home.0.0.join("Zomboid/mod_storage/Radio"));
    fs::create_dir_all(&mailbox.0).unwrap();
    let mut group = DesktopGroup::new(home.watch(&[]), |_| false);
    let mut host = Scripted::default();
    let greeting = hello_as("projectzomboid", "k3h9x0qa");
    let ack = desktop_link(&mut group, &mut host, &mailbox, 2, greeting);
    written(&mut group);
    // The game can replace its file without losing the live session.
    fs::remove_file(mailbox.0.join("to_boubou.txt")).unwrap();
    desktop_pass(&mut group, &mut host);
    assert_eq!(group.games[0].reserved(), Some("k3h9x0qa"));
    move_folder(&mailbox.0, &home.0.0.join("old"));
    desktop_pass(&mut group, &mut host);
    assert_eq!(watching(&group), [false]);
    fs::create_dir(&mailbox.0).unwrap();
    app(&mailbox, 2, [status("k3h9x0qa", 3, ack)]);
    desktop_pass(&mut group, &mut host);
    assert_eq!(watching(&group), [true]);
    assert_eq!(group.games[0].reserved(), None);
    assert_eq!(group.selected_lease(), None);
}

#[test]
fn redirecting_an_active_mod_does_not_redirect_its_session() {
    let home = Home::new();
    let mailbox = Mailbox(home.0.0.join("Zomboid/mod_storage/Radio"));
    fs::create_dir_all(&mailbox.0).unwrap();
    let outside = Mailbox::new();
    let existing = outside.0.join("other.txt");
    fs::write(&existing, "unchanged").unwrap();
    fs::hard_link(&existing, mailbox.0.join("to_game.json.tmp")).unwrap();
    let mut group = DesktopGroup::new(home.watch(&[]), |_| false);
    let mut host = Scripted::default();
    let greeting = hello_as("projectzomboid", "k3h9x0qa");
    desktop_link(&mut group, &mut host, &mailbox, 2, greeting);
    written(&mut group);
    assert_eq!(fs::read_to_string(existing).unwrap(), "unchanged");
    move_folder(&mailbox.0, &home.0.0.join("old"));
    link(&outside.0, &mailbox.0);
    outside.app(&[hello_as("projectzomboid", "m4j0y1rb")]);
    group.games[0].writer.submit("pending".into());
    group.games[0].finish(None);
    desktop_pass(&mut group, &mut host);
    written(&mut group);
    assert_eq!(watching(&group), [false]);
    assert!(!outside.0.join("to_game.json").exists());
}

#[test]
fn a_fixed_place_still_takes_any_game() {
    let home = Home::new();
    let given = Mailbox::new();
    let shipped = Mailbox(home.0.0.join("Zomboid/Lua/Someone"));
    fs::create_dir_all(&shipped.0).unwrap();
    let mut host = Scripted::default();
    let mut game = home.game(&[&given.0], Ready::windows(false));
    let order: Vec<_> = game.mailboxes.folders().map(Path::to_owned).collect();
    assert_eq!(order, home.watch(&[&given.0]).folders().collect::<Vec<_>>());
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
    let mut game = home.game(&[], Ready::windows(false));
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
    let mut game = home.game(&[], Ready::windows(false));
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
    let mut game = home.game(&[&elsewhere.0], Ready::windows(false));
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
        let mut game = home.game(&[&given], Ready::windows(false));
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
        let mut game = home.game(&[&place], Ready::windows(false));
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
    let mut game = home.game(&[], Ready::windows(false));
    until(&mut game, &mut host, &old, welcomed("k3h9x0qa"));

    let new = home.apps().join(READER);
    move_folder(&old.0, &new);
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
    let mut ready = Ready::windows(false);
    if let Ready::Talk { offer, .. } = &mut ready {
        offer.voices.others = ["marius", "jean"].map(|name| (name, name.into())).into();
    }
    let mut game = home.game(&[], ready);
    // The third app asks for a voice that this run does not offer.
    for (id, epoch, voice, sent, speaks) in [
        (READER, "k3h9x0qa", "marius", Some("marius"), "marius"),
        (
            "com.example.writer",
            "m4j0y1rb",
            "jean",
            Some("jean"),
            "jean",
        ),
        ("com.example.guide", "p8d2w6mf", "lola", None, "alba"),
    ] {
        let mailbox = home.add(id);
        let mut greeting = hello_as(id, epoch);
        greeting["instructions"] = json!(format!("You are {id}."));
        greeting["voices"] = json!({"pocket-tts": voice});
        (greeting["v"], greeting["voice_id"]) = (json!(2), json!(true));
        greeting["tools"] = json!([{"name": voice, "description": "Act.",
            "parameters": {"type": "object", "properties": {}}}]);
        host.sent.clear();
        mailbox.app(&[greeting]);
        host.withheld = true;
        let pending = until(&mut game, &mut host, &mailbox, |m| {
            m["e"] == epoch && m["error"]["code"] == "not_ready"
        });
        assert!(pending.get("voice_id").is_none());
        host.withheld = false;
        let welcome = until(&mut game, &mut host, &mailbox, welcomed(epoch));
        assert_eq!(welcome["voice_id"], speaks);
        let mut words = turn(3);
        words["e"] = json!(epoch);
        words["offered"] = json!([voice]);
        let ack = welcome["s"].as_u64().unwrap();
        app(&mailbox, 2, [status(epoch, 2, ack), words]);
        until(&mut game, &mut host, &mailbox, |m| {
            m["t"] == "say" && m["final"] == true
        });
        let first = &host.sent[0]["session"];
        assert_eq!(first["instructions"], format!("You are {id}."));
        let output = sent.map(|voice| json!({"voice": voice}));
        assert_eq!(first["audio"].get("output"), output.as_ref());
        // Nothing later replaces the session's voice.
        assert!(!json!(host.sent[1..]).to_string().contains("\"voice\""));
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
    assert_eq!(host.restarts, [true, false, true, false, true, false]);
}

/// When BouBou gives up on the app's unanswered `ask`.
fn ask_deadline(game: &Game) -> Option<Instant> {
    let epoch = game.link.epoch.as_ref()?;
    let waiting = epoch.ask.as_ref().map(|(_, deadline)| *deadline);
    let running = epoch.response.as_ref();
    let running = running.filter(|r| matches!(r.target, Target::Ask(_)));
    waiting.or(running.map(|r| r.deadline))
}

/// The app in this greeting links, sends these messages and leaves. The model has no answer to
/// "Hm?", and each `ask` that it gets has `ask_seconds` to finish. Returns the welcome, everything
/// that the runner got and the rest of the app's mail, without heartbeats and with placeholders for
/// what differs between two equal conversations.
fn conversation(
    (home, game, host): (&Home, &mut Game, &mut Scripted),
    epoch: &str,
    greeting: &Value,
    ask_seconds: u64,
    messages: &[Value],
) -> [Vec<Value>; 3] {
    // An app that comes back finds its folder and its old files.
    let mailbox = std::mem::ManuallyDrop::new(home.add(greeting["game"].as_str().unwrap()));
    let send = |s: usize, message: &Value| {
        let mut message = message.clone();
        message["v"] = greeting["v"].clone();
        (message["e"], message["s"]) = (json!(epoch), json!(s));
        mailbox.app(&[message]);
    };
    host.sent.clear();
    send(1, greeting);
    // The newest file wins, but coarse file times can tie with the previous app's last write.
    mailbox.date(1_000);
    list(game, host);
    let welcome = until(game, host, &mailbox, welcomed(epoch));
    let alive = status(epoch, 2, welcome["s"].as_u64().unwrap());
    send(2, &alive);
    let (began, limit) = (Instant::now(), Duration::from_secs(ask_seconds));
    let mut asked = false;
    for (message, s) in messages.iter().zip(3..) {
        host.fails = message["input"] == "Hm?";
        send(s, message);
        // One round reads the message, and the next ones the runner's answers.
        for withheld in [true, false, false, false] {
            host.withheld = withheld;
            game.tick_with(host, false).unwrap();
            if let Some(deadline) = ask_deadline(game) {
                let expected = began + limit..=Instant::now() + limit;
                assert!(expected.contains(&deadline), "{epoch}: {message}");
                asked = true;
            }
        }
    }
    assert!(asked, "{epoch}");
    // On a slow computer, mail can wait for a fresh status.
    send(messages.len() + 3, &alive);
    game.tick_with(host, false).unwrap();
    game.writer
        .wait_delivered(Instant::now() + Duration::from_secs(5));
    let mail = mailbox.host();
    away(game, SILENT.as_millis() as u64);
    game.tick_with(host, false).unwrap();
    assert!(game.link.epoch.is_none());
    [vec![welcome], std::mem::take(&mut host.sent), mail].map(|mut messages| {
        messages.retain(|m| m["t"] != "status");
        for message in &mut messages {
            message.as_object_mut().unwrap().remove("s");
        }
        let text = json!(messages).to_string();
        let text = text.replace(epoch, "EPOCH").replace(&game.link.b, "BOOT");
        serde_json::from_str(&text.replace(&game.runner_key, "KEY")).unwrap()
    })
}

/// `base` with these fields added or replaced.
fn with(mut base: Value, fields: Value) -> Value {
    let Value::Object(fields) = fields else {
        panic!("fields are an object")
    };
    base.as_object_mut().unwrap().extend(fields);
    base
}

/// The complete welcome of a conversation, with what it confirms.
fn greeted(version: u64, confirmed: Value) -> Vec<Value> {
    let welcome = json!({"v": version, "e": "EPOCH", "t": "welcome", "b": "BOOT",
        "boubou": env!("CARGO_PKG_VERSION"), "voice": false, "text": true, "tier": "T1",
        "model": "Qwen3.5-4B"});
    vec![with(welcome, confirmed)]
}

/// The complete runner messages of a conversation, from their bodies.
fn requests(bodies: Vec<Value>) -> Vec<Value> {
    let complete = |(mut body, n): (Value, u32)| {
        let id = json!(format!("boubou_EPOCH_{n}"));
        match body["type"].as_str().unwrap() {
            "conversation.item.create" => body["item"]["id"] = id.clone(),
            "response.create" => body["response"]["metadata"] = json!({"boubou_request": id}),
            _ => {}
        }
        with(body, json!({"event_id": id}))
    };
    bodies.into_iter().zip(1..).map(complete).collect()
}

fn session(settings: Value) -> Value {
    json!({"type": "session.update", "session": with(json!({"type": "realtime"}), settings)})
}

fn first_session(settings: Value) -> Value {
    let detection = json!({"type": "server_vad", "interrupt_response": false,
        "create_response": false, "silence_duration_ms": 30_000});
    let audio = json!({"input": {"turn_detection": detection}});
    session(with(json!({"tools": [], "audio": audio}), settings))
}

fn item(text: &str) -> Value {
    json!({"type": "conversation.item.create", "item": {"type": "message", "role": "user",
        "content": [{"type": "input_text", "text": text}]}})
}

fn reply(response: Value) -> Value {
    json!({"type": "response.create", "response": response})
}

#[test]
fn an_app_gets_its_own_conversation_before_and_after_one_with_other_settings() {
    let home = Home::new();
    let mut host = Scripted {
        maximum: Some(262_144),
        patient: true,
        prompts: true,
        reads: true,
        ..Scripted::default()
    };
    let mut game = home.game(&[], Ready::windows(false));
    let mut run = |epoch: &str, greeting: &Value, ask_seconds: u64, messages: &[Value]| {
        let host = (&home, &mut game, &mut host);
        conversation(host, epoch, greeting, ask_seconds, messages)
    };

    let line = "Room 41 is open.".repeat(17);
    let tool =
        |name: &str| json!({"name": name, "description": "Act.", "parameters": {"type": "object"}});
    let function = |name: &str| with(tool(name), json!({"type": "function"}));
    let named =
        |name: &str| json!({"offered": [name], "tool_choice": {"type": "function", "name": name}});
    let turn = |r#gen: u64, input: &str, fields: Value| {
        let turn = json!({"t": "turn", "id": format!("g{gen}"), "gen": r#gen, "input": input,
            "state": {}, "offered": []});
        with(turn, fields)
    };
    let ask = json!({"t": "ask", "id": "a", "instructions": "Count.", "input": "Two."});
    let slow_ask = with(ask.clone(), json!({"id": "b", "timeout_ms": 60_000}));
    let context = item("[context, not said by the user] {}");
    let no_tools = json!({"tools": [], "tool_choice": "none"});
    let aside = json!({"conversation": "none", "output_modalities": ["text"],
        "instructions": "Count.", "input": [item("Two.")["item"]]});
    let aside = reply(with(aside, no_tools.clone()));
    let spoken = |text: &str| json!({"type": SPEAK, "text": text, "key": "KEY"});
    let mail = |version: u64, messages: Vec<Value>| -> Vec<Value> {
        let envelope = json!({"v": version, "e": "EPOCH"});
        messages
            .into_iter()
            .map(|m| with(m, envelope.clone()))
            .collect()
    };
    let say = |r#gen: u64, text: &str| json!({"t": "say", "turn": format!("g{gen}"), "gen": r#gen, "text": text, "final": true});
    let answer = |id: &str| json!({"t": "answer", "id": id, "status": "done", "text": ""});

    // Short lines, a few tools and both kinds of fallback. It also sends what only the reader
    // may use.
    let guide = with(
        hello_as("com.example.guide", ""),
        json!({"v": 2, "instructions": "Use short lines.", "tools": [tool("follow"), tool("wait")],
            "fallback": {"no_answer": ["What?", "Again?"], "refused": ["No."]},
            "context_budget": {"total_tokens": 4000}, "max_output_tokens": 60, "rejections": true}),
    );
    let guide_messages = [
        turn(1, "Follow me.", json!({"offered": ["follow", "wait"]})),
        ask.clone(),
        slow_ask.clone(),
        turn(2, "Wait.", named("wait")),
        turn(3, "Read it.", json!({"reply": line})),
        turn(4, "Hm?", json!({})),
    ];
    let rejected = |message: u64, field: &str, rule: &str| json!({"t": "rejected", "message": message, "field": field, "rule": rule});
    let guide_conversation = [
        greeted(
            2,
            json!({"decision_model": "disabled", "max_output_tokens": 60, "rejections": true,
                "context_budget": {"total_tokens": 4000, "maximum_tokens": 262_144}}),
        ),
        requests(vec![
            first_session(
                json!({"instructions": "Use short lines.", "max_output_tokens": 60,
                "context_budget": {"total_tokens": 4000}}),
            ),
            context.clone(),
            item("Follow me."),
            session(json!({"tools": [function("follow"), function("wait")]})),
            reply(json!({})),
            aside.clone(),
            context.clone(),
            item("Hm?"),
            reply(no_tools.clone()),
            spoken("What?"),
        ]),
        mail(
            2,
            vec![
                say(1, "Hello."),
                answer("a"),
                rejected(5, "timeout_ms", UNCONFIRMED),
                rejected(6, "tool_choice", UNCONFIRMED),
                with(
                    rejected(7, "reply", "a reply has too many characters"),
                    json!({"maximum": 256}),
                ),
                say(4, "What?"),
            ],
        ),
    ];

    // Long lines, a large catalogue and no fallback. It is not told of its useless result.
    let mut reader = with(
        hello_as(READER, ""),
        json!({"v": 2, "instructions": "Read in full.",
            "tools": (0..500).map(|n| tool(&format!("page{n}"))).collect::<Vec<_>>(),
            "context_budget": {"total_tokens": 33_002}, "max_output_tokens": 2000,
            "exact_instructions": true, "app_reply_length": true, "ask_timeout": true,
            "turn_tool_choice": true, "silent_failure": true, "app_reply": true, "long_reply": true}),
    );
    reader.as_object_mut().unwrap().remove("fallback");
    let reader_messages = [
        slow_ask,
        turn(
            1,
            "Turn the page.",
            with(named("page499"), json!({"max_output_tokens": 1500})),
        ),
        json!({"t": "result", "call": "none", "status": "done"}),
        turn(2, "Hm?", json!({})),
        turn(3, "Read it.", json!({"reply": line})),
    ];
    let reader_conversation = [
        greeted(
            2,
            json!({"decision_model": "disabled", "max_output_tokens": 2000,
                "context_budget": {"total_tokens": 33_002, "maximum_tokens": 262_144},
                "exact_instructions": true, "app_reply_length": true, "turn_tool_choice": true,
                "ask_timeout": {"default_ms": 30_000, "maximum_ms": 2_147_483_647_u64},
                "silent_failure": true, "app_reply": true,
                "long_reply": {"maximum_characters": 4096}}),
        ),
        requests(vec![
            first_session(
                json!({"instructions": "Read in full.", "max_output_tokens": 2000,
                "context_budget": {"total_tokens": 33_002}, "exact_instructions": true,
                "app_reply_length": true}),
            ),
            aside.clone(),
            context.clone(),
            item("Turn the page."),
            reply(
                json!({"tools": [function("page499")], "max_output_tokens": 1500,
                "tool_choice": {"type": "function", "name": "page499"}}),
            ),
            context.clone(),
            item("Hm?"),
            reply(no_tools.clone()),
            context.clone(),
            spoken(&line),
        ]),
        mail(
            2,
            vec![answer("b"), say(1, "Hello."), say(2, ""), say(3, &line)],
        ),
    ];

    // Only the fields that every version of BouBou knows.
    let old = with(
        hello_as("com.example.old", ""),
        json!({"tools": [tool("follow")]}),
    );
    let old_messages = [
        turn(1, "Follow me.", json!({"offered": ["follow"]})),
        ask,
        turn(2, "Hm?", json!({})),
    ];
    let old_conversation = [
        greeted(1, json!({})),
        requests(vec![
            first_session(json!({"instructions": "Speak briefly."})),
            context.clone(),
            item("Follow me."),
            session(json!({"tools": [function("follow")]})),
            reply(json!({})),
            aside,
            context,
            item("Hm?"),
            reply(no_tools),
            spoken("What?"),
        ]),
        mail(1, vec![say(1, "Hello."), answer("a"), say(2, "What?")]),
    ];

    assert_eq!(
        run("k3h9x0q1", &guide, 30, &guide_messages),
        guide_conversation
    );
    assert_eq!(
        run("k3h9x0q2", &reader, 60, &reader_messages),
        reader_conversation
    );
    assert_eq!(
        run("k3h9x0q3", &guide, 30, &guide_messages),
        guide_conversation
    );
    assert_eq!(run("k3h9x0q4", &old, 30, &old_messages), old_conversation);
}

#[test]
fn a_mod_report_can_only_add_the_declared_game_log() {
    let home = Home::new();
    let game = home.0.0.join("Zomboid");
    let mailbox = Mailbox(game.join("mod_storage/Another Mod"));
    fs::create_dir_all(&mailbox.0).unwrap();
    mailbox.app(&[hello_as("projectzomboid", "k3h9x0qa")]);
    fs::write(game.join("console.txt"), "game log tail").unwrap();
    fs::write(game.join("other.txt"), "private data").unwrap();
    let mut watched = home.watch(&[]);
    watched.look(Instant::now());
    let (folder, kind) = watched.found().next().unwrap();
    let mut session = Link::new("m2p7r4tz".into(), Ready::windows(false));
    session.origin = kind.clone();
    let bundle = |log: &str| {
        let report = json!({"note": "It broke.", "turns": [], "mods": [], "log": log});
        session.bundle(&serde_json::from_value(report).unwrap(), folder)
    };
    assert!(bundle("../../console.txt").contains("game log tail"));
    assert!(!bundle("../../other.txt").contains("Game log"));
    #[cfg(unix)]
    {
        fs::remove_file(game.join("console.txt")).unwrap();
        std::os::unix::fs::symlink("other.txt", game.join("console.txt")).unwrap();
        assert!(!bundle("../../console.txt").contains("Game log"));
    }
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
    let mut link = Link::new("m2p7r4tz".into(), Ready::windows(false));
    let bundle = |link: &Link, folder: &Path, log: &str| {
        let report = json!({"note": "It broke.", "turns": [], "mods": [], "log": log});
        link.bundle(&serde_json::from_value(report).unwrap(), folder)
    };
    link.origin = MailboxKind::Shared(READER.into());
    assert!(bundle(&link, &reader, "logs/app.log").contains("mine"));
    assert!(!bundle(&link, &reader, "other/app.log").contains("Game log"));
    link.origin = MailboxKind::Shared("com.example.writer".into());
    fs::write(home.apps().join("near.log"), "secret").unwrap();
    assert!(!bundle(&link, &other.0, "../near.log").contains("Game log"));
    // A fixed place keeps both levels.
    link.origin = MailboxKind::Fixed;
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

    // The second listing reaches the remaining children, including entries after 256.
    mailboxes.expire();
    mailboxes.look(Instant::now());
    assert_eq!(mailboxes.folders().count() - shipped, 200);
    // A given folder needs its app ID, wherever it is in the listing.
    let given: Vec<_> = (0..200)
        .map(|n| home.apps().join(format!("app{n}")))
        .collect();
    let mut all = home.watch(&given.iter().map(PathBuf::as_path).collect::<Vec<_>>());
    all.look(Instant::now() + HEARTBEAT);
    for folder in &given {
        let id = folder.file_name().unwrap().to_str().unwrap();
        assert_eq!(
            all.origin(folder, &mut Vec::new()),
            Some(MailboxKind::Shared(id.to_owned()))
        );
    }

    drop(all);
    for prefix in ["later", "last"] {
        fs::remove_dir_all(home.apps()).unwrap();
        fill(&[prefix]);
        mailboxes.expire();
        mailboxes.look(Instant::now() + HEARTBEAT);
    }
    assert_eq!(mailboxes.folders().count() - shipped, 200);
}

/// A pass of the desktop that lists the folders again now, not only a second after the last time.
fn desktop_pass(group: &mut DesktopGroup, host: &mut Scripted) {
    group.mailboxes.expire();
    group_tick(group, host, false).unwrap();
}

fn desktop_until(
    group: &mut DesktopGroup,
    host: &mut Scripted,
    mailbox: &Mailbox,
    wanted: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        group_tick(group, host, false).unwrap();
        if let Some(found) = mailbox.host().into_iter().find(&wanted) {
            return found;
        }
        assert!(Instant::now() < deadline, "{:?}", mailbox.host());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Says hello and waits until the desktop gives this app its runner.
fn desktop_link(
    group: &mut DesktopGroup,
    host: &mut Scripted,
    mailbox: &Mailbox,
    version: u64,
    greeting: Value,
) -> u64 {
    let epoch = greeting["e"].as_str().unwrap().to_owned();
    app(mailbox, version, [greeting]);
    desktop_until(group, host, mailbox, |m| {
        m["e"] == epoch && m["error"]["code"] == "not_ready"
    });
    app(mailbox, version, [status(&epoch, 2, 1)]);
    let ready = desktop_until(group, host, mailbox, welcomed(&epoch));
    ready["s"].as_u64().unwrap()
}

fn custom(id: &str, epoch: &str, voice: &str) -> Value {
    let mut greeting = hello_as(id, epoch);
    greeting["instructions"] = json!(format!("You are {id}."));
    greeting["voices"] = json!({"pocket-tts": voice});
    greeting["tools"] = json!([{"name": voice, "description": "Act.",
        "parameters": {"type": "object", "properties": {}}}]);
    greeting
}

#[test]
fn a_desktop_finds_an_app_later_and_the_next_one_waits_for_it() {
    for version in [1, 2] {
        let home = Home::new();
        let mut host = Scripted::default();
        let mut group = DesktopGroup::new(home.watch(&[]), |_| false);
        desktop_pass(&mut group, &mut host);
        assert!(group.games.is_empty() && !home.apps().exists());

        let reader = home.add(READER);
        let began = Instant::now();
        let greeting = custom(READER, "k3h9x0qa", "alba");
        let ack = desktop_link(&mut group, &mut host, &reader, version, greeting);
        assert!(began.elapsed() < 4 * HEARTBEAT);
        let folder = reader.0.canonicalize().unwrap();
        let lease = Some((folder.as_path(), true));
        assert_eq!(group.selected_lease(), lease);
        app(
            &reader,
            version,
            [status("k3h9x0qa", 3, ack), {
                let mut words = turn(4);
                words["offered"] = json!(["alba"]);
                words
            }],
        );

        // The reply plays while the next app makes its folder.
        host.playing = true;
        desktop_until(&mut group, &mut host, &reader, |m| m["t"] == "say");
        let (silenced, sent) = (host.silenced, host.sent.len());
        let writer = home.add("com.example.writer");
        let greeting = custom("com.example.writer", "m4j0y1rb", "marius");
        app(&writer, version, [greeting]);
        desktop_pass(&mut group, &mut host);
        app(&writer, version, [status("m4j0y1rb", 2, 0)]);
        desktop_until(&mut group, &mut host, &writer, |m| {
            m["error"]["code"] == "not_ready" && m["error"]["fix"] == "BouBou is in use."
        });
        desktop_until(&mut group, &mut host, &writer, |m| {
            m["t"] == "status" && m["ack"] == 2
        });
        assert_eq!((host.silenced, host.sent.len()), (silenced, sent));
        assert_eq!(
            (group.selected_lease(), &host.restarts[..]),
            (lease, &[true][..])
        );
        host.playing = false;
        let say = desktop_until(&mut group, &mut host, &reader, |m| m["final"] == true);
        assert_eq!(say["text"], "Hello.");
        let own = |host: &Scripted, id: &str, voice: &str| {
            let session = &host.sent[0]["session"];
            assert_eq!(session["instructions"], format!("You are {id}."));
            let chosen = (voice != "alba").then(|| json!({"voice": voice}));
            assert_eq!(session["audio"].get("output"), chosen.as_ref());
            let all = json!(host.sent).to_string();
            let other = if voice == "alba" { "marius" } else { "alba" };
            assert!(all.contains(voice) && !all.contains(other), "{all}");
        };
        own(&host, READER, "alba");
        assert_eq!(group.connected(), Some(App::Shared(READER)));

        // Only its silence hands the runner over.
        host.sent.clear();
        group_tick(&mut group, &mut host, true).unwrap();
        assert_eq!(group.connected(), None);
        app(&writer, version, [status("m4j0y1rb", 3, 0)]);
        let ready = desktop_until(&mut group, &mut host, &writer, welcomed("m4j0y1rb"));
        let mut words = turn(5);
        (words["e"], words["offered"]) = (json!("m4j0y1rb"), json!(["marius"]));
        let ack = ready["s"].as_u64().unwrap();
        app(&writer, version, [status("m4j0y1rb", 4, ack), words]);
        desktop_until(&mut group, &mut host, &writer, |m| m["final"] == true);
        own(&host, "com.example.writer", "marius");
        let writing = Some(App::Shared("com.example.writer"));
        assert_eq!(group.connected(), writing);
        assert_eq!(host.restarts, [true, false, true]);
        let order: Vec<_> = (group.games.iter())
            .map(|game| game.mailboxes.folders().next().unwrap().to_owned())
            .collect();
        assert_eq!(order, [folder, writer.0.canonicalize().unwrap()]);
    }
}

#[test]
fn an_app_hears_why_a_desktop_has_no_runner_yet_and_then_links_in_the_same_epoch() {
    for version in [1, 2] {
        let home = Home::new();
        let mut host = Scripted::default();
        let mut group = DesktopGroup::new(home.watch(&[]), |_| false);
        let reader = home.add(READER);
        app(&reader, version, [custom(READER, "k3h9x0qa", "alba")]);
        let mut wait = |fix: Option<&str>, mailbox: &Mailbox| {
            let told = fix.unwrap_or(GETTING_READY);
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                group.mailboxes.expire();
                group.wait(fix, Game::wait).unwrap();
                let welcomes = mailbox.host().into_iter().filter(|m| m["t"] == "welcome");
                if let Some(newest) = welcomes.max_by_key(|m| m["s"].as_u64())
                    && newest["error"]["fix"] == told
                {
                    assert_eq!(newest["error"]["code"], "not_ready");
                    return newest;
                }
                assert!(Instant::now() < deadline, "{:?}", mailbox.host());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let first = wait(None, &reader);
        app(&reader, version, [status("k3h9x0qa", 2, 1)]);
        wait(Some("Paused."), &reader);
        // One that comes later hears the same at once.
        let writer = home.add("com.example.writer");
        app(
            &writer,
            version,
            [custom("com.example.writer", "m4j0y1rb", "marius")],
        );
        assert_eq!(wait(Some("Paused."), &writer)["s"], 1);
        let last = wait(None, &reader);
        // Nothing is said twice.
        assert_eq!(wait(None, &reader)["s"], last["s"]);
        wait(None, &writer);

        app(
            &reader,
            version,
            [status("k3h9x0qa", 3, last["s"].as_u64().unwrap())],
        );
        let ready = desktop_until(&mut group, &mut host, &reader, welcomed("k3h9x0qa"));
        assert_eq!(ready["b"], first["b"]);
    }
}

/// Linux cannot resolve a path beyond 4096 bytes, but short links still reach the folder.
#[cfg(target_os = "linux")]
#[test]
fn a_desktop_links_in_a_given_folder_whose_path_cannot_be_resolved() {
    let home = Home::new();
    let mut given = home.0.0.clone();
    for step in ["a", "b"] {
        let deep = given.join(vec!["x".repeat(250); 10].join("/"));
        fs::create_dir_all(&deep).unwrap();
        given = home.0.0.join(step);
        link(&deep, &given);
    }
    assert!(given.canonicalize().is_err());
    let mailbox = Mailbox(given);
    let mut host = Scripted::default();
    let mut group = DesktopGroup::new(home.watch(&[&mailbox.0]), |_| false);
    desktop_link(&mut group, &mut host, &mailbox, 2, hello("k3h9x0qa"));
    assert_eq!(group.selected_lease(), Some((mailbox.0.as_path(), true)));
    assert_eq!(group.games.len(), 1);
}

#[test]
fn a_desktop_app_without_a_fresh_running_status_starts_no_runner() {
    let home = Home::new();
    let mut host = Scripted::default();
    let mut group = DesktopGroup::new(home.watch(&[]), |_| false);
    let old = home.add("com.example.old");
    old.app(&[
        hello_as("com.example.old", "k3h9x0qa"),
        status("k3h9x0qa", 2, 0),
    ]);
    old.date(-2 * SILENT.as_millis() as i64);
    let silent = home.add("com.example.silent");
    silent.app(&[hello_as("com.example.silent", "k3h9x0qb")]);
    let paused = home.add("com.example.paused");
    paused.app(&[hello_as("com.example.paused", "k3h9x0qc")]);
    let wrong = home.add("com.example.wrong");
    wrong.app(&[hello_as(READER, "k3h9x0qd")]);
    desktop_pass(&mut group, &mut host);
    let mut pause = status("k3h9x0qc", 2, 0);
    pause["paused"] = json!(true);
    paused.app(&[pause]);
    wrong.app(&[status("k3h9x0qd", 2, 0)]);
    for _ in 0..3 {
        desktop_pass(&mut group, &mut host);
        assert_eq!(group.selected_lease(), None);
    }
    let refused = desktop_until(&mut group, &mut host, &wrong, |m| m["t"] == "welcome");
    assert_eq!(refused["error"]["code"], "update_mod");
    assert_eq!(group.games.len(), 3);
    assert!(old.host().is_empty() && host.restarts.is_empty());
}

/// A pass that offers voice to the apps for which `known` is true.
fn voice_pass(group: &mut DesktopGroup, host: &mut Scripted, known: impl Fn(App) -> bool) {
    group
        .poll(|game, selected| {
            if let Some(epoch) = selected {
                game.activate_desktop(epoch, "test-runner-key", &known);
                game.offer_desktop_voice(&known);
            }
            host.loading = selected.is_none();
            game.tick_with(host, false)?;
            Ok(None::<()>)
        })
        .unwrap();
}

/// As the Windows desktop does, `known` stands for the approved program in front.
#[test]
fn only_the_folder_of_an_approved_app_gives_it_what_the_approval_does() {
    // The app's folder, the `game` it says, the version, whether it asks for the talk key, and
    // whether it gets voice.
    for (folder, game, version, asks, voice) in [
        (READER, READER, 2, true, Some(true)),
        (READER, READER, 2, false, Some(false)),
        (READER, READER, 1, true, Some(false)),
        (
            "com.example.writer",
            "com.example.writer",
            2,
            true,
            Some(false),
        ),
        // Refused, so it never says anything about voice.
        ("com.example.writer", READER, 2, true, None),
    ] {
        let home = Home::new();
        let mailbox = home.add(folder);
        let mut host = Scripted::default();
        let known = |app: App| app == App::Shared(READER);
        let mut group = DesktopGroup::new(home.watch(&[]), known);
        let mut greeting = hello_as(game, "k3h9x0qa");
        if asks {
            greeting["talk_key"] = json!(true);
        }
        // Nothing reads these.
        for field in ["app_id", "program", "programs", "apps", "voice_program"] {
            greeting[field] = json!(format!("{READER}=C:\\Reader\\Reader.exe"));
        }
        app(&mailbox, version, [greeting]);
        voice_pass(&mut group, &mut host, known);
        app(&mailbox, version, [status("k3h9x0qa", 2, 0)]);
        let case = format!("{folder} {game} v{version} {asks}");
        let deadline = Instant::now() + Duration::from_secs(5);
        let welcome = loop {
            voice_pass(&mut group, &mut host, known);
            let mail = mailbox.host();
            let done = |m: &&Value| m["t"] == "welcome" && m["error"]["code"] != "not_ready";
            if let Some(welcome) = mail.iter().find(done) {
                break welcome.clone();
            }
            assert!(Instant::now() < deadline, "{case}: {mail:?}");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(welcome["voice"].as_bool(), voice, "{case}");
        if voice.is_none() {
            assert_eq!(welcome["error"]["code"], "update_mod", "{case}");
            assert_eq!(group.selected_lease(), None, "{case}");
            continue;
        }
        let ack = welcome["s"].as_u64().unwrap();
        app(&mailbox, version, [status("k3h9x0qa", 3, ack)]);
        while group.connected().is_none() {
            assert!(Instant::now() < deadline, "{case}");
            voice_pass(&mut group, &mut host, known);
        }
        assert_eq!(group.connected(), Some(App::Shared(folder)), "{case}");
        // The desktop's menu has a switch for an app that asks, approved or not.
        let switch = (version == 2 && asks).then_some(App::Shared(folder));
        assert_eq!(group.asks_to_talk(), switch, "{case}");
        let talks = group.games[0].talk_until().map(|(app, ..)| app);
        let expected = (voice == Some(true)).then_some(App::Shared(READER));
        assert_eq!(talks, expected, "{case}");
        // Its program still runs, so the runner waits for it.
        away(&mut group.games[0], SILENT.as_millis() as u64 + 1_000);
        voice_pass(&mut group, &mut host, known);
        assert_eq!(group.selected_lease().is_some(), folder == READER, "{case}");
        assert_eq!(group.asks_to_talk(), None, "{case}");
    }
}

/// The person approves its program and withdraws that while the app goes on. `approved` also stands
/// for the program in front.
#[test]
fn an_approval_reaches_an_app_and_leaves_it_in_the_same_conversation() {
    let home = Home::new();
    let mailbox = home.add(READER);
    let mut host = Scripted::default();
    let approved = Arc::new(AtomicBool::new(false));
    let still = Arc::clone(&approved);
    let known = move |app: App| app == App::Shared(READER) && still.load(Ordering::Relaxed);
    let mut group = DesktopGroup::new(home.watch(&[]), known.clone());
    let mut greeting = hello_as(READER, "k3h9x0qa");
    greeting["talk_key"] = json!(true);
    app(&mailbox, 2, [greeting]);
    voice_pass(&mut group, &mut host, &known);
    app(&mailbox, 2, [status("k3h9x0qa", 2, 0)]);
    let deadline = Instant::now() + Duration::from_secs(5);
    let (mut said, mut ack) = (2, 0);
    for on in [false, true, false, true] {
        approved.store(on, Ordering::Relaxed);
        group.look_again();
        ack = loop {
            voice_pass(&mut group, &mut host, &known);
            let mail = mailbox.host();
            let newer = |m: &&Value| m["s"].as_u64() > Some(ack) && welcomed("k3h9x0qa")(m);
            if let Some(welcome) = mail.iter().find(newer) {
                assert_eq!(welcome["voice"], on);
                break welcome["s"].as_u64().unwrap();
            }
            assert!(Instant::now() < deadline, "{mail:?}");
            std::thread::sleep(Duration::from_millis(5));
        };
        said += 1;
        app(&mailbox, 2, [status("k3h9x0qa", said, ack)]);
        while group.games[0].talk_until().is_some() != on || group.asks_to_talk().is_none() {
            assert!(Instant::now() < deadline, "{on}");
            voice_pass(&mut group, &mut host, &known);
        }
    }
    // The link knows now that its program ran, so its end is enough.
    approved.store(false, Ordering::Relaxed);
    away(&mut group.games[0], 2_500);
    voice_pass(&mut group, &mut host, &known);
    assert!(group.games[0].link.epoch.is_none());
}

/// A program that is not approved any more has not ended.
#[test]
fn withdrawing_an_approval_ends_no_conversation() {
    for looks_again in [true, false] {
        let home = Home::new();
        let mailbox = home.add(READER);
        let approved = Arc::new(AtomicBool::new(true));
        let still = Arc::clone(&approved);
        let known = move |_: App| still.load(Ordering::Relaxed);
        let mut group = DesktopGroup::new(home.watch(&[]), known);
        let mut host = Scripted::default();
        let greeting = hello_as(READER, "k3h9x0qa");
        desktop_link(&mut group, &mut host, &mailbox, 2, greeting);
        approved.store(false, Ordering::Relaxed);
        if looks_again {
            group.look_again();
        }
        away(&mut group.games[0], 2_500);
        group_tick(&mut group, &mut host, false).unwrap();
        assert_eq!(group.games[0].link.epoch.is_some(), looks_again);
    }
}

#[test]
fn an_approved_app_is_let_go_sooner_once_its_program_has_ended() {
    for (id, approved) in [(READER, true), ("com.example.writer", false)] {
        let home = Home::new();
        let mailbox = home.add(id);
        let runs = Arc::new(AtomicBool::new(true));
        let still = Arc::clone(&runs);
        let running = move |app: App| app == App::Shared(READER) && still.load(Ordering::Relaxed);
        let mut group = DesktopGroup::new(home.watch(&[]), running);
        let mut host = Scripted::default();
        let greeting = hello_as(id, "k3h9x0qa");
        desktop_link(&mut group, &mut host, &mailbox, 2, greeting);
        runs.store(false, Ordering::Relaxed);
        away(&mut group.games[0], 2_500);
        group_tick(&mut group, &mut host, false).unwrap();
        assert_eq!(group.games[0].link.epoch.is_none(), approved, "{id}");
        // Neither can come back for its runner.
        away(&mut group.games[0], SILENT.as_millis() as u64);
        for _ in 0..2 {
            group_tick(&mut group, &mut host, false).unwrap();
        }
        assert_eq!(group.selected_lease(), None, "{id}");
    }
}

#[test]
fn an_app_in_the_shared_folder_is_never_a_known_game() {
    let game = "projectzomboid";
    for shared in [true, false] {
        let home = Home::new();
        let mailbox = if shared {
            home.add(game)
        } else {
            let shipped = Mailbox(home.0.0.join("Zomboid/Lua/Someone"));
            fs::create_dir_all(&shipped.0).unwrap();
            shipped
        };
        let mut host = Scripted::default();
        // As the Windows desktop does: its program is in front, and only its name counts.
        let known = move |app: App| app == App::Named(game);
        let mut group = DesktopGroup::new(home.watch(&[]), known);
        let pass = |group: &mut _, host: &mut _| voice_pass(group, host, known);
        let mut greeting = hello_as(game, "k3h9x0qa");
        greeting["talk_key"] = json!(true);
        app(&mailbox, 2, [greeting]);
        pass(&mut group, &mut host);
        app(&mailbox, 2, [status("k3h9x0qa", 2, 0)]);
        let deadline = Instant::now() + Duration::from_secs(5);
        let welcome = loop {
            pass(&mut group, &mut host);
            let mail = mailbox.host();
            if let Some(ready) = mail.iter().find(|m| welcomed("k3h9x0qa")(m)) {
                break ready.clone();
            }
            assert!(Instant::now() < deadline, "{mail:?}");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(welcome["voice"], !shared);
        let ack = welcome["s"].as_u64().unwrap();
        app(&mailbox, 2, [status("k3h9x0qa", 3, ack)]);
        while group.connected().is_none() {
            assert!(Instant::now() < deadline);
            pass(&mut group, &mut host);
        }
        let expected = if shared {
            App::Shared(game)
        } else {
            App::Named(game)
        };
        assert_eq!(group.connected(), Some(expected));
        if shared {
            assert!(!mailbox.host().iter().any(|m| m["voice"] == true));
            assert!(group.games[0].talk_until().is_none());
        }
        // The runner stays only for a game that BouBou can still see.
        away(&mut group.games[0], SILENT.as_millis() as u64 + 1_000);
        pass(&mut group, &mut host);
        assert_eq!(group.selected_lease().is_some(), !shared);
    }
}

/// How many games may read and write in a folder.
fn watching(group: &DesktopGroup) -> Vec<bool> {
    group.games.iter().map(|game| game.watching).collect()
}

#[test]
fn a_desktop_app_keeps_its_folder_until_it_leaves_even_if_that_was_renamed() {
    let home = Home::new();
    let mut host = Scripted::default();
    let mut group = DesktopGroup::new(home.watch(&[]), |_| false);
    let old = home.add("com.example.old");
    let greeting = hello_as("com.example.old", "k3h9x0qa");
    let ack = desktop_link(&mut group, &mut host, &old, 1, greeting);

    let new = Mailbox(home.apps().join(READER));
    move_folder(&old.0, &new.0);
    link(&new.0, &old.0);
    for _ in 0..3 {
        desktop_pass(&mut group, &mut host);
    }
    assert_eq!(watching(&group), [true]);
    app(&new, 1, [status("k3h9x0qa", 3, ack), turn(4)]);
    desktop_until(&mut group, &mut host, &new, |m| m["final"] == true);
    assert_eq!(host.restarts, [true]);

    group_tick(&mut group, &mut host, true).unwrap();
    // Its last message goes out before the folder changes hands.
    let deadline = Instant::now() + Duration::from_secs(5);
    while watching(&group) != [false, true] {
        assert!(Instant::now() < deadline);
        desktop_pass(&mut group, &mut host);
    }
    let greeting = hello_as(READER, "m4j0y1rb");
    desktop_link(&mut group, &mut host, &new, 1, greeting);
    assert_eq!(watching(&group), [false, true]);
    let boot = &group.games[1].link.b;
    assert!(
        new.host()
            .iter()
            .all(|m| m["b"].is_null() || m["b"] == *boot)
    );
}

#[test]
fn two_desktop_games_never_share_a_real_folder() {
    let (home, elsewhere, gone) = (Home::new(), Mailbox::new(), Mailbox::new());
    let (first, second) = (elsewhere.0.join("a"), elsewhere.0.join("b"));
    fs::create_dir(&first).unwrap();
    let mut host = Scripted::default();
    // Given twice, and later linked from another given place and from the shared folder.
    let given = [first.as_path(), &first.join("."), &second, &gone.0];
    let mut group = DesktopGroup::new(home.watch(&given), |_| false);
    desktop_pass(&mut group, &mut host);
    assert_eq!(watching(&group), [true, true]);
    link(&first, &second);
    fs::create_dir_all(home.apps()).unwrap();
    link(&first, &home.apps().join(READER));
    let app = Mailbox(first);
    app.app(&[hello("k3h9x0qa")]);
    fs::remove_dir(&gone.0).unwrap();
    desktop_pass(&mut group, &mut host);
    assert_eq!(watching(&group), [true, false]);
    // It comes back in its place, and its game with it.
    fs::create_dir(&gone.0).unwrap();
    desktop_pass(&mut group, &mut host);
    assert_eq!(watching(&group), [true, true]);
    // A place that was a folder of its own can become a link too.
    let greeting = hello("m4j0y1rb");
    desktop_link(&mut group, &mut host, &app, 1, greeting);
    fs::remove_dir(&gone.0).unwrap();
    link(&app.0, &gone.0);
    desktop_pass(&mut group, &mut host);
    assert_eq!(watching(&group), [true, false]);
    assert_eq!(host.restarts, [true]);
}

/// A given place in the shared folder is an app's, even if the app makes it after the start.
#[test]
fn a_desktop_game_given_in_the_shared_folder_needs_its_app_id() {
    let home = Home::new();
    let place = home.apps().join("projectzomboid");
    let mut host = Scripted::default();
    let mut group = DesktopGroup::new(home.watch(&[&place]), |_| true);
    desktop_pass(&mut group, &mut host);
    assert!(group.games.is_empty());
    let mailbox = home.add("projectzomboid");
    mailbox.app(&[hello("k3h9x0qa")]);
    let refused = desktop_until(&mut group, &mut host, &mailbox, |m| m["t"] == "welcome");
    assert_eq!(refused["error"]["code"], "update_mod");
    let greeting = hello_as("projectzomboid", "m4j0y1rb");
    desktop_link(&mut group, &mut host, &mailbox, 1, greeting);
    assert_eq!(watching(&group), [true]);
}

#[test]
fn a_moved_desktop_game_yields_to_the_one_in_its_place() {
    let (home, first, second) = (Home::new(), Mailbox::new(), Mailbox::new());
    let mut host = Scripted::default();
    let mut group = DesktopGroup::new(home.watch(&[&first.0, &second.0]), |_| false);
    desktop_link(&mut group, &mut host, &first, 1, hello("k3h9x0qa"));
    second.app(&[hello("m4j0y1rb")]);
    desktop_pass(&mut group, &mut host);
    second.app(&[status("m4j0y1rb", 2, 0)]);
    desktop_pass(&mut group, &mut host);
    assert!(group.games.iter().all(|game| game.reserved().is_some()));

    written(&mut group);
    fs::remove_dir_all(&first.0).unwrap();
    link(&second.0, &first.0);
    desktop_pass(&mut group, &mut host);
    assert_eq!(watching(&group), [false, true]);
    // It gave its session back, so the other one gets the runner.
    second.app(&[status("m4j0y1rb", 3, 0)]);
    desktop_until(&mut group, &mut host, &second, welcomed("m4j0y1rb"));
    assert_eq!(host.restarts, [true, false, true]);
}

#[test]
fn a_desktop_game_with_a_write_on_its_way_keeps_its_folder() {
    let home = Home::new();
    let mut host = Scripted::default();
    let mut group = DesktopGroup::new(home.watch(&[]), |_| false);
    let old = home.add("com.example.old");
    let greeting = hello_as("com.example.old", "k3h9x0qa");
    desktop_link(&mut group, &mut host, &old, 1, greeting);
    // Nothing can replace a folder of this name.
    written(&mut group);
    let blocked = old.0.join("to_game.json");
    fs::remove_file(&blocked).unwrap();
    fs::create_dir(&blocked).unwrap();
    group_tick(&mut group, &mut host, true).unwrap();
    assert_eq!(group.selected_lease(), None);

    let new = Mailbox(home.apps().join(READER));
    move_folder(&old.0, &new.0);
    link(&new.0, &old.0);
    desktop_pass(&mut group, &mut host);
    assert_eq!(watching(&group), [true]);
    fs::remove_dir(new.0.join("to_game.json")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while watching(&group) != [false, true] {
        assert!(Instant::now() < deadline);
        desktop_pass(&mut group, &mut host);
    }
}

/// An app that keeps changing its ID adds no games without end.
#[test]
fn a_desktop_has_a_limited_number_of_apps_but_always_its_fixed_places() {
    let (home, given) = (Home::new(), Mailbox::new());
    let mut host = Scripted::default();
    let mut group = DesktopGroup::new(home.watch(&[&given.0]), |_| false);
    for n in 0..256 {
        let place = home.0.0.join(format!("gone{n}"));
        let mailbox = Mailboxes::one(place, MailboxKind::Shared(format!("app{n}")));
        group
            .games
            .push(Game::new(mailbox, Ready::waiting()).unwrap());
    }
    let reader = home.add(READER);
    reader.app(&[hello_as(READER, "k3h9x0qa")]);
    desktop_pass(&mut group, &mut host);
    assert_eq!(group.games.len(), 257);
    assert!(
        group.games[256]
            .mailboxes
            .is_one(&given.0.canonicalize().unwrap(), &MailboxKind::Fixed)
    );

    // The first detached slot is still leased. The next one can take a new app.
    let boot = group.games[0].link.b.clone();
    group.kept = Some((0, Instant::now() + desktop::KEPT));
    desktop_pass(&mut group, &mut host);
    assert_eq!(group.games.len(), 257);
    assert_eq!(group.games[0].link.b, boot);
    assert!(group.games[1].mailboxes.is_one(
        &reader.0.canonicalize().unwrap(),
        &MailboxKind::Shared(READER.into())
    ));
}

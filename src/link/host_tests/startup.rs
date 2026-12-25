//! `boubou run` with a slow runner, from its first line to a typed turn. Only the model files and
//! the audio devices are not real.
use super::{shared_folder::*, *};
use crate::{
    audio::CaptureFrame,
    link::Answering,
    live::{Controls, Intent, Model, drive, tests::DeviceQueue},
    modular::{
        Server, Session, Voices,
        desktop::{self, Action, Status},
        run_with,
    },
    talk::Panel,
    test_support::write_program,
};
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::{
        Mutex,
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, Scope, ScopedJoinHandle},
};
use tungstenite::Message as Frame;

const EPOCH: &str = "k3h9x0qa";

/// Loads until the file `loaded` appears, then passes each connection on to the test's own port.
/// The file `end` holds its exit status, or nothing to go on, and an event of up to 125 bytes to
/// send before that. If the file `stubborn` exists at its start, it only closes its connection
/// then, and ignores SIGTERM. It fails to start while another one runs.
const RUNNER: &str = r#"
import fcntl, os, pathlib, signal, socket, sys, threading, time
folder = pathlib.Path(__file__).parent
assert os.environ["BOUBOU_LINK_KEY"]
alone = open(folder / "alone", "w")
fcntl.flock(alone, fcntl.LOCK_EX | fcntl.LOCK_NB)
stubborn = (folder / "stubborn").exists()
if stubborn:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
while not (folder / "loaded").exists():
    time.sleep(0.01)
def pump(source, target):
    try:
        while data := source.recv(65536):
            target.sendall(data)
        target.shutdown(socket.SHUT_WR)
    except OSError:
        pass
def end():
    while not (folder / "end").exists():
        time.sleep(0.01)
    status, event = (folder / "end").read_bytes().split(b"\n")
    if event:
        client.sendall(b"\x81" + bytes([len(event)]) + event)
        time.sleep(0.6)
    if stubborn:
        client.shutdown(socket.SHUT_RDWR)
    elif status:
        os._exit(int(status))
threading.Thread(target=end, daemon=True).start()
listener = socket.socket(fileno=int(os.environ["BOUBOU_RUNNER_SOCKET"]))
listener.listen()
while True:
    client = listener.accept()[0]
    server = socket.create_connection(("127.0.0.1", int((folder / "port").read_text())))
    for pair in ((client, server), (server, client)):
        threading.Thread(target=pump, args=pair, daemon=True).start()
"#;

/// The packaged runner and the installed runtime.
struct Package {
    folder: Mailbox,
    listener: TcpListener,
}

impl Package {
    fn new() -> Self {
        let folder = Mailbox::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        fs::write(folder.0.join("port"), port.to_string()).unwrap();
        fs::write(folder.0.join("mac.py"), RUNNER).unwrap();
        let digest = "a".repeat(64);
        let runtime =
            json!({"size": 1, "sha256": digest, "tree_sha256": digest, "min_macos": "15"});
        fs::write(folder.0.join("runtime.json"), runtime.to_string()).unwrap();
        fs::create_dir(folder.0.join("bin")).unwrap();
        write_program(
            &folder.0.join("bin/python3"),
            "#!/bin/sh\nexec python3 \"$@\"\n",
        );
        Self { folder, listener }
    }

    fn loaded(&self) {
        fs::write(self.folder.0.join("loaded"), "").unwrap();
    }

    /// Answers each conversation of the runner as `Scripted` does. The words "Fail." get no reply,
    /// and "Wait." none before the runner ends.
    fn serve(&self) {
        let listener = self.listener.try_clone().unwrap();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut socket) = tungstenite::accept(stream.unwrap()) else {
                    continue;
                };
                let mut host = Scripted::default();
                let mut events = vec![json!({"type": "session.created",
                    "session": {"id": "session", "type": "realtime"}})];
                loop {
                    for event in events.drain(..) {
                        let _ = socket.send(Frame::Text(event.to_string().into()));
                    }
                    match socket.read() {
                        Ok(Frame::Text(text)) => {
                            if text.contains("conversation.item.create") {
                                host.fails = text.contains("Fail.");
                                host.hangs = text.contains("Wait.");
                            }
                            host.send_event(serde_json::from_str(&text).unwrap())
                                .unwrap();
                            events.extend(host.events.drain(..));
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
        });
    }
}

struct NoKeys;

impl Controls for NoKeys {
    fn next(&mut self, _panel: &mut Panel) -> Result<Option<Intent>> {
        thread::sleep(Duration::from_millis(5));
        Ok(None)
    }
}

fn run(
    home: &Home,
    package: &Package,
    stopped: &AtomicBool,
    prepared: Receiver<Result<()>>,
    opened: Receiver<()>,
) -> Result<()> {
    let folder = &package.folder.0;
    run_with(
        "kokoro:82m",
        &folder.join("cache"),
        true,
        None,
        false,
        false,
        &Voices::default(),
        false,
        &[],
        Some(home.watch(&[])),
        None,
        stopped,
        || {
            prepared.recv().unwrap()?;
            Ok((folder.clone(), folder.clone()))
        },
        |model: Model, game: Option<Answering>| {
            opened.recv().unwrap();
            let (_microphone, captured) = channel::<CaptureFrame>();
            let mut game = game.map(Answering::finish).transpose()?;
            let mut device = DeviceQueue::default();
            drive(
                model,
                &mut device,
                &captured,
                stopped,
                false,
                game.as_mut(),
                &mut NoKeys,
            )
        },
    )
    .inspect_err(|error| eprintln!("The run ended: {error:#}"))
}

/// `boubou run kokoro:82m` on a thread of its own. The model files are ready, and the audio
/// devices open, once the test says so. A test that fails ends it too.
struct Run<'a> {
    prepare: Sender<Result<()>>,
    open: SyncSender<()>,
    stopped: &'a AtomicBool,
    thread: Option<ScopedJoinHandle<'a, Result<()>>>,
}

impl<'a> Run<'a> {
    fn start<'env>(
        scope: &'a Scope<'a, 'env>,
        home: &'a Home,
        package: &'a Package,
        stopped: &'a AtomicBool,
    ) -> Self {
        // The devices open only once the runner is ready, and `open` waits for that.
        let ((prepare, prepared), (open, opened)) = (channel(), sync_channel(0));
        let thread = scope.spawn(move || run(home, package, stopped, prepared, opened));
        Self {
            prepare,
            open,
            stopped,
            thread: Some(thread),
        }
    }

    fn end(mut self) -> anyhow::Error {
        self.thread.take().unwrap().join().unwrap().unwrap_err()
    }

    fn stop(self) {
        self.stopped.store(true, Ordering::SeqCst);
        let end = self.end();
        assert!(end.is::<crate::Cancelled>(), "{end:#}");
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
    }
}

/// An app that says hello and then sends its status, as a running one does.
struct App<'a> {
    mailbox: &'a Mailbox,
    version: u64,
    s: u64,
    ack: u64,
    /// Whether it ever got a successful welcome.
    welcomed: bool,
    sent: Instant,
}

impl<'a> App<'a> {
    fn hello(mailbox: &'a Mailbox, version: u64, game: &str, epoch: &str) -> Self {
        Self::greet(mailbox, version, hello_as(game, epoch))
    }

    /// An app that names the model sets it works with.
    fn naming(mailbox: &'a Mailbox, epoch: &str, profiles: Value) -> Self {
        let mut hello = hello_as(READER, epoch);
        hello["profiles"] = profiles;
        Self::greet(mailbox, 2, hello)
    }

    fn greet(mailbox: &'a Mailbox, version: u64, hello: Value) -> Self {
        app(mailbox, version, [hello]);
        Self {
            mailbox,
            version,
            s: 1,
            ack: 0,
            welcomed: false,
            sent: Instant::now(),
        }
    }

    fn until(&mut self, epoch: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(found) = self.read(epoch).into_iter().find(&wanted) {
                return found;
            }
            assert!(Instant::now() < deadline, "{:?}", self.mailbox.host());
            self.beat(epoch);
        }
    }

    /// Stays alive until something other than its mailbox has changed.
    fn wait(&mut self, epoch: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline);
            self.read(epoch);
            self.beat(epoch);
        }
    }

    fn read(&mut self, epoch: &str) -> Vec<Value> {
        let mail = self.mailbox.host();
        if let Some(last) = mail.iter().rfind(|m| m["e"] == epoch) {
            self.ack = last["s"].as_u64().unwrap();
        }
        self.welcomed |= mail.iter().any(|m| m["text"] == true);
        mail
    }

    fn beat(&mut self, epoch: &str) {
        if self.ack > 0 && self.sent.elapsed() > HEARTBEAT / 2 {
            self.s += 1;
            app(
                self.mailbox,
                self.version,
                [status(epoch, self.s, self.ack)],
            );
            self.sent = Instant::now();
        }
        thread::sleep(Duration::from_millis(5));
    }

    /// Acknowledges what it has read and sends a typed turn.
    fn turn(&mut self, epoch: &str, r#gen: u64, input: &str) {
        let turn = json!({"e": epoch, "s": self.s + 2, "t": "turn", "id": format!("g{gen}"),
            "gen": r#gen, "input": input, "state": {}, "offered": []});
        let latest = status(epoch, self.s + 1, self.ack);
        app(self.mailbox, self.version, [latest, turn]);
        self.s += 2;
    }

    fn end_of(&mut self, epoch: &str, r#gen: u64) -> Value {
        let id = format!("g{gen}");
        self.until(epoch, |m| {
            m["t"] == "say" && m["turn"] == id && m["final"] == true
        })
    }

    fn answer(&mut self, epoch: &str, r#gen: u64, input: &str) -> Value {
        self.turn(epoch, r#gen, input);
        self.end_of(epoch, r#gen)
    }

    /// Waits for two more heartbeats, and returns the last.
    fn heartbeats(&mut self, epoch: &str) -> u64 {
        let mut last = 0;
        for _ in 0..3 {
            let beat = self.until(epoch, |m| {
                m["t"] == "status" && m["s"].as_u64() > Some(last)
            });
            last = beat["s"].as_u64().unwrap();
        }
        last
    }
}

fn code(epoch: &str, code: &str) -> impl Fn(&Value) -> bool {
    move |m| m["t"] == "welcome" && m["e"] == epoch && m["error"]["code"] == code
}

#[test]
fn an_app_waits_through_a_slow_start_and_then_completes_a_typed_turn() {
    for version in [1, 2] {
        let (home, package) = (Home::new(), Package::new());
        package.serve();
        let stopped = AtomicBool::new(false);
        thread::scope(|scope| {
            let run = Run::start(scope, &home, &package, &stopped);
            let reader = home.add(READER);
            let began = Instant::now();
            let mut reading = App::hello(&reader, version, READER, EPOCH);
            let waiting = reading.until(EPOCH, code(EPOCH, "not_ready"));
            assert!(began.elapsed() < 4 * HEARTBEAT);
            // While the files are prepared, the runner loads and the audio devices open.
            reading.heartbeats(EPOCH);
            run.prepare.send(Ok(())).unwrap();
            reading.heartbeats(EPOCH);
            package.loaded();
            let last = reading.heartbeats(EPOCH);
            assert!(!reading.welcomed);

            run.open.send(()).unwrap();
            let welcome = reading.until(EPOCH, welcomed(EPOCH));
            assert_eq!(welcome["b"], waiting["b"]);
            assert!(welcome["s"].as_u64().unwrap() > last);
            let ack = welcome["s"].as_u64().unwrap();
            let s = reading.s + 1;
            app(&reader, version, [status(EPOCH, s, ack), turn(s + 1)]);
            reading.s = s + 1;
            let say = reading.until(EPOCH, |m| m["t"] == "say" && m["final"] == true);
            assert_eq!(
                (&say["turn"], &say["text"]),
                (&json!("g1"), &json!("Hello."))
            );
            run.stop();
        });
    }
}

#[test]
fn an_app_with_another_id_is_refused_through_a_slow_start_and_after_it() {
    let (home, package) = (Home::new(), Package::new());
    package.serve();
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        let run = Run::start(scope, &home, &package, &stopped);
        let reader = home.add(READER);
        let mut other = App::hello(&reader, 2, "com.example.other", EPOCH);
        let refused = other.until(EPOCH, code(EPOCH, "update_mod"));
        assert!(refused["error"]["fix"].as_str().unwrap().contains(READER));
        run.prepare.send(Ok(())).unwrap();
        package.loaded();
        run.open.send(()).unwrap();
        // Longer than a waiting app needs for its welcome.
        other.heartbeats(EPOCH);
        other.heartbeats(EPOCH);
        assert!(!other.welcomed);

        let mut fixed = App::hello(&reader, 2, READER, "m4j0y1rb");
        let welcome = fixed.until("m4j0y1rb", welcomed("m4j0y1rb"));
        assert_eq!(welcome["b"], refused["b"]);
        run.stop();
    });
}

#[test]
fn a_start_that_fails_or_is_cancelled_stops_answering() {
    for cancelled in [false, true] {
        let (home, package) = (Home::new(), Package::new());
        let stopped = AtomicBool::new(false);
        thread::scope(|scope| {
            let run = Run::start(scope, &home, &package, &stopped);
            let reader = home.add(READER);
            let mut reading = App::hello(&reader, 2, READER, EPOCH);
            reading.until(EPOCH, code(EPOCH, "not_ready"));
            if cancelled {
                run.prepare.send(Ok(())).unwrap();
                reading.heartbeats(EPOCH);
                stopped.store(true, Ordering::SeqCst);
            } else {
                run.prepare
                    .send(Err(anyhow::anyhow!("No model files")))
                    .unwrap();
            }
            let end = run.end();
            assert_eq!(end.is::<crate::Cancelled>(), cancelled, "{end:#}");
            // Nothing answers any more.
            let last = reader.host();
            assert!(!last.is_empty() && !reading.welcomed);
            app(&reader, 2, [status(EPOCH, reading.s + 1, 1)]);
            thread::sleep(2 * HEARTBEAT);
            assert_eq!(reader.host(), last);
        });
    }
}

#[test]
fn a_typed_turn_works_after_one_whose_reply_failed() {
    let (home, package) = (Home::new(), Package::new());
    package.serve();
    package.loaded();
    let stopped = AtomicBool::new(false);
    thread::scope(|scope| {
        let run = Run::start(scope, &home, &package, &stopped);
        run.prepare.send(Ok(())).unwrap();
        run.open.send(()).unwrap();
        let reader = home.add(READER);
        let mut greeting = hello_as(READER, EPOCH);
        greeting["silent_failure"] = json!(true);
        app(&reader, 2, [greeting]);
        let mut reading = App {
            mailbox: &reader,
            version: 2,
            s: 1,
            ack: 0,
            welcomed: false,
            sent: Instant::now(),
        };
        let welcome = reading.until(EPOCH, welcomed(EPOCH));
        let ack = welcome["s"].as_u64().unwrap();
        app(&reader, 2, [status(EPOCH, reading.s + 1, ack)]);
        reading.s += 1;
        for (id, r#gen, input, text) in [("g1", 1, "Fail.", ""), ("g2", 2, "Hi.", "Hello.")] {
            reading.s += 1;
            app(
                &reader,
                2,
                [
                    json!({"e": EPOCH, "s": reading.s, "t": "turn", "id": id, "gen": r#gen,
                        "input": input, "state": {}, "offered": []}),
                ],
            );
            let say = reading.until(EPOCH, |m| {
                m["t"] == "say" && m["turn"] == id && m["final"] == true
            });
            assert_eq!(say["text"], text);
        }
        run.stop();
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_runner_that_lost_its_model_says_so_also_after_the_reply_that_failed_for_it() {
    const LOST: &str = "The local model stopped. Start Boubou again.";
    let reply = r#"{"type":"response.done","response":{"id":"r","status":"failed"}}"#;
    for (status, event, expected) in [
        ("71", "", LOST),
        ("71", reply, LOST),
        ("1", reply, "Lost connection to the modular voice runner"),
    ] {
        let (home, package) = (Home::new(), Package::new());
        package.serve();
        package.loaded();
        let stopped = AtomicBool::new(false);
        thread::scope(|scope| {
            let run = Run::start(scope, &home, &package, &stopped);
            run.prepare.send(Ok(())).unwrap();
            run.open.send(()).unwrap();
            let folder = &package.folder.0;
            fs::write(folder.join("end-partial"), format!("{status}\n{event}")).unwrap();
            fs::rename(folder.join("end-partial"), folder.join("end")).unwrap();
            let since = Instant::now();
            let error = format!("{:#}", run.end());
            assert!(error.starts_with(expected), "{error}");
            assert!(since.elapsed() < Duration::from_secs(4));
        });
    }
}

/// The Mac app's setup with the stand-in runner. The files are ready once the test says so.
struct MacSetup<'a> {
    script: PathBuf,
    /// The model sets that it began to prepare, the last of them at the end.
    begun: Mutex<Vec<&'static str>>,
    prepared: Mutex<Receiver<Result<()>>>,
    stopped: &'a AtomicBool,
}

impl desktop::Setup for MacSetup<'_> {
    fn begun(&self) -> Option<&'static str> {
        self.begun.lock().unwrap().last().copied()
    }

    fn prepare(&self, profile: &'static str, _: &AtomicBool, _: &impl Fn(Status)) -> Result<()> {
        self.begun.lock().unwrap().push(profile);
        let prepared = self.prepared.lock().unwrap();
        while !self.stopped.load(Ordering::SeqCst) {
            if let Ok(result) = prepared.recv_timeout(Duration::from_millis(10)) {
                return result;
            }
        }
        Err(crate::Cancelled.into())
    }

    fn prepare_actions(&self, _: &AtomicBool, _: &Mutex<(u64, u64)>) -> Result<()> {
        unreachable!("the app asked for no actions")
    }

    fn launch(&self, _: &'static str, key: &str, stop: &AtomicBool) -> Result<(Server, Session)> {
        desktop::launch_script(&self.script, key, stop)
    }

    fn remove(&self) -> Result<()> {
        unreachable!("nobody removed the files")
    }
}

/// Ends the Mac app's loop, also when the test fails.
struct Quit<'a>(Sender<Action>, &'a AtomicBool);

impl Drop for Quit<'_> {
    fn drop(&mut self) {
        self.1.store(true, Ordering::SeqCst);
        let _ = self.0.send(Action::Quit);
    }
}

#[test]
fn the_mac_app_answers_through_a_failed_setup_a_pause_and_a_lost_runner() {
    const SECRET: &str = "/Users/mara/model.bin is damaged";
    let (home, package) = (Home::new(), Package::new());
    package.serve();
    package.loaded();
    let (act, actions) = channel();
    let (prepare, prepared) = channel();
    let stopped = AtomicBool::new(false);
    let setup = MacSetup {
        script: package.folder.0.join("mac.py"),
        begun: Mutex::default(),
        prepared: Mutex::new(prepared),
        stopped: &stopped,
    };
    let window = Mutex::new(Vec::new());
    thread::scope(|scope| {
        let quit = Quit(act, &stopped);
        let (home, setup, window) = (&home, &setup, &window);
        let app_loop = scope.spawn(move || {
            let show = |status| {
                if let Status::Attention(text) = status {
                    window.lock().unwrap().push(text);
                }
            };
            desktop::answer(setup, home.watch(&[]), &actions, true, &mut true, show)
        });
        let act = |action| quit.0.send(action).unwrap();
        let told = |fix: &'static str| {
            move |m: &Value| m["error"]["code"] == "not_ready" && m["error"]["fix"] == fix
        };
        let failed = "Open BouBou to see what went wrong, then choose Retry.";
        let paused = "Open BouBou and choose Resume to finish the setup.";
        let reader = home.add(READER);
        let mut reading = App::hello(&reader, 2, READER, EPOCH);
        let first = reading.until(EPOCH, told(GETTING_READY));

        prepare.send(Err(anyhow::anyhow!(SECRET))).unwrap();
        reading.until(EPOCH, told(failed));
        assert_eq!(*window.lock().unwrap(), [SECRET]);
        assert!(!json!(reader.host()).to_string().contains("mara"));
        // The person can choose Pause just before the window shows the failure.
        for retry in [false, true] {
            if retry {
                act(Action::Start);
                reading.until(EPOCH, told(GETTING_READY));
            }
            act(Action::Pause);
            reading.until(EPOCH, told(paused));
        }
        prepare.send(Ok(())).unwrap();
        act(Action::Start);
        reading.until(EPOCH, told(GETTING_READY));

        prepare.send(Ok(())).unwrap();
        let welcome = reading.until(EPOCH, welcomed(EPOCH));
        assert_eq!(welcome["b"], first["b"]);
        assert_eq!(reading.answer(EPOCH, 1, "Hi.")["text"], "Hello.");

        let end = package.folder.0.join("end");
        fs::write(end.with_extension("partial"), "1\n").unwrap();
        reading.turn(EPOCH, 2, "Wait.");
        let sent = reading.s;
        reading.until(EPOCH, |m| {
            m["mode"] == "thinking" && m["ack"].as_u64() >= Some(sent)
        });
        fs::rename(end.with_extension("partial"), &end).unwrap();
        assert_eq!(reading.end_of(EPOCH, 2)["text"], "What?");
        let lost = reading.until(EPOCH, told(failed));
        assert_eq!(lost["b"], first["b"]);
        reading.heartbeats(EPOCH);
        assert_eq!(window.lock().unwrap().len(), 2);

        fs::remove_file(&end).unwrap();
        let stubborn = package.folder.0.join("stubborn");
        fs::write(&stubborn, "").unwrap();
        act(Action::Start);
        reading.until(EPOCH, told(GETTING_READY));
        prepare.send(Ok(())).unwrap();
        let again = reading.until(EPOCH, welcomed(EPOCH));
        assert_eq!(again["b"], first["b"]);
        assert!(again["s"].as_u64() > lost["s"].as_u64());
        assert_eq!(reading.answer(EPOCH, 3, "Hi.")["text"], "Hello.");

        // This runner takes ten seconds to go. The app and the window hear of it at once, and
        // the next runner waits.
        fs::write(end.with_extension("partial"), "\n").unwrap();
        fs::rename(end.with_extension("partial"), &end).unwrap();
        let since = Instant::now();
        reading.until(EPOCH, told(failed));
        reading.heartbeats(EPOCH);
        assert_eq!(window.lock().unwrap().len(), 3);
        fs::remove_file(&end).unwrap();
        fs::remove_file(&stubborn).unwrap();
        prepare.send(Ok(())).unwrap();
        act(Action::Start);
        reading.until(EPOCH, told(GETTING_READY));
        assert!(since.elapsed() < Duration::from_secs(8));
        reading.until(EPOCH, welcomed(EPOCH));
        assert!(since.elapsed() > Duration::from_secs(9));
        assert_eq!(reading.answer(EPOCH, 4, "Hi.")["text"], "Hello.");
        drop(quit);
        app_loop.join().unwrap().unwrap();
    });
}

#[test]
fn the_mac_app_prepares_nothing_before_the_first_app_asks() {
    // Opened by a person, and started at login.
    for opened in [true, false] {
        let (home, package) = (Home::new(), Package::new());
        package.serve();
        package.loaded();
        let (act, actions) = channel();
        let (prepare, prepared) = channel();
        let stopped = AtomicBool::new(false);
        let setup = MacSetup {
            script: package.folder.0.join("mac.py"),
            begun: Mutex::default(),
            prepared: Mutex::new(prepared),
            stopped: &stopped,
        };
        let window = Mutex::new(Vec::new());
        thread::scope(|scope| {
            let quit = Quit(act, &stopped);
            let (home, setup, window) = (&home, &setup, &window);
            let app_loop = scope.spawn(move || {
                let show = |status| window.lock().unwrap().push(status);
                desktop::answer(setup, home.watch(&[]), &actions, false, &mut true, show)
            });
            let act = |action| quit.0.send(action).unwrap();
            if opened {
                // Opening it again says the same again.
                for times in 1..=2 {
                    act(Action::Start);
                    until(|| window.lock().unwrap().len() == 2 * times);
                }
            }
            thread::sleep(Duration::from_millis(500));
            assert!(desktop::Setup::begun(setup).is_none());
            let window = window.lock().unwrap();
            let said = [Status::Checking, Status::Standby];
            assert!(window.chunks(2).all(|shown| *shown == said));
            assert_eq!(window.len(), if opened { 4 } else { 0 });
            drop(window);

            let reader = home.add(READER);
            let mut reading = App::hello(&reader, 2, READER, EPOCH);
            reading.wait(EPOCH, || desktop::Setup::begun(setup).is_some());
            assert!(!reading.welcomed);
            prepare.send(Ok(())).unwrap();
            reading.until(EPOCH, welcomed(EPOCH));
            assert_eq!(reading.answer(EPOCH, 1, "Hi.")["text"], "Hello.");
            drop(quit);
            app_loop.join().unwrap().unwrap();
        });
    }
}

#[test]
fn the_mac_app_prepares_the_models_that_the_app_names() {
    const GERMAN: &str = "pocket-tts:german";
    const FRENCH: &str = "pocket-tts:french";
    let (home, package) = (Home::new(), Package::new());
    package.serve();
    package.loaded();
    let (act, actions) = channel();
    let (prepare, prepared) = channel();
    let stopped = AtomicBool::new(false);
    let setup = MacSetup {
        script: package.folder.0.join("mac.py"),
        begun: Mutex::default(),
        prepared: Mutex::new(prepared),
        stopped: &stopped,
    };
    thread::scope(|scope| {
        let _quit = Quit(act, &stopped);
        let (home, setup) = (&home, &setup);
        scope.spawn(move || {
            desktop::answer(setup, home.watch(&[]), &actions, true, &mut true, |_| ()).unwrap();
        });
        let begun = || setup.begun.lock().unwrap().clone();
        let reader = home.add(READER);
        // An unknown one and one whose terms a person has to accept.
        let mut reading = App::naming(&reader, "none0001", json!(["future:1b", "mms-tts:eng"]));
        reading.until("none0001", code("none0001", "unsupported_model"));
        reading.heartbeats("none0001");
        assert!(begun().is_empty());

        let mut reading = App::hello(&reader, 2, READER, "default1");
        reading.wait("default1", || begun() == [desktop::PROFILE]);
        let mut reading = App::naming(&reader, EPOCH, json!(["future:1b", GERMAN, "kokoro:82m"]));
        reading.until(EPOCH, code(EPOCH, "not_ready"));
        // The setup for the other models gives way, and its runner is not for this app.
        prepare.send(Ok(())).unwrap();
        reading.wait(EPOCH, || begun() == [desktop::PROFILE, GERMAN]);
        assert!(!reading.welcomed);
        prepare.send(Ok(())).unwrap();
        let welcome = reading.until(EPOCH, welcomed(EPOCH));
        assert_eq!(welcome["profile"], GERMAN);
        assert_eq!(reading.answer(EPOCH, 1, "Hi.")["text"], "Hello.");

        // Models that BouBou cannot get stop only the apps that need them.
        let mut reading = App::naming(&reader, "french01", json!([FRENCH]));
        reading.wait("french01", || begun().last() == Some(&FRENCH));
        prepare.send(Err(anyhow::anyhow!("No space"))).unwrap();
        reading.until("french01", |m| {
            m["error"]["fix"] == "Open BouBou to see what went wrong, then choose Retry."
        });
        let mut reading = App::hello(&reader, 2, READER, "default2");
        reading.wait("default2", || begun().last() == Some(&desktop::PROFILE));
        prepare.send(Ok(())).unwrap();
        reading.until("default2", welcomed("default2"));
    });
}

/// Serves the file "abcdef". While `lost`, it drops each connection: the first after three bytes,
/// the others at once.
struct Hub {
    port: u16,
    lost: AtomicBool,
    /// When each connection came, and the range it asked for once the server is back.
    asked: Mutex<Vec<(Instant, String)>>,
}

impl Hub {
    fn new() -> &'static Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hub: &Self = Box::leak(Box::new(Self {
            port: listener.local_addr().unwrap().port(),
            lost: AtomicBool::new(true),
            asked: Mutex::default(),
        }));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut asked = hub.asked.lock().unwrap();
                asked.push((Instant::now(), String::new()));
                let lost = hub.lost.load(Ordering::SeqCst);
                if lost && asked.len() > 1 {
                    continue;
                }
                for line in BufReader::new(&stream).lines() {
                    let line = line.unwrap().to_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(range) = line.strip_prefix("range: ") {
                        asked.last_mut().unwrap().1 = range.into();
                    }
                }
                let answer = if asked.last().unwrap().1 == "bytes=3-5" {
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\n\
                     Content-Range: bytes 3-5/6\r\nConnection: close\r\n\r\ndef"
                } else if lost {
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc"
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef"
                };
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        hub
    }

    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }

    fn files(&self, sha256: &str) -> Value {
        json!([{"path": MODEL, "url": format!("http://127.0.0.1:{}/model", self.port),
            "size": 6, "sha256": sha256}])
    }
}

const MODEL: &str = "hub/models--test--setup/snapshots/1/model.bin";
const ABCDEF: &str = "bef57ec7f53a6d40beb640a780a639c83bc29ac8a9816f1fc6c5c6dcd93c4721";

fn until(done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
}

/// The Mac app's setup with its real download from a `Hub`.
struct MacDownload<'a> {
    package: &'a Package,
    files: Value,
    ended: Mutex<Sender<()>>,
}

impl desktop::Setup for MacDownload<'_> {
    fn begun(&self) -> Option<&'static str> {
        Some(desktop::PROFILE)
    }

    fn prepare(&self, _: &'static str, stop: &AtomicBool, show: &impl Fn(Status)) -> Result<()> {
        let root = self.package.folder.0.join("files");
        fs::create_dir_all(&root).unwrap();
        let result = desktop::fetch_files(&root, self.files.clone(), stop, u32::MAX, show);
        let _ = self.ended.lock().unwrap().send(());
        result
    }

    fn prepare_actions(&self, _: &AtomicBool, _: &Mutex<(u64, u64)>) -> Result<()> {
        unreachable!("the app asked for no actions")
    }

    fn launch(&self, _: &'static str, key: &str, stop: &AtomicBool) -> Result<(Server, Session)> {
        desktop::launch_script(&self.package.folder.0.join("mac.py"), key, stop)
    }

    fn remove(&self) -> Result<()> {
        unreachable!("nobody removed the files")
    }
}

#[test]
fn the_mac_setup_waits_for_a_connection_and_goes_on_where_it_stopped() {
    let (home, package, hub) = (Home::new(), Package::new(), Hub::new());
    package.serve();
    package.loaded();
    let (act, actions) = channel();
    let stopped = AtomicBool::new(false);
    let setup = MacDownload {
        package: &package,
        files: hub.files(ABCDEF),
        ended: Mutex::new(channel().0),
    };
    let window = Mutex::new(Vec::new());
    thread::scope(|scope| {
        let quit = Quit(act, &stopped);
        let (home, setup, window) = (&home, &setup, &window);
        let app_loop = scope.spawn(move || {
            let show = |status| window.lock().unwrap().push(status);
            desktop::answer(setup, home.watch(&[]), &actions, true, &mut true, show)
        });
        let act = |action| quit.0.send(action).unwrap();
        let shows = |status| window.lock().unwrap().last() == Some(&status);
        let told = |fix: &'static str| {
            move |m: &Value| m["error"]["code"] == "not_ready" && m["error"]["fix"] == fix
        };
        let reader = home.add(READER);
        let mut reading = App::hello(&reader, 2, READER, EPOCH);
        reading.until(EPOCH, told(GETTING_READY));

        // The loop answers while the pauses grow, and the window does not promise a download.
        reading.wait(EPOCH, || shows(Status::Waiting));
        let since = window.lock().unwrap().len();
        reading.heartbeats(EPOCH);
        reading.wait(EPOCH, || hub.asked() > 4);
        let steps: Vec<_> = hub.asked.lock().unwrap().iter().map(|a| a.0).collect();
        // 0.2, 0.4, 0.8 and 1.6 seconds.
        assert!(steps[4] - steps[0] > Duration::from_secs(2));
        assert!(
            window.lock().unwrap()[since..]
                .iter()
                .all(|s| *s == Status::Waiting)
        );
        reading.heartbeats(EPOCH);
        assert!(!reading.welcomed);

        act(Action::Pause);
        reading.until(
            EPOCH,
            told("Open BouBou and choose Resume to finish the setup."),
        );
        assert!(shows(Status::Paused));
        act(Action::Start);
        reading.until(EPOCH, told(GETTING_READY));

        // After the fourth try the pause is 1.6 seconds. Retry now ends it.
        let before = hub.asked();
        reading.wait(EPOCH, || hub.asked() > before + 3);
        reading.wait(EPOCH, || shows(Status::Waiting));
        let since = Instant::now();
        hub.lost.store(false, Ordering::SeqCst);
        act(Action::Start);
        until(|| hub.asked() > before + 4);
        assert!(since.elapsed() < Duration::from_secs(1));

        reading.until(EPOCH, welcomed(EPOCH));
        assert_eq!(reading.answer(EPOCH, 1, "Hi.")["text"], "Hello.");
        assert_eq!(hub.asked.lock().unwrap().last().unwrap().1, "bytes=3-5");
        let model = package.folder.0.join("files").join(MODEL);
        assert_eq!(fs::read(model).unwrap(), b"abcdef");
        let window = window.lock().unwrap();
        assert!(window.contains(&Status::Download(6, 6)));
        assert!(!window.iter().any(|s| matches!(s, Status::Attention(_))));
        drop(window);
        drop(quit);
        app_loop.join().unwrap().unwrap();
    });
}

#[test]
fn what_an_earlier_mac_setup_left_goes_on_after_its_app_has_left() {
    let (home, package, hub) = (Home::new(), Package::new(), Hub::new());
    package.serve();
    package.loaded();
    let (act, actions) = channel();
    let stopped = AtomicBool::new(false);
    let setup = MacDownload {
        package: &package,
        files: hub.files(ABCDEF),
        ended: Mutex::new(channel().0),
    };
    let window = Mutex::new(Vec::new());
    thread::scope(|scope| {
        let _quit = Quit(act, &stopped);
        let (home, setup, window) = (&home, &setup, &window);
        // Started at login, so nobody asks for a setup.
        scope.spawn(move || {
            let show = |status| window.lock().unwrap().push(status);
            desktop::answer(setup, home.watch(&[]), &actions, false, &mut true, show)
        });
        let shows = |status| window.lock().unwrap().last() == Some(&status);
        let reader = home.add(READER);
        let mut reading = App::hello(&reader, 2, READER, EPOCH);
        reading.wait(EPOCH, || shows(Status::Waiting));
        // BouBou gives an app up after 5 seconds of silence.
        thread::sleep(Duration::from_secs(6));
        hub.lost.store(false, Ordering::SeqCst);
        until(|| shows(Status::Ready));
        let window = window.lock().unwrap();
        assert!(window.contains(&Status::Download(6, 6)) && window.contains(&Status::Testing));
    });
}

#[test]
fn pause_and_quit_end_the_mac_setups_wait_for_a_connection_at_once() {
    for action in [Action::Pause, Action::Quit] {
        let (home, package, hub) = (Home::new(), Package::new(), Hub::new());
        let (act, actions) = channel();
        let (ended, end) = channel();
        let stopped = AtomicBool::new(false);
        let setup = MacDownload {
            package: &package,
            files: hub.files(ABCDEF),
            ended: Mutex::new(ended),
        };
        let waits = Mutex::new(0);
        thread::scope(|scope| {
            let quit = Quit(act, &stopped);
            let (home, setup, waits) = (&home, &setup, &waits);
            scope.spawn(move || {
                let show = |status| *waits.lock().unwrap() += u32::from(status == Status::Waiting);
                desktop::answer(setup, home.watch(&[]), &actions, true, &mut true, show)
            });
            // The fourth pause takes 1.6 seconds.
            until(|| *waits.lock().unwrap() == 4);
            quit.0.send(action).unwrap();
            end.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(hub.asked(), 4);
        });
    }
}

/// Drops each connection while `lost`. Then it keeps them open, but sends nothing or, if `sends`,
/// only the first bytes of a range.
fn stalled_hub(lost: Arc<AtomicBool>, asked: Sender<()>, sends: bool) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let mut open = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            if lost.load(Ordering::SeqCst) {
                continue;
            }
            if sends {
                let range = BufReader::new(&stream)
                    .lines()
                    .find_map(|line| Some(line.ok()?.split_once("bytes=")?.1.to_owned()))
                    .unwrap();
                let (start, end) = range.split_once('-').unwrap();
                let length = end.parse::<u64>().unwrap() + 1 - start.parse::<u64>().unwrap();
                write!(
                    stream,
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {length}\r\n\
                     Content-Range: bytes {range}/{LARGE}\r\n\r\n"
                )
                .unwrap();
                stream.write_all(&[0; 64 << 10]).unwrap();
            }
            open.push(stream);
            let _ = asked.send(());
        }
    });
    port
}

/// Large enough to download in ranges, as the model weights do.
const LARGE: u64 = 40 << 20;

#[test]
fn a_stalled_mac_download_shows_whether_bytes_arrive_and_stops_at_once() {
    for (size, sends) in [(6, false), (LARGE, false), (LARGE, true)] {
        let lost = Arc::new(AtomicBool::new(true));
        let (asked, connections) = channel();
        let port = stalled_hub(lost.clone(), asked, sends);
        let files = json!([{"path": MODEL, "url": format!("http://127.0.0.1:{port}/model"),
            "size": size, "sha256": ABCDEF}]);
        let folder = Mailbox::new();
        let stop = AtomicBool::new(false);
        let window = Mutex::new(None);
        thread::scope(|scope| {
            let setup = scope.spawn(|| {
                let show = |status| *window.lock().unwrap() = Some(status);
                desktop::fetch_files(&folder.0, files, &stop, u32::MAX, &show)
            });
            let _quit = Quit(channel().0, &stop);
            let shows = |status| *window.lock().unwrap() == Some(status);
            until(|| shows(Status::Waiting));
            lost.store(false, Ordering::SeqCst);
            connections.recv_timeout(Duration::from_secs(20)).unwrap();
            if sends {
                until(|| shows(Status::Download(0, size)));
            } else {
                thread::sleep(Duration::from_millis(500));
                assert!(shows(Status::Waiting));
            }
            let since = Instant::now();
            stop.store(true, Ordering::SeqCst);
            setup.join().unwrap().unwrap_err();
            assert!(since.elapsed() < Duration::from_secs(5));
        });
    }
}

#[test]
fn a_mac_download_that_no_connection_can_help_waits_for_the_person() {
    let fetch = |hub: &Hub, sha256: &str, retries| {
        let folder = Mailbox::new();
        let stop = AtomicBool::new(false);
        let waits = Mutex::new(0);
        let show = |status| *waits.lock().unwrap() += u32::from(status == Status::Waiting);
        let error =
            desktop::fetch_files(&folder.0, hub.files(sha256), &stop, retries, &show).unwrap_err();
        assert!(
            error.to_string().ends_with("free space, then retry."),
            "{error:#}"
        );
        (waits.into_inner().unwrap(), hub.asked())
    };
    let hub = Hub::new();
    hub.lost.store(false, Ordering::SeqCst);
    assert_eq!(fetch(hub, &"0".repeat(64), 9), (0, 1));
    // The files for actions get one more try, since chat works without them.
    assert_eq!(fetch(Hub::new(), ABCDEF, 1), (1, 2));
}

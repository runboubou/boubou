//! The real file adapter and a real Realtime session. Only device I/O and
//! inference workers are controlled by the tests.
use super::*;
use boubou_runtime::realtime::test_support::{
    Controller, Decoded, Job, ResultPart, Work, controlled,
};

mod activity;
mod capture;
mod delivery;
mod discovery;
#[cfg(unix)]
mod lua;
mod turns;

pub(super) const GAME: &str = "projectzomboid";
pub(super) const LLM: &str = "Qwen3.5-4B-Q4_K_M";
const TTS: &str = "pocket-tts:english_2026-10";
const STT: &str = "whisper-base";
const WAIT: Duration = Duration::from_secs(5);

pub(super) struct Folder(pub PathBuf);

impl Folder {
    pub fn new() -> Self {
        let path = std::env::temp_dir().join(format!("boubou-v3-{}", token::<8>().unwrap()));
        fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read(game: &Game) -> Value {
    game.writer.wait_delivered(Instant::now() + WAIT);
    let bytes = fs::read(game.folder.join("to_game.json")).unwrap();
    assert!(bytes.len() <= HOST_BYTES && bytes.is_ascii() && bytes.ends_with(b"\n"));
    serde_json::from_slice(&bytes).unwrap()
}

pub(super) fn pin(stage: &str, voice: &str) -> boubou_runtime::models::pin::Record {
    use boubou_runtime::models::pin::{Manifest, Origin, Part};
    let (reader, variant, files): (_, _, &[(&str, &str)]) = match stage {
        "llm" => ("qwen35", "2b", &[("weights", "model-Q4_K_M.gguf")]),
        "stt" => ("whisper", "tiny", &[("weights", "ggml-tiny-q8_0.bin")]),
        "tts" => (
            "kokoro",
            "en",
            &[
                ("graph", "onnx/model.onnx"),
                ("tokenizer", "tokenizer.json"),
                ("voice", "voices/af_test.bin"),
            ],
        ),
        _ => unreachable!(),
    };
    Manifest {
        reader: reader.into(),
        variant: variant.into(),
        sources: vec![Origin {
            repo: "test/export".into(),
            revision: "a".repeat(40),
        }],
        files: files
            .iter()
            .enumerate()
            .map(|(index, &(role, path))| Part {
                role: role.into(),
                source: 0,
                path: path.into(),
                size: 1,
                sha256: format!("{index:064x}"),
            })
            .collect(),
        voices: if stage == "tts" {
            vec![voice.into()]
        } else {
            vec![]
        },
    }
    .record()
    .unwrap()
}

fn hello(load: &str, game: &str) -> String {
    let config = json!({"game":game,"llm":LLM});
    format!(
        "{} ,\"records\":[],\"config\":{config}}}\n",
        protocol::header(load, 1, "", 0, 0, &json!({"paused":false}))
    )
}

fn frame(
    load: &str,
    publication: u64,
    host: &str,
    through: u64,
    cut: u64,
    state: &Value,
    records: &[Value],
) -> String {
    format!(
        "{},\"records\":{}}}\n",
        protocol::header(load, publication, host, through, cut, state),
        protocol::ascii(&records)
    )
}

struct Player {
    session: Session,
    jobs: Controller,
    items: VecDeque<Playback>,
    reports: Vec<Playback>,
    full: bool,
    silent: bool,
    heard: u64,
    last_sound: Option<Instant>,
    cuts: usize,
}

impl Player {
    fn new(models: &Selection) -> Self {
        let (session, jobs) = controlled(models.clone());
        Self {
            session,
            jobs,
            items: VecDeque::new(),
            reports: Vec::new(),
            full: false,
            silent: false,
            heard: 0,
            last_sound: None,
            cuts: 0,
        }
    }

    fn job(&self) -> (Job, Work) {
        self.jobs.next().expect("expected a model job")
    }
}

impl Host for Player {
    fn session(&self) -> &Session {
        &self.session
    }
    fn check(&mut self) -> Result<Vec<Playback>> {
        if self.silent {
            self.reports
                .extend(self.items.drain(..).map(|item| Playback {
                    status: DeliveryStatus::TextOnly,
                    samples: 0,
                    ..item
                }));
        }
        if self.reports.iter().any(|report| report.samples > 0) {
            self.last_sound = Some(Instant::now());
        }
        Ok(std::mem::take(&mut self.reports))
    }
    fn silence(&mut self) -> Result<Vec<Playback>> {
        self.cuts += 1;
        self.full = false;
        for mut item in self.items.drain(..) {
            item.status = DeliveryStatus::Interrupted;
            item.samples = item.samples.min(self.heard);
            self.heard -= item.samples;
            self.reports.push(item);
        }
        self.check()
    }
    fn play(&mut self, item: &str, pcm: Vec<i16>, rate: u32) -> Result<()> {
        assert!(!self.full);
        if let Some(last) = self.items.back_mut().filter(|r| r.item == item) {
            assert_eq!(last.rate, rate);
            last.samples += pcm.len() as u64;
        } else {
            self.items.push_back(Playback {
                item: item.into(),
                rate,
                samples: pcm.len() as u64,
                status: DeliveryStatus::Completed,
            });
        }
        Ok(())
    }
    fn finish(&mut self, item: &str) -> Result<()> {
        if !self.silent {
            assert_eq!(self.items.back().unwrap().item, item);
        }
        Ok(())
    }
    fn playing(&self) -> bool {
        self.items.iter().map(|item| item.samples).sum::<u64>() > self.heard
    }
    fn blocks_capture(&self, press: Instant) -> bool {
        !self.items.is_empty() || self.last_sound.is_some_and(|end| press <= end)
    }
    fn full(&self) -> bool {
        self.full
    }
}

pub(crate) struct Client {
    pub game: Game,
    player: Player,
    _folder: Folder,
    host: String,
    publication: u64,
    through: u64,
    cut: u64,
    state: Value,
    sample: Option<desktop::key::Sample>,
}

impl Client {
    fn open(mut config: Value) -> Self {
        let folder = Folder::new();
        let mut game = Game::at(
            folder.0.clone(),
            MailboxKind::Mod {
                id: GAME.into(),
                log: None,
            },
        )
        .unwrap();
        config["game"] = GAME.into();
        let state = if config.get("stt").is_some() {
            json!({"paused":false,"input":1,"key":{"key":157}})
        } else {
            json!({"paused":false})
        };
        let opening = format!(
            "{},\"records\":[],\"config\":{}}}\n",
            protocol::header("L", 1, "", 0, 0, &state),
            protocol::ascii(&config)
        );
        fs::write(folder.0.join("to_boubou.txt"), opening).unwrap();
        game.wait().unwrap();
        let challenge = read(&game);
        assert_eq!(challenge["state"]["status"], "setup", "{challenge}");
        assert!(!game.eligible());
        let host = challenge["host"].as_str().unwrap().to_owned();
        fs::write(
            folder.0.join("to_boubou.txt"),
            frame("L", 2, &host, 0, 0, &state, &[]),
        )
        .unwrap();
        game.wait().unwrap();
        assert!(game.eligible());
        let mut player = Player::new(game.selection().unwrap());
        game.activate(|_| true);
        assert!(game.tick_with(&mut player, false).unwrap());
        if let Some((job, work)) = player.jobs.next() {
            assert!(matches!(work, Work::Count(_)));
            job.send(ResultPart::Count(Some(10)));
        }
        let mut client = Self {
            game,
            player,
            _folder: folder,
            host,
            publication: 2,
            through: 0,
            cut: 0,
            state,
            sample: None,
        };
        let mail = client.step();
        assert_eq!(mail["state"]["ready"], true, "{mail}");
        assert!(mail["state"]["position"].is_string());
        client
    }

    fn step(&mut self) -> Value {
        let held = self
            .game
            .binding
            .as_ref()
            .is_some_and(|b| b.voice.held.is_some());
        self.game.tick_with(&mut self.player, held).unwrap();
        read(&self.game)
    }

    fn write(&mut self, records: &[Value]) {
        self.publication += 1;
        let line = frame(
            "L",
            self.publication,
            &self.host,
            self.through,
            self.cut,
            &self.state,
            records,
        );
        fs::write(self.game.folder.join("to_boubou.txt"), line).unwrap();
    }

    fn send(&mut self, record: Value) -> Value {
        self.write(&[record]);
        self.step()
    }

    fn count(&mut self) -> Value {
        let (job, Work::Count(_)) = self.player.job() else {
            panic!("expected count")
        };
        job.send(ResultPart::Count(Some(32)));
        self.step()
    }

    fn synthesize(&mut self, line: &str, samples: usize) -> Value {
        let (job, Work::Speak(_, _, text)) = self.player.job() else {
            panic!("expected synthesis")
        };
        assert_eq!(text, line);
        job.send(ResultPart::Pcm(vec![1; samples]));
        job.send(ResultPart::Spoken);
        self.step()
    }

    fn arm(&mut self) {
        let grant = self.step()["state"]["grant"].clone();
        assert!(grant.is_string());
        self.state["grant"] = grant;
        self.write(&[]);
        assert_eq!(self.step()["state"]["armed"], true);
        let mut sample = desktop::key::Sample::now().unwrap();
        let earlier = Duration::from_millis(850);
        sample.before -= earlier;
        sample.after -= earlier;
        sample.wall -= earlier;
        assert!(self.game.binding.as_mut().unwrap().voice.arm_at(sample));
        self.game.take_key_reset();
        self.sample = Some(sample);
    }

    fn report(&self, seq: u64, up: u64, at: u64) -> Value {
        let ms = self.sample.unwrap().wall.as_millis() as u64;
        json!({"type":"press","seq":seq,"key":self.state["key"],"grant":self.state["grant"],"up":ms+up,"at":ms+at})
    }

    fn hold(&mut self, seq: u64, start: u64) {
        self.send(self.report(seq, start, start + 90));
        let sample = self.sample.unwrap();
        let edge = sample.before + Duration::from_millis(start + 60);
        self.game
            .claim_talk_key(Some(edge - Duration::from_millis(25)), edge, None)
            .unwrap();
        assert!(self.game.accept_press(&mut self.player).unwrap());
        self.game.mic_opening();
        assert_eq!(
            read(&self.game)["state"]["mic"],
            json!({"request":seq,"status":"preparing"})
        );
    }

    fn transcribe(&mut self, words: &str) -> Value {
        self.game.show_mic(Some(true));
        self.game.show_mic(None);
        self.game
            .commit(self.player.session(), vec![10; 8000])
            .unwrap();
        let (job, Work::Recognize(pcm, _)) = self.player.job() else {
            panic!("expected recognition")
        };
        assert_eq!(pcm.len(), 8000);
        job.send(ResultPart::Transcript(words.into(), None));
        self.step()
    }
}

#[cfg(windows)]
pub(crate) type DesktopKeyFixture = Client;

#[cfg(windows)]
impl Client {
    pub(crate) fn new() -> Self {
        let mut client = Client::open(json!({"stt":STT,"llm":LLM}));
        client.arm();
        client
    }
    /// Run the real Windows player against a session with a matched press
    /// waiting to interrupt its first spoken line.
    pub(crate) fn speaking(pcm: Vec<i16>, test: impl FnOnce(&mut Game, &mut crate::session::Live)) {
        let mut c = Self::open(json!({"stt":STT,"tts":TTS}));
        c.arm();
        let position = c.player.session.position();
        c.send(json!({"seq":1,"type":"reply","response":{"after":position,"say":"A long line."}}));
        let (voice, Work::Speak(..)) = c.player.job() else {
            panic!("expected speech")
        };
        c.send(c.report(2, 710, 800));
        let edge = c.base() + Duration::from_millis(770);
        c.game
            .claim_talk_key(Some(edge - Duration::from_millis(25)), edge, None)
            .unwrap();
        let mut live = crate::session::Live {
            audio: crate::windows::Audio::new(true),
            session: c.player.session,
            operation: Activity::default().admit(Source::Game, None).unwrap(),
        };
        voice.send(ResultPart::Pcm(pcm));
        voice.send(ResultPart::Spoken);
        c.game.tick_with(&mut live, false).unwrap();
        assert!(live.playing());
        test(&mut c.game, &mut live);
    }
    pub(crate) fn parts(&mut self) -> (&mut Game, &mut impl Host) {
        (&mut self.game, &mut self.player)
    }
    pub(crate) fn base(&self) -> Instant {
        self.sample.unwrap().before
    }
    pub(crate) fn key(&mut self, up: u64, at: u64) {
        let record = self.report(1, up, at);
        self.send(record);
    }
    pub(crate) fn reads_mic(&self, wanted: Value) {
        assert_eq!(read(&self.game)["state"]["mic"], wanted);
    }
}

fn record(mail: &Value, request: u64, kind: &str) -> Value {
    let mut matches = mail["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["request"] == request && r["type"] == kind);
    let event = matches
        .next()
        .unwrap_or_else(|| panic!("missing {request} {kind} in {mail}"));
    assert!(matches.next().is_none(), "duplicate {request} {kind}");
    event.clone()
}

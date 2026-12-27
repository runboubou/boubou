//! Keep the same boot, epoch and sequence numbers while the desktop prepares a session.
use super::*;
#[cfg(any(windows, test))]
use crate::trace::Refusal;

fn refuse(code: Code, field: &str, fix: &str) -> protocol::Refusal {
    protocol::Refusal {
        field: Some(field.into()),
        ..protocol::Refusal::new(code, fix)
    }
}

/// The models that the app names, each with its backend. Nothing starts for a hello that this
/// refuses.
pub(super) fn choose(hello: &Hello) -> Result<Selection, protocol::Refusal> {
    use boubou_runtime::realtime::{Mode, Session};
    if let Some(field) = hello.invalid_setting {
        return Err(refuse(
            Code::InvalidRequest,
            field,
            "Name each model and backend once. Use separate fields for each stage.",
        ));
    }
    let mut selection =
        Selection::resolve(hello.stages()).map_err(|error| match (error.hardware, error.code) {
            (Some(reason), _) => protocol::Refusal::new(Code::BelowMinimum, reason),
            (_, "unsupported_model") => refuse(
                Code::UnsupportedModel,
                error.field,
                "Update BouBou and this app: this BouBou does not have a model that the app uses.",
            ),
            (_, "unsupported_backend") => refuse(
                Code::UnsupportedBackend,
                error.field,
                "Update BouBou and this app: this BouBou cannot run a model the way the app asks.",
            ),
            _ => refuse(
                Code::InvalidRequest,
                error.field,
                "Update the game's mod: its choice of models is incomplete.",
            ),
        })?;
    if !hello.voices.is_empty() {
        let invalid = || {
            refuse(
                Code::InvalidRequest,
                "voices",
                "Use a voice offered by the selected speech model.",
            )
        };
        let tts = selection.tts.ok_or_else(invalid)?;
        let engine = tts.model.split(':').next().unwrap_or(tts.model);
        let voice = hello.voices.get(engine).ok_or_else(invalid)?;
        selection.tts = Some(tts.with_voice(Some(voice)).map_err(|_| invalid())?);
    }
    if selection.llm.is_none()
        && let Some(field) = hello.settings.keys().find(|k| *k != "language")
    {
        return Err(refuse(
            Code::InvalidRequest,
            field,
            "Name an llm to set reply options.",
        ));
    }
    if selection.stt.is_none() && hello.settings.contains_key("language") {
        return Err(refuse(
            Code::InvalidRequest,
            "language",
            "Name an stt for a language hint.",
        ));
    }
    // Check every declaration before acquiring models. Only the current
    // turn's offers reach the session.
    if hello.tools.iter().any(|tool| {
        !boubou_runtime::generation::valid_parameters(&Value::Object(tool.parameters.clone()))
    }) {
        return Err(refuse(
            Code::InvalidRequest,
            "tools",
            "Check the tool parameter schemas.",
        ));
    }
    let settings = native_settings(selection, hello);
    let selection = Session::validate(selection, Mode::Game, &settings).map_err(|invalid| {
        let mut error = refuse(
            Code::InvalidRequest,
            match invalid.field {
                "audio.input.transcription.language" => "language",
                field => field,
            },
            "Check the game's conversation settings.",
        );
        if let Some((min, max)) = invalid.range {
            error.code = Code::UnsupportedSetting;
            error.minimum = Some(min.into());
            error.maximum = Some(max.into());
        }
        error
    })?;
    selection
        .check_capacity()
        .map_err(|reason| protocol::Refusal::new(Code::BelowMinimum, reason))?;
    Ok(selection)
}

fn native_settings(selection: Selection, hello: &Hello) -> Value {
    let mut session = if selection.llm.is_some() {
        session_settings(hello)
    } else {
        json!({"type":"realtime"})
    };
    if selection.stt.is_some() {
        // The key ends each turn, and the link requests each reply.
        session["audio"]["input"]["turn_detection"] = Value::Null;
        if let Some(language) = hello.settings.get("language") {
            session["audio"]["input"]["transcription"]["language"] = language.clone();
        }
    }
    if let Some(tts) = selection.tts {
        session["audio"]["output"]["voice"] = tts.voice.into();
    }
    session
}

pub(super) mod key;

/// One game mailbox with a caller-supplied Realtime host. Dropping the link
/// finishes mailbox writes before releasing the same per-user lock as the desktop.
/// The caller owns and closes the Realtime session.
pub struct GameLink {
    game: Game,
    _owner: crate::owner::MailboxWriter,
}

impl GameLink {
    /// Open an existing mailbox such as a Project Zomboid mod's storage folder.
    /// Use the game's lowercase ID (for example, "projectzomboid") as sent in hello.
    /// Embedding never offers held speech or requests access to the microphone.
    pub fn open(folder: &Path, game: &str) -> Result<Self> {
        let owner =
            crate::owner::MailboxWriter::claim()?.context("Another BouBou is answering games.")?;
        Self::with_owner(folder, game, owner)
    }

    pub(super) fn with_owner(
        folder: &Path,
        id: &str,
        owner: crate::owner::MailboxWriter,
    ) -> Result<Self> {
        anyhow::ensure!(app::is_app_id(id), "Invalid game ID.");
        anyhow::ensure!(
            folder.symlink_metadata()?.is_dir(),
            "Expected a game folder."
        );
        let game = Game::at(
            folder.canonicalize()?,
            MailboxKind::Mod {
                id: id.into(),
                log: None,
            },
        )?;
        Ok(Self {
            game,
            _owner: owner,
        })
    }

    /// Poll regularly, initially with None. The selection
    /// includes the opening token budget for Runtime::open.
    /// Keep passing the selection and its host while the session is live. A new request
    /// does not activate until the previous host has disconnected.
    pub fn poll(
        &mut self,
        loaded: Option<(Selection, &mut dyn Host)>,
    ) -> Result<Option<Selection>> {
        let game = &mut self.game;
        if let Some((choice, host)) = loaded
            && host.talking()
            && game.selection() == Some(choice)
        {
            if !game.linked() && game.eligible() {
                game.activate(|_| false);
            }
            let attached = game.linked();
            game.tick_with(host, false)?;
            // A session event can close the epoch after tick_with selected its session.
            // Release that host before exposing a different model to the caller.
            if game.linked() && game.link.session().is_none() {
                host.restart(false)?;
                game.linked = None;
            }
            if attached && !game.linked() {
                // End the old host even if the next epoch asks for the same models.
                return Ok(None);
            }
        } else {
            anyhow::ensure!(
                !game.linked(),
                "The active conversation still needs its host."
            );
            game.wait()?;
        }
        Ok(game
            .selection()
            .filter(|_| game.eligible() || game.linked()))
    }
}

/// Reuse detached slots under pressure, preserving the selected mailbox until its session ends.
///
/// Two games never have the same real folder. One that no longer has a mailbox of its own, because
/// it is gone or its app was renamed, waits without one until it is found again. A conversation
/// keeps its folder until it ends.
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
fn find_games(mailboxes: &mut Mailboxes, games: &mut Vec<Game>, pinned: Option<usize>) {
    let now = Instant::now();
    if !mailboxes.due(now) {
        return;
    }
    for note in mailboxes.look(now) {
        crate::trace("link", format_args!("{note:?}"));
    }
    let mut keepers: Vec<_> = (games.iter().enumerate())
        .filter(|(_, game)| game.keeps_mailbox(now) || game.writer.pending())
        .filter_map(|(index, game)| {
            let folder = game.mailboxes.folders().next()?;
            let real = folder.canonicalize().ok();
            if game.mailboxes.is_mod() && !finder::still_a_mod(folder, real.as_deref()) {
                return None;
            }
            let real = real.unwrap_or_else(|| folder.into());
            Some((real != folder, index, real))
        })
        .collect();
    keepers.sort();
    let mut taken = HashSet::new();
    let mut watching = vec![false; games.len()];
    for (_, index, real) in keepers {
        watching[index] = taken.insert(real);
    }
    for (folder, origin) in mailboxes.found() {
        if !taken.insert(folder.into()) {
            continue;
        }
        let known = (games.iter()).position(|game| game.mailboxes.is_one(folder, origin));
        if let Some(index) = known {
            watching[index] = true;
        } else {
            let replace = if !matches!(origin, MailboxKind::Fixed) && games.len() >= finder::LISTED
            {
                let Some(index) = games.iter().enumerate().position(|(i, g)| {
                    !g.watching && !watching[i] && pinned != Some(i) && !g.writer.pending()
                }) else {
                    continue;
                };
                Some(index)
            } else {
                None
            };
            if let Ok(game) = Game::at(folder.into(), origin.clone()) {
                if let Some(index) = replace {
                    games[index] = game;
                    watching[index] = true;
                } else {
                    games.push(game);
                    watching.push(true);
                }
            }
        }
    }
    for (game, watching) in games.iter_mut().zip(watching) {
        game.watch(watching);
    }
}

/// What Desktop reports while an app waits for a session.
#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
#[derive(Clone, Copy)]
pub(crate) enum Waiting {
    Loading,
    Busy,
    Memory,
    MissingFiles,
    /// The person paused the setup.
    Paused,
    /// Setup failed or the session stopped. Only the person can start another try.
    Failed,
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
impl Waiting {
    /// Never the error itself, which can name files and programs.
    fn code(self) -> Code {
        match self {
            Self::Busy => Code::Busy,
            Self::Memory => Code::InsufficientCapacity,
            Self::MissingFiles => Code::MissingFiles,
            _ => Code::NotReady,
        }
    }

    fn fix(self) -> &'static str {
        match self {
            Self::Loading => GETTING_READY,
            Self::Busy => "BouBou is in use.",
            Self::Memory => NO_MEMORY,
            Self::MissingFiles => "Check the model files and choose Retry in BouBou.",
            Self::Paused => "Open BouBou and choose Resume to finish the setup.",
            Self::Failed => "Open BouBou to see what went wrong, then choose Retry.",
        }
    }
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
pub(crate) struct DesktopGroup {
    pub(super) mailboxes: Mailboxes,
    /// Only `find_games` adds to them.
    pub(super) games: Vec<Game>,
    /// The selected game, its epoch and whether it answered a ready welcome.
    selected: Option<(usize, String, bool)>,
    /// The last selected epoch, and whether its game's program ran when it was selected.
    seen: (String, bool),
    /// Whether a program of this app runs.
    running: Box<dyn FnMut(App) -> bool + Send>,
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
impl DesktopGroup {
    pub(crate) fn new(
        mailboxes: impl Into<Mailboxes>,
        running: impl FnMut(App) -> bool + Send + 'static,
    ) -> Self {
        Self {
            mailboxes: mailboxes.into(),
            games: Vec::new(),
            selected: None,
            seen: Default::default(),
            running: Box::new(running),
        }
    }

    pub(crate) fn poll(
        &mut self,
        waiting: Waiting,
        mut tick: impl FnMut(&mut Game) -> Result<()>,
    ) -> Result<()> {
        find_games(
            &mut self.mailboxes,
            &mut self.games,
            self.selected.as_ref().map(|s| s.0),
        );
        if let Some((index, epoch, _)) = &self.selected {
            let link = &mut self.games[*index].link;
            if let Some(current) = link.epoch.as_ref().filter(|current| current.e == *epoch) {
                let app = App::of(&link.origin, &current.hello.game);
                if self.seen.0 != *epoch {
                    self.seen = (epoch.clone(), (self.running)(app));
                }
                // The game may run as another program than the one seen, so its status decides first.
                link.ended = self.seen.1 && current.heard.elapsed() > STALE && !(self.running)(app);
            }
        }
        for (index, game) in self.games.iter_mut().enumerate() {
            let owns = self.selected.as_ref().is_some_and(|s| s.0 == index);
            game.waits(if self.selected.is_some() && !owns {
                Waiting::Busy
            } else {
                waiting
            });
            if owns {
                tick(game)?;
            } else {
                game.wait()?;
            }
        }
        if let Some((index, epoch, answered)) = &mut self.selected {
            let game = &self.games[*index];
            if game.reserved() == Some(epoch.as_str()) {
                // A pause or a newer welcome does not undo the answer.
                *answered |= game.connected_app().is_some();
            } else {
                // Drop the old session before selecting even the same game on a new epoch.
                self.selected = None;
                self.seen = Default::default();
            }
        } else {
            self.selected = self.games.iter().enumerate().find_map(|(index, game)| {
                game.reserved()
                    .filter(|_| game.eligible())
                    .map(|epoch| (index, epoch.to_owned(), false))
            });
        }
        Ok(())
    }

    pub(crate) fn active(&mut self) -> Option<&mut Game> {
        Some(&mut self.games[self.selected.as_ref()?.0])
    }

    pub(crate) fn holds(&self) -> bool {
        self.games.iter().any(|game| game.reserved().is_some())
    }

    /// The app that has answered its welcome, until its conversation ends.
    #[cfg(any(windows, test))]
    pub(crate) fn connected(&self) -> Option<App<'_>> {
        let (index, _, answered) = self.selected.as_ref()?;
        let link = &self.games[*index].link;
        let epoch = link.epoch.as_ref()?;
        answered.then(|| App::of(&link.origin, &epoch.hello.game))
    }

    /// The same app, if it asked for held speech.
    #[cfg(any(windows, test))]
    pub(crate) fn asks_to_talk(&self) -> Option<App<'_>> {
        let epoch = self.games[self.selected.as_ref()?.0].link.epoch.as_ref()?;
        let asks = epoch.hello.talk_key == Some(true);
        self.connected().filter(|_| asks)
    }

    /// Other programs count as an app from now on, so whether one ran has to be asked again.
    #[cfg(any(windows, test))]
    pub(crate) fn look_again(&mut self) {
        self.seen = Default::default();
    }

    /// Ends the games after their last messages, without the actions still on their way. A blocked
    /// file gets up to `patience` in total, since the last write of a game that ends retries only
    /// briefly.
    pub(crate) fn finish(mut self, patience: Duration) {
        let deadline = Instant::now() + patience;
        for game in &self.games {
            game.withdraw_actions();
        }
        for game in &mut self.games {
            game.writer.wait_delivered(deadline);
        }
    }
}

impl Link {
    /// Opens the conversation of a game that was told to wait, once a session for its selection
    /// is ready. `available` says whether held speech can work for this app.
    pub(super) fn activate(&mut self, available: impl FnOnce(App) -> bool, now: Instant) {
        let Some(epoch) = &mut self.epoch else {
            return;
        };
        let Some(selection) = epoch.choice else {
            return;
        };
        if epoch.talking || self.inherited.as_ref() == Some(&epoch.e) {
            return;
        }
        self.out.shown.push(Shown::Note(linked_note(&epoch.hello)));
        // Arm key matching at the actual welcome write, before the game's first report.
        epoch.guarded_promotion =
            epoch.hello.talk_key == Some(true) && epoch.hello.named_key == Some(true);
        let session = native_settings(selection, &epoch.hello);
        epoch.welcome.select(&epoch.hello, &selection);
        let voice = epoch.guarded_promotion
            && epoch.hears()
            && available(App::of(&self.origin, &epoch.hello.game));
        epoch.welcome.voice = Some(voice);
        epoch.begin(session, &mut self.out, now);
        epoch.confirm_talk_key(voice);
    }
}

impl Game {
    pub(super) fn at(folder: PathBuf, origin: MailboxKind) -> Result<Self> {
        Self::new(Mailboxes::one(folder, origin))
    }

    /// Whether this game has its folder. Without it, it reads and writes nothing.
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
    fn watch(&mut self, watching: bool) {
        self.watching = watching;
        if !watching && let Some((folder, _)) = self.mailbox.take() {
            // Withdraw any pending write to the old location.
            self.writer.select(&folder);
            self.link.close("its folder is gone or has another name");
        }
    }

    /// Takes back an action that is still on its way, since nothing would hear its result.
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
    fn withdraw_actions(&self) {
        if let Some(epoch) = &self.link.epoch
            && self.writer.pending()
        {
            // The file on its way may be older than `sent`, and hold an action that has left it.
            self.writer.submit(epoch.last_view());
        }
    }

    pub(crate) fn eligible(&self) -> bool {
        self.reserved().is_some()
            && self.link.epoch.as_ref().is_some_and(|epoch| {
                epoch
                    .game
                    .as_ref()
                    .is_some_and(|status| !status.paused && status.at.elapsed() <= STALE)
            })
    }

    /// Tells the app that waits here, and any later one, why.
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
    pub(crate) fn waits(&mut self, why: Waiting) {
        let (code, fix) = (why.code(), why.fix());
        self.link.waiting = (code, fix);
        if let Some(epoch) = self.link.epoch.as_mut()
            && epoch.choice.is_some()
            && self.link.inherited.as_ref() != Some(&epoch.e)
            && let Some(error) = epoch.welcome.error.as_mut()
            && (error.code != code || error.fix != fix)
        {
            *error = protocol::Refusal::new(code, fix);
            epoch.queue(Body::Welcome(epoch.welcome.clone()));
        }
    }

    /// The session stopped. Ends the current turn or request and keeps the app waiting on its
    /// epoch, where `activate` can open a fresh session.
    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
    pub(crate) fn runner_lost(&mut self, now: Instant) {
        self.linked = None;
        let link = &mut self.link;
        if let Some(epoch) = &mut link.epoch
            && epoch.talking
        {
            epoch.lose_runner(&mut link.out, now);
        }
        link.out.runner.clear();
    }

    /// What this host runs for the app here, unless its hello was refused.
    pub(crate) fn selection(&self) -> Option<Selection> {
        self.link.epoch.as_ref()?.choice
    }

    pub(crate) fn activate(&mut self, available: impl FnOnce(App) -> bool) {
        self.link.activate(available, Instant::now());
    }
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
impl Game {
    /// The app that has answered this conversation's welcome, while it is live and not paused.
    pub(crate) fn connected_app(&self) -> Option<&str> {
        let epoch = self.link.epoch.as_ref()?;
        (self.linked()
            && self.eligible()
            && !epoch.configuring()
            && epoch.awaiting_state.is_none()
            && !epoch.welcome_pending())
        .then_some(&epoch.hello.game)
    }

    /// The app whose held speech may be taken, the key it named for that, and until when: two
    /// seconds after its latest status was read. Without a newer status that time passes by
    /// itself, so another thread can keep the answer. `None` if the app's welcome offers no voice
    /// or the app names no key now.
    pub(crate) fn talk_until(&self) -> Option<(App<'_>, Button, Instant)> {
        self.connected_app()?;
        let epoch = self.link.epoch.as_ref()?;
        let app = App::of(&self.link.origin, &epoch.hello.game);
        let status = epoch.game.as_ref()?;
        epoch
            .key_eligible(Instant::now())
            .then_some((app, status.talk_key?, status.at + STALE))
    }

    /// Fence evidence when the old operating grant lapses, before a fresh status can hide it.
    pub(crate) fn fence_expired_key(&mut self, now: Instant, grant: Option<Instant>) {
        if let Some(epoch) = &mut self.link.epoch
            && epoch.guarded_promotion
            && let Some(status) = &epoch.game
            && now >= grant.unwrap_or(status.at + STALE)
        {
            epoch.reset_key();
        }
    }

    /// Check the clock after host I/O before desktop speech consumes key permission.
    pub(crate) fn check_desktop_key_clock(&mut self) {
        if let Some(epoch) = &mut self.link.epoch
            && epoch.guarded_promotion
        {
            epoch.check_key_clock(key::Sample::now());
        }
    }

    /// Take the sticky interruption of queued or already claimed key permission.
    pub(crate) fn take_key_reset(&mut self) -> bool {
        self.link
            .epoch
            .as_mut()
            .is_some_and(|epoch| epoch.key_matcher.take_invalidated())
    }

    pub(crate) fn claim_talk_key(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Instant> {
        self.talk_until()?;
        let epoch = self.link.epoch.as_mut()?;
        if !epoch.key_eligible(Instant::now()) {
            return None;
        }
        epoch.check_key_clock(key::Sample::now());
        if !epoch.key_eligible(Instant::now()) {
            return None;
        }
        let claim = epoch.key_matcher.claim(earliest?, press, previous);
        if !epoch.key_matcher.armed() {
            epoch.hard_fence_key();
        }
        claim
    }

    /// Why `claim_talk_key` just refused this press, for the trace.
    #[cfg(any(windows, test))]
    pub(crate) fn key_refusal(
        &self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Refusal {
        match &self.link.epoch {
            Some(epoch) if self.talk_until().is_some() || !epoch.key_matcher.armed() => {
                epoch.key_matcher.refusal(earliest, press, previous)
            }
            _ => Refusal::Closed,
        }
    }

    #[cfg(windows)]
    pub(crate) fn wants_input(&self) -> bool {
        self.link.epoch.as_ref().is_some_and(|epoch| {
            epoch.hello.named_key == Some(true)
                && epoch.choice.is_some_and(|s| {
                    s.stt.is_some() && (s.llm.is_some() || epoch.hello.app_reply == Some(true))
                })
        })
    }

    #[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64")))]
    pub(crate) fn takes_speech(&self) -> bool {
        self.linked() && !self.configuring()
    }
}

#[cfg(any(windows, all(target_os = "macos", target_arch = "aarch64"), test))]
impl Epoch {
    /// Ends the current turn or request, and tells the app to wait for the person.
    fn lose_runner(&mut self, out: &mut Out, now: Instant) {
        out.note("The session stopped".into());
        self.take_speech();
        self.fail_ask(out, now);
        // Nobody could follow up on a proposal.
        self.waiting.retain(|body| !matches!(body, Body::Act(_)));
        self.sent.retain(|msg| !matches!(msg.body, Body::Act(_)));
        let answering = match self.response.take().map(|response| response.target) {
            Some(Target::Reply(reply)) => Some(reply),
            _ => None,
        };
        // The app may have carried out the action, so this must not ask the player again.
        let acting = self
            .action
            .take()
            .filter(|action| !action.reply.spoke && self.current(action))
            .map(|action| ReplyTo {
                after_action: true,
                ..action.reply
            });
        self.understood = None;
        let queued = std::mem::take(&mut self.next)
            .into_iter()
            .find(|next| match next {
                Next::Event(_, Event { r#gen, .. })
                | Next::Reply(ReplyTo { r#gen, .. })
                | Next::Reading { r#gen, .. } => *r#gen >= self.r#gen,
            });
        let failed = Some(DeliveryStatus::Failed);
        // A line that still waits for a paused app is the end of the current turn.
        if self.delivery.is_none() {
            match (answering.or(acting), queued) {
                (Some(reply), _) | (None, Some(Next::Reply(reply))) => self.unanswered(reply, true),
                (None, Some(Next::Event(_, event))) => {
                    let line = event.reply.unwrap_or_default();
                    self.end(event.id, event.r#gen, line, failed);
                }
                (
                    None,
                    Some(Next::Reading {
                        subtitle_for: Some(turn),
                        r#gen,
                        text,
                        ..
                    }),
                ) => self.end(turn, r#gen, text, failed),
                _ => {}
            }
        }
        // A fallback line is only shown.
        self.next.clear();
        // The end of the turn goes before the welcome.
        let _ = self.file(now);
        self.runner_session = None;
        self.context_tokens = None;
        self.awaiting_state = None;
        let fix = Waiting::Failed.fix();
        self.refuse(protocol::Refusal::new(Code::NotReady, fix));
    }
}

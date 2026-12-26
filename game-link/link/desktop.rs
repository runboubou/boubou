//! Keep the same boot, epoch and sequence numbers while the desktop prepares a session.
use super::*;
#[cfg(any(windows, test))]
use crate::trace::Refusal;

const IN_USE: &str = "BouBou is in use.";

fn refuse(code: Code, field: &str, fix: &str) -> protocol::Refusal {
    protocol::Refusal {
        field: Some(field.into()),
        ..protocol::Refusal::new(code, fix)
    }
}

/// The models that the app names, each with its backend. Nothing starts for a hello that this
/// refuses.
fn choose(version: u64, hello: &Hello) -> Result<Choice, protocol::Refusal> {
    if let Some(field) = hello.duplicate_setting {
        return Err(refuse(
            Code::InvalidRequest,
            field,
            "Send each model and setting only once.",
        ));
    }
    choose_models(version, hello)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn choose_models(version: u64, hello: &Hello) -> Result<Choice, protocol::Refusal> {
    use boubou_runtime::realtime::{Mode, Session};
    if version == 1
        || hello.model.is_some()
        || hello.profiles.is_some()
        || hello.stages().next().is_none()
    {
        return Err(protocol::Refusal::new(
            Code::UpdateMod,
            "Update the game's mod. Use mailbox version 2 and name each model with stt, llm or tts.",
        ));
    }
    if hello.decision_model == Some(DecisionRequest::Enabled) {
        return Err(refuse(
            Code::InvalidRequest,
            "decision_model",
            "Update the game's mod: this BouBou runs no separate decision model.",
        ));
    }
    let selection = Selection::resolve(hello.stages()).map_err(|error| match error.code {
        "unsupported_model" => refuse(
            Code::UnsupportedModel,
            error.field,
            "Update BouBou and this app: this BouBou does not have a model that the app uses.",
        ),
        "unsupported_backend" => refuse(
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
    if let Some(tts) = selection.tts {
        let engine = tts.model.split(':').next().unwrap_or(tts.model);
        let voice = hello.voices.get(engine).map(String::as_str);
        if tts.with_voice(voice).is_err() {
            return Err(refuse(
                Code::InvalidRequest,
                "voices",
                "Update the game's mod: its model does not have the voice that it asks for.",
            ));
        }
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
    let selection = Session::validate(selection, Mode::Game, &native_settings(selection, hello))
        .map_err(|invalid| {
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
    if !selection.fits() {
        let gib = selection.required_memory().div_ceil(1 << 30);
        return Err(protocol::Refusal::new(
            Code::BelowMinimum,
            format!("The selected models and context need at least {gib} GiB of memory."),
        ));
    }
    Ok(selection)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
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
    session
}

/// The first model set that the app names, or the default one, that the desktop app of this
/// system offers and this computer has the memory for.
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn choose_models(_version: u64, hello: &Hello) -> Result<Choice, protocol::Refusal> {
    if let Some((field, _)) = hello.stages().next() {
        return Err(refuse(
            Code::InvalidRequest,
            field,
            "This host requires a fixed model set.",
        ));
    }
    if let Some(field) = hello
        .settings
        .keys()
        .find(|k| !matches!(k.as_str(), "context_budget" | "max_output_tokens"))
    {
        return Err(refuse(
            Code::InvalidRequest,
            field,
            "This host cannot set that model option.",
        ));
    }
    let default = [boubou_runtime::offered::default_profile().to_owned()];
    let asked = hello.profiles.as_deref().unwrap_or(&default);
    // Scripted hosts load no models. Give them a fixed machine so a small
    // CI runner can exercise both eligible and oversized selections.
    #[cfg(all(test, unix))]
    let chosen = boubou_runtime::profiles::for_app(asked, Some(16 << 30));
    #[cfg(not(all(test, unix)))]
    let chosen = boubou_runtime::offered::for_app(asked);
    chosen.map_err(|least: Option<u64>| match least {
        Some(gib) => protocol::Refusal::new(
            Code::BelowMinimum,
            format!(
                "Use this app on a computer with {gib} GB of memory or more. Its models need that."
            ),
        ),
        None => protocol::Refusal::new(
            Code::UnsupportedModel,
            "Update BouBou and this app: this BouBou has none of the models that the app uses.",
        ),
    })
}

pub(super) mod key;

/// How long the runner stays loaded for a game that went quiet but still runs. Loading a save
/// through the main menu takes longer than `SILENT`.
#[cfg(any(windows, test))]
pub(super) const KEPT: Duration = Duration::from_secs(120);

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
        let mut game = Game::at(
            folder.canonicalize()?,
            MailboxKind::Mod {
                id: id.into(),
                log: None,
            },
        )?;
        game.runner_key.clear();
        Ok(Self {
            game,
            _owner: owner,
        })
    }

    /// Poll regularly, initially with None. On Apple silicon the selection
    /// includes the opening token budget for Runtime::open.
    /// Keep passing the selection and its host while the session is live. A new request
    /// does not activate until the previous host has disconnected.
    pub fn poll(&mut self, loaded: Option<(Choice, &mut dyn Host)>) -> Result<Option<Choice>> {
        let game = &mut self.game;
        if let Some((choice, host)) = loaded
            && host.talking()
            && game.selection() == Some(choice)
        {
            if !game.linked() && game.eligible() {
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                game.activate_mac(|_| false);
                #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
                if let Some(epoch) = game.reserved().map(str::to_owned) {
                    game.activate_desktop(&epoch, "", |_| false);
                }
            }
            game.tick_with(host, false)?;
            // A runner event can close the epoch after tick_with selected its session.
            // Release that host before exposing a different model to the caller.
            if game.linked() && game.link.session().is_none() {
                host.restart(false)?;
                game.linked = None;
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

/// Reuse detached slots under pressure. The host pins the selected and retained indices so
/// the runner cannot be passed to a different mod mid-session.
///
/// Two games never have the same real folder. One that no longer has a mailbox of its own, because
/// it is gone or its app was renamed, waits without one until it is found again. A conversation
/// keeps its folder until it ends.
pub(crate) fn find_games(
    mailboxes: &mut Mailboxes,
    games: &mut Vec<Game>,
    pinned: [Option<usize>; 2],
) {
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
                    !g.watching && !watching[i] && !pinned.contains(&Some(i)) && !g.writer.pending()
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

/// What a desktop app without a runner tells an app that waits for one.
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy)]
pub(crate) enum Waiting {
    Loading,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Busy,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Memory,
    /// The person paused the setup.
    Paused,
    /// The setup failed or the runner stopped. Only the person can start another try.
    Failed,
}

#[cfg(any(target_os = "macos", test))]
impl Waiting {
    /// Never the error itself, which can name files and programs.
    fn fix(self) -> &'static str {
        match self {
            Self::Loading => GETTING_READY,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Busy => IN_USE,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Memory => NO_MEMORY,
            Self::Paused => "Open BouBou and choose Resume to finish the setup.",
            Self::Failed => "Open BouBou to see what went wrong, then choose Retry.",
        }
    }
}

#[cfg(any(windows, test))]
pub(crate) struct DesktopGroup {
    pub(super) mailboxes: Mailboxes,
    /// Only `find_games` adds to them.
    pub(super) games: Vec<Game>,
    /// The game that gets the runner, its epoch, and whether that has answered a ready welcome.
    selected: Option<(usize, String, bool)>,
    /// While no game is selected: the last one, and until when the runner waits for it.
    pub(super) kept: Option<(usize, Instant)>,
    /// The last selected epoch, and whether its game's program ran when it was selected.
    seen: (String, bool),
    /// Whether a program of this app runs.
    running: Box<dyn FnMut(App) -> bool + Send>,
}

#[cfg(any(windows, test))]
impl DesktopGroup {
    pub(crate) fn new(
        mailboxes: impl Into<Mailboxes>,
        running: impl FnMut(App) -> bool + Send + 'static,
    ) -> Self {
        Self {
            mailboxes: mailboxes.into(),
            games: Vec::new(),
            selected: None,
            kept: None,
            seen: Default::default(),
            running: Box::new(running),
        }
    }

    fn discover(&mut self) {
        find_games(
            &mut self.mailboxes,
            &mut self.games,
            [self.selected.as_ref().map(|s| s.0), self.kept.map(|k| k.0)],
        );
        // The Windows runner has fixed models, also where its scripted tests run on a Mac.
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        for game in &mut self.games {
            game.link.choose = None;
        }
    }

    pub(crate) fn poll<T>(
        &mut self,
        mut tick: impl FnMut(&mut Game, Option<&str>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.discover();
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
        let selected = &self.selected;
        let mut output = None;
        for (index, game) in self.games.iter_mut().enumerate() {
            let epoch = selected.as_ref().filter(|(owner, ..)| *owner == index);
            game.busy(selected.is_some() && epoch.is_none());
            let result = tick(game, epoch.map(|(_, epoch, _)| epoch.as_str()))?;
            if epoch.is_some() {
                output = result;
            }
        }
        if let Some((index, last, answered)) = selected {
            let game = &self.games[*index];
            if let Some(epoch) = game.live_epoch() {
                // A pause or a newer welcome does not undo the answer.
                let answered = game.connected_app().is_some() || *answered && last == epoch;
                self.selected = Some((*index, epoch.to_owned(), answered));
            } else if !game.linked() {
                self.kept = Some((*index, Instant::now() + KEPT));
                self.selected = None;
            }
        } else {
            self.selected = self.games.iter().enumerate().find_map(|(index, game)| {
                game.reserved()
                    .filter(|_| game.eligible())
                    .map(|epoch| (index, epoch.to_owned(), false))
            });
        }
        self.kept.take_if(|(index, until)| {
            let game = &self.games[*index];
            let link = &game.link;
            let quiet = (link.quiet.as_deref()).map(|game| App::of(&link.origin, game));
            // Once it is back, it may stay paused for as long as it likes.
            game.live_epoch().is_none()
                && (Instant::now() >= *until || !quiet.is_some_and(&mut self.running))
        });
        Ok(output)
    }

    /// Finds and answers the games while there is no runner for any of them. `fix` tells them, and
    /// those that say hello later, what to do. Without one, they only have to wait.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn wait(
        &mut self,
        fix: Option<&str>,
        mut tick: impl FnMut(&mut Game) -> Result<()>,
    ) -> Result<()> {
        let fix = fix.unwrap_or(GETTING_READY);
        self.discover();
        for game in &mut self.games {
            game.tell(fix);
            tick(game)?;
        }
        Ok(())
    }

    /// The folder of the game that the runner is for, and whether that game may start one now.
    pub(crate) fn selected_lease(&self) -> Option<(&Path, bool)> {
        let index = match &self.selected {
            Some((index, ..)) => {
                self.games[*index].live_epoch()?;
                *index
            }
            None => self.kept?.0,
        };
        let game = &self.games[index];
        Some((game.mailboxes.folders().next()?, game.eligible()))
    }

    /// Whether a game has the runner or waits for it, even one that paused before it could get it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn holds(&self) -> bool {
        self.selected_lease().is_some() || self.games.iter().any(|game| game.reserved().is_some())
    }

    /// The app that has answered its welcome, until its conversation ends.
    pub(crate) fn connected(&self) -> Option<App<'_>> {
        let (index, _, answered) = self.selected.as_ref()?;
        let link = &self.games[*index].link;
        let epoch = link.epoch.as_ref()?;
        answered.then(|| App::of(&link.origin, &epoch.hello.game))
    }

    /// The same app, if it asked for held speech.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn asks_to_talk(&self) -> Option<App<'_>> {
        let epoch = self.games[self.selected.as_ref()?.0].link.epoch.as_ref()?;
        let asks = epoch.version == 2 && epoch.hello.talk_key == Some(true);
        self.connected().filter(|_| asks)
    }

    /// Other programs count as an app from now on, so whether one ran has to be asked again.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn look_again(&mut self) {
        self.seen = Default::default();
    }

    #[cfg(windows)]
    pub(crate) fn runner_failed(&mut self, now: Instant) {
        if let Some((index, ..)) = &self.selected {
            self.games[*index].runner_failed(now);
        }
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

impl Game {
    pub(super) fn at(folder: PathBuf, origin: MailboxKind) -> Result<Self> {
        let mut game = Self::new(Mailboxes::one(folder, origin), Ready::waiting())?;
        game.link.choose = Some(choose);
        Ok(game)
    }

    /// Whether this game has its folder. Without it, it reads and writes nothing.
    fn watch(&mut self, watching: bool) {
        self.watching = watching;
        if !watching && let Some((folder, _)) = self.mailbox.take() {
            // Withdraw any pending write to the old location.
            self.writer.select(&folder);
            self.link.close("its folder is gone or has another name");
        }
    }

    /// Takes back an action that is still on its way, since nothing would hear its result.
    #[cfg(any(windows, test))]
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

    #[cfg(any(windows, test))]
    pub(crate) fn busy(&mut self, busy: bool) {
        self.tell(if busy { IN_USE } else { GETTING_READY });
    }

    /// Tells the app that waits here, and any later one, why.
    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn waits(&mut self, why: Waiting) {
        self.tell(why.fix());
    }

    fn tell(&mut self, fix: &str) {
        // The next hello and the app already waiting must hear the same reason.
        if !matches!(&self.link.ready, Ready::Refuse(error) if error.code == Code::NotReady && error.fix == fix)
        {
            self.link.ready = Ready::Refuse(protocol::Refusal::new(Code::NotReady, fix));
        }
        if let Some(epoch) = self.link.epoch.as_mut()
            && let Some(error) = epoch.welcome.error.as_mut()
            && error.code == Code::NotReady
            && error.fix != fix
        {
            error.fix = fix.into();
            epoch.queue(Body::Welcome(epoch.welcome.clone()));
        }
    }

    /// The runner stopped. Ends the current turn or request and keeps the app waiting on its
    /// epoch, where `activate_mac` can open a fresh session with another runner.
    #[cfg(any(target_os = "macos", test))]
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

    /// Opens the conversation of a game that was told to wait. `voice` says whether to offer held
    /// speech to this app. Each conversation asks anew, since the answer can change.
    /// A game that asks for assistance starts without it, until the host has verified the files.
    #[cfg(any(windows, test))]
    pub(crate) fn activate_desktop(
        &mut self,
        epoch: &str,
        key: &str,
        voice: impl FnOnce(App) -> bool,
    ) {
        if self.reserved() != Some(epoch) || !self.eligible() {
            return;
        }
        let Some(current) = &mut self.link.epoch else {
            return;
        };
        if !current
            .welcome
            .error
            .as_ref()
            .is_some_and(|error| error.code == Code::NotReady)
        {
            return;
        }
        self.runner_key = key.to_owned();
        current.guarded_promotion = true;
        if current.version == 2 && current.hello.decision_model == Some(DecisionRequest::Enabled) {
            current.decision_gate = DecisionGate::WaitingForFiles;
        }
        let offered = voice(App::of(&self.link.origin, &current.hello.game));
        let voice = offered && current.version == 2 && current.hello.talk_key == Some(true);
        current.promote(&Ready::windows(voice), &mut self.link.out, Instant::now());
        current.confirm_talk_key(voice);
    }

    /// What this host runs for the app here, unless its hello was refused.
    pub(crate) fn selection(&self) -> Option<Choice> {
        self.link.epoch.as_ref()?.choice
    }

    /// Opens the conversation of a game that was told to wait, once a session for its selection
    /// is ready. `available` says whether held speech can work for this app.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub(crate) fn activate_mac(&mut self, available: impl FnOnce(App) -> bool) {
        let Some(selection) = self.selection() else {
            return;
        };
        let Some(epoch) = &mut self.link.epoch else {
            return;
        };
        // The session is this process's own, so its private events need no credential.
        self.runner_key.clear();
        // Arm key matching at the actual welcome write, before the game's first report.
        epoch.guarded_promotion =
            epoch.hello.talk_key == Some(true) && epoch.hello.named_key == Some(true);
        let session = native_settings(selection, &epoch.hello);
        epoch.welcome.select(&epoch.hello, &selection);
        let voice = epoch.guarded_promotion
            && epoch.hears()
            && available(App::of(&self.link.origin, &epoch.hello.game));
        epoch.welcome.voice = Some(voice);
        epoch.begin(session, &mut self.link.out, Instant::now());
        epoch.confirm_talk_key(voice);
    }

    /// Update the desktop offer without granting voice to an unsupported client.
    pub(crate) fn offer_desktop_voice(&mut self, voice: impl FnOnce(App) -> bool) {
        if self
            .link
            .epoch
            .as_ref()
            .is_some_and(|e| e.guarded_promotion)
        {
            self.update_voice(voice, true);
        }
    }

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

    /// None until this client acknowledges a live, usable conversation. Tools
    /// may legitimately be empty until we confirm the requested strategy.
    #[cfg(any(windows, test))]
    pub(crate) fn assistance(&self) -> Option<bool> {
        self.connected_app()?;
        let epoch = self.link.epoch.as_ref()?;
        if epoch.version == 2 && epoch.hello.decision_model == Some(DecisionRequest::Enabled) {
            Some(epoch.welcome.decision_model == Some(DecisionStatus::Enabled))
        } else {
            None
        }
    }

    /// Revoke permission immediately, even while an older load is completing.
    #[cfg(any(windows, test))]
    pub(crate) fn withdraw_assistance(&mut self) {
        let Some(epoch) = &mut self.link.epoch else {
            return;
        };
        epoch.decision_gate = DecisionGate::WaitingForFiles;
        let out = &mut self.link.out;
        // A toggle can land between queuing the request and the next socket write.
        epoch.receipts.retain(|r| {
            if r.kind != Write::Decision {
                return true;
            }
            let before = out.runner.len();
            out.runner.retain(|event| event["event_id"] != r.id);
            out.runner.len() == before
        });
        epoch.lost_assistance(out, Instant::now());
    }

    /// Keep the same conversation. A decision receipt can change the next
    /// request, never a held input, an in-flight reply or a pending effect.
    #[cfg(any(windows, test))]
    pub(crate) fn configure_assistance(&mut self, enable: bool) -> bool {
        if !self.linked() || (enable && self.assistance() != Some(false)) {
            return false;
        }
        let Some(epoch) = self.link.epoch.as_mut() else {
            return false;
        };
        if epoch.response.is_some()
            || epoch.speaking.is_some()
            || epoch.ask.is_some()
            || !epoch.receipts.is_empty()
            || !epoch.calls.is_empty()
            || !epoch.next.is_empty()
        {
            return false;
        }
        let strategy = if enable {
            epoch.decision_gate = DecisionGate::WaitingForApp;
            DecisionStatus::Enabled
        } else {
            DecisionStatus::Disabled
        };
        epoch.request_decision(strategy, &mut self.link.out, Instant::now());
        true
    }

    #[cfg(any(windows, target_os = "macos", test))]
    pub(crate) fn assistance_pending(&self) -> bool {
        self.link.epoch.as_ref().is_some_and(Epoch::deciding)
    }

    /// Whether held speech can go to the runner. It reads nothing while it loads the decision
    /// model, so the write of a recording could time out, or its answer come too late.
    pub(crate) fn takes_speech(&self) -> bool {
        self.linked() && !self.configuring() && !self.assistance_pending()
    }
}

#[cfg(any(target_os = "macos", test))]
impl Epoch {
    /// Ends the current turn or request, and tells the app to wait for the person.
    fn lose_runner(&mut self, out: &mut Out, now: Instant) {
        out.note("The runner stopped".into());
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
        let acting = std::mem::take(&mut self.calls)
            .into_values()
            .map(|(reply, _)| ReplyTo {
                after_action: true,
                ..reply
            })
            .find(|reply| !reply.spoke && reply.r#gen >= self.r#gen);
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
        self.tools.clear();
        self.runner_session = None;
        self.context_tokens = None;
        self.awaiting_state = None;
        let fix = Waiting::Failed.fix();
        self.refuse(protocol::Refusal::new(Code::NotReady, fix));
    }
}

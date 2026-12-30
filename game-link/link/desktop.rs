//! Discovery chooses one folder and one confirmed host challenge. Stage selection
//! belongs to Runtime. No load, even with identical models, reuses an old session.
use super::*;
use boubou_runtime::{AfterVerification, activity::Phase, models::cache::NoSpace};

pub(super) mod key;

pub(super) struct Setup {
    pub game: String,
    pub models: Selection,
    pub update: Update,
    pub interrupt_response: bool,
    pub prepare_only: bool,
}

impl Setup {
    pub fn parse(
        load: &str,
        host: &str,
        config: Value,
        origin: &MailboxKind,
    ) -> Result<Self, Value> {
        let invalid = |field: &str| json!({"code":"invalid_request","field":field});
        let Value::Object(mut fields) = config else {
            return Err(invalid("config"));
        };
        let Some(Value::String(game)) = fields.remove("game") else {
            return Err(invalid("game"));
        };
        match origin {
            MailboxKind::Shared(id) | MailboxKind::Mod { id, .. } if id != &game => {
                return Err(invalid("game"));
            }
            MailboxKind::Fixed if !app::is_app_id(&game) => return Err(invalid("game")),
            _ => {}
        }
        let mut stages = Vec::new();
        let prepare_only = match fields.remove("prepare_only") {
            Some(Value::Bool(value)) => value,
            None => false,
            _ => return Err(invalid("prepare_only")),
        };
        let mut settings = json!({});
        let mut language = None;
        let mut interrupt_response = true;
        for (name, value) in fields {
            match name.as_str() {
                "stt" | "llm" | "tts" | "stt_backend" | "llm_backend" | "tts_backend" | "voice" => {
                    let Value::String(id) = value else {
                        return Err(invalid(&name));
                    };
                    stages.push((name, id));
                }
                "context_budget" | "max_output_tokens" => settings[name] = value,
                "language" | "interrupt_response" | "instructions" | "stop_note"
                | "temperature" | "top_p" | "reply_language" | "truncation"
                | "output_modalities" => {
                    if prepare_only {
                        return Err(invalid(&name));
                    }
                    match name.as_str() {
                        "language" => language = Some(value),
                        "interrupt_response" => {
                            interrupt_response = value.as_bool().ok_or_else(|| invalid(&name))?
                        }
                        _ => settings[name] = value,
                    }
                }
                // Unknown names can be larger than the entire host frame.
                _ => return Err(invalid("config")),
            }
        }
        let models =
            Selection::resolve_pins(stages).map_err(|e| json!({"code":e.code,"field":e.field}))?;
        if models.stt.is_none() && language.is_some() {
            return Err(invalid("language"));
        }
        let language = match language {
            None | Some(Value::Null) => None,
            Some(Value::String(code)) => Some(code),
            _ => return Err(invalid("audio.input.transcription.language")),
        };
        let mut update = Update::try_from(settings).map_err(invalid)?;
        if models.stt.is_some() {
            update.set_manual_input_16khz(language);
        }
        let (models, session) = Session::validate(models, &update).map_err(|e| {
            let field = match e.field {
                "audio.input.transcription.language" => "language",
                other => other,
            };
            let mut error = json!({"code":e.code,"field":field});
            if let Some((min, max)) = e.range {
                error["minimum"] = min.into();
                error["maximum"] = max.into();
            }
            error
        })?;
        let ready = json!({
            "status": "ready",
            "ready": true,
            "session": session,
            "app_bytes": APP_BYTES,
            "host_bytes": HOST_BYTES,
        });
        if Outbox::room(load, host, ready).is_none() {
            return Err(invalid("config"));
        }
        Ok(Self {
            game,
            models,
            update,
            interrupt_response,
            prepare_only,
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Waiting {
    Resource,
    Consent,
    Verifying,
    FilesReady,
    Loading,
    Download(u64, u64),
    Transfer,
    Busy,
    Memory,
    MissingFiles,
    DiskSpace(Option<NoSpace>),
    Paused,
    Failed,
}

impl Waiting {
    pub(super) fn state(self) -> Value {
        match self {
            Self::Resource => json!({"status":"waiting"}),
            Self::Consent => json!({"status":"awaiting_approval"}),
            Self::Verifying => json!({"status":"verifying"}),
            Self::FilesReady => json!({"status":"files_ready"}),
            Self::Loading => json!({"status":"loading"}),
            Self::Download(done, total) => {
                json!({"status":"downloading","downloaded":done,"total":total})
            }
            Self::Transfer | Self::Busy => json!({"status":"busy"}),
            Self::Memory => json!({"status":"waiting_for_memory"}),
            Self::MissingFiles => json!({"status":"missing_files"}),
            Self::Paused => json!({"status":"paused"}),
            Self::Failed | Self::DiskSpace(_) => json!({"status":"failed"}),
        }
    }

    fn preparing(phase: Phase) -> Self {
        match phase {
            Phase::Consent(_) => Self::Consent,
            Phase::Downloading(done, total) => Self::Download(done, total),
            Phase::Verifying => Self::Verifying,
            Phase::Paused => Self::Paused,
            _ => Self::Resource,
        }
    }
}

/// Keep a live mailbox, including the writer of its last replacement, pinned
/// while refreshing the discovered direct children of each root.
fn find_games(mailboxes: &mut Mailboxes, games: &mut Vec<Game>, pinned: Option<usize>) {
    let now = Instant::now();
    if !mailboxes.due(now) {
        return;
    }
    for note in mailboxes.look(now) {
        crate::trace("link", format_args!("{note}"));
    }
    let mut taken = HashSet::new();
    let mut watching = vec![false; games.len()];
    for (index, game) in games.iter().enumerate() {
        if (game.binding.is_some() || game.writer.pending()) && game.origin.owns(&game.folder) {
            watching[index] = taken.insert(game.folder.clone());
        }
    }
    for (folder, origin) in mailboxes.found() {
        if !taken.insert(folder.into()) {
            continue;
        }
        if let Some(index) = games
            .iter()
            .position(|g| g.folder == folder && &g.origin == origin)
        {
            watching[index] = true;
            continue;
        }
        let slot = if !matches!(origin, MailboxKind::Fixed) && games.len() >= finder::LISTED {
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
            if let Some(index) = slot {
                games[index] = game;
                watching[index] = true;
            } else {
                games.push(game);
                watching.push(true);
            }
        }
    }
    for (game, watching) in games.iter_mut().zip(watching) {
        if !watching && game.watching {
            game.close();
        }
        game.watching = watching;
    }
}

impl Game {
    fn pending(&self, fallback: Waiting) -> Waiting {
        let Some(b) = &self.binding else {
            return fallback;
        };
        if let Some(reason) = b.halted {
            return reason;
        }
        match b.files {
            Files::Probing | Files::Preparing => match b.operation.as_ref().map(Operation::phase) {
                Some(Phase::Idle) => self.waiting,
                Some(Phase::Waiting) if b.files == Files::Probing => Waiting::Busy,
                phase => phase.map_or(Waiting::Resource, Waiting::preparing),
            },
            Files::Ready if b.prepare_only() => Waiting::FilesReady,
            _ if fallback == Waiting::Paused => fallback,
            // File preparation is independent of the game using the session.
            Files::Needed => b.deferred.map_or(Waiting::Resource, |(_, reason)| reason),
            _ if b.connection != Connection::Idle
                || matches!(
                    fallback,
                    Waiting::Busy | Waiting::Verifying | Waiting::Loading
                ) =>
            {
                fallback
            }
            _ => b.deferred.map_or(fallback, |(_, reason)| reason),
        }
    }

    pub(crate) fn files_ready(&self) -> bool {
        self.binding
            .as_ref()
            .is_some_and(|b| b.files == Files::Ready)
    }

    pub(crate) fn request_files(&mut self) {
        let b = self.binding.as_mut().unwrap();
        b.files = Files::Needed;
        b.deferred = None;
    }

    pub(crate) fn defer(&mut self, reason: Waiting) {
        self.binding.as_mut().unwrap().deferred = Some((Instant::now() + HEARTBEAT, reason));
    }

    /// Only completed refusals after verification spend this load's retry.
    pub(crate) fn admission_refused(&mut self, error: &anyhow::Error) -> bool {
        if error.is::<boubou_runtime::models::pin::Incompatible>() {
            self.binding
                .as_mut()
                .unwrap()
                .refuse_selection("unsupported_model");
            return true;
        }
        let Some(cause) = error.downcast_ref::<Unavailable>() else {
            return false;
        };
        let binding = self.binding.as_mut().unwrap();
        if matches!(binding.files, Files::Preparing | Files::Probing) {
            binding.files = Files::Needed;
        }
        let wait = match cause {
            Unavailable::Capacity => Waiting::Memory,
            Unavailable::Busy => Waiting::Busy,
            _ => {
                binding.refuse_capacity(cause);
                return true;
            }
        };
        if error.is::<AfterVerification>() && std::mem::replace(&mut binding.retried, true) {
            self.halt(Waiting::Failed);
        } else {
            self.defer(wait);
        }
        true
    }

    pub(crate) fn waiting_for_memory(&self) -> bool {
        self.binding.as_ref().is_some_and(|b| {
            b.connection == Connection::Idle
                && (b.usable(Instant::now())
                    || b.prepare_only() && b.operation.is_some() && b.heard.elapsed() < STALE)
                && self.pending(Waiting::Resource) == Waiting::Memory
        })
    }
}

pub(crate) struct DesktopGroup {
    mailboxes: Mailboxes,
    games: Vec<Game>,
    selected: Option<(usize, String)>,
    next: usize,
    seen: Option<bool>,
    running: Box<dyn FnMut(App) -> bool + Send>,
}

impl DesktopGroup {
    pub(crate) fn new(
        mailboxes: impl Into<Mailboxes>,
        running: impl FnMut(App) -> bool + Send + 'static,
    ) -> Self {
        Self {
            mailboxes: mailboxes.into(),
            games: Vec::new(),
            selected: None,
            next: 0,
            seen: None,
            running: Box::new(running),
        }
    }

    pub(crate) fn poll(
        &mut self,
        activity: &Activity,
        waiting: Waiting,
        started: bool,
        mut tick: impl FnMut(&mut Game) -> Result<()>,
    ) -> Result<()> {
        let pinned = self.selected.as_ref().map(|s| s.0);
        find_games(&mut self.mailboxes, &mut self.games, pinned);
        for (index, game) in self.games.iter_mut().enumerate() {
            let owns = pinned == Some(index);
            // Keep a retry's wait visible until the open passes preflight.
            if owns
                && started
                && matches!(waiting, Waiting::Verifying | Waiting::Loading)
                && let Some(binding) = &mut game.binding
            {
                binding.deferred = None;
            }
            game.waiting =
                game.pending(if pinned.is_some() && !owns && waiting != Waiting::Paused {
                    Waiting::Busy
                } else {
                    waiting
                });
            if owns {
                if let Some(app) = game.app() {
                    let seen = self.seen.get_or_insert_with(|| (self.running)(app));
                    if *seen
                        && game
                            .binding
                            .as_ref()
                            .is_some_and(|b| b.heard.elapsed() > STALE)
                        && !(self.running)(app)
                    {
                        game.close();
                    }
                }
                tick(game)?;
            } else {
                game.wait()?;
            }
            game.track(activity);
        }
        if let Some((index, host)) = &self.selected {
            let game = &self.games[*index];
            let deferred = game.binding.as_ref().is_some_and(|b| b.deferred.is_some());
            if game.reserved() != Some(host) || (!started && (deferred || !game.eligible())) {
                // The previous worker must close before selecting a replacement.
                self.selected = None;
                self.seen = None;
            }
        } else if !started {
            // A memory wait can expire before we reach the end of the list.
            // Give every playable caller a turn before probing that waiter again.
            self.selected = (self.next..self.games.len())
                .chain(0..self.next)
                .find_map(|index| {
                    let game = &self.games[index];
                    game.reserved()
                        .filter(|_| game.eligible() && game.operation().is_some())
                        .map(|host| (index, host.to_owned()))
                });
            if let Some((index, _)) = self.selected {
                self.next = index + 1;
            }
        }
        Ok(())
    }

    pub(crate) fn active(&mut self) -> Option<&mut Game> {
        Some(&mut self.games[self.selected.as_ref()?.0])
    }

    /// The host challenge is unique to this particular load and survives its heartbeats.
    pub(crate) fn prepare(&mut self, local_only: bool) -> Option<(String, Selection, Operation)> {
        let b = self
            .games
            .iter_mut()
            .filter_map(|g| g.binding.as_mut())
            .filter(|b| {
                b.files == Files::Needed
                    && b.operation.is_some()
                    && b.heard.elapsed() < STALE
                    && (b.prepare_only() || !b.input.paused)
                    // A transfer slot can resolve a local miss immediately.
                    // Reader admission must back off in both queues.
                    && b.deferred.is_none_or(|(until, reason)| {
                        !local_only && reason == Waiting::Transfer || Instant::now() >= until
                    })
            })
            .min_by_key(|b| {
                let next = b.deferred.filter(|_| local_only).map(|(until, _)| until);
                (next, b.prepare_only())
            })?;
        b.files = if local_only {
            Files::Probing
        } else {
            Files::Preparing
        };
        let operation = b.operation.clone()?;
        // Keep the previous wait until the retry reports its own phase.
        if matches!(b.deferred.take(), Some((_, Waiting::Memory))) {
            operation.set_phase(Phase::Idle);
        }
        Some((
            b.host.clone(),
            b.setup.as_ref().ok()?.models.clone(),
            operation,
        ))
    }

    pub(crate) fn file_game(&mut self, host: &str) -> Option<&mut Game> {
        self.games.iter_mut().find(|g| g.reserved() == Some(host))
    }

    pub(crate) fn finish_files(&mut self, host: &str, result: Waiting) -> Option<&mut Game> {
        let game = self.file_game(host)?;
        match result {
            Waiting::FilesReady => game.binding.as_mut()?.files = Files::Ready,
            Waiting::Busy => {
                game.request_files();
                game.defer(Waiting::Transfer);
            }
            reason => game.halt(reason),
        }
        Some(game)
    }

    pub(crate) fn waiting_for_memory(&self) -> bool {
        self.games.iter().any(Game::waiting_for_memory)
    }

    pub(crate) fn failure(&self) -> Option<Waiting> {
        self.games
            .iter()
            .filter_map(|g| g.binding.as_ref().filter(|b| b.confirmed)?.halted)
            .max_by_key(|reason| match reason {
                Waiting::DiskSpace(_) => 2,
                Waiting::Failed => 1,
                _ => 0,
            })
    }

    pub(crate) fn retries(&self) -> Vec<(u64, String)> {
        self.games
            .iter()
            .filter_map(|game| {
                let binding = game.binding.as_ref()?;
                Some((binding.retry?, game.label()?))
            })
            .collect()
    }

    /// Reloads and heartbeat gaps retire even a retry for the same folder.
    pub(crate) fn retry(&mut self, token: u64) {
        if let Some(binding) = self
            .games
            .iter_mut()
            .filter_map(|g| g.binding.as_mut())
            .find(|b| b.retry == Some(token) && b.heard.elapsed() < STALE)
        {
            binding.halted = None;
            binding.retry = None;
            binding.retried = false;
            binding.deferred = None;
            binding.files = if binding.prepare_only() {
                Files::Needed
            } else {
                Files::Unchecked
            };
            binding.check_capacity();
        }
    }

    #[cfg(any(windows, test))]
    pub(crate) fn connected(&self) -> Option<App<'_>> {
        let game = &self.games[self.selected.as_ref()?.0];
        game.connected_app()?;
        game.app()
    }

    #[cfg(any(windows, test))]
    pub(crate) fn asks_to_talk(&self) -> Option<App<'_>> {
        let game = &self.games[self.selected.as_ref()?.0];
        self.connected().filter(|_| game.wants_input())
    }

    #[cfg(any(windows, test))]
    pub(crate) fn look_again(&mut self) {
        self.seen = None;
    }

    pub(crate) fn finish(mut self, patience: Duration) {
        let deadline = Instant::now() + patience;
        for game in &mut self.games {
            game.reset();
        }
        for game in &self.games {
            game.writer.wait_delivered(deadline);
        }
    }
}

//! Discovery chooses one folder and one confirmed host challenge. Stage selection
//! belongs to Runtime. No load, even with identical models, reuses an old session.
use super::*;

pub(super) mod key;

pub(super) struct Setup {
    pub game: String,
    pub models: Selection,
    pub update: Option<Update>,
    pub interrupt_response: bool,
}

impl Setup {
    pub fn parse(config: Value, origin: &MailboxKind) -> Result<Self, Value> {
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
                "language" => language = Some(value),
                "interrupt_response" => {
                    interrupt_response = value.as_bool().ok_or_else(|| invalid(&name))?
                }
                "instructions" | "stop_note" | "context_budget" | "max_output_tokens"
                | "temperature" | "top_p" | "reply_language" | "truncation"
                | "output_modalities" => settings[name] = value,
                _ => return Err(invalid("config")),
            }
        }
        let models =
            Selection::resolve(stages).map_err(|e| json!({"code":e.code,"field":e.field}))?;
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
        let models = Session::validate(models, &update).map_err(|e| {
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
        models
            .check_capacity()
            .map_err(|_| json!({"code":"insufficient_capacity","field":"selection"}))?;
        Ok(Self {
            game,
            models,
            update: Some(update),
            interrupt_response,
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Waiting {
    Loading,
    Download(u64, u64),
    Busy,
    Memory,
    MissingFiles,
    Paused,
    Failed,
}

impl Waiting {
    pub(super) fn state(self) -> Value {
        match self {
            Self::Loading => json!({"status":"loading"}),
            Self::Download(done, total) => {
                json!({"status":"loading","downloaded":done,"total":total})
            }
            Self::Busy => json!({"status":"busy"}),
            Self::Memory => json!({"status":"waiting_for_memory"}),
            Self::MissingFiles => json!({"status":"missing_files"}),
            Self::Paused => json!({"status":"paused"}),
            Self::Failed => json!({"status":"failed"}),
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

pub(crate) struct DesktopGroup {
    mailboxes: Mailboxes,
    games: Vec<Game>,
    selected: Option<(usize, String)>,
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
            game.waiting = if let Some(reason) = game.binding.as_ref().and_then(|b| b.halted) {
                reason
            } else if pinned.is_some() && !owns {
                Waiting::Busy
            } else {
                waiting
            };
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
            if game.reserved() != Some(host) || (!started && !game.eligible()) {
                // The previous worker must close before selecting a replacement.
                self.selected = None;
                self.seen = None;
            }
        } else if !started {
            self.selected = self.games.iter().enumerate().find_map(|(index, game)| {
                game.reserved()
                    .filter(|_| game.eligible() && game.operation().is_some())
                    .map(|host| (index, host.to_owned()))
            });
        }
        Ok(())
    }

    pub(crate) fn active(&mut self) -> Option<&mut Game> {
        Some(&mut self.games[self.selected.as_ref()?.0])
    }

    pub(crate) fn halted(&self) -> bool {
        self.games
            .iter()
            .any(|g| g.binding.as_ref().is_some_and(|b| b.halted.is_some()))
    }

    /// An explicit retry releases one waiting binding, never another live game.
    pub(crate) fn retry(&mut self) {
        if let Some(binding) = self
            .games
            .iter_mut()
            .filter_map(|g| g.binding.as_mut())
            .find(|b| b.halted.is_some())
        {
            binding.halted = None;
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

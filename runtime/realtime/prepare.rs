//! A count is a proposal. Only commit its evictions and new words once the
//! exact prompt has room and the generation stage has accepted the work.
use super::*;

pub(super) struct Preparation {
    pub ticket: Ticket,
    pub plan: Plan,
    prompt: Prompt,
    skip: usize,
    stale: bool,
}

pub(super) struct Plan {
    pub bytes: usize,
    pub request: Option<String>,
    pub after: Option<String>,
    pub settings: Settings,
    pub change: Change,
}

pub(super) enum Change {
    Update(Update),
    Record(Item),
    Reply(Draft),
}

pub(super) struct Draft {
    pub item: String,
    pub extra: Option<Item>,
    pub context: Vec<Item>,
    pub input: Option<Vec<Item>>,
    pub isolated: bool,
    pub metadata: Value,
    pub target: Option<u64>,
    pub automatic: bool,
}

impl Plan {
    pub fn automatic(&self) -> Option<u64> {
        match &self.change {
            Change::Reply(d) if d.automatic => d.target,
            _ => None,
        }
    }

    pub fn uses_history(&self) -> bool {
        !matches!(&self.change, Change::Reply(d) if d.input.is_some())
    }

    fn field(&self) -> &'static str {
        match self.change {
            Change::Update(_) => "session.context_budget",
            Change::Record(_) => "item",
            Change::Reply(_) => "response",
        }
    }

    fn extra(&self) -> Option<&Item> {
        match &self.change {
            Change::Record(item) => Some(item),
            Change::Reply(d) => d.extra.as_ref(),
            _ => None,
        }
    }

    fn trim_to(&self, history: &History, skip: usize) -> Option<usize> {
        if !self.uses_history() || !self.settings.trim || matches!(self.change, Change::Update(_)) {
            return None;
        }
        let protected = (!self.extra().is_some_and(Item::is_user)).then(|| history.answer_turn());
        history.trim_to(skip, protected)
    }

    fn prompt(&self, history: &History, skip: usize) -> Option<Prompt> {
        let messages = if let Change::Reply(d) = &self.change
            && let Some(input) = &d.input
        {
            let mut messages = Vec::new();
            for item in input {
                item.render(&mut messages);
            }
            messages
        } else {
            let context = match &self.change {
                Change::Reply(d) => d.context.as_slice(),
                _ => &[],
            };
            history.messages(
                skip,
                context,
                self.extra(),
                self.settings.stop_note.as_deref(),
            )?
        };
        let mut prompt = self.settings.prompt(messages);
        // A record asks for storage, not a generation. The worker's smallest
        // valid output reservation is one token.
        if matches!(self.change, Change::Record(_)) {
            prompt.max_tokens = 1;
        }
        Some(prompt)
    }
}

impl InvalidSetting {
    fn new(code: &'static str, field: &'static str) -> Self {
        Self {
            code,
            field,
            range: None,
        }
    }
}

impl Session {
    /// Check a record before consuming input or displacing background work.
    /// The queue can change before submission, so check again when applying it.
    pub fn validate_record(&self, item: &Item, after: Option<&str>) -> Result<(), InvalidSetting> {
        self.0.borrow().validate_item(item, after)
    }

    /// Validate settings and capabilities before interrupting a prior reply.
    /// The eventual submission still owns its position and capacity checks.
    /// Return the requested speaker rate, or None for text.
    pub fn validate_response(&self, response: &Response) -> Result<Option<u32>, InvalidSetting> {
        let state = self.0.borrow();
        state.check_position(response.after.as_deref())?;
        state
            .reply_settings(response, &state.settings)
            .map(|s| s.audio.then_some(s.output_rate))
    }
}

impl State {
    fn check_position(&self, after: Option<&str>) -> Result<(), InvalidSetting> {
        if self.stale(after) {
            return Err(InvalidSetting::new("stale_position", "after"));
        }
        Ok(())
    }

    fn candidate(
        &self,
        base: &Settings,
        edit: &Update,
        isolated_audio: Option<bool>,
    ) -> Result<Settings, InvalidSetting> {
        let settings = base.change(edit, &self.models, isolated_audio)?;
        if settings.voice != self.settings.voice
            && settings
                .voice
                .as_ref()
                .is_some_and(|voice| self.jobs.missing_voice(voice))
        {
            return Err(InvalidSetting::new("missing_files", "audio.output.voice"));
        }
        Ok(settings)
    }

    fn reply_settings(
        &self,
        response: &Response,
        base: &Settings,
    ) -> Result<Settings, InvalidSetting> {
        if response.say.is_none() && self.models.llm.is_none() {
            return Err(InvalidSetting::new("invalid_request", "llm"));
        }
        if let Some(model) = &self.models.llm {
            for (field, items) in [
                ("context", response.context.as_slice()),
                ("input", response.input.as_deref().unwrap_or_default()),
            ] {
                if !items.iter().all(|item| item.supported_by(model)) {
                    return Err(InvalidSetting::new("invalid_value", field));
                }
            }
        }
        // Isolated lines keep the output preference, never the
        // dialogue's language instruction. Private generation defaults to text.
        let isolated_audio = response
            .isolated
            .then_some(response.say.is_some() && base.audio);
        let settings = self.candidate(base, &response.settings, isolated_audio)?;
        let field = match &response.say {
            Some(Say::Stream) if !settings.audio => "output_modalities",
            Some(Say::Text(s))
                if settings.audio && s.chars().count() > crate::models::MAX_INPUT_CHARS =>
            {
                "say"
            }
            _ => return Ok(settings),
        };
        Err(InvalidSetting::new("invalid_value", field))
    }

    fn invalid(&mut self, request: Option<String>, scope: &str, invalid: InvalidSetting) {
        let InvalidSetting { code, field, range } = invalid;
        let field = if field == "llm" && code == "invalid_request" {
            field.to_owned()
        } else {
            format!("{scope}.{field}")
        };
        self.emit(request, Output::Refused { code, field, range });
    }

    pub(super) fn update(&mut self, request: Option<String>, edit: Update, bytes: usize) {
        let settings = match self.candidate(&self.settings, &edit, None) {
            Ok(settings) => settings,
            Err(e) => {
                self.invalid(request, "session", e);
                return;
            }
        };
        if self.models.llm.is_none() || !edit.needs_count() {
            self.apply(request, settings, edit);
            return;
        }
        self.prepare(
            Plan {
                bytes,
                request,
                after: None,
                settings,
                change: Change::Update(edit),
            },
            0,
        )
    }

    fn apply(&mut self, request: Option<String>, settings: Settings, edit: Update) {
        if edit.resets_input(&self.settings) {
            self.clear_audio();
            self.preview = None;
        } else if let Some(vad) = &settings.detect {
            self.audio.trim_idle(vad);
        }
        self.settings = settings.into();
        self.emit(request, Output::Updated(self.describe()));
    }

    fn validate_item(&self, item: &Item, after: Option<&str>) -> Result<(), InvalidSetting> {
        self.check_position(after)?;
        let model = self
            .models
            .llm
            .as_ref()
            .ok_or(InvalidSetting::new("invalid_request", "llm"))?;
        if item.is_system()
            || !item.supported_by(model)
            || self.history.contains(&item.id)
            || self.speech.as_deref() == Some(item.id.as_str())
            || self
                .waiting
                .iter()
                .any(|i| matches!(i, Input::Capture(c) if c.item == item.id))
        {
            return Err(InvalidSetting::new("invalid_conversation_item", "item"));
        }
        Ok(())
    }

    pub(super) fn record(
        &mut self,
        request: Option<String>,
        item: Item,
        after: Option<String>,
        bytes: usize,
        prior: Option<&Settings>,
    ) {
        if let Err(error) = self.validate_item(&item, after.as_deref()) {
            self.refuse(request, error.code, error.field);
        } else {
            self.prepare(
                Plan {
                    bytes,
                    request,
                    after,
                    settings: prior.unwrap_or(&self.settings).clone(),
                    change: Change::Record(item),
                },
                0,
            );
        }
    }

    pub(super) fn begin_reply(
        &mut self,
        request: Option<String>,
        response: Response,
        automatic: Option<u64>,
        bytes: usize,
        prior: Option<&Settings>,
    ) {
        if self.reply.is_some() {
            self.refuse(
                request,
                "conversation_already_has_active_response",
                "response",
            );
            return;
        }
        let settings = match self.reply_settings(&response, prior.unwrap_or(&self.settings)) {
            Ok(settings) => settings,
            Err(e) => {
                self.invalid(request, "response", e);
                return;
            }
        };
        if let Some(text) = response.say {
            self.begin_line(
                request,
                settings,
                text,
                response.isolated,
                response.metadata,
            );
            return;
        }
        if response.needs_input() {
            if let Some(code) = self.failed_input {
                self.refuse(request, code, "input");
                return;
            }
            if self.history.unanswered.is_none() {
                self.refuse(request, "invalid_request", "response.after");
                return;
            }
        }
        let extra = response
            .user_text
            .map(|text| Item::user(self.history.item_id(), text, false));
        let target = if extra.is_some() {
            Some(self.history.turn + 1)
        } else if response.input.is_none() {
            self.history.unanswered
        } else {
            None
        };
        self.prepare(
            Plan {
                bytes,
                request,
                after: response.after,
                settings,
                change: Change::Reply(Draft {
                    item: self.history.item_id(),
                    extra,
                    context: response.context,
                    input: response.input,
                    isolated: response.isolated,
                    metadata: response.metadata,
                    target,
                    automatic: automatic.is_some(),
                }),
            },
            0,
        )
    }

    fn prepare(&mut self, plan: Plan, mut skip: usize) {
        if self.stale(plan.after.as_deref()) {
            self.refuse(plan.request, "stale_position", "after");
            return;
        }
        let prompt = loop {
            if let Some(prompt) = plan.prompt(&self.history, skip) {
                break prompt;
            }
            let Some(next) = plan.trim_to(&self.history, skip) else {
                let field = plan.field();
                return self.refuse(plan.request, "input_too_long", field);
            };
            skip = next;
        };
        match self.jobs.submit(Work::Count(prompt.clone())) {
            Ok(ticket) => {
                self.preparing = Some(Preparation {
                    ticket,
                    stale: false,
                    prompt,
                    plan,
                    skip,
                })
            }
            Err(_) => self.refuse(plan.request, "inference_failed", "llm"),
        }
    }

    pub(super) fn counted(&mut self, prep: Preparation, part: ResultPart) -> Result<()> {
        let Preparation {
            plan,
            stale,
            mut prompt,
            skip,
            ..
        } = prep;
        if self.stale(plan.after.as_deref()) {
            self.refuse(plan.request, "stale_position", "after");
            return Ok(());
        }
        // Cancellation can change the history while the worker counts. A
        // template refusal belongs to that same superseded prompt.
        if stale && matches!(part, ResultPart::Count(_) | ResultPart::InvalidInput) {
            self.prepare(plan, 0);
            return Ok(());
        }
        let ResultPart::Count(tokens) = part else {
            let (code, field) = if matches!(part, ResultPart::InvalidInput) {
                ("invalid_value", "llm")
            } else if matches!(&plan.change, Change::Update(edit) if edit.changes_budget()) {
                (part.failure(), "session.context_budget.total_tokens")
            } else {
                (part.failure(), "llm")
            };
            self.refuse(plan.request, code, field);
            return Ok(());
        };
        let mut fits = tokens.is_some_and(|n| prompt.fits(n));
        if fits && matches!(plan.change, Change::Reply(_)) && plan.settings.budget.output.is_none()
        {
            prompt.max_tokens = plan.settings.budget.total - tokens.unwrap() as u32;
            // Filling the remaining room can add digits to the serialized request.
            fits = prompt.request(false)?.is_some();
        }
        // Tokens reserve model context. Encoded bytes separately protect
        // the smallest deliverable answer and its correctable audio source.
        let mut bytes = plan.extra().map_or(0, Item::bytes);
        if let Change::Reply(draft) = &plan.change
            && !draft.isolated
        {
            bytes += Reply::minimum(&draft.item, plan.settings.audio);
        }
        let mut skip = skip;
        if fits && !plan.uses_history() && bytes > 0 {
            if let Some(next) = self.room(bytes, None, plan.settings.trim) {
                skip = next;
            } else {
                fits = false;
            }
        }
        if !fits || (bytes > 0 && !self.history.fits(skip, bytes)) {
            if let Some(next) = plan.trim_to(&self.history, skip) {
                self.prepare(plan, next);
                return Ok(());
            }
            let field = plan.field();
            self.refuse(plan.request, "input_too_long", field);
            return Ok(());
        }
        match plan.change {
            Change::Update(edit) => self.apply(plan.request, plan.settings, edit),
            Change::Record(item) => {
                self.insert(plan.request, item, skip);
            }
            Change::Reply(mut draft) => {
                let Ok(ticket) = self.jobs.submit(Work::Generate(prompt)) else {
                    self.refuse(plan.request, "inference_failed", "llm");
                    return Ok(());
                };
                if let Some(item) = draft.extra.take() {
                    self.insert(plan.request.clone(), item, skip);
                } else if skip > 0 {
                    self.advance_history(skip);
                }
                self.generate(plan.request, plan.settings, draft, ticket);
            }
        }
        Ok(())
    }

    pub(super) fn recount(&mut self) {
        if let Some(p) = &mut self.preparing
            && matches!(p.plan.change, Change::Update(_))
        {
            p.stale = true;
        } else if let Some(p) = self
            .preparing
            .take_if(|p| p.plan.uses_history() || p.plan.after.is_some())
        {
            drop(p.ticket);
            self.prepare(p.plan, 0);
        }
    }

    fn insert(&mut self, request: Option<String>, item: Item, skip: usize) {
        let turn = if item.is_user() {
            self.failed_input = None;
            self.history.turn + 1
        } else {
            let turn = self.history.answer_turn();
            if !item.text().is_empty() {
                self.history.answered(turn, false);
            }
            turn
        };
        let position = self.advance_history(skip);
        self.history.insert(item.clone(), turn, item.bytes());
        self.emit(request, Output::Recorded { item, position });
    }

    pub(super) fn advance_history(&mut self, skip: usize) -> String {
        let position = self.advance();
        for item_id in self.history.drain(skip) {
            self.emit(
                None,
                Output::Deleted {
                    item_id,
                    position: position.clone(),
                },
            );
        }
        position
    }

    pub(super) fn room(&self, bytes: usize, active: Option<u64>, trim: bool) -> Option<usize> {
        let mut skip = 0;
        while !self.history.fits(skip, bytes) {
            if !trim {
                return None;
            }
            skip = self.history.trim_to(skip, active)?;
        }
        Some(skip)
    }
}

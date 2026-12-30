//! A mailbox report is evidence of intent, never evidence of a physical press.
use super::*;
use desktop::key::{LIFETIME, Matcher, Sample};

pub(super) struct Voice {
    available: bool,
    pub grant: Option<String>,
    matcher: Matcher,
    pending: VecDeque<(u64, Instant)>,
    pub held: Option<u64>,
    // Release ends the physical hold even if the session queue is full.
    pub clip: Option<(u64, Vec<i16>)>,
    mic: Option<bool>,
    pub source: Option<(u64, Instant)>,
    pub last_user: u64,
    pub last_sound: Option<Instant>,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            available: false,
            grant: None,
            matcher: Matcher::new(),
            pending: VecDeque::new(),
            held: None,
            clip: None,
            mic: None,
            source: None,
            last_user: 0,
            last_sound: None,
        }
    }
}

impl Voice {
    #[cfg(test)]
    pub(super) fn arm_at(&mut self, sample: Sample) -> bool {
        self.matcher.arm(sample)
    }

    pub fn armed(&self) -> bool {
        self.matcher.armed()
    }

    /// Whether the microphone delivers audio of a hold. Opening it does not count.
    pub fn recording(&self) -> bool {
        self.mic == Some(true)
    }

    pub fn current(&self) -> Option<u64> {
        // A later report may already have a matching native edge waiting for us.
        // An unmatched report expires without permanently retiring this source.
        let (source, _) = self.source?;
        self.pending
            .back()
            .is_none_or(|(seq, _)| *seq <= source)
            .then_some(source)
    }

    pub fn count(&self) -> usize {
        self.pending.len() + usize::from(self.held.is_some() || self.clip.is_some())
    }

    pub fn describe(&self, state: &mut Value, input: u64) {
        state["voice"] = self.available.into();
        if let Some(grant) = &self.grant {
            state["input"] = input.into();
            state["grant"] = grant.clone().into();
            state["armed"] = self.armed().into();
            if let Some((source, _)) = self.source {
                state["source"] = source.into();
            }
        }
        if let (Some(request), Some(ready)) = (self.held, self.mic) {
            state["mic"] =
                json!({"request":request,"status":if ready { "ready" } else { "preparing" }});
        }
    }
}

impl Binding {
    // A user input can pass preflight while an older clip is still transcribing.
    // Recording tool output alone does not supersede that clip.
    pub(super) fn submitted(&mut self, seq: u64, user: bool, source: Option<u64>) {
        if user {
            self.voice.last_user = seq;
        }
        if user || source.is_some() {
            self.voice.source = None;
            self.dirty = true;
        }
    }

    pub(super) fn cancel_press(&mut self, seq: u64, now: Instant) -> bool {
        if self.voice.held == Some(seq) {
            self.end_hold(now);
            self.voice.matcher.cancel_hold();
        } else if self.voice.clip.take_if(|(n, _)| *n == seq).is_some() {
            self.cancelled(seq, now);
        } else if let Some(index) = self.voice.pending.iter().position(|(n, _)| *n == seq) {
            self.voice.pending.remove(index);
            self.voice.matcher.discard(seq);
            self.cancelled(seq, now);
        } else {
            return false;
        }
        true
    }

    pub(super) fn cancel_presses(&mut self, through: u64, now: Instant) {
        self.voice.matcher.discard_through(through);
        while self
            .voice
            .pending
            .front()
            .is_some_and(|(n, _)| *n <= through)
        {
            let (n, _) = self.voice.pending.pop_front().unwrap();
            self.cancelled(n, now);
        }
        let current = self
            .voice
            .held
            .or_else(|| self.voice.clip.as_ref().map(|c| c.0));
        if let Some(n) = current.filter(|&n| n <= through) {
            self.cancel_press(n, now);
        }
        if self.voice.source.is_some_and(|(n, _)| n <= through) {
            self.voice.source = None;
            self.dirty = true;
        }
    }

    fn end_hold(&mut self, now: Instant) {
        if let Some(n) = self.voice.held.take() {
            self.voice.mic = None;
            self.cancelled(n, now);
        }
    }

    pub(super) fn revoke_key(&mut self, now: Instant) {
        if self.voice.grant.take().is_some() {
            self.voice.matcher.fence();
            self.end_hold(now);
            self.cancel_presses(MAX, now);
            self.dirty = true;
        }
    }

    fn check_clock(&mut self, now: Instant) {
        if self.voice.armed() && !Sample::now().is_some_and(|s| self.voice.matcher.check(s)) {
            self.revoke_key(now);
        }
    }

    pub(super) fn refresh_key(&mut self, now: Instant) -> Result<()> {
        self.check_clock(now);
        while self
            .voice
            .pending
            .front()
            .is_some_and(|(_, at)| now.duration_since(*at) > LIFETIME)
        {
            let (n, _) = self.voice.pending.pop_front().unwrap();
            self.voice.matcher.discard_through(n);
            self.queue(n, refusal("unmatched_press", "key"), now);
        }
        if self
            .voice
            .source
            .is_some_and(|(_, at)| now.duration_since(at) >= SILENT)
        {
            self.voice.source = None;
            self.dirty = true;
        }
        let valid = match self.input.key {
            Some(Button::Key(code)) => code & 0x7f != 0,
            Some(Button::Mouse(button)) => (1..=5).contains(&button),
            None => false,
        };
        if self.ready.is_none()
            || !self.voice.available
            || !self.usable(now)
            || !valid
            || self.input.input == 0
        {
            self.revoke_key(now);
        } else if self.voice.grant.is_none() {
            self.voice.grant = Some(token::<12>()?);
            self.dirty = true;
        } else if !self.voice.armed() && self.voice.grant == self.input.grant {
            if Sample::now().is_some_and(|s| self.voice.matcher.arm(s)) {
                self.dirty = true;
            } else {
                self.revoke_key(now);
            }
        }
        Ok(())
    }

    pub(super) fn press(
        &mut self,
        seq: u64,
        key: Button,
        grant: &str,
        up: u64,
        at: u64,
        now: Instant,
    ) {
        if self.setup.as_ref().unwrap().models.stt.is_none() {
            self.queue(seq, refusal("invalid_request", "stt"), now);
        } else if self.voice.armed()
            && self.input.key == Some(key)
            && self.voice.grant.as_deref() == Some(grant)
            && at <= MAX
            && Sample::now().is_some_and(|s| self.voice.matcher.report(seq, up, at, s))
        {
            self.voice.pending.push_back((seq, now));
        } else {
            self.queue(seq, refusal("invalid_press", "grant"), now);
            if self.voice.grant.is_some() && !self.voice.armed() {
                self.revoke_key(now);
            }
        }
    }
}

impl Game {
    #[cfg(any(windows, test))]
    pub(crate) fn wants_input(&self) -> bool {
        self.selection().is_some_and(|s| s.stt.is_some())
    }

    pub(crate) fn offer_desktop_voice(&mut self, offer: impl FnOnce(App) -> bool) {
        let available =
            self.selection().is_some_and(|s| s.stt.is_some()) && self.app().is_some_and(offer);
        if let Some(b) = &mut self.binding
            && available != b.voice.available
        {
            b.voice.available = available;
            if !available {
                b.revoke_key(Instant::now());
            }
            b.dirty = true;
        }
    }

    pub(crate) fn takes_speech(&self) -> bool {
        self.talk_until().is_some()
    }

    pub(crate) fn talk_until(&self) -> Option<(App<'_>, Button, Instant)> {
        let b = self.binding.as_ref()?;
        (b.usable(Instant::now()) && b.voice.armed()).then_some((
            self.app()?,
            b.input.key?,
            b.heard + STALE,
        ))
    }

    pub(crate) fn revoke_key(&mut self) {
        if let Some(b) = &mut self.binding {
            b.revoke_key(Instant::now());
        }
    }

    pub(crate) fn fence_expired_key(&mut self, now: Instant, grant: Option<Instant>) {
        if grant.is_some_and(|until| now >= until)
            || self
                .binding
                .as_ref()
                .is_some_and(|b| now >= b.heard + STALE)
        {
            self.revoke_key();
        }
    }

    pub(crate) fn check_desktop_key_clock(&mut self) {
        if let Some(b) = &mut self.binding {
            b.check_clock(Instant::now());
        }
    }

    pub(crate) fn take_key_reset(&mut self) -> bool {
        self.binding
            .as_mut()
            .is_some_and(|b| b.voice.matcher.take_invalidated())
    }

    pub(crate) fn claim_talk_key(
        &mut self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> Option<Instant> {
        self.check_desktop_key_clock();
        self.talk_until()?;
        let b = self.binding.as_mut()?;
        let claim = b.voice.matcher.claim(earliest?, press, previous);
        if !b.voice.armed() {
            self.revoke_key();
        }
        claim
    }

    #[cfg(any(windows, test))]
    pub(crate) fn key_refusal(
        &self,
        earliest: Option<Instant>,
        press: Instant,
        previous: Option<Instant>,
    ) -> crate::trace::Refusal {
        match &self.binding {
            Some(b) if self.talk_until().is_some() || !b.voice.armed() => {
                b.voice.matcher.refusal(earliest, press, previous)
            }
            _ => crate::trace::Refusal::Closed,
        }
    }

    /// Called only after matching native evidence. A claim discarded by a newer
    /// input, cut, or permission change cannot interrupt the current reply.
    pub(crate) fn accept_press(&mut self, host: &mut impl Host) -> Result<bool> {
        if self.talk_until().is_none() {
            return Ok(false);
        }
        let b = self.binding.as_mut().unwrap();
        let Some((seq, press)) = b.voice.matcher.take_claimed() else {
            return Ok(false);
        };
        let Some(index) = b.voice.pending.iter().position(|(n, _)| *n == seq) else {
            return Ok(false);
        };
        b.voice.pending.remove(index);
        let now = Instant::now();
        if seq < b.voice.last_user {
            b.cancelled(seq, now);
            return Ok(false);
        }
        // A warm recorder can include audio from the physical edge, even if
        // the speaker drained while the game report was in flight.
        if !b.setup.as_ref().unwrap().interrupt_response
            && (b.has_device_audio() || b.voice.last_sound.is_some_and(|end| press <= end))
        {
            b.queue(seq, refusal("busy", "playback"), now);
            return Ok(false);
        }
        // A newly matched physical press supersedes the old hold on the same grant.
        b.end_hold(now);
        b.new_input(host, seq, Interrupt::NewInput, now)?;
        host.session().discard_clip_preview();
        if !b.usable(Instant::now()) || !b.voice.armed() {
            b.cancelled(seq, Instant::now());
            return Ok(false);
        }
        b.foreground = seq;
        b.voice.held = Some(seq);
        Ok(true)
    }

    pub(crate) fn show_mic(&mut self, steady: Option<bool>) {
        if let Some(b) = &mut self.binding
            && b.voice.held.is_some()
            && b.voice.mic != steady
        {
            b.voice.mic = steady;
            b.dirty = true;
        }
    }

    pub(crate) fn mic_opening(&mut self) {
        self.show_mic(Some(false));
        if let Some(b) = &mut self.binding {
            b.publish(&self.writer, self.waiting, Instant::now());
        }
    }

    pub(crate) fn capture_limit(&mut self) {
        if self.talk_until().is_some()
            && let Some(b) = &mut self.binding
            && let Some(seq) = b.voice.held
        {
            b.queue(seq, json!({"type":"capture_limit"}), Instant::now());
        }
    }

    pub(crate) fn preview(&self, session: &Session, pcm: &[i16]) {
        if self.talk_until().is_some()
            && let Some(seq) = self.binding.as_ref().and_then(|b| b.voice.held)
        {
            session.preview_clip(&seq.to_string(), pcm);
        }
    }

    pub(crate) fn commit(&mut self, session: &Session, pcm: Vec<i16>) -> Result<()> {
        if self.talk_until().is_none() {
            self.unspoken();
            return Ok(());
        }
        let b = self.binding.as_mut().unwrap();
        if let Some(seq) = b.voice.held.take() {
            b.voice.mic = None;
            b.dirty = true;
            b.voice.clip = Some((seq, pcm));
            b.submit_clip(session)?;
        }
        Ok(())
    }

    pub(crate) fn unspoken(&mut self) {
        if let Some(b) = &mut self.binding {
            b.end_hold(Instant::now());
        }
    }
}

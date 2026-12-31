//! Keep file-specific scheduling, source checks, and transport pressure here.
//! The session remains the only owner of dialogue order and model admission.
use super::*;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

// A returned question is ordered by its press, even if another field
// fails to decode. Check the press at cancellation or dispatch.
enum Question {
    At(u64),
    Press(u64),
}

pub(super) struct Pending {
    pub seq: u64,
    since: Instant,
    bytes: usize,
    question: Option<Question>,
    // A cancellation can settle an operation behind a blocked prefix.
    action: Result<Request, Value>,
}

impl Pending {
    // Preserve the input barrier in queue order. A press that was already
    // stale cannot invalidate an unrelated question.
    fn cancel(&mut self, cause: Interrupt, current: Option<u64>, at: Instant) -> bool {
        if let Some(Question::Press(n)) = self.question
            && (cause == Interrupt::Stop || matches!(self.action, Ok(Request::Reply { .. })))
        {
            self.question = (current == Some(n)).then_some(Question::At(n));
        }
        let result = match self.action {
            Ok(Request::Record {
                source: Some(_), ..
            }) if cause == Interrupt::Stop && self.question.is_some() => {
                refusal("stale_source", "source")
            }
            Ok(Request::Reply {
                background: true,
                timeout_ms,
                ..
            }) => Deadline::new(self.since, timeout_ms).cancellation(at),
            Ok(Request::Reply { .. } | Request::Press { .. }) => cancelled(),
            _ => return false,
        };
        self.action = Err(result);
        true
    }

    fn ready(&self, session: &Session) -> bool {
        match self.action {
            Ok(
                Request::Record { .. }
                | Request::Reply {
                    background: false, ..
                },
            ) => session.can_queue(self.bytes),
            _ => true,
        }
    }

    pub fn new(seq: u64, since: Instant, mut record: Value) -> Self {
        let bytes = protocol::ascii(&record).len();
        record.as_object_mut().unwrap().remove("seq");
        let user = match record["type"].as_str() {
            Some("reply") => record["response"].get("user_text").is_some(),
            Some("record") => {
                !record["user_text"].is_null() || Item::may_be_user_input(&record["item"])
            }
            _ => false,
        };
        let question = match record.get("source") {
            _ if !user => None,
            Some(n) => n.as_u64().map(Question::Press),
            None => Some(Question::At(seq)),
        };
        let action = if bytes > APP_BYTES {
            Err(refusal("input_too_long", "record"))
        } else if record.get("source").is_some_and(|source| !source.is_u64()) {
            Err(refusal("invalid_request", "source"))
        } else if record.get("after").is_some_and(|after| !after.is_string()) {
            Err(refusal("invalid_request", "after"))
        } else {
            serde_json::from_value(record).map_err(|_| refusal("invalid_request", "record"))
        };
        Self {
            seq,
            since,
            bytes: bytes.min(APP_BYTES),
            question,
            action,
        }
    }
}

#[derive(Clone, Copy)]
struct Deadline {
    since: Instant,
    limit: Duration,
}

impl Deadline {
    fn new(since: Instant, timeout_ms: Option<u64>) -> Self {
        Self {
            since,
            limit: timeout_ms.map_or(DEFAULT_TIMEOUT, Duration::from_millis),
        }
    }

    fn cancellation(self, at: Instant) -> Value {
        if self.expired(at) {
            refusal("timeout", "timeout_ms")
        } else {
            cancelled()
        }
    }

    fn expired(self, now: Instant) -> bool {
        now.duration_since(self.since) >= self.limit
    }
}

struct Background {
    seq: u64,
    response: Response,
    kind: Kind,
    deadline: Deadline,
    bytes: usize,
}

pub(super) enum Kind {
    Record,
    Clip { grant: String },
    Reply { private: bool, synchronous: bool },
}

pub(super) struct Flight {
    pub kind: Kind,
    pub cancelled_at: Option<Instant>,
    deadline: Option<Deadline>,
}

impl Flight {
    pub(super) fn expired(&self, now: Instant) -> bool {
        // A cancellation before the deadline stays a cancellation if the
        // transport only has room for its result later.
        self.deadline
            .is_some_and(|d| d.expired(self.cancelled_at.unwrap_or(now)))
    }
}

#[derive(Default)]
pub(super) struct Requests {
    pub active: HashMap<u64, Flight>,
    background: VecDeque<Background>,
    pub audio: HashMap<String, u64>,
    pub deferred: Option<events::Deferred>,
    pub reports: HashMap<String, (u64, Playback)>,
}

impl Requests {
    fn submit(
        &mut self,
        session: &Session,
        seq: u64,
        kind: Kind,
        command: Command,
        bytes: usize,
        deadline: Option<Deadline>,
    ) -> Result<()> {
        session.send_sized(Some(seq.to_string()), command, bytes)?;
        self.active.insert(
            seq,
            Flight {
                kind,
                cancelled_at: None,
                deadline,
            },
        );
        Ok(())
    }

    fn cancel(&mut self, session: &Session, seq: u64, at: Instant) -> Result<bool> {
        if let Some(flight) = self.active.get_mut(&seq)
            && flight.cancelled_at.is_none()
            && !matches!(flight.kind, Kind::Record)
        {
            flight.cancelled_at = Some(at);
            session.send(
                None,
                Command::Cancel {
                    target: Some(Target::Request(seq.to_string())),
                    stopped: Some(false),
                },
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    fn yield_background(&mut self, session: &Session) -> Result<()> {
        if let Some(id) = self.background_id() {
            self.cancel(session, id, Instant::now())?;
        }
        Ok(())
    }

    // Records and replies enter the session in file order. A clip keeps
    // its original press number even when it is submitted much later.
    fn first_line(&self) -> Option<u64> {
        let (&seq, flight) = self
            .active
            .iter()
            .filter(|(_, f)| f.cancelled_at.is_none() && !matches!(f.kind, Kind::Clip { .. }))
            .min_by_key(|(seq, _)| **seq)?;
        match flight.kind {
            Kind::Reply {
                synchronous: true, ..
            } => Some(seq),
            _ => None,
        }
    }

    fn background_id(&self) -> Option<u64> {
        self.active
            .iter()
            .find_map(|(&seq, f)| (f.deadline.is_some() && f.cancelled_at.is_none()).then_some(seq))
    }
}

fn cancelled() -> Value {
    json!({"type":"done","status":"cancelled","admitted":false})
}

impl Binding {
    pub(super) fn cancelled(&mut self, seq: u64, now: Instant) {
        self.queue(seq, cancelled(), now);
    }

    pub(super) fn submit_clip(&mut self, session: &Session) -> Result<()> {
        let Some((seq, pcm)) = self
            .voice
            .clip
            .take_if(|(_, samples)| session.can_queue(std::mem::size_of_val(samples.as_slice())))
        else {
            return Ok(());
        };
        let bytes = std::mem::size_of_val(pcm.as_slice());
        self.requests.submit(
            session,
            seq,
            Kind::Clip {
                grant: self.voice.grant.clone().unwrap(),
            },
            Command::Transcribe(pcm),
            bytes,
            None,
        )
    }

    /// Receipt transfers responsibility for the record, not admission or
    /// execution. Keep the unowned suffix for another pass at the same pub.
    fn receive_pending(&mut self) {
        let outstanding = self.requests.active.len()
            + self.requests.audio.len()
            + self.requests.reports.len()
            + self.voice.count();
        let slots = HOST_BYTES.saturating_sub(self.out.queued()) / protocol::failure_bytes();
        let mut bytes = 0;
        for pending in self.pending.iter().take(slots.saturating_sub(outstanding)) {
            bytes += pending.bytes;
            if bytes > APP_BYTES {
                break;
            }
            if pending.seq > self.through {
                self.through = pending.seq;
                self.dirty = true;
            }
        }
    }

    /// Targeted control may pass a blocked prefix. Its own result stays in
    /// sequence so it cannot acknowledge a gap or run twice on a retry.
    fn cancellations(&mut self, host: &mut impl Host, now: Instant) -> Result<()> {
        for index in 0..self.pending.len() {
            let Ok(Request::Cancel { request }) = self.pending[index].action else {
                continue;
            };
            let before = self.pending[index].seq;
            // Compare the control's receipt time, even if delivery was blocked.
            let at = self.pending[index].since;
            let accepted = if request <= self.cut || request >= before {
                false
            } else if let Some(previous) = request.checked_sub(self.pending[0].seq)
                && let Some(target) = self.pending.get_mut(previous as usize)
                && target.cancel(Interrupt::Cancel, self.voice.current(), at)
            {
                true
            } else if let Some(i) = self
                .requests
                .background
                .iter()
                .position(|job| job.seq == request)
            {
                let job = self.requests.background.remove(i).unwrap();
                self.queue(request, job.deadline.cancellation(at), now);
                true
            } else if self.cancel_press(request, now) {
                true
            } else {
                if self.requests.active.contains_key(&request) {
                    self.cut_playback(host, Some(request), false)?;
                }
                if self.caption.as_ref().is_some_and(|c| c.request == request) {
                    self.caption = None;
                    self.dirty = true;
                }
                self.requests.cancel(host.session(), request, at)?
            };
            self.pending[index].action = Err(if accepted {
                json!({"type":"done","status":"completed","admitted":true})
            } else {
                refusal("request_not_found", "request")
            });
        }
        Ok(())
    }

    fn poll(&mut self, host: &mut impl Host, held: bool) -> Result<()> {
        // Bound a turn of the event loop so a synchronous stream cannot starve input.
        let until = Instant::now() + Duration::from_millis(5);
        let room = self.out.queued() < HOST_BYTES;
        let mut finish = None;
        loop {
            let blocked = self.requests.deferred.as_ref().is_some_and(|chunk| {
                held || host.full() || chunk.pcm.len() > crate::playback::AHEAD
            });
            let event = if room && blocked {
                host.session().poll_queued()
            } else {
                host.session().poll(room)
            }?;
            let Some(event) = event else {
                break;
            };
            self.event(host, event, Instant::now(), held)?;
            if let Some(seq) = finish {
                if !self.requests.active.contains_key(&seq) {
                    break;
                }
            } else if self.out.queued() >= HOST_BYTES || Instant::now() >= until {
                // A supplied line can leave enough text in the session to
                // crowd out Stop's playback correction. Finish at most one.
                finish = self.requests.first_line();
                if finish.is_none() {
                    break;
                }
            }
        }
        Ok(())
    }

    pub(super) fn tick(
        &mut self,
        host: &mut impl Host,
        held: bool,
        folder: &Path,
        origin: &MailboxKind,
    ) -> Result<()> {
        let now = Instant::now();
        // The native capture can close one tick after its grant is withdrawn.
        let held = held || self.voice.held.is_some();
        // Expire unmatched reports and revoked grants before deciding which
        // question Stop is cancelling.
        self.refresh_key(now)?;
        if std::mem::take(&mut self.stop) {
            let source = self.voice.current();
            self.cancel_presses(self.cut, now);
            self.interrupt(host, Interrupt::Stop, self.heard)?;
            for pending in self.pending.iter_mut().take_while(|p| p.seq <= self.cut) {
                pending.cancel(Interrupt::Stop, source, self.heard);
            }
        }
        self.cancellations(host, now)?;
        self.submit_clip(host.session())?;
        if self.voice.held.is_none() && self.voice.clip.is_none() {
            host.session().discard_clip_preview();
        }
        let reports = host.check()?;
        self.playback(host, reports, false)?;
        self.expire(host.session(), Instant::now())?;
        // Read updated settings before interpreting the first operation. Once
        // ready, upstream work always sees revocation before the next delta.
        if self.ready.is_none() {
            self.poll(host, held)?;
        }
        // An already ready game may explicitly ask while paused. A pause
        // withdraws the recording grant and prevents automatic promotion.
        let active = self.ready.is_some() && now.duration_since(self.heard) < STALE;
        if active {
            // Account for playback corrections before granting outbox space
            // to new work. Leave worker results pending until after input.
            while !self.requests.reports.is_empty()
                && self.out.queued() < HOST_BYTES
                && let Some(event) = host.session().poll_queued()?
            {
                self.event(host, event, Instant::now(), held)?;
            }
            self.receive_pending();
            while self.pending.front().is_some_and(|p| {
                // A background count is the only job in its slot. A
                // validated foreground request frees it before submission.
                p.seq <= self.through
                    && (p.ready(host.session()) || self.requests.background_id().is_some())
            }) && self.out.queued() < HOST_BYTES
            {
                let pending = self.pending.pop_front().unwrap();
                if let Ok(Request::Report(report)) = pending.action {
                    let result = if report
                        .save(self.setup.as_ref().unwrap(), folder, origin)
                        .is_ok()
                    {
                        json!({"type":"done","admitted":true,"status":"completed"})
                    } else {
                        json!({"type":"done","admitted":true,"status":"failed","code":"report_failed","field":"report"})
                    };
                    self.queue(pending.seq, result, now);
                } else {
                    self.request(host, pending, now)?;
                }
                if !self.requests.active.is_empty() {
                    self.poll(host, held)?;
                }
                if host.full() || now.elapsed() >= Duration::from_millis(5) {
                    break;
                }
            }
        }
        self.poll(host, held)?;
        if !held && self.requests.audio.len() == 1 && !host.full() {
            self.flush_audio(host)?;
        }
        if self.playing != host.playing() {
            self.playing = host.playing();
            self.dirty = true;
        }
        if active
            && !held
            && self.voice.clip.is_none()
            && self.pending.is_empty()
            && self.out.queued() < HOST_BYTES
            && self.requests.active.is_empty()
            && let Some(job) = self.requests.background.pop_front()
        {
            let now = Instant::now();
            if job.deadline.expired(now) {
                self.queue(job.seq, refusal("timeout", "timeout_ms"), now);
                return Ok(());
            }
            self.requests.submit(
                host.session(),
                job.seq,
                job.kind,
                Command::Reply(job.response),
                job.bytes,
                Some(job.deadline),
            )?;
            self.poll(host, held)?;
        }
        Ok(())
    }

    fn expire(&mut self, session: &Session, now: Instant) -> Result<()> {
        let mut i = 0;
        while i < self.requests.background.len() {
            if self.requests.background[i].deadline.expired(now) {
                let seq = self.requests.background.remove(i).unwrap().seq;
                self.queue(seq, refusal("timeout", "timeout_ms"), now);
            } else {
                i += 1;
            }
        }
        if let Some(seq) = self.requests.background_id()
            && self.requests.active[&seq].expired(now)
        {
            self.requests.cancel(session, seq, now)?;
        }
        Ok(())
    }

    pub(super) fn new_input(
        &mut self,
        host: &mut impl Host,
        seq: u64,
        cause: Interrupt,
        now: Instant,
    ) -> Result<()> {
        self.cancel_presses(seq - 1, now);
        if self.setup.as_ref().unwrap().interrupt_response {
            return self.interrupt(host, cause, now);
        }
        // A fresh question retires an older capture even when replies queue.
        if self
            .requests
            .active
            .get(&self.foreground)
            .is_some_and(|f| matches!(f.kind, Kind::Clip { .. }))
        {
            self.requests.cancel(host.session(), self.foreground, now)?;
        }
        self.requests.yield_background(host.session())
    }

    /// Silence devices first and send final absolute positions before cancelling.
    /// Only a deliberate stop can mark an actual spoken request as stopped.
    pub(super) fn interrupt(
        &mut self,
        host: &mut impl Host,
        cause: Interrupt,
        now: Instant,
    ) -> Result<()> {
        let stopped = cause == Interrupt::Stop;
        self.cut_playback(host, None, stopped)?;
        self.caption = None;
        self.dirty = true;
        for flight in self.requests.active.values_mut() {
            if !matches!(flight.kind, Kind::Record) {
                flight.cancelled_at.get_or_insert(now);
            }
        }
        if stopped {
            while let Some(job) = self.requests.background.pop_front() {
                self.queue(job.seq, job.deadline.cancellation(now), now);
            }
        }
        host.session().interrupt(cause)
    }

    fn valid_source(&self, source: Option<u64>) -> bool {
        source.is_none_or(|n| n > self.cut && self.voice.current() == Some(n))
    }

    fn request(&mut self, host: &mut impl Host, pending: Pending, now: Instant) -> Result<()> {
        let Pending {
            seq,
            since,
            action,
            bytes,
            question,
        } = pending;
        let user = match question {
            Some(Question::At(n)) => n > self.voice.last_user,
            Some(Question::Press(n)) => self.valid_source(Some(n)),
            None => false,
        };
        let reject = |this: &mut Self, error| {
            if user {
                host.session().reject_user_input();
            }
            this.queue(seq, error, now);
            Ok(())
        };
        let request = match action {
            Ok(request) => request,
            Err(error) => return reject(self, error),
        };
        match request {
            Request::Press { key, grant, up, at } => {
                if now.duration_since(since) > desktop::key::LIFETIME {
                    self.queue(seq, refusal("expired_press", "at"), now);
                } else {
                    self.press(seq, key, &grant, up, at, now);
                }
            }
            Request::Record {
                user_text,
                item,
                source,
                after,
            } => {
                if !self.valid_source(source) {
                    self.queue(seq, refusal("stale_source", "source"), now);
                    return Ok(());
                }
                let item = match (user_text, item) {
                    (Some(text), None) => Item::user_text(text),
                    (None, Some(item)) => Item::try_from(item),
                    _ => Err("item"),
                };
                let item = match item {
                    Ok(item) => item,
                    Err(field) => {
                        return reject(self, refusal("invalid_request", field));
                    }
                };
                if let Err(error) = host.session().validate_record(&item, after.as_deref()) {
                    return reject(self, refusal(error.code, error.field));
                }
                self.submitted(seq, item.is_user(), source);
                self.requests.yield_background(host.session())?;
                self.requests.submit(
                    host.session(),
                    seq,
                    Kind::Record,
                    Command::Record { item, after },
                    bytes,
                    None,
                )?;
            }
            Request::Reply {
                response,
                source,
                background,
                timeout_ms,
            } => {
                if !self.valid_source(source) {
                    self.queue(seq, refusal("stale_source", "source"), now);
                    return Ok(());
                }
                let supplied = response.get("say").is_some();
                let response = match protocol::reply(response, source, background, timeout_ms) {
                    Ok(response) => response,
                    Err(field) => {
                        return reject(self, refusal("invalid_request", field));
                    }
                };
                // A malformed or unsupported request cannot cut a valid reply,
                // consume a press, or displace an unrelated background job.
                let silent = match host.session().validate_response(&response) {
                    Ok(Some(rate)) if rate != crate::playback::RATE => {
                        return reject(
                            self,
                            refusal("unsupported_setting", "audio.output.format.rate"),
                        );
                    }
                    Ok(rate) => rate.is_none(),
                    Err(error) => {
                        return reject(
                            self,
                            protocol::rejection(error.code, error.field, error.range),
                        );
                    }
                };
                let private = silent && response.is_isolated();
                let kind = Kind::Reply {
                    private,
                    synchronous: silent && supplied,
                };
                if background {
                    if !private {
                        return reject(self, refusal("invalid_request", "background"));
                    }
                    let deadline = Deadline::new(since, timeout_ms);
                    if deadline.expired(Instant::now()) {
                        self.queue(seq, refusal("timeout", "timeout_ms"), now);
                    } else if self.requests.background.len()
                        >= HOST_BYTES / protocol::failure_bytes()
                        || bytes
                            + self
                                .requests
                                .background
                                .iter()
                                .map(|job| job.bytes)
                                .sum::<usize>()
                            > APP_BYTES
                    {
                        // A full idle queue cannot block the player behind an
                        // unacknowledged background request in the same file.
                        return reject(self, refusal("busy", "background"));
                    } else {
                        self.requests.background.push_back(Background {
                            seq,
                            response,
                            kind,
                            deadline,
                            bytes,
                        });
                    }
                    return Ok(());
                }
                self.submitted(seq, user, source);
                #[cfg(any(windows, all(test, target_os = "linux")))]
                if source.is_some() {
                    crate::windows::log::answering(seq);
                }
                if response.starts_turn() {
                    self.new_input(host, seq, Interrupt::Cancel, Instant::now())?;
                    self.foreground = seq;
                } else {
                    self.requests.yield_background(host.session())?;
                }
                self.requests.submit(
                    host.session(),
                    seq,
                    kind,
                    Command::Reply(response),
                    bytes,
                    None,
                )?;
            }
            Request::Cancel { .. } | Request::Report(_) => unreachable!(),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_released_clip_keeps_its_press_number_but_joins_after_the_line() {
        let mut requests = Requests::default();
        let flight = |kind| Flight {
            kind,
            cancelled_at: None,
            deadline: None,
        };
        let line = Kind::Reply {
            private: true,
            synchronous: true,
        };
        let clip = Kind::Clip { grant: "g".into() };
        requests.active.insert(2, flight(Kind::Record));
        requests.active.insert(3, flight(line));
        requests.active.insert(4, flight(Kind::Record));
        requests.active.insert(1, flight(clip));
        assert_eq!(requests.first_line(), None);
        requests.active.remove(&2);
        assert_eq!(requests.first_line(), Some(3));
        requests.active.remove(&3);
        assert_eq!(requests.first_line(), None);
    }
}

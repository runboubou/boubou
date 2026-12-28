//! Keep file-specific scheduling, source checks, and transport pressure here.
//! The session remains the only owner of dialogue order and model admission.
use super::*;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Pending {
    pub seq: u64,
    since: Instant,
    bytes: usize,
    user: bool,
    // A cancellation can settle an operation behind a blocked prefix.
    action: Result<Request, Value>,
}

impl Pending {
    fn ready(&self, session: &Session, cut: u64) -> bool {
        match self.action {
            Ok(Request::Record { .. }) => session.can_queue(self.bytes),
            Ok(Request::Reply {
                background: false, ..
            }) if self.seq > cut => session.can_queue(self.bytes),
            _ => true,
        }
    }

    pub fn new(seq: u64, since: Instant, mut record: Value) -> Self {
        let bytes = protocol::ascii(&record).len();
        record.as_object_mut().unwrap().remove("seq");
        let user = match record["type"].as_str() {
            Some("reply") => record["response"].get("user_text").is_some(),
            Some("record") => {
                record.get("user_text").is_some() || Item::may_be_user_input(&record["item"])
            }
            _ => false,
        };
        let sourced = record.get("source").is_some();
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
            user: user && (!sourced || action.is_ok()),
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
    fn expired(self, now: Instant) -> bool {
        now.duration_since(self.since) >= self.limit
    }
}

struct Background {
    seq: u64,
    response: Response,
    deadline: Deadline,
    bytes: usize,
}

pub(super) enum Kind {
    Record,
    Clip { grant: String },
    Reply { private: bool },
}

pub(super) struct Flight {
    pub kind: Kind,
    pub cancelled: bool,
    deadline: Option<Deadline>,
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
                cancelled: false,
                deadline,
            },
        );
        Ok(())
    }

    fn cancel(&mut self, session: &Session, seq: u64) -> Result<bool> {
        if let Some(flight) = self.active.get_mut(&seq)
            && !flight.cancelled
            && !matches!(flight.kind, Kind::Record)
        {
            flight.cancelled = true;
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
            self.cancel(session, id)?;
        }
        Ok(())
    }

    fn background_id(&self) -> Option<u64> {
        self.active
            .iter()
            .find_map(|(&seq, f)| (f.deadline.is_some() && !f.cancelled).then_some(seq))
    }
}

impl Binding {
    pub(super) fn cancelled(&mut self, seq: u64, now: Instant) {
        self.queue(
            seq,
            json!({"type":"done","status":"cancelled","admitted":false}),
            now,
        );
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
            let accepted = if request <= self.cut || request >= before {
                false
            } else if let Some(previous) = request.checked_sub(self.pending[0].seq)
                && let Some(target) = self.pending.get(previous as usize)
                && matches!(
                    target.action,
                    Ok(Request::Reply { .. } | Request::Press { .. })
                )
            {
                let user = target.user
                    && matches!(&target.action,
                    Ok(Request::Reply { source, .. }) if self.valid_source(*source));
                let target = &mut self.pending[previous as usize];
                target.user = user;
                target.action = Err(json!({"type":"done","status":"cancelled","admitted":false}));
                true
            } else if let Some(at) = self
                .requests
                .background
                .iter()
                .position(|job| job.seq == request)
            {
                self.requests.background.remove(at);
                self.cancelled(request, now);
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
                self.requests.cancel(host.session(), request)?
            };
            self.pending[index].action = Err(if accepted {
                json!({"type":"done","status":"completed","admitted":true})
            } else {
                refusal("request_not_found", "request")
            });
        }
        Ok(())
    }

    fn poll(&mut self, host: &mut impl Host) -> Result<()> {
        // Bound a turn of the event loop so a synchronous stream cannot starve input.
        let until = Instant::now() + Duration::from_millis(5);
        loop {
            let room = self.out.queued() < HOST_BYTES;
            let blocked = self
                .requests
                .deferred
                .as_ref()
                .is_some_and(|chunk| host.full() || chunk.pcm.len() > crate::playback::AHEAD);
            let event = if room && blocked {
                host.session().poll_queued()
            } else {
                host.session().poll(room)
            }?;
            let Some(event) = event else {
                break;
            };
            self.event(host, event, Instant::now())?;
            if Instant::now() >= until {
                break;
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
        if std::mem::take(&mut self.stop) {
            self.cancel_presses(self.cut, now);
            self.interrupt(host, true, now)?;
        }
        self.refresh_key(now)?;
        self.cancellations(host, now)?;
        self.submit_clip(host.session())?;
        self.expire(host.session(), now)?;
        let reports = host.check()?;
        self.playback(host, reports, false)?;
        // Read updated settings before interpreting the first operation. Once
        // ready, upstream work always sees revocation before the next delta.
        if self.ready.is_none() {
            self.poll(host)?;
        }
        // An already ready game may explicitly ask while paused. A pause
        // withdraws the recording grant and prevents automatic promotion.
        let active = self.ready.is_some() && now.duration_since(self.heard) < STALE;
        if active {
            self.receive_pending();
            while self.pending.front().is_some_and(|p| {
                // A background count is the only job in its slot. A
                // validated foreground request frees it before submission.
                p.seq <= self.through
                    && (p.ready(host.session(), self.cut)
                        || self.requests.background_id().is_some())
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
                    self.poll(host)?;
                }
                if host.full() || now.elapsed() >= Duration::from_millis(5) {
                    break;
                }
            }
        }
        self.poll(host)?;
        if self.requests.audio.len() == 1 && !host.full() {
            self.flush_audio(host)?;
        }
        if self.playing != host.playing() {
            self.playing = host.playing();
            self.dirty = true;
        }
        if active
            && !held
            && self.voice.held.is_none()
            && self.voice.clip.is_none()
            && self.requests.active.is_empty()
            && let Some(job) = self.requests.background.pop_front()
        {
            self.requests.submit(
                host.session(),
                job.seq,
                Kind::Reply { private: true },
                Command::Reply(job.response),
                job.bytes,
                Some(job.deadline),
            )?;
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
            && self.requests.active[&seq].deadline.unwrap().expired(now)
        {
            self.requests.cancel(session, seq)?;
        }
        Ok(())
    }

    /// Silence devices first and send final absolute positions before cancelling.
    /// Only a deliberate stop can mark an actual spoken request as stopped.
    pub(super) fn interrupt(
        &mut self,
        host: &mut impl Host,
        stopped: bool,
        now: Instant,
    ) -> Result<()> {
        self.cut_playback(host, None, stopped)?;
        self.caption = None;
        self.dirty = true;
        for flight in self.requests.active.values_mut() {
            if !matches!(flight.kind, Kind::Record) {
                flight.cancelled = true;
            }
        }
        if stopped {
            while let Some(job) = self.requests.background.pop_front() {
                self.cancelled(job.seq, now);
            }
        }
        host.session().send(
            None,
            Command::Cancel {
                target: None,
                stopped: Some(stopped),
            },
        )
    }

    fn valid_source(&self, source: Option<u64>) -> bool {
        source.is_none_or(|n| {
            n > self.cut
                && self.voice.current(n)
                && !self
                    .requests
                    .active
                    .iter()
                    .any(|(&seq, f)| seq > n && matches!(f.kind, Kind::Record))
        })
    }

    fn request(&mut self, host: &mut impl Host, pending: Pending, now: Instant) -> Result<()> {
        let Pending {
            seq,
            since,
            action,
            bytes,
            user,
        } = pending;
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
        if seq <= self.cut && matches!(request, Request::Press { .. } | Request::Reply { .. }) {
            self.cancelled(seq, now);
            return Ok(());
        }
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
                let raw = match (user_text, item) {
                    (Some(text), None) => {
                        json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]})
                    }
                    (None, Some(item)) => item,
                    _ => {
                        return reject(self, refusal("invalid_request", "item"));
                    }
                };
                let item = match Item::try_from(raw) {
                    Ok(item) => item,
                    Err(field) => {
                        return reject(self, refusal("invalid_request", field));
                    }
                };
                if self.setup.as_ref().unwrap().models.llm.is_none() {
                    return reject(self, refusal("invalid_request", "llm"));
                }
                if after
                    .as_deref()
                    .is_some_and(|p| p != host.session().position())
                {
                    return reject(self, refusal("stale_position", "after"));
                }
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
                let isolated = response["conversation"] == "none";
                let unguarded = user && response.get("after").is_none();
                if background
                    && (!isolated
                        || source.is_some()
                        || response
                            .get("tools")
                            .is_some_and(|v| v.as_array().is_none_or(|t| !t.is_empty()))
                        || response
                            .get("tool_choice")
                            .is_some_and(|choice| choice != "none" && choice != "auto")
                        || response
                            .get("output_modalities")
                            .is_some_and(|m| *m != json!(["text"])))
                {
                    return reject(self, refusal("invalid_request", "background"));
                }
                if timeout_ms.is_some_and(|ms| !background || !(1..=MAX).contains(&ms)) {
                    return reject(self, refusal("invalid_request", "timeout_ms"));
                }
                let response = match Response::try_from(response) {
                    Ok(response) => response,
                    Err(field) => {
                        return reject(self, refusal("invalid_request", field));
                    }
                };
                // A malformed or unsupported request cannot cut a valid reply,
                // consume a press, or displace an unrelated background job.
                let private = match host.session().validate_response(&response) {
                    Ok(Some(rate)) if rate != crate::playback::RATE => {
                        return reject(
                            self,
                            refusal("unsupported_setting", "audio.output.format.rate"),
                        );
                    }
                    Ok(rate) => isolated && rate.is_none(),
                    Err(error) => {
                        return reject(
                            self,
                            protocol::rejection(error.code, error.field, error.range),
                        );
                    }
                };
                if background {
                    if !private {
                        return reject(self, refusal("invalid_request", "background"));
                    }
                    let limit = timeout_ms.map_or(DEFAULT_TIMEOUT, Duration::from_millis);
                    let deadline = Deadline { since, limit };
                    if deadline.expired(now) {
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
                            deadline,
                            bytes,
                        });
                    }
                    return Ok(());
                }
                if self.voice.held.is_some() && !unguarded && !private {
                    return reject(self, refusal("busy", "response"));
                }
                if source.is_some() || user {
                    self.voice.source = None;
                }
                if unguarded {
                    self.cancel_presses(seq - 1, now);
                    // An idle question can still fail its token count. Only
                    // interrupt when there is actual work to supersede.
                    if !self.requests.audio.is_empty()
                        || self
                            .requests
                            .active
                            .values()
                            .any(|f| !matches!(f.kind, Kind::Record))
                    {
                        self.interrupt(host, false, now)?;
                    }
                    self.foreground = seq;
                } else {
                    self.requests.yield_background(host.session())?;
                }
                self.requests.submit(
                    host.session(),
                    seq,
                    Kind::Reply { private },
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

//! Map session events to replaceable captions, attached device audio, and
//! durable records. Only a terminal can carry a verified proposal batch.
use super::*;
use requests::Kind;

/// Native queues clear as a unit. While older items drain, hold only the
/// unfinished reply here so targeted cancellation can leave those items alone.
pub(super) struct Deferred {
    item: String,
    rate: u32,
    first: bool,
    pub pcm: Vec<i16>,
}

impl Binding {
    /// A gap between chunks does not release the speaker. A deferred first
    /// chunk is the only tracked item that has never reached the device.
    pub(super) fn has_device_audio(&self) -> bool {
        let waiting = self.requests.deferred.as_ref().is_some_and(|d| d.first);
        self.requests.audio.len() > usize::from(waiting)
    }

    pub(super) fn flush_audio(&mut self, host: &mut impl Host) -> Result<()> {
        if let Some(chunk) = self.requests.deferred.take() {
            host.play(&chunk.item, chunk.pcm, chunk.rate)?;
        }
        Ok(())
    }

    pub(super) fn cut_playback(
        &mut self,
        host: &mut impl Host,
        target: Option<u64>,
        stopped: bool,
    ) -> Result<()> {
        let audio = &self.requests.audio;
        let mut reports =
            if !audio.is_empty() && target.is_none_or(|n| audio.values().all(|&seq| seq == n)) {
                host.silence()?
            } else {
                Vec::new()
            };
        if let Some(chunk) = self
            .requests
            .deferred
            .take_if(|d| target.is_none() || target == audio.get(&d.item).copied())
            && !reports.iter().any(|r| r.item == chunk.item)
        {
            reports.push(Playback {
                item: chunk.item,
                samples: 0,
                rate: chunk.rate,
                status: DeliveryStatus::Interrupted,
            });
        }
        self.playback(host, reports, stopped)
    }

    pub(super) fn playback(
        &mut self,
        host: &mut impl Host,
        reports: Vec<Playback>,
        stopped: bool,
    ) -> Result<()> {
        for report in reports {
            let Some(request) = self.requests.audio.remove(&report.item) else {
                continue;
            };
            if report.samples > 0 {
                self.voice.last_sound = Some(Instant::now());
            }
            self.playback = match report.status {
                DeliveryStatus::Failed | DeliveryStatus::TextOnly => "unavailable",
                DeliveryStatus::Completed | DeliveryStatus::Interrupted => "available",
            };
            self.dirty = true;
            let heard = if report.status == DeliveryStatus::TextOnly {
                if self.requests.active.contains_key(&request) {
                    self.requests.deferred.take_if(|d| d.item == report.item);
                    host.finish(&report.item)?;
                }
                Heard::TextOnly
            } else {
                Heard::Samples(report.samples)
            };
            let item_id = report.item.clone();
            // A correction can be refused while its original reply is still
            // active. Give it its own identity so the two cannot settle each other.
            let receipt = format!("playback/{item_id}");
            self.requests
                .reports
                .insert(receipt.clone(), (request, report));
            host.session().send(
                Some(receipt),
                Command::Playback {
                    item_id,
                    heard,
                    stopped: Some(stopped),
                },
            )?;
        }
        Ok(())
    }

    fn position(&mut self, position: &str) {
        if self.position.as_deref() != Some(position) {
            self.position = Some(position.to_owned());
            self.dirty = true;
        }
    }

    pub(super) fn event(
        &mut self,
        host: &mut impl Host,
        event: Event,
        now: Instant,
        held: bool,
    ) -> Result<()> {
        if let Some((seq, report)) = event
            .request
            .as_ref()
            .and_then(|id| self.requests.reports.remove(id))
        {
            let mut value = json!({"type":"playback","item_id":report.item,"status":report.status,
                "samples":report.samples,"rate":report.rate});
            match event.kind {
                Output::Truncated {
                    item_id,
                    position,
                    text,
                    ..
                } => {
                    debug_assert_eq!(item_id, report.item);
                    if let Some(position) = &position {
                        self.position(position);
                    }
                    value["position"] = position.into();
                    value["text"] = text.into();
                }
                Output::Refused { code, field, .. } => {
                    value["code"] = code.into();
                    value["field"] = field.into();
                }
                _ => anyhow::bail!("unexpected playback response"),
            }
            self.queue(seq, value, now);
            return Ok(());
        }
        let request = event.request.and_then(|id| id.parse::<u64>().ok());
        let kind = match event.kind {
            Output::Opened(_) => return Ok(()),
            Output::Updated(description) => {
                self.position(&description.position);
                if description.models.tts.is_some() {
                    self.playback = "idle";
                }
                // Only the original selection excludes the implicit detector.
                let mut session = self.setup.as_ref().unwrap().models.fields();
                description.write_parameters(&mut session);
                self.ready = Some(session);
                if let Some(operation) = &self.operation {
                    operation.set_phase(Phase::Idle);
                }
                if !self.out.configure(&self.load, &self.host, self.state()) {
                    self.ready = None;
                    self.setup = Err(json!({"code":"invalid_request","field":"config"}));
                    self.connection = Connection::Idle;
                }
                self.dirty = true;
                return Ok(());
            }
            Output::Position(position) => {
                self.position(&position);
                return Ok(());
            }
            other => other,
        };
        let Some(seq) = request else {
            if let Output::Refused { code, field, .. } = kind
                && self.ready.is_none()
            {
                self.connection = Connection::Idle;
                self.voice = Voice::default();
                // The workers opened, but the initial settings did not apply.
                // Only a deliberate retry can start another session.
                match code {
                    "missing_files" => self.halted = Some(Waiting::MissingFiles),
                    "busy" | "insufficient_capacity" | "inference_failed" => {
                        if code == "insufficient_capacity" {
                            self.check_capacity();
                        }
                        if self.setup.is_ok() {
                            self.halted = Some(Waiting::Failed);
                        }
                    }
                    _ => self.setup = Err(json!({"code":code,"field":field})),
                }
                self.dirty = true;
            }
            return Ok(());
        };
        match kind {
            Output::Refused { code, field, range } => {
                let Some(flight) = self.requests.active.remove(&seq) else {
                    return Ok(());
                };
                if flight.expired(now) {
                    self.queue(seq, refusal("timeout", "timeout_ms"), now);
                } else if flight.cancelled_at.is_some() {
                    self.cancelled(seq, now);
                } else {
                    self.queue(seq, protocol::rejection(code, &field, range), now);
                }
            }
            Output::Transcript { text, language, .. } => {
                let Some(flight) = self.requests.active.remove(&seq) else {
                    return Ok(());
                };
                if flight.cancelled_at.is_some() || seq <= self.cut {
                    self.cancelled(seq, now);
                } else {
                    if let Kind::Clip { grant } = flight.kind
                        && Some(grant) == self.voice.grant
                        && seq > self.voice.last_user
                    {
                        self.voice.source = Some((seq, now));
                    }
                    self.deliver(
                        seq,
                        json!({"type":"transcript","text":text,"language":language,"position":self.position}),
                        now,
                    );
                }
            }
            Output::TranscriptionFailed { code, .. } => {
                if self.requests.active.remove(&seq).is_some() {
                    self.queue(seq,json!({"type":"done","status":"failed","admitted":true,"code":code,"field":"audio"}),now);
                }
            }
            Output::Recorded { item, position } => {
                self.position(&position);
                let explicit = self
                    .requests
                    .active
                    .get(&seq)
                    .is_some_and(|f| matches!(f.kind, Kind::Record));
                if explicit {
                    self.requests.active.remove(&seq);
                }
                self.queue(seq,json!({"type":if explicit { "recorded" } else {"input"},"item_id":item.id,"position":position}),now);
            }
            Output::Delta { text, .. } => {
                if self.requests.active.get(&seq).is_some_and(|f| {
                    f.cancelled_at.is_none() && matches!(f.kind, Kind::Reply { private: false })
                }) {
                    if self.caption.as_ref().is_some_and(|c| c.request != seq) {
                        self.caption = None;
                    }
                    self.caption
                        .get_or_insert_with(|| protocol::Caption::new(seq))
                        .append(&text);
                    self.caption_changed = true;
                    self.delivering = true;
                }
            }
            Output::Audio {
                item_id, rate, pcm, ..
            } => {
                if self
                    .requests
                    .active
                    .get(&seq)
                    .is_some_and(|f| f.cancelled_at.is_none())
                {
                    let first = self.requests.audio.insert(item_id.clone(), seq).is_none();
                    if let Some(chunk) = &mut self.requests.deferred {
                        debug_assert_eq!(chunk.item, item_id);
                        debug_assert_eq!(chunk.rate, rate);
                        chunk.pcm.extend(pcm);
                    } else if held || host.full() || self.requests.audio.len() > 1 {
                        self.requests.deferred = Some(Deferred {
                            item: item_id.clone(),
                            rate,
                            first,
                            pcm,
                        });
                    } else {
                        host.play(&item_id, pcm, rate)?;
                    }
                    if first {
                        host.session().send(
                            None,
                            Command::Playback {
                                item_id,
                                heard: Heard::Queued,
                                stopped: None,
                            },
                        )?;
                        if self.requests.deferred.is_none() {
                            let reports = host.check()?;
                            self.playback(host, reports, false)?;
                        }
                    }
                }
            }
            Output::Done {
                status,
                item_id,
                text,
                calls,
                position,
                ..
            } => {
                let Some(flight) = self.requests.active.remove(&seq) else {
                    return Ok(());
                };
                // Validating a complete proposal batch can cross its deadline.
                if flight.expired(now) {
                    self.queue(
                        seq,
                        json!({"type":"done","admitted":true,"status":"failed",
                        "code":"timeout","field":"timeout_ms"}),
                        now,
                    );
                    return Ok(());
                }
                if self.caption.as_ref().is_some_and(|c| c.request == seq) {
                    self.caption = None;
                }
                if let Some(item) = &item_id
                    && self.requests.audio.contains_key(item)
                {
                    if matches!(status, Status::Cancelled) {
                        self.cut_playback(host, Some(seq), false)?;
                    } else {
                        self.flush_audio(host)?;
                        host.finish(item)?;
                    }
                }
                if let Some(position) = &position {
                    self.position(position);
                }
                let mut result = json!({"type":"done","admitted":true,"position":position,"item_id":item_id,"text":text});
                if status == Status::Completed || !calls.is_empty() {
                    result["calls"] = json!(calls);
                }
                result["status"] = match status {
                    Status::Completed => "completed",
                    Status::Cancelled => "cancelled",
                    Status::Incomplete => "incomplete",
                    Status::Failed(code) | Status::SpeechFailed(code) => {
                        result["code"] = code.into();
                        result["field"] = if matches!(status, Status::SpeechFailed(_)) {
                            "tts"
                        } else {
                            "response"
                        }
                        .into();
                        "failed"
                    }
                }
                .into();
                self.deliver(seq, result, now);
            }
            // File sessions never enable automatic detection or make individual
            // history retrieval and deletion requests.
            _ => {}
        }
        Ok(())
    }
}

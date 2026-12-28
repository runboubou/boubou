//! Map session events to replaceable captions, attached device audio, and
//! durable records. The only actionable call batch is a completed terminal.
use super::*;
use requests::Kind;

/// Native queues clear as a unit. While older items drain, hold only the
/// unfinished reply here so targeted cancellation can leave those items alone.
pub(super) struct Deferred {
    item: String,
    rate: u32,
    pub pcm: Vec<i16>,
}

impl Binding {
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

    pub(super) fn event(&mut self, host: &mut impl Host, event: Event, now: Instant) -> Result<()> {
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
                let mut session = serde_json::to_value(description)?;
                let fields = session.as_object_mut().unwrap();
                for key in [
                    "instructions",
                    "tools",
                    "tool_choice",
                    "id",
                    "type",
                    "position",
                    "vad",
                    "vad_backend",
                ] {
                    fields.remove(key);
                }
                self.ready = Some(session);
                self.out.configure(&self.load, &self.host, self.state());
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
                self.setup = Err(json!({"code":code,"field":field}));
                self.activated = false;
                self.dirty = true;
            }
            return Ok(());
        };
        match kind {
            Output::Refused { code, field, range } => {
                let Some(flight) = self.requests.active.remove(&seq) else {
                    return Ok(());
                };
                if flight.cancelled {
                    self.cancelled(seq, now);
                } else {
                    self.queue(seq, protocol::rejection(code, &field, range), now);
                }
            }
            Output::Transcript { text, .. } => {
                let Some(flight) = self.requests.active.remove(&seq) else {
                    return Ok(());
                };
                if flight.cancelled || seq <= self.cut {
                    self.cancelled(seq, now);
                } else {
                    if let Kind::Clip { grant } = flight.kind
                        && Some(grant) == self.voice.grant
                    {
                        self.voice.source = Some((seq, now));
                    }
                    self.queue(
                        seq,
                        json!({"type":"transcript","text":text,"position":self.position}),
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
                    if self.voice.source.is_some_and(|(press, _)| press < seq) {
                        self.voice.source = None;
                    }
                }
                self.queue(seq,json!({"type":if explicit { "recorded" } else {"input"},"item_id":item.id,"position":position}),now);
            }
            Output::Delta { text, .. } => {
                if self.requests.active.get(&seq).is_some_and(|f| {
                    !f.cancelled && matches!(f.kind, Kind::Reply { private: false })
                }) {
                    if self.caption.as_ref().is_some_and(|c| c.request != seq) {
                        self.caption = None;
                    }
                    self.caption
                        .get_or_insert_with(|| protocol::Caption::new(seq))
                        .append(&text);
                    self.caption_changed = true;
                }
            }
            Output::Audio {
                item_id, rate, pcm, ..
            } => {
                if self.voice.held.is_none()
                    && self.requests.active.get(&seq).is_some_and(|f| !f.cancelled)
                {
                    let first = self.requests.audio.insert(item_id.clone(), seq).is_none();
                    if let Some(chunk) = &mut self.requests.deferred {
                        debug_assert_eq!(chunk.item, item_id);
                        debug_assert_eq!(chunk.rate, rate);
                        chunk.pcm.extend(pcm);
                    } else if host.full() || self.requests.audio.len() > 1 {
                        self.requests.deferred = Some(Deferred {
                            item: item_id.clone(),
                            rate,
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
                if self.requests.active.remove(&seq).is_none() {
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
                result["status"] = match status {
                    Status::Completed => {
                        result["calls"] = json!(calls);
                        "completed"
                    }
                    Status::Cancelled => "cancelled",
                    Status::Incomplete => "incomplete",
                    Status::Failed(code) => {
                        result["code"] = code.into();
                        result["field"] = "response".into();
                        "failed"
                    }
                }
                .into();
                self.queue(seq, result, now);
            }
            // File sessions never enable automatic detection or make individual
            // history retrieval and deletion requests.
            _ => {}
        }
        Ok(())
    }
}

//! Keep the same boot, epoch and sequence numbers while the desktop loads its text profile.
use super::*;

impl Game {
    pub(crate) fn waiting(folder: PathBuf) -> Result<Self> {
        Self::new(
            vec![folder],
            Ready::Refuse(Refusal {
                code: Code::NotReady,
                fix: "Wait for BouBou to finish getting ready.".into(),
            }),
        )
    }

    pub(crate) fn reserved(&self) -> Option<&str> {
        let epoch = self.link.epoch.as_ref()?;
        (self.link.inherited.as_ref() != Some(&epoch.e)
            && epoch.game.is_some()
            && (epoch.talking || epoch.welcome.error.as_ref()?.code == Code::NotReady))
            .then_some(&epoch.e)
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

    pub(crate) fn busy(&mut self, busy: bool) {
        if let Some(epoch) = self.link.epoch.as_mut()
            && let Some(error) = epoch.welcome.error.as_mut()
            && error.code == Code::NotReady
        {
            let fix = if busy {
                "BouBou is in use."
            } else {
                "Wait for BouBou to finish getting ready."
            };
            if error.fix != fix {
                error.fix = fix.into();
                epoch.queue(Body::Welcome(epoch.welcome.clone()));
            }
        }
    }

    pub(crate) fn activate_text(&mut self, profile: &str) {
        let Some(epoch) = &mut self.link.epoch else {
            return;
        };
        let Ready::Talk {
            model,
            tier,
            engine,
            ..
        } = Ready::modular(profile)
        else {
            unreachable!()
        };
        let session = session_settings(&epoch.hello, &engine);
        if epoch.version == 2 && epoch.hello.decision_model == Some(DecisionRequest::Enabled) {
            epoch.decision_gate = DecisionGate::WaitingForFiles;
        }
        epoch.talking = true;
        epoch.promoting = true;
        let welcome = &mut epoch.welcome;
        welcome.error = None;
        welcome.text = Some(true);
        welcome.voice = Some(false);
        welcome.model = Some(model);
        welcome.tier = Some(tier);
        epoch.write(Write::Session, session, &mut self.link.out, Instant::now());
    }

    pub(crate) fn connected_app(&self) -> Option<&str> {
        let epoch = self.link.epoch.as_ref()?;
        (self.linked()
            && self.eligible()
            && !epoch.configuring()
            && epoch.awaiting_state.is_none()
            && !epoch
                .waiting
                .iter()
                .any(|body| matches!(body, Body::Welcome(_))))
        .then_some(&epoch.hello.game)
    }

    /// None until this client acknowledges a live, usable conversation. Tools
    /// may legitimately be empty until we confirm the requested strategy.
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

    pub(crate) fn assistance_pending(&self) -> bool {
        self.link
            .epoch
            .as_ref()
            .is_some_and(|epoch| epoch.receipts.iter().any(|r| r.kind == Write::Decision))
    }
}

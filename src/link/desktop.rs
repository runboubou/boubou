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
        } = Ready::modular(profile)
        else {
            unreachable!()
        };
        let session = session_settings(&epoch.hello, &engine);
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
}

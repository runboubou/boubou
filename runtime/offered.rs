//! The voices that a runner offers to apps.

/// The voices an app can get in this run. Its own words never go further than `choose`.
pub struct AppVoices {
    /// The public ID of the voice that speaks unless the app chooses another.
    pub startup: String,
    /// The names an app can use, each with the engine's name for that voice.
    pub others: Vec<(&'static str, String)>,
}

impl AppVoices {
    /// Only the voice that the runner started with.
    pub fn only(startup: &str) -> Self {
        Self {
            startup: startup.into(),
            others: Vec::new(),
        }
    }

    fn find(&self, asked: &str) -> Option<&(&'static str, String)> {
        let mut others = self.others.iter();
        others.find(|(name, _)| name.eq_ignore_ascii_case(asked))
    }

    /// The same ordered list for discovery and inference. The first voice is the default.
    pub fn choices(&self) -> impl Iterator<Item = (String, Option<&str>)> {
        let startup = (
            self.startup.to_ascii_lowercase(),
            self.find(&self.startup).map(|(_, v)| v.as_str()),
        );
        std::iter::once(startup).chain(
            self.others
                .iter()
                .filter(|(name, _)| !name.eq_ignore_ascii_case(&self.startup))
                .map(|(name, voice)| (name.to_ascii_lowercase(), Some(voice.as_str()))),
        )
    }

    /// The engine's name for the voice that the app asked for, `None` for the startup voice.
    /// An error means that this run does not offer it.
    #[allow(clippy::result_unit_err)]
    pub fn choose(&self, asked: &str) -> Result<Option<&str>, ()> {
        match self.find(asked).map(|(_, name)| name.as_str()) {
            Some(name) if !name.eq_ignore_ascii_case(&self.startup) => Ok(Some(name)),
            None if !asked.eq_ignore_ascii_case(&self.startup) => Err(()),
            _ => Ok(None),
        }
    }

    /// The public ID of the voice that speaks for an app that asked for this one, if any. An
    /// accepted voice keeps the name that the app used, because another ID means declined.
    pub fn speaking(&self, asked: Option<&String>) -> String {
        asked
            .and_then(|asked| self.find(asked))
            .map_or_else(|| self.startup.clone(), |(name, _)| name.to_lowercase())
    }
}

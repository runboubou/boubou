//! Each endpoint decides what it accepts before the client is invited to upload.
use crate::{
    discovery,
    http::{
        Refusal, Request, Stream,
        form::{self, Content},
    },
};
use anyhow::Result;
use boubou_runtime::{activity::Source, parse_json};
use serde_json::{Value, json};
use std::borrow::Cow;

pub(crate) const PREPARE: &str = "/v1/models/prepare";
pub(crate) const CHECK: &str = "/v1/models/check";
pub(crate) const GENERATE: &str = "/api/generate";

/// The public operations selected with `--apis`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Apis {
    pub(crate) generation: bool,
    pub(crate) speech: bool,
    pub(crate) transcription: bool,
    pub(crate) detection: bool,
    pub(crate) realtime: bool,
}

impl Apis {
    pub(crate) const ALL: Self = Self {
        generation: true,
        speech: true,
        transcription: true,
        detection: true,
        realtime: true,
    };

    pub(crate) fn named(&mut self, name: &str) -> Option<&mut bool> {
        match name {
            "generation" => Some(&mut self.generation),
            "speech" => Some(&mut self.speech),
            "transcription" => Some(&mut self.transcription),
            "detection" => Some(&mut self.detection),
            "realtime" => Some(&mut self.realtime),
            _ => None,
        }
    }

    pub(crate) fn offers(self, route: Route) -> bool {
        match route {
            Route::Generate => self.generation,
            Route::Voices => self.speech || self.realtime,
            Route::Speech => self.speech,
            Route::Transcriptions => self.transcription,
            Route::Realtime => self.realtime,
            _ => true,
        }
    }
}

impl std::str::FromStr for Apis {
    type Err = String;

    fn from_str(list: &str) -> Result<Self, Self::Err> {
        let mut apis = Self::default();
        for name in list.split(',') {
            let named = apis.named(name).ok_or(
                "list generation, speech, transcription, detection or realtime, separated by commas",
            )?;
            if std::mem::replace(named, true) {
                return Err(format!("{name} is listed twice"));
            }
        }
        Ok(apis)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Capabilities,
    Models,
    Prepare,
    Check,
    Generate,
    Voices,
    Speech,
    Transcriptions,
    Detections,
    Realtime,
}

impl Route {
    pub(crate) fn accepts(self, kind: &Content<'_>) -> bool {
        match self {
            Self::Speech => true,
            Self::Generate | Self::Prepare | Self::Check => matches!(kind, Content::Json),
            Self::Transcriptions | Self::Detections => matches!(kind, Content::Multipart(_)),
            _ => false,
        }
    }
}

/// The caller's public display label. It never groups, authorizes or targets work.
fn app_name<'a>(options: impl Iterator<Item = (Cow<'a, str>, Cow<'a, str>)>) -> Option<String> {
    let mut names = options
        .filter(|(key, _)| key == "app_name")
        .map(|(_, value)| value);
    let name = names.next()?;
    // Decoding replaces invalid UTF-8, which leaves the caller anonymous.
    (names.next().is_none() && !name.contains(char::REPLACEMENT_CHARACTER))
        .then(|| name.into_owned())
}

/// The model and backend that a form names. An error is the field to correct.
fn choice<'a>(form: &form::Form<'a>) -> Result<(&'a str, Option<&'a str>), &'static str> {
    let named = |name: &str| form.fields.get(name).copied();
    let model = named("model").filter(|id| !id.trim().is_empty());
    let backend = named("backend");
    if backend.is_some_and(|id| id.trim().is_empty()) {
        return Err("backend");
    }
    Ok((model.ok_or("model")?, backend))
}

impl Request<'_, '_> {
    pub(crate) fn route(&self, path: &str) -> Option<(&'static str, Route)> {
        match path {
            "/v1/capabilities" => Some(("GET", Route::Capabilities)),
            "/v1/models" => Some(("GET", Route::Models)),
            GENERATE => Some(("POST", Route::Generate)),
            "/v1/audio/voices" => Some(("GET", Route::Voices)),
            "/v1/audio/speech" => Some(("POST", Route::Speech)),
            "/v1/audio/transcriptions" => Some(("POST", Route::Transcriptions)),
            "/v1/realtime" => Some(("GET", Route::Realtime)),
            "/v1/audio/detections" if self.apis().detection => Some(("POST", Route::Detections)),
            PREPARE if self.prepares() => Some(("POST", Route::Prepare)),
            CHECK if !self.runtime().is_desktop() => Some(("POST", Route::Check)),
            _ => None,
        }
    }

    pub(crate) fn handle(&self, mut client: impl Stream, route: Route) -> Result<()> {
        let discovery = matches!(route, Route::Capabilities | Route::Models);
        if !matches!(route, Route::Voices | Route::Realtime)
            && let Some((field, _)) = self.options().find(|(k, _)| discovery || k != "app_name")
        {
            self.bad(
                &mut client,
                &field,
                "This endpoint accepts no options in the URL.",
            )?;
            self.finish_refusal(&mut client);
            return Ok(());
        }
        let source = match route {
            Route::Capabilities => {
                return self.send(&mut client, "200 OK", discovery::capabilities(self));
            }
            Route::Models => {
                return self.send(&mut client, "200 OK", discovery::models(self));
            }
            Route::Voices => return self.voices(&mut client),
            Route::Realtime => Source::Realtime,
            Route::Prepare | Route::Check => Source::Preparation,
            Route::Generate | Route::Transcriptions | Route::Detections | Route::Speech => {
                Source::Http
            }
        };
        let slot = if source == Source::Preparation {
            let Some(slot) = self.reserve() else {
                return self.reject(&mut client, Refusal::Busy);
            };
            Some(slot)
        } else {
            None
        };
        // Admit work before accepting its body or upgrade, so maintenance cannot begin under it.
        let activity = &self.runtime().activity;
        let Some(operation) = activity.admit(source, app_name(self.options())) else {
            drop(slot);
            return self.reject(&mut client, Refusal::ShuttingDown);
        };
        if source == Source::Realtime {
            return operation.run(|| self.realtime(client, &operation));
        }

        let (kind, body) = match self.upload(&mut client, route) {
            Ok(upload) => upload,
            Err(refusal) => {
                self.refuse(&mut client, refusal)?;
                drop((operation, slot));
                self.finish_refusal(&mut client);
                return Ok(());
            }
        };
        let boundary = match kind {
            Content::Json => {
                let fields = match parse_json(&body) {
                    Ok((Value::Object(fields), None)) => fields,
                    Ok((_, Some(key))) => {
                        return self.bad(&mut client, &key, "Send each field only once.");
                    }
                    _ => return self.bad(&mut client, "body", "Expected a JSON object."),
                };
                return match route {
                    Route::Prepare | Route::Check => {
                        self.setup(client, &fields, &operation, route == Route::Prepare)
                    }
                    Route::Generate => operation.run(|| self.generate(client, &fields)),
                    Route::Speech => operation.run(|| self.speech(client, &fields)),
                    _ => unreachable!("only JSON routes accept JSON"),
                };
            }
            Content::Multipart(boundary) => boundary,
        };
        operation.run(|| self.recording(client, route, boundary, &body))
    }

    fn recording(
        &self,
        mut client: impl Stream,
        route: Route,
        boundary: &str,
        body: &[u8],
    ) -> Result<()> {
        let form = match form::parse(boundary, body) {
            Ok(form) => form,
            Err(name) => {
                return self.bad(
                    &mut client,
                    name,
                    "Send one multipart file and each UTF-8 option once.",
                );
            }
        };
        let (model, backend) = match choice(&form) {
            Ok(choice) => choice,
            Err(field) => return self.bad(&mut client, field, "Specify a non-empty value."),
        };

        if route == Route::Detections {
            return self.detection(client, model, backend, &form);
        }
        if form.file.len() > boubou_runtime::audio::MAX_INPUT_BYTES {
            let error = json!({"type": "invalid_request_error", "code": "file_too_large",
                "param": "file", "message": "Send a recording of at most 25 MiB."});
            return self.send(
                &mut client,
                "413 Content Too Large",
                json!({"error": error}),
            );
        }

        match route {
            Route::Speech => self.reference_speech(client, model, backend, &form),
            Route::Transcriptions => self.transcription(client, model, backend, &form),
            _ => unreachable!("only recording routes accept files"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filters_name_each_operation_once() {
        let parse = |list: &str| {
            list.parse::<Apis>().map(|a| {
                (
                    a.speech,
                    a.transcription,
                    a.detection,
                    a.realtime,
                    a.generation,
                )
            })
        };
        assert_eq!(parse("speech"), Ok((true, false, false, false, false)));
        assert_eq!(
            parse("transcription"),
            Ok((false, true, false, false, false))
        );
        assert_eq!(parse("detection"), Ok((false, false, true, false, false)));
        assert_eq!(parse("realtime"), Ok((false, false, false, true, false)));
        assert_eq!(parse("generation"), Ok((false, false, false, false, true)));
        assert_eq!(
            parse("transcription,speech"),
            Ok((true, true, false, false, false))
        );
        assert_eq!(
            parse("speech,realtime,generation"),
            Ok((true, false, false, true, true))
        );
        for refused in [
            "",
            "chat",
            "realtime,detection,realtime",
            "speech,speech",
            "speech,,transcription",
            "speech, transcription",
            "Speech",
        ] {
            assert!(parse(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn only_one_readable_label_names_the_caller() {
        for (query, expected) in [
            ("app_name=My%20App&key=secret", Some("My App")),
            ("key=secret", None),
            ("app_name=One&app_name=One", None),
            ("app_name=%FF", None),
        ] {
            assert_eq!(
                app_name(form_urlencoded::parse(query.as_bytes())).as_deref(),
                expected,
                "{query}"
            );
        }
    }
}

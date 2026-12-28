//! The loopback-only voice editor. The browser sends its own normalized
//! 24 kHz WAVs. Saved voices, including dropped WAVs, stay in the local library.
use super::*;
use boubou_runtime::{
    assets, audio,
    voices::{self, quality, recording},
};
use std::{collections::HashMap, fs::File, path::PathBuf, process::Command, sync::Mutex};

pub(in crate::http) struct Editor {
    folder: Mutex<PathBuf>,
    // Failed recordings need another attempt only when they change.
    attention: Mutex<HashMap<PathBuf, (String, String)>>,
}

/// Open a private listener for this invocation. Only the browser gets its secret.
pub fn edit_voices(
    cache: &Path,
    folder: &Path,
    stopped: &AtomicBool,
    open: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    voices::ready(folder)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let key = credentials::random_key()?;
    let link = format!("http://{}/#{key}", listener.local_addr()?);
    let runtime = Arc::new(Runtime::new(cache, false));
    let desk = Arc::new(Desk {
        key,
        require_key: true,
        identity: None,
        runtime: runtime.clone(),
        apis: None,
        editor: Some(Editor {
            folder: Mutex::new(folder.into()),
            attention: Mutex::default(),
        }),
        closing: Arc::default(),
        connections: AtomicUsize::new(0),
        working: AtomicUsize::new(0),
        cancelled: AtomicBool::new(false),
    });
    let door = Door::listen(
        vec![listener],
        desk,
        String::new(),
        accept,
        #[cfg(test)]
        None,
    )?;
    open(&link)?;
    crate::local::attend(&door, &runtime, stopped)
}

enum Reply {
    Json(Value),
    Audio(Vec<u8>, voices::Pinned),
    Archive(File, String),
    Empty,
    Missing,
}

impl Request<'_, '_> {
    pub(in crate::http) fn edit(
        &self,
        mut client: impl Stream,
        editor: &Editor,
        method: &str,
        path: &str,
        query: &str,
    ) -> Result<()> {
        if method == "GET" && path == "/" {
            return respond(
                &mut client,
                "200 OK",
                "text/html",
                "Referrer-Policy: no-referrer\r\nContent-Security-Policy: frame-ancestors 'none'\r\n",
                Some(include_str!("../../../engines/clone.html")),
            );
        }
        let Some(_working) = self.begin() else {
            return Refusal::ShuttingDown.send(&mut client, "", false);
        };
        let Some(body) = self.upload(path, &mut client)? else {
            return Ok(());
        };
        let kind = self.field("Content-Type").unwrap_or("");
        let visitor = RefCell::new(&mut client);
        let check = || self.waiting(&mut *visitor.borrow_mut(), &self.desk.closing);
        let work = Work {
            runtime: &self.desk.runtime,
            check: &check,
        };
        let result = work.route(editor, (method, path), query, kind, &body);
        match result {
            Ok(Reply::Empty) => respond(&mut client, "204 No Content", "text/plain", "", None),
            Ok(Reply::Missing) => self.send(
                &mut client,
                "404 Not Found",
                json!({"detail":"No voice has that name."}),
            ),
            Ok(Reply::Json(data)) => self.send(&mut client, "200 OK", data),
            Ok(Reply::Audio(audio, voice)) => {
                self.socket.set_nonblocking(true)?;
                let mut output = native::Output {
                    client: &visitor,
                    permission: &native::Permission::Preview(voice),
                    cancelled: &self.desk.closing,
                    started: false,
                };
                let size = audio.len() + 44;
                write!(
                    output,
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {size}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
                )?;
                output.write_all(&native::wave(Some(audio.len())))?;
                output.write_all(&audio)?;
                output.flush()?;
                Ok(())
            }
            Ok(Reply::Archive(mut archive, name)) => {
                let size = archive.metadata()?.len();
                write!(
                    client,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Disposition: attachment; filename=\"{name}.zip\"\r\nContent-Length: {size}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n"
                )?;
                io::copy(&mut archive, &mut client)?;
                Ok(())
            }
            Err(error) => {
                let detail = error
                    .downcast_ref::<Unavailable>()
                    .map_or_else(|| error.to_string(), ToString::to_string);
                self.send(&mut client, "400 Bad Request", json!({"detail":detail}))
            }
        }
    }
}

struct Work<'a> {
    runtime: &'a Runtime,
    check: &'a dyn Fn() -> Result<()>,
}

fn text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn levels(samples: impl ExactSizeIterator<Item = i16> + Clone) -> (f32, f32) {
    let mean = samples.clone().map(i64::from).sum::<i64>() as f32 / samples.len() as f32;
    let peak = samples
        .map(|s| (f32::from(s) - mean).abs())
        .fold(0., f32::max);
    (mean, peak)
}

const MIN_PEAK: f32 = 0.01 * 32768.;

fn field<'a>(form: &form::Form<'a>, name: &str) -> &'a str {
    form.fields.get(name).copied().unwrap_or("")
}

fn valid_name(name: &str) -> bool {
    voices::named(name) && !voices::built_in(name)
}

fn words(wav: &[u8], line: &str, language: &str) -> Result<Value> {
    let line = voices::reference_text(line).context("Expected 1 to 500 reference characters.")?;
    Ok(json!({"text":line,"language":language,"sha256":assets::sha256(wav)?}))
}

impl Work<'_> {
    fn hear(&self, wav: &[u8], language: &str) -> Result<(String, String)> {
        let recognizer = catalog::recognition("whisper-large-v3-turbo", None)
            .map_err(|_| anyhow::anyhow!("Whisper is unavailable."))?;
        let hint = (!language.is_empty()).then_some(language);
        if let Some(code) = hint {
            voices::binding(code)?;
        }
        ensure!(
            hint.is_none_or(|lang| recognizer.accepts_language(lang)),
            "Choose a language from the list."
        );
        let pcm = audio::decode(wav).context("Send the voice as a WAV file.")?;
        if levels(pcm.iter().copied()).1 < MIN_PEAK {
            return Ok((String::new(), language.to_owned()));
        }
        let (heard, detected) = self
            .runtime
            .recognize_language(recognizer, &pcm, hint, self.check)
            .context("Boubou could not transcribe this recording.")?;
        Ok((
            text(&heard),
            hint.map(String::from)
                .or(detected)
                .filter(|lang| voices::binding(lang).is_ok())
                .unwrap_or_default(),
        ))
    }

    fn speak(&self, voice: voices::Pinned, line: &str, seed: Option<u64>) -> Result<Reply> {
        ensure!(
            (1..=300).contains(&line.chars().count()),
            "Type a sentence to hear."
        );
        let check = || {
            (self.check)()?;
            ensure!(!voice.changed(), "The voice changed. Try again.");
            Ok(())
        };
        let mut reader = self
            .runtime
            .speak_reference(&voice, line, seed, &check)
            .context("Boubou could not load this voice.")?;
        let mut samples = Vec::new();
        while let Some(frame) = reader
            .next_pcm(&check)
            .context("Boubou could not read the sentence.")?
        {
            samples.extend_from_slice(frame);
        }
        check()?;
        Ok(Reply::Audio(samples, voice))
    }

    fn list(&self, editor: &Editor, folder: &Path) -> Result<Value> {
        voices::tidy(folder)?;
        let mut attention = editor.attention.lock().unwrap();
        let mut waiting = Vec::new();
        let unheard = voices::scan(folder).unheard;
        attention.retain(|path, _| {
            path.parent() == Some(folder)
                && path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| unheard.iter().any(|name| name == s))
        });
        for name in unheard {
            (self.check)()?;
            let path = folder.join(format!("{name}.wav"));
            let Ok(wav) = recording(folder, &name) else {
                waiting.push(json!({"file":format!("{name}.wav"),"hint":"Use a regular WAV file of at most 25 MiB."}));
                continue;
            };
            let digest = assets::sha256(&wav[..])?;
            let hint = match attention.get(&path).filter(|(sum, _)| sum == &digest) {
                Some((_, reason)) => reason.clone(),
                None => {
                    let Ok((line, language)) = self.hear(&wav, "") else {
                        (self.check)()?;
                        waiting.push(json!({"file":format!("{name}.wav"),"hint":"Boubou could not transcribe this recording."}));
                        continue;
                    };
                    if voices::reference_text(&line).is_some() && !language.is_empty() {
                        voices::save(folder, &name, None, &words(&wav, &line, &language)?, None)?;
                        continue;
                    }
                    let message = if line.is_empty() {
                        "Boubou heard no words in it."
                    } else if voices::reference_text(&line).is_none() {
                        "Use up to 500 characters of speech."
                    } else {
                        "Boubou cannot tell its language, or no voice model here speaks it. Upload it on this page instead."
                    };
                    attention.insert(path, (digest, message.into()));
                    message.into()
                }
            };
            waiting.push(json!({"file":format!("{name}.wav"),"hint":hint}));
        }
        let mut listed = voices::listing(folder);
        listed["attention"].as_array_mut().unwrap().extend(waiting);
        Ok(listed)
    }

    fn take(&self, editor: &Editor, path: &str, form: form::Form<'_>) -> Result<Reply> {
        let language = field(&form, "language");
        let data = form.file;
        let Some((head, samples)) = data.split_first_chunk::<44>() else {
            anyhow::bail!("Send the voice as a WAV file.")
        };
        ensure!(
            *head == native::wave(Some(samples.len()))
                && samples.len() % 2 == 0
                && samples.len() <= 30 * 48000,
            "Send the voice as a WAV file."
        );
        if path == "/check" {
            let measure = quality::measure(data)?;
            let (heard, code) = self.hear(data, language)?;
            let wanted = field(&form, "words").trim();
            let mut report = quality::report(
                &measure,
                (!wanted.is_empty()).then_some((wanted, heard.as_str())),
            );
            report["text"] = heard.into();
            report["language"] = code.into();
            return Ok(Reply::Json(report));
        }
        let name = field(&form, "name").trim().to_ascii_lowercase();
        if path == "/voices" {
            ensure!(
                field(&form, "consent") == "yes",
                "Confirm the voice is yours, or that you may use it."
            );
            ensure!(
                valid_name(&name),
                "Choose another name: lowercase letters and digits, not a built-in voice."
            );
        }
        let line = text(field(&form, "text"));
        ensure!(
            voices::reference_text(&line).is_some(),
            "Write what the voice says."
        );
        let binding = voices::binding(language)?;
        ensure!(samples.len() >= 3 * 48000, "Give 3 to 30 seconds of voice.");
        let values = samples
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(i16::from_le_bytes);
        let (mean, peak) = levels(values.clone());
        ensure!(
            peak >= MIN_PEAK,
            "Boubou heard no voice. Check the microphone or the clip, then try again."
        );
        let mut wav = head.to_vec();
        wav.extend(
            values.flat_map(|s| {
                (((f32::from(s) - mean) * (0.9 * 32768. / peak)) as i16).to_le_bytes()
            }),
        );
        if path == "/voices" {
            let folder = editor.folder.lock().unwrap();
            voices::save(
                &folder,
                &name,
                Some(&wav),
                &words(&wav, &line, language)?,
                form.fields.get("replace").copied(),
            )?;
            return Ok(Reply::Json(json!({"name":name})));
        }
        let sample = voices::Pinned::sample(binding, &wav, &line, language)?;
        let seed = form
            .fields
            .get("seed")
            .copied()
            .unwrap_or("0")
            .parse::<u64>()?;
        self.speak(sample, &text(field(&form, "input")), Some(seed))
    }

    fn route(
        &self,
        editor: &Editor,
        (method, path): (&str, &str),
        query: &str,
        kind: &str,
        body: &[u8],
    ) -> Result<Reply> {
        (self.check)()?;
        ensure!(query.is_empty() || path == "/export", "Unexpected query.");
        match (method, path) {
            ("POST", "/check" | "/takes" | "/voices") => {
                let take = form::part(kind, body, "audio").context("Send one recording.")?;
                return self.take(editor, path, take);
            }
            ("POST", "/speech") => {
                let request: Value = serde_json::from_slice(body)?;
                let name = request["voice"].as_str().unwrap_or("");
                let folder = editor.folder.lock().unwrap().clone();
                let Ok(voice) = voices::read(Some(folder), name) else {
                    return Ok(Reply::Missing);
                };
                return self.speak(voice, request["input"].as_str().unwrap_or("").trim(), None);
            }
            _ => {}
        }
        let mut folder = editor.folder.lock().unwrap();
        match (method, path) {
            ("GET", "/voices") => Ok(Reply::Json(self.list(editor, &folder)?)),
            ("POST", "/folder/open") => {
                Command::new("/usr/bin/open").arg(&*folder).status()?;
                Ok(Reply::Empty)
            }
            ("POST", "/folder") => {
                let picked = Command::new("/usr/bin/osascript")
                    .args(["-e", "on run argv", "-e", "activate", "-e"])
                    .arg(concat!(
                        "POSIX path of (choose folder with prompt \"Choose the folder that keeps your voices.\" ",
                        "default location (POSIX file (item 1 of argv) as alias))",
                    ))
                    .args(["-e", "end run"])
                    .arg(&*folder)
                    .output()?;
                if !picked.status.success() {
                    return Ok(Reply::Json(voices::listing(&folder)));
                }
                let to = String::from_utf8(picked.stdout)?;
                let (chosen, moved) =
                    voices::choose(&folder, Path::new(to.trim_end_matches('\n')))?;
                *folder = chosen;
                let mut listed = voices::listing(&folder);
                listed["moved"] = json!(moved.moved);
                listed["kept"] = json!(moved.kept);
                Ok(Reply::Json(listed))
            }
            ("GET", "/export") => {
                let mut params = form_urlencoded::parse(query.as_bytes());
                let names = match params.next() {
                    Some((key, value))
                        if key == "name" && value.is_empty() && params.next().is_none() =>
                    {
                        Vec::new()
                    }
                    Some((key, value))
                        if key == "name" && valid_name(&value) && params.next().is_none() =>
                    {
                        vec![value.into_owned()]
                    }
                    None => Vec::new(),
                    _ => return Ok(Reply::Missing),
                };
                Ok(Reply::Archive(
                    voices::download(&folder, &names)?,
                    names
                        .into_iter()
                        .next()
                        .unwrap_or_else(|| "boubou-voices".into()),
                ))
            }
            ("POST", "/import") => {
                let upload =
                    form::part(kind, body, "archive").context("Send one voice archive.")?;
                let result = voices::import_reader(&folder, io::Cursor::new(upload.file))?;
                let added = result
                    .added
                    .into_iter()
                    .map(|(from, to)| json!({"from":from,"to":to}))
                    .collect();
                let skipped = result
                    .skipped
                    .into_iter()
                    .map(|(file, why)| json!({"file":file,"why":why}))
                    .collect();
                Ok(Reply::Json(
                    json!({"added":Value::Array(added),"skipped":Value::Array(skipped)}),
                ))
            }
            ("POST", _) => {
                let Some(name) = path
                    .strip_prefix("/voices/")
                    .and_then(|s| s.strip_suffix("/language"))
                    .filter(|n| valid_name(n))
                else {
                    return Ok(Reply::Missing);
                };
                let request: Value = serde_json::from_slice(body)?;
                let language = request["language"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("Choose a language from the list.")?;
                let revision = request["revision"]
                    .as_str()
                    .context("Refresh the voice list.")?;
                let wav = voices::confirmed_recording(&folder, name, revision)?;
                let (line, _) = self.hear(&wav, language)?;
                ensure!(
                    !line.is_empty(),
                    "Boubou heard no words in it in that language."
                );
                voices::save(
                    &folder,
                    name,
                    None,
                    &words(&wav, &line, language)?,
                    Some(revision),
                )?;
                Ok(Reply::Json(voices::listing(&folder)))
            }
            ("DELETE", _) => {
                let Some(name) = path.strip_prefix("/voices/").filter(|n| valid_name(n)) else {
                    return Ok(Reply::Missing);
                };
                let request: Value = serde_json::from_slice(body)?;
                let revision = request["revision"]
                    .as_str()
                    .context("Refresh the voice list.")?;
                voices::remove(&folder, name, revision)?;
                Ok(Reply::Empty)
            }
            _ => Ok(Reply::Missing),
        }
    }
}

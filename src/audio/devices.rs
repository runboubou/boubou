//! Microphones and speakers that a run picks by name from PulseAudio or PipeWire. A picked device
//! is never replaced: its stream is pinned, so it ends when the device goes away, while the
//! default devices keep going through ALSA.

use super::Route;
use crate::check_cancel;
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_executor::block_on;
use pulseaudio::{
    AsPlaybackSource, Client, ClientError,
    protocol::{
        self, ChannelMap, ChannelPosition, PulseError, SampleFormat, SampleSpec,
        stream::{BufferAttr, StreamFlags},
    },
};
use std::{
    ffi::CString,
    fmt::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};

/// How long the sound server can take to answer.
const PATIENCE: Duration = Duration::from_secs(5);
/// How often a pinned stream is checked.
const CHECK: Duration = Duration::from_millis(100);

struct Found {
    name: String,
    description: String,
    default: bool,
}

struct Devices {
    microphones: Vec<Found>,
    speakers: Vec<Found>,
}

impl Devices {
    fn read() -> Result<Self> {
        let client = connect()?;
        let server = block_on(client.server_info())?;
        let found =
            |name: CString, description: Option<CString>, default: &Option<CString>| Found {
                default: default.as_ref() == Some(&name),
                description: description
                    .as_ref()
                    .unwrap_or(&name)
                    .to_string_lossy()
                    .into(),
                name: name.to_string_lossy().into(),
            };
        let sources = block_on(client.list_sources())?;
        let sinks = block_on(client.list_sinks())?;
        Ok(Self {
            microphones: sources
                .into_iter()
                // A monitor hears what a speaker plays, so a conversation would hear itself.
                .filter(|source| source.monitor_of_sink_index.is_none())
                .map(|source| found(source.name, source.description, &server.default_source_name))
                .collect(),
            speakers: sinks
                .into_iter()
                .map(|sink| found(sink.name, sink.description, &server.default_sink_name))
                .collect(),
        })
    }

    fn listing(&self) -> String {
        let mut text = String::new();
        for (title, devices) in [
            ("Microphones", &self.microphones),
            ("Speakers", &self.speakers),
        ] {
            writeln!(text, "{title}:").expect("writing to a string");
            for device in devices {
                let default = if device.default { " (default)" } else { "" };
                let (name, description) = (shown(&device.name), shown(&device.description));
                writeln!(text, "  {name}\n      {description}{default}")
                    .expect("writing to a string");
            }
            if devices.is_empty() {
                text.push_str("  none found\n");
            }
        }
        text
    }

    /// What this run will use, or why it cannot.
    fn describe(&self, route: &Route) -> Result<String> {
        let side = |kind, devices: &[Found], name: &Option<String>| match name {
            None => Ok("system default".to_owned()),
            Some(name) => devices
                .iter()
                .find(|device| device.name == *name)
                .map(|device| shown(&device.description))
                .with_context(|| missing(kind, name)),
        };
        Ok(format!(
            "Microphone: {}\nSpeaker: {}",
            side("microphone", &self.microphones, &route.microphone)?,
            side("speaker", &self.speakers, &route.speaker)?
        ))
    }
}

/// A device can name itself, so its text must not control the terminal.
fn shown(text: &str) -> String {
    text.replace(char::is_control, " ")
}

fn missing(kind: &str, name: &str) -> String {
    let name = shown(name);
    format!("No {kind} is named {name}. Run `boubou devices` to see the names.")
}

pub fn list() -> Result<String> {
    Ok(in_time(Devices::read)?.listing())
}

pub(super) fn describe(route: &Route) -> Result<String> {
    in_time(Devices::read)?.describe(route)
}

fn connect() -> Result<Client> {
    local(std::env::var("PULSE_SERVER").ok().as_deref())?;
    Client::from_env(c"BouBou")
        .context("Choosing a microphone or speaker needs PulseAudio or PipeWire, and none answered")
}

/// The client library silently ignores any other address and asks the local server instead.
fn local(server: Option<&str>) -> Result<()> {
    if let Some(server) = server
        && !server.is_empty()
        && !server.starts_with("unix:")
    {
        bail!(
            "Choosing a microphone or speaker needs a local sound server, but PULSE_SERVER is {}.",
            shown(server)
        );
    }
    Ok(())
}

/// The client waits for the server without a limit.
fn in_time<T: Send + 'static>(ask: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let (answer, answered) = mpsc::sync_channel(1);
    thread::spawn(move || answer.send(ask()));
    answered
        .recv_timeout(PATIENCE)
        .map_err(|_| anyhow!("The sound server did not answer."))?
}

/// An open stream on a chosen device. Dropping it closes the stream.
pub(super) struct Pinned {
    stop: Option<Sender<()>>,
    closed: Receiver<()>,
    /// When the server last confirmed the stream.
    confirmed: Arc<Mutex<Instant>>,
}

impl Drop for Pinned {
    fn drop(&mut self) {
        self.stop.take();
        let _ = self.closed.recv_timeout(Duration::from_secs(1));
    }
}

type Confirm = Box<dyn Fn() -> Result<(), ClientError>>;

impl Pinned {
    /// Fails once the server has stopped answering, which its own thread cannot report.
    pub(super) fn check(&self) -> Result<()> {
        let confirmed = *self.confirmed.lock().expect("sound server lock");
        ensure!(
            confirmed.elapsed() < PATIENCE,
            "The sound server stopped answering."
        );
        Ok(())
    }

    /// Opens a stream on its own thread and regularly asks for the stream and its device. The
    /// client library does not report that a stream ended, and PipeWire can also keep one open,
    /// silent, after its device is gone.
    fn open(
        kind: &'static str,
        name: &str,
        stopped: &AtomicBool,
        failed: impl FnOnce(String) + Send + 'static,
        open: impl FnOnce(&Client) -> Result<Confirm> + Send + 'static,
    ) -> Result<Self> {
        let (ready, opened) = mpsc::sync_channel(1);
        let (stop, stopping) = mpsc::channel::<()>();
        let (_closing, closed) = mpsc::channel();
        let name = shown(name);
        let confirmed = Arc::new(Mutex::new(Instant::now()));
        let latest = Arc::clone(&confirmed);
        thread::spawn(move || {
            let _closing = _closing;
            let confirm = match connect().and_then(|client| open(&client)) {
                Ok(confirm) => confirm,
                Err(error) => return drop(ready.send(Err(error))),
            };
            if ready.send(Ok(())).is_err() {
                return;
            }
            while stopping.recv_timeout(CHECK) == Err(RecvTimeoutError::Timeout) {
                if let Err(error) = confirm() {
                    return failed(match error {
                        ClientError::ServerError(PulseError::NoEntity) => format!(
                            "The {kind} {name} is gone. Connect it again, or choose another one."
                        ),
                        error => format!("The sound server stopped serving the {kind}: {error}"),
                    });
                }
                *latest.lock().expect("sound server lock") = Instant::now();
            }
        });
        let deadline = Instant::now() + PATIENCE;
        loop {
            check_cancel(stopped)?;
            match opened.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => {
                    result.with_context(|| format!("Cannot open the {kind}"))?;
                    return Ok(Self {
                        stop: Some(stop),
                        closed,
                        confirmed,
                    });
                }
                Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
                Err(_) => bail!("The sound server did not open the {kind}."),
            }
        }
    }

    /// `heard` gets mono samples and when the first one was captured.
    pub(super) fn record(
        name: &str,
        rate: u32,
        stopped: &AtomicBool,
        failed: impl FnOnce(String) + Send + 'static,
        mut heard: impl FnMut(&[i16], Instant) + Send + 'static,
    ) -> Result<Self> {
        let chosen = name.to_owned();
        Self::open("microphone", name, stopped, failed, move |client| {
            let source = block_on(client.list_sources())?
                .into_iter()
                .find(|source| source.name.to_bytes() == chosen.as_bytes())
                .with_context(|| missing("microphone", &chosen))?;
            let delay = Arc::new(AtomicU64::new(0));
            let known = Arc::clone(&delay);
            let mut latest = Instant::now();
            let mut pcm = Vec::new();
            let params = protocol::RecordStreamParams {
                source_index: Some(source.index),
                sample_spec: spec(rate),
                channel_map: ChannelMap::new([ChannelPosition::Mono]),
                // The server's buffer stays large: PipeWire drops audio from one that holds
                // only a single fragment.
                buffer_attr: BufferAttr {
                    fragment_size: period(rate),
                    ..Default::default()
                },
                flags: pinned(),
                ..Default::default()
            };
            let stream = block_on(client.create_record_stream(params, move |bytes: &[u8]| {
                pcm.clear();
                pcm.extend(
                    bytes
                        .as_chunks()
                        .0
                        .iter()
                        .map(|&pair| i16::from_le_bytes(pair)),
                );
                let age = Duration::from_micros(known.load(Ordering::Relaxed))
                    + Duration::from_secs_f64(pcm.len() as f64 / f64::from(rate));
                // The measured delay varies, but time must not run backwards between callbacks.
                latest = latest.max(Instant::now().checked_sub(age).unwrap_or(latest));
                heard(&pcm, latest);
            }))?;
            ensure!(
                stream.sink() == source.index,
                "The sound server chose another microphone."
            );
            let client = client.clone();
            Ok(Box::new(move || {
                block_on(client.source_info(source.index))?;
                let timing = block_on(stream.timing_info())?;
                let waiting = (timing.write_offset - timing.read_offset).max(0) as u64;
                let waiting = waiting * 1_000_000 / (2 * u64::from(rate));
                delay.store(timing.source_usec + waiting, Ordering::Relaxed);
                Ok(())
            }))
        })
    }

    /// `fill` writes the mono samples that play next.
    pub(super) fn play(
        name: &str,
        rate: u32,
        stopped: &AtomicBool,
        failed: impl FnOnce(String) + Send + 'static,
        mut fill: impl FnMut(&mut [i16]) + Send + 'static,
    ) -> Result<Self> {
        let chosen = name.to_owned();
        Self::open("speaker", name, stopped, failed, move |client| {
            let sink = block_on(client.list_sinks())?
                .into_iter()
                .find(|sink| sink.name.to_bytes() == chosen.as_bytes())
                .with_context(|| missing("speaker", &chosen))?;
            let params = protocol::PlaybackStreamParams {
                sink_index: Some(sink.index),
                sample_spec: spec(rate),
                channel_map: ChannelMap::new([ChannelPosition::Mono]),
                buffer_attr: BufferAttr {
                    // On a busy computer, PulseAudio often had gaps with 40 ms and rarely has one
                    // with this. It is also how long an interrupted reply can still be heard.
                    target_length: 6 * period(rate),
                    minimum_request_length: period(rate),
                    ..Default::default()
                },
                flags: pinned(),
                ..Default::default()
            };
            let mut pcm = Vec::new();
            let source = move |bytes: &mut [u8]| {
                let pairs = bytes.as_chunks_mut().0;
                pcm.clear();
                pcm.resize(pairs.len(), 0);
                fill(&mut pcm);
                for (pair, sample) in pairs.iter_mut().zip(&pcm) {
                    *pair = sample.to_le_bytes();
                }
                2 * pairs.len()
            };
            let stream =
                block_on(client.create_playback_stream(params, source.as_playback_source()))?;
            ensure!(
                stream.sink() == sink.index,
                "The sound server chose another speaker."
            );
            let client = client.clone();
            Ok(Box::new(move || {
                block_on(client.sink_info(sink.index))?;
                block_on(stream.timing_info()).map(|_| ())
            }))
        })
    }
}

fn spec(sample_rate: u32) -> SampleSpec {
    SampleSpec {
        format: SampleFormat::S16Le,
        channels: 1,
        sample_rate,
    }
}

/// 20 ms of mono 16-bit samples, in bytes.
fn period(rate: u32) -> u32 {
    rate / 50 * 2
}

fn pinned() -> StreamFlags {
    StreamFlags {
        // Without this, the server moves the stream to another device when this one goes away.
        no_move: true,
        adjust_latency: true,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, description: &str, default: bool) -> Found {
        Found {
            name: name.into(),
            description: description.into(),
            default,
        }
    }

    #[test]
    fn devices_are_listed_and_matched_by_their_exact_name_on_their_own_side() {
        let devices = Devices {
            microphones: vec![
                device("mic.usb", "Desk microphone", false),
                device("mic.usb.2", "Desk microphone", true),
            ],
            speakers: vec![device("out.usb", "Headphones", true)],
        };
        assert_eq!(
            devices.listing(),
            "Microphones:\n  mic.usb\n      Desk microphone\n  mic.usb.2\n      \
             Desk microphone (default)\nSpeakers:\n  out.usb\n      Headphones (default)\n"
        );
        let describe = |microphone: Option<&str>, speaker: Option<&str>| {
            devices.describe(&Route {
                microphone: microphone.map(Into::into),
                speaker: speaker.map(Into::into),
            })
        };
        assert_eq!(
            describe(Some("mic.usb"), None).unwrap(),
            "Microphone: Desk microphone\nSpeaker: system default"
        );
        assert_eq!(
            describe(None, Some("out.usb")).unwrap(),
            "Microphone: system default\nSpeaker: Headphones"
        );
        for (microphone, speaker, name) in [
            (Some("mic"), None, "No microphone is named mic."),
            (Some("out.usb"), None, "No microphone is named out.usb."),
            (None, Some("Headphones"), "No speaker is named Headphones."),
            (Some("mic.usb"), Some(""), "No speaker is named ."),
        ] {
            let error = describe(microphone, speaker).unwrap_err().to_string();
            assert!(error.starts_with(name), "{error}");
            assert!(error.contains("boubou devices"), "{error}");
        }
        let odd = Devices {
            microphones: vec![device(
                "mic\u{1b}]0;x\u{7}",
                "Desk\u{1b}[2J\n\u{9b}1m mic",
                false,
            )],
            speakers: vec![],
        };
        assert_eq!(
            odd.listing(),
            "Microphones:\n  mic ]0;x \n      Desk [2J  1m mic\nSpeakers:\n  none found\n"
        );
        let route = |name: &str| Route {
            microphone: Some(name.into()),
            speaker: None,
        };
        assert_eq!(
            odd.describe(&route("mic\u{1b}]0;x\u{7}")).unwrap(),
            "Microphone: Desk [2J  1m mic\nSpeaker: system default"
        );
        let error = odd.describe(&route("mic\u{1b}")).unwrap_err().to_string();
        assert!(!error.contains(char::is_control), "{error:?}");
        let none = Devices {
            microphones: vec![],
            speakers: vec![],
        };
        assert_eq!(
            none.listing(),
            "Microphones:\n  none found\nSpeakers:\n  none found\n"
        );
    }

    #[test]
    fn a_repeated_run_names_the_same_devices() {
        use clap::Parser;
        #[derive(Parser)]
        struct Run {
            #[arg(long)]
            input: Option<String>,
            #[command(flatten)]
            route: Route,
        }
        for name in ["out.usb", "Noise Cancelling $(x); source", "it's"] {
            let parse = |words: &[String]| {
                let run = Run::try_parse_from([&["run".to_owned()], words].concat()).unwrap();
                assert!(run.input.is_none());
                run.route
            };
            let route = parse(&["--microphone".into(), name.into()]);
            let again = parse(&shlex::split(&route.options()).unwrap());
            assert_eq!(again.microphone.as_deref(), Some(name));
            assert_eq!(again.speaker, None);
            let both = Route {
                speaker: Some(name.into()),
                ..route
            };
            let again = parse(&shlex::split(&both.options()).unwrap());
            assert_eq!(again.speaker.as_deref(), Some(name));
        }
        assert_eq!(Route::default().options(), "");
        for option in ["--microphone", "--speaker"] {
            assert!(Run::try_parse_from(["run", "--input", "a.wav", option, "x"]).is_err());
        }
    }

    #[test]
    fn only_a_local_server_that_still_answers_is_used() {
        for server in [None, Some(""), Some("unix:/run/pulse/native")] {
            local(server).unwrap();
        }
        for server in ["tcp:studio", "studio", "/run/pulse/native"] {
            let error = local(Some(server)).unwrap_err().to_string();
            assert!(error.contains(server), "{error}");
        }
        let pinned = |confirmed| Pinned {
            stop: None,
            closed: mpsc::channel().1,
            confirmed: Arc::new(Mutex::new(confirmed)),
        };
        let now = Instant::now();
        pinned(now).check().unwrap();
        let error = pinned(now.checked_sub(PATIENCE).unwrap()).check();
        assert_eq!(
            error.unwrap_err().to_string(),
            "The sound server stopped answering."
        );
    }

    /// Needs `pactl` and a private PulseAudio or PipeWire server, because it adds and removes
    /// virtual speakers and changes the default one.
    #[test]
    #[ignore = "Changes the devices of the running sound server"]
    fn a_chosen_device_is_used_until_it_goes_away_and_never_replaced() {
        use std::process::Command;
        let pactl = |arguments: &[&str]| {
            let output = Command::new("pactl").args(arguments).output().unwrap();
            assert!(output.status.success(), "{arguments:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let add = |name: &str| {
            pactl(&[
                "load-module",
                "module-null-sink",
                &format!("sink_name={name}"),
            ])
        };
        let other = add("other");
        let chosen = add("chosen");
        pactl(&["set-default-sink", "other"]);
        let listing = list().unwrap();
        assert!(listing.contains("  chosen\n"), "{listing}");
        assert!(!listing.contains("chosen.monitor"), "{listing}");

        type Heard = Arc<Mutex<(usize, usize, Option<Instant>)>>;
        let running = AtomicBool::new(false);
        let failure = Arc::new(Mutex::new(Vec::new()));
        let fail = || {
            let failure = Arc::clone(&failure);
            move |message| failure.lock().unwrap().push(message)
        };
        let listen = |name: &str| {
            let heard = Heard::default();
            let seen = Arc::clone(&heard);
            let stream = Pinned::record(name, 16_000, &running, fail(), move |pcm, first| {
                let mut seen = seen.lock().unwrap();
                seen.0 += pcm.len();
                seen.1 += pcm.iter().filter(|sample| sample.abs() > 4000).count();
                assert!(seen.2.is_none_or(|before| before <= first) && first <= Instant::now());
                assert!(first.elapsed() < Duration::from_secs(5));
                seen.2 = Some(first);
            })
            .unwrap();
            (stream, heard)
        };
        let (_near, near) = listen("chosen.monitor");
        let (_far, far) = listen("other.monitor");
        let speaker = Pinned::play("chosen", 24_000, &running, fail(), |pcm| pcm.fill(8000));
        let _speaker = speaker.unwrap();
        thread::sleep(Duration::from_secs(3));
        *near.lock().unwrap() = Default::default();
        *far.lock().unwrap() = Default::default();
        thread::sleep(Duration::from_secs(2));
        let (samples, loud, _) = *near.lock().unwrap();
        // About two seconds, mostly loud. How many gaps there are depends on the computer.
        assert!((16_000..48_000).contains(&samples), "{samples}");
        assert!(loud * 2 > samples, "{loud} of {samples}");
        eprintln!("{} of {samples} samples were quiet", samples - loud);
        assert_eq!(far.lock().unwrap().1, 0);
        assert!(failure.lock().unwrap().is_empty());

        pactl(&["unload-module", &chosen]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while failure.lock().unwrap().len() < 2 {
            assert!(Instant::now() < deadline, "{:?}", failure.lock().unwrap());
            thread::sleep(Duration::from_millis(10));
        }
        let messages = failure.lock().unwrap().join("\n");
        assert!(
            messages.contains("The speaker chosen is gone."),
            "{messages}"
        );
        assert!(
            messages.contains("The microphone chosen.monitor is gone."),
            "{messages}"
        );
        near.lock().unwrap().0 = 0;
        thread::sleep(Duration::from_secs(1));
        // Nothing moved to the other device.
        assert_eq!((near.lock().unwrap().0, far.lock().unwrap().1), (0, 0));
        let gone = Pinned::play("chosen", 24_000, &running, fail(), |_| {});
        let error = format!("{:#}", gone.err().unwrap());
        assert!(error.contains("No speaker is named chosen."), "{error}");
        drop((_near, _far, _speaker));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !pactl(&["list", "short", "source-outputs"]).is_empty() {
            assert!(Instant::now() < deadline, "a stream stayed open");
            thread::sleep(Duration::from_millis(10));
        }
        pactl(&["unload-module", &other]);
    }
}

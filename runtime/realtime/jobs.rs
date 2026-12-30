//! Blocking model calls stay outside the ordered session. Each selected
//! component serializes its own jobs, so cancellation can race a fresh turn.
use super::*;
use crate::{
    generation::Decoded,
    models::catalog::{Model, Speech},
    workers::Executor,
};
use anyhow::Context;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender},
};
use std::thread::JoinHandle;

#[derive(Debug)]
pub enum Work {
    Detect(Bound<Detector>, Vec<u8>),
    Recognize(Vec<i16>, Option<String>),
    Advance {
        pcm: Vec<i16>,
        state: Vec<u8>,
        last: bool,
    },
    Count(Prompt),
    Generate(Prompt),
    Speak(Bound<Speech>, Option<&'static str>, String),
}

impl Work {
    // A full playback queue must not stall detection or microphone progress.
    pub(super) fn during_capture(&self) -> bool {
        matches!(self, Work::Detect(..) | Work::Advance { last: false, .. })
    }
}

#[derive(Debug)]
pub enum ResultPart {
    Scores(Vec<u8>, Vec<f32>),
    Preview(String, Vec<u8>),
    Transcript(String, Option<String>),
    Count(Option<usize>),
    Text(String),
    Finished(Decoded),
    Pcm(Vec<i16>),
    Spoken,
    Capacity,
    Busy,
    MissingFiles,
    Incompatible,
    InvalidInput,
    Failed,
}

impl From<anyhow::Error> for ResultPart {
    fn from(error: anyhow::Error) -> Self {
        use crate::{InferenceError, Unavailable, models::pin::Incompatible};
        match (error.downcast_ref(), error.downcast_ref()) {
            (Some(Unavailable::Capacity | Unavailable::Limit(_)), _) => Self::Capacity,
            (Some(Unavailable::Busy), _) => Self::Busy,
            (_, Some(InferenceError::MissingFiles)) => Self::MissingFiles,
            (_, Some(InferenceError::InvalidInput)) => Self::InvalidInput,
            _ if error.is::<Incompatible>() => Self::Incompatible,
            _ => Self::Failed,
        }
    }
}

pub(super) struct Ticket(Arc<AtomicBool>);
impl Drop for Ticket {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Ticket {
    pub(super) fn owns(&self, id: &Arc<AtomicBool>) -> bool {
        Arc::ptr_eq(&self.0, id)
    }
}

pub(super) type Update = (Arc<AtomicBool>, ResultPart);
type Request = (Arc<AtomicBool>, Work);
// Each stage has at most one live request. A burst of cancellations must
// replace queued work even when the previous call is still returning.
pub(super) type Slot = Arc<Mutex<Option<Request>>>;

struct Stage {
    notify: SyncSender<Slot>,
    next: Slot,
}

impl Stage {
    fn new(notify: SyncSender<Slot>) -> Self {
        Self {
            notify,
            next: Slot::default(),
        }
    }

    fn submit(&self, request: Request) -> Result<()> {
        let mut next = self.next.lock().unwrap();
        if let Some((cancelled, _)) = next.as_ref() {
            ensure!(cancelled.load(Ordering::Acquire), "Stage already busy");
        } else {
            self.notify
                .try_send(self.next.clone())
                .map_err(|_| anyhow::anyhow!("Stage unavailable"))?;
        }
        *next = Some(request);
        Ok(())
    }
}

pub(super) struct Jobs {
    executor: Option<Arc<Executor>>,
    detector: Option<Stage>,
    stt: Option<Stage>,
    llm: Option<Stage>,
    tts: Option<Stage>,
    pub(super) detections: Receiver<Update>,
    pub(super) results: Receiver<Update>,
    // Drop the channels before joining. No worker can block on a full
    // result queue or retain its model reservations beyond session exit.
    _threads: Threads,
}

#[derive(Default)]
struct Threads(Vec<JoinHandle<()>>);

impl Drop for Threads {
    fn drop(&mut self) {
        for thread in self.0.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Jobs {
    pub(super) fn start(executor: Arc<Executor>, selection: Selection) -> Result<Self> {
        let (output, results) = mpsc::sync_channel(64);
        // At most one detector and one preview can be active at a time.
        let (scores, detections) = mpsc::sync_channel(2);
        let mut threads = Threads::default();
        let operation = crate::activity::current();
        let mut start = |model| {
            let (sender, requests) = mpsc::sync_channel::<Slot>(1);
            let executor = executor.clone();
            let scores = scores.clone();
            let output = output.clone();
            let serve = move || {
                for slot in requests {
                    let (cancelled, work) = slot.lock().unwrap().take().unwrap();
                    let output = if work.during_capture() {
                        &scores
                    } else {
                        &output
                    };
                    let progress = std::cell::Cell::new(Instant::now());
                    let send = |part| {
                        // A full queue leaves this result undelivered.
                        let _processing = crate::activity::processing();
                        let mut update = (Arc::clone(&cancelled), part);
                        loop {
                            // Suppress stale delivery and let the next worker
                            // read request cancellation and verify reset.
                            if cancelled.load(Ordering::Acquire) {
                                return Ok(());
                            }
                            match output.try_send(update) {
                                Ok(()) => {
                                    progress.set(Instant::now());
                                    return Ok(());
                                }
                                Err(mpsc::TrySendError::Disconnected(_)) => {
                                    return Err(crate::Cancelled.into());
                                }
                                Err(mpsc::TrySendError::Full(pending)) => {
                                    update = pending;
                                    std::thread::sleep(Duration::from_millis(4));
                                }
                            }
                        }
                    };
                    let check = || {
                        // Qwen reports progress at each prefill batch, long
                        // before it can send text. Native reads bound a stall.
                        ensure!(
                            matches!(model, Model::Generation(_))
                                || progress.get().elapsed() < Duration::from_secs(120),
                            "Inference stalled"
                        );
                        crate::check_cancel(&cancelled)
                    };
                    let run = || -> Result<()> {
                        check()?;
                        match (&model, work) {
                            (Model::Detector(_), Work::Detect(b, mut input)) => {
                                let scores = executor.detect(&b, &mut input, &check)?;
                                send(ResultPart::Scores(input, scores))
                            }
                            (Model::Recognition(b), Work::Recognize(pcm, lang)) => {
                                let (text, language) =
                                    executor.recognize(b, &pcm, lang.as_deref(), &check)?;
                                send(ResultPart::Transcript(text, language))
                            }
                            (Model::Recognition(b), Work::Advance { pcm, state, last }) => {
                                let (text, state) =
                                    executor.advance(b, &pcm, &state, last, &check)?;
                                send(if last {
                                    ResultPart::Transcript(text, None)
                                } else {
                                    ResultPart::Preview(text, state)
                                })
                            }
                            (Model::Generation(b), Work::Count(prompt)) => {
                                send(ResultPart::Count(executor.count(b, &prompt, &check)?))
                            }
                            (Model::Generation(b), Work::Generate(prompt)) => {
                                let finish = executor.generate(
                                    b,
                                    &prompt,
                                    |text| send(ResultPart::Text(text.to_owned())),
                                    &check,
                                )?;
                                send(ResultPart::Finished(finish))
                            }
                            (Model::Speech(_), Work::Speak(b, language, text)) => {
                                // Changing voices may require a download. File transfers
                                // and locks have their own deadlines before inference.
                                let mut reading = executor.speak(&b, &text, language, &|| {
                                    crate::check_cancel(&cancelled)
                                })?;
                                progress.set(Instant::now());
                                while let Some(frame) = reading.next_pcm(&check)? {
                                    let pcm = frame
                                        .as_chunks::<2>()
                                        .0
                                        .iter()
                                        .copied()
                                        .map(i16::from_le_bytes)
                                        .collect();
                                    send(ResultPart::Pcm(pcm))?;
                                }
                                send(ResultPart::Spoken)
                            }
                            _ => unreachable!("job routed by operation"),
                        }
                    };
                    if let Err(error) = run()
                        && !cancelled.load(Ordering::Acquire)
                    {
                        let _ = send(error.into());
                    }
                }
            };
            // `serve` owns the workers. Release them before the operation.
            let operation = operation.clone();
            let thread = std::thread::Builder::new().spawn(move || match operation {
                Some(operation) => operation.run(serve),
                None => serve(),
            })?;
            threads.0.push(thread);
            Ok::<_, anyhow::Error>(Stage::new(sender))
        };
        Ok(Self {
            executor: Some(executor.clone()),
            // VAD and endpoint checks are sequential for a given stream.
            // They share one queue, independent of transcription.
            detector: selection
                .vad
                .filter(|b| !b.embedded())
                .or(selection.turn)
                .map(|b| start(Model::Detector(b)))
                .transpose()?,
            stt: selection
                .stt
                .map(|b| start(Model::Recognition(b)))
                .transpose()?,
            llm: selection
                .llm
                .map(|b| start(Model::Generation(b)))
                .transpose()?,
            tts: selection.tts.map(|b| start(Model::Speech(b))).transpose()?,
            detections,
            results,
            _threads: threads,
        })
    }

    pub(super) fn missing_voice(&self, voice: &Bound<Speech>) -> bool {
        self.executor
            .as_ref()
            .is_some_and(|executor| executor.missing_voice(voice))
    }

    pub(super) fn submit(&self, work: Work) -> Result<Ticket> {
        let sender = match work {
            Work::Detect(..) => &self.detector,
            Work::Recognize(..) | Work::Advance { .. } => &self.stt,
            Work::Count(_) | Work::Generate(_) => &self.llm,
            Work::Speak(..) => &self.tts,
        };
        let id = Arc::new(AtomicBool::new(false));
        sender
            .as_ref()
            .context("Stage unavailable")?
            .submit((id.clone(), work))?;
        Ok(Ticket(id))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(super) fn controlled(
    detections: Receiver<Update>,
) -> (Jobs, Receiver<Slot>, mpsc::Sender<Update>) {
    let (sender, work) = mpsc::sync_channel(8);
    let (updates, results) = mpsc::channel();
    (
        Jobs {
            executor: None,
            detector: Some(Stage::new(sender.clone())),
            stt: Some(Stage::new(sender.clone())),
            llm: Some(Stage::new(sender.clone())),
            tts: Some(Stage::new(sender)),
            detections,
            results,
            _threads: Threads::default(),
        },
        work,
        updates,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        activity::{Activity, Source},
        models::catalog::POCKET,
        test_support,
    };

    #[test]
    fn a_stage_reports_its_work_and_protects_it_until_teardown() -> Result<()> {
        if test_support::responding_to_speech()? || test_support::passed_alone() {
            return Ok(());
        }
        let runtime = Runtime::new(&std::env::temp_dir(), true);
        let model = Model::Speech(POCKET);
        let pool = runtime.executor.pool.clone();
        pool.acquire(&model, model.host_peak(0), test_support::loaded_reader)?
            .release();
        let executor = Arc::new(runtime.executor);
        let mut selection = Selection::resolve([("tts", POCKET.id())])?;
        selection.tts = Some(POCKET);

        let activity = Activity::default();
        let operation = activity.admit(Source::Realtime, None).unwrap();
        let jobs = operation.run(|| Jobs::start(executor, selection))?;
        drop(operation);
        let active = || activity.snapshot().entries[0].active;
        assert!(!active());
        assert!(activity.maintenance().is_err());

        // The worker sends one frame, then stalls until it is cancelled.
        let ticket = jobs.submit(Work::Speak(POCKET, None, "blocked".into()))?;
        let (_, part) = jobs.results.recv_timeout(Duration::from_secs(30))?;
        assert!(matches!(part, ResultPart::Pcm(_)), "{part:?}");
        let wait = |expected: bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while active() != expected {
                assert!(Instant::now() < deadline, "active should be {expected}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        wait(true);
        drop(ticket);
        wait(false);
        assert!(activity.maintenance().is_err());
        drop(jobs);
        assert!(activity.maintenance().is_ok());
        Ok(())
    }
}

//! Blocking model calls stay outside the ordered session. Each selected
//! component serializes its own jobs, so cancellation can race a fresh turn.
use super::*;
use crate::{generation::Decoded, local::Operations, models::catalog::Model};
use anyhow::Context;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender},
};
use std::thread::JoinHandle;

#[derive(Debug)]
pub enum Work {
    Detect(&'static crate::models::catalog::Detector, Vec<u8>),
    Recognize(Vec<i16>, Option<String>),
    Count(Prompt),
    Generate(Prompt),
    Speak(
        &'static crate::models::catalog::Speech,
        Option<&'static str>,
        String,
    ),
}

#[derive(Debug)]
pub enum ResultPart {
    Scores(Vec<u8>, Vec<f32>),
    Transcript(String, Option<String>),
    Count(Option<usize>),
    Text(String),
    Finished(Decoded),
    Pcm(Vec<i16>),
    Spoken,
    Capacity,
    Busy,
    MissingFiles,
    Failed,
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
    ops: Option<Arc<Operations>>,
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
    pub(super) fn start(ops: Arc<Operations>, selection: Selection) -> Result<Self> {
        let (output, results) = mpsc::sync_channel(64);
        // A full queue of synthesized audio must not delay barge-in. Only
        // one detector request can be active at a time.
        let (scores, detections) = mpsc::sync_channel(1);
        let mut threads = Threads::default();
        let operation = crate::activity::current();
        let mut start = |model| {
            let (sender, requests) = mpsc::sync_channel::<Slot>(1);
            let ops = ops.clone();
            let output = if matches!(model, Model::Detector(_)) {
                scores.clone()
            } else {
                output.clone()
            };
            let serve = move || {
                for slot in requests {
                    let (cancelled, work) = slot.lock().unwrap().take().unwrap();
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
                        match (model, work) {
                            (Model::Detector(_), Work::Detect(b, mut input)) => {
                                let scores = ops.detect(b, &mut input, &check)?;
                                send(ResultPart::Scores(input, scores))
                            }
                            (Model::Recognition(b), Work::Recognize(pcm, lang)) => {
                                let (text, language) =
                                    ops.recognize(b, &pcm, lang.as_deref(), &check)?;
                                send(ResultPart::Transcript(text, language))
                            }
                            (Model::Generation(b), Work::Count(prompt)) => {
                                send(ResultPart::Count(ops.count(b, &prompt, &check)?))
                            }
                            (Model::Generation(b), Work::Generate(prompt)) => {
                                let finish = ops.generate(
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
                                let mut reading = ops.speak(b, &text, language, &|| {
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
                        use crate::workers::{InferenceError, pool::Unavailable};
                        let _ = send(match error.downcast_ref() {
                            Some(Unavailable::Capacity) => ResultPart::Capacity,
                            Some(Unavailable::Busy) => ResultPart::Busy,
                            None if matches!(
                                error.downcast_ref(),
                                Some(InferenceError::MissingFiles)
                            ) =>
                            {
                                ResultPart::MissingFiles
                            }
                            None => ResultPart::Failed,
                        });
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
            ops: Some(ops.clone()),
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

    pub(super) fn missing_voice(&self, voice: &'static crate::models::catalog::Speech) -> bool {
        self.ops.as_ref().is_some_and(|ops| {
            ops.files.offline && !ops.files.can_prepare_offline(Model::Speech(voice))
        })
    }

    pub(super) fn submit(&self, work: Work) -> Result<Ticket> {
        let sender = match work {
            Work::Detect(..) => &self.detector,
            Work::Recognize(..) => &self.stt,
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
            ops: None,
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
        let model = Model::Speech(&POCKET);
        let pool = runtime.ops.pool.clone();
        pool.acquire(model, model.host_peak(0), test_support::loaded_reader)?
            .release();
        let ops = Arc::new(Operations {
            pool,
            files: runtime.ops.files.clone(),
            standalone: None,
        });
        let mut selection = Selection::resolve([("tts", POCKET.model)])?;
        selection.tts = Some(&POCKET);

        let activity = Activity::default();
        let operation = activity.admit(Source::Realtime, None).unwrap();
        let jobs = operation.run(|| Jobs::start(ops, selection))?;
        drop(operation);
        let active = || activity.snapshot().entries[0].active;
        assert!(!active());
        assert!(activity.maintenance().is_err());

        // The worker sends one frame, then stalls until it is cancelled.
        let ticket = jobs.submit(Work::Speak(&POCKET, None, "blocked".into()))?;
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

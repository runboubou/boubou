use super::fixture;
use super::*;
use crate::{
    models::catalog::{Model, POCKET},
    workers::pool::Pool,
};

#[test]
fn only_a_complete_reading_with_an_idle_receipt_can_be_reused() -> Result<()> {
    if fixture::responding()? || crate::test_support::passed_alone() {
        return Ok(());
    }
    let model = Model::Speech(&POCKET);
    let pool = Pool::new(model.peak());
    let launches = std::cell::Cell::new(0);
    let begin = |text: &str| {
        let lease = pool.acquire_ready(
            model,
            model.peak(),
            || Ok(()),
            |_| {
                launches.set(launches.get() + 1);
                fixture::start()
            },
            |s| ready(s, &|| Ok(())),
        )?;
        Reading::begin(lease, text.as_bytes(), &|| Ok(()))
    };
    for text in [
        "clean",
        "cooperate",
        "cooperate full",
        "clean",
        "dirty",
        "exit",
        "wrong job",
        "failed",
        "late rejection",
        "oversize",
        "odd",
        "blocked",
        "drop",
    ] {
        let mut reading = begin(text)?;
        assert_eq!(reading.next_pcm(&|| Ok(()))?, Some([1, 2].as_slice()));
        assert!(matches!(
            begin("busy").err().unwrap().downcast_ref(),
            Some(crate::workers::pool::Unavailable::Busy)
        ));
        if matches!(text, "clean" | "cooperate" | "cooperate full") {
            if text == "clean" {
                assert!(reading.next_pcm(&|| Ok(()))?.is_none());
            } else {
                drop(reading);
            }
            assert!(pool.loaded(model));
            assert_eq!(launches.get(), 1);
            continue;
        }
        if text == "drop" {
            drop(reading);
        } else if text == "blocked" {
            let deadline = Instant::now() + Duration::from_millis(50);
            let result = reading.next_pcm(&|| {
                ensure!(
                    Instant::now() < deadline,
                    crate::workers::InferenceError::Timeout
                );
                Ok(())
            });
            assert!(matches!(
                result.unwrap_err().downcast_ref(),
                Some(crate::workers::InferenceError::Timeout)
            ));
        } else {
            assert!(reading.next_pcm(&|| Ok(())).is_err(), "{text}");
        }
        assert!(!pool.loaded(model), "{text}");
    }
    Ok(())
}

#[test]
fn full_and_short_frames_reassemble_exactly_and_silence_is_a_failure() -> Result<()> {
    if fixture::responding()? || crate::test_support::passed_alone() {
        return Ok(());
    }
    let model = Model::Speech(&POCKET);
    let pool = Pool::new(model.peak());
    let lease = || pool.acquire(model, model.peak(), fixture::loaded);
    let mut reading = Reading::begin(lease()?, b"split", &|| Ok(()))?;
    let (mut sizes, mut bytes) = (Vec::new(), Vec::new());
    while let Some(frame) = reading.next_pcm(&|| Ok(()))? {
        sizes.push(frame.len());
        bytes.extend_from_slice(frame);
    }
    assert_eq!(sizes, [3840, 2]);
    let expected: Vec<_> = (0..1921i16).flat_map(i16::to_le_bytes).collect();
    assert_eq!(bytes, expected);
    drop(reading);
    assert!(pool.loaded(model));

    let mut empty = Reading::begin(lease()?, b"no audio", &|| Ok(()))?;
    assert!(matches!(
        empty.next_pcm(&|| Ok(())).unwrap_err().downcast_ref(),
        Some(InferenceError::Failed)
    ));
    assert!(!pool.loaded(model));
    Ok(())
}

#[test]
fn a_refused_request_keeps_only_a_previously_idle_worker() -> Result<()> {
    if fixture::responding()? || crate::test_support::passed_alone() {
        return Ok(());
    }
    let model = Model::Speech(&POCKET);
    let pool = Pool::new(model.peak());
    let lease = || {
        pool.acquire_ready(
            model,
            model.peak(),
            || Ok(()),
            |_| fixture::start(),
            |s| ready(s, &|| Ok(())),
        )
    };
    for warm in [false, true] {
        if warm {
            lease()?.release();
        }
        let refused = Reading::begin(lease()?, b"clean", &|| Err(crate::Cancelled.into()));
        assert!(refused.err().unwrap().is::<crate::Cancelled>());
        assert_eq!(pool.loaded(model), warm);

        let mut rejected = Reading::begin(lease()?, b"reject", &|| Ok(()))?;
        assert!(matches!(
            rejected.next_pcm(&|| Ok(())).unwrap_err().downcast_ref(),
            Some(InferenceError::InvalidInput)
        ));
        assert_eq!(pool.loaded(model), warm);
    }
    let mut cancelled = Reading::begin(lease()?, b"reject cancelled", &|| Ok(()))?;
    let result = cancelled.next_pcm(&|| Err(crate::Cancelled.into()));
    assert!(result.unwrap_err().is::<crate::Cancelled>());
    assert!(pool.loaded(model));

    let mut dirty = Reading::begin(lease()?, b"reject dirty", &|| Ok(()))?;
    assert!(dirty.next_pcm(&|| Ok(())).is_err());
    assert!(!pool.loaded(model));

    for input in ["failed cancelled", "exit cancelled"] {
        let mut failed = Reading::begin(lease()?, input.as_bytes(), &|| Ok(()))?;
        let error = failed
            .next_pcm(&|| Err(InferenceError::Timeout.into()))
            .unwrap_err();
        assert!(
            matches!(error.downcast_ref(), Some(InferenceError::Timeout)),
            "{error}"
        );
        assert!(!pool.loaded(model));
    }
    Ok(())
}

#[test]
fn reference_workers_retire_on_partial_dispatch_cancellation_and_clean_reset() -> Result<()> {
    if fixture::responding()? || crate::test_support::passed_alone() {
        return Ok(());
    }
    let model = Model::Reference(crate::models::catalog::QWEN_BASE);
    let pool = Pool::new(model.peak());
    let lease = || pool.acquire(model, model.peak(), fixture::loaded);
    // Stop after the frame header and before the body.
    let calls = std::cell::Cell::new(0);
    let partial = Reading::begin(lease()?, b"clean", &|| {
        calls.set(calls.get() + 1);
        ensure!(calls.get() < 3, crate::Cancelled);
        Ok(())
    });
    assert!(partial.err().unwrap().is::<crate::Cancelled>());
    assert!(!pool.loaded(model));
    for input in ["clean", "blocked", "drop"] {
        let mut reading = Reading::begin(lease()?, input.as_bytes(), &|| Ok(()))?;
        assert!(reading.next_pcm(&|| Ok(()))?.is_some());
        match input {
            "clean" => assert!(reading.next_pcm(&|| Ok(()))?.is_none()),
            "blocked" => {
                let error = reading
                    .next_pcm(&|| anyhow::bail!(InferenceError::Timeout))
                    .unwrap_err();
                assert!(matches!(
                    error.downcast_ref(),
                    Some(InferenceError::Timeout)
                ));
            }
            _ => drop(reading),
        }
        assert!(!pool.loaded(model));
    }
    Ok(())
}

#[test]
fn only_synthesis_is_active_while_loading_is_reported_separately() -> Result<()> {
    use crate::activity::{Activity, Phase, Source};
    if fixture::responding()? || crate::test_support::passed_alone() {
        return Ok(());
    }
    let model = Model::Speech(&POCKET);
    let pool = Pool::new(model.peak());
    let activity = Activity::default();
    let operation = activity.admit(Source::Http, None).unwrap();
    let state = || {
        let snapshot = activity.snapshot();
        (snapshot.entries[0].active, snapshot.entries[0].phase)
    };
    operation.run(|| -> Result<()> {
        let lease = pool.acquire_ready(
            model,
            model.peak(),
            || Ok(()),
            |_| fixture::start(),
            |s| {
                ready(s, &|| {
                    assert_eq!(state(), (false, Phase::Loading));
                    Ok(())
                })
            },
        )?;
        assert_eq!(state(), (false, Phase::Idle));
        let seen = std::cell::Cell::new(false);
        let check = || {
            seen.set(seen.get() || state().0);
            Ok(())
        };
        let mut reading = Reading::begin(lease, b"clean", &check)?;
        assert!(seen.take());
        assert!(reading.next_pcm(&check)?.is_some());
        assert!(seen.take());
        assert!(reading.next_pcm(&check)?.is_none());
        assert!(seen.take());
        assert_eq!(state(), (false, Phase::Idle));
        Ok(())
    })
}

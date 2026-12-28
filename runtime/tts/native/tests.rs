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
        if matches!(text, "clean" | "cooperate") {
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

    let mut failed = Reading::begin(lease()?, b"failed cancelled", &|| Ok(()))?;
    let result = failed.next_pcm(&|| Err(crate::Cancelled.into()));
    assert!(result.unwrap_err().is::<crate::Cancelled>());
    assert!(!pool.loaded(model));
    Ok(())
}

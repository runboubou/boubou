//! What the runner's exit status says about why it ended.

use anyhow::{Error, Result, anyhow};

/// `ModelStopped` in `packaging/qwen/windows/boubou_realtime.py`. A runner from before
/// it had this status ends with 1.
const MODEL_STOPPED: u32 = 71;

/// The runner's model process ended by itself.
#[derive(Debug)]
pub(super) struct ModelStopped;

impl std::fmt::Display for ModelStopped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The local model stopped. Start BouBou again.")
    }
}

impl std::error::Error for ModelStopped {}

/// The runner ended before it was told to stop.
pub(super) fn unexpected(status: u32) -> Error {
    match status {
        MODEL_STOPPED => ModelStopped.into(),
        _ => anyhow!("The T1 runner exited unexpectedly (status {status})."),
    }
}

/// The runner ended with a failure after it was told to stop.
pub(super) fn unclean(status: u32) -> Error {
    match status {
        MODEL_STOPPED => ModelStopped.into(),
        _ => anyhow!("The T1 runner failed to stop cleanly (status {status})."),
    }
}

/// The first error of a session and the stop after it, except that a stopped model is
/// the cause of whatever the session saw first.
pub(super) fn settle(session: Result<()>, stop: Result<()>) -> Result<()> {
    match stop {
        Err(error) if error.is::<ModelStopped>() => Err(error),
        stop => session.and(stop),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_model_is_named_and_any_other_fault_keeps_the_first_error() {
        const MODEL: &str = "The local model stopped. Start BouBou again.";
        const LOST: &str = "Lost connection to the modular voice runner";
        let lost = || Err(anyhow!(LOST));
        let text = |result: Result<()>| result.unwrap_err().to_string();
        // During a reply the session often fails first. While idle the exit is first.
        assert_eq!(text(settle(lost(), Err(unclean(71)))), MODEL);
        assert_eq!(text(settle(lost(), Err(unexpected(71)))), MODEL);
        assert_eq!(text(settle(Err(unexpected(71)), Ok(()))), MODEL);
        assert_eq!(text(settle(Ok(()), Err(unclean(71)))), MODEL);
        // Another fault, or a runner that knows no status for the model.
        assert_eq!(text(settle(lost(), Err(unclean(1)))), LOST);
        assert_eq!(text(settle(lost(), Err(unexpected(1)))), LOST);
        assert_eq!(text(settle(lost(), Ok(()))), LOST);
        assert_eq!(
            text(settle(Ok(()), Err(unclean(1)))),
            "The T1 runner failed to stop cleanly (status 1)."
        );
        assert_eq!(
            unexpected(1).to_string(),
            "The T1 runner exited unexpectedly (status 1)."
        );
        settle(Ok(()), Ok(())).unwrap();
    }
}

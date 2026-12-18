//! Desktop runner lease, independent of the mailbox epoch and runner implementation.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, PartialEq, Eq)]
enum State {
    Idle,
    Loading { folder: PathBuf, attempt: u64 },
    Running { folder: PathBuf, attempt: u64 },
    Stopping { attempt: u64 },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    Start { folder: PathBuf, attempt: u64 },
    Stop { attempt: u64 },
}

pub(super) struct Lifecycle {
    state: State,
    next: u64,
    quit: bool,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            state: State::Idle,
            next: 0,
            quit: false,
        }
    }
}

impl Lifecycle {
    // `reserved` is the canonical folder still holding the lease, even when paused.
    // `eligible` means that reservation has fresh, unpaused status.
    pub(super) fn observe(
        &mut self,
        reserved: Option<&Path>,
        eligible: bool,
        quit: bool,
    ) -> Option<Action> {
        self.quit |= quit;
        match &self.state {
            State::Idle if !self.quit && eligible && reserved.is_some() => {
                let folder = reserved.unwrap().to_path_buf();
                self.next = self
                    .next
                    .checked_add(1)
                    .expect("desktop launch attempts exhausted");
                let attempt = self.next;
                self.state = State::Loading {
                    folder: folder.clone(),
                    attempt,
                };
                Some(Action::Start { folder, attempt })
            }
            State::Loading { folder, attempt } | State::Running { folder, attempt }
                if self.quit || reserved != Some(folder.as_path()) =>
            {
                let attempt = *attempt;
                self.state = State::Stopping { attempt };
                Some(Action::Stop { attempt })
            }
            _ => None,
        }
    }

    pub(super) fn watch(
        &mut self,
        reserved: Option<&Path>,
        eligible: bool,
        quit: bool,
        cancel: &AtomicBool,
    ) {
        if matches!(
            self.observe(reserved, eligible, quit),
            Some(Action::Stop { .. })
        ) {
            cancel.store(true, Ordering::Release);
        }
    }

    pub(super) fn release(&mut self, attempt: u64) {
        if matches!(&self.state, State::Loading { attempt: current, .. } | State::Running { attempt: current, .. } if *current == attempt)
        {
            self.state = State::Stopping { attempt };
        }
    }

    // Success transfers the current attempt to Running; failure owns no runner.
    pub(super) fn completed(&mut self, attempt: u64, result: Result<(), ()>) {
        if matches!(&self.state, State::Loading { attempt: current, .. } if *current == attempt) {
            let State::Loading { folder, .. } = std::mem::replace(&mut self.state, State::Idle)
            else {
                unreachable!()
            };
            if result.is_ok() {
                self.state = State::Running { folder, attempt };
            }
        }
    }

    // Only call after the worker and any runner for this attempt have retired.
    pub(super) fn stopped(&mut self, attempt: u64) {
        if self.state == (State::Stopping { attempt }) {
            self.state = State::Idle;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> &Path {
        Path::new(name)
    }
    fn start(state: &mut Lifecycle, name: &str) -> u64 {
        let Some(Action::Start {
            folder: actual,
            attempt,
        }) = state.observe(Some(folder(name)), true, false)
        else {
            panic!("expected a start")
        };
        assert_eq!(actual, folder(name));
        attempt
    }

    #[test]
    fn quit_before_ready_never_starts() {
        let mut state = Lifecycle::default();
        assert_eq!(state.observe(Some(folder("a")), true, true), None);
        assert_eq!(state.observe(Some(folder("a")), true, false), None);
    }

    #[test]
    fn explicit_release_waits_for_matching_retirement() {
        let mut state = Lifecycle::default();
        let attempt = start(&mut state, "a");
        state.completed(attempt, Ok(()));
        state.release(attempt + 1);
        assert!(matches!(state.state, State::Running { .. }));
        state.release(attempt);
        assert_eq!(state.observe(Some(folder("b")), true, false), None);
        state.stopped(attempt);
        assert_eq!(start(&mut state, "b"), attempt + 1);
    }

    #[test]
    fn idle_hello_and_stale_status_do_not_start() {
        let mut state = Lifecycle::default();
        assert_eq!(state.observe(None, false, false), None);
        assert_eq!(state.observe(Some(folder("a")), false, false), None);
        assert_eq!(start(&mut state, "a"), 1);
        assert_eq!(state.observe(Some(folder("a")), true, false), None);
    }

    #[test]
    fn pause_and_same_folder_save_keep_loading_and_running() {
        let mut state = Lifecycle::default();
        let attempt = start(&mut state, "a");
        assert_eq!(state.observe(Some(folder("a")), false, false), None);
        assert_eq!(state.observe(Some(folder("a")), true, false), None);
        state.completed(attempt, Ok(()));
        assert_eq!(state.observe(Some(folder("a")), false, false), None);
        assert_eq!(state.observe(Some(folder("a")), true, false), None);
        assert_eq!(
            state.state,
            State::Running {
                folder: folder("a").into(),
                attempt
            }
        );
    }

    #[test]
    fn disconnect_retires_before_starting_another_folder() {
        let mut state = Lifecycle::default();
        let first = start(&mut state, "a");
        state.completed(first, Ok(()));
        assert_eq!(
            state.observe(None, false, false),
            Some(Action::Stop { attempt: first })
        );
        assert_eq!(state.observe(Some(folder("b")), true, false), None);
        state.stopped(first + 1);
        assert_eq!(state.observe(Some(folder("b")), true, false), None);
        state.stopped(first);
        assert_eq!(start(&mut state, "b"), first + 1);
    }

    #[test]
    fn replacing_loading_folder_ignores_late_completion() {
        let mut state = Lifecycle::default();
        let first = start(&mut state, "a");
        assert_eq!(
            state.observe(Some(folder("b")), true, false),
            Some(Action::Stop { attempt: first })
        );
        state.completed(first, Ok(()));
        assert_eq!(state.observe(Some(folder("b")), true, false), None);
        state.stopped(first);
        let second = start(&mut state, "b");
        state.completed(first, Ok(()));
        assert_eq!(
            state.state,
            State::Loading {
                folder: folder("b").into(),
                attempt: second
            }
        );
        state.completed(second, Ok(()));
        assert_eq!(
            state.state,
            State::Running {
                folder: folder("b").into(),
                attempt: second
            }
        );
    }

    #[test]
    fn quit_cancels_loading_and_is_permanent() {
        let mut state = Lifecycle::default();
        let attempt = start(&mut state, "a");
        assert_eq!(
            state.observe(Some(folder("a")), true, true),
            Some(Action::Stop { attempt })
        );
        state.completed(attempt, Ok(()));
        state.stopped(attempt);
        assert_eq!(state.observe(Some(folder("a")), true, false), None);
    }

    #[test]
    fn failed_launch_can_be_retried_with_a_new_attempt() {
        let mut state = Lifecycle::default();
        let first = start(&mut state, "a");
        state.completed(first, Err(()));
        assert_eq!(start(&mut state, "a"), first + 1);
    }
}

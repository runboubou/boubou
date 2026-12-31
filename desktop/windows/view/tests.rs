use super::*;

#[test]
fn a_download_shows_its_size_in_the_unit_of_its_total() {
    for (done, total, expected) in [
        (100_000, 300_000, "Downloading: 0 of 1 MB"),
        (12_900_000, 597_000_000, "Downloading: 12 of 597 MB"),
        (12_000_000, 6_287_000_000, "Downloading: 0.0 of 6.3 GB"),
        (2_389_000_000, 6_287_000_000, "Downloading: 2.4 of 6.3 GB"),
    ] {
        assert_eq!(line(Setup::Downloading { done, total }).unwrap(), expected);
    }
}

#[test]
fn the_window_shows_each_step_until_nothing_is_left_to_prepare() {
    let half = Setup::Downloading {
        done: 3_200_000_000,
        total: 6_400_000_000,
    };
    let keep = "You can keep using your computer.";
    let pause = Some((Action::Pause, "Pause"));
    let resume = Some((Action::Resume, "Resume"));
    let step = |heading, detail: &str, bar, startup, action| Page {
        heading,
        detail: detail.into(),
        bar,
        startup,
        action,
        ..Page::default()
    };
    let done = |heading, detail| Page {
        done: true,
        ..step(heading, detail, Bar::Hidden, false, None)
    };
    let ready = done(
        "BouBou is ready.",
        "Go back to your app. You can reopen BouBou from the Start menu.",
    );
    let connected = |app: Option<&str>| State::Connected(app.map(Into::into), None, true);
    let long = "x".repeat(64);
    for (setup, state, page) in [
        (
            Some(Setup::Standby),
            None,
            step(
                "BouBou is installed.",
                "Approve or resume app downloads from the BouBou tray icon.",
                Bar::Hidden,
                true,
                None,
            ),
        ),
        (
            Some(Setup::Checking),
            None,
            step("Checking files", keep, Bar::Busy, true, None),
        ),
        (
            Some(Setup::Checking),
            Some(State::Preparing),
            step("Checking files", keep, Bar::Busy, true, None),
        ),
        (
            Some(half),
            None,
            Page {
                amount: "3.2 of 6.4 GB".into(),
                ..step("Getting ready", keep, Bar::Percent(50), true, None)
            },
        ),
        (
            Some(Setup::Paused),
            None,
            step(
                "Paused",
                "Your progress is saved.",
                Bar::Hidden,
                true,
                resume,
            ),
        ),
        (
            Some(Setup::WaitingForMemory),
            None,
            step(
                "Waiting for memory",
                "BouBou will continue when another session finishes.",
                Bar::Busy,
                true,
                pause,
            ),
        ),
        (
            Some(Setup::MissingFiles),
            None,
            step(
                "Game files needed",
                "The game needs files to connect.",
                Bar::Hidden,
                true,
                Some((Action::OpenMenu, "Open menu")),
            ),
        ),
        (Some(Setup::Ready), None, ready),
        (
            None,
            None,
            done(
                "BouBou is running.",
                "You can reopen it from the Start menu.",
            ),
        ),
        (
            Some(Setup::Ready),
            Some(State::Preparing),
            done("Preparing", "BouBou is loading for your app."),
        ),
        (
            Some(Setup::Ready),
            Some(connected(Some(&long))),
            done("Connected", &long),
        ),
        (
            None,
            Some(connected(None)),
            done("Connected", "An app is using BouBou."),
        ),
    ] {
        assert_eq!(Page::new(None, setup, state.as_ref()), page);
        for trouble in [
            Trouble::Model,
            Trouble::Failed,
            Trouble::DiskSpace,
            Trouble::Interrupted,
        ] {
            let (cause, advice) = guidance(trouble);
            let page = step(
                "Needs attention",
                &format!("{cause}\n{advice}"),
                Bar::Hidden,
                false,
                if trouble == Trouble::Failed {
                    Some((Action::TryAgain, "Try again"))
                } else {
                    Some((Action::OpenMenu, "Open menu"))
                },
            );
            assert_eq!(Page::new(Some(trouble), setup, state.as_ref()), page);
        }
    }
}

#[test]
fn a_second_click_on_pause_keeps_the_pause() {
    for (action, setup, paused) in [
        (Action::Pause, Some(Setup::WaitingForMemory), true),
        (Action::Pause, Some(Setup::Paused), true),
        (Action::Pause, Some(Setup::Standby), false),
        (Action::Pause, Some(Setup::Ready), false),
        (Action::Pause, Some(Setup::MissingFiles), false),
        (Action::Pause, None, false),
        (Action::Resume, Some(Setup::Paused), false),
    ] {
        assert_eq!(action.pauses(setup), paused, "{action:?} {setup:?}");
    }
}

#[test]
fn each_problem_has_distinct_menu_safe_guidance_and_an_applicable_action() {
    let mut causes = std::collections::HashSet::new();
    for problem in [
        Trouble::Options,
        Trouble::VoiceProgram,
        Trouble::Model,
        Trouble::DiskSpace,
        Trouble::Interrupted,
        Trouble::Failed,
    ] {
        let (cause, advice) = guidance(problem);
        match problem {
            Trouble::DiskSpace => {
                assert!(cause.contains("disk space") && advice.contains("Free up space"))
            }
            Trouble::Interrupted => {
                assert!(cause.contains("conversation stopped") && advice.contains("in the game"))
            }
            _ => {}
        }
        assert!(causes.insert(cause));
        for line in [cause, advice] {
            assert!(line.ends_with('.') && line.len() <= 60, "{line}");
            assert!(!line.contains(['\t', '\n', '&']), "{line}");
        }
        let options = matches!(problem, Trouble::Options | Trouble::VoiceProgram);
        assert_eq!(retry(problem).is_none(), options);
    }
}

#[test]
fn a_switch_names_its_app_and_says_whether_a_dialog_follows() {
    let long = "x".repeat(64);
    let cut = "x".repeat(47);
    for (app_id, on, label) in [
        ("com.example.reader", false, "Voice in com.example.reader…"),
        ("com.example.reader", true, "Voice in com.example.reader"),
        (&long, false, &*format!("Voice in {cut}…")),
        (&long, true, &*format!("Voice in {cut}…")),
    ] {
        let switch = Switch {
            app_id: app_id.into(),
            on,
            fixed: false,
        };
        assert_eq!(switch_label(&switch), label);
    }
}

const VOICE_OFF: [VoiceOff; 6] = [
    VoiceOff::Denied,
    VoiceOff::Missing,
    VoiceOff::Format,
    VoiceOff::Unopened,
    VoiceOff::Stopped,
    VoiceOff::Failed,
];

#[test]
fn every_reason_is_a_short_cause_and_a_short_action() {
    let mut reasons = VOICE_OFF.map(voice_guidance).to_vec();
    reasons.push(SILENT);
    for reason in &reasons {
        for line in reason {
            assert!(line.ends_with('.') && line.len() <= 60, "{line}");
            // A menu starts a column at a tab and underlines the letter after an `&`.
            assert!(!line.contains(['\t', '\n', '&']), "{line}");
        }
    }
    // The menu tells them apart.
    let causes: std::collections::HashSet<_> = reasons.iter().map(|[cause, _]| cause).collect();
    assert_eq!(causes.len(), reasons.len());
}

#[test]
fn only_a_denial_leads_to_the_microphone_settings() {
    for why in VOICE_OFF {
        assert_eq!(opens_settings(why), why == VoiceOff::Denied);
    }
}

#[test]
fn a_refused_program_names_the_rule_it_breaks() {
    let rules = [
        ProgramRefusal::File,
        ProgramRefusal::Runtime,
        ProgramRefusal::System,
    ]
    .map(program_rule);
    for (rule, names) in rules
        .iter()
        .zip([".exe file", "java.exe", "Windows folder"])
    {
        assert!(rule.contains(names) && rule.ends_with('.'), "{rule}");
    }
}

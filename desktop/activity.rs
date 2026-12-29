//! The native menus read the same local snapshot. Labels are never action targets.
use boubou_runtime::activity::{Control, Listener, Phase, Snapshot};

pub struct Row {
    pub text: String,
    pub control: Option<Control>,
}

fn amount(bytes: u64) -> String {
    match bytes {
        0..=999 => format!("{bytes} B"),
        1_000..=999_999 => format!("{} KB", bytes.div_ceil(1_000)),
        1_000_000..=999_999_999 => format!("{} MB", bytes.div_ceil(1_000_000)),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

pub fn rows(snapshot: &Snapshot) -> Vec<Row> {
    let mut rows = Vec::new();
    let notice = match snapshot.listener {
        Listener::Occupied => Some("Local API · Activity unknown"),
        Listener::Failed => Some("Local API · Unavailable"),
        _ => None,
    };
    if let Some(text) = notice {
        rows.push(Row {
            text: text.into(),
            control: None,
        });
    }
    for entry in &snapshot.entries {
        let name = entry.name.as_deref().unwrap_or("Local App");
        let text = match entry.phase {
            Phase::Consent(bytes) => format!("{name} · {}", amount(bytes)),
            Phase::Paused => format!("{name} · Paused"),
            _ if entry.active => format!("◉ {name}"),
            Phase::Downloading(done, total) if total > 0 => {
                format!(
                    "{name} · {}%",
                    u128::from(done.min(total)) * 100 / u128::from(total)
                )
            }
            Phase::Loading | Phase::Verifying | Phase::Downloading(..) => {
                format!("{name} · Preparing…")
            }
            _ if entry.connected => format!("● {name}"),
            _ => name.to_owned(),
        };
        rows.push(Row {
            text,
            control: entry.control,
        });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use boubou_runtime::activity::{Activity, Source};

    fn labels(snapshot: &Snapshot) -> Vec<String> {
        rows(snapshot).into_iter().map(|row| row.text).collect()
    }

    #[test]
    fn anonymous_approval_carries_the_amount_and_the_original_button() {
        use boubou_runtime::activity::Command;
        let host = Activity::default();
        let preparation = host.admit(Source::Preparation, None).unwrap();
        preparation.set_phase(Phase::Consent(350_000_000));
        let mut view = host.snapshot();
        let approve = Control {
            token: 7,
            action: Command::Approve,
        };
        view.entries[0].control = Some(approve);
        let row = rows(&view).pop().unwrap();
        assert_eq!(row.text, "Local App · 350 MB");
        assert_eq!(row.control, Some(approve));
    }

    #[test]
    fn losing_the_game_leaves_dictation_and_a_download_intact() {
        let host = Activity::default();
        host.set_listener(Listener::Occupied);
        let game = host
            .admit(Source::Game, Some("Project Zomboid".into()))
            .unwrap();
        game.set_connected(true);
        assert_eq!(
            labels(&host.snapshot()),
            ["Local API · Activity unknown", "● Project Zomboid"]
        );
        host.set_listener(Listener::Listening);
        let call = host.admit(Source::Http, Some("Dictation".into())).unwrap();
        let reader = host.admit(Source::Realtime, None).unwrap();
        reader.set_phase(Phase::Downloading(3, 6));
        let writing = call.run(boubou_runtime::activity::processing);
        drop(game);
        assert_eq!(labels(&host.snapshot()), ["◉ Dictation", "Local App · 50%"]);
        drop(writing);
        drop(call);
        reader.set_phase(Phase::Verifying);
        assert_eq!(labels(&host.snapshot()), ["Local App · Preparing…"]);
        reader.set_phase(Phase::Idle);
        reader.set_connected(true);
        assert_eq!(labels(&host.snapshot()), ["● Local App"]);
    }
}

//! The native menus read the same local snapshot. Labels are never action targets.
use boubou_runtime::activity::{Listener, Phase, Snapshot};

pub fn rows(snapshot: &Snapshot) -> Vec<String> {
    let mut rows = Vec::new();
    match snapshot.listener {
        Listener::Occupied => rows.push("Local API · Activity unknown".into()),
        Listener::Failed => rows.push("Local API · Unavailable".into()),
        _ => {}
    }
    for entry in &snapshot.entries {
        let name = entry.name.as_deref().unwrap_or("Local App");
        rows.push(match entry.phase {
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
        });
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use boubou_runtime::activity::{Activity, Source};

    #[test]
    fn losing_the_game_leaves_dictation_and_a_download_intact() {
        let host = Activity::default();
        host.set_listener(Listener::Occupied);
        let game = host
            .admit(Source::Game, Some("Project Zomboid".into()))
            .unwrap();
        game.set_connected(true);
        assert_eq!(
            rows(&host.snapshot()),
            ["Local API · Activity unknown", "● Project Zomboid"]
        );
        host.set_listener(Listener::Listening);
        let call = host.admit(Source::Http, Some("Dictation".into())).unwrap();
        let reader = host.admit(Source::Realtime, None).unwrap();
        reader.set_phase(Phase::Downloading(3, 6));
        let writing = call.run(boubou_runtime::activity::processing);
        drop(game);
        assert_eq!(rows(&host.snapshot()), ["◉ Dictation", "Local App · 50%"]);
        drop(writing);
        drop(call);
        reader.set_phase(Phase::Verifying);
        assert_eq!(rows(&host.snapshot()), ["Local App · Preparing…"]);
        reader.set_phase(Phase::Idle);
        reader.set_connected(true);
        assert_eq!(rows(&host.snapshot()), ["● Local App"]);
    }
}

//! #276: the inventory reads what is known, never asking for or acknowledging it.
use super::activity_list_tests::fixture;
use super::*;
use crate::app::terminals::Section;
use rex_rune::connection::activity::{ProgramState, StatusRecord, TerminalProgress, time::Age};
use std::time::{Duration, Instant};

fn record(ws: &mut Workspace, host: usize, id: &str, state: ProgramState, age: Option<Age>) {
    let record = StatusRecord {
        state,
        msg: Some("Run the migration?\nHidden line".into()),
        age,
        ..Default::default()
    };
    ws.hosts[host]
        .model
        .activity
        .insert(id.into(), [(String::new(), record)].into());
}

fn section(ws: &Workspace, now: Instant) -> Section {
    ws.terminals_by_state(now)
        .iter()
        .find(|t| t.tab.host == 0 && t.tab.id == "build")
        .unwrap()
        .section
}

#[test]
fn reports_progress_bells_and_completions_have_one_priority_order() {
    use ProgramState::*;
    use TerminalProgress::{Indeterminate, Paused, Set};
    let (mut ws, rx) = fixture();
    let now = Instant::now();
    let key = (ws.hosts[0].id, "build".to_owned());
    for (state, progress, bell, unseen, expected) in [
        (Blocked, Some(Paused(None)), false, false, Section::NeedsYou),
        (Error, Some(Set(Some(15))), false, true, Section::NeedsYou),
        (
            Working,
            Some(TerminalProgress::Error(None)),
            false,
            false,
            Section::NeedsYou,
        ),
        (Working, Some(Paused(None)), true, false, Section::NeedsYou),
        (
            Working,
            Some(Paused(Some(20))),
            false,
            false,
            Section::Paused,
        ),
        (Working, None, false, true, Section::Running),
        (Done, Some(Set(None)), false, true, Section::Running),
        (Idle, Some(Indeterminate), false, false, Section::Running),
        (Done, None, false, false, Section::Done),
        (Idle, None, false, true, Section::Done),
        (Idle, None, false, false, Section::Idle),
    ] {
        record(&mut ws, 0, "build", state, Some(Age::live(now)));
        let model = &mut ws.hosts[0].model;
        model.progress.clear();
        if let Some(p) = progress {
            model.progress.insert("build".into(), p);
        }
        ws.unseen_bells = bell.then(|| key.clone()).into_iter().collect();
        ws.unseen_done = unseen.then(|| key.clone()).into_iter().collect();
        assert_eq!(section(&ws, now), expected, "{state:?} {progress:?}");
        assert_eq!(ws.unseen_bells.contains(&key), bell);
        assert_eq!(ws.unseen_done.contains(&key), unseen);
        ws.settings.notifications.show_in_tabs = false;
        for t in ws.terminals_by_state(now) {
            assert_eq!(t.section, Section::Idle);
            assert!(t.age.is_none() && t.word.is_none() && t.message.is_none());
        }
        ws.settings.notifications.show_in_tabs = true;
    }
    assert!(rx.iter().all(|r| r.is_empty()));
}

#[test]
fn muted_is_silent_only_on_its_own_machine_and_offline_rows_leave() {
    let (mut ws, _rx) = fixture();
    let now = Instant::now();
    record(
        &mut ws,
        0,
        "build",
        ProgramState::Blocked,
        Some(Age::live(now)),
    );
    let tab = ws.tab_target(0, "other", "build").unwrap();
    ws.set_tab_muted(&tab, true);
    let rows = ws.terminals_by_state(now);
    let t = rows
        .iter()
        .find(|t| t.tab.host == 0 && t.tab.id == "build")
        .unwrap();
    assert!(t.muted && t.age.is_none() && t.word.is_none() && t.message.is_none());
    assert_eq!(t.section, Section::Idle);
    let other = rows
        .iter()
        .find(|t| t.tab.host == 1 && t.tab.id == "build")
        .unwrap();
    assert_ne!(other.key(), t.key());
    assert_ne!(other.target(), t.target());
    assert_eq!(other.section, Section::Running);
    ws.hosts[1].model.connected = false;
    assert_eq!(ws.terminals_by_state(now).len(), 6);
}

#[test]
fn cached_titles_and_explicit_labels_win_over_the_session_fallback() {
    let (mut ws, rx) = fixture();
    let model = &mut ws.hosts[0].model;
    model.background_views.insert("other".into());
    model.views.get_mut("other").unwrap().windows[0].label = Some("Shell".into());
    let name = |ws: &Workspace| {
        ws.terminals_by_state(Instant::now())
            .into_iter()
            .find(|t| t.tab.host == 0 && t.tab.id == "build")
            .unwrap()
            .name
    };
    assert_eq!(name(&ws), "other-label tab 1");
    ws.hosts[0]
        .model
        .titles
        .insert("build".into(), ("Compiler".into(), None));
    assert_eq!(name(&ws), "Compiler");
    ws.hosts[0].model.views.get_mut("other").unwrap().windows[0].label = Some("Release".into());
    assert_eq!(name(&ws), "Release");
    assert!(rx.iter().all(|r| r.is_empty()));
}

#[test]
fn epoch_free_ages_then_server_order_survive_percentage_changes_and_folding() {
    let (mut ws, _rx) = fixture();
    let now = Instant::now();
    for (host, id, days) in [
        (0, "build", 360),
        (1, "build", 300),
        (1, "front", 300),
        (0, "error", 300),
    ] {
        record(
            &mut ws,
            host,
            id,
            ProgramState::Working,
            Some(Age {
                observed: now,
                initial: Duration::from_secs(days * 86400),
                reported: true,
            }),
        );
    }
    for percent in [1, 80] {
        ws.hosts[0]
            .model
            .progress
            .insert("build".into(), TerminalProgress::Set(Some(percent)));
        ws.track_activity_times_at(0, now);
        let rows = ws.terminals_by_state(now);
        let running: Vec<_> = rows
            .iter()
            .filter(|t| t.section == Section::Running)
            .collect();
        assert_eq!(
            running
                .iter()
                .map(|t| (t.tab.host, t.tab.id))
                .collect::<Vec<_>>(),
            [
                (0, "error"),
                (1, "front"),
                (1, "build"),
                (0, "build"),
                (0, "front")
            ]
        );
        assert!(running[3].folded(3));
        assert!(!running[4].folded(4), "the focused terminal stays visible");
    }
}

#[test]
fn a_gap_between_jobs_is_held_once_but_never_across_trouble_pause_or_reconnect() {
    let stop = Instant::now();
    let later = stop + Duration::from_millis(1999);
    for interruption in [
        None,
        Some(TerminalProgress::Paused(None)),
        Some(TerminalProgress::Error(None)),
    ] {
        let (mut ws, _rx) = fixture();
        ws.track_activity_times_at(0, stop);
        record(&mut ws, 0, "build", ProgramState::Done, None);
        ws.track_activity_times_at(0, stop);
        ws.track_activity_times_at(0, later);
        assert_eq!(section(&ws, later), Section::Running);
        assert_eq!(section(&ws, stop + Duration::from_secs(2)), Section::Done);
        if let Some(bar) = interruption {
            ws.hosts[0].model.progress.insert("build".into(), bar);
        } else {
            record(&mut ws, 0, "build", ProgramState::Blocked, None);
        }
        ws.track_activity_times_at(0, later);
        assert_ne!(section(&ws, later), Section::Running);
        ws.hosts[0].model.progress.clear();
        record(&mut ws, 0, "build", ProgramState::Idle, None);
        ws.track_activity_times_at(0, later);
        assert_eq!(section(&ws, later), Section::Idle);
        record(&mut ws, 0, "build", ProgramState::Working, None);
        ws.track_activity_times_at(0, later);
        record(&mut ws, 0, "build", ProgramState::Idle, None);
        ws.hosts[0].model.activity_epoch += 1;
        ws.track_activity_times_at(0, later);
        assert_eq!(section(&ws, later), Section::Idle);
    }
}

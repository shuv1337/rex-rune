//! Pane fallbacks for terminal-UI plugin blocks: unsupported interfaces, availability, and
//! old-server creator fallback.
use super::*;
use rexrs::api::session::Availability;

fn block(ws: &mut Workspace) -> &mut rexrs::api::session::LayerBlock {
    &mut ws.hosts[0].model.views.get_mut("s").expect("view").windows[0].layers[0].blocks[0]
}

fn set_block(
    ws: &mut Workspace,
    creator: Option<&str>,
    ui: &[&str],
    availability: Option<Availability>,
) {
    let b = block(ws);
    b.creator_name = creator.map(Into::into);
    b.ui = ui.iter().map(|kind| (*kind).to_owned()).collect();
    b.availability = availability;
}

fn availability(state: &str, reason: &str, message: Option<&str>) -> Availability {
    Availability {
        state: state.into(),
        reason: reason.into(),
        message: message.map(Into::into),
        retry_at: None,
    }
}

fn pane_text(rt: &Runtime<Workspace>, kind: &str) -> String {
    element_text(rt, &format!("{kind}:block:a")).join(" | ")
}

fn retry_help(rt: &Runtime<Workspace>) -> String {
    rt.elements()
        .into_iter()
        .find(|e| !e.exiting && e.key.as_deref() == Some("strip-action:block:a"))
        .and_then(|e| e.help)
        .unwrap_or_default()
}

#[test]
fn unsupported_interface_explains_itself_and_keeps_availability_detail() {
    let (mut ws, _rx) = tabbed_workspace("single");
    set_block(
        &mut ws,
        Some("com.superlogical.onboarding"),
        &["graphics"],
        None,
    );
    let rt = runtime(ws);
    assert_eq!(
        pane_text(&rt, "pane-unsupported"),
        "Unsupported interface | Rune can't display this block's interface yet."
    );
    assert!(!has(&rt, "pane-opening:block:a"));

    let (mut ws, _rx) = tabbed_workspace("single");
    set_block(
        &mut ws,
        Some("com.superlogical.onboarding"),
        &["graphics"],
        Some(availability(
            "unavailable",
            "plugin_crashed",
            Some("The onboarding plugin crashed."),
        )),
    );
    let rt = runtime(ws);
    assert_eq!(
        pane_text(&rt, "pane-unsupported"),
        "Unsupported interface | The onboarding plugin crashed."
    );
}

#[test]
fn terminal_ui_plugin_keeps_its_place_while_starting_unavailable_or_opening() {
    let (mut ws, _rx) = tabbed_workspace("single");
    set_block(
        &mut ws,
        Some("com.superlogical.fs"),
        &["terminal"],
        Some(availability("starting", "plugin_starting", None)),
    );
    let rt = runtime(ws);
    assert_eq!(
        pane_text(&rt, "pane-availability"),
        "Starting block… | plugin_starting"
    );

    let (mut ws, _rx) = tabbed_workspace("single");
    set_block(
        &mut ws,
        Some("com.superlogical.viewer"),
        &["terminal"],
        Some(availability(
            "unavailable",
            "plugin_crashed",
            Some("The viewer plugin crashed."),
        )),
    );
    let rt = runtime(ws);
    assert_eq!(
        pane_text(&rt, "pane-availability"),
        "Block unavailable | The viewer plugin crashed."
    );

    // An old server leaves `ui` empty: the terminal creator still decides.
    let (mut ws, _rx) = tabbed_workspace("single");
    set_block(
        &mut ws,
        Some(rex_rune::connection::activity::TERMINAL),
        &[],
        None,
    );
    let rt = runtime(ws);
    assert_eq!(pane_text(&rt, "pane-opening"), "Opening terminal…");

    let (mut ws, _rx) = tabbed_workspace("single");
    set_block(&mut ws, Some("com.superlogical.fs"), &["terminal"], None);
    let rt = runtime(ws);
    assert_eq!(pane_text(&rt, "pane-opening"), "Opening terminal…");

    // A disconnected host says why nothing is drawn, even for a supported plugin.
    let (mut ws, _rx) = tabbed_workspace("single");
    set_block(&mut ws, Some("com.superlogical.fs"), &["terminal"], None);
    ws.hosts[0].model.connected = false;
    let rt = runtime(ws);
    assert_eq!(pane_text(&rt, "pane-waiting"), "Waiting for host…");
}

#[test]
fn the_reconnecting_strip_reports_block_availability() {
    let (mut ws, _rx) = tabbed_workspace("single");
    let (sender, _sent) = flume::unbounded();
    pane_verb_tests::framed_terminal(&mut ws, "block:a", &sender, b"$ prompt");
    ws.terminals[&ws.term_key("block:a")]
        .connection
        .model
        .lock()
        .unwrap()
        .connected = false;
    set_block(
        &mut ws,
        Some("com.superlogical.fs"),
        &["terminal"],
        Some(availability(
            "unavailable",
            "plugin_crashed",
            Some("The files plugin crashed."),
        )),
    );
    let mut rt = runtime(ws);
    let strip = element_text(&rt, "strip").join(" | ");
    assert!(strip.contains("Block unavailable"), "{strip}");
    assert!(
        retry_help(&rt).contains("The files plugin crashed."),
        "strip help should explain the block: {}",
        retry_help(&rt)
    );

    rt.update(|s, _| {
        set_block(
            s,
            Some("com.superlogical.fs"),
            &["terminal"],
            Some(availability("starting", "plugin_starting", None)),
        );
    });
    for _ in 0..4 {
        rt.frame(1. / 60.);
    }
    let strip = element_text(&rt, "strip").join(" | ");
    assert!(strip.contains("Starting block"), "{strip}");
    assert!(
        retry_help(&rt).contains("plugin_starting"),
        "strip help should explain the block: {}",
        retry_help(&rt)
    );
}

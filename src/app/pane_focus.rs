//! Two local, default-off pane focus preferences (#304): **Fade inactive panes** lays a veil
//! over the terminals of the panes without the keyboard, and **Focus follows mouse** focuses
//! the pane the pointer moves into.
//!
//! The veil is chrome over a terminal, never the terminal: no cell, colour, cursor or selection
//! is redrawn for it, it takes no input, it lands and leaves at once, and it changes no
//! geometry, so nothing is resized on the server. A hover focus is the request a click on the
//! pane sends, `session.focus_block`, once for each pane the pointer comes to rest in.
use super::{
    slots::SlotCtx,
    theme::*,
    workspace::{HostId, Workspace},
};
use rex_rune::{color::is_light, layout};
use rexrs::api::session::Window;
use rune::{El, PointerEvent, Tx, el};
use std::time::Duration;

/// The veil's share of an inactive pane on a dark terminal background: the pane's own
/// background colour over its terminal, composited in linear light as everything Rune draws.
/// Default text at 7:1 or better keeps at least 4.5:1 under it.
pub const VEIL_ON_DARK: f32 = 0.4;
/// The same on a light background, where a little of the background lightens dark text far
/// more than this much of a dark one dims light text. It keeps the same 7:1 to 4.5:1 floor.
pub const VEIL_ON_LIGHT: f32 = 0.08;

/// How long the pointer stays in a pane before Focus follows mouse focuses it, so a pass over
/// a pane on the way to another focuses nothing.
pub const FOCUS_AFTER: Duration = Duration::from_millis(120);

/// The veil's alpha over a terminal whose background is `body`.
pub fn veil_alpha(body: u32) -> f32 {
    if is_light(body) {
        VEIL_ON_LIGHT
    } else {
        VEIL_ON_DARK
    }
}

/// Whether Fade inactive panes dims `block`'s pane: it is on, the pane is not the focused pane
/// of the tab this client shows, and it is not the only pane on screen. A tab's lone pane, and
/// a pane zoomed over the whole tab, have no neighbour to recede behind; a slot's lone pane
/// beside other slots does. Window focus, an open popup and copy mode change none of it.
pub fn fades(s: &Workspace, cx: SlotCtx<'_>, window: &Window, block: &str) -> bool {
    s.settings.interface.fade_inactive_panes
        && !(cx.focused && cx.model.focused() == Some(block))
        && (s.slots.has_siblings() || layout::placements(window, None).0.len() > 1)
}

/// The veil over an inactive pane's terminal, in its body's box: `inset` keeps it inside a
/// card's border and `corners` follow the body's. Inert, so the terminal under it works as
/// everywhere else, and never on a spring.
pub fn veil(block: &str, body: u32, inset: [f32; 4], corners: [f32; 4]) -> El {
    let [left, top, right, bottom] = inset;
    el().key(format!("pane-veil:{block}"))
        .pin(Some(left), Some(top), Some(right), Some(bottom))
        .corners(corners)
        .continuous_corners()
        .fill(rgb(body).alpha(veil_alpha(body)))
        .inert()
        .motion(STILL)
        .transition(no_presence())
}

/// What Focus follows mouse remembers between pointer events. Never saved.
#[derive(Default)]
pub struct Follow {
    /// The pane the pointer last moved in. A pane that only came under a resting pointer (a
    /// tab switch, a split, a close) is not it, and keeps the focus Rex gave it.
    pub moved: Option<(HostId, String)>,
}

/// Focus follows mouse on a pane's card, header included: the pane takes focus once the
/// pointer has moved into it and stayed [`FOCUS_AFTER`]. Rune starts no wait while a button
/// is held, cancels one on a press or when the window loses focus, reports nothing for a
/// finger, and hears nothing through a card, popup or dialog above this one.
pub fn follow(s: &Workspace, card: El, key: (HostId, String)) -> El {
    if !s.settings.interface.focus_follows_mouse {
        return card;
    }
    let entered = key.clone();
    card.on_pointer_move_local(move |s: &mut Workspace, p: PointerEvent, tx: &mut Tx| {
        // A drag that overshoots into this pane, with any button, has not moved into it.
        if !p.pressing
            && !p.touch()
            && s.pane_follow.moved.as_ref() != Some(&key)
            && !s.pointer_busy(tx)
        {
            s.pane_follow.moved = Some(key.clone());
        }
        // The view reads none of it.
        tx.live_only();
    })
    .on_hover_change(move |s: &mut Workspace, inside: bool, tx: &mut Tx| {
        s.pane_hovered(&entered, inside, tx)
    })
    .hover_delays(FOCUS_AFTER, Duration::ZERO)
}

impl Workspace {
    /// Whether a pane the pointer came to rest in may take focus now: only from the bare main
    /// view of a focused window, with no button held and no gesture, popup, dialog, prompt,
    /// copy mode, find bar or focused text field in the way.
    fn hover_may_focus(&self, tx: &Tx) -> bool {
        self.settings.interface.focus_follows_mouse
            && self.window_focused
            && self.panel.is_none()
            && !self.pointer_busy(tx)
            && !self.in_copy_mode()
            && !tx.text_focused()
            && !self
                .active_terminal()
                .is_some_and(|term| term.search.is_some())
    }

    /// A button is held or a pointer gesture is under way: a press, a terminal selection or
    /// forwarded mouse gesture, or a divider, floating layer, slot or tab and pane drag.
    fn pointer_busy(&self, tx: &Tx) -> bool {
        tx.pressing()
            || self.drag.is_some()
            || self.layer_drag.is_some()
            || self.slot_drag.is_some()
            || self.rearrange.gesture.is_some()
            || self
                .terminals
                .values()
                .any(|term| term.selecting || term.mouse.is_some())
    }

    /// A pane's delayed hover report. An enter focuses the pane as a click on it would, with
    /// the one `session.focus_block` request, when the pointer moved into it; nothing is sent
    /// for the focused pane, and no state is applied ahead of the server. It sends no terminal
    /// input and clears no selection. Like a click, a focus it asks for ends a focus history
    /// walk; a hover that asks for nothing leaves the walk alone.
    fn pane_hovered(&mut self, key: &(HostId, String), inside: bool, tx: &mut Tx) {
        let moved = self.pane_follow.moved.as_ref() == Some(key);
        if !inside {
            if moved {
                self.pane_follow.moved = None;
            }
            tx.live_only();
            return;
        }
        if !moved || !self.hover_may_focus(tx) || self.focused_key().as_ref() == Some(key) {
            tx.live_only();
            return;
        }
        let Some(term) = self.terminals.get(key) else {
            tx.live_only();
            return;
        };
        let _ = term.connection.commands.focus();
        self.clear_focus_history_walk();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rex_rune::{
        chrome_theme::BUILTINS,
        color::{contrast, luminance},
    };

    /// `text` on `body` under the veil, composited in linear light.
    fn veiled(text: u32, body: u32) -> f32 {
        let a = veil_alpha(body);
        let (text, body) = (luminance(text), luminance(body));
        let text = (1. - a) * text + a * body;
        (text.max(body) + 0.05) / (text.min(body) + 0.05)
    }

    #[test]
    fn default_text_at_seven_to_one_keeps_four_and_a_half_under_the_veil() {
        // The floor itself, on the two polarities' extremes.
        for (text, body) in [(0x000000, 0xffffff), (0xffffff, 0x000000)] {
            assert!(veiled(text, body) >= 4.5);
        }
        // The weakest veiled default text on each polarity, with what it was before.
        let mut weakest: [Option<(&str, f32, f32)>; 2] = [None; 2];
        let (mut checked, mut below) = (0, 0);
        for builtin in BUILTINS.iter() {
            let theme = builtin.theme();
            let (Some(text), Some(body)) = (theme.foreground, theme.background) else {
                continue;
            };
            let (plain, dim) = (contrast(text, body), veiled(text, body));
            assert!(dim < plain, "{}: the veil dims", builtin.name);
            if plain >= 7. {
                assert!(dim >= 4.5, "{}: {plain:.2} fell to {dim:.2}", builtin.name);
            } else {
                below += 1;
            }
            let slot = &mut weakest[usize::from(is_light(body))];
            if slot.is_none_or(|(_, _, least)| dim < least) {
                *slot = Some((builtin.name, plain, dim));
            }
            checked += 1;
        }
        assert!(
            checked > 40,
            "the built-in terminal themes declare their text"
        );
        for (polarity, weakest) in ["dark", "light"].into_iter().zip(weakest) {
            let (name, plain, dim) = weakest.expect("both polarities are built in");
            eprintln!("weakest veiled {polarity} default text: {name} {plain:.2}:1 -> {dim:.2}:1");
        }
        eprintln!("{checked} themes checked, {below} below 7:1 before the veil");
    }
}

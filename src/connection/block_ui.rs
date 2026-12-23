//! Which blocks this client can draw in a terminal pane.
//!
//! Rex API 64 adds `ui` to view and list blocks: the kinds of user interface a block
//! presents, in its preferred order, where `"terminal"` means the block serves the
//! terminal data stream and the terminal renderer's methods and events. Servers that
//! predate the field send an empty list; for those, only blocks made by the terminal
//! creator are terminals, as before.
//!
//! Classification is deliberately separate from the terminal creator's own features
//! (activity, ports, Program Resume, clipboard copies and titles): those methods and
//! events are still the terminal creator's alone, while any terminal-UI block gets the
//! same renderer and data stream.
use super::activity;
use rexrs::api::session;

/// The user-interface kind this client renders: a Ghostty terminal grid and data stream.
pub const TERMINAL_UI: &str = "terminal";

/// What this client can do with a block's user interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockUi {
    /// The block presents the terminal interface and is drawn in a pane.
    Terminal,
    /// The block presents no interface this client knows, or none at all.
    Unsupported,
}

impl BlockUi {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Terminal)
    }
}

/// Classify a block from its `ui` kinds and creator name.
///
/// A non-empty `ui` lists the block's interfaces in preference order: skip kinds this
/// client does not know and use `terminal` when present. An empty or absent `ui` comes
/// from a server older than API 64, or from a block that presents no interface; in that
/// case only the terminal creator is a terminal. Unknown values and a list of only
/// unknown kinds are unsupported, never guessed at.
pub fn classify(ui: &[String], creator_name: Option<&str>) -> BlockUi {
    let terminal = ui.iter().any(|kind| kind == TERMINAL_UI)
        || (ui.is_empty() && creator_name == Some(activity::TERMINAL));
    if terminal {
        BlockUi::Terminal
    } else {
        BlockUi::Unsupported
    }
}

/// The block metadata fields that decide its interface, for view and list block types.
pub trait BlockUiExt {
    fn ui_kinds(&self) -> &[String];
    fn creator(&self) -> Option<&str>;

    fn block_ui(&self) -> BlockUi {
        classify(self.ui_kinds(), self.creator())
    }

    fn is_terminal_ui(&self) -> bool {
        self.block_ui().is_terminal()
    }

    /// Whether the block was made by the terminal creator itself.
    fn is_terminal_creator(&self) -> bool {
        self.creator() == Some(activity::TERMINAL)
    }
}

/// Build the request for one of the terminal renderer's standard methods (`resize`,
/// `set_theme`, `reset`, `clear`).
///
/// A block made by the terminal creator answers the terminal creator's full method name.
/// A plugin block that presents the terminal UI provides the same methods itself, so the
/// request goes through `block.method` with the short name: a full method name belongs to
/// the block's creator, and the terminal creator's methods are refused with `conflict` on
/// another creator's block.
pub fn terminal_request(
    session: &str,
    block: &str,
    method: &str,
    args: serde_json::Value,
    terminal_creator: bool,
) -> (String, serde_json::Value) {
    if terminal_creator {
        (
            format!("{}.{method}", activity::TERMINAL),
            serde_json::json!({"session_id": session, "block_id": block, "args": args}),
        )
    } else {
        (
            "block.method".into(),
            serde_json::json!({
                "session_id": session,
                "block_id": block,
                "method": method,
                "args": args,
            }),
        )
    }
}

impl BlockUiExt for session::LayerBlock {
    fn ui_kinds(&self) -> &[String] {
        &self.ui
    }

    fn creator(&self) -> Option<&str> {
        self.creator_name.as_deref()
    }
}

impl BlockUiExt for session::Block {
    fn ui_kinds(&self) -> &[String] {
        &self.ui
    }

    fn creator(&self) -> Option<&str> {
        self.creator_name.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(kinds: &[&str]) -> Vec<String> {
        kinds.iter().map(|kind| (*kind).to_owned()).collect()
    }

    #[test]
    fn terminal_present_is_renderable_for_any_creator() {
        assert_eq!(
            classify(&kinds(&["terminal"]), Some("com.superlogical.fs")),
            BlockUi::Terminal
        );
        assert_eq!(
            classify(&kinds(&["terminal"]), Some("com.superlogical.viewer")),
            BlockUi::Terminal
        );
        assert_eq!(classify(&kinds(&["terminal"]), None), BlockUi::Terminal);
    }

    #[test]
    fn terminal_among_multiple_kinds_is_renderable_in_preference_order() {
        assert_eq!(
            classify(
                &kinds(&["graphics", "terminal", "web"]),
                Some("com.example.plugin")
            ),
            BlockUi::Terminal
        );
    }

    #[test]
    fn only_unknown_kinds_are_unsupported() {
        assert_eq!(
            classify(&kinds(&["graphics", "web"]), Some("com.example.plugin")),
            BlockUi::Unsupported
        );
        assert_eq!(
            classify(&kinds(&["terminal-ish"]), Some(activity::TERMINAL)),
            BlockUi::Unsupported
        );
    }

    #[test]
    fn non_terminal_ui_list_is_unsupported_even_for_terminal_creator() {
        assert_eq!(
            classify(&kinds(&["graphics"]), Some(activity::TERMINAL)),
            BlockUi::Unsupported
        );
    }

    #[test]
    fn empty_or_absent_ui_falls_back_to_creator() {
        assert_eq!(classify(&[], Some(activity::TERMINAL)), BlockUi::Terminal);
        assert_eq!(
            classify(&[], Some("com.superlogical.fs")),
            BlockUi::Unsupported
        );
        assert_eq!(classify(&[], None), BlockUi::Unsupported);
    }

    #[test]
    fn list_blocks_use_the_same_classification() {
        let block = session::Block {
            creator_name: Some("com.example.plugin".into()),
            ui: kinds(&["terminal"]),
            ..Default::default()
        };
        assert!(block.is_terminal_ui());

        let layer = session::LayerBlock {
            creator_name: Some(activity::TERMINAL.into()),
            ..Default::default()
        };
        assert!(layer.is_terminal_ui());

        let unsupported = session::LayerBlock {
            creator_name: Some("com.example.plugin".into()),
            ui: kinds(&["graphics"]),
            ..Default::default()
        };
        assert_eq!(unsupported.block_ui(), BlockUi::Unsupported);
    }

    #[test]
    fn standard_terminal_requests_use_full_name_or_block_method() {
        let args = serde_json::json!({"columns": 80, "rows": 24});
        let (method, payload) = terminal_request("session:s", "block:b", "resize", args, true);
        assert_eq!(method, "com.superlogical.terminal.resize");
        assert_eq!(
            payload,
            serde_json::json!({
                "session_id": "session:s",
                "block_id": "block:b",
                "args": {"columns": 80, "rows": 24}
            })
        );

        let (method, payload) = terminal_request(
            "session:s",
            "block:b",
            "set_theme",
            serde_json::json!({"foreground": "#fff"}),
            false,
        );
        assert_eq!(method, "block.method");
        assert_eq!(
            payload,
            serde_json::json!({
                "session_id": "session:s",
                "block_id": "block:b",
                "method": "set_theme",
                "args": {"foreground": "#fff"}
            })
        );
    }

    #[test]
    fn terminal_creator_blocks_are_distinguished_from_plugins() {
        let terminal = session::LayerBlock {
            creator_name: Some(activity::TERMINAL.into()),
            ui: kinds(&["terminal"]),
            ..Default::default()
        };
        assert!(terminal.is_terminal_ui());
        assert!(terminal.is_terminal_creator());

        let plugin = session::LayerBlock {
            creator_name: Some("com.superlogical.fs".into()),
            ui: kinds(&["terminal"]),
            ..Default::default()
        };
        assert!(plugin.is_terminal_ui());
        assert!(!plugin.is_terminal_creator());
    }
}

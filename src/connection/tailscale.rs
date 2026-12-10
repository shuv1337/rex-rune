//! Built-in Tailscale changes a person asks for on Settings -> Server: turning it on or off,
//! choosing whether tailnet members may connect, asking for a sign-in link and signing out.
//!
//! Each change is one detached request on the connection it was asked on. It is never sent on
//! another connection epoch, never retried, and a host has at most one in flight. The reply's
//! Tailscale status replaces the cached one at once, and `server.status` is read again so the
//! listeners follow. A refusal is reported and leaves the control connection up. Rex accepts
//! these methods only over its own Unix socket (directly or through an SSH forward of it); the
//! front end offers them only there.
use super::server_info::{self, ServerInfo};
use crate::transport::Client;
use rexrs::api::{
    Method,
    server::{Tailscale, TailscaleDisable, TailscaleEnable, TailscaleLogin, TailscaleLogout},
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// `server.tailscale.login` and `server.tailscale.logout` wait up to 10 seconds for Tailscale.
pub const TIMEOUT: Duration = Duration::from_secs(12);
/// Longest server-supplied text shown, in characters.
const MAX_TEXT: usize = 240;
const MAX_AUTH_URL: usize = 2048;

/// One change to built-in Tailscale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TailscaleAction {
    /// Turn it on, or, while it is on, change only who may connect.
    Enable {
        allow_tailnet_members: bool,
        outbound: Option<bool>,
    },
    /// Turn it off, keeping its sign-in.
    Disable,
    /// Ask Tailscale for a sign-in link.
    Login,
    /// Sign out, which also turns it off.
    Logout,
}

impl TailscaleAction {
    pub fn method(&self) -> &'static str {
        match self {
            Self::Enable { .. } => TailscaleEnable::NAME,
            Self::Disable => TailscaleDisable::NAME,
            Self::Login => TailscaleLogin::NAME,
            Self::Logout => TailscaleLogout::NAME,
        }
    }

    /// The request's payload, as the generated types serialize it.
    pub fn payload(&self) -> Value {
        match self {
            Self::Enable {
                allow_tailnet_members,
                outbound,
            } => {
                let mut enable = TailscaleEnable::new(*allow_tailnet_members);
                if let Some(outbound) = outbound {
                    enable = enable.outbound(*outbound);
                }
                json!(enable)
            }
            Self::Disable => json!(TailscaleDisable::new()),
            Self::Login => json!(TailscaleLogin::new()),
            Self::Logout => json!(TailscaleLogout::new()),
        }
    }

    /// What failed, as the start of a sentence. `was_off` is the state the change was asked from.
    fn failed(&self, was_off: bool) -> &'static str {
        match self {
            Self::Enable { .. } if was_off => "Could not turn on built-in Tailscale",
            Self::Enable { .. } => "Could not change tailnet member access",
            Self::Disable => "Could not turn off built-in Tailscale",
            Self::Login => "Could not get a Tailscale sign-in link",
            Self::Logout => "Could not sign out of Tailscale",
        }
    }
}

/// Built-in Tailscale's state, as `Tailscale::state` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// `disabled`, or `off` from older servers.
    Off,
    /// `starting`, and any state this client does not know, as the API asks.
    Starting,
    NeedsLogin,
    NeedsApproval,
    Running,
}

impl Phase {
    pub fn of(tailscale: &Tailscale) -> Self {
        match tailscale.state.as_str() {
            "disabled" | "off" => Self::Off,
            "needs_login" => Self::NeedsLogin,
            "needs_machine_approval" => Self::NeedsApproval,
            "running" => Self::Running,
            _ => Self::Starting,
        }
    }

    pub fn is_on(self) -> bool {
        self != Self::Off
    }
}

/// `text` with control and invisible formatting characters removed, whitespace collapsed and
/// its length bounded, for showing server-supplied words.
pub fn display(text: &str) -> String {
    super::perform::sanitize_text(text, MAX_TEXT)
}

/// Characters that could hide or reorder what a link shows.
fn hidden(c: char) -> bool {
    c.is_control()
        || c.is_whitespace()
        || matches!(
            c,
            '\u{061c}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0000}'..='\u{e007f}'
        )
}

/// A sign-in link fit to open or copy: `https`, with a host, no credentials and nothing hidden.
pub fn auth_url(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > MAX_AUTH_URL || raw.chars().any(hidden) {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    // What the parser had to repair (`https:///a` names host `a`) is not what Rex sent.
    let repaired = url.as_str() != raw && url.as_str() != format!("{raw}/");
    (!repaired
        && url.scheme() == "https"
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.to_string())
}

/// The sign-in link to offer: only while Tailscale needs a sign-in, and only a valid one.
pub fn sign_in_link(tailscale: &Tailscale) -> Option<String> {
    (Phase::of(tailscale) == Phase::NeedsLogin)
        .then_some(tailscale.auth_url.as_deref())
        .flatten()
        .and_then(auth_url)
}

/// What `server.status` says about built-in Tailscale, when it says anything.
pub fn reported(info: &ServerInfo) -> Option<&Tailscale> {
    info.process.reported()?.tailscale.as_ref()
}

/// A finished change.
#[derive(Debug)]
pub enum Reply {
    /// The raw response.
    Answered(String),
    TimedOut,
    /// The connection went away first.
    Lost,
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Applied(Tailscale),
    Refused { code: String, message: String },
    Unreadable,
}

fn outcome(text: &str) -> Outcome {
    let Ok(mut response) = serde_json::from_str::<Value>(text) else {
        return Outcome::Unreadable;
    };
    let error = &response["error"];
    if !error.is_null() {
        // Rex refuses these over TCP and Tailscale with status 403, whatever the code says.
        let code = match error["code"].as_str() {
            _ if error["status"].as_u64() == Some(403) => "forbidden".into(),
            Some(code) if !code.trim().is_empty() => display(code),
            _ => "error".into(),
        };
        return Outcome::Refused {
            code,
            message: display(error["message"].as_str().unwrap_or_default()),
        };
    }
    serde_json::from_value(response["payload"]["tailscale"].take())
        .map_or(Outcome::Unreadable, Outcome::Applied)
}

/// Why the server said no, in words a person can act on.
fn refusal(code: &str, message: &str) -> String {
    let explained = match code {
        "forbidden" => Some(
            "Rex accepts built-in Tailscale changes only over its own Unix socket, on its machine or over SSH",
        ),
        "not_supported" => Some("this Rex server cannot run built-in Tailscale"),
        _ => None,
    };
    match (explained, message.is_empty()) {
        (Some(explained), _) => explained.into(),
        (None, true) => format!("Rex returned {code}"),
        (None, false) => format!("{code}: {}", message.trim_end_matches('.')),
    }
}

/// The calm line Settings shows after a change went through.
fn applied(tailscale: &Tailscale) -> String {
    let now = match Phase::of(tailscale) {
        Phase::Off => "off",
        Phase::Starting => "starting",
        Phase::NeedsLogin if sign_in_link(tailscale).is_some() => {
            "waiting for you to sign in; open the sign-in link to continue"
        }
        Phase::NeedsLogin => "waiting for a sign-in link",
        Phase::NeedsApproval => "waiting for a tailnet admin to approve this device",
        Phase::Running => "running",
    };
    let members = if tailscale.allow_tailnet_members {
        "Tailnet members may connect."
    } else {
        "Only the signed-in account may connect."
    };
    format!("Done. Built-in Tailscale is {now}. {members}")
}

struct InFlight {
    action: TailscaleAction,
    was_off: bool,
    reply: oneshot::Receiver<String>,
    deadline: Instant,
}

/// The change in flight on one connection. A new connection starts with a new one.
#[derive(Default)]
pub(super) struct Writer {
    in_flight: Option<InFlight>,
}

impl Writer {
    pub fn in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    /// Send `action` if it was asked on this connection and nothing else is in flight. Only a
    /// failed send is an error.
    pub async fn start(
        &mut self,
        control: &mut Client,
        shared: &super::Shared,
        epoch: u64,
        action: TailscaleAction,
    ) -> rexrs::Result<()> {
        let (live, was_off) = {
            let m = shared.model.lock().expect("host model");
            (
                m.connection_epoch,
                reported(&m.server_info).map(|t| !Phase::of(t).is_on()),
            )
        };
        let refused = if epoch != live {
            Some("Not sent: the connection changed. Review built-in Tailscale again.")
        } else if self.in_flight.is_some() {
            Some("Not sent: another built-in Tailscale change is still waiting for Rex.")
        } else if was_off.is_none() {
            Some("Not sent: this server does not report built-in Tailscale.")
        } else {
            None
        };
        if let Some(refused) = refused {
            shared.update(|m| {
                m.notice = Some(refused.into());
                if epoch == m.connection_epoch {
                    m.tailscale_result = Some(refused.into());
                }
            });
            return Ok(());
        }
        let reply = control
            .transport()
            .detach(action.method(), action.payload())
            .await?;
        self.in_flight = Some(InFlight {
            action,
            was_off: was_off.unwrap_or(false),
            reply,
            deadline: Instant::now() + TIMEOUT,
        });
        shared.update(|m| {
            m.tailscale_in_flight = true;
            m.tailscale_result = None;
        });
        Ok(())
    }

    /// Wait for the change in flight to answer or time out. Cancel-safe: dropping this leaves
    /// it in flight.
    pub async fn finished(&mut self) -> (TailscaleAction, bool, Reply) {
        let Some(change) = &mut self.in_flight else {
            return std::future::pending().await;
        };
        let deadline = tokio::time::Instant::from_std(change.deadline);
        let reply = match tokio::time::timeout_at(deadline, &mut change.reply).await {
            Ok(Ok(text)) => Reply::Answered(text),
            Ok(Err(_)) => Reply::Lost,
            Err(_) => Reply::TimedOut,
        };
        let change = self.in_flight.take().expect("change in flight");
        (change.action, change.was_off, reply)
    }
}

/// Record a finished change: apply the status it returned, or say why it did not go through.
/// Either way, read `server.status` again, since Rex may have moved on.
pub(super) async fn record(
    control: &mut Client,
    shared: &super::Shared,
    reads: &mut server_info::Reader,
    (action, was_off, reply): (TailscaleAction, bool, Reply),
) -> rexrs::Result<()> {
    let failed = action.failed(was_off);
    let (result, notice, status) = match reply {
        Reply::Answered(text) => match outcome(&text) {
            Outcome::Applied(tailscale) => (applied(&tailscale), None, Some(tailscale)),
            Outcome::Refused { code, message } => {
                let line = format!(
                    "{failed}: {}. Nothing was retried.",
                    refusal(&code, &message)
                );
                (line.clone(), Some(line), None)
            }
            Outcome::Unreadable => {
                let line = format!(
                    "{failed}: Rex answered in a form this client cannot read. Check Settings before trying again."
                );
                (line.clone(), Some(line), None)
            }
        },
        Reply::TimedOut => {
            let line = format!(
                "{failed}: Rex did not answer within {} seconds. It may still finish; check Settings before trying again. Nothing was retried.",
                TIMEOUT.as_secs()
            );
            (line.clone(), Some(line), None)
        }
        Reply::Lost => {
            let line = format!("{failed}: the connection dropped first. Nothing was retried.");
            (line.clone(), Some(line), None)
        }
    };
    shared.update(|m| {
        m.tailscale_in_flight = false;
        m.tailscale_result = Some(result);
        if let Some(notice) = notice {
            m.notice = Some(notice);
        }
        if let Some(tailscale) = status {
            m.server_info.tailscale_changed(tailscale);
        }
    });
    reads.reread_status(control).await
}

/// A change asked for while the host has no connection is never queued for the next one.
pub(super) fn reject(shared: &super::Shared, in_backoff: bool) {
    let line = if in_backoff {
        "Built-in Tailscale change not sent while disconnected. Try again after reconnecting."
    } else {
        "Built-in Tailscale change not sent: the connection dropped first. Nothing was retried."
    };
    shared.update(|m| {
        m.notice = Some(line.into());
        m.tailscale_result = Some(line.into());
        m.tailscale_in_flight = false;
    });
}

/// The connection ended with a change still in flight: its outcome is unknown.
pub(super) fn connection_lost(shared: &super::Shared) {
    shared.update(|m| {
        if m.tailscale_in_flight {
            let line = "Built-in Tailscale change not confirmed: the connection dropped first. Check Settings after reconnecting. Nothing was retried.";
            m.tailscale_in_flight = false;
            m.tailscale_result = Some(line.into());
            m.notice = Some(line.into());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tailscale(state: &str) -> Tailscale {
        Tailscale {
            state: state.into(),
            ..Default::default()
        }
    }

    #[test]
    fn payloads_use_the_generated_wire_names_and_keep_reported_choices() {
        let enable = TailscaleAction::Enable {
            allow_tailnet_members: true,
            outbound: Some(true),
        };
        assert_eq!(enable.method(), "server.tailscale.enable");
        assert_eq!(
            enable.payload(),
            json!({"allow_tailnet_members": true, "outbound": true})
        );
        let enable = TailscaleAction::Enable {
            allow_tailnet_members: false,
            outbound: None,
        };
        assert_eq!(enable.payload(), json!({"allow_tailnet_members": false}));
        for (action, method) in [
            (TailscaleAction::Disable, "server.tailscale.disable"),
            (TailscaleAction::Login, "server.tailscale.login"),
            (TailscaleAction::Logout, "server.tailscale.logout"),
        ] {
            assert_eq!(action.method(), method);
            assert_eq!(action.payload(), json!({}));
        }
    }

    #[test]
    fn phases_follow_the_api_and_unknown_states_count_as_starting() {
        for (state, phase) in [
            ("disabled", Phase::Off),
            ("off", Phase::Off),
            ("starting", Phase::Starting),
            ("needs_login", Phase::NeedsLogin),
            ("needs_machine_approval", Phase::NeedsApproval),
            ("running", Phase::Running),
            ("future", Phase::Starting),
            ("", Phase::Starting),
        ] {
            assert_eq!(Phase::of(&tailscale(state)), phase, "{state}");
            assert_eq!(phase.is_on(), phase != Phase::Off);
        }
    }

    #[test]
    fn only_plain_https_sign_in_links_are_offered() {
        assert_eq!(
            auth_url("https://login.tailscale.com/a/1a2b3c").as_deref(),
            Some("https://login.tailscale.com/a/1a2b3c")
        );
        assert_eq!(
            auth_url("https://headscale.example.org/register/abc?x=1").as_deref(),
            Some("https://headscale.example.org/register/abc?x=1")
        );
        for bad in [
            "",
            "http://login.tailscale.com/a/1",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,hi",
            "https://user@login.tailscale.com/a/1",
            "https://user:pass@login.tailscale.com/a/1",
            "https://:pass@login.tailscale.com/a/1",
            "https:///a/1",
            "https://login.tailscale.com/a/1\n",
            "https://login.tailscale.com/a/\u{7}1",
            "https://login.tailscale.com/a/\u{202e}1",
            "https://login.tailscale.com/a/\u{200b}1",
            " https://login.tailscale.com/a/1",
            "https://login.tailscale.com/a/ 1",
            "login.tailscale.com/a/1",
        ] {
            assert_eq!(auth_url(bad), None, "{bad:?}");
        }
        assert_eq!(
            auth_url(&format!("https://login.tailscale.com/{}", "a".repeat(3000))),
            None
        );
        // Offered only while a sign-in is needed.
        let mut t = tailscale("running");
        t.auth_url = Some("https://login.tailscale.com/a/1".into());
        assert_eq!(sign_in_link(&t), None);
        t.state = "needs_login".into();
        assert_eq!(
            sign_in_link(&t).as_deref(),
            Some("https://login.tailscale.com/a/1")
        );
        t.auth_url = Some("http://login.tailscale.com/a/1".into());
        assert_eq!(sign_in_link(&t), None);
        t.auth_url = None;
        assert_eq!(sign_in_link(&t), None);
    }

    #[test]
    fn server_words_are_stripped_and_bounded() {
        assert_eq!(
            display("listener\u{1b}[31m failed\n\u{202e}here"),
            "listener[31m failed here"
        );
        assert!(display(&"x".repeat(1000)).chars().count() <= MAX_TEXT);
    }

    #[test]
    fn replies_become_status_or_explained_refusals() {
        let ok = json!({"type":"response","id":"detached:1","payload":{"tailscale":
            {"state":"running","allow_tailnet_members":true,"tags":["tag:rex"]}}});
        let Outcome::Applied(t) = outcome(&ok.to_string()) else {
            panic!("applied");
        };
        assert_eq!(
            (t.state.as_str(), t.allow_tailnet_members),
            ("running", true)
        );
        assert_eq!(
            applied(&t),
            "Done. Built-in Tailscale is running. Tailnet members may connect."
        );
        for (error, code, words) in [
            (
                json!({"code":"forbidden","status":403,"message":"nope"}),
                "forbidden",
                "only over its own Unix socket",
            ),
            (
                json!({"status":403,"message":"nope"}),
                "forbidden",
                "only over its own Unix socket",
            ),
            (
                json!({"code":"not_supported","status":400,"message":"x"}),
                "not_supported",
                "cannot run built-in Tailscale",
            ),
            (
                json!({"code":"conflict","status":409,"message":"shutting\u{1b} down."}),
                "conflict",
                "conflict: shutting down",
            ),
            (
                json!({"code":"bad_request","status":400,"message":""}),
                "bad_request",
                "Rex returned bad_request",
            ),
        ] {
            let response = json!({"type":"response","id":"detached:1","error":error});
            let Outcome::Refused { code: got, message } = outcome(&response.to_string()) else {
                panic!("refused");
            };
            assert_eq!(got, code);
            let line = refusal(&got, &message);
            assert!(line.contains(words), "{line}");
            assert!(!line.chars().any(char::is_control));
        }
        assert_eq!(outcome("not json"), Outcome::Unreadable);
        assert_eq!(
            outcome(&json!({"type":"response","payload":{}}).to_string()),
            Outcome::Unreadable
        );
    }
}

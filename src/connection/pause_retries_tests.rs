//! Paused automatic retries for `ssh://` hosts (#506): how often `ssh` runs, counted through a
//! fake one, since each run can prompt a hardware key.
use super::ssh_agent_tests::{accept_unix, spawn_with_fake_ssh, wait_for};
use super::*;
use tokio::net::UnixListener;

/// Longer than the 2 s before a first automatic retry.
const PAST_A_RETRY: Duration = Duration::from_millis(2600);
const LIMIT: Duration = Duration::from_secs(8);

struct Fixture {
    dir: tempfile::TempDir,
    host: HostConnection,
}

impl Fixture {
    /// A host whose `ssh` notes each lookup and then runs `body`.
    fn new(auto_retry: AutoRetry, body: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let lookups = dir.path().join("lookups");
        let ssh = crate::ssh::fake_tool::write(
            &dir.path().join("ssh"),
            &format!(
                r#"#!/bin/sh
forward=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "-L" ]; then forward="${{arg%%:*}}"; fi
  prev="$arg"
done
if [ -z "$forward" ]; then echo lookup >> '{}'; fi
{body}
"#,
                lookups.display()
            ),
        );
        let host = spawn_with_fake_ssh(
            "ssh://tester@touch-key",
            ssh,
            None,
            dir.path().join("tunnels"),
            auto_retry,
        );
        Self { dir, host }
    }

    /// One attempt stops at its first failed lookup, so this counts attempts.
    fn attempts(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("lookups"))
            .map_or(0, |calls| calls.lines().count())
    }

    fn send(&self, command: HostCommand) {
        self.host.commands.send(command).unwrap();
    }

    async fn until(&self, ready: impl Fn(&HostModel) -> bool) {
        wait_for(LIMIT, || ready(&self.host.model.lock().unwrap())).await;
    }

    async fn stays_at(&self, attempts: usize) {
        tokio::time::sleep(PAST_A_RETRY).await;
        assert_eq!(self.attempts(), attempts, "ssh ran without being asked");
        assert!(self.host.model.lock().unwrap().awaits_retry());
    }
}

const REFUSED: &str = "sleep 0.3
echo 'tester@touch-key: Permission denied (publickey).' >&2
exit 255";

#[tokio::test]
async fn a_paused_ssh_host_tries_once_per_request_and_retries_again_once_resumed() {
    let f = Fixture::new(AutoRetry::Paused, REFUSED);
    f.until(HostModel::awaits_retry).await;
    assert_eq!(f.attempts(), 1);
    {
        let model = f.host.model.lock().unwrap();
        assert_eq!(model.ssh_problem, Some(crate::ssh::Problem::AuthFailed));
        let line = model.status_line();
        assert!(line.starts_with("Automatic retries paused. Press Retry to connect. Last error: "));
        assert!(line.contains("Permission denied"), "{line}");
    }
    f.stays_at(1).await;

    // An agent that starts answering retries every other host that failed to sign in.
    f.send(HostCommand::SshAgent {
        socket: None,
        wake_auth_retry: true,
    });
    f.stays_at(1).await;

    // Retry makes one attempt. Pressing it again while that one connects adds none.
    f.send(HostCommand::Reconnect);
    f.until(|m| !m.retries_paused).await;
    f.send(HostCommand::Reconnect);
    f.send(HostCommand::Reconnect);
    f.until(HostModel::awaits_retry).await;
    f.stays_at(2).await;
    f.send(HostCommand::Reconnect);
    wait_for(LIMIT, || f.attempts() == 3).await;
    f.until(HostModel::awaits_retry).await;

    // Resuming connects at once and then keeps trying by itself.
    let resumed = Instant::now();
    f.send(HostCommand::PauseRetries(false));
    wait_for(LIMIT, || f.attempts() == 4).await;
    assert!(resumed.elapsed() < Duration::from_secs(1));
    wait_for(LIMIT, || f.attempts() == 5).await;

    // Pausing during an attempt lets it finish and stops there.
    f.send(HostCommand::PauseRetries(true));
    f.until(HostModel::awaits_retry).await;
    f.stays_at(5).await;
}

#[tokio::test]
async fn pausing_between_automatic_retries_stops_them() {
    let f = Fixture::new(AutoRetry::On, REFUSED);
    f.until(|m| m.status.starts_with("Disconnected")).await;
    assert!(!f.host.model.lock().unwrap().awaits_retry());
    f.send(HostCommand::PauseRetries(true));
    f.until(HostModel::awaits_retry).await;
    f.stays_at(1).await;
}

#[tokio::test]
async fn a_paused_host_waits_at_launch_and_after_its_connection_drops() {
    let dir = tempfile::tempdir().unwrap();
    let server_sock = dir.path().join("rex.sock");
    let listener = UnixListener::bind(&server_sock).unwrap();
    let drops = Arc::new(tokio::sync::Notify::new());
    let dropped = drops.clone();
    let server = tokio::spawn(async move {
        loop {
            let mut ws = accept_unix(&listener).await;
            let _hello = ws.next().await;
            for reply in [
                json!({
                    "type": "welcome", "protocol": "rex.control.v1", "api_revision": 13,
                    "limits": {"max_message_bytes": 65536},
                    "client": {"id": "client:touch", "reconnect_token": "tok"}
                }),
                json!({"type": "response", "id": Value::Null, "seq": 1, "payload": boot()}),
            ] {
                let mut reply = reply;
                if reply["type"] == "response" {
                    let request = ws.next().await.unwrap().unwrap();
                    let request: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
                    reply["id"] = request["id"].clone();
                }
                ws.send(Message::Text(reply.to_string().into()))
                    .await
                    .unwrap();
            }
            // Read until told to drop, or until the client leaves.
            tokio::select! {
                () = dropped.notified() => {}
                () = async { while let Some(Ok(_)) = ws.next().await {} } => {}
            }
        }
    });
    let f = Fixture::new(
        AutoRetry::PausedUntilAsked,
        &format!(
            r#"if [ -n "$forward" ]; then
  ln -sf '{}' "$forward"
  exec cat
fi
printf 'sock /run/rex/server.sock\n'"#,
            server_sock.display()
        ),
    );
    let lookups = |host: &Fixture| host.attempts();

    // Not the host in front at launch: nothing runs until it is asked for.
    f.until(HostModel::awaits_retry).await;
    f.stays_at(0).await;
    assert_eq!(
        f.host.model.lock().unwrap().status_line(),
        "Automatic retries paused. Press Retry to connect."
    );
    f.send(HostCommand::Reconnect);
    connected(&f.host).await;
    let once = lookups(&f);
    assert!(once > 0);
    assert!(!f.host.model.lock().unwrap().awaits_retry());

    // A dropped connection waits for Retry.
    drops.notify_one();
    f.until(HostModel::awaits_retry).await;
    f.stays_at(once).await;

    // Resuming brings it back at once, and pausing leaves the live connection alone.
    f.send(HostCommand::PauseRetries(false));
    connected(&f.host).await;
    let epoch = f.host.model.lock().unwrap().connection_epoch;
    f.send(HostCommand::PauseRetries(true));

    // Reconnect host while connected is one request: it does not end in the paused state.
    f.send(HostCommand::Reconnect);
    f.until(|m| m.connected && m.connection_epoch == epoch + 1)
        .await;
    assert_eq!(lookups(&f), once * 3);
    drops.notify_one();
    f.until(HostModel::awaits_retry).await;
    f.stays_at(once * 3).await;
    server.abort();
}

#[tokio::test]
async fn only_ssh_hosts_can_pause_automatic_retries() {
    let dir = tempfile::tempdir().unwrap();
    let host = HostConnection::spawn_with_prompts(
        format!("unix://{}", dir.path().join("missing.sock").display()),
        None,
        None,
        None,
        false,
        None,
        "test".into(),
        None,
        false,
        transport::DialContext::direct(),
        AutoRetry::PausedUntilAsked,
    );
    wait_for(LIMIT, || {
        let model = host.model.lock().unwrap();
        model.status.starts_with("Disconnected")
    })
    .await;
    host.commands.send(HostCommand::PauseRetries(true)).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!host.model.lock().unwrap().awaits_retry());
}

#[tokio::test]
async fn a_dropped_port_forward_waits_for_retry_while_paused() {
    use crate::{ports::PortForwardState, ssh::forward::Forward};
    use tokio::sync::{oneshot, watch};

    let dir = tempfile::tempdir().unwrap();
    let runs = dir.path().join("runs");
    let program = crate::ssh::fake_tool::write(
        &dir.path().join("ssh"),
        &format!(
            "#!/bin/sh\necho run >> '{}'\necho 'Connection refused' >&2\nexit 255\n",
            runs.display()
        ),
    );
    let count = || std::fs::read_to_string(&runs).unwrap().lines().count();
    let (paused, watching) = watch::channel(true);
    let forward = |program: PathBuf| Forward {
        target: crate::ssh::Target::parse("ssh://fixture").unwrap().unwrap(),
        program,
        agent: watch::channel(None).1,
        paused: watching.clone(),
        remote: 4321,
    };
    let (_stop, stopped) = oneshot::channel();
    let result = tokio::time::timeout(LIMIT, forward(program.clone()).run(stopped, |_| {}));
    assert_eq!(result.await.unwrap(), Some("Automatic retries paused"));
    assert_eq!(count(), 1);

    // Pausing while a forward waits for its own next try ends that wait.
    paused.send_replace(false);
    let (_stop, stopped) = oneshot::channel();
    let report = |state| {
        if matches!(state, PortForwardState::Reconnecting { .. }) {
            paused.send_replace(true);
        }
    };
    let result = tokio::time::timeout(LIMIT, forward(program).run(stopped, report));
    assert_eq!(result.await.unwrap(), Some("Automatic retries paused"));
    assert_eq!(count(), 2);
}

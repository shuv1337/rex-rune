use super::*;
use tailscale::TailscaleAction;

/// Welcome and a bootstrap whose status reports built-in Tailscale as `status` (none: left out).
async fn ready(ws: &mut WebSocketStream<TcpStream>, status: Option<Value>) {
    welcome(ws, 37).await;
    let request = next(ws).await;
    assert_eq!(request["method"], "session.bootstrap");
    let mut boot = serde_json::to_value(boot()).unwrap();
    boot["server_status"]["pid"] = json!(7);
    if let Some(status) = status {
        boot["server_status"]["tailscale"] = status;
    }
    reply(ws, &request, 1, boot).await;
}

fn status(state: &str, allow: bool) -> Value {
    json!({"state": state, "allow_tailnet_members": allow})
}

async fn answer(ws: &mut WebSocketStream<TcpStream>, request: &Value, tailscale: Value) {
    send(
        ws,
        json!({"type":"response","id":request["id"],"payload":{"tailscale":tailscale}}),
    )
    .await;
}

async fn barrier(ws: &mut WebSocketStream<TcpStream>) {
    let barrier = next(ws).await;
    assert_eq!(
        barrier["method"], "test.barrier",
        "nothing else was sent or retried"
    );
    reply(ws, &barrier, 2, json!({})).await;
}

fn send_barrier(host: &HostConnection) {
    host.commands
        .send(HostCommand::Request {
            method: "test.barrier".into(),
            payload: json!({}),
        })
        .unwrap();
}

fn change(host: &HostConnection, epoch: u64, action: TailscaleAction) {
    host.commands
        .send(HostCommand::Tailscale { epoch, action })
        .unwrap();
}

fn state(m: &HostModel) -> Option<String> {
    tailscale::reported(&m.server_info).map(|t| t.state.clone())
}

async fn settled(host: &HostConnection) -> HostModel {
    until(host, |m| {
        !m.tailscale_in_flight && m.tailscale_result.is_some()
    })
    .await;
    let mut m = host.model.lock().unwrap();
    let model = m.clone();
    m.tailscale_result = None;
    model
}

#[tokio::test]
async fn each_change_sends_one_request_applies_its_reply_and_refuses_overlap() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (hold, held) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let mut ws = accept(&listener, "rex.control.v1").await;
        ready(&mut ws, Some(status("disabled", true))).await;
        let enable = next(&mut ws).await;
        assert_eq!(enable["method"], "server.tailscale.enable");
        assert_eq!(
            enable["payload"],
            json!({"allow_tailnet_members": true, "outbound": true}),
            "the reported choices are kept"
        );
        assert!(enable["id"].as_str().unwrap().starts_with("detached:"));
        held.await.unwrap();
        answer(
            &mut ws,
            &enable,
            json!({"state":"running","allow_tailnet_members":true,"outbound":true,
                "https":{"state":"available","url":"https://rex.tail1234.ts.net"}}),
        )
        .await;
        for (method, reply) in [
            ("server.tailscale.enable", status("running", false)),
            ("server.tailscale.disable", status("disabled", false)),
            ("server.tailscale.enable", status("needs_login", false)),
            ("server.tailscale.login", {
                let mut s = status("needs_login", false);
                s["auth_url"] = json!("https://login.tailscale.com/a/1");
                s
            }),
            ("server.tailscale.logout", status("disabled", false)),
        ] {
            let request = next(&mut ws).await;
            assert_eq!(request["method"], method);
            answer(&mut ws, &request, reply).await;
        }
        barrier(&mut ws).await;
        assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
    });
    let host = HostConnection::spawn(endpoint, None, None, None, false, None);
    connected(&host).await;
    let epoch = host.model.lock().unwrap().connection_epoch;
    change(
        &host,
        epoch,
        TailscaleAction::Enable {
            allow_tailnet_members: true,
            outbound: Some(true),
        },
    );
    until(&host, |m| m.tailscale_in_flight).await;
    // A second change while the first waits is refused, never queued or sent.
    change(&host, epoch, TailscaleAction::Disable);
    until(&host, |m| {
        m.notice
            .as_deref()
            .is_some_and(|n| n.contains("still waiting"))
    })
    .await;
    assert!(host.model.lock().unwrap().tailscale_in_flight);
    host.model.lock().unwrap().tailscale_result = None;
    hold.send(()).unwrap();
    let m = settled(&host).await;
    assert_eq!(state(&m).as_deref(), Some("running"));
    let t = tailscale::reported(&m.server_info).unwrap();
    assert_eq!(t.outbound, Some(true));
    assert!(
        m.server_info.process.reported().unwrap().pid == Some(7),
        "only Tailscale changes"
    );
    assert!(
        m.tailscale_result
            .as_deref()
            .unwrap()
            .starts_with("Done. Built-in Tailscale is running.")
    );
    assert!(m.connected);

    let steps = [
        (
            TailscaleAction::Enable {
                allow_tailnet_members: false,
                outbound: None,
            },
            "running",
        ),
        (TailscaleAction::Disable, "disabled"),
        (
            TailscaleAction::Enable {
                allow_tailnet_members: false,
                outbound: None,
            },
            "needs_login",
        ),
        (TailscaleAction::Login, "needs_login"),
        (TailscaleAction::Logout, "disabled"),
    ];
    for (action, expected) in steps {
        let login = action == TailscaleAction::Login;
        change(&host, epoch, action);
        let m = settled(&host).await;
        assert_eq!(state(&m).as_deref(), Some(expected));
        if login {
            assert!(
                m.tailscale_result
                    .unwrap()
                    .contains("open the sign-in link")
            );
        }
    }
    send_barrier(&host);
    until(&host, |m| m.notice.is_none() && m.connected).await;
    drop(host);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn refusals_are_explained_sanitized_and_never_disconnect_or_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let cases = [
        ("forbidden", 403, "only over its own Unix socket"),
        ("not_supported", 400, "cannot run built-in Tailscale"),
        ("conflict", 409, "conflict: shutting down"),
        ("bad_request", 400, "bad_request: tags need members"),
    ];
    let server = tokio::spawn(async move {
        let mut ws = accept(&listener, "rex.control.v1").await;
        ready(&mut ws, Some(status("running", true))).await;
        for (code, status, _) in cases {
            let request = next(&mut ws).await;
            assert_eq!(request["method"], "server.tailscale.disable");
            let message = match code {
                "conflict" => "shutting\u{7} down\u{202e}\n",
                "bad_request" => "tags need members",
                _ => "private refusal",
            };
            send(
                &mut ws,
                json!({"type":"response","id":request["id"],
                    "error":{"code":code,"status":status,"message":message}}),
            )
            .await;
            barrier(&mut ws).await;
        }
        assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
    });
    let host = HostConnection::spawn(endpoint, None, None, None, false, None);
    connected(&host).await;
    let epoch = host.model.lock().unwrap().connection_epoch;
    for (_, _, words) in cases {
        change(&host, epoch, TailscaleAction::Disable);
        until(&host, |m| {
            m.tailscale_result.is_some() && m.notice.is_some()
        })
        .await;
        {
            let mut m = host.model.lock().unwrap();
            let result = m.tailscale_result.take().unwrap();
            assert!(result.starts_with("Could not turn off built-in Tailscale"));
            assert!(result.contains(words), "{result}");
            assert!(result.contains("Nothing was retried"));
            assert!(!result.contains("private refusal"));
            assert!(!result.chars().any(|c| c.is_control() || c == '\u{202e}'));
            assert_eq!(m.notice.as_deref(), Some(result.as_str()));
            assert!(m.connected && !m.tailscale_in_flight);
            assert_eq!(m.connection_epoch, epoch, "the host stays connected");
            assert_eq!(state(&m).as_deref(), Some("running"), "nothing applied");
        }
        send_barrier(&host);
        until(&host, |m| m.notice.is_none()).await;
    }
    drop(host);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn stale_epochs_and_servers_without_tailscale_never_reach_the_wire() {
    for reported in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut ws = accept(&listener, "rex.control.v1").await;
            ready(&mut ws, reported.then(|| status("running", true))).await;
            barrier(&mut ws).await;
            assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
        });
        let host = HostConnection::spawn(endpoint, None, None, None, false, None);
        connected(&host).await;
        let epoch = host.model.lock().unwrap().connection_epoch;
        change(
            &host,
            if reported { epoch + 1 } else { epoch },
            TailscaleAction::Logout,
        );
        until(&host, |m| m.notice.is_some()).await;
        {
            let m = host.model.lock().unwrap();
            let notice = m.notice.as_deref().unwrap();
            assert!(
                notice.contains(if reported {
                    "connection changed"
                } else {
                    "does not report built-in Tailscale"
                }),
                "{notice}"
            );
            assert!(!m.tailscale_in_flight);
            // A stale request's words do not land on this connection's Settings line.
            assert_eq!(m.tailscale_result.is_some(), !reported);
        }
        send_barrier(&host);
        until(&host, |m| m.notice.is_none()).await;
        drop(host);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn a_dropped_connection_ends_the_change_unconfirmed_and_reconnect_starts_clean() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (reconnect, reconnected) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let mut ws = accept(&listener, "rex.control.v1").await;
        ready(&mut ws, Some(status("running", true))).await;
        let request = next(&mut ws).await;
        assert_eq!(request["method"], "server.tailscale.disable");
        drop(ws);
        reconnected.await.unwrap();
        let mut ws = accept(&listener, "rex.control.v1").await;
        ready(&mut ws, Some(status("running", true))).await;
        // Nothing is replayed on the new connection.
        assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
    });
    let host = HostConnection::spawn(endpoint, None, None, None, false, None);
    connected(&host).await;
    let epoch = host.model.lock().unwrap().connection_epoch;
    change(&host, epoch, TailscaleAction::Disable);
    until(&host, |m| !m.connected).await;
    until(&host, |m| {
        !m.tailscale_in_flight && m.tailscale_result.is_some()
    })
    .await;
    {
        let m = host.model.lock().unwrap();
        let result = m.tailscale_result.as_deref().unwrap();
        // Whichever saw it first, the reply's end or the connection's, says so.
        assert!(result.contains("dropped first"), "{result}");
        assert!(result.contains("Nothing was retried"));
    }
    // Asked while disconnected: refused, never queued for the next connection.
    change(&host, epoch, TailscaleAction::Login);
    until(&host, |m| {
        m.tailscale_result
            .as_deref()
            .is_some_and(|r| r.contains("not sent"))
    })
    .await;
    reconnect.send(()).unwrap();
    until(&host, |m| m.connected && m.connection_epoch == epoch + 1).await;
    {
        let m = host.model.lock().unwrap();
        assert!(!m.tailscale_in_flight);
        assert_eq!(m.tailscale_result, None, "a new connection starts clean");
        assert_eq!(state(&m).as_deref(), Some("running"));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(host);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_finished_change_reads_the_status_again_for_an_identified_front_end() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut ws = accept(&listener, "rex.control.v1").await;
        ready(&mut ws, Some(status("disabled", false))).await;
        let version = next(&mut ws).await;
        assert_eq!(version["method"], "server.version");
        send(
            &mut ws,
            json!({"type":"response","id":version["id"],"payload":{"rex_version":"1"}}),
        )
        .await;
        let enable = next(&mut ws).await;
        assert_eq!(enable["method"], "server.tailscale.enable");
        assert_eq!(enable["payload"], json!({"allow_tailnet_members": false}));
        answer(&mut ws, &enable, status("starting", false)).await;
        let status_read = next(&mut ws).await;
        assert_eq!(status_read["method"], "server.status");
        send(
            &mut ws,
            json!({"type":"response","id":status_read["id"],"payload":{"pid":7,
                "listeners":[{"endpoint":"tailnet://:7297","transport":"tailscale"}],
                "tailscale":{"state":"running","allow_tailnet_members":false}}}),
        )
        .await;
        assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
    });
    let host = HostConnection::spawn(endpoint, None, None, None, false, None);
    host.commands.send(HostCommand::Identify).unwrap();
    connected(&host).await;
    until(&host, |m| m.server_info.build.settled()).await;
    let epoch = host.model.lock().unwrap().connection_epoch;
    change(
        &host,
        epoch,
        TailscaleAction::Enable {
            allow_tailnet_members: false,
            outbound: None,
        },
    );
    until(&host, |m| {
        state(m).as_deref() == Some("running")
            && m.server_info
                .process
                .reported()
                .is_some_and(|p| p.listeners.len() == 1)
    })
    .await;
    assert!(
        host.model
            .lock()
            .unwrap()
            .tailscale_result
            .as_deref()
            .unwrap()
            .contains("starting"),
        "the reply's own state is the result"
    );
    drop(host);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}

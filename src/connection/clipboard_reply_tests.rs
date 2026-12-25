//! `Command::ClipboardReply`: sends chunked `com.superlogical.terminal.write` calls without
//! claiming ownership, fences pipelined `input::Queue`, enforces worker-side eligibility and
//! `control_epoch`, and never retries on transport error.
use super::*;

const WRITE: &str = "com.superlogical.terminal.write";

fn make_pane_live_owned(host: &HostConnection, block: &str, owner: bool) -> u64 {
    let model = host.model.lock().unwrap();
    let epoch = model.connection_epoch;
    let pane = model.terminals.get(block).expect("pane connection");
    let mut pane_model = pane.model.lock().unwrap();
    pane_model.connected = true;
    pane_model.control_connected = true;
    pane_model.control_epoch = epoch;
    pane_model.owner = owner;
    pane_model.closed_on_server = false;
    epoch
}

fn send_reply(host: &HostConnection, block: &str, control_epoch: u64, payload: &str) {
    host.commands
        .send(HostCommand::Terminal {
            session: SESSION.into(),
            block: block.into(),
            command: Command::ClipboardReply {
                control_epoch,
                payload: ClipboardPayload::new(payload.to_owned()),
            },
        })
        .unwrap();
}

struct MockReplyServer {
    endpoint: String,
    requests: tokio::sync::mpsc::UnboundedReceiver<(String, Value)>,
    drop_after_writes: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

impl MockReplyServer {
    async fn start(
        max_message_bytes: usize,
        owner: Option<&str>,
        drop_on_first_write: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let (tx, requests) = tokio::sync::mpsc::unbounded_channel();
        let owner = owner.map(str::to_owned);
        let drop_counter =
            drop_on_first_write.then(|| Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let drop_counter_task = drop_counter.clone();
        tokio::spawn(async move {
            let mut seq = 1;
            loop {
                let mut ws = accept(&listener, "rex.control.v1").await;
                let Some(Ok(Message::Text(hello))) = ws.next().await else {
                    continue;
                };
                if !hello.contains("api_revision") {
                    continue;
                }
                send(
                    &mut ws,
                    json!({
                        "type": "welcome",
                        "protocol": "rex.control.v1",
                        "api_revision": 21,
                        "limits": { "max_message_bytes": max_message_bytes },
                        "client": { "id": "client:test", "reconnect_token": "test-token" }
                    }),
                )
                .await;
                while let Some(Ok(message)) = ws.next().await {
                    let Message::Text(text) = message else {
                        continue;
                    };
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    let req_payload = request["payload"].clone();
                    let _ = tx.send((method.clone(), req_payload));
                    seq += 1;
                    if method == WRITE
                        && let Some(counter) = &drop_counter_task
                        && counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
                    {
                        // Simulate abrupt transport drop during the first write.
                        let _ = ws.close(None).await;
                        break;
                    }
                    let payload = match method.as_str() {
                        "session.bootstrap" => {
                            let mut boot = serde_json::to_value(boot()).unwrap();
                            boot["selected_session"]["view"] = json!({
                                "session_id": SESSION,
                                "label": "work",
                                "revision": 1,
                                "active_window_id": "w",
                                "windows": [{
                                    "window_id": "w",
                                    "focused_block_id": "block:a",
                                    "layers": [{
                                        "kind": "tiled",
                                        "layout": {
                                            "split": {
                                                "direction": "horizontal",
                                                "ratio": 0.5,
                                                "before": { "block_id": "block:a" },
                                                "after": { "block_id": "block:b" }
                                            }
                                        },
                                        "blocks": [
                                            {
                                                "block_id": "block:a",
                                                "creator_name": activity::TERMINAL,
                                                "owner": owner
                                            },
                                            {
                                                "block_id": "block:b",
                                                "creator_name": activity::TERMINAL,
                                                "owner": owner
                                            }
                                        ]
                                    }]
                                }]
                            });
                            boot
                        }
                        "data.connect" => json!({"ticket": "AAAAAAAAAAAAAAAAAAAAAA"}),
                        _ => json!({}),
                    };
                    reply(&mut ws, &request, seq, payload).await;
                }
            }
        });
        Self {
            endpoint,
            requests,
            drop_after_writes: drop_counter,
        }
    }

    async fn until_sentinel(&mut self, host: &HostConnection) -> Vec<(String, Value)> {
        host.commands
            .send(HostCommand::Request {
                method: "test.sentinel".into(),
                payload: json!({}),
            })
            .unwrap();
        let mut seen = Vec::new();
        loop {
            let (method, payload) =
                tokio::time::timeout(Duration::from_secs(8), self.requests.recv())
                    .await
                    .expect("sentinel")
                    .unwrap();
            if method == "test.sentinel" {
                return seen;
            }
            if matches!(
                method.as_str(),
                WRITE | "session.own_block" | "client.key" | "block.event"
            ) {
                seen.push((method, payload));
            }
        }
    }
}

#[tokio::test]
async fn clipboard_reply_chunks_to_limit_fences_input_and_never_claims_ownership() {
    // 768 - 512 = 256 byte max chunk per com.superlogical.terminal.write call.
    let mut server = MockReplyServer::start(768, Some("client:test"), false).await;
    let host = HostConnection::spawn(server.endpoint.clone(), None, None, None, true, None);
    connected(&host).await;
    until(&host, |m| {
        m.terminals.contains_key("block:a") && m.terminals.contains_key("block:b")
    })
    .await;
    server.until_sentinel(&host).await;

    let epoch = make_pane_live_owned(&host, "block:a", true);
    let payload = crate::terminal::osc52::format_reply(
        crate::terminal::osc52::Osc52Selector::Clipboard,
        &"A".repeat(450),
        crate::terminal::osc52::Osc52Terminator::St,
    );
    assert!(
        payload.len() > 512,
        "payload should span 3 chunks of <=256 bytes"
    );

    // Queue a keystroke before, the chunked clipboard reply, and a keystroke after.
    host.commands
        .send(HostCommand::Terminal {
            session: SESSION.into(),
            block: "block:a".into(),
            command: Command::Key(json!({"key":"a","action":"press"})),
        })
        .unwrap();
    send_reply(&host, "block:a", epoch, &payload);
    host.commands
        .send(HostCommand::Terminal {
            session: SESSION.into(),
            block: "block:a".into(),
            command: Command::Key(json!({"key":"b","action":"press"})),
        })
        .unwrap();

    let seen = server.until_sentinel(&host).await;
    assert!(
        !seen.iter().any(|(m, _)| m == "session.own_block"),
        "ClipboardReply must never call session.own_block: {seen:?}"
    );
    assert_eq!(seen.first().map(|(m, _)| m.as_str()), Some("client.key"));
    assert_eq!(seen.last().map(|(m, _)| m.as_str()), Some("client.key"));

    let writes: Vec<&str> = seen[1..seen.len() - 1]
        .iter()
        .map(|(m, p)| {
            assert_eq!(m, WRITE, "all middle frames must be ordered terminal.write");
            assert_eq!(p["session_id"], SESSION);
            assert_eq!(p["block_id"], "block:a");
            let data = p["args"]["data"].as_str().expect("chunk data");
            assert!(data.len() <= 256, "chunk exceeded max_message_bytes - 512");
            data
        })
        .collect();
    assert_eq!(
        writes.len(),
        3,
        "expected 3 chunks for {} bytes",
        payload.len()
    );
    assert_eq!(writes.concat(), payload);
    drop(host);
}

#[tokio::test]
async fn clipboard_reply_drops_stale_epoch_non_owner_and_unfocused_pane() {
    let mut server = MockReplyServer::start(65536, Some("client:test"), false).await;
    let host = HostConnection::spawn(server.endpoint.clone(), None, None, None, true, None);
    connected(&host).await;
    until(&host, |m| {
        m.terminals.contains_key("block:a") && m.terminals.contains_key("block:b")
    })
    .await;
    server.until_sentinel(&host).await;

    let epoch = make_pane_live_owned(&host, "block:a", true);
    let _ = make_pane_live_owned(&host, "block:b", true);

    // 1. Stale epoch is dropped.
    send_reply(
        &host,
        "block:a",
        epoch.wrapping_add(1),
        "\x1b]52;c;YQ==\x07",
    );
    // 2. Unfocused pane block:b is dropped.
    send_reply(&host, "block:b", epoch, "\x1b]52;c;YQ==\x07");
    // 3. Non-owned focused pane is dropped.
    let _ = make_pane_live_owned(&host, "block:a", false);
    send_reply(&host, "block:a", epoch, "\x1b]52;c;YQ==\x07");
    let seen = server.until_sentinel(&host).await;
    assert!(
        seen.is_empty(),
        "stale/unfocused/non-owner ClipboardReply must send zero writes: {seen:?}"
    );
    // 4. Owned but clipboard_background is dropped.
    let _ = make_pane_live_owned(&host, "block:a", true);
    host.commands
        .send(HostCommand::ClipboardFocus(false))
        .unwrap();
    send_reply(&host, "block:a", epoch, "\x1b]52;c;YQ==\x07");

    let seen = server.until_sentinel(&host).await;
    assert!(
        seen.is_empty(),
        "clipboard_background ClipboardReply must send zero writes: {seen:?}"
    );
    drop(host);
}

#[tokio::test]
async fn clipboard_reply_never_retries_after_transport_error() {
    let mut server = MockReplyServer::start(65536, Some("client:test"), true).await;
    let host = HostConnection::spawn(server.endpoint.clone(), None, None, None, true, None);
    connected(&host).await;
    until(&host, |m| m.terminals.contains_key("block:a")).await;
    server.until_sentinel(&host).await;

    let epoch = make_pane_live_owned(&host, "block:a", true);
    send_reply(&host, "block:a", epoch, "\x1b]52;c;c2VjcmV0\x07");

    // Wait for reconnect on a fresh epoch after the transport drop.
    until(&host, |m| m.connected && m.connection_epoch > epoch).await;
    let seen = server.until_sentinel(&host).await;
    let writes = seen.iter().filter(|(m, _)| m == WRITE).count();
    assert_eq!(
        writes, 1,
        "ClipboardReply must never retry after disconnect: {seen:?}"
    );
    assert_eq!(
        server
            .drop_after_writes
            .as_ref()
            .unwrap()
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    drop(host);
}

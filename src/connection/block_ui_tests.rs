//! Coverage for terminal-UI plugin blocks: generic worker creation, data tickets,
//! terminal-only feature isolation, and availability refresh.
use super::input_tests::close;
use super::*;
use rexrs::api::session;

fn layer_block(id: &str, creator: &str, ui: &[&str]) -> session::LayerBlock {
    session::LayerBlock {
        block_id: Some(id.into()),
        creator_name: Some(creator.into()),
        label: Some(id.into()),
        owner: Some("client:test".into()),
        ui: ui.iter().map(|kind| (*kind).to_owned()).collect(),
        ..Default::default()
    }
}

fn view_with(blocks: Vec<session::LayerBlock>, revision: u64) -> session::ViewResponse {
    let focused = blocks.first().and_then(|b| b.block_id.clone());
    session::ViewResponse {
        session_id: Some(SESSION.into()),
        label: Some("snapshot".into()),
        revision,
        active_window_id: Some("w1".into()),
        windows: vec![session::Window {
            window_id: Some("w1".into()),
            focused_block_id: focused,
            layers: vec![session::Layer {
                layer_id: Some("l1".into()),
                kind: "tiled".into(),
                blocks,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

fn boot_with(view: session::ViewResponse) -> Value {
    let mut value = json!(boot());
    value["attach_all"]["sessions"] = json!([{"session_id": SESSION, "label": "snapshot"}]);
    value["selected_session"]["view"] = json!(view);
    value
}

#[tokio::test]
async fn reconcile_starts_workers_only_for_terminal_ui_blocks() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let legacy = "block:legacy";
            let plugin = "block:plugin";
            let graphics = "block:graphics";
            let old_other = "block:old-other";
            let m = HostModel {
                visible: true,
                selected: Some(SESSION.into()),
                sessions: vec![session::Session {
                    session_id: SESSION.into(),
                    label: "snapshot".into(),
                }],
                views: HashMap::from([(
                    SESSION.into(),
                    view_with(
                        vec![
                            layer_block(legacy, activity::TERMINAL, &[]),
                            layer_block(plugin, "com.superlogical.fs", &["terminal"]),
                            layer_block(graphics, "com.superlogical.onboarding", &["graphics"]),
                            layer_block(old_other, "com.superlogical.fs", &[]),
                        ],
                        1,
                    ),
                )]),
                ..Default::default()
            };
            let shared = Shared {
                dial: Default::default(),
                model: Arc::new(Mutex::new(m)),
                wake: title_wake::HostWake::new(flume::bounded(1).0),
            };
            let mut workers = HashMap::new();
            let (commands, _rx) = flume::unbounded();
            let state = ControlState {
                attached: HashSet::from([SESSION.to_owned()]),
                ..Default::default()
            };
            reconcile("unused", &shared, &commands, &mut workers, &state, false);
            let started: HashSet<_> = workers.keys().cloned().collect();
            assert_eq!(
                started,
                HashSet::from([legacy.to_owned(), plugin.to_owned()]),
                "legacy creator fallback and explicit terminal UI start; unsupported and old \
                 non-terminal blocks do not"
            );
            assert_eq!(
                shared
                    .model
                    .lock()
                    .unwrap()
                    .terminals
                    .keys()
                    .cloned()
                    .collect::<HashSet<_>>(),
                started
            );
            assert!(workers[legacy].terminal_creator);
            assert!(
                !workers[plugin].terminal_creator,
                "plugin terminal blocks route standard methods through block.method"
            );

            // A plugin that stops offering the terminal UI loses its worker, while the old
            // creator fallback still holds.
            shared.update(|m| {
                m.views.insert(
                    SESSION.into(),
                    view_with(
                        vec![
                            layer_block(legacy, activity::TERMINAL, &[]),
                            layer_block(plugin, "com.superlogical.fs", &["graphics"]),
                            layer_block(old_other, "com.superlogical.fs", &[]),
                        ],
                        2,
                    ),
                );
            });
            reconcile("unused", &shared, &commands, &mut workers, &state, false);
            assert_eq!(
                workers.keys().cloned().collect::<HashSet<_>>(),
                HashSet::from([legacy.to_owned()])
            );
            assert!(!shared.model.lock().unwrap().terminals.contains_key(plugin));
        })
        .await;
}

#[test]
fn terminal_only_filters_still_ignore_plugin_blocks() {
    let view = view_with(
        vec![
            layer_block("block:legacy", activity::TERMINAL, &[]),
            layer_block("block:plugin", "com.superlogical.fs", &["terminal"]),
            layer_block(
                "block:graphics",
                "com.superlogical.onboarding",
                &["graphics"],
            ),
        ],
        1,
    );
    assert_eq!(
        view_blocks(&view).collect::<Vec<_>>(),
        vec!["block:legacy".to_owned()],
        "terminal-only features keep the terminal creator"
    );
    assert_eq!(
        terminal_ui_blocks(&view).collect::<HashSet<_>>(),
        HashSet::from(["block:legacy".to_owned(), "block:plugin".to_owned()])
    );

    let block = "block:plugin";
    let creator = "com.superlogical.fs";
    assert!(
        activity::parse_block_event(&json!({
            "block_id": block, "creator_name": creator, "name": "title_changed",
            "payload": {"title": "Files"}
        }))
        .is_none()
    );
    assert!(!clipboard::is_copy(&json!({
        "block_id": block, "creator_name": creator, "name": "clipboard_written",
        "payload": {}
    })));
    assert!(!ports::is_ports_changed(&json!({
        "block_id": block, "creator_name": creator, "name": "ports_changed",
        "payload": {}
    })));
    assert!(!program_resume::is_resume_changed(&json!({
        "block_id": block, "creator_name": creator, "name": "program_resume_changed",
        "payload": {}
    })));
}

fn empty_snapshot() -> Vec<u8> {
    let source = ghostty_vt::Terminal::new(ghostty_vt::TerminalOptions {
        cols: 20,
        rows: 4,
        max_scrollback: 1 << 12,
    })
    .unwrap();
    ghostty_vt::snapshot::encode(&source).unwrap().to_vec()
}

async fn data_handshake(ws: &mut WebSocketStream<TcpStream>) {
    let hello = ws.next().await.unwrap().unwrap().into_data();
    assert_eq!((hello.len(), hello[0]), (17, 1));
    let mut welcome = vec![0; 32];
    welcome[0] = 0x81;
    welcome[24] = 1;
    ws.send(Message::Binary(welcome.into())).await.unwrap();
    ws.send(Message::Binary(empty_snapshot().into()))
        .await
        .unwrap();
}

async fn wait_pane_live(host: &HostConnection, block: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let live = host
                .model
                .lock()
                .unwrap()
                .terminals
                .get(block)
                .is_some_and(|t| {
                    let m = t.model.lock().unwrap();
                    m.connected && m.control_connected
                });
            if live {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("plugin terminal stream did not become live");
}

fn key_payload(text: &str) -> Value {
    json!({
        "key": "key_a",
        "mods": "",
        "consumed_mods": "",
        "text": text,
        "unshifted_codepoint": text.chars().next().map_or(0, |c| c as u32),
        "composing": false,
        "action": "press",
    })
}

#[tokio::test]
async fn plugin_terminal_ui_block_gets_a_ticket_stream_and_input() {
    let plugin = "block:01a2a119-d54a-7a54-b65d-e93498c7cf2d";
    let view = view_with(
        vec![layer_block(plugin, "com.superlogical.fs", &["terminal"])],
        1,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut control = accept(&listener, "rex.control.v1").await;
        welcome(&mut control, 64).await;
        let boot = recv(&mut control).await;
        assert_eq!(boot["method"], "session.bootstrap");
        reply(&mut control, &boot, 1, boot_with(view)).await;

        // No bundled ticket for a plugin creator: the pane asks for a terminal data ref.
        let connect = recv(&mut control).await;
        assert_eq!(connect["method"], "data.connect");
        assert_eq!(connect["payload"]["block_id"], plugin);
        assert_eq!(connect["payload"]["data_ref_id"], "terminal");
        reply(
            &mut control,
            &connect,
            2,
            json!({"ticket": "AAAAAAAAAAAAAAAAAAAAAA"}),
        )
        .await;
        let mut data = accept(&listener, wire::PROTOCOL).await;
        data_handshake(&mut data).await;

        // The plugin pane sends input to the plugin block through the same worker path.
        let request = recv(&mut control).await;
        let method = request["method"].as_str().unwrap_or_default();
        assert_eq!(method, "client.key", "unexpected request: {method}");
        assert_eq!(request["payload"]["block_id"], plugin);
        assert_eq!(request["payload"]["key"]["text"], "x");
        reply(&mut control, &request, 3, json!({})).await;
        control
    });

    let host = HostConnection::spawn(endpoint, None, None, None, true, None);
    tokio::time::timeout(Duration::from_secs(5), wait_pane_live(&host, plugin))
        .await
        .unwrap();
    host.commands
        .send(HostCommand::Terminal {
            session: SESSION.into(),
            block: plugin.into(),
            command: Command::Key(key_payload("x")),
        })
        .unwrap();
    let mut control = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    close(host, &mut control).await;
}

#[tokio::test]
async fn plugin_terminal_ui_standard_methods_go_through_block_method() {
    let plugin = "block:01a2a119-d564-7f76-b96a-9e21c629b5d8";
    let view = view_with(
        vec![layer_block(plugin, "com.superlogical.fs", &["terminal"])],
        1,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut control = accept(&listener, "rex.control.v1").await;
        welcome(&mut control, 64).await;
        let boot = recv(&mut control).await;
        assert_eq!(boot["method"], "session.bootstrap");
        reply(&mut control, &boot, 1, boot_with(view)).await;
        let connect = recv(&mut control).await;
        assert_eq!(connect["method"], "data.connect");
        reply(
            &mut control,
            &connect,
            2,
            json!({"ticket": "AAAAAAAAAAAAAAAAAAAAAA"}),
        )
        .await;
        let mut data = accept(&listener, wire::PROTOCOL).await;
        data_handshake(&mut data).await;

        // resize, reset and clear reach a plugin block by short name through block.method.
        let resize = recv(&mut control).await;
        assert_eq!(resize["method"], "block.method");
        assert_eq!(resize["payload"]["method"], "resize");
        assert_eq!(
            resize["payload"]["args"],
            json!({"columns": 100, "rows": 30, "cell_width_px": 8, "cell_height_px": 16})
        );
        reply(&mut control, &resize, 3, json!({})).await;

        let reset = recv(&mut control).await;
        assert_eq!(reset["method"], "block.method");
        assert_eq!(reset["payload"]["method"], "reset");
        assert_eq!(reset["payload"]["args"], json!({}));
        reply(&mut control, &reset, 4, json!({})).await;

        let clear = recv(&mut control).await;
        assert_eq!(clear["method"], "block.method");
        assert_eq!(clear["payload"]["method"], "clear");
        assert_eq!(clear["payload"]["args"], json!({}));
        reply(&mut control, &clear, 5, json!({})).await;

        // Theme declarations use the same short-name route for plugin blocks.
        let theme = recv(&mut control).await;
        assert_eq!(theme["method"], "block.method");
        assert_eq!(theme["payload"]["method"], "set_theme");
        assert_eq!(theme["payload"]["args"]["foreground"], json!("#ffffff"));
        reply(&mut control, &theme, 6, json!({})).await;
        control
    });

    let host = HostConnection::spawn(endpoint, None, None, None, true, None);
    tokio::time::timeout(Duration::from_secs(5), wait_pane_live(&host, plugin))
        .await
        .unwrap();
    let send = |command: Command| {
        host.commands
            .send(HostCommand::Terminal {
                session: SESSION.into(),
                block: plugin.into(),
                command,
            })
            .unwrap();
    };
    send(Command::Resize(100, 30, 8, 16));
    send(Command::Reset);
    send(Command::Clear);
    host.commands
        .send(HostCommand::Theme(Some(
            SetTheme::new().foreground("#ffffff"),
        )))
        .unwrap();
    let mut control = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    close(host, &mut control).await;
}

#[tokio::test]
async fn unsupported_ui_block_never_requests_a_data_ticket() {
    let block = "block:01a2a119-d54a-7a54-b65d-e93498c7cf2d";
    let view = view_with(
        vec![layer_block(
            block,
            "com.superlogical.onboarding",
            &["graphics"],
        )],
        1,
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let (done, finished) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut control = accept(&listener, "rex.control.v1").await;
        welcome(&mut control, 64).await;
        let boot = recv(&mut control).await;
        assert_eq!(boot["method"], "session.bootstrap");
        reply(&mut control, &boot, 1, boot_with(view)).await;
        let sentinel = recv(&mut control).await;
        assert_eq!(
            sentinel["method"], "test.sentinel",
            "an unsupported UI block must not open a data stream"
        );
        reply(&mut control, &sentinel, 2, json!({})).await;
        done.send(()).unwrap();
        control
    });
    let host = HostConnection::spawn(endpoint, None, None, None, true, None);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !host.model.lock().unwrap().connected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    host.commands
        .send(HostCommand::Request {
            method: "test.sentinel".into(),
            payload: json!({}),
        })
        .unwrap();
    let mut control = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    finished.await.unwrap();
    assert!(host.model.lock().unwrap().terminals.is_empty());
    close(host, &mut control).await;
}

#[tokio::test]
async fn block_availability_changed_refreshes_the_view() {
    let block = "block:01a2a119-d54a-7a54-b65d-e93498c7cf2d";
    let initial = view_with(
        vec![layer_block(
            block,
            "com.superlogical.onboarding",
            &["graphics"],
        )],
        1,
    );
    let mut updated_block = layer_block(block, "com.superlogical.onboarding", &[]);
    updated_block.availability = Some(session::Availability {
        state: "unavailable".into(),
        reason: "plugin_crashed".into(),
        message: Some("the plugin crashed".into()),
        retry_at: None,
    });
    let updated = view_with(vec![updated_block], 2);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut control = accept(&listener, "rex.control.v1").await;
        welcome(&mut control, 64).await;
        let boot = recv(&mut control).await;
        assert_eq!(boot["method"], "session.bootstrap");
        reply(&mut control, &boot, 1, boot_with(initial)).await;

        send(
            &mut control,
            json!({
                "type": "event", "seq": 3,
                "payload": {
                    "type": "session_event",
                    "payload": {
                        "session_id": SESSION,
                        "event": {
                            "type": "block_event",
                            "payload": {
                                "block_id": block,
                                "creator_name": "com.superlogical.onboarding",
                                "name": "block_availability_changed",
                                "payload": {}
                            }
                        }
                    }
                }
            }),
        )
        .await;
        // The selected session is attached, so refresh reads it back with session.attach.
        let attach = recv(&mut control).await;
        assert_eq!(attach["method"], "session.attach");
        assert_eq!(attach["payload"]["session_id"], SESSION);
        reply(
            &mut control,
            &attach,
            4,
            json!({"client_id": "client:test", "view": updated}),
        )
        .await;
        let sentinel = recv(&mut control).await;
        assert_eq!(sentinel["method"], "test.sentinel");
        reply(&mut control, &sentinel, 5, json!({})).await;
        control
    });
    let host = HostConnection::spawn(endpoint, None, None, None, false, None);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let updated = host
                .model
                .lock()
                .unwrap()
                .views
                .get(SESSION)
                .and_then(|view| view.windows.first())
                .and_then(|window| window.layers.first())
                .and_then(|layer| layer.blocks.first())
                .and_then(|b| b.availability.as_ref())
                .is_some_and(|a| a.reason == "plugin_crashed");
            if updated {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    host.commands
        .send(HostCommand::Request {
            method: "test.sentinel".into(),
            payload: json!({}),
        })
        .unwrap();
    let mut control = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    close(host, &mut control).await;
}

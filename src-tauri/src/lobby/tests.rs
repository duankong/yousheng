use super::*;
use futures_util::{FutureExt, SinkExt, StreamExt};
use tokio_tungstenite::{connect_async, tungstenite::Message as Frame};

const INVITE: &str = "this-test-invite-is-public";

fn hello(secret: char, name: &str) -> Value {
    json!({
        "type":"hello", "roomProtocol":ROOM_PROTOCOL, "inviteKey":INVITE,
        "identity":secret.to_string().repeat(64), "nickname":name,
    })
}

fn jpeg_url(bytes: &[u8]) -> String {
    use base64::{engine::general_purpose::STANDARD, Engine};
    format!("data:image/jpeg;base64,{}", STANDARD.encode(bytes))
}

fn config() -> Config {
    Config {
        owner_identity: "a".repeat(64),
        owner_nickname: "主机".into(),
        invite_key: INVITE.into(),
        livekit_key: "test-only-api".into(),
        livekit_secret: "this-is-a-local-integration-test-secret".into(),
        livekit_http_url: "http://127.0.0.1:9".into(),
    }
}

type TestSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct TestRoom {
    url: String,
    http: String,
    stop: watch::Sender<bool>,
    control: RoomControl,
    server: tokio::task::JoinHandle<()>,
}

impl TestRoom {
    async fn start(config: Config) -> Self {
        let (stop, rx) = watch::channel(false);
        let (app, control) = router_with_shutdown(config, rx).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        TestRoom {
            url: format!("ws://{addr}/ws"),
            http: format!("http://{addr}"),
            stop,
            control,
            server,
        }
    }

    async fn connect(&self) -> TestSocket {
        connect_async(&self.url).await.unwrap().0
    }

    async fn prepare_guest(
        &self,
        diagnostics: &crate::diagnostics::RoomDiagnostics,
    ) -> crate::client::RoomSocket {
        let port = url::Url::parse(&self.url).unwrap().port().unwrap();
        crate::client::RoomSocket::open(port, diagnostics).await.unwrap()
    }

    async fn login(&self, secret: char, name: &str) -> (TestSocket, Value) {
        let mut ws = self.connect().await;
        send_op(&mut ws, hello(secret, name)).await;
        let snapshot = read(&mut ws).await;
        assert_eq!(snapshot["type"], "snapshot");
        (ws, snapshot)
    }
}

#[tokio::test]
async fn eviction_refreshes_previous_cards_then_resumes_chat_deltas() {
    use crate::chat::{HISTORY_LIMIT, MAX_FILE};
    let room = TestRoom::start(config()).await;
    let (_host, host) = room.login('a', "Host").await;
    let id = host["selfId"].as_str().unwrap();
    let mut core = room.control.core.lock().await;
    let mut sent = SentSnapshot::default();
    core.chat
        .attach(id, "Host", "old.jpg", bytes::Bytes::from_static(b"image"))
        .unwrap();
    let first = core.snapshot(id, &mut sent);
    let chunk = bytes::Bytes::from(vec![1; MAX_FILE]);
    for _ in 0..4 {
        core.chat
            .attach(id, "Host", "large.bin", chunk.clone())
            .unwrap();
    }
    let full = core.snapshot(id, &mut sent);
    assert!(full.get("messagesAfter").is_none());
    assert_eq!(full["messages"][0]["id"], first["messages"][0]["id"]);
    assert_eq!(full["messages"][0]["attachment"]["expired"], true);
    // Fill the window so the next upload evicts the oldest live file by count.
    for _ in 4..HISTORY_LIMIT {
        core.chat.send(id, "Host", "after").unwrap();
    }
    let delta = core.snapshot(id, &mut sent);
    assert_eq!(delta["messagesAfter"], full["messages"][4]["id"]);
    let appended = delta["messages"].as_array().unwrap();
    assert_eq!(appended.len(), HISTORY_LIMIT - 4);
    core.chat.attach(id, "Host", "new.bin", chunk).unwrap();
    let upload = core.snapshot(id, &mut sent);
    assert_eq!(upload["messagesAfter"], appended.last().unwrap()["id"]);
    assert_eq!(upload["messages"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn members_exchange_binary_files_with_session_scoped_access() {
    use crate::chat::files::Transfers;
    let room = TestRoom::start(config()).await;
    let (_host, host) = room.login('a', "主机").await;
    let (mut guest, peer) = room.login('b', "好友").await;
    let base = room.url.trim_end_matches("/ws");
    let sender = Transfers::new(base, host["fileToken"].as_str().unwrap()).unwrap();
    let receiver = Transfers::new(base, peer["fileToken"].as_str().unwrap()).unwrap();
    let bytes = include_bytes!("test-avatar.jpg");
    sender.upload("截图.jpg", bytes).await.unwrap();
    let snapshot = event(&mut guest, |v| v["messages"][0]["attachment"].is_object()).await;
    let message = &snapshot["messages"][0];
    assert_eq!(message["text"], "截图.jpg");
    assert_eq!(message["authorId"], host["selfId"]);
    assert_eq!(
        message["attachment"],
        json!({"size":bytes.len(),"image":true})
    );
    let id = message["id"].as_str().unwrap();
    // Hold both of this member's download permits, as a stalled response would.
    let (downloads, upload) = {
        let core = room.control.core.lock().await;
        let member = &core.members[peer["selfId"].as_str().unwrap()];
        (member.downloads.clone(), member.upload.clone())
    };
    let preview = receiver.read(id, bytes.len(), true).await.unwrap();
    assert!(receiver.read(id, 0, false).await.is_err());
    assert!(receiver.read(id, bytes.len() + 1, false).await.is_err());
    let stalled = downloads.try_acquire_many(2).unwrap();
    // The saved image uses the preview bytes. A fresh request for this user is busy.
    let saved = receiver.read(id, bytes.len(), false).await.unwrap();
    assert_eq!(saved.as_ref(), bytes);
    let uncached = Transfers::new(base, peer["fileToken"].as_str().unwrap()).unwrap();
    assert!(uncached.read(id, bytes.len(), false).await.is_err());
    // The sender already has the original when the host acknowledges the upload.
    let local = sender.read(id, bytes.len(), true).now_or_never();
    assert_eq!(local, Some(Ok(preview)));
    drop(stalled);
    assert!(uncached.read(id, bytes.len(), false).await.is_ok());
    let stalled = upload.try_acquire().unwrap();
    assert!(receiver.upload("busy.bin", &[1]).await.is_err());
    drop(stalled);
    let data = vec![0xab; 512 * 1024];
    receiver.upload("战术.bin", &data).await.unwrap();
    let (_late, snapshot) = room.login('c', "新队友").await;
    assert_eq!(snapshot["messages"][1]["attachment"]["image"], false);
    assert_eq!(
        sender
            .read(
                snapshot["messages"][1]["id"].as_str().unwrap(),
                data.len(),
                false
            )
            .await
            .unwrap()
            .as_ref(),
        data
    );
    assert!(receiver.upload("../bad", &[1]).await.is_err());
    let (_replacement, _) = room.login('b', "新连接").await;
    assert!(uncached.read(id, bytes.len(), false).await.is_err());
    assert!(receiver.upload("重新发送", &[1]).await.is_err());
}

impl Drop for TestRoom {
    fn drop(&mut self) {
        self.stop.send_replace(true);
        self.server.abort();
    }
}

async fn read(ws: &mut TestSocket) -> Value {
    timeout(Duration::from_secs(3), async {
        loop {
            if let Frame::Text(v) = ws.next().await.unwrap().unwrap() {
                return serde_json::from_str(&v).unwrap();
            }
        }
    })
    .await
    .expect("room did not send an event")
}

async fn event(ws: &mut TestSocket, accept: impl Fn(&Value) -> bool) -> Value {
    timeout(Duration::from_secs(3), async {
        loop {
            let result = read(ws).await;
            if accept(&result) {
                return result;
            }
        }
    })
    .await
    .expect("room did not send the expected event")
}

async fn send_op(ws: &mut TestSocket, op: Value) {
    ws.send(Frame::Text(op.to_string().into())).await.unwrap();
}

async fn token(ws: &mut TestSocket) -> String {
    event(ws, |v| v["type"] == "voice" && v["token"].is_string()).await["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn guest_enters_the_hosts_only_room_without_a_second_join() {
    let room = TestRoom::start(config()).await;
    let (mut host, host_state) = room.login('a', "主机").await;
    assert_eq!(host_state["roomName"], "主机 的房间");
    assert_eq!(host_state["roomProtocol"], ROOM_PROTOCOL);
    assert_eq!(host_state["members"].as_array().unwrap().len(), 1);
    assert!(host_state.get("channels").is_none());
    assert!(timeout(Duration::from_millis(120), host.next())
        .await
        .is_err());
    let id = &host_state["roomId"];
    let (mut guest, guest_state) = room.login('b', "好友").await;
    assert_eq!(guest_state["roomId"], *id);
    assert_eq!(guest_state["ownerId"], host_state["selfId"]);
    assert_eq!(guest_state["ownerNickname"], "主机");
    assert_eq!(guest_state["members"].as_array().unwrap().len(), 2);
    token(&mut guest).await;
    token(&mut host).await;
    send_op(&mut guest, json!({"type":"chat","roomId":id,"text":"你好"})).await;
    let received = read(&mut host).await;
    assert_eq!(received["messages"][0]["text"], "你好");
    assert_eq!(received["messages"][0]["authorId"], guest_state["selfId"]);
    assert!(received.get("members").is_none());
    assert_eq!(received["membersVersion"], guest_state["membersVersion"]);
    let own_chat = read(&mut guest).await;
    assert!(own_chat.get("members").is_none());

    send_op(&mut guest, json!({"type":"resync","requestId":7})).await;
    assert_eq!(
        read(&mut guest).await,
        json!({"type":"result","requestId":7,"error":null})
    );
    let restored = read(&mut guest).await;
    assert_eq!(restored["members"], guest_state["members"]);
    assert_eq!(restored["messages"], received["messages"]);
    assert!(restored.get("messagesAfter").is_none());
    send_op(&mut host, json!({"type":"chat","roomId":id,"text":"收到"})).await;
    for socket in [&mut host, &mut guest] {
        let delta = read(socket).await;
        assert!(delta.get("members").is_none());
        assert_eq!(delta["messagesAfter"], received["messages"][0]["id"]);
        assert_eq!(delta["messages"][0]["text"], "收到");
    }
}

#[tokio::test]
async fn coalesced_profile_changes_and_relogin_use_each_receivers_last_roster() {
    let room = TestRoom::start(config()).await;
    let (mut host, _) = room.login('a', "主机").await;
    let (_guest, initial) = room.login('b', "好友").await;
    token(&mut host).await;
    let guest = initial["selfId"].as_str().unwrap();
    let guest_member = |snapshot: &Value| {
        snapshot["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == guest)
            .unwrap()
            .clone()
    };

    // The real socket cannot read changes until all three notifications coalesce.
    let mut core = room.control.core.lock().await;
    let mut fast = SentSnapshot::default();
    core.snapshot(guest, &mut fast);
    let portrait = jpeg_url(include_bytes!("test-avatar.jpg"));
    for name in ["好友", "改名"] {
        let profile = Op::Profile {
            nickname: name.into(),
            avatar: portrait.clone(),
        };
        core.apply(guest, profile, &mut fast).unwrap();
        let member = guest_member(&core.snapshot(guest, &mut fast));
        assert_eq!(member["name"], name);
        assert_eq!(member.get("avatar").is_some(), name == "好友");
    }
    let chat = Op::Chat {
        room_id: core.room_id.clone(),
        text: "你好".into(),
    };
    core.apply(guest, chat, &mut fast).unwrap();
    assert!(core.snapshot(guest, &mut fast).get("members").is_none());
    drop(core);
    let merged = read(&mut host).await;
    assert_eq!(merged["messages"][0]["authorName"], "改名");
    assert_eq!(guest_member(&merged)["avatar"], portrait);
    assert_eq!(guest_member(&merged)["name"], "改名");

    let (_rejoined, fresh) = room.login('b', "重连").await;
    let replaced = guest_member(&read(&mut host).await);
    assert_eq!(replaced["name"], "重连");
    assert_eq!(replaced["avatar"], "");
    assert_eq!(guest_member(&fresh), replaced);
    assert_eq!(fresh["messages"], merged["messages"]);
}

#[tokio::test]
async fn unsupported_versions_and_invalid_avatars_leave_existing_members_connected() {
    let room = TestRoom::start(config()).await;
    let (mut host, initial) = room.login('a', "主机").await;
    let mut legacy = room.connect().await;
    let mut old_hello = hello('b', "旧版");
    old_hello.as_object_mut().unwrap().remove("roomProtocol");
    send_op(&mut legacy, old_hello).await;
    let rejected = read(&mut legacy).await;
    assert_eq!(rejected["type"], "error");
    assert!(rejected["message"].as_str().unwrap().contains("更新"));
    let jpeg = include_bytes!("test-avatar.jpg");
    let mut wide = jpeg.to_vec();
    let frame = wide.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    wide[frame + 7..frame + 9].copy_from_slice(&97u16.to_be_bytes());
    for invalid in [
        jpeg_url(&wide),
        jpeg_url(&jpeg[..20]),
        jpeg_url(&vec![0; 8193]),
        "https://example.org/avatar.jpg".into(),
        "data:image/jpeg;base64,invalid?".into(),
    ] {
        let mut replacement = room.connect().await;
        let mut op = hello('a', "替换了");
        op["avatar"] = invalid.into();
        send_op(&mut replacement, op).await;
        assert_eq!(read(&mut replacement).await["type"], "error");
    }
    send_op(
        &mut host,
        json!({"type":"chat","roomId":initial["roomId"],"text":"仍在线"}),
    )
    .await;
    let after = read(&mut host).await;
    assert_eq!(after["ownerNickname"], "主机");
    assert_eq!(after["membersVersion"], initial["membersVersion"]);
    assert!(after.get("members").is_none());
    assert_eq!(after["messages"][0]["text"], "仍在线");
}

#[tokio::test]
async fn chat_is_bounded_and_updates_only_send_new_messages() {
    let room = TestRoom::start(config()).await;
    let (mut host, initial) = room.login('a', "主机").await;
    let id = &initial["roomId"];
    send_op(
        &mut host,
        json!({"type":"chat","roomId":"wrong-room","text":"无效","requestId":1}),
    )
    .await;
    assert!(read(&mut host).await["error"].is_string());
    let mut previous = Value::Null;
    for n in 0..101 {
        send_op(
            &mut host,
            json!({"type":"chat","roomId":id,"text":n.to_string()}),
        )
        .await;
        let delta = read(&mut host).await;
        assert!(delta.get("members").is_none());
        assert_eq!(delta["messagesAfter"], previous);
        assert_eq!(delta["messages"].as_array().unwrap().len(), 1);
        previous = delta["messages"][0]["id"].clone();
    }
    let (_guest, first) = room.login('b', "好友").await;
    assert!(first.get("messagesAfter").is_none());
    let history = first["messages"].as_array().unwrap();
    assert_eq!(history.len(), 100);
    assert_eq!(history[0]["text"], "1");
    assert_eq!(history[99]["text"], "100");
    let reopened = TestRoom::start(config()).await;
    let (_host, fresh) = reopened.login('a', "主机").await;
    assert_ne!(fresh["roomId"], *id);
    assert_eq!(fresh["messages"], json!([]));
}

#[tokio::test]
async fn room_refuses_an_update_shutdown_with_guests_and_rejects_an_inflight_join_on_stop() {
    let room = TestRoom::start(config()).await;
    let (mut host, _) = room.login('a', "主机").await;
    let (mut guest, _) = room.login('b', "好友").await;
    assert!(room.control.stop_if_empty(&room.stop).await.is_err());
    assert!(!*room.stop.borrow());
    guest.close(None).await.unwrap();
    event(&mut host, |v| {
        v["type"] == "snapshot" && v["members"].as_array().is_some_and(|m| m.len() == 1)
    })
    .await;
    let mut incoming = room.connect().await;
    room.control.stop_if_empty(&room.stop).await.unwrap();
    let _ = incoming
        .send(Frame::Text(hello('c', "好友 2").to_string().into()))
        .await;
    if let Some(Ok(Frame::Text(text))) = timeout(Duration::from_secs(2), incoming.next())
        .await
        .unwrap()
    {
        let next: Value = serde_json::from_str(&text).unwrap();
        assert_ne!(next["type"], "snapshot");
    }
    let closed = event(&mut host, |v| v["type"] == "offline").await;
    assert_eq!(closed["message"], "房间已关闭");
}

#[tokio::test]
async fn handoff_checks_new_members_and_closes_admission_only_after_commit() {
    let room = TestRoom::start(config()).await;
    let (mut host, _) = room.login('a', "主机").await;
    let mut arriving = room.connect().await;
    arriving
        .send(Frame::Text(hello('b', "新好友").to_string().into()))
        .await
        .unwrap();
    event(&mut arriving, |v| v["type"] == "snapshot").await;

    assert_eq!(
        room.control
            .commit_stop(&room.stop, |occupied| {
                assert!(occupied);
                Err("needs confirmation".to_owned())
            })
            .await,
        Err("needs confirmation".to_owned())
    );
    assert!(!*room.stop.borrow());
    let mut next = room.connect().await;

    assert_eq!(
        room.control
            .commit_stop(&room.stop, |_| Err("cancelled".to_owned()))
            .await,
        Err("cancelled".to_owned())
    );
    assert!(!*room.stop.borrow());

    room.control
        .commit_stop(&room.stop, |occupied| {
            assert!(occupied);
            assert!(!*room.stop.borrow());
            Ok(())
        })
        .await
        .unwrap();
    let _ = next
        .send(Frame::Text(hello('c', "随后加入").to_string().into()))
        .await;
    if let Some(Ok(Frame::Text(text))) = timeout(Duration::from_secs(2), next.next())
        .await
        .unwrap()
    {
        let next: Value = serde_json::from_str(&text).unwrap();
        assert_ne!(next["type"], "snapshot");
    }
    event(&mut arriving, |v| v["type"] == "offline").await;
    event(&mut host, |v| v["type"] == "offline").await;
}

#[tokio::test]
async fn target_socket_waits_to_publish_the_candidate_until_host_handoff_is_authorized() {
    use crate::diagnostics::{Diagnostics, Role};

    let source = TestRoom::start(config()).await;
    let (mut source_host, _) = source.login('a', "本机房主").await;
    let (_late_guest, _) = source.login('b', "刚加入的好友").await;
    let target = TestRoom::start(config()).await;
    let (mut target_host, _) = target.login('a', "目标房主").await;
    let diagnostics = Diagnostics::default().room(Role::Guest);
    let candidate = target.prepare_guest(&diagnostics).await;
    let confirmation = source
        .control
        .reserve_handoff(&source.stop, |occupied| {
            assert!(occupied);
            Err("needs confirmation".to_owned())
        })
        .await;
    assert!(matches!(confirmation, Err(error) if error == "needs confirmation"));
    drop(candidate);
    assert!(!*source.stop.borrow());
    assert!(timeout(Duration::from_millis(75), target_host.next()).await.is_err());

    let candidate = target.prepare_guest(&diagnostics).await;
    let authorization = source
        .control
        .reserve_handoff(&source.stop, |occupied| {
            assert!(occupied);
            Ok::<_, String>(())
        })
        .await
        .unwrap();
    let mut accepted = candidate
        .admit(hello('c', "已确认的访客"), &diagnostics)
        .await
        .unwrap();
    let initial = accepted.take_snapshot();
    assert_eq!(initial["members"].as_array().unwrap().len(), 2);
    assert_eq!(initial["sequence"], 1);
    assert_eq!(read(&mut target_host).await["type"], "snapshot");
    assert!(read(&mut target_host).await["token"].is_string());
    authorization.stop();
    event(&mut source_host, |v| v["type"] == "offline").await;
}

#[tokio::test]
async fn reserved_empty_host_rejects_new_admissions_and_reopens_on_target_failure() {
    use crate::diagnostics::{Diagnostics, Role};

    let source = TestRoom::start(config()).await;
    let (mut host, initial) = source.login('a', "主机").await;
    let target = TestRoom::start(config()).await;
    let diagnostics = Diagnostics::default().room(Role::Guest);
    let candidate = target.prepare_guest(&diagnostics).await;
    let reservation = source
        .control
        .reserve_handoff(&source.stop, |occupied| {
            assert!(!occupied);
            Ok::<_, String>(())
        })
        .await
        .unwrap();
    let mut arriving = source.connect().await;
    send_op(&mut arriving, hello('b', "正在加入")).await;
    send_op(
        &mut host,
        json!({"type":"chat","roomId":initial["roomId"],"text":"仍在线","requestId":1}),
    )
    .await;
    assert_eq!(
        event(&mut host, |v| v["type"] == "result").await["error"],
        Value::Null
    );
    let snapshot = event(&mut host, |v| v["messages"][0]["text"] == "仍在线").await;
    assert_eq!(snapshot["membersVersion"], initial["membersVersion"]);
    assert!(snapshot.get("members").is_none());
    assert_eq!(
        read(&mut arriving).await,
        json!({"type":"error","message":"房主正在切换房间，请稍后重试"})
    );

    let mut invalid = hello('a', "主机");
    invalid["inviteKey"] = "invalid-invite-key".into();
    assert_eq!(
        candidate.admit(invalid, &diagnostics).await.err().as_deref(),
        Some("邀请凭证无效")
    );
    drop(reservation);
    assert!(!*source.stop.borrow());
    let (mut arriving, admitted) = source.login('b', "重新加入").await;
    assert_eq!(admitted["members"].as_array().unwrap().len(), 2);
    assert!(!token(&mut arriving).await.is_empty());
}

#[tokio::test]
async fn reciprocal_host_handoffs_fail_promptly_and_keep_both_rooms() {
    use crate::diagnostics::{Diagnostics, Role};

    let left = TestRoom::start(config()).await;
    let right = TestRoom::start(config()).await;
    let (mut left_host, left_initial) = left.login('a', "左房主").await;
    let (mut right_host, right_initial) = right.login('a', "右房主").await;
    let diagnostics = Diagnostics::default().room(Role::Guest);
    let left_candidate = right.prepare_guest(&diagnostics).await;
    let right_candidate = left.prepare_guest(&diagnostics).await;
    let left_reservation = left
        .control
        .reserve_handoff(&left.stop, |occupied| {
            assert!(!occupied);
            Ok::<_, String>(())
        })
        .await
        .unwrap();
    let right_reservation = right
        .control
        .reserve_handoff(&right.stop, |occupied| {
            assert!(!occupied);
            Ok::<_, String>(())
        })
        .await
        .unwrap();

    let (entered_right, entered_left) = timeout(Duration::from_secs(2), async {
        tokio::join!(
            left_candidate.admit(hello('b', "左房主"), &diagnostics),
            right_candidate.admit(hello('b', "右房主"), &diagnostics),
        )
    })
    .await
    .expect("reciprocal handoffs should reply without waiting for the snapshot timeout");
    for result in [entered_right, entered_left] {
        assert_eq!(
            result.err().as_deref(),
            Some("房主正在切换房间，请稍后重试")
        );
    }
    drop((left_reservation, right_reservation));

    for (room, host, initial) in [
        (&left, &mut left_host, &left_initial),
        (&right, &mut right_host, &right_initial),
    ] {
        assert!(!*room.stop.borrow());
        send_op(
            host,
            json!({"type":"chat","roomId":initial["roomId"],"text":"原房间仍在线","requestId":1}),
        )
        .await;
        assert_eq!(
            event(host, |v| v["type"] == "result").await["error"],
            Value::Null
        );
        let snapshot = event(host, |v| v["type"] == "snapshot").await;
        assert_eq!(snapshot["roomId"], initial["roomId"]);
        assert_eq!(snapshot["membersVersion"], initial["membersVersion"]);
        assert_eq!(snapshot["selfId"], initial["selfId"]);
        assert!(snapshot.get("members").is_none());
        let (_guest, admitted) = room.login('c', "后来加入的朋友").await;
        assert_eq!(admitted["members"].as_array().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn websocket_rejoin_keeps_chat_live_while_stale_voice_cleanup_finishes() {
    use axum::{http::HeaderMap, routing::post, Json};
    let sf_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config();
    cfg.livekit_http_url = format!("http://{}", sf_listener.local_addr().unwrap());
    let (kick_tx, mut kicks) = tokio::sync::mpsc::channel(2);
    let sf = Router::new()
        .route(
            "/rtc/validate",
            get(|headers: HeaderMap| async move {
                assert!(headers["authorization"]
                    .to_str()
                    .unwrap()
                    .starts_with("Bearer "));
                "success"
            }),
        )
        .route(
            "/rtc/v1",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut ws| async move {
                    while let Some(Ok(message)) = ws.recv().await {
                        if ws.send(message).await.is_err() {
                            break;
                        }
                    }
                })
            }),
        )
        .route(
            "/twirp/livekit.RoomService/RemoveParticipant",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let tx = kick_tx.clone();
                async move {
                    assert!(headers["authorization"]
                        .to_str()
                        .unwrap()
                        .starts_with("Bearer "));
                    let (ack, wait) = tokio::sync::oneshot::channel();
                    tx.send((body, ack)).await.unwrap();
                    let _ = wait.await;
                    Json(json!({}))
                }
            }),
        );
    let sf = tokio::spawn(async move { axum::serve(sf_listener, sf).await.unwrap() });
    let room = TestRoom::start(cfg).await;
    let (mut host, host_snapshot) = room.login('a', "主机").await;
    let (mut guest, guest_snapshot) = room.login('b', "好友").await;
    let room_id = &host_snapshot["roomId"];
    let old_host = token(&mut host).await;
    let old_guest = token(&mut guest).await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let validate = |ticket: String| {
        http.get(format!("{}/rtc/validate", room.http))
            .bearer_auth(ticket)
            .send()
    };
    assert_eq!(validate(old_guest.clone()).await.unwrap().status(), 200);
    let (mut signal, _) = connect_async(format!(
        "{}/rtc/v1?access_token={old_guest}",
        room.http.replacen("http", "ws", 1)
    ))
    .await
    .unwrap();
    let frame = prost::Message::encode_to_vec(&livekit_protocol::SignalResponse {
        message: Some(livekit_protocol::signal_response::Message::Pong(42)),
    });
    signal
        .send(Frame::Binary(frame.clone().into()))
        .await
        .unwrap();
    assert_eq!(
        timeout(Duration::from_secs(2), signal.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data(),
        frame
    );

    guest.close(None).await.unwrap();
    let idle = event(&mut host, |v| v["type"] == "voice").await;
    assert_eq!(idle, json!({"type":"voice","roomId":room_id,"token":null}));
    assert!(!matches!(
        timeout(Duration::from_secs(2), signal.next()).await,
        Err(_) | Ok(Some(Ok(Frame::Binary(_))))
    ));
    assert_eq!(validate(old_guest.clone()).await.unwrap().status(), 403);
    assert_eq!(validate(old_host.clone()).await.unwrap().status(), 403);
    let (mut guest, rejoined) = room.login('b', "好友").await;
    assert_eq!(rejoined["selfId"], guest_snapshot["selfId"]);
    assert_eq!(rejoined["members"].as_array().unwrap().len(), 2);
    let pending = rejoined["voicePending"]
        .as_str()
        .expect("rejoined guest should see that voice cleanup is pending");
    assert!(!pending.is_empty());
    send_op(&mut guest, json!({"type":"retryVoice","requestId":41})).await;
    let retry = event(&mut guest, |v| v["type"] == "result").await;
    assert_eq!(retry["error"], pending);
    send_op(
        &mut guest,
        json!({"type":"chat","roomId":room_id,"text":"语音恢复前也能聊天","requestId":42}),
    )
    .await;
    let ack = event(&mut guest, |v| v["type"] == "result").await;
    assert_eq!(ack, json!({"type":"result","requestId":42,"error":null}));
    let chat = event(&mut host, |v| {
        v["messages"][0]["text"] == "语音恢复前也能聊天"
    })
    .await;
    assert_eq!(chat["roomId"], *room_id);
    event(&mut guest, |v| v["messages"][0]["text"] == "语音恢复前也能聊天").await;
    let mut removed = BTreeSet::new();
    for _ in 0..2 {
        let (removal, ack) = timeout(Duration::from_secs(2), kicks.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(removal["room"], *room_id);
        removed.insert(removal["identity"].as_str().unwrap().to_owned());
        ack.send(()).unwrap();
    }
    assert_eq!(
        removed,
        BTreeSet::from([
            host_snapshot["selfId"].as_str().unwrap().to_owned(),
            guest_snapshot["selfId"].as_str().unwrap().to_owned()
        ])
    );
    let fresh_host = token(&mut host).await;
    let fresh = read(&mut guest).await;
    assert_eq!(fresh["type"], "snapshot");
    assert!(fresh.get("voicePending").is_none());
    let guest_voice = read(&mut guest).await;
    assert_eq!(guest_voice["type"], "voice");
    let fresh_guest = guest_voice["token"].as_str().unwrap().to_owned();
    for (old, fresh) in [(old_host, fresh_host), (old_guest, fresh_guest)] {
        assert_eq!(validate(old).await.unwrap().status(), 403);
        assert_eq!(validate(fresh).await.unwrap().status(), 200);
    }
    send_op(&mut guest, json!({"type":"retryVoice", "requestId":43})).await;
    assert_eq!(
        event(&mut guest, |v| v["type"] == "result").await,
        json!({"type":"result","requestId":43,"error":null})
    );
    assert_eq!(
        validate(token(&mut guest).await).await.unwrap().status(),
        200
    );
    room.stop.send_replace(true);
    assert_eq!(
        event(&mut guest, |v| v["type"] == "offline").await["message"],
        "房间已关闭"
    );
    sf.abort();
}

async fn rejoin_during_voice_admission(wait_for_timeout: bool) {
    use axum::{http::StatusCode, routing::post, Json};
    use tokio::sync::{mpsc, oneshot};
    use tokio_tungstenite::tungstenite::Error;

    let sf_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config();
    cfg.livekit_http_url = format!("http://{}", sf_listener.local_addr().unwrap());
    let (admission_tx, mut admissions) = mpsc::channel(1);
    let (kick_tx, mut kicks) = mpsc::channel(1);
    let sf = Router::new()
        .route(
            "/rtc/v1",
            get(move |ws: WebSocketUpgrade| {
                let tx = admission_tx.clone();
                async move {
                    let (release, wait) = oneshot::channel();
                    tx.send(release).await.unwrap();
                    wait.await.unwrap();
                    ws.on_upgrade(|mut ws| async move { while ws.recv().await.is_some() {} })
                }
            }),
        )
        .route(
            "/twirp/livekit.RoomService/RemoveParticipant",
            post(move |Json(body): Json<Value>| {
                let tx = kick_tx.clone();
                async move {
                    let (ack, wait) = oneshot::channel();
                    tx.send((body, ack)).await.unwrap();
                    wait.await.unwrap();
                    Json(json!({}))
                }
            }),
        );
    let sf = tokio::spawn(async move { axum::serve(sf_listener, sf).await.unwrap() });
    let room = TestRoom::start(cfg).await;
    let (mut host, initial) = room.login('a', "主机").await;
    let (mut guest, guest_snapshot) = room.login('b', "好友").await;
    token(&mut host).await;
    let old = token(&mut guest).await;
    let route = format!(
        "{}/rtc/v1?access_token={old}",
        room.http.replacen("http", "ws", 1)
    );
    let mut signal = tokio::spawn(connect_async(route.clone()));
    let release = timeout(Duration::from_secs(2), admissions.recv())
        .await
        .unwrap()
        .unwrap();

    if wait_for_timeout {
        assert!(matches!(
            timeout(Duration::from_secs(4), &mut signal).await.unwrap().unwrap(),
            Err(Error::Http(response)) if response.status() == StatusCode::GATEWAY_TIMEOUT
        ));
    }
    send_op(
        &mut host,
        json!({"type":"chat","roomId":initial["roomId"],"text":"仍可发言","requestId":31}),
    )
    .await;
    let ack = timeout(
        Duration::from_secs(1),
        event(&mut host, |v| v["type"] == "result"),
    )
    .await
    .expect("the host's chat ACK waited for another member's SFU handshake");
    assert_eq!(ack, json!({"type":"result","requestId":31,"error":null}));
    let (_other, other) = room.login('c', "第三位好友").await;
    assert_eq!(other["messages"][0]["text"], "仍可发言");

    let (mut rejoined, snapshot) = room.login('b', "重新加入").await;
    assert_eq!(snapshot["selfId"], guest_snapshot["selfId"]);
    assert_eq!(snapshot["members"].as_array().unwrap().len(), 3);
    assert!(matches!(
        connect_async(route).await,
        Err(Error::Http(response)) if response.status() == StatusCode::FORBIDDEN
    ));

    assert!(
        timeout(Duration::from_millis(100), kicks.recv())
            .await
            .is_err(),
        "participant removal overtook the delayed SFU handshake"
    );
    release.send(()).unwrap();
    if !wait_for_timeout {
        assert!(matches!(
            signal.await.unwrap(),
            Err(Error::Http(response)) if response.status() == StatusCode::FORBIDDEN
        ));
    }

    let (removed, ack) = timeout(Duration::from_secs(2), kicks.recv())
        .await
        .expect("the SFU did not receive the removal after the handshake")
        .unwrap();
    assert_eq!(
        removed,
        json!({"room":initial["roomId"],"identity":snapshot["selfId"]})
    );
    send_op(&mut rejoined, json!({"type":"retryVoice","requestId":32})).await;
    let pending = event(&mut rejoined, |v| v["type"] == "result").await;
    assert_eq!(pending["requestId"], 32);
    assert!(pending["error"].is_string());
    ack.send(()).unwrap();
    assert_ne!(token(&mut rejoined).await, old);
    sf.abort();
}

#[tokio::test]
async fn in_flight_voice_admission_does_not_block_the_room_or_outlive_revocation() {
    rejoin_during_voice_admission(false).await;
}

#[tokio::test]
async fn timed_out_voice_admission_cannot_overtake_participant_removal() {
    rejoin_during_voice_admission(true).await;
}

#[tokio::test]
async fn a_stalled_voice_admission_releases_the_member_for_rejoin() {
    use axum::routing::post;
    use tokio::sync::mpsc;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config();
    cfg.livekit_http_url = format!("http://{}", listener.local_addr().unwrap());
    let (started, mut in_flight) = mpsc::channel(1);
    let (removed, mut removal) = mpsc::channel(1);
    let sf = Router::new()
        .route(
            "/rtc/v1",
            get(move || {
                let started = started.clone();
                async move {
                    started.send(()).await.unwrap();
                    std::future::pending::<axum::http::StatusCode>().await
                }
            }),
        )
        .route(
            "/twirp/livekit.RoomService/RemoveParticipant",
            post(move || {
                let removed = removed.clone();
                async move {
                    let _ = removed.try_send(());
                    axum::http::StatusCode::OK
                }
            }),
        );
    let sf = tokio::spawn(async move { axum::serve(listener, sf).await.unwrap() });
    let room = TestRoom::start(cfg).await;
    let (mut host, _) = room.login('a', "主机").await;
    let (mut guest, _) = room.login('b', "好友").await;
    token(&mut host).await;
    let old = token(&mut guest).await;
    let route = format!(
        "{}/rtc/v1?access_token={old}",
        room.http.replacen("http", "ws", 1)
    );
    let signal = tokio::spawn(connect_async(route));
    in_flight.recv().await.unwrap();
    let (mut rejoined, _) = room.login('b', "重新加入").await;

    tokio::time::pause();
    tokio::time::advance(super::media::SFU_ADMISSION_LIMIT + Duration::from_millis(10)).await;
    tokio::time::resume();

    timeout(Duration::from_secs(1), removal.recv())
        .await
        .expect("a stalled handshake must release the member's admission lock")
        .unwrap();
    assert_ne!(token(&mut rejoined).await, old);
    let _ = signal.await;
    sf.abort();
}

#[tokio::test]
async fn two_sockets_observe_profile_changes_without_interrupting_voice_or_chat() {
    let room = TestRoom::start(config()).await;
    let (mut host, _) = room.login('a', "主机").await;
    let (mut guest, guest_state) = room.login('b', "旧昵称").await;
    let id = &guest_state["roomId"];
    let guest_id = &guest_state["selfId"];
    token(&mut host).await;
    token(&mut guest).await;
    send_op(
        &mut guest,
        json!({"type":"chat","roomId":id,"text":"改名前"}),
    )
    .await;
    let old_chat = read(&mut host).await["messages"][0].clone();
    assert_eq!(old_chat["authorName"], "旧昵称");
    let portrait = jpeg_url(include_bytes!("test-avatar.jpg"));
    for avatar in [&portrait[..], ""] {
        send_op(
            &mut guest,
            json!({"type":"profile","nickname":"  新昵称  ","avatar":avatar,"requestId":7}),
        )
        .await;
        let reply = event(&mut guest, |v| v["type"] == "result").await;
        assert_eq!(reply, json!({"type":"result","requestId":7,"error":null}));
        let remote = read(&mut host).await;
        let members = remote["members"].as_array().unwrap();
        let changed = members.iter().find(|m| m["id"] == *guest_id).unwrap();
        assert_eq!(changed["name"], "新昵称");
        assert_eq!(changed["avatar"], avatar);
        assert_eq!(members.len(), 2);
        assert!(members
            .iter()
            .filter(|member| member["id"] != *guest_id)
            .all(|member| member.get("avatar").is_none()));
        assert_eq!(remote["roomId"], *id);
        assert!(remote["messagesAfter"].is_string());
        assert_eq!(remote["messages"], json!([]));
        send_op(
            &mut guest,
            json!({"type":"chat","roomId":id,"text":"改名后"}),
        )
        .await;
        let remote = read(&mut host).await;
        assert_eq!(remote["messages"][0]["authorId"], *guest_id);
        assert_eq!(remote["messages"][0]["authorName"], "新昵称");
        assert!(remote.get("members").is_none());
    }
    send_op(
        &mut host,
        json!({"type":"profile","nickname":"新房主名","avatar":""}),
    )
    .await;
    let updated = event(&mut guest, |v| v["roomName"] == "新房主名 的房间").await;
    assert_eq!(updated["ownerNickname"], "新房主名");
    assert_eq!(updated["ownerId"], guest_state["ownerId"]);
}

#[tokio::test]
async fn voice_service_failure_revokes_media_and_preserves_room_chat() {
    use axum::http::StatusCode;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = config();
    cfg.livekit_http_url = format!("http://{}", listener.local_addr().unwrap());
    let (validating, mut in_flight) = tokio::sync::mpsc::channel(1);
    let sf = Router::new().route(
        "/rtc/validate",
        get(move || {
            let validating = validating.clone();
            async move {
                validating.send(()).await.unwrap();
                std::future::pending::<StatusCode>().await
            }
        }),
    );
    let sf = tokio::spawn(async move { axum::serve(listener, sf).await.unwrap() });
    let room = TestRoom::start(cfg).await;
    let (mut host, host_state) = room.login('a', "主机").await;
    let (mut guest, _) = room.login('b', "队友").await;
    let room_id = &host_state["roomId"];
    let host_token = token(&mut host).await;
    let guest_token = token(&mut guest).await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let validate = |token: &str| {
        http.get(format!("{}/rtc/validate", room.http))
            .bearer_auth(token)
            .send()
    };
    let mut pending = Box::pin(validate(&guest_token));
    tokio::select! {
        started = timeout(Duration::from_secs(2), in_flight.recv()) => assert_eq!(started.unwrap(), Some(())),
        result = pending.as_mut() => panic!("voice validation did not wait: {result:?}"),
    }

    room.control
        .mark_voice_unavailable(&room.stop.subscribe())
        .await;
    let message = "房主的语音服务已退出，请房主重新开启房间。文字聊天仍可使用。";
    for socket in [&mut host, &mut guest] {
        let snapshot = event(socket, |v| v["voiceUnavailable"] == message).await;
        assert_eq!(snapshot["roomId"], *room_id);
        assert!(snapshot.get("members").is_none());
        assert_eq!(
            event(socket, |v| v["type"] == "voice").await,
            json!({"type":"voice","roomId":room_id,"token":null})
        );
        send_op(socket, json!({"type":"retryVoice", "requestId":1})).await;
        assert_eq!(
            event(socket, |v| v["type"] == "result").await["error"],
            message
        );
    }
    assert_eq!(
        timeout(Duration::from_secs(1), pending)
            .await
            .expect("in-flight voice validation must be cancelled")
            .unwrap()
            .status(),
        503
    );
    for old_token in [&host_token, &guest_token] {
        assert_eq!(validate(old_token).await.unwrap().status(), 503);
    }
    let handshake = connect_async(format!(
        "{}/rtc/v1?access_token={guest_token}",
        room.http.replacen("http", "ws", 1)
    ))
    .await
    .unwrap_err();
    assert!(
        matches!(handshake, tokio_tungstenite::tungstenite::Error::Http(response)
        if response.status() == StatusCode::SERVICE_UNAVAILABLE)
    );

    send_op(
        &mut host,
        json!({"type":"chat","roomId":room_id,"text":"房主仍在线"}),
    )
    .await;
    event(&mut guest, |v| {
        v["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .any(|message| message["text"] == "房主仍在线")
        })
    })
    .await;
    send_op(
        &mut guest,
        json!({"type":"chat","roomId":room_id,"text":"队友仍在线"}),
    )
    .await;
    event(&mut host, |v| {
        v["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .any(|message| message["text"] == "队友仍在线")
        })
    })
    .await;
    let (mut newcomer, snapshot) = room.login('c', "新队友").await;
    assert_eq!(snapshot["voiceUnavailable"], message);
    send_op(&mut newcomer, json!({"type":"retryVoice", "requestId":1})).await;
    let reply = read(&mut newcomer).await;
    assert_eq!(reply["type"], "result");
    assert_eq!(reply["error"], message);

    room.stop.send_replace(true);
    event(&mut host, |v| v["type"] == "offline").await;
    event(&mut guest, |v| v["type"] == "offline").await;
    sf.abort();
}

mod files;
mod media;
#[cfg(test)]
mod tests;

use crate::{chat::Chat, player_profile};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    response::Response,
    routing::get,
    Router,
};
use media::Media;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{watch, Mutex, OwnedMutexGuard, Semaphore},
    time::{interval_at, timeout, Instant},
};
use uuid::Uuid;

pub(crate) const ROOM_PROTOCOL: u64 = 3;
const HANDOFF_IN_PROGRESS: &str = "房主正在切换房间，请稍后重试";
const VOICE_SERVICE_FAILED: &str = "房主的语音服务已退出，请房主重新开启房间。文字聊天仍可使用。";
const VOICE_CLEANUP_PENDING: &str = "正在清理上一条语音连接，完成后将自动恢复。文字聊天仍可使用。";

pub struct Config {
    pub owner_identity: String,
    pub owner_nickname: String,
    pub invite_key: String,
    pub livekit_key: String,
    pub livekit_secret: String,
    pub livekit_http_url: String,
}

#[derive(Clone)]
struct Shared {
    core: Arc<Mutex<Core>>,
    media: Media,
    stop: watch::Receiver<bool>,
}

struct Membership {
    epoch: String,
    revoked: watch::Sender<()>,
    admission: Arc<Mutex<()>>,
}

struct Member {
    session: Uuid,
    upload: Arc<Semaphore>,
    downloads: Arc<Semaphore>,
    name: String,
    avatar: String,
    avatar_revision: u64,
    playback: Option<std::net::SocketAddrV4>,
    membership: Option<Membership>,
    dirty: watch::Sender<()>,
}

struct Core {
    room_id: String,
    owner: String,
    owner_nickname: String,
    invite: [u8; 32],
    chat: Chat,
    members: BTreeMap<String, Member>,
    members_version: u64,
    handoff: Arc<Mutex<()>>,
    // A late SFU kick must finish before the same identity can start voice again.
    pending: BTreeSet<String>,
}

#[derive(Default)]
struct SentSnapshot {
    members_version: Option<u64>,
    last_message: Option<String>,
    expiry_version: u64,
}

fn player_id(secret: &str) -> Result<String, &'static str> {
    if secret.len() != 64
        || !secret
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("玩家身份无效");
    }
    Ok(format!("{:x}", Sha256::digest(secret.as_bytes())))
}

#[derive(Clone)]
pub(crate) struct RoomControl {
    core: Arc<Mutex<Core>>,
    voice_failure: watch::Sender<bool>,
}

pub(crate) struct RoomHandoff {
    stop: watch::Sender<bool>,
    _reservation: OwnedMutexGuard<()>,
}

impl RoomHandoff {
    pub(crate) fn stop(self) {
        self.stop.send_replace(true);
    }
}

impl RoomControl {
    #[cfg(test)]
    pub(crate) async fn hold_core_for_test(&self) -> impl Sized + '_ {
        self.core.lock().await
    }

    pub(crate) async fn reserve_handoff<E: From<String>>(
        &self,
        stop: &watch::Sender<bool>,
        authorize: impl FnOnce(bool) -> Result<(), E>,
    ) -> Result<RoomHandoff, E> {
        let core = self.core.lock().await;
        // Reserve and check occupancy under the same lock as login.
        let reservation = core.handoff.clone().try_lock_owned();
        if *stop.borrow() {
            return Err("房间已关闭".to_owned().into());
        }
        let reservation = reservation.map_err(|_| E::from(HANDOFF_IN_PROGRESS.to_owned()))?;
        authorize(core.members.keys().any(|id| id != &core.owner))?;
        Ok(RoomHandoff {
            stop: stop.clone(),
            _reservation: reservation,
        })
    }

    pub(crate) async fn commit_stop(
        &self,
        stop: &watch::Sender<bool>,
        commit: impl FnOnce(bool) -> Result<(), String>,
    ) -> Result<(), String> {
        self.reserve_handoff(stop, commit).await?.stop();
        Ok(())
    }

    pub(crate) async fn stop_if_empty(&self, stop: &watch::Sender<bool>) -> Result<(), String> {
        self.commit_stop(stop, |occupied| {
            if occupied {
                return Err("房间里还有好友，请先关闭房间再安装更新".into());
            }
            Ok(())
        })
        .await
    }
}

pub(crate) fn router_with_shutdown(
    config: Config,
    stop: watch::Receiver<bool>,
) -> Result<(Router, RoomControl), String> {
    let (voice_failure, failed) = watch::channel(false);
    let media = Media::new(&config, stop.clone(), failed)?;
    let owner = player_id(&config.owner_identity)?;
    if config.invite_key.len() < 16 {
        return Err("邀请凭证长度不足".into());
    }
    let state = Shared {
        core: Arc::new(Mutex::new(Core {
            room_id: Uuid::new_v4().to_string(),
            owner,
            owner_nickname: config.owner_nickname,
            invite: Sha256::digest(config.invite_key.as_bytes()).into(),
            chat: Chat::default(),
            members: BTreeMap::new(),
            members_version: 0,
            handoff: Arc::new(Mutex::new(())),
            pending: BTreeSet::new(),
        })),
        media,
        stop,
    };
    let control = RoomControl {
        core: state.core.clone(),
        voice_failure,
    };
    let router = Router::new()
        .route("/ws", get(upgrade))
        .route(
            "/files",
            axum::routing::post(files::upload).layer(axum::Extension(Arc::new(Semaphore::new(4)))),
        )
        .route(
            "/files/{id}",
            get(files::download).layer(axum::Extension(Arc::new(Semaphore::new(8)))),
        )
        .route("/rtc", get(media::gateway))
        .route("/rtc/{*rest}", get(media::gateway))
        .with_state(state);
    Ok((router, control))
}

impl RoomControl {
    pub(crate) async fn mark_voice_unavailable(&self, stop: &watch::Receiver<bool>) {
        let mut core = self.core.lock().await;
        if *stop.borrow() || self.voice_failure.send_replace(true) {
            return;
        }
        core.pending.clear();
        for member in core.members.values_mut() {
            member.membership = None;
        }
        core.notify();
    }
}

async fn upgrade(State(state): State<Shared>, ws: WebSocketUpgrade) -> Response {
    ws.max_message_size(16 * 1024)
        .max_frame_size(16 * 1024)
        .on_upgrade(move |s| socket(s, state))
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum Op {
    Hello {
        invite_key: String,
        nickname: String,
        #[serde(default)]
        room_protocol: u64,
        #[serde(default)]
        avatar: String,
        identity: String,
        playback_address: Option<String>,
    },
    Profile {
        nickname: String,
        avatar: String,
    },
    RetryVoice,
    Resync,
    Chat {
        room_id: String,
        text: String,
    },
}

impl Core {
    fn notify(&self) {
        for member in self.members.values() {
            member.dirty.send_replace(());
        }
    }

    fn login(
        &mut self,
        op: Op,
    ) -> Result<(String, Uuid, watch::Receiver<()>, Option<Membership>), &'static str> {
        let Op::Hello {
            invite_key,
            nickname,
            room_protocol,
            avatar,
            identity,
            playback_address,
        } = op
        else {
            return Err("需要邀请凭证");
        };
        if self.invite != <[u8; 32]>::from(Sha256::digest(invite_key.as_bytes())) {
            return Err("邀请凭证无效");
        }
        if room_protocol != ROOM_PROTOCOL {
            return Err("双方的房间协议不兼容，请更新到同一版本后再加入");
        }
        let id = player_id(&identity)?;
        let name = player_profile::nickname(&nickname)?;
        player_profile::validate_avatar(&avatar)?;
        if self.members.len() >= 64 && !self.members.contains_key(&id) {
            return Err("房间人数已满");
        }
        let session = Uuid::new_v4();
        let playback = playback_address
            .map(|address| {
                address
                    .parse::<std::net::SocketAddrV4>()
                    .ok()
                    .filter(|a| a.port() != 0)
                    .ok_or("本地媒体地址无效")
            })
            .transpose()?;
        let (tx, rx) = watch::channel(());
        self.members_version += 1;
        let avatar_revision = self
            .members
            .get(&id)
            .filter(|old| old.avatar == avatar)
            .map_or(self.members_version, |old| old.avatar_revision);
        if id == self.owner {
            self.owner_nickname = name.into();
        }
        let old = self.members.insert(
            id.clone(),
            Member {
                session,
                upload: Arc::new(Semaphore::new(1)),
                downloads: Arc::new(Semaphore::new(2)),
                name: name.into(),
                avatar,
                avatar_revision,
                playback,
                membership: None,
                dirty: tx,
            },
        );
        Ok((id, session, rx, old.and_then(|m| m.membership)))
    }

    fn snapshot(&self, id: &str, sent: &mut SentSnapshot) -> Value {
        let mut snapshot = json!({
            "type":"snapshot", "roomProtocol":ROOM_PROTOCOL,
            "roomId":self.room_id, "roomName":format!("{} 的房间", self.owner_nickname),
            "ownerId":self.owner, "ownerNickname":self.owner_nickname, "selfId":id,
            "membersVersion":self.members_version,
        });
        if sent.members_version != Some(self.members_version) {
            snapshot["members"] = self
                .members
                .iter()
                .map(|(id, m)| {
                    let mut member = json!({"id":id, "name":m.name});
                    if sent
                        .members_version
                        .is_none_or(|version| m.avatar_revision > version)
                    {
                        member["avatar"] = json!(m.avatar);
                    }
                    member
                })
                .collect();
            sent.members_version = Some(self.members_version);
        }
        let history = self.chat.history();
        // An expired file changes an earlier card, so an append-only delta would miss it.
        if sent.expiry_version != self.chat.expiry_version {
            sent.last_message = None;
            sent.expiry_version = self.chat.expiry_version;
        }
        let mut start = 0;
        // A missing or evicted cursor needs a full window.
        if let Some(index) = sent
            .last_message
            .as_deref()
            .and_then(|id| history.iter().rposition(|m| m.id == id))
        {
            snapshot["messagesAfter"] = json!(history[index].id);
            start = index + 1;
        }
        sent.last_message = history.back().map(|m| m.id.clone());
        snapshot["messages"] = history.iter().skip(start).map(|m| json!(m)).collect();
        snapshot
    }

    fn apply(&mut self, id: &str, op: Op, sent: &mut SentSnapshot) -> Result<(), &'static str> {
        match op {
            Op::Hello { .. } => return Err("已完成身份验证"),
            Op::Profile { nickname, avatar } => {
                let name = player_profile::nickname(&nickname)?;
                let member = self.members.get_mut(id).unwrap();
                if member.name == name && member.avatar == avatar {
                    return Ok(());
                }
                if member.avatar != avatar {
                    player_profile::validate_avatar(&avatar)?;
                    member.avatar = avatar;
                    member.avatar_revision = self.members_version + 1;
                }
                self.members_version += 1;
                member.name = name.into();
                if id == self.owner {
                    self.owner_nickname = name.into();
                }
            }
            Op::Resync => {
                *sent = SentSnapshot::default();
                self.members[id].dirty.send_replace(());
                return Ok(());
            }
            Op::RetryVoice => {
                if self.voice_cleanup_pending(id) {
                    return Err(VOICE_CLEANUP_PENDING);
                }
                let member = &self.members[id];
                if member.membership.is_none() {
                    return Err("有队友加入后才能连接语音");
                }
                member.dirty.send_replace(());
                return Ok(());
            }
            Op::Chat { room_id, text } => {
                if room_id != self.room_id {
                    return Err("只能发言到当前房间");
                }
                let member = &self.members[id];
                self.chat.send(id, &member.name, &text)?;
            }
        }
        self.notify();
        Ok(())
    }

    fn active(&self, id: &str, session: Uuid) -> bool {
        self.members.get(id).is_some_and(|m| m.session == session)
    }

    fn voice_has_peers(&self) -> bool {
        self.members.len() >= 2 && self.members.contains_key(&self.owner)
    }

    fn voice_cleanup_pending(&self, id: &str) -> bool {
        self.voice_has_peers() && self.pending.contains(id)
    }
}

impl Shared {
    fn refresh_voice(&self, core: &mut Core) {
        let active = self.media.is_available() && core.voice_has_peers();
        let mut revoked = Vec::new();
        for (id, member) in &mut core.members {
            if active {
                if member.membership.is_none() && !core.pending.contains(id) {
                    member.membership = Some(Membership {
                        epoch: Uuid::new_v4().to_string(),
                        revoked: watch::channel(()).0,
                        admission: Arc::new(Mutex::new(())),
                    });
                    member.dirty.send_replace(());
                }
            } else if let Some(membership) = member.membership.take() {
                revoked.push((id.clone(), membership));
            }
        }
        for (id, membership) in revoked {
            media::cleanup(self, core, id, membership);
        }
    }
}

async fn send(ws: &mut WebSocket, v: Value) -> bool {
    matches!(
        timeout(
            Duration::from_secs(5),
            ws.send(Message::Text(v.to_string().into()))
        )
        .await,
        Ok(Ok(()))
    )
}

async fn socket(mut ws: WebSocket, state: Shared) {
    let mut stop = state.stop.clone();
    if *stop.borrow() {
        return;
    }
    let hello = tokio::select! {
        _ = stop.changed() => return,
        hello = timeout(Duration::from_secs(8), ws.recv()) => hello,
    };
    let Ok(Some(Ok(Message::Text(text)))) = hello else {
        return;
    };
    let login = {
        let mut core = state.core.lock().await;
        // A committed handoff publishes stop before releasing its reservation.
        let handoff_pending = core.handoff.try_lock().is_err();
        if *stop.borrow() {
            Err("房间已关闭")
        } else if handoff_pending {
            // The other host may also be waiting for its target's first snapshot.
            Err(HANDOFF_IN_PROGRESS)
        } else {
            serde_json::from_str(&text)
                .map_err(|_| "邀请请求格式无效")
                .and_then(|op| core.login(op))
                .map(|(id, session, dirty, membership)| {
                    if let Some(membership) = membership {
                        media::cleanup(&state, &mut core, id.clone(), membership);
                    }
                    state.refresh_voice(&mut core);
                    core.notify();
                    (id, session, dirty)
                })
        }
    };
    let (id, session, mut dirty) = match login {
        Ok(result) => result,
        Err(e) => {
            send(&mut ws, json!({"type":"error","message":e})).await;
            return;
        }
    };
    let mut sent_epoch = None;
    let mut retry_voice = false;
    let mut sent = SentSnapshot::default();
    let mut file_token = Some(session.to_string());
    let period = Duration::from_secs(15);
    let mut heartbeat = interval_at(Instant::now() + period, period);
    let mut last_seen = Instant::now();
    loop {
        tokio::select! {
            _ = stop.changed() => {
                let _ = timeout(
                    Duration::from_millis(200),
                    send(&mut ws, json!({"type":"offline","message":"房间已关闭"})),
                ).await;
                break;
            }
            changed = dirty.changed() => {
                if changed.is_err() { break; }
                let core = state.core.lock().await;
                if !core.active(&id, session) { break; }
                if *stop.borrow() { continue; }
                // Include changes coalesced while waiting for the room lock.
                dirty.mark_unchanged();
                let mut snapshot = core.snapshot(&id, &mut sent);
                if let Some(token) = file_token.take() {
                    snapshot["fileToken"] = json!(token);
                }
                if state.media.has_failed() {
                    snapshot["voiceUnavailable"] = json!(VOICE_SERVICE_FAILED);
                } else if core.voice_cleanup_pending(&id) {
                    snapshot["voicePending"] = json!(VOICE_CLEANUP_PENDING);
                }
                let member = &core.members[&id];
                let epoch = member.membership.as_ref().map(|m| m.epoch.clone());
                let voice = if epoch != sent_epoch || (retry_voice && epoch.is_some()) {
                    Some(match &member.membership {
                        Some(m) => state.media.voice(&core.room_id, &id, &member.name, m),
                        None => json!({"type":"voice","roomId":core.room_id,"token":null}),
                    })
                } else { None };
                sent_epoch = epoch;
                retry_voice = false;
                drop(core);
                if !send(&mut ws, snapshot).await { break; }
                if let Some(event) = voice {
                    if !send(&mut ws, event).await { break; }
                }
            }
            _ = heartbeat.tick() => {
                if last_seen.elapsed() > Duration::from_secs(45) ||
                    !matches!(timeout(Duration::from_secs(5), ws.send(Message::Ping(Default::default()))).await, Ok(Ok(()))) { break; }
            }
            incoming = ws.recv() => {
                last_seen = Instant::now();
                let text = match incoming {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    _ => break,
                };
                let request = serde_json::from_str::<Value>(&text).unwrap_or(Value::Null);
                let request_id = request.get("requestId").and_then(Value::as_u64);
                let op = serde_json::from_value::<Op>(request).map_err(|_| "不支持的房间操作");
                let mut core = state.core.lock().await;
                if !core.active(&id, session) { break; }
                if *stop.borrow() { continue; }
                let result = op.and_then(|op| {
                    let retry = matches!(&op, Op::RetryVoice);
                    if retry && state.media.has_failed() {
                        return Err(VOICE_SERVICE_FAILED);
                    }
                    core.apply(&id, op, &mut sent)?;
                    retry_voice |= retry;
                    Ok(())
                });
                drop(core);
                if let Some(n) = request_id {
                    let reply=json!({"type":"result","requestId":n,"error":result.err()});
                    if !send(&mut ws,reply).await { break; }
                } else if let Err(e) = result {
                    if !send(&mut ws, json!({"type":"error","message":e})).await { break; }
                }
            }
        }
    }
    let mut core = state.core.lock().await;
    if core.active(&id, session) {
        let member = core.members.remove(&id).unwrap();
        core.members_version += 1;
        if let Some(membership) = member.membership {
            media::cleanup(&state, &mut core, id, membership);
        }
        state.refresh_voice(&mut core);
        core.notify();
    }
}

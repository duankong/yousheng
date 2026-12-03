use crate::{
    diagnostics::Diagnostics,
    lobby, network,
    preferences::{random_key, Profile},
};
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    process::Stdio,
    time::Duration,
};
use tokio::{net::TcpListener, process::Command, sync::watch, task::JoinHandle};

pub(crate) struct HostIdentity {
    key: [u8; 32],
    pub(crate) invite_key: String,
    credential: String,
}

impl From<&Profile> for HostIdentity {
    fn from(profile: &Profile) -> Self {
        let owner = iroh::SecretKey::from_bytes(&profile.host_key).public();
        Self {
            key: profile.host_key,
            invite_key: profile.invite_key.clone(),
            credential: profile.player_credential(&owner.to_string()),
        }
    }
}

pub struct Host {
    media: JoinHandle<()>,
    room: lobby::RoomControl,
    stop: watch::Sender<bool>,
    serve: JoinHandle<()>,
    pub overlay: network::HostEndpoint,
    pub gateway: u16,
    pub invite: String,
    pub credential: String,
}

fn unused_tcp_port() -> Result<u16, String> {
    std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| e.to_string())
}

impl Host {
    pub(crate) async fn start(
        identity: &HostIdentity,
        executable: &Path,
        owner_nickname: String,
        diagnostics: Diagnostics,
    ) -> Result<Self, String> {
        if !executable.is_file() {
            return Err("安装包缺少 LiveKit Server，请重新安装或先运行 prepare-livekit.ps1".into());
        }
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| e.to_string())?;
        let gateway = listener.local_addr().map_err(|e| e.to_string())?.port();
        let signaling = unused_tcp_port()?;
        let media_ip = network::local_ip();
        let media_port = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .and_then(|s| s.local_addr())
            .map_err(|e| e.to_string())?
            .port();
        let api_key = uuid::Uuid::new_v4().simple().to_string();
        let api_secret = hex::encode(random_key());
        // Keep the admin endpoint private. WebRTC authenticates the separate ICE/UDP port.
        // Clients initiate ICE toward a locally reachable UDP endpoint. The SFU
        // must not select a direct return route to a guest on the same LAN.
        // LiveKit rewrites every interface's ICE address to node_ip. Select its
        // matching UDP socket too, so a loopback or VPN socket cannot advertise
        // the same address as the socket the local client and tunnel reach.
        let config = format!("port: {signaling}\nbind_addresses: [127.0.0.1]\nrtc:\n  node_ip: {media_ip}\n  ips:\n    includes: [{media_ip}/32]\n  use_external_ip: false\n  use_ice_lite: true\n  udp_port: {media_port}\n  tcp_port: 0\n  enable_loopback_candidate: {}\nkeys:\n  {api_key}: {api_secret}\n", media_ip.is_loopback());
        let mut cmd = Command::new(executable);
        cmd.env("LIVEKIT_CONFIG", &config)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(test)]
        if let Some(path) = std::env::var_os("DUIPIN_TEST_SFU_LOG") {
            let log = std::fs::File::create(path).map_err(|e| e.to_string())?;
            cmd.env(
                "LIVEKIT_CONFIG",
                format!("{config}logging:\n  level: debug\n  pion_level: info\n"),
            )
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log);
            eprintln!("test SFU media {media_ip}:{media_port}, signaling 127.0.0.1:{signaling}");
        }
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let mut media = cmd.spawn().map_err(|e| format!("语音服务启动失败：{e}"))?;
        let ready = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Some(status) = media.try_wait().map_err(|e| e.to_string())? {
                    return Err(format!("语音服务启动后退出 ({status})"));
                }
                if tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, signaling))
                    .await
                    .is_ok()
                {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(90)).await;
            }
        })
        .await
        .map_err(|_| "等待语音服务启动超时".to_string())?;
        ready?;
        // Keep iroh's bind future off the optimized Windows IPC stack.
        let overlay = Box::pin(network::HostEndpoint::start(
            identity.key,
            identity.invite_key.clone(),
            gateway,
            SocketAddrV4::new(media_ip, media_port),
            diagnostics,
        ))
        .await?;
        let invite = overlay.invite(&identity.invite_key)?;
        let (stop, mut stopping) = watch::channel(false);
        let (router, room) = lobby::router_with_shutdown(
            lobby::Config {
                owner_identity: identity.credential.clone(),
                owner_nickname,
                invite_key: identity.invite_key.clone(),
                livekit_key: api_key,
                livekit_secret: api_secret,
                livekit_http_url: format!("http://127.0.0.1:{signaling}"),
            },
            stopping.clone(),
        )?;
        let media_room = room.clone();
        let mut media_stop = stopping.clone();
        let media = tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = async { let _ = media_stop.wait_for(|stopped| *stopped).await; } => {
                    let _ = media.kill().await;
                }
                _ = media.wait() => {
                    media_room.mark_voice_unavailable(&media_stop).await;
                }
            }
        });
        let serve = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stopping.wait_for(|v| *v).await;
                })
                .await;
        });
        Ok(Self {
            media,
            room,
            stop,
            serve,
            overlay,
            gateway,
            invite,
            credential: identity.credential.clone(),
        })
    }

    pub(crate) async fn stop_if_empty(&self) -> Result<(), String> {
        self.room.stop_if_empty(&self.stop).await
    }

    pub(crate) async fn reserve_handoff<E: From<String>>(
        &self,
        authorize: impl FnOnce(bool) -> Result<(), E>,
    ) -> Result<lobby::RoomHandoff, E> {
        self.room.reserve_handoff(&self.stop, authorize).await
    }

    pub async fn close(self) {
        self.stop.send_replace(true);
        self.overlay.close().await;
        self.serve.abort();
        let _ = self.media.await;
    }
}

//! The same authenticated peer connection carries lobby/signaling streams and
//! encrypted WebRTC UDP packets, whether iroh chooses a direct path or relay.
use crate::diagnostics::{Diagnostics, Event, Role, RoomDiagnostics, RoomPhase};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use bytes::Bytes;
use futures_util::{
    future::{select_ok, BoxFuture},
    stream::{self, BoxStream, FuturesUnordered},
    FutureExt, StreamExt,
};
use iroh::{
    address_lookup::{self, AddressLookup},
    endpoint::{
        default_relay_mode, presets, BindError, Builder, Connection, PathEvent, PathId,
        SendDatagramError,
    },
    Endpoint, EndpointAddr, EndpointId, SecretKey, TransportAddr, Watcher,
};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io::ErrorKind,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{timeout, timeout_at, Instant},
};

const ALPN: &[u8] = b"duipin/1";
const PREFIX: &str = "duipin://join/";
const MAX_INVITE_ADDRESS: usize = 16_000;
const MAX_PACKET: usize = 65509;
const MAX_FLOWS: usize = 64;
const FLOW_IDLE: Duration = Duration::from_secs(90);
const UDP_RECEIVE_RETRY_MIN: Duration = Duration::from_millis(20);
const UDP_RECEIVE_RETRY_MAX: Duration = Duration::from_secs(1);
const GUEST_RECEIVE_RETRYING_DELAY: Duration = Duration::from_millis(320);
// Noq evicts the oldest unsent datagrams first. Allow a full MTU and a
// short audio burst rather than replaying seconds of queued speech.
const MEDIA_DATAGRAM_BUFFER: usize = 2 * 1024;
const MAX_QUEUED_MEDIA_STREAMS: usize = 8;
const MEDIA_STREAM_SEND_TIMEOUT: Duration = Duration::from_secs(3);
const TRANSPORT_SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
type Result<T> = std::result::Result<T, String>;
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[derive(Clone, serde::Serialize)]
#[serde(tag = "transport_event", rename_all = "snake_case")]
pub(crate) enum TransportEvent {
    Sample {
        link_id: u64,
        role: Role,
        phase: TransportSamplePhase,
        #[serde(skip)]
        path_id: Option<PathId>,
        path: &'static str,
        rtt_ms: Option<f64>,
        selected_relay_region: Option<&'static str>,
        open_ip_paths: usize,
        quic_path_frames_sent: PathFrames,
        quic_path_frames_received: PathFrames,
        #[serde(skip_serializing_if = "Option::is_none")]
        host_links: Option<Box<HostLinkSummary>>,
        quic_packets_sent: u64,
        quic_packets_lost: u64,
        quic_udp_payload_bytes_sent: u64,
        quic_udp_payload_bytes_received: u64,
        quic_receive_idle_ms: u64,
        quic_receive_stalled: bool,
        quic_datagram_frames_sent: u64,
        quic_datagram_frames_received: u64,
        quic_datagram_send_buffer_free_bytes: usize,
        quic_datagram_send_buffer_empty_free_bytes: usize,
        quic_datagram_send_buffer_queued_payload_bytes: usize,
        forwarded_udp_quic_datagram_admitted_packets: u64,
        forwarded_udp_quic_datagram_admitted_bytes: u64,
        forwarded_udp_stream_queue_admitted_packets: u64,
        forwarded_udp_stream_queue_admitted_bytes: u64,
        forwarded_udp_receive_admitted_packets: u64,
        forwarded_udp_receive_admitted_bytes: u64,
        stale_audio_datagrams_discarded: u64,
        forwarded_udp_local_send_errors: u64,
        host_udp_receive_errors: u64,
        host_udp_receive_recoveries: u64,
        guest_udp_receive_errors: u64,
        guest_udp_receive_recoveries: u64,
        media_stream_fallbacks: u64,
        media_stream_fallback_oversized_packets: u64,
        media_stream_fallback_datagram_unavailable_packets: u64,
        media_stream_fallback_datagram_rejected_packets: u64,
        media_stream_queue_drops: u64,
        media_stream_queue_expirations: u64,
        media_stream_open_timeouts: u64,
        media_stream_write_timeouts: u64,
        media_stream_send_errors: u64,
        media_streams_finished: u64,
    },
    SelectedPathChanged {
        link_id: u64,
        role: Role,
        path: &'static str,
        rtt_ms: Option<f64>,
    },
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TransportSamplePhase {
    Initial,
    Periodic,
    Final,
}

#[derive(Default)]
struct UdpPayloadCounters {
    packets: AtomicU64,
    bytes: AtomicU64,
}

impl UdpPayloadCounters {
    fn record(&self, payload_bytes: usize) {
        self.bytes
            .fetch_add(payload_bytes as u64, Ordering::Relaxed);
        self.packets.fetch_add(1, Ordering::Relaxed);
    }

    fn sample(&self) -> (u64, u64) {
        (
            self.packets.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        )
    }
}

#[derive(Default)]
struct MediaCounters {
    udp_datagram: UdpPayloadCounters,
    udp_stream_queue: UdpPayloadCounters,
    udp_receive: UdpPayloadCounters,
    stale_audio: AtomicU64,
    local_send_errors: AtomicU64,
    host_receive_errors: AtomicU64,
    host_receive_recoveries: AtomicU64,
    guest_receive_errors: AtomicU64,
    guest_receive_recoveries: AtomicU64,
    guest_receive_retrying: AtomicBool,
    receive_progress: Mutex<Option<ReceiveProgress>>,
    oversized: AtomicU64,
    datagram_unavailable: AtomicU64,
    datagram_rejected: AtomicU64,
    queue_drops: AtomicU64,
    queue_expirations: AtomicU64,
    open_timeouts: AtomicU64,
    write_timeouts: AtomicU64,
    send_errors: AtomicU64,
    finished: AtomicU64,
}

impl MediaCounters {
    fn path_changed(&self, selected: Option<PathId>) {
        let mut progress = self.receive_progress.lock().unwrap();
        if selected.is_none() || progress.as_ref().is_some_and(|p| p.path_id != selected) {
            *progress = None;
        }
    }

    async fn forward_to_local_udp(
        &self,
        payload_bytes: usize,
        send: impl Future<Output = std::io::Result<usize>>,
    ) {
        self.udp_receive.record(payload_bytes);
        // Local UDP failures affect this packet only. Keep the bridge serving
        // voice on other packets and TCP streams for the lobby and chat.
        if send.await.is_err() {
            self.local_send_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn transport_label(address: &TransportAddr) -> &'static str {
    if address.is_relay() {
        "relay"
    } else if address.is_ip() {
        "direct"
    } else {
        "unknown"
    }
}

// Counts include retransmissions. Never log endpoint addresses or custom relay URLs.
#[derive(Clone, serde::Serialize)]
pub(crate) struct PathFrames {
    add_address: u64,
    reach_out: u64,
    path_challenge: u64,
    path_response: u64,
}

impl From<&iroh::endpoint::FrameStats> for PathFrames {
    fn from(stats: &iroh::endpoint::FrameStats) -> Self {
        Self {
            add_address: stats.add_address,
            reach_out: stats.reach_out,
            path_challenge: stats.path_challenge,
            path_response: stats.path_response,
        }
    }
}

fn relay_region(address: &TransportAddr) -> Option<&'static str> {
    use iroh::defaults::prod;
    let TransportAddr::Relay(url) = address else {
        return None;
    };
    let host = url.host_str()?.trim_end_matches('.');
    let region = [
        (prod::AP_RELAY_HOSTNAME, "aps1"),
        (prod::EU_RELAY_HOSTNAME, "euc1"),
        (prod::NA_EAST_RELAY_HOSTNAME, "use1"),
        (prod::NA_WEST_RELAY_HOSTNAME, "usw1"),
    ]
    .into_iter()
    .find(|(name, _)| name.trim_end_matches('.') == host);
    Some(region.map_or("other", |(_, label)| label))
}

#[derive(Clone, Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostLinkSummary {
    pub(crate) direct: usize,
    pub(crate) relay: usize,
    pub(crate) unknown: usize,
    pub(crate) queued_datagram_bytes: usize,
    pub(crate) direct_max_rtt_ms: Option<f64>,
    pub(crate) relay_max_rtt_ms: Option<f64>,
    pub(crate) direct_send_kbps: Option<f64>,
    pub(crate) relay_send_kbps: Option<f64>,
    pub(crate) oldest_sample_age_ms: Option<u64>,
    pub(crate) stale_links: usize,
    pub(crate) sampled_relay_links: usize,
    pub(crate) slow_relay_links: usize,
    pub(crate) stalled_links: usize,
    pub(crate) relay_pressure: bool,
}

const MAX_SAMPLE_AGE: Duration = TRANSPORT_SAMPLE_INTERVAL.saturating_mul(2);

// Only observe at the sampling boundary. Quiet speakers still receive QUIC ACKs.
// Count silence only while the local bridge keeps offering media on the same path.
struct ReceiveProgress {
    at: Instant,
    path_id: Option<PathId>,
    sent: u64,
    received: u64,
    idle_since: Option<Instant>,
    last_send: Instant,
}

impl ReceiveProgress {
    fn sample(
        previous: Option<&Self>,
        at: Instant,
        path_id: Option<PathId>,
        sent: u64,
        received: u64,
    ) -> Self {
        let mut sample = Self {
            at,
            path_id,
            sent,
            received,
            idle_since: None,
            last_send: at,
        };
        let Some(prev) = previous else { return sample };
        if path_id.is_none()
            || path_id != prev.path_id
            || received != prev.received
            || sent < prev.sent
            || at.duration_since(prev.at) >= MAX_SAMPLE_AGE
        {
            return sample;
        }
        if sent > prev.sent {
            sample.idle_since = Some(prev.idle_since.unwrap_or(prev.at));
        } else if at.duration_since(prev.last_send) < Duration::from_millis(500) {
            // Accelerated diagnostics can sample between Opus DTX packets.
            sample.last_send = prev.last_send;
            sample.idle_since = prev.idle_since;
        }
        sample
    }

    fn idle_ms(&self) -> u64 {
        self.idle_since
            .map_or(0, |start| self.at.duration_since(start).as_millis() as u64)
    }

    fn stalled(&self) -> bool {
        self.idle_ms() >= 4000
    }
}

struct HostLinkSample {
    at: Instant,
    path_id: Option<PathId>,
    path: &'static str,
    rtt_ms: Option<f64>,
    baseline_ms: Option<f64>,
    slow_since: Option<Instant>,
    stalled: bool,
    sent_bytes: u64,
    send_kbps: Option<f64>,
    queued_datagram_bytes: usize,
}

impl HostLinkSample {
    fn new(
        previous: Option<&Self>,
        at: Instant,
        path_id: Option<PathId>,
        path: &'static str,
        rtt_ms: Option<f64>,
        sent_bytes: u64,
        queued_datagram_bytes: usize,
    ) -> Self {
        let mut sample = Self {
            at,
            path_id,
            path,
            rtt_ms,
            baseline_ms: rtt_ms,
            slow_since: None,
            stalled: false,
            sent_bytes,
            send_kbps: None,
            queued_datagram_bytes,
        };
        let Some(prev) = previous else { return sample };
        let elapsed = at.saturating_duration_since(prev.at);
        if path_id.is_none()
            || path_id != prev.path_id
            || path != prev.path
            || elapsed.is_zero()
            || elapsed > MAX_SAMPLE_AGE
            || sent_bytes < prev.sent_bytes
        {
            return sample;
        }
        sample.send_kbps =
            Some((sent_bytes - prev.sent_bytes) as f64 * 0.008 / elapsed.as_secs_f64());
        if let (Some(rtt), Some(base)) = (rtt_ms, prev.baseline_ms) {
            sample.baseline_ms = Some(base.min(rtt));
            if path == "relay" && rtt > 500. && rtt - base >= 250. {
                sample.slow_since = Some(prev.slow_since.unwrap_or(at));
            }
        }
        sample
    }
}

fn host_link_summary(
    links: &HashMap<u64, HostLinkSample>,
    now: Instant,
) -> (HostLinkSummary, Option<Instant>) {
    let mut summary = HostLinkSummary::default();
    let mut oldest = None;
    for sample in links.values() {
        let age = now.saturating_duration_since(sample.at);
        oldest = Some(oldest.unwrap_or(sample.at).min(sample.at));
        if age > MAX_SAMPLE_AGE {
            summary.stale_links += 1;
            summary.unknown += 1;
            continue;
        }
        summary.queued_datagram_bytes += sample.queued_datagram_bytes;
        let (max_rtt, rate) = match sample.path {
            "direct" => {
                summary.direct += 1;
                (
                    &mut summary.direct_max_rtt_ms,
                    &mut summary.direct_send_kbps,
                )
            }
            "relay" => {
                summary.relay += 1;
                if sample.send_kbps.is_some() && sample.rtt_ms.is_some() {
                    summary.sampled_relay_links += 1;
                }
                // A nominal 2 s tick may arrive early. Even at the accelerated
                // 50 ms test cadence, require sustained high RTT, not two spikes.
                if sample.slow_since.is_some_and(|start| {
                    sample.at.duration_since(start) >= Duration::from_millis(1500)
                }) {
                    summary.slow_relay_links += 1;
                }
                (&mut summary.relay_max_rtt_ms, &mut summary.relay_send_kbps)
            }
            _ => {
                summary.unknown += 1;
                continue;
            }
        };
        summary.stalled_links += usize::from(sample.stalled);
        if let Some(rtt) = sample.rtt_ms {
            *max_rtt = Some(max_rtt.unwrap_or_default().max(rtt));
        }
        if let Some(kbps) = sample.send_kbps {
            *rate = Some(rate.unwrap_or_default() + kbps);
        }
    }
    summary.oldest_sample_age_ms =
        oldest.map(|at| now.saturating_duration_since(at).as_millis() as u64);
    summary.relay_pressure = summary.slow_relay_links >= 2;
    (summary, oldest)
}

#[derive(Default)]
struct HostSnapshot {
    links: HashMap<u64, HostLinkSample>,
    summary: HostLinkSummary,
    oldest: Option<Instant>,
}

impl HostSnapshot {
    fn update(
        &mut self,
        changes: &[(u64, Option<PathId>)],
        events: &[TransportEvent],
        now: Instant,
    ) -> HostLinkSummary {
        // Notifications can lag behind a sample. Never replace a measured path
        // with an event's path, and discard history after a gap in the stream.
        for (id, selected) in changes {
            if let Some(link) = self.links.get_mut(id) {
                if selected.is_none() || *selected != link.path_id {
                    link.path_id = None;
                    link.path = "unknown";
                }
            }
        }
        for event in events {
            match *event {
                TransportEvent::SelectedPathChanged { .. } => continue,
                TransportEvent::Sample {
                    link_id,
                    phase: TransportSamplePhase::Final,
                    ..
                } => {
                    self.links.remove(&link_id);
                }
                TransportEvent::Sample {
                    link_id,
                    path_id,
                    path,
                    rtt_ms,
                    quic_receive_stalled,
                    quic_udp_payload_bytes_sent,
                    quic_datagram_send_buffer_queued_payload_bytes,
                    ..
                } => {
                    let mut sample = HostLinkSample::new(
                        self.links.get(&link_id),
                        now,
                        path_id,
                        path,
                        rtt_ms,
                        quic_udp_payload_bytes_sent,
                        quic_datagram_send_buffer_queued_payload_bytes,
                    );
                    sample.stalled = quic_receive_stalled;
                    self.links.insert(link_id, sample);
                }
            }
        }
        (self.summary, self.oldest) = host_link_summary(&self.links, now);
        self.summary.clone()
    }

    fn summary(&self, now: Instant) -> HostLinkSummary {
        let mut summary = self.summary.clone();
        if let Some(oldest) = self.oldest {
            let age = now.saturating_duration_since(oldest);
            if age > MAX_SAMPLE_AGE {
                return host_link_summary(&self.links, now).0;
            }
            summary.oldest_sample_age_ms = Some(age.as_millis() as u64);
        }
        summary
    }
}

type SampleTransport = Box<dyn Fn(TransportSamplePhase) -> TransportEvent + Send>;
enum HostUpdate {
    Open(u64, SampleTransport),
    Selected(u64, PathId, &'static str, Option<f64>),
    Lagged(u64),
    Closed(u64),
}
type HostLinks = mpsc::Sender<HostUpdate>;

// One clock per host. Read Noq and write diagnostics outside the details lock.
async fn sample_host(
    mut updates: mpsc::Receiver<HostUpdate>,
    snapshot: Arc<Mutex<HostSnapshot>>,
    diagnostics: Diagnostics,
    sample_interval: Duration,
) {
    let mut sources = HashMap::<u64, SampleTransport>::new();
    let mut pending = Vec::new();
    let mut changes = Vec::new();
    let mut events = Vec::new();
    let batch_size = updates.max_capacity();
    let mut interval = tokio::time::interval_at(Instant::now() + sample_interval, sample_interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        // Drain the bounded control queue before a due tick, and still sample
        // once per interval when path events keep arriving.
        let periodic = tokio::select! {
            biased;
            count = updates.recv_many(&mut pending, batch_size) => {
                if count == 0 { return; }
                !sources.is_empty() && interval.tick().now_or_never().is_some()
            }
            _ = interval.tick(), if !sources.is_empty() => true,
        };
        let mut opened = HashSet::new();
        for update in pending.drain(..) {
            match update {
                HostUpdate::Open(id, sample) => {
                    if sources.is_empty() {
                        interval.reset();
                    }
                    events.push(sample(TransportSamplePhase::Initial));
                    if periodic {
                        opened.insert(id);
                    }
                    sources.insert(id, sample);
                }
                HostUpdate::Selected(link_id, id, path, rtt_ms) => {
                    changes.push((link_id, Some(id)));
                    events.push(TransportEvent::SelectedPathChanged {
                        link_id,
                        role: Role::Host,
                        path,
                        rtt_ms,
                    });
                }
                HostUpdate::Lagged(id) => changes.push((id, None)),
                HostUpdate::Closed(id) => {
                    if let Some(sample) = sources.remove(&id) {
                        events.push(sample(TransportSamplePhase::Final));
                    }
                }
            }
        }
        if periodic {
            for (id, sample) in &sources {
                if !opened.contains(id) {
                    events.push(sample(TransportSamplePhase::Periodic));
                }
            }
        }
        let summary = snapshot
            .lock()
            .unwrap()
            .update(&changes, &events, Instant::now());
        changes.clear();
        for mut event in events.drain(..) {
            if let TransportEvent::Sample { host_links, .. } = &mut event {
                *host_links = Some(Box::new(summary.clone()));
            }
            diagnostics.record(Event::Transport(event));
        }
    }
}

fn observe_transport(
    conn: &Connection,
    role: Role,
    diagnostics: Diagnostics,
    media: Arc<MediaCounters>,
    sample_interval: Duration,
    host_links: Option<HostLinks>,
) {
    let link_id = diagnostics.next_id();
    // Capture the free space before any bridge packets are sent. Noq subtracts
    // a fixed entry overhead and the current payload bytes, clamped at zero.
    let empty_datagram_space = conn.datagram_send_buffer_space();
    let changes = media.clone();
    let mut paths = conn.path_events().inspect(move |event| match event {
        PathEvent::Selected { id, .. } => changes.path_changed(Some(*id)),
        PathEvent::Lagged { .. } => changes.path_changed(None),
        _ => {}
    });
    let conn = conn.clone();
    tokio::spawn(async move {
        let source = conn.clone();
        let sample = move |phase| {
            let paths = source.paths();
            let selected = paths.iter().find(|p| p.is_selected());
            let path_id = selected.as_ref().map(|p| p.id());
            let address = selected.as_ref().map(|p| p.remote_addr());
            let quic = source.stats();
            let free_datagram_space = source.datagram_send_buffer_space();
            let queued_datagram_bytes = empty_datagram_space.saturating_sub(free_datagram_space);
            let (datagram_packets, datagram_bytes) = media.udp_datagram.sample();
            let (stream_queue_packets, stream_queue_bytes) = media.udp_stream_queue.sample();
            let (receive_packets, receive_bytes) = media.udp_receive.sample();
            let mut progress = media.receive_progress.lock().unwrap();
            let next = ReceiveProgress::sample(
                progress.as_ref(),
                Instant::now(),
                path_id,
                datagram_packets.saturating_add(stream_queue_packets),
                quic.udp_rx.bytes,
            );
            let quic_receive_idle_ms = next.idle_ms();
            let quic_receive_stalled = next.stalled();
            *progress = Some(next);
            drop(progress);
            TransportEvent::Sample {
                link_id,
                role,
                phase,
                path_id,
                path: address.map_or("unknown", transport_label),
                rtt_ms: selected.as_ref().map(|p| p.rtt().as_secs_f64() * 1000.0),
                selected_relay_region: address.and_then(relay_region),
                open_ip_paths: paths.iter().filter(|p| p.is_ip()).count(),
                quic_path_frames_sent: (&quic.frame_tx).into(),
                quic_path_frames_received: (&quic.frame_rx).into(),
                host_links: None,
                quic_packets_sent: quic.sent_packets,
                quic_packets_lost: quic.lost_packets,
                quic_udp_payload_bytes_sent: quic.udp_tx.bytes,
                quic_udp_payload_bytes_received: quic.udp_rx.bytes,
                quic_receive_idle_ms,
                quic_receive_stalled,
                quic_datagram_frames_sent: quic.frame_tx.datagram,
                quic_datagram_frames_received: quic.frame_rx.datagram,
                quic_datagram_send_buffer_free_bytes: free_datagram_space,
                quic_datagram_send_buffer_empty_free_bytes: empty_datagram_space,
                quic_datagram_send_buffer_queued_payload_bytes: queued_datagram_bytes,
                forwarded_udp_quic_datagram_admitted_packets: datagram_packets,
                forwarded_udp_quic_datagram_admitted_bytes: datagram_bytes,
                forwarded_udp_stream_queue_admitted_packets: stream_queue_packets,
                forwarded_udp_stream_queue_admitted_bytes: stream_queue_bytes,
                forwarded_udp_receive_admitted_packets: receive_packets,
                forwarded_udp_receive_admitted_bytes: receive_bytes,
                stale_audio_datagrams_discarded: media.stale_audio.load(Ordering::Relaxed),
                forwarded_udp_local_send_errors: media.local_send_errors.load(Ordering::Relaxed),
                host_udp_receive_errors: media.host_receive_errors.load(Ordering::Relaxed),
                host_udp_receive_recoveries: media.host_receive_recoveries.load(Ordering::Relaxed),
                guest_udp_receive_errors: media.guest_receive_errors.load(Ordering::Relaxed),
                guest_udp_receive_recoveries: media
                    .guest_receive_recoveries
                    .load(Ordering::Relaxed),
                media_stream_fallbacks: stream_queue_packets,
                media_stream_fallback_oversized_packets: media.oversized.load(Ordering::Relaxed),
                media_stream_fallback_datagram_unavailable_packets: media
                    .datagram_unavailable
                    .load(Ordering::Relaxed),
                media_stream_fallback_datagram_rejected_packets: media
                    .datagram_rejected
                    .load(Ordering::Relaxed),
                media_stream_queue_drops: media.queue_drops.load(Ordering::Relaxed),
                media_stream_queue_expirations: media.queue_expirations.load(Ordering::Relaxed),
                media_stream_open_timeouts: media.open_timeouts.load(Ordering::Relaxed),
                media_stream_write_timeouts: media.write_timeouts.load(Ordering::Relaxed),
                media_stream_send_errors: media.send_errors.load(Ordering::Relaxed),
                media_streams_finished: media.finished.load(Ordering::Relaxed),
            }
        };
        if let Some(links) = host_links {
            if links
                .send(HostUpdate::Open(link_id, Box::new(sample)))
                .await
                .is_err()
            {
                return;
            }
            let closed = conn.closed();
            tokio::pin!(closed);
            loop {
                tokio::select! {
                    biased;
                    _ = &mut closed => break,
                    Some(event) = paths.next() => {
                        let update = match event {
                            PathEvent::Selected { id, remote_addr, .. } => {
                                let path = transport_label(&remote_addr);
                                let rtt = conn.rtt(id).map(|rtt| rtt.as_secs_f64() * 1000.0);
                                HostUpdate::Selected(link_id, id, path, rtt)
                            }
                            PathEvent::Lagged { .. } => HostUpdate::Lagged(link_id),
                            _ => continue,
                        };
                        if links.send(update).await.is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = links.send(HostUpdate::Closed(link_id)).await;
            return;
        }
        let sample = |phase| diagnostics.record(Event::Transport(sample(phase)));
        sample(TransportSamplePhase::Initial);
        let mut interval =
            tokio::time::interval_at(Instant::now() + sample_interval, sample_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let closed = conn.closed();
        tokio::pin!(closed);
        loop {
            tokio::select! {
                biased;
                _ = &mut closed => break,
                Some(event) = paths.next() => {
                    if let PathEvent::Selected { id, remote_addr, .. } = event {
                        diagnostics.record(Event::Transport(TransportEvent::SelectedPathChanged {
                            link_id,
                            role,
                            path: transport_label(&remote_addr),
                            rtt_ms: conn.rtt(id).map(|rtt| rtt.as_secs_f64() * 1000.0),
                        }));
                    }
                    // A stream of path changes must not starve periodic sampling.
                    if interval.tick().now_or_never().is_some() {
                        sample(TransportSamplePhase::Periodic);
                    }
                },
                _ = interval.tick() => sample(TransportSamplePhase::Periodic),
            }
        }
        sample(TransportSamplePhase::Final);
    });
}

pub(crate) fn local_ip() -> Ipv4Addr {
    let route = || {
        let sock = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
        // UDP connect asks Windows for its chosen interface without sending a packet.
        sock.connect("192.0.2.1:9").ok()?;
        match sock.local_addr().ok()?.ip() {
            std::net::IpAddr::V4(ip) => Some(ip),
            _ => None,
        }
    };
    route().unwrap_or(Ipv4Addr::LOCALHOST)
}

fn force_relay() -> bool {
    std::env::var("DUIPIN_FORCE_RELAY").as_deref() == Ok("1")
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static TEST_RELAY: iroh::RelayMap;
    pub(crate) static TEST_RELAY_WITH_IP: bool;
    pub(crate) static TEST_HOST_RELAY_PROXY: url::Url;
    pub(crate) static TEST_DATAGRAM_SEND_BUFFER_BYTES: usize;
    pub(crate) static TEST_TRANSPORT_SAMPLE_INTERVAL: Duration;
    pub(crate) static TEST_HOST_RECEIVE_FAULT: Option<Arc<TestHostReceiveFault>>;
    static TEST_GUEST_RECEIVE_FAULT: std::cell::RefCell<Option<ReceiveFault>>;
}

#[cfg(test)]
type ReceiveFaultAck = oneshot::Sender<(Instant, u16)>;
#[cfg(test)]
pub(crate) type HostReceiveInjection = mpsc::Sender<ReceiveFaultAck>;
#[cfg(test)]
type ReceiveFault = mpsc::Receiver<ReceiveFaultAck>;

#[cfg(test)]
pub(crate) struct TestHostReceiveFault {
    flow: Option<u16>,
    receiver: std::sync::Mutex<Option<ReceiveFault>>,
}

#[cfg(test)]
impl TestHostReceiveFault {
    fn channel(flow: Option<u16>, capacity: usize) -> (Arc<Self>, HostReceiveInjection) {
        let (inject, receiver) = mpsc::channel(capacity);
        (
            Arc::new(Self {
                flow,
                receiver: std::sync::Mutex::new(Some(receiver)),
            }),
            inject,
        )
    }

    pub(crate) fn for_srtp() -> (Arc<Self>, HostReceiveInjection) {
        Self::channel(None, 1)
    }
}

fn transport_sample_interval() -> Duration {
    #[cfg(test)]
    if let Ok(interval) = TEST_TRANSPORT_SAMPLE_INTERVAL.try_with(|interval| *interval) {
        return interval;
    }
    TRANSPORT_SAMPLE_INTERVAL
}

// A room's public identity survives restarts. Keep its LAN port reproducible
// even for clients that only have an invitation from a random-port release.
fn host_port(id: EndpointId) -> u16 {
    let bytes = id.as_bytes();
    20_000 + u16::from_be_bytes([bytes[0], bytes[1]]) % 20_000
}

fn endpoint_builder(port: u16) -> Builder {
    let mut builder = Endpoint::builder(presets::N0);
    if port != 0 {
        builder = builder
            .bind_addr((Ipv4Addr::UNSPECIFIED, port))
            .expect("first IPv4 bind");
    }
    let bytes = MEDIA_DATAGRAM_BUFFER;
    #[cfg(test)]
    let bytes = TEST_DATAGRAM_SEND_BUFFER_BYTES
        .try_with(|b| *b)
        .unwrap_or(bytes);
    let builder = builder.transport_config(
        iroh::endpoint::QuicTransportConfig::builder()
            .datagram_send_buffer_size(bytes)
            .build(),
    );
    #[cfg(test)]
    let builder = match TEST_RELAY.try_with(Clone::clone) {
        Ok(map) => {
            let builder = builder
                .clear_address_lookup()
                .relay_mode(iroh::RelayMode::Custom(map));
            return if TEST_RELAY_WITH_IP.try_with(|allow| *allow).unwrap_or(false) {
                builder
            } else {
                builder.clear_ip_transports()
            };
        }
        Err(_) => builder,
    };
    if force_relay() {
        builder.clear_ip_transports()
    } else {
        builder
    }
}

// ICE consent keeps an active UDP flow fresh. Remove the least recently active
// source at capacity so media reconnections never exhaust a guest session.
struct Flows<T>(HashMap<u16, (Instant, T)>);
impl<T> Flows<T> {
    fn new() -> Self {
        Self(HashMap::new())
    }
    fn expire(&mut self) {
        self.0.retain(|_, (last, _)| last.elapsed() < FLOW_IDLE);
    }
    fn get(&mut self, id: u16) -> Option<&T> {
        let (last, value) = self.0.get_mut(&id)?;
        *last = Instant::now();
        Some(value)
    }
    fn insert(&mut self, id: u16, value: T) -> &T {
        if self.0.len() >= MAX_FLOWS && !self.0.contains_key(&id) {
            if let Some(old) = self
                .0
                .iter()
                .min_by_key(|(_, (last, _))| *last)
                .map(|(&id, _)| id)
            {
                self.0.remove(&old);
            }
        }
        let entry = self.0.entry(id).insert_entry((Instant::now(), value));
        &entry.into_mut().1
    }
}

struct HostFlow {
    socket: Arc<UdpSocket>,
    receiver: JoinHandle<()>,
}

impl HostFlow {
    fn start(socket: UdpSocket, outgoing: Arc<OutgoingPackets>, id: u16) -> Self {
        let socket = Arc::new(socket);
        let receiving = socket.clone();
        #[cfg(test)]
        let peer = outgoing.conn.remote_id();
        #[cfg(test)]
        let fault = TEST_HOST_RECEIVE_FAULT
            .try_with(Clone::clone)
            .ok()
            .flatten();
        #[cfg(test)]
        let (mut receive_fault, mut select_srtp_flow) = match fault {
            Some(fault) if fault.flow == Some(id) => (fault.receiver.lock().unwrap().take(), None),
            Some(fault) if fault.flow.is_none() => (None, Some(fault)),
            _ => (None, None),
        };
        let receiver = tokio::spawn(async move {
            let pump = async {
                let mut buf = vec![0; MAX_PACKET];
                let mut retry_delay = UDP_RECEIVE_RETRY_MIN;
                loop {
                    #[cfg(not(test))]
                    let received = receiving.recv(&mut buf).await;
                    #[cfg(test)]
                    let received = tests::recv_with_fault(
                        &receiving,
                        receiving.recv(&mut buf),
                        &mut receive_fault,
                    )
                    .await;
                    let n = match received {
                        Ok(n) => n,
                        Err(_) => {
                            // Keep the port for the existing ICE candidate, even when only
                            // the SFU is sending. Pace retries for an unhealthy socket.
                            outgoing
                                .counters
                                .host_receive_errors
                                .fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(retry_delay).await;
                            retry_delay = (retry_delay * 2).min(UDP_RECEIVE_RETRY_MAX);
                            continue;
                        }
                    };
                    if retry_delay > UDP_RECEIVE_RETRY_MIN {
                        outgoing
                            .counters
                            .host_receive_recoveries
                            .fetch_add(1, Ordering::Relaxed);
                        retry_delay = UDP_RECEIVE_RETRY_MIN;
                    }
                    #[cfg(test)]
                    if select_srtp_flow.is_some()
                        && n >= 12
                        && buf[0] >> 6 == 2
                        && !(192..=223).contains(&buf[1])
                    {
                        // Select one flow that actually carries LiveKit SRTP.
                        let fault = select_srtp_flow.take().unwrap();
                        receive_fault = fault.receiver.lock().unwrap().take();
                    }
                    #[cfg(test)]
                    {
                        use crate::scenario_tests::{lose_sfu_audio, rtp_trace};
                        if lose_sfu_audio(peer, id, &buf[..n]) {
                            rtp_trace::packet("sfu-drop", peer, id, &buf[..n]);
                            continue;
                        }
                        rtp_trace::packet("sfu-out", peer, id, &buf[..n]);
                    }
                    if outgoing.send(id, &buf[..n]).is_err() {
                        return;
                    }
                }
            };
            tokio::select! {
                _ = outgoing.conn.closed() => {}
                _ = pump => {}
            }
        });
        Self { socket, receiver }
    }
}

impl Drop for HostFlow {
    fn drop(&mut self) {
        self.receiver.abort();
    }
}

pub struct Ticket {
    pub address: EndpointAddr,
    pub key: String,
}
impl Ticket {
    pub fn parse(invite: &str) -> Result<Self> {
        let invite = invite.trim();
        let web_url;
        let invite = if invite.starts_with("https://") {
            web_url = url::Url::parse(invite).map_err(err)?;
            web_url.fragment().ok_or("链接缺少房间邀请")?
        } else {
            invite
        };
        let parts = invite
            .trim()
            .strip_prefix(PREFIX)
            .and_then(|s| s.split_once('#'))
            .ok_or("请粘贴完整的友声邀请链接")?;
        if parts.0.len() > MAX_INVITE_ADDRESS
            || parts.1.len() != 64
            || !parts.1.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("邀请格式无效".into());
        }
        Ok(Self {
            address: Self::decode_address(parts.0.as_bytes())?,
            key: parts.1.into(),
        })
    }

    fn decode_address(encoded: &[u8]) -> Result<EndpointAddr> {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).map_err(err)?).map_err(err)
    }

    fn encode_address(address: &EndpointAddr) -> Result<String> {
        let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(address).map_err(err)?);
        if encoded.len() > MAX_INVITE_ADDRESS {
            return Err("房间邀请地址过长".into());
        }
        Ok(encoded)
    }

    // Only the authenticated host can advertise a new shareable address. Keep
    // the original HTTPS wrapper and key, never a guest's observed LAN route.
    fn refreshed_invite(&self, original: String, address: &[u8]) -> String {
        let Ok(mut current) = Self::decode_address(address) else {
            return original;
        };
        if current.id != self.address.id || current.is_empty() || current == self.address {
            return original;
        }
        let Some((base, _)) = original.rsplit_once(PREFIX) else {
            return original;
        };
        // LAN can be ready before the relay. Keep the previous relay as a
        // dial candidate only until the host supplies its new one.
        if current.relay_urls().next().is_none() {
            current
                .addrs
                .extend(self.address.relay_urls().cloned().map(TransportAddr::Relay));
        }
        let Ok(encoded) = Self::encode_address(&current) else {
            return original;
        };
        format!("{base}{PREFIX}{encoded}#{}", self.key)
    }

    fn preferred_lan(&self) -> Option<EndpointAddr> {
        // NAT can remap a public port. Only infer new local IPv4 candidates.
        let mut address = EndpointAddr::new(self.address.id);
        let port = host_port(address.id);
        for socket in self.address.ip_addrs() {
            let SocketAddr::V4(addr) = socket else {
                continue;
            };
            let ip = *addr.ip();
            if ip.is_private() || ip.is_loopback() || ip.is_link_local() {
                address = address.with_ip_addr((ip, port).into());
            }
        }
        address
            .addrs
            .retain(|addr| !self.address.addrs.contains(addr));
        (!address.is_empty()).then_some(address)
    }
}

// A canceled join or the losing dial must also close its endpoint, without
// waiting for QUIC to drain on the successful connection's critical path.
struct RoomEndpoint(Endpoint);

impl std::ops::Deref for RoomEndpoint {
    type Target = Endpoint;
    fn deref(&self) -> &Endpoint {
        &self.0
    }
}

impl Drop for RoomEndpoint {
    fn drop(&mut self) {
        if self.is_closed() {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let endpoint = self.0.clone();
            runtime.spawn(async move { endpoint.close().await });
        }
    }
}

pub struct HostEndpoint {
    ep: RoomEndpoint,
    accept: JoinHandle<()>,
    links: Arc<Mutex<HostSnapshot>>,
}
impl HostEndpoint {
    pub async fn start(
        seed: [u8; 32],
        key: String,
        gateway: u16,
        media: SocketAddrV4,
        diagnostics: Diagnostics,
    ) -> Result<Self> {
        let secret = SecretKey::from_bytes(&seed);
        let bind = |port| {
            let builder = endpoint_builder(port);
            #[cfg(test)]
            let builder = match TEST_HOST_RELAY_PROXY.try_with(Clone::clone) {
                Ok(proxy) => builder.proxy_url(proxy),
                Err(_) => builder,
            };
            builder
                .secret_key(secret.clone())
                .alpns(vec![ALPN.to_vec()])
                .bind()
        };
        let ep = match bind(host_port(secret.public())).await {
            // Another room or a Windows port reservation may own this port.
            Err(BindError::Sockets { source, .. })
                if matches!(
                    source.kind(),
                    ErrorKind::AddrInUse | ErrorKind::PermissionDenied
                ) =>
            {
                bind(0).await
            }
            result => result,
        }
        .map_err(err)?;
        let sample_interval = transport_sample_interval();
        #[cfg(test)]
        let receive_fault = TEST_HOST_RECEIVE_FAULT
            .try_with(Clone::clone)
            .ok()
            .flatten();
        let endpoint = ep.clone();
        let links = Arc::new(Mutex::new(HostSnapshot::default()));
        let (accepted_links, updates) = mpsc::channel(64);
        tokio::spawn(sample_host(
            updates,
            links.clone(),
            diagnostics.clone(),
            sample_interval,
        ));
        let accept = tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let key = key.clone();
                let address = endpoint.watch_addr();
                let diagnostics = diagnostics.clone();
                let links = accepted_links.clone();
                #[cfg(test)]
                let receive_fault = receive_fault.clone();
                tokio::spawn(async move {
                    let Ok(Ok(conn)) = timeout(Duration::from_secs(12), incoming).await else {
                        return;
                    };
                    let run = run_host(
                        &conn,
                        (key, address),
                        gateway,
                        media,
                        diagnostics,
                        sample_interval,
                        Some(links),
                    );
                    #[cfg(test)]
                    let run = TEST_HOST_RECEIVE_FAULT.scope(receive_fault, run);
                    if run.await.is_err() {
                        conn.close(1u8.into(), b"end")
                    }
                });
            }
        });
        Ok(Self {
            ep: RoomEndpoint(ep),
            accept,
            links,
        })
    }
    pub(crate) fn connection_summary(&self) -> HostLinkSummary {
        self.links.lock().unwrap().summary(Instant::now())
    }
    #[cfg(test)]
    pub fn id(&self) -> String {
        self.ep.id().to_string()
    }
    #[cfg(test)]
    pub async fn wait_for_relay(&self) -> Result<()> {
        timeout(Duration::from_secs(12), self.ep.online())
            .await
            .map_err(|_| "test host did not register with its relay".into())
    }
    pub fn invite(&self, key: &str) -> Result<String> {
        Self::encode_invite(self.ep.addr(), key)
    }
    // Only sharing an invitation needs internet relay discovery. A host can
    // accept local players as soon as its endpoint and the voice server bind.
    pub fn share_invite(
        &self,
        key: String,
    ) -> impl std::future::Future<Output = Result<String>> + 'static {
        // The room can close before the caller polls this future. An Endpoint
        // clone here would keep its LAN port busy across a reopen.
        let closed = self.ep.closed();
        let mut address = self.ep.watch_addr();
        let mut online = self.ep.home_relay_status().map(|relays| {
            relays
                .iter()
                .any(|relay| relay.is_connected())
                .then_some(())
        });
        async move {
            let required = force_relay();
            let wait = Duration::from_secs(if required { 12 } else { 2 });
            tokio::select! {
                biased;
                _ = closed => return Err("本机房间已关闭".into()),
                _ = online.initialized() => {},
                _ = tokio::time::sleep(wait) => if required {
                    return Err("强制中转模式无法连接公共中转服务".into());
                },
            }
            Self::encode_invite(address.get(), &key)
        }
    }
    fn encode_invite(address: EndpointAddr, key: &str) -> Result<String> {
        let direct = format!("{PREFIX}{}#{key}", Ticket::encode_address(&address)?);
        if let Some(base) = option_env!("DUIPIN_INVITE_BASE").filter(|v| !v.is_empty()) {
            let mut url = url::Url::parse(base).map_err(err)?;
            if url.scheme() != "https" {
                return Err("邀请页需要 HTTPS 地址".into());
            }
            url.set_fragment(Some(&direct));
            Ok(url.to_string())
        } else {
            Ok(direct)
        }
    }
    pub async fn close(mut self) {
        self.accept.abort();
        let _ = (&mut self.accept).await;
        self.ep.close().await;
    }
}
impl Drop for HostEndpoint {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

async fn run_host(
    conn: &Connection,
    (key, mut address): (String, impl Watcher<Value = EndpointAddr>),
    gateway: u16,
    media: SocketAddrV4,
    diagnostics: Diagnostics,
    sample_interval: Duration,
    links: Option<HostLinks>,
) -> Result<()> {
    #[cfg(test)]
    let peer = conn.remote_id();
    timeout(Duration::from_secs(8), async move {
        let (mut tx, mut rx) = conn.accept_bi().await.map_err(err)?;
        let mut supplied = [0u8; 64];
        rx.read_exact(&mut supplied).await.map_err(err)?;
        if !bool::from(supplied.as_slice().ct_eq(key.as_bytes())) {
            return Err("邀请无效".into());
        }
        // Piggyback on authentication without waiting for relay discovery.
        let mut reply = String::from("OK");
        if let Ok(encoded) = Ticket::encode_address(&address.get()) {
            reply.push_str(&encoded);
        }
        tx.write_all(reply.as_bytes()).await.map_err(err)?;
        tx.finish().map_err(err)
    })
    .await
    .map_err(err)??;
    let media_counters = Arc::new(MediaCounters::default());
    observe_transport(
        conn,
        Role::Host,
        diagnostics,
        media_counters.clone(),
        sample_interval,
        links,
    );
    let bridge = conn.clone();
    let streams = tokio::spawn(async move {
        while let Ok((tx, rx)) = bridge.accept_bi().await {
            tokio::spawn(async move {
                if let Ok(tcp) = TcpStream::connect((Ipv4Addr::LOCALHOST, gateway)).await {
                    pipe(tcp, tx, rx).await;
                }
            });
        }
    });
    let outgoing = Arc::new(OutgoingPackets::new(conn, media_counters.clone()));
    let mut flows = Flows::<HostFlow>::new();
    let result = async {
        let mut expire = tokio::time::interval(FLOW_IDLE);
        let mut packets = IncomingPackets::default();
        loop {
            let packet = tokio::select! {
                packet=packets.receive(conn, &media_counters) => packet?,
                _=expire.tick()=>{flows.expire();continue;},
            };
            if packet.len() < 3 {
                continue;
            }
            let id = u16::from_be_bytes([packet[0], packet[1]]);
            let flow = if let Some(flow) = flows.get(id) {
                flow
            } else {
                let Ok(socket) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await else {
                    continue;
                };
                if socket.connect(media).await.is_err() {
                    continue;
                }
                flows.insert(id, HostFlow::start(socket, outgoing.clone(), id))
            };
            #[cfg(test)]
            crate::scenario_tests::rtp_trace::packet("sfu-in", peer, id, &packet[2..]);
            let payload = &packet[2..];
            media_counters
                .forward_to_local_udp(payload.len(), flow.socket.send(payload))
                .await;
        }
    }
    .await;
    streams.abort();
    result
}

fn udp_peer_unavailable(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionRefused
    )
}

async fn pipe(tcp: TcpStream, tx: iroh::endpoint::SendStream, rx: iroh::endpoint::RecvStream) {
    let mut duplex = tokio::io::join(rx, tx);
    let mut tcp = tcp;
    let _ = tokio::io::copy_bidirectional(&mut tcp, &mut duplex).await;
}

struct OutgoingPackets {
    conn: Connection,
    large: mpsc::Sender<(Instant, Bytes)>,
    _stop: oneshot::Sender<()>,
    counters: Arc<MediaCounters>,
}

impl OutgoingPackets {
    fn new(conn: &Connection, counters: Arc<MediaCounters>) -> Self {
        let (large, queue) = mpsc::channel(MAX_QUEUED_MEDIA_STREAMS);
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(Self::send_large(
            conn.clone(),
            queue,
            stopped,
            counters.clone(),
        ));
        Self {
            conn: conn.clone(),
            large,
            _stop: stop,
            counters,
        }
    }

    fn send(&self, id: u16, payload: &[u8]) -> Result<()> {
        let id = id.to_be_bytes();
        let frame = || Bytes::from([id.as_slice(), payload].concat());
        // Noq checks the current limit under its send lock. Only preflight
        // larger packets to avoid building a frame when the stream queue is full.
        const SMALL_PAYLOAD: usize = 256;
        let preflight = || match self.conn.max_datagram_size() {
            Some(size) if id.len() + payload.len() <= size => None,
            Some(_) => Some(&self.counters.oversized),
            None => Some(&self.counters.datagram_unavailable),
        };
        let small = payload.len() <= SMALL_PAYLOAD;
        let skip_datagram = if small { None } else { preflight() };
        let fallback_reason = match skip_datagram {
            Some(reason) => reason,
            None => match self.conn.send_datagram(frame()) {
                Ok(()) => {
                    self.counters.udp_datagram.record(payload.len());
                    return Ok(());
                }
                Err(SendDatagramError::ConnectionLost(error)) => return Err(err(error)),
                Err(_) if small => preflight().unwrap_or(&self.counters.datagram_rejected),
                Err(_) => &self.counters.datagram_rejected,
            },
        };
        fallback_reason.fetch_add(1, Ordering::Relaxed);
        if let Ok(slot) = self.large.try_reserve() {
            self.counters.udp_stream_queue.record(payload.len());
            slot.send((Instant::now() + MEDIA_STREAM_SEND_TIMEOUT, frame()));
        } else {
            self.counters.queue_drops.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn send_large(
        conn: Connection,
        mut queue: mpsc::Receiver<(Instant, Bytes)>,
        mut stopped: oneshot::Receiver<()>,
        counters: Arc<MediaCounters>,
    ) {
        loop {
            let next = tokio::select! {
                biased;
                _ = &mut stopped => return,
                _ = conn.closed() => return,
                packet = queue.recv() => packet,
            };
            let Some((deadline, frame)) = next else {
                return;
            };
            if deadline <= Instant::now() {
                counters.queue_expirations.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let mut stream = tokio::select! {
                biased;
                _ = &mut stopped => return,
                opened = timeout_at(deadline, conn.open_uni()) => match opened {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(_)) => {
                        counters.send_errors.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                    Err(_) => {
                        counters.open_timeouts.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                },
            };
            let written = tokio::select! {
                biased;
                _ = &mut stopped => {
                    let _ = stream.reset(1u8.into());
                    return;
                }
                written = timeout_at(deadline, stream.write_chunk(frame)) => written,
            };
            match written {
                Ok(Ok(())) => {
                    // Finishing locally does not wait for peer receipt.
                    let counter = if stream.finish().is_ok() {
                        &counters.finished
                    } else {
                        &counters.send_errors
                    };
                    counter.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                Ok(Err(_)) => counters.send_errors.fetch_add(1, Ordering::Relaxed),
                Err(_) => counters.write_timeouts.fetch_add(1, Ordering::Relaxed),
            };
            let _ = stream.reset(1u8.into());
        }
    }
}

struct AudioArrival {
    at: Instant,
    timestamp: u32,
    burst_start: Option<Instant>,
}

impl AudioArrival {
    fn discard(&mut self, at: Instant, timestamp: u32) -> bool {
        // Compare elapsed times, never the clocks of the two computers. Opus
        // timestamps advance at 48 kHz even across DTX.
        let elapsed = at.duration_since(self.at);
        let margin = Duration::from_secs(2);
        if elapsed > margin {
            let ticks = timestamp.wrapping_sub(self.timestamp);
            // A packet reordered across the pause must not reset the clock
            // during catch-up. Outside this burst allow a sender restart.
            let in_burst = self
                .burst_start
                .is_some_and(|start| at - start < Duration::from_millis(8));
            if in_burst && ticks > i32::MAX as u32 {
                return false;
            }
            let media_ms = u64::from(ticks) / 48;
            if elapsed > margin + Duration::from_millis(media_ms) {
                if in_burst {
                    return true;
                }
                // Keep the first packet and allow jitter on capture restart.
                if self.burst_start.is_none() {
                    self.burst_start = Some(at);
                    return false;
                }
            }
        }
        self.at = at;
        self.timestamp = timestamp;
        self.burst_start = None;
        false
    }
}

#[derive(Default)]
struct IncomingPackets {
    large: FuturesUnordered<BoxFuture<'static, Option<Bytes>>>,
    audio: HashMap<(u16, u32), AudioArrival>,
}

impl IncomingPackets {
    fn stale_audio(&mut self, frame: &[u8], now: Instant) -> bool {
        // Two-byte flow prefix, then an SRTP header. Only the pinned LiveKit
        // Opus/RED payload types qualify. Leave RTCP, STUN and DTLS untouched.
        if frame.len() < 14 || frame[2] >> 6 != 2 || !matches!(frame[3] & 0x7f, 111 | 63) {
            return false;
        }
        let flow = u16::from_be_bytes(frame[..2].try_into().unwrap());
        let timestamp = u32::from_be_bytes(frame[6..10].try_into().unwrap());
        let ssrc = u32::from_be_bytes(frame[10..14].try_into().unwrap());
        let key = (flow, ssrc);
        if let Some(arrival) = self.audio.get_mut(&key) {
            return arrival.discard(now, timestamp);
        }
        if self.audio.len() == MAX_FLOWS {
            self.audio.clear();
        }
        self.audio.insert(
            key,
            AudioArrival {
                at: now,
                timestamp,
                burst_start: None,
            },
        );
        false
    }

    async fn receive(&mut self, conn: &Connection, media: &MediaCounters) -> Result<Bytes> {
        // Keep partial DTLS/oversize packets across polls without delaying live audio.
        // Eight bounded reads use at most about 512 KiB of payload per peer.
        const MAX_PACKET_READS: usize = 8;
        loop {
            tokio::select! {
                frame = conn.read_datagram() => {
                    let frame = frame.map_err(err)?;
                    if !self.stale_audio(&frame, Instant::now()) {
                        return Ok(frame);
                    }
                    media.stale_audio.fetch_add(1, Ordering::Relaxed);
                },
                stream = conn.accept_uni(), if self.large.len() < MAX_PACKET_READS => {
                    let mut stream = stream.map_err(err)?;
                    self.large.push(async move {
                        timeout(Duration::from_secs(3), stream.read_to_end(MAX_PACKET + 2))
                            .await.ok()?.ok().map(Bytes::from)
                    }.boxed());
                }
                Some(frame) = self.large.next(), if !self.large.is_empty() => {
                    if let Some(frame) = frame {
                        return Ok(frame);
                    }
                }
            }
        }
    }
}

// A saved relay can be stale before the reopened host's lookup record propagates.
// Supply extra paths to the same iroh handshake, after the normal routes get a
// head start. The invitation key is only sent once, after peer authentication.
const RELAY_FALLBACK_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug)]
struct RelayFallback {
    extra: EndpointAddr,
    delay: Duration,
}

fn relay_candidates(address: &EndpointAddr) -> EndpointAddr {
    let relays = default_relay_mode().relay_map();
    #[cfg(test)]
    let relays = TEST_RELAY.try_with(Clone::clone).unwrap_or(relays);
    EndpointAddr::from_parts(
        address.id,
        relays
            .urls::<Vec<_>>()
            .into_iter()
            .chain(address.relay_urls().cloned())
            .map(TransportAddr::Relay),
    )
}

impl AddressLookup for RelayFallback {
    fn resolve(
        &self,
        id: EndpointId,
    ) -> Option<BoxStream<'static, std::result::Result<address_lookup::Item, address_lookup::Error>>>
    {
        if id != self.extra.id || self.extra.is_empty() {
            return None;
        }
        let extra = self.extra.clone();
        let delay = self.delay;
        Some(
            stream::once(async move {
                tokio::time::sleep(delay).await;
                Ok(address_lookup::Item::new(
                    extra.into(),
                    "relay-fallback",
                    None,
                ))
            })
            .boxed(),
        )
    }
}

pub struct GuestEndpoint {
    ep: RoomEndpoint,
    conn: Connection,
    confirmed_address: Vec<u8>,
    media_counters: Arc<MediaCounters>,
    tasks: Vec<JoinHandle<()>>,
    pub gateway: u16,
    pub media: SocketAddrV4,
}
impl GuestEndpoint {
    pub(crate) fn confirmed_invite(&mut self, ticket: &Ticket, original: String) -> String {
        ticket.refreshed_invite(original, &std::mem::take(&mut self.confirmed_address))
    }

    async fn bind(address: &EndpointAddr, delay: Duration) -> Result<RoomEndpoint> {
        let mut extra = relay_candidates(address);
        extra.addrs.retain(|addr| !address.addrs.contains(addr));
        endpoint_builder(0)
            .address_lookup(RelayFallback { extra, delay })
            .bind()
            .await
            .map(RoomEndpoint)
            .map_err(err)
    }

    async fn dial(ep: RoomEndpoint, ticket: &Ticket) -> Result<(RoomEndpoint, Connection)> {
        async fn connect(
            ep: RoomEndpoint,
            address: EndpointAddr,
        ) -> Result<(RoomEndpoint, Connection)> {
            let conn = ep
                .connect(address, ALPN)
                .await
                .map_err(|e| format!("无法建立到房间的加密连接：{e}"))?;
            Ok((ep, conn))
        }

        // iroh merges paths to the same ID within an endpoint. If either port
        // was reused by another room, its TLS failure must not sink both dials.
        let has_ip = ticket.address.ip_addrs().next().is_some() && !ep.bound_sockets().is_empty();
        let original = connect(ep, ticket.address.clone());
        if !has_ip {
            return original.await;
        }
        let result = if let Some(lan) = ticket.preferred_lan() {
            let fallback = async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                connect(Self::bind(&lan, RELAY_FALLBACK_DELAY).await?, lan).await
            };
            select_ok([original.boxed(), fallback.boxed()])
                .await
                .map(|(connected, _)| connected)
        } else {
            original.await
        };
        if result.is_ok() {
            return result;
        }

        // An old IP can answer before relay discovery finishes, even when the
        // saved port is already the preferred one. Retry once without stale IPs.
        let relays = relay_candidates(&ticket.address);
        if relays.is_empty() {
            return result;
        }
        let relay = endpoint_builder(0)
            .clear_address_lookup()
            .bind()
            .await
            .map_err(err)?;
        connect(RoomEndpoint(relay), relays).await
    }

    pub async fn start(ticket: &Ticket, diagnostics: &RoomDiagnostics) -> Result<Self> {
        // iroh adds lookup results to the next Initial retransmission. For an
        // IP-only invite, leave time for LAN, then catch the first retry (~1s).
        let delay = if ticket.address.relay_urls().next().is_none() {
            Duration::from_millis(500)
        } else {
            RELAY_FALLBACK_DELAY
        };
        let ep = Self::bind(&ticket.address, delay).await?;
        if force_relay() {
            timeout(Duration::from_secs(12), ep.online())
                .await
                .map_err(|_| "本机无法连接中转服务".to_string())?;
        }
        let (ep, conn) = diagnostics
            .measure(RoomPhase::DialPeer, async {
                timeout(Duration::from_secs(20), Self::dial(ep, ticket))
                    .await
                    .map_err(|_| "房间暂时离线，或此网络无法连接中转".to_string())?
            })
            .await?;
        let confirmed_address = diagnostics
            .measure(RoomPhase::AuthenticateInvite, async {
                let (mut tx, mut rx) = conn
                    .open_bi()
                    .await
                    .map_err(|e| format!("无法打开房间认证连接：{e}"))?;
                tx.write_all(ticket.key.as_bytes()).await.map_err(err)?;
                tx.finish().map_err(err)?;
                let ack = timeout(
                    Duration::from_secs(6),
                    rx.read_to_end(2 + MAX_INVITE_ADDRESS),
                )
                .await
                .map_err(|_| "房间邀请认证响应超时".to_string())?
                .map_err(|e| format!("房间未接受邀请：{e}"))?;
                ack.strip_prefix(b"OK")
                    .map(<[u8]>::to_vec)
                    .ok_or_else(|| "邀请被拒绝".to_owned())
            })
            .await?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(err)?;
        let gateway = listener.local_addr().map_err(err)?.port();
        let ip = local_ip();
        let udp = UdpSocket::bind((ip, 0)).await.map_err(err)?;
        let media = SocketAddrV4::new(ip, udp.local_addr().map_err(err)?.port());
        let media_counters = Arc::new(MediaCounters::default());
        observe_transport(
            &conn,
            Role::Guest,
            diagnostics.handle(),
            media_counters.clone(),
            transport_sample_interval(),
            None,
        );
        let stream_conn = conn.clone();
        let streams = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _=stream_conn.closed()=>break,
                    next=listener.accept()=>{
                        let Ok((tcp,_))=next else{break}; let stream_conn=stream_conn.clone();
                        tokio::spawn(async move {if let Ok((tx,rx))=stream_conn.open_bi().await {pipe(tcp,tx,rx).await;}});
                    }
                }
            }
        });
        let media_conn = conn.clone();
        let bridge_counters = media_counters.clone();
        #[cfg(test)]
        let peer = ep.id();
        #[cfg(test)]
        let mut receive_fault = TEST_GUEST_RECEIVE_FAULT
            .try_with(|fault| fault.borrow_mut().take())
            .ok()
            .flatten();
        let media_task = tokio::spawn(async move {
            let media_counters = bridge_counters;
            let outgoing = OutgoingPackets::new(&media_conn, media_counters.clone());
            let mut senders = Flows::new();
            let mut buf = vec![0; MAX_PACKET];
            let mut packets = IncomingPackets::default();
            let mut expire = tokio::time::interval(FLOW_IDLE);
            let retry = tokio::time::sleep(Duration::ZERO);
            tokio::pin!(retry);
            let mut waiting_to_retry = false;
            let mut receive_failed = false;
            let mut retry_delay = UDP_RECEIVE_RETRY_MIN;
            loop {
                #[cfg(not(test))]
                let receive_local = udp.recv_from(&mut buf);
                #[cfg(test)]
                let receive_local =
                    tests::recv_with_fault(&udp, udp.recv_from(&mut buf), &mut receive_fault);
                tokio::select! {
                    _=expire.tick()=>senders.expire(),
                    _=&mut retry, if waiting_to_retry=>waiting_to_retry=false,
                    received=receive_local, if !waiting_to_retry=>{
                        let (n, source) = match received {
                            Ok(packet) => packet,
                            Err(e) => {
                                media_counters.guest_receive_errors.fetch_add(1, Ordering::Relaxed);
                                // A late send to a closed WebRTC port may report a peer error
                                // on receive. Give one such error an immediate retry, then pace
                                // repeats on this socket without pausing incoming media.
                                let isolated_peer_error = !receive_failed && udp_peer_unavailable(&e);
                                receive_failed = true;
                                if !isolated_peer_error {
                                    if retry_delay >= GUEST_RECEIVE_RETRYING_DELAY {
                                        media_counters.guest_receive_retrying.store(true, Ordering::Relaxed);
                                    }
                                    retry.as_mut().reset(Instant::now() + retry_delay);
                                    waiting_to_retry = true;
                                    retry_delay = (retry_delay * 2).min(UDP_RECEIVE_RETRY_MAX);
                                }
                                continue;
                            }
                        };
                        if !matches!(source,SocketAddr::V4(v) if *v.ip()==ip || v.ip().is_loopback()) {continue}
                        if receive_failed {
                            media_counters.guest_receive_recoveries.fetch_add(1, Ordering::Relaxed);
                            media_counters.guest_receive_retrying.store(false, Ordering::Relaxed);
                            receive_failed = false;
                            retry_delay = UDP_RECEIVE_RETRY_MIN;
                        }
                        senders.insert(source.port(),source);
                        #[cfg(test)]
                        crate::scenario_tests::rtp_trace::packet("guest-out", peer, source.port(), &buf[..n]);
                        if outgoing.send(source.port(),&buf[..n]).is_err(){break}
                    }
                    received=packets.receive(&media_conn,&media_counters)=>{
                        let Ok(frame)=received else{break};
                        if frame.len()<3 {continue}
                        if let Some(addr)=senders.get(u16::from_be_bytes([frame[0],frame[1]])) {
                            #[cfg(test)]
                            crate::scenario_tests::rtp_trace::packet("guest-in", peer, addr.port(), &frame[2..]);
                            let payload = &frame[2..];
                            media_counters
                                .forward_to_local_udp(payload.len(), udp.send_to(payload, addr))
                                .await;
                        }
                    }
                }
            }
        });
        Ok(Self {
            ep,
            conn,
            confirmed_address,
            media_counters,
            tasks: vec![streams, media_task],
            gateway,
            media,
        })
    }
    pub async fn close(self) {
        self.conn.close(0u8.into(), b"leave");
        for task in &self.tasks {
            task.abort()
        }
        self.ep.close().await;
    }

    pub(crate) fn host_id(&self) -> iroh::EndpointId {
        self.conn.remote_id()
    }

    pub(crate) fn media_receive_retrying(&self) -> bool {
        self.media_counters
            .guest_receive_retrying
            .load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn selected_transport(&self) -> Option<&'static str> {
        self.selected_path().map(|(transport, ..)| transport)
    }

    pub(crate) fn selected_path(&self) -> Option<(&'static str, Duration, bool)> {
        let paths = self.conn.paths();
        let path = paths.iter().find(|p| p.is_selected())?;
        let stalled = self
            .media_counters
            .receive_progress
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|sample| {
                sample.path_id == Some(path.id())
                    && sample.at.elapsed() <= MAX_SAMPLE_AGE
                    && sample.stalled()
            });
        Some((transport_label(path.remote_addr()), path.rtt(), stalled))
    }
}

impl Drop for GuestEndpoint {
    fn drop(&mut self) {
        self.conn.close(0u8.into(), b"leave");
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::endpoint::QuicTransportConfig;
    use iroh_relay::server::{RelayConfig, Server, ServerConfig};

    #[test]
    fn old_audio_burst_is_scoped_to_its_flow_and_track() {
        let mut packets = IncomingPackets::default();
        let start = Instant::now();
        let mut stale = |ms, flow, ssrc, pt, ticks: u32| {
            let mut frame = [0; 16];
            frame[1] = flow;
            frame[2] = 0x80;
            frame[3] = pt;
            frame[6..10].copy_from_slice(&ticks.to_be_bytes());
            frame[13] = ssrc;
            packets.stale_audio(&frame, start + Duration::from_millis(ms))
        };
        assert!(!stale(0, 1, 1, 63, 0));
        assert!(!stale(12_000, 1, 1, 63, 960));
        assert!(stale(12_001, 1, 1, 63, 1920));
        assert!(!stale(12_001, 2, 1, 63, 1920));
        assert!(!stale(12_001, 1, 2, 63, 1920));
        assert!(!stale(12_001, 1, 1, 200, 1920)); // RTCP
        assert!(!stale(12_001, 1, 1, 96, 1920));
        assert!(stale(12_002, 1, 1, 111 | 0x80, 4 * 48_000));
        // A fresh packet in the same burst must pass immediately.
        assert!(!stale(12_003, 1, 1, 111, 12 * 48_000));
        assert!(!stale(12_004, 1, 1, 111, 12 * 48_000 - 960));
    }

    #[test]
    fn normal_silence_timestamp_wrap_and_capture_restart_preserve_speech() {
        let start = Instant::now();
        let mut clock = AudioArrival {
            at: start,
            timestamp: u32::MAX - 959,
            burst_start: None,
        };
        let mut skip = |ms, ticks| clock.discard(start + Duration::from_millis(ms), ticks);
        assert!(!skip(20, 0));
        assert!(!skip(8020, 8 * 48_000));
        assert!(!skip(8021, 8 * 48_000 + 960));
        // Capture itself stopped. The RTP clock resumes at normal cadence.
        assert!(!skip(16_020, 8 * 48_000 + 1920));
        assert!(!skip(16_040, 8 * 48_000 + 2880));
        assert!(!skip(16_041, 8 * 48_000 + 3840));
    }

    #[test]
    fn capture_restart_accepts_a_second_packet_with_ten_ms_jitter() {
        let start = Instant::now();
        let mut clock = AudioArrival {
            at: start,
            timestamp: 0,
            burst_start: None,
        };
        for (ms, timestamp) in [(8000, 960), (8010, 1920), (8040, 2880)] {
            assert!(!clock.discard(start + Duration::from_millis(ms), timestamp));
        }
    }

    #[test]
    fn reordered_timestamp_does_not_end_an_old_audio_burst() {
        let start = Instant::now();
        let mut clock = AudioArrival {
            at: start,
            timestamp: 960,
            burst_start: None,
        };
        let mut skip = |ms, ticks| clock.discard(start + Duration::from_millis(ms), ticks);
        assert!(!skip(12_000, 1920));
        assert!(!skip(12_001, 0));
        assert!(skip(12_002, 2880));
        assert!(skip(12_003, 3840));
        assert!(!skip(12_004, 12 * 48_000));
        // A timestamp reset outside the burst starts a new clock.
        assert!(!skip(16_000, 0));
        assert!(!skip(16_001, 960));
    }

    #[test]
    fn diagnostics_only_identify_known_relay_regions() {
        let region = |url: &str| relay_region(&TransportAddr::Relay(url.parse().unwrap()));
        assert_eq!(region("https://aps1-1.relay.n0.iroh.link"), Some("aps1"));
        assert_eq!(region("https://euc1-1.relay.n0.iroh.link."), Some("euc1"));
        assert_eq!(
            region("https://aps1-1.relay.n0.iroh.link.example"),
            Some("other")
        );
        assert_eq!(region("http://127.0.0.1:9999"), Some("other"));
        assert_eq!(
            relay_region(&TransportAddr::Ip("127.0.0.1:42".parse().unwrap())),
            None
        );
    }

    #[test]
    fn switching_back_or_missing_path_events_clears_receive_history() {
        let media = MediaCounters::default();
        let id = Some(PathId::ZERO);
        let reset = || {
            *media.receive_progress.lock().unwrap() =
                Some(ReceiveProgress::sample(None, Instant::now(), id, 1, 1))
        };
        reset();
        media.path_changed(id);
        assert!(media.receive_progress.lock().unwrap().is_some());
        media.path_changed(Some(PathId::from(1u32)));
        media.path_changed(id);
        assert!(media.receive_progress.lock().unwrap().is_none());
        reset();
        media.path_changed(None);
        assert!(media.receive_progress.lock().unwrap().is_none());
    }

    #[test]
    fn quic_stall_requires_continuous_outbound_media_and_no_inbound_bytes() {
        let start = Instant::now();
        let mut progress = None;
        let mut observe = |ms, path, sent, received| {
            let sample = ReceiveProgress::sample(
                progress.as_ref(),
                start + Duration::from_millis(ms),
                path,
                sent,
                received,
            );
            let result = (sample.idle_ms(), sample.stalled());
            progress = Some(sample);
            result
        };
        let path = Some(PathId::ZERO);
        // No media during a quiet call, then some traffic from the peer (e.g. ACKs).
        for t in [0, 2000, 4000, 6000] {
            assert!(!observe(t, path, 0, 120).1);
        }
        assert!(!observe(8000, path, 20, 120).1);
        assert_eq!(observe(10000, path, 42, 200), (0, false));
        // Sample spacing and counters from the field report, including the early tick.
        assert_eq!(observe(12000, path, 4628, 579289), (0, false));
        assert_eq!(observe(13999, path, 4654, 579289), (1999, false));
        assert_eq!(observe(16000, path, 4690, 579289), (4000, true));
        assert!(observe(17999, path, 4703, 579289).1);
        assert!(observe(19999, path, 4736, 579289).1);
        assert!(observe(21999, path, 4755, 579289).1);
        assert_eq!(observe(24000, path, 4812, 579289), (12000, true));
        assert_eq!(observe(25999, path, 4836, 609631), (0, false));
        // A change of path, reset counter or suspended sampler starts a new observation.
        let next = Some(PathId::from(1u32));
        assert!(!observe(28000, path, 4900, 609631).1);
        assert_eq!(observe(30000, next, 4930, 609631), (0, false));
        assert!(!observe(32000, next, 4960, 609631).1);
        assert_eq!(observe(34000, next, 5, 609631), (0, false));
        assert_eq!(observe(41000, next, 30, 609631), (0, false));
        // One isolated transmission, or a skipped sample, must not qualify.
        assert!(!observe(43001, next, 31, 609631).1);
        assert!(!observe(45000, next, 31, 609631).1);
        assert!(!observe(49000, next, 32, 609631).1);
    }

    #[test]
    fn host_links_detect_sustained_relay_slowdown_even_with_empty_queues() {
        let start = Instant::now();
        let mut snapshot = HostSnapshot::default();
        for (seconds, relay_rtt, expected_slow) in [
            (0, [40.0_f64, 55.], 0),
            (2, [600., 50.], 0),
            (4, [700., 800.], 1),
            (6, [900., 700.], 2),
            (8, [65., 700.], 1),
        ] {
            let now = start + Duration::from_secs(seconds);
            for (id, path, rtt) in [
                (1, "relay", relay_rtt[0]),
                (2, "relay", relay_rtt[1]),
                (3, "direct", if seconds == 0 { 5. } else { 980. }),
                (4, "relay", 850.), // Stable high baseline, not a new slowdown.
            ] {
                let sample = HostLinkSample::new(
                    snapshot.links.get(&id),
                    now,
                    Some(PathId::ZERO),
                    path,
                    Some(rtt),
                    seconds * id * 1000,
                    0,
                );
                snapshot.links.insert(id, sample);
            }
            let summary = snapshot.update(&[], &[], now);
            assert_eq!(summary.queued_datagram_bytes, 0);
            assert_eq!(summary.slow_relay_links, expected_slow);
            assert_eq!(summary.relay_pressure, expected_slow >= 2);
            if seconds == 0 {
                assert_eq!(summary.sampled_relay_links, 0);
                assert_eq!(summary.relay_send_kbps, None);
            } else {
                assert_eq!(summary.sampled_relay_links, 3);
                assert_eq!(summary.direct_send_kbps, Some(24.));
                assert_eq!(summary.relay_send_kbps, Some(56.));
                assert_eq!(summary.direct_max_rtt_ms, Some(980.));
                assert_eq!(summary.relay_max_rtt_ms, Some(relay_rtt[0].max(850.)));
            }
            if seconds == 6 {
                let fresh = snapshot.summary(now + MAX_SAMPLE_AGE);
                assert_eq!(fresh.oldest_sample_age_ms, Some(4000));
                assert!(fresh.relay_pressure);
                let stale = snapshot.summary(now + Duration::from_secs(5));
                assert_eq!(stale.oldest_sample_age_ms, Some(5000));
                assert_eq!(stale.stale_links, 4);
                assert_eq!(stale.slow_relay_links, 0);
                assert!(!stale.relay_pressure);
                assert_eq!(stale.relay_max_rtt_ms, None);
                assert_eq!(stale.relay_send_kbps, None);
            }
        }
        let switched = snapshot.update(
            &[(2, Some(PathId::from(1u32)))],
            &[],
            start + Duration::from_secs(9),
        );
        assert_eq!((switched.relay, switched.unknown), (2, 1));
        assert_eq!(switched.slow_relay_links, 0);
    }

    #[test]
    fn host_links_use_sampled_relay_id_and_forget_history_after_lag() {
        let start = Instant::now();
        let mut snapshot = HostSnapshot::default();
        let relay_a = PathId::ZERO;
        let relay_b = PathId::from(1u32);
        let sample = |snapshot: &mut HostSnapshot, seconds, path_id, rtt| {
            let now = start + Duration::from_secs(seconds);
            let next = HostLinkSample::new(
                snapshot.links.get(&1),
                now,
                Some(path_id),
                "relay",
                Some(rtt),
                seconds * 1000,
                0,
            );
            snapshot.links.insert(1, next);
            snapshot.update(&[], &[], now)
        };
        sample(&mut snapshot, 0, relay_a, 30.);
        sample(&mut snapshot, 2, relay_a, 700.);
        // The measurement can see B before its Selected notification arrives.
        let switched = sample(&mut snapshot, 4, relay_b, 850.);
        assert_eq!(switched.relay_send_kbps, None);
        assert_eq!(switched.slow_relay_links, 0);
        let delayed = snapshot.update(&[(1, Some(relay_b))], &[], start + Duration::from_secs(5));
        assert_eq!(delayed.relay, 1);
        let stable = sample(&mut snapshot, 6, relay_b, 850.);
        assert_eq!(stable.relay_send_kbps, Some(8.));
        assert_eq!(stable.slow_relay_links, 0);

        // A missed B -> A -> B switch has the same final ID.
        let lagged = snapshot.update(&[(1, None)], &[], start + Duration::from_secs(7));
        assert_eq!(lagged.unknown, 1);
        let reset = sample(&mut snapshot, 8, relay_b, 1200.);
        assert_eq!(reset.relay_send_kbps, None);
        let stable = sample(&mut snapshot, 10, relay_b, 1200.);
        assert_eq!(stable.slow_relay_links, 0);
    }

    #[test]
    fn host_links_reset_trends_on_switch_gap_or_counter_reset() {
        let start = Instant::now();
        let id = Some(PathId::ZERO);
        let mut links = HashMap::from([(
            1,
            HostLinkSample::new(None, start, id, "relay", Some(50.), 100, 0),
        )]);
        for (ms, path, bytes) in [
            (50, "relay", 200),
            (100, "relay", 300), // Accelerated diagnostics must not count as two seconds.
            (2000, "direct", 400),
            (4000, "relay", 500),
            (6000, "relay", 10),
            (11000, "relay", 100),
        ] {
            let now = start + Duration::from_millis(ms);
            let sample = HostLinkSample::new(links.get(&1), now, id, path, Some(750.), bytes, 123);
            links.insert(1, sample);
            let (summary, _) = host_link_summary(&links, now);
            assert_eq!(summary.slow_relay_links, 0);
            assert_eq!(summary.queued_datagram_bytes, 123);
            if ms >= 2000 {
                assert_eq!(summary.direct_send_kbps, None);
                assert_eq!(summary.relay_send_kbps, None);
            }
        }
    }

    pub(super) async fn recv_with_fault<T>(
        socket: &UdpSocket,
        receive: impl Future<Output = std::io::Result<T>>,
        fault: &mut Option<ReceiveFault>,
    ) -> std::io::Result<T> {
        tokio::pin!(receive);
        if let Some(inject) = fault {
            tokio::select! {
                result = &mut receive => return result,
                result = inject.recv() => {
                    if let Some(ack) = result {
                        let _ = ack.send((Instant::now(), socket.local_addr()?.port()));
                        return Err(std::io::ErrorKind::Other.into());
                    }
                    *fault = None;
                }
            }
        }
        receive.await
    }

    fn local_endpoint() -> Builder {
        Endpoint::builder(presets::N0)
            .relay_mode(iroh::RelayMode::Disabled)
            .clear_address_lookup()
            .alpns(vec![ALPN.to_vec()])
    }

    async fn connect_local(host: &Endpoint, guest: &Endpoint) -> (Connection, Connection) {
        let port = host
            .bound_sockets()
            .iter()
            .find(|s| s.is_ipv4())
            .unwrap()
            .port();
        let address = EndpointAddr::new(host.id())
            .with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        let (sender, receiver) = timeout(Duration::from_secs(5), async {
            tokio::join!(guest.connect(address, ALPN), async {
                host.accept().await.unwrap().await
            })
        })
        .await
        .unwrap();
        (sender.unwrap(), receiver.unwrap())
    }

    fn available_host_port() -> ([u8; 32], std::net::UdpSocket) {
        for _ in 0..64 {
            let seed = crate::preferences::random_key();
            let port = host_port(SecretKey::from_bytes(&seed).public());
            if let Ok(socket) = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)) {
                return (seed, socket);
            }
        }
        panic!("no available LAN port for the rejoin test");
    }

    async fn rejoin_host(seed: [u8; 32]) -> HostEndpoint {
        Box::pin(HostEndpoint::start(
            seed,
            "a".repeat(64),
            0,
            SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            Diagnostics::default(),
        ))
        .await
        .unwrap()
    }

    async fn rejoin_guest(ticket: &Ticket) -> GuestEndpoint {
        let room = Diagnostics::default().room(Role::Guest);
        timeout(
            Duration::from_secs(8),
            Box::pin(GuestEndpoint::start(ticket, &room)),
        )
        .await
        .expect("saved invitation could not reach the reopened host")
        .unwrap()
    }

    async fn lan_only(test: impl Future<Output = ()>) {
        TEST_RELAY
            .scope(
                iroh::RelayMap::empty(),
                TEST_RELAY_WITH_IP.scope(true, test),
            )
            .await;
    }

    #[test]
    fn rejoin_rejects_unusable_or_foreign_address_updates() {
        let id = SecretKey::from_bytes(&crate::preferences::random_key()).public();
        let other = SecretKey::from_bytes(&crate::preferences::random_key()).public();
        let addr = (Ipv4Addr::LOCALHOST, 50_000).into();
        let ticket = Ticket {
            address: EndpointAddr::new(id).with_ip_addr(addr),
            key: "a".repeat(64),
        };
        let original = format!(
            "{PREFIX}{}#{}",
            Ticket::encode_address(&ticket.address).unwrap(),
            ticket.key
        );
        for update in [
            String::new(),
            "malformed!".into(),
            Ticket::encode_address(&EndpointAddr::new(id)).unwrap(),
            Ticket::encode_address(&EndpointAddr::new(other).with_ip_addr(addr)).unwrap(),
        ] {
            assert_eq!(
                ticket.refreshed_invite(original.clone(), update.as_bytes()),
                original
            );
        }
    }

    #[test]
    fn rejoin_retains_saved_relay_until_the_host_advertises_its_next_relay() {
        let id = SecretKey::from_bytes(&crate::preferences::random_key()).public();
        let old = "https://old.example.org".parse().unwrap();
        let new = "https://new.example.org".parse().unwrap();
        let ticket = Ticket {
            address: EndpointAddr::new(id)
                .with_ip_addr((Ipv4Addr::LOCALHOST, 50000).into())
                .with_relay_url(old),
            key: "a".repeat(64),
        };
        let original = HostEndpoint::encode_invite(ticket.address.clone(), &ticket.key).unwrap();
        let refreshed = |address: &EndpointAddr| {
            let encoded = Ticket::encode_address(address).unwrap();
            Ticket::parse(&ticket.refreshed_invite(original.clone(), encoded.as_bytes()))
                .unwrap()
                .address
        };
        let lan = EndpointAddr::new(id).with_ip_addr((Ipv4Addr::LOCALHOST, 20001).into());
        let early = refreshed(&lan);
        assert!(early.ip_addrs().eq(lan.ip_addrs()));
        assert!(early.relay_urls().eq(ticket.address.relay_urls()));
        let ready = lan.with_relay_url(new);
        assert_eq!(refreshed(&ready), ready);
    }

    #[test]
    fn rejoin_only_adds_a_preferred_port_for_local_ipv4_addresses() {
        let id = SecretKey::from_bytes(&crate::preferences::random_key()).public();
        let lan = Ipv4Addr::new(192, 168, 0, 2);
        let address = EndpointAddr::new(id)
            .with_ip_addr((lan, 50_000).into())
            .with_ip_addr("192.0.2.1:50001".parse().unwrap())
            .with_ip_addr("[::1]:50002".parse().unwrap());
        let mut ticket = Ticket {
            address,
            key: "a".repeat(64),
        };
        let preferred = (lan, host_port(id)).into();
        assert_eq!(
            ticket.preferred_lan(),
            Some(EndpointAddr::new(id).with_ip_addr(preferred))
        );
        ticket.address = ticket.address.with_ip_addr(preferred);
        assert!(ticket.preferred_lan().is_none());
    }

    #[tokio::test]
    async fn rejoin_after_reopen_keeps_the_old_direct_invitation_usable() {
        lan_only(async {
            let (seed, _) = available_host_port();
            let host = rejoin_host(seed).await;
            let mut ticket = Ticket::parse(&host.invite(&"a".repeat(64)).unwrap()).unwrap();
            ticket
                .address
                .addrs
                .retain(|addr| matches!(addr, TransportAddr::Ip(ip) if ip.is_ipv4()));
            assert!(!ticket.address.is_empty());
            let connected_guest = rejoin_guest(&ticket).await;
            // Sharing can release the room lock before its future gets polled.
            let pending_share = host.share_invite("a".repeat(64));
            host.close().await;

            let reopened = rejoin_host(seed).await;
            // Old clients only know the exact address from the first invitation.
            assert!(
                !ticket.address.addrs.is_disjoint(&reopened.ep.addr().addrs),
                "the original LAN address no longer reaches this host"
            );
            assert!(timeout(Duration::from_millis(500), pending_share)
                .await
                .expect("sharing did not notice the room had closed")
                .is_err());
            connected_guest.close().await;
            let guest = rejoin_guest(&ticket).await;
            assert_eq!(guest.selected_transport(), Some("direct"));
            guest.close().await;
            reopened.close().await;
        })
        .await;
    }

    #[tokio::test]
    async fn rejoin_from_a_legacy_random_port_works_without_relay_or_lookup() {
        lan_only(async {
            let (seed, _) = available_host_port();
            let host = rejoin_host(seed).await;
            let stale = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let ticket = Ticket {
                address: EndpointAddr::new(host.ep.id()).with_ip_addr(stale.local_addr().unwrap()),
                key: "a".repeat(64),
            };
            let mut guest = timeout(Duration::from_secs(2), rejoin_guest(&ticket))
                .await
                .expect("LAN rejoin waited for relay fallback");
            assert_eq!(guest.selected_transport(), Some("direct"));
            let direct = HostEndpoint::encode_invite(ticket.address.clone(), &ticket.key).unwrap();
            let original = format!(
                "https://invite.example/#{}",
                &direct[direct.find(PREFIX).unwrap()..]
            );
            let link = guest.confirmed_invite(&ticket, original);
            assert!(link.starts_with("https://invite.example/#duipin://join/"));
            let refreshed = Ticket::parse(&link).unwrap();
            assert_eq!(refreshed.address, host.ep.addr());
            assert_eq!(refreshed.key, ticket.key);
            guest.close().await;
            host.close().await;
        })
        .await;
    }

    #[tokio::test]
    async fn rejoin_when_a_different_room_uses_the_old_port() {
        lan_only(async {
            let first = available_host_port();
            let second = available_host_port();
            let mut candidates = [first, second];
            candidates.sort_by_key(|(_, socket)| socket.local_addr().unwrap().port());
            let [(old, old_socket), (current, current_socket)] = candidates;
            let stale_port = old_socket.local_addr().unwrap().port();
            drop((old_socket, current_socket));
            let other = rejoin_host(old).await;
            let host = rejoin_host(current).await;
            let ticket = Ticket {
                address: EndpointAddr::new(host.ep.id())
                    .with_ip_addr((Ipv4Addr::LOCALHOST, stale_port).into()),
                key: "a".repeat(64),
            };
            let guest = rejoin_guest(&ticket).await;
            assert_eq!(guest.conn.remote_id(), host.ep.id());
            guest.close().await;
            host.close().await;
            other.close().await;
        })
        .await;
    }

    async fn occupy_preferred_port() -> ([u8; 32], RoomEndpoint) {
        let (seed, occupied) = available_host_port();
        let port = occupied.local_addr().unwrap().port();
        drop(occupied);
        let other = local_endpoint()
            .bind_addr((Ipv4Addr::UNSPECIFIED, port))
            .unwrap()
            .bind()
            .await
            .unwrap();
        let listener = other.clone();
        tokio::spawn(async move {
            if let Some(incoming) = listener.accept().await {
                let _ = incoming.await;
            }
        });
        (seed, RoomEndpoint(other))
    }

    #[tokio::test]
    async fn rejoin_with_an_occupied_port_can_use_a_fresh_invitation() {
        lan_only(async {
            let (seed, other) = occupy_preferred_port().await;
            let host = rejoin_host(seed).await;
            let ticket = Ticket::parse(&host.invite(&"a".repeat(64)).unwrap()).unwrap();
            let address = ticket.address.ip_addrs().find(|ip| ip.is_ipv4()).unwrap();
            assert_ne!(address.port(), host_port(host.ep.id()));
            let guest = rejoin_guest(&ticket).await;
            assert_eq!(guest.conn.remote_id(), host.ep.id());
            assert_eq!(guest.selected_transport(), Some("direct"));
            guest.close().await;
            host.close().await;
            other.close().await;
        })
        .await;
    }

    async fn relay() -> (Server, iroh::RelayUrl) {
        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let server = Box::pin(Server::spawn(config)).await.unwrap();
        let url: iroh::RelayUrl = format!("http://{}", server.http_addr().unwrap())
            .parse()
            .unwrap();
        (server, url)
    }

    #[tokio::test]
    async fn relay_only_invite_can_upgrade_the_authenticated_connection_to_direct() {
        let (server, url) = relay().await;
        let map = iroh::RelayMap::from_iter([url.clone()]);
        let (seed, _) = available_host_port();
        let host = TEST_RELAY
            .scope(
                map.clone(),
                TEST_RELAY_WITH_IP.scope(true, rejoin_host(seed)),
            )
            .await;
        host.wait_for_relay().await.unwrap();
        let ticket = Ticket {
            address: EndpointAddr::new(host.ep.id()).with_relay_url(url),
            key: "a".repeat(64),
        };
        let guest = TEST_RELAY
            .scope(map, TEST_RELAY_WITH_IP.scope(true, rejoin_guest(&ticket)))
            .await;
        timeout(
            Duration::from_secs(6),
            guest
                .conn
                .paths_stream()
                .wait_any(|path| path.is_ip() && path.is_selected()),
        )
        .await
        .expect("a reachable local host stayed on relay")
        .expect("the authenticated connection closed during the upgrade");
        assert!(guest.ep.metrics().socket.paths_relay.get() > 0);
        guest.close().await;
        host.close().await;
        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejoin_from_an_unresponsive_ip_only_invite_uses_the_first_quic_retry() {
        let (server, url) = relay().await;
        let map = iroh::RelayMap::from_iter([url]);
        let (seed, stale) = available_host_port();
        let host = TEST_RELAY.scope(map.clone(), rejoin_host(seed)).await;
        host.wait_for_relay().await.unwrap();
        // The old socket silently drops packets. Only the local relay reaches the host.
        let ticket = Ticket {
            address: EndpointAddr::new(host.ep.id())
                .with_ip_addr((Ipv4Addr::LOCALHOST, stale.local_addr().unwrap().port()).into()),
            key: "a".repeat(64),
        };
        let join = TEST_RELAY.scope(map, TEST_RELAY_WITH_IP.scope(true, rejoin_guest(&ticket)));
        let guest = timeout(Duration::from_millis(2500), join)
            .await
            .expect("missed the first QUIC retry while waiting for relay candidates");
        assert_eq!(guest.conn.remote_id(), host.ep.id());
        assert_eq!(guest.selected_transport(), Some("relay"));
        guest.close().await;
        host.close().await;
        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejoin_via_relay_when_another_room_takes_the_saved_preferred_port() {
        let (server, url) = relay().await;
        let (seed, other) = occupy_preferred_port().await;
        let map = iroh::RelayMap::from_iter([url]);
        let host = TEST_RELAY.scope(map.clone(), rejoin_host(seed)).await;
        host.wait_for_relay().await.unwrap();
        let id = host.ep.id();
        let ticket = Ticket {
            address: EndpointAddr::new(id)
                .with_ip_addr((Ipv4Addr::LOCALHOST, host_port(id)).into()),
            key: "a".repeat(64),
        };
        let guest = TEST_RELAY
            .scope(map, TEST_RELAY_WITH_IP.scope(true, rejoin_guest(&ticket)))
            .await;
        assert_eq!(guest.conn.remote_id(), id);
        assert_eq!(guest.selected_transport(), Some("relay"));
        guest.close().await;
        host.close().await;
        other.close().await;
        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejoin_when_the_host_moves_to_another_relay() {
        let seed = crate::preferences::random_key();
        let (old_server, old_url) = relay().await;
        let (new_server, new_url) = relay().await;
        let old_map = [old_url.clone()].into_iter().collect();
        let old = TEST_RELAY.scope(old_map, rejoin_host(seed)).await;
        old.wait_for_relay().await.unwrap();
        let ticket = Ticket::parse(&old.invite(&"a".repeat(64)).unwrap()).unwrap();
        assert_eq!(ticket.address.relay_urls().count(), 1);
        assert!(ticket.address.ip_addrs().next().is_none());
        old.close().await;

        let new_map = [new_url.clone()].into_iter().collect();
        let host = TEST_RELAY.scope(new_map, rejoin_host(seed)).await;
        host.wait_for_relay().await.unwrap();
        // The old relay is still reachable but no longer serves this identity.
        let both = [old_url, new_url].into_iter().collect();
        let mut guest = TEST_RELAY.scope(both, rejoin_guest(&ticket)).await;
        assert_eq!(guest.selected_transport(), Some("relay"));
        let original = HostEndpoint::encode_invite(ticket.address.clone(), &ticket.key).unwrap();
        let refreshed = Ticket::parse(&guest.confirmed_invite(&ticket, original)).unwrap();
        assert_eq!(refreshed.address, host.ep.addr());
        assert_eq!(refreshed.key, ticket.key);
        guest.close().await;
        host.close().await;
        old_server.shutdown().await.unwrap();
        new_server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn guest_receive_failure_recovers_on_same_port_without_interrupting_the_tunnel() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let media = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(media_addr) = media.local_addr().unwrap() else {
            unreachable!();
        };
        let gateway = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let gateway_port = gateway.local_addr().unwrap().port();
        let diagnostics = Diagnostics::default();
        let key = "a".repeat(64);
        let host = TEST_RELAY
            .scope(
                iroh::RelayMap::empty(),
                TEST_RELAY_WITH_IP.scope(
                    true,
                    Box::pin(HostEndpoint::start(
                        [42; 32],
                        key.clone(),
                        gateway_port,
                        media_addr,
                        diagnostics.clone(),
                    )),
                ),
            )
            .await
            .unwrap();
        let port = host
            .ep
            .bound_sockets()
            .iter()
            .find(|addr| addr.is_ipv4())
            .unwrap()
            .port();
        let ticket = Ticket {
            address: EndpointAddr::new(host.ep.id())
                .with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port))),
            key,
        };
        let (inject, receiver) = mpsc::channel(1);
        let room_diagnostics = diagnostics.room(Role::Guest);
        let guest = TEST_RELAY
            .scope(
                iroh::RelayMap::empty(),
                TEST_RELAY_WITH_IP.scope(
                    true,
                    TEST_GUEST_RECEIVE_FAULT.scope(
                        std::cell::RefCell::new(Some(receiver)),
                        Box::pin(GuestEndpoint::start(&ticket, &room_diagnostics)),
                    ),
                ),
            )
            .await
            .unwrap();
        let player = UdpSocket::bind((*guest.media.ip(), 0)).await.unwrap();
        timeout(Duration::from_secs(5), async {
            let mut chat = TcpStream::connect((Ipv4Addr::LOCALHOST, guest.gateway))
                .await
                .unwrap();
            chat.write_all(b"one").await.unwrap();
            let (mut server, _) = gateway.accept().await.unwrap();
            let mut message = [0; 3];
            server.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"one");

            let mut buffer = [0; 16];
            player.send_to(b"first", guest.media).await.unwrap();
            let (size, original_flow) = media.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..size], b"first");

            let (ack, injected) = oneshot::channel();
            inject.send(ack).await.unwrap();
            let (mut last_fault, original_guest_port) = injected.await.unwrap();
            assert_eq!(original_guest_port, guest.media.port());
            assert!(!guest.media_receive_retrying());

            chat.write_all(b"two").await.unwrap();
            server.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"two");
            server.write_all(b"ACK").await.unwrap();
            chat.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"ACK");

            media.send_to(b"reverse", original_flow).await.unwrap();
            let (size, source) = timeout(Duration::from_secs(1), player.recv_from(&mut buffer))
                .await
                .expect("guest UDP receive failure stopped reverse media")
                .unwrap();
            assert_eq!(&buffer[..size], b"reverse");
            assert_eq!(source, SocketAddr::V4(guest.media));

            for _ in 0..4 {
                let (ack, injected) = oneshot::channel();
                inject.send(ack).await.unwrap();
                let (fault_at, port) = injected.await.unwrap();
                assert_eq!(port, original_guest_port);
                assert!(fault_at - last_fault >= Duration::from_millis(15));
                last_fault = fault_at;
            }
            assert!(guest.media_receive_retrying());
            media
                .send_to(b"still receiving", original_flow)
                .await
                .unwrap();
            let (size, _) = player.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..size], b"still receiving");
            chat.write_all(b"ACK").await.unwrap();
            server.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"ACK");
            assert!(guest.media_receive_retrying());

            player.send_to(b"resumed", guest.media).await.unwrap();
            let (size, flow) = media.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..size], b"resumed");
            assert_eq!(flow, original_flow);
            assert!(!guest.media_receive_retrying());
            assert_eq!(
                guest
                    .media_counters
                    .guest_receive_errors
                    .load(Ordering::Relaxed),
                5
            );
            assert_eq!(
                guest
                    .media_counters
                    .guest_receive_recoveries
                    .load(Ordering::Relaxed),
                1
            );
        })
        .await
        .expect("guest media did not recover on its original UDP port");
        guest.close().await;
        host.close().await;
    }

    #[tokio::test]
    async fn host_receive_failure_recovers_on_same_port_without_interrupting_the_tunnel() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let host = local_endpoint().bind().await.unwrap();
        let guest = local_endpoint().bind().await.unwrap();
        let (guest_conn, host_conn) = connect_local(&host, &guest).await;
        let media = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(media_addr) = media.local_addr().unwrap() else {
            unreachable!();
        };
        let gateway = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let gateway_port = gateway.local_addr().unwrap().port();
        let (fault, inject) = TestHostReceiveFault::channel(Some(0x1234), 2);
        let address = host.watch_addr();
        let host_task = tokio::spawn(TEST_HOST_RECEIVE_FAULT.scope(Some(fault), async move {
            run_host(
                &host_conn,
                ("a".repeat(64), address),
                gateway_port,
                media_addr,
                Diagnostics::default(),
                TRANSPORT_SAMPLE_INTERVAL,
                None,
            )
            .await
        }));

        timeout(Duration::from_secs(5), async {
            let (mut auth, mut ack) = guest_conn.open_bi().await.unwrap();
            auth.write_all(&[b'a'; 64]).await.unwrap();
            auth.finish().unwrap();
            let ack = ack.read_to_end(2 + MAX_INVITE_ADDRESS).await.unwrap();
            assert_eq!(
                Ticket::decode_address(ack.strip_prefix(b"OK").unwrap()).unwrap(),
                host.addr()
            );

            let (mut chat_tx, mut chat_rx) = guest_conn.open_bi().await.unwrap();
            chat_tx.write_all(b"one").await.unwrap();
            let (mut chat, _) = gateway.accept().await.unwrap();
            let mut message = [0; 3];
            chat.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"one");
            chat.write_all(b"ACK").await.unwrap();
            chat_rx.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"ACK");

            let mut buffer = [0; 16];
            guest_conn
                .send_datagram(Bytes::from_static(b"\x12\x34first"))
                .unwrap();
            let (size, first_addr) = media.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..size], b"first");
            media.send_to(b"first reply", first_addr).await.unwrap();
            assert_eq!(
                guest_conn.read_datagram().await.unwrap(),
                Bytes::from_static(b"\x12\x34first reply")
            );
            guest_conn
                .send_datagram(Bytes::from_static(b"\x56\x78second"))
                .unwrap();
            let (size, second_addr) = media.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..size], b"second");
            assert_ne!(first_addr, second_addr);

            let (observe_first, first_failure) = oneshot::channel();
            let (observe_second, second_failure) = oneshot::channel();
            inject.try_send(observe_first).unwrap();
            inject.try_send(observe_second).unwrap();
            let (first_failure, port) = first_failure.await.unwrap();
            assert_eq!(port, first_addr.port());

            chat_tx.write_all(b"two").await.unwrap();
            chat.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"two");
            chat.write_all(b"ACK").await.unwrap();
            chat_rx.read_exact(&mut message).await.unwrap();
            assert_eq!(&message, b"ACK");
            media.send_to(b"second reply", second_addr).await.unwrap();
            assert_eq!(
                guest_conn.read_datagram().await.unwrap(),
                Bytes::from_static(b"\x56\x78second reply")
            );

            let (second_failure, port) = second_failure.await.unwrap();
            assert_eq!(port, first_addr.port());
            assert!(second_failure - first_failure >= Duration::from_millis(15));

            // No guest traffic on this flow has prompted a restart.
            media.send_to(b"first resumed", first_addr).await.unwrap();
            assert_eq!(
                timeout(Duration::from_secs(2), guest_conn.read_datagram())
                    .await
                    .expect("host media receive did not recover on its original UDP port")
                    .unwrap(),
                Bytes::from_static(b"\x12\x34first resumed")
            );
            guest_conn
                .send_datagram(Bytes::from_static(b"\x12\x34still first"))
                .unwrap();
            let (size, address) = media.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..size], b"still first");
            assert_eq!(address, first_addr);
        })
        .await
        .expect("authenticated tunnel did not finish all round trips");
        guest_conn.close(0u8.into(), b"done");
        timeout(Duration::from_secs(2), host_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
    }

    #[tokio::test]
    async fn default_datagram_buffer_sheds_older_media_without_using_streams() {
        let host = endpoint_builder(0)
            .relay_mode(iroh::RelayMode::Disabled)
            .clear_address_lookup()
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let guest = local_endpoint().bind().await.unwrap();
        let (guest_conn, host_conn) = connect_local(&host, &guest).await;
        let counters = Arc::new(MediaCounters::default());
        let outgoing = OutgoingPackets::new(&host_conn, counters.clone());

        let empty_space = host_conn.datagram_send_buffer_space();
        assert!((1900..=2048).contains(&empty_space), "free: {empty_space}");
        // No awaits in this current-thread test until all frames have been submitted.
        for sequence in 0..120 {
            outgoing.send(0x1234, &[sequence; 155]).unwrap();
        }
        let queued = empty_space.saturating_sub(host_conn.datagram_send_buffer_space());
        assert!((155..120 * 157).contains(&queued));
        assert_eq!(counters.udp_datagram.sample(), (120, 120 * 155));
        assert_eq!(counters.udp_stream_queue.sample(), (0, 0));
        assert_eq!(counters.datagram_rejected.load(Ordering::Relaxed), 0);

        let frame = timeout(Duration::from_secs(2), guest_conn.read_datagram())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&frame[..2], b"\x12\x34");
        assert!(frame[2] > 0, "the oldest queued frame was retained");

        let oversized = vec![7; 16_000];
        outgoing.send(0x1234, &oversized).unwrap();
        let frame = timeout(Duration::from_secs(2), async {
            guest_conn
                .accept_uni()
                .await
                .unwrap()
                .read_to_end(MAX_PACKET + 2)
                .await
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(&frame[..2], b"\x12\x34");
        assert_eq!(&frame[2..], &oversized);
        guest_conn.close(0u8.into(), b"done");
    }

    #[tokio::test]
    async fn short_and_preflighted_datagrams_classify_the_same_fallbacks() {
        let host = local_endpoint()
            .transport_config(
                QuicTransportConfig::builder()
                    .datagram_receive_buffer_size(None)
                    .build(),
            )
            .bind()
            .await
            .unwrap();
        let guest = local_endpoint().bind().await.unwrap();
        let (guest_conn, host_conn) = connect_local(&host, &guest).await;
        for (conn, unavailable, rejected) in [(&guest_conn, 2, 0), (&host_conn, 0, 2)] {
            let counters = Arc::new(MediaCounters::default());
            let outgoing = OutgoingPackets::new(conn, counters.clone());
            outgoing.send(1, &[1; 256]).unwrap();
            outgoing.send(2, &[2; 257]).unwrap();
            assert_eq!(counters.udp_stream_queue.sample(), (2, 513));
            assert_eq!(counters.udp_datagram.sample(), (0, 0));
            assert_eq!(counters.oversized.load(Ordering::Relaxed), 0);
            assert_eq!(
                counters.datagram_unavailable.load(Ordering::Relaxed),
                unavailable
            );
            assert_eq!(counters.datagram_rejected.load(Ordering::Relaxed), rejected);
        }
        guest_conn.close(0u8.into(), b"done");
    }

    #[tokio::test]
    async fn media_stream_counters_distinguish_fallbacks_and_full_queue_drops() {
        let host = local_endpoint().bind().await.unwrap();
        let guest = local_endpoint().bind().await.unwrap();
        let (guest_conn, host_conn) = connect_local(&host, &guest).await;
        let counters = Arc::new(MediaCounters::default());
        let outgoing = OutgoingPackets::new(&host_conn, counters.clone());
        let payload = vec![7; 16_000];

        outgoing.send(0x1234, b"live audio").unwrap();
        for _ in 0..=MAX_QUEUED_MEDIA_STREAMS {
            outgoing.send(0x1234, &payload).unwrap();
        }

        assert_eq!(
            counters.udp_stream_queue.sample(),
            (
                MAX_QUEUED_MEDIA_STREAMS as u64,
                (MAX_QUEUED_MEDIA_STREAMS * payload.len()) as u64
            ),
        );
        assert_eq!(counters.queue_drops.load(Ordering::Relaxed), 1);
        assert_eq!(
            counters.oversized.load(Ordering::Relaxed),
            MAX_QUEUED_MEDIA_STREAMS as u64 + 1,
        );
        assert_eq!(counters.datagram_unavailable.load(Ordering::Relaxed), 0);
        assert_eq!(counters.datagram_rejected.load(Ordering::Relaxed), 0);
        assert_eq!(
            timeout(Duration::from_secs(2), guest_conn.read_datagram())
                .await
                .unwrap()
                .unwrap(),
            Bytes::from_static(b"\x12\x34live audio")
        );
        let frame = timeout(Duration::from_secs(2), async {
            guest_conn
                .accept_uni()
                .await
                .unwrap()
                .read_to_end(MAX_PACKET + 2)
                .await
                .unwrap()
        })
        .await
        .unwrap();
        assert_eq!(&frame[2..], &payload);
        assert!(counters.finished.load(Ordering::Relaxed) > 0);
    }

    #[tokio::test]
    async fn media_stream_counters_distinguish_queue_expiry_and_stream_open_timeout() {
        let host = local_endpoint().bind().await.unwrap();
        let guest = local_endpoint()
            .transport_config(
                QuicTransportConfig::builder()
                    .max_concurrent_uni_streams(0u8.into())
                    .build(),
            )
            .bind()
            .await
            .unwrap();
        let (_guest_conn, host_conn) = connect_local(&host, &guest).await;
        let counters = Arc::new(MediaCounters::default());
        let (outbound, queue) = mpsc::channel(2);
        let (_stop, stopped) = oneshot::channel();
        outbound.try_send((Instant::now(), Bytes::new())).unwrap();
        outbound
            .try_send((Instant::now() + Duration::from_millis(500), Bytes::new()))
            .unwrap();
        drop(outbound);

        OutgoingPackets::send_large(host_conn, queue, stopped, counters.clone()).await;

        assert_eq!(counters.queue_expirations.load(Ordering::Relaxed), 1);
        assert_eq!(counters.open_timeouts.load(Ordering::Relaxed), 1);
        assert_eq!(counters.write_timeouts.load(Ordering::Relaxed), 0);
        assert_eq!(counters.finished.load(Ordering::Relaxed), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_datagram_overtakes_media_waiting_for_send_stream_credit() {
        let host = local_endpoint().bind().await.unwrap();
        let guest = local_endpoint()
            .transport_config(
                QuicTransportConfig::builder()
                    .max_concurrent_uni_streams(0u8.into())
                    .build(),
            )
            .bind()
            .await
            .unwrap();
        let (guest_conn, host_conn) = connect_local(&host, &guest).await;
        assert!(futures_util::poll!(Box::pin(host_conn.open_uni())).is_pending());
        let large = vec![7; 16_000];
        assert!(large.len() > host_conn.max_datagram_size().unwrap());

        let media = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(media_addr) = media.local_addr().unwrap() else {
            unreachable!();
        };
        let key = "a".repeat(64);
        let diagnostics = Diagnostics::default();
        let host_diagnostics = diagnostics.clone();
        let address = host.watch_addr();
        let host_task = tokio::spawn(async move {
            run_host(
                &host_conn,
                (key, address),
                0,
                media_addr,
                host_diagnostics,
                TRANSPORT_SAMPLE_INTERVAL,
                None,
            )
            .await
        });
        let (mut auth, mut ack) = guest_conn.open_bi().await.unwrap();
        auth.write_all(&[b'a'; 64]).await.unwrap();
        auth.finish().unwrap();
        let ack = timeout(
            Duration::from_secs(5),
            ack.read_to_end(2 + MAX_INVITE_ADDRESS),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            Ticket::decode_address(ack.strip_prefix(b"OK").unwrap()).unwrap(),
            host.addr()
        );

        guest_conn
            .send_datagram(Bytes::from_static(b"\x12\x34probe"))
            .unwrap();
        let mut probe = [0; 16];
        let (size, bridge_addr) = timeout(Duration::from_secs(5), media.recv_from(&mut probe))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&probe[..size], b"probe");
        media.send_to(&large, bridge_addr).await.unwrap();
        media.send_to(b"live audio", bridge_addr).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(2), guest_conn.read_datagram())
                .await
                .expect("live audio stalled waiting for stream credit")
                .unwrap(),
            Bytes::from_static(b"\x12\x34live audio")
        );

        guest_conn.set_max_concurrent_uni_streams(1u8.into());
        let frame = timeout(Duration::from_secs(2), async {
            guest_conn
                .accept_uni()
                .await
                .unwrap()
                .read_to_end(MAX_PACKET + 2)
                .await
                .unwrap()
        })
        .await
        .expect("large packet was not sent after stream credit became available");
        assert_eq!(&frame[..2], b"\x12\x34");
        assert_eq!(&frame[2..], &large);
        guest_conn.close(0u8.into(), b"done");
        timeout(Duration::from_secs(2), host_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();

        let directory = tempfile::tempdir().unwrap();
        let sample = timeout(Duration::from_secs(2), async {
            loop {
                let report: serde_json::Value = tokio::task::block_in_place(|| {
                    let path = diagnostics.export(directory.path()).unwrap();
                    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
                });
                let sample = report["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|event| {
                        let data = &event["data"];
                        (data["transport_event"] == "sample" && data["phase"] == "final")
                            .then_some(data)
                    });
                if let Some(sample) = sample {
                    break sample.clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("transport observer did not record a final sample");
        assert_eq!(sample["forwarded_udp_quic_datagram_admitted_packets"], 1);
        assert_eq!(
            sample["forwarded_udp_quic_datagram_admitted_bytes"],
            b"live audio".len()
        );
        assert_eq!(sample["forwarded_udp_stream_queue_admitted_packets"], 1);
        assert_eq!(
            sample["forwarded_udp_stream_queue_admitted_bytes"],
            large.len()
        );
        assert_eq!(sample["media_stream_fallbacks"], 1);
        assert_eq!(sample["media_stream_fallback_oversized_packets"], 1);
        assert_eq!(
            sample["media_stream_fallback_datagram_unavailable_packets"],
            0
        );
        assert_eq!(sample["media_stream_fallback_datagram_rejected_packets"], 0);
        assert_eq!(sample["host_udp_receive_errors"], 0);
        assert_eq!(sample["host_udp_receive_recoveries"], 0);
        assert_eq!(sample["forwarded_udp_local_send_errors"], 0);
        assert_eq!(sample["forwarded_udp_receive_admitted_packets"], 1);
        assert_eq!(
            sample["forwarded_udp_receive_admitted_bytes"],
            b"probe".len()
        );
        assert!(sample["quic_udp_payload_bytes_sent"].as_u64().unwrap() > large.len() as u64);
        assert!(
            sample["quic_udp_payload_bytes_received"].as_u64().unwrap() > b"probe".len() as u64
        );
        assert!(sample["quic_datagram_frames_sent"].as_u64().unwrap() >= 1);
        assert!(sample["quic_datagram_frames_received"].as_u64().unwrap() >= 1);
        assert!(sample["quic_datagram_send_buffer_free_bytes"].is_u64());
        assert_eq!(
            sample["quic_datagram_send_buffer_empty_free_bytes"],
            sample["quic_datagram_send_buffer_free_bytes"]
        );
        assert_eq!(sample["quic_datagram_send_buffer_queued_payload_bytes"], 0);
    }

    #[tokio::test]
    async fn local_udp_send_error_is_counted_without_losing_the_next_packet() {
        let connected = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let unconnected = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = receiver.local_addr().unwrap();
        connected.connect(address).await.unwrap();
        let counters = MediaCounters::default();
        // One byte beyond the 16-bit IPv4 UDP payload limit.
        let large = vec![0; 65_508];

        counters
            .forward_to_local_udp(large.len(), connected.send(&large))
            .await;
        counters
            .forward_to_local_udp(large.len(), unconnected.send_to(&large, address))
            .await;
        counters
            .forward_to_local_udp(2, connected.send(b"ok"))
            .await;

        let mut packet = [0; 2];
        let size = timeout(Duration::from_secs(2), receiver.recv(&mut packet))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&packet[..size], b"ok");
        assert_eq!(counters.udp_receive.sample(), (3, 131_018));
        assert_eq!(counters.local_send_errors.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn incomplete_media_stream_is_reset_after_send_timeout() {
        let host = local_endpoint().bind().await.unwrap();
        let guest = local_endpoint()
            .transport_config(
                QuicTransportConfig::builder()
                    .stream_receive_window(64u8.into())
                    .build(),
            )
            .bind()
            .await
            .unwrap();
        let (guest_conn, host_conn) = connect_local(&host, &guest).await;
        let counters = Arc::new(MediaCounters::default());
        let outgoing = OutgoingPackets::new(&host_conn, counters.clone());
        let payload = vec![7; 16_000];
        outgoing.send(0x1234, &payload).unwrap();

        let mut stream = timeout(Duration::from_secs(2), guest_conn.accept_uni())
            .await
            .expect("oversized media did not start writing")
            .unwrap();
        let reset = timeout(Duration::from_secs(5), stream.received_reset())
            .await
            .expect("oversized media stream remained open after the send deadline")
            .unwrap();
        assert!(
            reset.is_some(),
            "partial media was finished without a reset"
        );
        assert_eq!(counters.write_timeouts.load(Ordering::Relaxed), 1);
        assert_eq!(counters.finished.load(Ordering::Relaxed), 0);

        outgoing.send(0x1234, b"live audio").unwrap();
        assert_eq!(
            timeout(Duration::from_secs(2), guest_conn.read_datagram())
                .await
                .unwrap()
                .unwrap(),
            Bytes::from_static(b"\x12\x34live audio")
        );
        guest_conn.close(0u8.into(), b"done");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_datagram_overtakes_partial_media_stream() {
        let host = local_endpoint().bind().await.unwrap();
        let guest = local_endpoint().bind().await.unwrap();
        let (sender, receiver) = connect_local(&host, &guest).await;
        let initial_stream_frames = receiver.stats().frame_rx.stream;
        let mut slow = sender.open_uni().await.unwrap();
        let payload = vec![7; 1600];
        slow.write_all(&payload[..20]).await.unwrap();
        // Only the prefix of the fallback packet is available when the receiver polls.
        timeout(Duration::from_secs(2), async {
            while receiver.stats().frame_rx.stream == initial_stream_frames {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut packets = IncomingPackets::default();
        let counters = MediaCounters::default();
        let mut next = Box::pin(packets.receive(&receiver, &counters));
        assert!(futures_util::poll!(&mut next).is_pending());
        let audio = Bytes::from_static(b"fresh audio");
        sender.send_datagram(audio.clone()).unwrap();
        let started = Instant::now();
        let first = timeout(Duration::from_millis(500), next).await;
        assert!(
            first.is_ok(),
            "audio remained blocked for {:?} on a partial stream",
            started.elapsed()
        );
        assert_eq!(first.unwrap().unwrap(), audio);
        println!(
            "audio delivered in {:?} with fallback stream still unfinished",
            started.elapsed()
        );
        slow.write_all(&payload[20..]).await.unwrap();
        slow.finish().unwrap();
        assert_eq!(
            &timeout(
                Duration::from_secs(2),
                packets.receive(&receiver, &counters)
            )
            .await
            .unwrap()
            .unwrap()[..],
            &payload[..]
        );
        sender.close(0u8.into(), b"done");
    }

    #[test]
    fn dormant_media_flows_expire_and_new_connections_replace_old_ports() {
        let mut flows = Flows::new();
        for id in 0..MAX_FLOWS as u16 {
            flows.insert(id, id);
        }
        flows.0.get_mut(&4).unwrap().0 = Instant::now() - Duration::from_secs(20);
        flows.insert(65, 65);
        assert!(flows.get(4).is_none());
        assert_eq!(flows.get(65), Some(&65));
        flows.0.get_mut(&65).unwrap().0 = Instant::now() - FLOW_IDLE;
        flows.expire();
        assert!(flows.get(65).is_none());
        assert_eq!(flows.0.len(), MAX_FLOWS - 1);
    }
}

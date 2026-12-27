pub(crate) mod rtp_trace;
mod subscriptions;
mod tunnel;

use crate::{
    host::{Host, HostIdentity},
    lobby::ROOM_PROTOCOL,
    network::{GuestEndpoint, Ticket},
    preferences::Profile,
    voice::{join_microphone, remote_pcm_stream, ScenarioPlayback},
};
use futures_util::{
    future::{join_all, try_join_all},
    SinkExt, StreamExt,
};
use livekit::{
    prelude::{RemoteAudioTrack, RemoteTrack, Room, RoomEvent},
    webrtc::{
        audio_source::native::NativeAudioSource,
        prelude::AudioFrame,
        stats::{InboundRtpStats, RtcStats},
    },
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    net::SocketAddrV4,
    path::Path,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::{mpsc::UnboundedReceiver, Barrier},
    task::JoinSet,
    time::{timeout, timeout_at, Instant},
};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Result<T> = std::result::Result<T, String>;
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

async fn send(ws: &mut Socket, op: Value) -> Result<()> {
    ws.send(Message::Text(op.to_string().into()))
        .await
        .map_err(err)
}

async fn event(ws: &mut Socket, accept: impl Fn(&Value) -> bool) -> Result<Value> {
    timeout(Duration::from_secs(7), async {
        while let Some(frame) = ws.next().await {
            match frame.map_err(err)? {
                Message::Text(t) => {
                    let v: Value = serde_json::from_str(&t).map_err(err)?;
                    if v["type"] == "error" {
                        return Err(v["message"].to_string());
                    }
                    if accept(&v) {
                        return Ok(v);
                    }
                }
                Message::Ping(p) => ws.send(Message::Pong(p)).await.map_err(err)?,
                Message::Close(_) => break,
                _ => {}
            }
        }
        Err("lobby socket closed".to_string())
    })
    .await
    .map_err(|_| "lobby event timed out".to_string())?
}

async fn login(
    port: u16,
    invite_key: &str,
    identity: &str,
    playback: Option<SocketAddrV4>,
) -> Result<(Socket, Value)> {
    let (mut ws, _) = connect_async(format!("ws://127.0.0.1:{port}/ws"))
        .await
        .map_err(err)?;
    send(
        &mut ws,
        json!({"type":"hello","roomProtocol":ROOM_PROTOCOL,"inviteKey":invite_key,"identity":identity,"nickname":"PCM test",
        "playbackAddress":playback.map(|addr|addr.to_string())}),
    )
    .await?;
    let v = event(&mut ws, |v| v["type"] == "snapshot").await?;
    Ok((ws, v))
}

async fn ticket(ws: &mut Socket, room: &str) -> Result<String> {
    let voice = event(ws, |v| {
        v["type"] == "voice" && v["roomId"] == room && v["token"].is_string()
    })
    .await?;
    Ok(voice["token"]
        .as_str()
        .ok_or("voice event missing token")?
        .into())
}

async fn keep_alive(ws: &mut Socket) {
    while let Some(Ok(message)) = ws.next().await {
        match message {
            Message::Ping(p) => {
                if ws.send(Message::Pong(p)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

// Verify the receiver really selected the guest's iroh UDP forwarder. Two
// processes on the same machine could otherwise negotiate a direct ICE route.
fn selected_proxy(stats: &[RtcStats], proxy: SocketAddrV4, sending: bool) -> bool {
    stats.iter().any(|entry| {
        let RtcStats::Transport(transport) = entry else {
            return false;
        };
        if !stats.iter().any(|s| match s {
            RtcStats::InboundRtp(r) if !sending => {
                r.stream.transport_id == transport.rtc.id
                    && r.stream.kind == "audio"
                    && r.received.packets_received > 0
            }
            RtcStats::OutboundRtp(r) if sending => {
                r.stream.transport_id == transport.rtc.id
                    && r.stream.kind == "audio"
                    && r.sent.packets_sent > 0
            }
            _ => false,
        }) {
            return false;
        }
        stats.iter().any(|pair| {
            let RtcStats::CandidatePair(pair) = pair else {
                return false;
            };
            if pair.rtc.id != transport.transport.selected_candidate_pair_id
                || (if sending {
                    pair.candidate_pair.bytes_sent
                } else {
                    pair.candidate_pair.bytes_received
                }) == 0
            {
                return false;
            }
            stats.iter().any(|remote| {
                let RtcStats::RemoteCandidate(remote) = remote else {
                    return false;
                };
                remote.rtc.id == pair.candidate_pair.remote_candidate_id
                    && remote.remote_candidate.address == proxy.ip().to_string()
                    && remote.remote_candidate.port == i32::from(proxy.port())
                    && remote.remote_candidate.protocol.eq_ignore_ascii_case("udp")
            })
        })
    })
}

fn describe_routes(stats: &[RtcStats]) -> String {
    let mut rows = Vec::new();
    for stat in stats {
        match stat {
            RtcStats::Transport(t) => rows.push(format!("transport {} selected={} ice={:?}", t.rtc.id,
                t.transport.selected_candidate_pair_id, t.transport.ice_state)),
            RtcStats::CandidatePair(p) if p.candidate_pair.nominated || stats.iter().any(|entry|
                matches!(entry, RtcStats::Transport(t) if t.transport.selected_candidate_pair_id == p.rtc.id)
            ) => rows.push(format!("pair {} local={} remote={} state={:?} tx={} rx={}",
                p.rtc.id, p.candidate_pair.local_candidate_id, p.candidate_pair.remote_candidate_id,
                p.candidate_pair.state, p.candidate_pair.bytes_sent, p.candidate_pair.bytes_received)),
            RtcStats::LocalCandidate(c) => rows.push(format!("local {} {}:{} {} {:?}",
                c.rtc.id, c.local_candidate.address, c.local_candidate.port,
                c.local_candidate.protocol, c.local_candidate.candidate_type)),
            RtcStats::RemoteCandidate(c) => rows.push(format!("remote {} {}:{} {} {:?}",
                c.rtc.id, c.remote_candidate.address, c.remote_candidate.port,
                c.remote_candidate.protocol, c.remote_candidate.candidate_type)),
            RtcStats::InboundRtp(r) => rows.push(format!("in {} transport={} packets={}",
                r.stream.kind, r.stream.transport_id, r.received.packets_received)),
            RtcStats::OutboundRtp(r) => rows.push(format!("out {} transport={} packets={}",
                r.stream.kind, r.stream.transport_id, r.sent.packets_sent)),
            _ => (),
        }
    }
    rows.join("; ")
}

async fn verify_guest_media(room: &Room, guest: &GuestEndpoint) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let stats = room.get_stats().await.map_err(err)?;
        let subscriber_ok = selected_proxy(&stats.subscriber_stats, guest.media, false);
        let publisher_ok = selected_proxy(&stats.publisher_stats, guest.media, true);
        if subscriber_ok && publisher_ok {
            println!(
                "guest UDP proxy {} confirmed on sending and receiving ICE transports",
                guest.media
            );
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("decoded tones; guest forwarder {}, iroh {:?}, subscriber {subscriber_ok}, publisher {publisher_ok}\nsubscriber stats: {}\npublisher stats: {}",
                guest.media, guest.selected_transport(), describe_routes(&stats.subscriber_stats),
                describe_routes(&stats.publisher_stats)));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// Correlate against both quadratures so the received codec frame can start at
// any phase. An unrelated microphone, comfort noise, or silent stream must fail.
fn contains_tone(samples: &[i16], hz: f64) -> bool {
    let (mut sine, mut cosine, mut energy) = (0., 0., 0.);
    for (i, &v) in samples.iter().enumerate() {
        let phase = std::f64::consts::TAU * i as f64 * hz / 48_000.;
        let sample = v as f64;
        sine += sample * phase.sin();
        cosine += sample * phase.cos();
        energy += sample * sample;
    }
    let n = samples.len() as f64;
    energy > n * 300_f64.powi(2) && 2. * (sine * sine + cosine * cosine) > 0.60 * n * energy
}

async fn feed_tone(source: &NativeAudioSource, hz: f64) -> Result<()> {
    let samples: Vec<i16> = (0..480)
        .map(|i| (7000. * (std::f64::consts::TAU * i as f64 * hz / 48_000.).sin()) as i16)
        .collect();
    let frame = AudioFrame {
        data: samples.as_slice().into(),
        sample_rate: 48_000,
        num_channels: 1,
        samples_per_channel: 480,
    };
    let mut clock = tokio::time::interval(Duration::from_millis(10));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        clock.tick().await;
        source.capture_frame(&frame).await.map_err(err)?;
    }
}

const MARKER_COUNT: usize = 10;
const MARKER_SLOT_MS: u64 = 160;
const MARKER_LENGTH_MS: u64 = 80;
// Local reference runs peaked at 192 ms when scheduling was stable. Allow
// twice that and always observe at least this long after the last marker.
const MARKER_BUDGET_MS: u64 = 400;
// Preserve the original comparison CSV and latency percentiles.
const LEGACY_MARKER_WINDOW: Duration = Duration::from_secs(1);
const DEFAULT_PLAYERS: usize = 4;
const MAX_PLAYERS: usize = 5;
const TIMELINE_INTERVAL: Duration = Duration::from_millis(500);
const INJECTED_PAUSE: Duration = Duration::from_millis(60);
type MarkerTimes = [OnceLock<Instant>; MARKER_COUNT];
type FaultWindow = (Instant, Instant);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TestEncoder {
    kbps: u64,
    red: bool,
}

tokio::task_local! {
    static TEST_ENCODER: TestEncoder;
}

impl TestEncoder {
    fn parse(rate: Option<&str>, red: Option<&str>, narrow: bool) -> Result<Self> {
        // Keep the original paired preset for existing comparison scripts.
        if narrow && (rate.is_some() || red.is_some()) {
            return Err("use either the narrow preset or independent encoder controls".into());
        }
        let kbps = match rate {
            Some("16") => 16,
            Some("24") => 24,
            None if narrow => 16,
            None => 24,
            _ => return Err("DUIPIN_TEST_AUDIO_KBPS must be 16 or 24".into()),
        };
        let red = match red {
            Some("0") => false,
            Some("1") => true,
            None => !narrow,
            _ => return Err("DUIPIN_TEST_AUDIO_RED must be 0 or 1".into()),
        };
        Ok(Self { kbps, red })
    }
}

pub(crate) fn configure_test_encoder(options: &mut livekit::options::TrackPublishOptions) {
    let _ = TEST_ENCODER.try_with(|encoder| {
        options.audio_encoding = Some(livekit::options::AudioEncoding {
            max_bitrate: encoder.kbps * 1_000,
        });
        options.red = encoder.red;
    });
}

#[test]
fn bitrate_and_redundancy_are_independent_of_each_other() {
    for (rate, red) in [(16, true), (16, false), (24, true), (24, false)] {
        let encoder = TestEncoder::parse(
            Some(&rate.to_string()),
            Some(if red { "1" } else { "0" }),
            false,
        )
        .unwrap();
        assert_eq!(encoder, TestEncoder { kbps: rate, red });
        let mut options = livekit::options::TrackPublishOptions {
            dtx: true,
            ..Default::default()
        };
        TEST_ENCODER.sync_scope(encoder, || configure_test_encoder(&mut options));
        assert_eq!(options.audio_encoding.unwrap().max_bitrate, rate * 1_000);
        assert_eq!(options.red, red);
        assert!(options.dtx);
    }
    assert_eq!(
        TestEncoder::parse(None, None, true).unwrap(),
        TestEncoder {
            kbps: 16,
            red: false
        }
    );
    assert!(TestEncoder::parse(Some("16"), None, false).unwrap().red);
    assert_eq!(TestEncoder::parse(None, Some("0"), false).unwrap().kbps, 24);
    assert!(TestEncoder::parse(Some("0"), None, false).is_err());
    assert!(TestEncoder::parse(None, Some("yes"), false).is_err());
    assert!(TestEncoder::parse(None, Some("1"), true).is_err());
}

const LOSS_PACKETS_PER_TRACK: u8 = 3;
static SFU_AUDIO_LOSS: OnceLock<Mutex<SfuAudioLoss>> = OnceLock::new();

struct SfuAudioLoss {
    starts_at: Instant,
    payload_type: u8,
    dropped: HashMap<(iroh::EndpointId, u16, u32), u8>,
}

impl SfuAudioLoss {
    fn drop_packet(&mut self, at: Instant, peer: iroh::EndpointId, flow: u16, data: &[u8]) -> bool {
        if !(self.starts_at..self.starts_at + Duration::from_secs(1)).contains(&at)
            || data.len() < 12
            || data[0] >> 6 != 2
            || data[1] & 0x7f != self.payload_type
        {
            return false;
        }
        let ssrc = u32::from_be_bytes(data[8..12].try_into().unwrap());
        let count = self.dropped.entry((peer, flow, ssrc)).or_default();
        if *count == LOSS_PACKETS_PER_TRACK {
            return false;
        }
        *count += 1;
        true
    }
}

pub(crate) fn lose_sfu_audio(peer: iroh::EndpointId, flow: u16, data: &[u8]) -> bool {
    SFU_AUDIO_LOSS.get().is_some_and(|loss| {
        loss.lock()
            .unwrap()
            .drop_packet(Instant::now(), peer, flow, data)
    })
}

#[test]
fn media_burst_drops_exactly_three_audio_packets_per_receiver_track() {
    let now = Instant::now();
    let start = now + Duration::from_millis(100);
    let mut loss = SfuAudioLoss {
        starts_at: start,
        payload_type: 63,
        dropped: HashMap::new(),
    };
    let first = iroh::SecretKey::from_bytes(&[42; 32]).public();
    let second = iroh::SecretKey::from_bytes(&[43; 32]).public();
    let mut packet = [0; 24];
    packet[0] = 0x80;
    packet[1] = 63;
    assert!(!loss.drop_packet(now, first, 0, &packet));
    for pt in [0, 111, 200] {
        packet[1] = pt;
        assert!(!loss.drop_packet(start, first, 0, &packet));
    }
    packet[1] = 63 | 0x80;
    for index in 0..4 {
        packet[3] = index;
        let time = start + Duration::from_millis(20 * u64::from(index));
        assert_eq!(loss.drop_packet(time, first, 0, &packet), index < 3);
        assert_eq!(loss.drop_packet(time, second, 0, &packet), index < 3);
    }
    assert!(!loss.drop_packet(start + Duration::from_secs(1), first, 1, &packet));
    assert_eq!(loss.dropped.values().sum::<u8>(), 6);
}

#[derive(Default)]
struct AudioProbe {
    start: OnceLock<Instant>,
    warmup_start: Option<Instant>,
    players: usize,
    active_talkers: usize,
    long_run: bool,
    pause_playout: bool,
    pause_sender: bool,
    inject_fault: bool,
    playout_pause: OnceLock<FaultWindow>,
    sender_pause: OnceLock<FaultWindow>,
    sent: [MarkerTimes; MAX_PLAYERS],
    stop: AtomicBool,
    input_frames: [AtomicU64; MAX_PLAYERS],
    playout_frames: [AtomicU64; MAX_PLAYERS],
    max_input_gap_us: [AtomicU64; MAX_PLAYERS],
    max_capture_call_us: [AtomicU64; MAX_PLAYERS],
}

impl AudioProbe {
    fn all_speaking(&self) -> bool {
        self.active_talkers == self.players
    }

    fn marker_slot_ms(&self) -> u64 {
        // Keep the four-player rotation length in the two-player stall drill,
        // leaving four fresh guest markers after even a 12 s interruption.
        if self.long_run && self.players == 2 {
            MARKER_SLOT_MS * 8
        } else if self.long_run {
            MARKER_SLOT_MS * 4
        } else {
            MARKER_SLOT_MS
        }
    }

    fn marker_window_ms(&self) -> u64 {
        self.marker_slot_ms() * (self.players * MARKER_COUNT) as u64
    }

    fn observation_ms(&self) -> u64 {
        self.marker_window_ms() + MARKER_BUDGET_MS
    }

    fn check_timing(&self) -> Result<()> {
        let expected = self.observation_ms() / 10;
        let mut disturbed = Vec::new();
        for (name, counts, pause) in [
            ("input", &self.input_frames, self.sender_pause.get()),
            ("playout", &self.playout_frames, self.playout_pause.get()),
        ] {
            for (player, count) in counts.iter().take(self.players).enumerate() {
                let missing = expected.saturating_sub(count.load(Ordering::Relaxed));
                // Only guest 1 is deliberately paused. Account for the requested
                // pause, but still measure any scheduler overshoot.
                let injected = if player == 1 && pause.is_some() {
                    INJECTED_PAUSE.as_millis() as u64 / 10
                } else {
                    0
                };
                println!(
                    "{name} {} missed {missing}/{expected} periods ({injected} injected)",
                    player + 1
                );
                // Healthy long-run controls missed <= 7 of 3240 periods per input.
                if missing.saturating_sub(injected) * 100 > expected {
                    disturbed.push(format!("{name} {}", player + 1));
                }
            }
        }
        if disturbed.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "probe scheduling disturbed (>1% missed): {}",
                disturbed.join(", ")
            ))
        }
    }

    fn schedule(&self) -> Instant {
        *self.start.get_or_init(|| {
            let sinks_ready_at = Instant::now() + Duration::from_millis(350);
            match self.warmup_start {
                Some(warmup_start) => {
                    let rotation_ms = self.marker_slot_ms() * self.players as u64;
                    let elapsed_ms = sinks_ready_at.saturating_duration_since(warmup_start);
                    let rotations = elapsed_ms
                        .as_nanos()
                        .div_ceil(u128::from(rotation_ms) * 1_000_000);
                    warmup_start + Duration::from_millis(rotations as u64 * rotation_ms)
                }
                None => sinks_ready_at,
            }
        })
    }

    fn deadline(&self) -> Instant {
        self.schedule() + Duration::from_millis(self.observation_ms())
    }

    fn sender_is_active(&self, sender: usize, lead: usize) -> bool {
        // The lead enters the active group and takes the opening marker.
        (lead + self.players - sender) % self.players < self.active_talkers
    }

    fn warmup_lead(&self, tick: Instant) -> usize {
        let elapsed = self.warmup_start.map_or(Duration::ZERO, |start| {
            tick.saturating_duration_since(start)
        });
        (elapsed.as_millis() / u128::from(self.marker_slot_ms())) as usize % self.players
    }
}

#[test]
fn reduced_activity_preserves_openings_at_every_rotation_boundary() {
    let start = Instant::now();
    let tick = |slot| start + Duration::from_millis(slot * 640);
    for active_talkers in [1, 2] {
        let probe = AudioProbe {
            warmup_start: Some(start),
            players: 5,
            active_talkers,
            long_run: true,
            ..Default::default()
        };
        let leaders_at_each_slot = [0, 1, 2, 3, 4, 0];
        for (slot, lead) in leaders_at_each_slot.into_iter().enumerate() {
            assert_eq!(probe.warmup_lead(tick(slot as u64)), lead);
            assert_eq!(
                (0..5)
                    .filter(|&sender| probe.sender_is_active(sender, lead))
                    .count(),
                active_talkers
            );
            assert!(probe.sender_is_active(lead, lead));
            assert!(!probe.sender_is_active(lead, (lead + 4) % 5));
        }
        assert_eq!((probe.schedule() - start).as_millis() % 3_200, 0);
    }
}

struct CpuContention {
    stop: Arc<AtomicBool>,
    workers: Vec<thread::JoinHandle<()>>,
}

impl CpuContention {
    fn start() -> Self {
        let cpus = thread::available_parallelism().map_or(1, usize::from);
        let count = (cpus / 2).clamp(1, 8);
        let stop = Arc::new(AtomicBool::new(false));
        let workers = (0..count)
            .map(|_| {
                let stop = stop.clone();
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let work_until = std::time::Instant::now() + Duration::from_millis(20);
                        while std::time::Instant::now() < work_until {
                            std::hint::spin_loop();
                        }
                        thread::park_timeout(Duration::from_millis(10));
                    }
                })
            })
            .collect();
        println!("CPU contention: {count} workers, 20 ms busy / 10 ms paused");
        Self { stop, workers }
    }
}

impl Drop for CpuContention {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for worker in self.workers.drain(..) {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn tone_block(frequency: f64) -> [i16; 480] {
    std::array::from_fn(|index| {
        (7000. * (std::f64::consts::TAU * index as f64 * frequency / 48_000.).sin()) as i16
    })
}

fn marker_frequency(sender: usize, number: usize) -> f64 {
    1800. + 100. * (sender * MARKER_COUNT + number) as f64
}

async fn feed_probe(
    source: &NativeAudioSource,
    base: f64,
    sender: usize,
    probe: &AudioProbe,
) -> Result<()> {
    let regular = tone_block(base);
    let silence = [0; 480];
    let markers: [_; MARKER_COUNT] =
        std::array::from_fn(|number| tone_block(marker_frequency(sender, number)));
    let period = Duration::from_millis(10);
    let marker_slot_ms = probe.marker_slot_ms();
    let observation = Duration::from_millis(probe.observation_ms());
    // Between the fourth and fifth long-run markers.
    let pause_offset = Duration::from_millis(2300);
    let mut pause_sender = probe.pause_sender && sender == 1;
    let mut next = Instant::now();
    let mut previous_frame = next;
    let mut warmup_input_recorded = false;
    rtp_trace::phase("pcm-feeding", sender);
    loop {
        thread::sleep(next.saturating_duration_since(Instant::now()));
        if probe.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if pause_sender
            && probe
                .start
                .get()
                .is_some_and(|start| next >= *start + pause_offset)
        {
            pause_sender = false;
            let before = Instant::now();
            thread::sleep(INJECTED_PAUSE);
            let resumed = Instant::now();
            probe.sender_pause.set((before, resumed)).unwrap();
            rtp_trace::phase_at("capture-pause-start", sender, before.into_std());
            rtp_trace::phase_at("capture-pause-resume", sender, resumed.into_std());
            println!(
                "guest 1 injected sender pause: requested=60 ms actual={:.1} ms PCM injection gap={:.1} ms",
                (resumed - before).as_secs_f64() * 1000.,
                (resumed - previous_frame).as_secs_f64() * 1000.,
            );
        }
        let now = Instant::now();
        let tick = next;
        let missed = (now.saturating_duration_since(tick).as_millis() / 10) as u32;
        next += period * (1 + missed);
        let measuring = probe
            .start
            .get()
            .is_some_and(|&start| now >= start && now < start + observation);
        if measuring {
            probe.input_frames[sender].fetch_add(1, Ordering::Relaxed);
            let gap_us = now.duration_since(previous_frame).as_micros() as u64;
            probe.max_input_gap_us[sender].fetch_max(gap_us, Ordering::Relaxed);
        }
        let elapsed = probe
            .start
            .get()
            .and_then(|start| tick.checked_duration_since(*start));
        let samples = if let Some(elapsed) = elapsed {
            let elapsed_ms = elapsed.as_millis() as u64;
            let slot = (elapsed_ms / marker_slot_ms) as usize;
            let lead = slot % probe.players;
            let number = slot / probe.players;
            if number < markers.len()
                && lead == sender
                && elapsed_ms % marker_slot_ms < MARKER_LENGTH_MS
            {
                probe.sent[sender][number].get_or_init(|| {
                    if !probe.all_speaking() {
                        rtp_trace::marker("input-onset", sender, None, number, now.into_std());
                    }
                    rtp_trace::marker("input", sender, None, number, now.into_std());
                    now
                });
                &markers[number]
            } else if probe.sender_is_active(sender, lead) {
                &regular
            } else {
                &silence
            }
        } else if probe.sender_is_active(sender, probe.warmup_lead(tick)) {
            if !warmup_input_recorded {
                rtp_trace::phase_at("warmup-input", sender, now.into_std());
                warmup_input_recorded = true;
            }
            &regular
        } else {
            &silence
        };
        previous_frame = now;
        source
            .capture_frame(&AudioFrame {
                data: samples.as_slice().into(),
                sample_rate: 48_000,
                num_channels: 1,
                samples_per_channel: 480,
            })
            .await
            .map_err(err)?;
        if measuring {
            let capture_us = now.elapsed().as_micros() as u64;
            probe.max_capture_call_us[sender].fetch_max(capture_us, Ordering::Relaxed);
        }
    }
}

fn tone_power(samples: &[i16], frequency: f64) -> f64 {
    let coefficient = 2. * (std::f64::consts::TAU * frequency / 48_000.).cos();
    let (mut latest, mut previous) = (0., 0.);
    for &sample in samples {
        (latest, previous) = (f64::from(sample) + coefficient * latest - previous, latest);
    }
    latest * latest + previous * previous - coefficient * previous * latest
}

#[derive(Default)]
struct MeasuredPath {
    sender: usize,
    receiver: usize,
    marks: [Option<Duration>; MARKER_COUNT],
    delivered: usize,
    unrecognized: usize,
    current_gap: usize,
    longest_gap: usize,
    current_quiet: usize,
    longest_quiet: usize,
    last_pcm_at: Option<Instant>,
    last_recognized_at: Option<Instant>,
    longest_pcm_pause: Duration,
    longest_unrecognized_elapsed: Duration,
    recognition_times: Vec<Instant>,
    injected_playout_pause: Option<Duration>,
}

impl MeasuredPath {
    fn end_window(&mut self, start: Instant, deadline: Instant) {
        let from_pcm = deadline.saturating_duration_since(self.last_pcm_at.unwrap_or(start));
        self.longest_pcm_pause = self.longest_pcm_pause.max(from_pcm);
        let from_tone =
            deadline.saturating_duration_since(self.last_recognized_at.unwrap_or(start));
        self.longest_unrecognized_elapsed = self.longest_unrecognized_elapsed.max(from_tone);
    }

    fn observe(
        &mut self,
        samples: &[i16],
        base: f64,
        at: Instant,
        probe: &AudioProbe,
        power_fraction: f64,
    ) {
        let energy = samples
            .iter()
            .map(|&sample| f64::from(sample).powi(2))
            .sum::<f64>();
        let threshold = 0.5 * power_fraction * samples.len() as f64 * energy;
        let audible = energy > samples.len() as f64 * 300_f64.powi(2);
        let mut recognized = audible && tone_power(samples, base) > threshold;
        if audible && !recognized && at < probe.deadline() {
            for (number, sent) in probe.sent[self.sender].iter().enumerate().rev() {
                let Some(delay) = sent.get().and_then(|sent| at.checked_duration_since(*sent))
                else {
                    continue;
                };
                if self.marks[number]
                    .is_some_and(|first| delay > first + Duration::from_millis(MARKER_LENGTH_MS))
                {
                    continue;
                }
                if tone_power(samples, marker_frequency(self.sender, number)) > threshold {
                    self.marks[number].get_or_insert_with(|| {
                        if delay >= LEGACY_MARKER_WINDOW {
                            return delay;
                        }
                        let endpoint = if power_fraction > 0.5 {
                            "decoded"
                        } else {
                            "mixed"
                        };
                        rtp_trace::marker(
                            endpoint,
                            self.sender,
                            Some(self.receiver),
                            number,
                            at.into_std(),
                        );
                        delay
                    });
                    recognized = true;
                    break;
                }
            }
        }
        let start = probe.schedule();
        if (start..probe.deadline()).contains(&at) {
            let block_time = Duration::from_micros(samples.len() as u64 * 1_000_000 / 48_000);
            let pcm_pause = at
                .saturating_duration_since(self.last_pcm_at.unwrap_or(start))
                .saturating_sub(block_time);
            if power_fraction <= 0.5
                && self.receiver == 1
                && self.last_pcm_at.zip(probe.playout_pause.get()).is_some_and(
                    |(previous_pcm, &(started, resumed))| previous_pcm <= started && at >= resumed,
                )
            {
                self.injected_playout_pause = Some(pcm_pause);
            }
            self.longest_pcm_pause = self.longest_pcm_pause.max(pcm_pause);
            self.last_pcm_at = Some(at);
            self.delivered += samples.len();
            if audible {
                self.current_quiet = 0;
            } else {
                self.current_quiet += samples.len();
                self.longest_quiet = self.longest_quiet.max(self.current_quiet);
            }
            // A missing callback has no samples to classify. Count elapsed time
            // up to the next recognized block, including the time it was absent.
            let elapsed = at.saturating_duration_since(self.last_recognized_at.unwrap_or(start));
            let gap = if recognized {
                elapsed.saturating_sub(block_time)
            } else {
                elapsed
            };
            self.longest_unrecognized_elapsed = self.longest_unrecognized_elapsed.max(gap);
            if recognized {
                self.last_recognized_at = Some(at);
                if probe.inject_fault {
                    self.recognition_times.push(at);
                }
                self.current_gap = 0;
            } else {
                self.unrecognized += samples.len();
                self.current_gap += samples.len();
                self.longest_gap = self.longest_gap.max(self.current_gap);
            }
        }
    }
}

#[test]
fn continuity_includes_time_with_no_callback() {
    let start = Instant::now();
    let probe = AudioProbe {
        players: DEFAULT_PLAYERS,
        active_talkers: DEFAULT_PLAYERS,
        ..Default::default()
    };
    probe.start.set(start).unwrap();
    let mut path = MeasuredPath::default();
    let tone = tone_block(500.);
    path.observe(&tone, 500., start, &probe, 0.16);
    path.observe(
        &[0; 480],
        500.,
        start + Duration::from_millis(10),
        &probe,
        0.16,
    );
    path.observe(&tone, 500., start + Duration::from_millis(70), &probe, 0.16);
    assert_eq!(path.longest_gap, 480);
    assert_eq!(path.longest_pcm_pause, Duration::from_millis(50));
    assert_eq!(path.longest_unrecognized_elapsed, Duration::from_millis(60));
    path.end_window(start, start + Duration::from_millis(150));
    assert_eq!(path.longest_unrecognized_elapsed, Duration::from_millis(80));
}

#[test]
fn only_a_real_callback_gap_spanning_the_injected_pause_counts() {
    let start = Instant::now();
    let time = |ms| start + Duration::from_millis(ms);
    let probe = AudioProbe {
        players: DEFAULT_PLAYERS,
        active_talkers: DEFAULT_PLAYERS,
        ..Default::default()
    };
    probe.start.set(start).unwrap();
    probe.playout_pause.set((time(100), time(160))).unwrap();

    for (callbacks, expected) in [
        (
            &[0, 80, 90, 165, 175, 265][..],
            Some(Duration::from_millis(65)),
        ),
        (&[0, 80, 90, 120, 150, 165, 175, 265][..], None),
        (&[165, 175, 265][..], None),
    ] {
        let mut path = MeasuredPath {
            receiver: 1,
            ..Default::default()
        };
        for &at in callbacks {
            path.observe(&[0; 480], 500., time(at), &probe, 0.16);
        }
        assert!(path.longest_pcm_pause >= Duration::from_millis(80));
        assert_eq!(path.injected_playout_pause, expected);
    }
}

async fn measure_track(
    track: &RemoteAudioTrack,
    base: f64,
    sender: usize,
    receiver: usize,
    probe: &AudioProbe,
) -> Result<MeasuredPath> {
    let mut stream = remote_pcm_stream(track);
    let mut path = MeasuredPath {
        sender,
        receiver,
        ..Default::default()
    };
    while let Ok(frame) = timeout_at(probe.deadline(), stream.next()).await {
        let at = Instant::now();
        let frame = frame.ok_or("decoded stream ended while measuring latency")?;
        if frame.sample_rate != 48_000 || frame.num_channels != 1 {
            return Err("unexpected format in decoded audio stream".into());
        }
        path.observe(&frame.data, base, at, probe, 0.60);
    }
    path.end_window(probe.schedule(), probe.deadline());
    Ok(path)
}

async fn measure_playout(
    mut playback: ScenarioPlayback,
    receiver: usize,
    probe: Arc<AudioProbe>,
    senders: Vec<(usize, f64)>,
) -> Result<Vec<MeasuredPath>> {
    tokio::task::spawn_blocking(move || {
        let mut paths: Vec<_> = senders
            .into_iter()
            .map(|(sender, frequency)| {
                (
                    MeasuredPath {
                        sender,
                        receiver,
                        ..Default::default()
                    },
                    frequency,
                )
            })
            .collect();
        let period = Duration::from_millis(10);
        let deadline = probe.deadline();
        let mut pause_at = (probe.pause_playout && receiver == 1).then(|| {
            let offset_ms = 8 * probe.marker_slot_ms() + probe.marker_slot_ms() / 2;
            probe.schedule() + Duration::from_millis(offset_ms)
        });
        // Match the device path: drain from the moment the sink attaches, including
        // warm-up. Waiting for the measurement window would create a PCM backlog.
        let mut next = Instant::now();
        let mut output = [0; 480];
        let timeline = rtp_trace::timeline_requested();
        let mut sample_at = next + TIMELINE_INTERVAL;
        let mut missed_periods = 0;
        let mut max_lateness_us = 0;
        let mut callbacks = 0;
        let start = probe.schedule();
        while next < deadline {
            thread::sleep(next.saturating_duration_since(Instant::now()));
            if pause_at.is_some_and(|at| next >= at) {
                pause_at = None;
                let before = Instant::now();
                thread::sleep(INJECTED_PAUSE);
                let resumed = Instant::now();
                probe.playout_pause.set((before, resumed)).unwrap();
                rtp_trace::phase_at("playout-pause-start", receiver, before.into_std());
                rtp_trace::phase_at("playout-pause-resume", receiver, resumed.into_std());
                println!(
                    "guest 1 injected playout pause: requested=60 ms actual={:.1} ms",
                    (resumed - before).as_secs_f64() * 1000.
                );
            }
            let callback = Instant::now();
            if callback >= deadline || probe.stop.load(Ordering::Relaxed) {
                break;
            }
            if callback >= start {
                callbacks += 1;
            }
            playback.render(&mut output);
            let at = Instant::now();
            for (path, base) in &mut paths {
                path.observe(&output, *base, at, &probe, 0.16);
            }
            let late = callback.saturating_duration_since(next);
            let intervals = (late.as_millis() / period.as_millis()) as u32;
            next += period * (intervals + 1);
            if timeline {
                missed_periods += u64::from(intervals);
                max_lateness_us = max_lateness_us.max(late.as_micros() as u64);
                if at >= sample_at {
                    rtp_trace::playout(
                        receiver,
                        at.into_std(),
                        missed_periods,
                        max_lateness_us,
                        playback.sample(),
                    );
                    sample_at = at + TIMELINE_INTERVAL;
                    missed_periods = 0;
                    max_lateness_us = 0;
                }
            }
        }
        probe.playout_frames[receiver].store(callbacks, Ordering::Relaxed);
        if timeline {
            rtp_trace::playout(
                receiver,
                Instant::now().into_std(),
                missed_periods,
                max_lateness_us,
                playback.sample(),
            );
        }
        for (path, _) in &mut paths {
            path.end_window(probe.schedule(), deadline);
        }
        paths.into_iter().map(|(path, _)| path).collect()
    })
    .await
    .map_err(err)
}

fn latency_ms(sorted: &[Duration], percentile: usize) -> f64 {
    let rank = (sorted.len() * percentile).div_ceil(100);
    sorted
        .get(rank.saturating_sub(1))
        .map_or(f64::NAN, |value| value.as_secs_f64() * 1000.)
}

fn report_probe(endpoint: &str, paths: &[MeasuredPath], probe: &AudioProbe) -> Result<()> {
    let expected = probe.observation_ms() as usize * 48;
    let minimum_delivered = expected * 95 / 100;
    let directions = probe.players * (probe.players - 1);
    let planned = directions * MARKER_COUNT;
    let mut timely = 0;
    let mut late = 0;
    let mut failures = Vec::new();
    let mut all = Vec::new();
    for path in paths {
        let mut marks: Vec<_> = path.marks.iter().copied().flatten().collect();
        marks.sort_unstable();
        let on_time =
            marks.partition_point(|&delay| delay <= Duration::from_millis(MARKER_BUDGET_MS));
        timely += on_time;
        late += marks.len() - on_time;
        // Ten markers per path make individual P95 equal to the maximum.
        // Allow one outlier per direction, but require 95% of all planned marks.
        let direction = || format!("{} -> {}", path.sender + 1, path.receiver + 1);
        if on_time < MARKER_COUNT - 1 {
            failures.push(format!(
                "{} only {on_time}/{MARKER_COUNT} timely",
                direction()
            ));
        }
        if path.delivered < minimum_delivered {
            failures.push(format!(
                "{} insufficient PCM ({}/{expected})",
                direction(),
                path.delivered
            ));
        }
        if probe.all_speaking() && path.unrecognized > path.delivered / 20 {
            failures.push(format!(
                "{} unrecognized tone ({}/{})",
                direction(),
                path.unrecognized,
                path.delivered
            ));
        }
        println!(
            "{endpoint} {} -> {}: timely={on_time}/{MARKER_COUNT}, late (>{MARKER_BUDGET_MS} ms)={}, missing={}",
            path.sender + 1,
            path.receiver + 1,
            marks.len() - on_time,
            MARKER_COUNT - marks.len(),
        );
        marks.retain(|&delay| delay < LEGACY_MARKER_WINDOW);
        println!(
            "{endpoint} {} -> {}: {}/{} marks, p50={:.1} ms p95={:.1} ms, {} unrecognized samples, {} delivered (nominal {}), longest unrecognized run={:.1} ms, longest low-level run={:.1} ms",
            path.sender + 1,
            path.receiver + 1,
            marks.len(),
            path.marks.len(),
            latency_ms(&marks, 50),
            latency_ms(&marks, 95),
            path.unrecognized,
            path.delivered,
            expected,
            path.longest_gap as f64 / 48.,
            path.longest_quiet as f64 / 48.,
        );
        println!(
            "{endpoint} {} -> {}: p99={:.1} ms, longest PCM arrival pause={:.1} ms{}",
            path.sender + 1,
            path.receiver + 1,
            latency_ms(&marks, 99),
            path.longest_pcm_pause.as_secs_f64() * 1000.,
            if probe.all_speaking() {
                format!(
                    ", longest elapsed tone interruption={:.1} ms",
                    path.longest_unrecognized_elapsed.as_secs_f64() * 1000.
                )
            } else {
                String::new()
            },
        );
        all.extend(marks);
    }
    all.sort_unstable();
    println!(
        "{endpoint} total: {}/{} marks across {} paths, p50={:.1} ms p95={:.1} ms p99={:.1} ms max={:.1} ms",
        all.len(),
        planned,
        paths.len(),
        latency_ms(&all, 50),
        latency_ms(&all, 95),
        latency_ms(&all, 99),
        latency_ms(&all, 100),
    );
    let missing = planned.saturating_sub(timely + late);
    println!(
        "{endpoint} quality: timely={timely}/{planned}, late={late}, missing={missing} (legacy percentiles and CSV only include delays <1 s)"
    );
    if paths.len() != directions {
        failures.push(format!("{} of {directions} directions", paths.len()));
    }
    if timely * 100 < planned * 95 {
        failures.push("under 95% timely".into());
    }
    if !failures.is_empty() {
        return Err(format!(
            "{endpoint} failed PCM quality: timely={timely}/{planned}, late={late}, missing={missing}; {}",
            failures.join(", ")
        ));
    }
    Ok(())
}

#[test]
fn probe_rejects_disturbed_feeds_and_late_directions_independently() {
    let probe = AudioProbe {
        players: 5,
        active_talkers: 1,
        long_run: true,
        ..Default::default()
    };
    let mut paths = Vec::new();
    for (sender, frames) in [3093, 3089, 3090, 3091, 3232].into_iter().enumerate() {
        probe.input_frames[sender].store(frames, Ordering::Relaxed);
        for receiver in 0..5 {
            if sender != receiver {
                let mut path = MeasuredPath {
                    sender,
                    receiver,
                    delivered: 3240 * 480,
                    marks: [Some(Duration::from_millis(100)); MARKER_COUNT],
                    ..Default::default()
                };
                if sender == 3 && receiver < 2 {
                    path.marks[0] = None;
                }
                path.marks[1] = Some(Duration::from_micros(820_600));
                paths.push(path);
            }
        }
    }
    for (frames, missed) in probe.playout_frames.iter().zip([153, 152, 10, 5, 147]) {
        frames.store(3240 - missed, Ordering::Relaxed);
    }
    let error = probe.check_timing().unwrap_err();
    assert!(error.contains("input") && error.contains("playout"));
    for frames in &probe.input_frames {
        frames.store(3240, Ordering::Relaxed);
    }
    assert!(probe.check_timing().unwrap_err().contains("playout"));
    for frames in &probe.playout_frames {
        frames.store(3240, Ordering::Relaxed);
    }
    probe.check_timing().unwrap();
    let error = report_probe("mixed callback", &paths, &probe).unwrap_err();
    assert!(error.contains("late=20, missing=2"));
    for path in &mut paths {
        path.marks[1] = Some(Duration::from_millis(100));
    }
    report_probe("mixed callback", &paths, &probe).unwrap();
    paths[0].marks[1..3].fill(Some(Duration::from_millis(820)));
    assert!(report_probe("mixed callback", &paths, &probe).is_err());
    for (index, path) in paths.iter_mut().enumerate() {
        path.marks = [Some(Duration::from_millis(400)); MARKER_COUNT];
        if index < 10 {
            path.marks[0] = None;
        }
    }
    report_probe("mixed callback", &paths, &probe).unwrap();
    paths[10].marks[0] = Some(Duration::from_millis(401));
    assert!(report_probe("mixed callback", &paths, &probe).is_err());

    // A tone can disappear between markers even when every marker is on time.
    for path in &mut paths {
        path.marks = [Some(Duration::from_millis(80)); MARKER_COUNT];
    }
    let all_speaking = AudioProbe {
        active_talkers: 5,
        ..probe
    };
    paths[0].unrecognized = paths[0].delivered / 10;
    let failure = report_probe("mixed callback", &paths, &all_speaking).unwrap_err();
    assert!(failure.contains("1 -> 2 unrecognized tone"));
}

#[test]
fn probe_distinguishes_late_markers_from_unheard_ones() {
    let probe = AudioProbe {
        players: DEFAULT_PLAYERS,
        active_talkers: DEFAULT_PLAYERS,
        ..Default::default()
    };
    let start = probe.schedule();
    probe.sent[0][0].set(start).unwrap();
    probe.sent[0][1]
        .set(start + Duration::from_millis(640))
        .unwrap();
    let mut path = MeasuredPath::default();
    let late = Duration::from_millis(1200);
    for block in 0..8 {
        path.observe(
            &tone_block(marker_frequency(0, 0)),
            500.,
            start + late + Duration::from_millis(block * 10),
            &probe,
            0.16,
        );
    }
    assert_eq!(path.marks[0], Some(late));
    assert_eq!(path.unrecognized, 0);
    path.observe(
        &tone_block(marker_frequency(0, 1)),
        500.,
        probe.deadline(),
        &probe,
        0.16,
    );
    assert_eq!(path.marks[1], None);
}

#[test]
fn probe_recovery_rejects_old_tone_after_resume() {
    let start = Instant::now();
    let time = |ms| start + Duration::from_millis(ms);
    let probe = AudioProbe::default();
    probe.sent[0][0].set(time(80)).unwrap();
    probe.sent[0][1].set(time(640)).unwrap();
    probe.sent[0][2].set(time(1280)).unwrap();
    let mut path = MeasuredPath {
        recognition_times: vec![time(90), time(170)],
        ..Default::default()
    };
    path.marks[0] = Some(Duration::from_millis(90));
    let window = (time(100), time(160));
    let report = |path: &MeasuredPath| report_recovery("pause", "decoded", window, &probe, [path]);
    assert!(report(&path).is_err());
    // A later successful rotation must not hide a missed or late first marker.
    path.marks[2] = Some(Duration::from_millis(100));
    assert!(report(&path).is_err());
    path.marks[1] = Some(Duration::from_millis(820));
    assert!(report(&path).is_err());
    path.marks[1] = Some(Duration::from_millis(100));
    path.recognition_times.push(time(740));
    report(&path).unwrap();
}

async fn hear_tone(
    events: &mut UnboundedReceiver<RoomEvent>,
    sender_id: &str,
    hz: f64,
) -> Result<()> {
    let track = loop {
        match events.recv().await.ok_or("subscriber event stream ended")? {
            RoomEvent::TrackSubscribed {
                track: RemoteTrack::Audio(track),
                participant,
                ..
            } if participant.identity().to_string() == sender_id => break track,
            RoomEvent::Disconnected { reason } => {
                return Err(format!("subscriber disconnected: {reason:?}"))
            }
            _ => {}
        }
    };
    verify_tone(&track, hz).await.map(|_| ())
}

async fn verify_tone(track: &RemoteAudioTrack, hz: f64) -> Result<Instant> {
    let mut stream = remote_pcm_stream(track);
    let mut verified_samples = 0;
    let mut onset = None;
    while verified_samples < 4800 {
        let frame = stream.next().await.ok_or("decoded stream ended early")?;
        if frame.sample_rate == 48_000 && frame.num_channels == 1 && contains_tone(&frame.data, hz)
        {
            onset.get_or_insert_with(Instant::now);
            verified_samples += frame.samples_per_channel;
        }
    }
    onset.ok_or("track completed warmup without a recognized sample".into())
}

async fn exercise(
    host: &Host,
    guest: &GuestEndpoint,
    guest_profile: &Profile,
    key: &str,
) -> Result<()> {
    let (mut host_ws, host_snapshot) = login(host.gateway, key, &host.credential, None).await?;
    let room = host_snapshot["roomId"].as_str().ok_or("no room id")?;
    let host_id = host_snapshot["selfId"].as_str().ok_or("no host id")?;
    let guest_identity = guest_profile.player_credential(&host.overlay.id());
    let host_url = format!("ws://127.0.0.1:{}", host.gateway);
    let guest_url = format!("ws://127.0.0.1:{}", guest.gateway);
    // Keep the host in the room while the guest returns over the same iroh tunnel.
    // A different guest tone on return rules out decoded audio from the previous call.
    for (attempt, guest_hz) in [("initial join", 1700.), ("same-room rejoin", 2300.)] {
        let (mut guest_ws, guest_snapshot) =
            login(guest.gateway, key, &guest_identity, Some(guest.media)).await?;
        let guest_id = guest_snapshot["selfId"].as_str().ok_or("no guest id")?;
        if guest_snapshot["roomId"] != room
            || guest_snapshot["members"].as_array().map(Vec::len) != Some(2)
        {
            return Err(format!("{attempt}: guest did not enter the host's room"));
        }
        let (host_ticket, guest_ticket) =
            tokio::try_join!(ticket(&mut host_ws, room), ticket(&mut guest_ws, room))?;
        let chat = format!("chat before voice: {attempt}");
        send(
            &mut guest_ws,
            json!({"type":"chat","roomId":room,"text":chat,"requestId":1}),
        )
        .await?;
        let (_, guest_reply) = tokio::try_join!(
            event(&mut host_ws, |v| v["messages"].as_array().is_some_and(
                |messages| messages
                    .iter()
                    .any(|message| message["text"] == chat && message["authorId"] == guest_id)
            )),
            event(&mut guest_ws, |v| v["requestId"] == 1),
        )?;
        if !guest_reply["error"].is_null() {
            return Err(format!("{attempt}: guest chat was not acknowledged"));
        }
        let (publisher, mut host_events, host_mic) = join_microphone(&host_url, &host_ticket)
            .await
            .map_err(|e| format!("host {attempt} LiveKit join: {e}"))?;
        let call = async {
            let (receiver, mut guest_events, guest_mic) =
                join_microphone(&guest_url, &guest_ticket)
                    .await
                    .map_err(|e| format!("guest {attempt} through iroh: {e}"))?;
            let listen = async {
                tokio::try_join!(
                    hear_tone(&mut guest_events, host_id, 1000.),
                    hear_tone(&mut host_events, guest_id, guest_hz),
                )?;
                verify_guest_media(&receiver, guest).await
            };
            let result = tokio::select! {
                _ = keep_alive(&mut guest_ws) => Err("guest room socket disconnected".into()),
                _ = keep_alive(&mut host_ws) => Err("host room socket disconnected".into()),
                r = feed_tone(&guest_mic, guest_hz) => r,
                r = feed_tone(&host_mic, 1000.) => r,
                r = listen => r,
            };
            let _ = receiver.close().await;
            result
        };
        let result = timeout(Duration::from_secs(42), call)
            .await
            .unwrap_or_else(|_| {
                Err("timed out waiting for LiveKit/decoded tone/selected ICE path".into())
            });
        let _ = publisher.close().await;
        result.map_err(|e| format!("{attempt}: {e}"))?;
        guest_ws.close(None).await.map_err(err)?;
        event(&mut host_ws, |v| {
            v["type"] == "voice" && v["roomId"] == room && v["token"].is_null()
        })
        .await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "starts real packaged LiveKit, native WebRTC and iroh endpoints"]
async fn two_clients_deliver_pcm_through_iroh() -> Result<()> {
    tunnel::with_requested_relay(two_clients()).await
}

async fn two_clients() -> Result<()> {
    let storage = tempfile::tempdir().map_err(err)?;
    let host_profile = Profile::load(storage.path().join("host"))?;
    let guest_profile = Profile::load(storage.path().join("guest"))?;
    let binary = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/livekit-server.exe");
    let host = Host::start(
        &HostIdentity::from(&host_profile),
        &binary,
        host_profile.settings.nickname.clone(),
        crate::diagnostics::Diagnostics::default(),
    )
    .await?;
    let scenario = async {
        let invite = Ticket::parse(
            &host
                .overlay
                .share_invite(host_profile.invite_key.clone())
                .await?,
        )?;
        let diagnostics =
            crate::diagnostics::Diagnostics::default().room(crate::diagnostics::Role::Guest);
        let guest = GuestEndpoint::start(&invite, &diagnostics).await?;
        let result = exercise(&host, &guest, &guest_profile, &invite.key).await.and_then(|()| {
            let route = guest.selected_transport().ok_or("iroh has no selected path")?;
            if tunnel::expect_relay() && route != "relay" {
                return Err(format!("expected relay; iroh selected {route}"));
            }
            println!("verified chat and two-way PCM on first join and same-room rejoin through selected iroh {route} path");
            Ok(())
        });
        guest.close().await;
        result
    };
    let result = timeout(Duration::from_secs(100), scenario)
        .await
        .map_err(|_| "iroh scenario timed out".to_string());
    host.close().await;
    result?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "starts real packaged LiveKit, native WebRTC and iroh endpoints"]
async fn four_players_exchange_pcm_and_chat_through_iroh() -> Result<()> {
    let experiment = async {
        let run = tunnel::with_requested_relay(multi_player_call());
        if let Ok(value) = std::env::var("DUIPIN_TEST_DATAGRAM_SEND_BUFFER_BYTES") {
            let bytes = value
                .parse::<usize>()
                .ok()
                .filter(|&bytes| bytes >= 2048)
                .ok_or("DUIPIN_TEST_DATAGRAM_SEND_BUFFER_BYTES must be at least 2048")?;
            println!("test DATAGRAM send buffer: {bytes} bytes");
            crate::network::TEST_DATAGRAM_SEND_BUFFER_BYTES
                .scope(bytes, run)
                .await
        } else {
            run.await
        }
    };
    if std::env::var_os("DUIPIN_TEST_TRANSPORT_DIAGNOSTICS_DIR").is_some()
        || tunnel::guest_uplink_stall_requested()
    {
        crate::network::TEST_TRANSPORT_SAMPLE_INTERVAL
            .scope(Duration::from_millis(50), experiment)
            .await
    } else {
        experiment.await
    }
}

async fn multi_player_call() -> Result<()> {
    let guest_stall = tunnel::guest_uplink_stall_requested();
    let players = if guest_stall {
        2
    } else if std::env::var("DUIPIN_TEST_FIVE_PLAYERS").as_deref() == Ok("1") {
        MAX_PLAYERS
    } else {
        DEFAULT_PLAYERS
    };
    let mixed_routes = std::env::var("DUIPIN_TEST_MIXED_RELAY").as_deref() == Ok("1");
    if guest_stall && mixed_routes {
        return Err("guest uplink stall requires a relayed guest".into());
    }
    if mixed_routes && tunnel::host_relay_outgoing_bytes().is_none() {
        return Err("mixed routes require the loopback host relay observer".into());
    }
    let trace = rtp_trace::TraceFile::start(
        tunnel::limited_relay_requested() || tunnel::host_relay_outgoing_bytes().is_some(),
    )?;
    let export_diagnostics = std::env::var_os("DUIPIN_TEST_TRANSPORT_DIAGNOSTICS_DIR");
    let inject_host_receive =
        std::env::var("DUIPIN_TEST_HOST_UDP_RECEIVE_FAULT").as_deref() == Ok("1");
    let storage = tempfile::tempdir().map_err(err)?;
    let host_profile = Profile::load(storage.path().join("host"))?;
    let host_identity = HostIdentity::from(&host_profile);
    let binary = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/livekit-server.exe");
    let diagnostics_start = Instant::now();
    let diagnostics = crate::diagnostics::Diagnostics::default();
    let start_host = crate::network::TEST_RELAY_WITH_IP.scope(
        mixed_routes,
        Host::start(
            &host_identity,
            &binary,
            host_profile.settings.nickname.clone(),
            diagnostics.clone(),
        ),
    );
    let (host, injection) = if inject_host_receive {
        let (fault, injection) = crate::network::TestHostReceiveFault::for_srtp();
        (
            crate::network::TEST_HOST_RECEIVE_FAULT
                .scope(Some(fault), start_host)
                .await?,
            Some(injection),
        )
    } else {
        (start_host.await?, None)
    };
    let mut guests = Vec::new();
    let scenario = async {
        // A mixed-room invite needs the relay even when the host can already be dialed by IP.
        if mixed_routes {
            host.overlay.wait_for_relay().await?;
        }
        let invite = Ticket::parse(&host.overlay.share_invite(host_profile.invite_key).await?)?;
        if mixed_routes {
            let carries_local_relay = crate::network::TEST_RELAY.with(|relays| {
                invite
                    .address
                    .relay_urls()
                    .any(|url| relays.get(url).is_some())
            });
            if !carries_local_relay || invite.address.ip_addrs().next().is_none() {
                return Err(
                    "mixed-route fixture needs a host invite with both IP and local relay".into(),
                );
            }
        }
        for index in 0..players - 1 {
            let diagnostics = if export_diagnostics.is_some() || guest_stall {
                diagnostics.clone()
            } else {
                crate::diagnostics::Diagnostics::default()
            };
            let room = diagnostics.room(crate::diagnostics::Role::Guest);
            let with_ip = mixed_routes && index % 2 == 0;
            // Keep iroh's bind and dial state out of the nested relay fixture's test stack.
            guests.push(
                crate::network::TEST_RELAY_WITH_IP
                    .scope(with_ip, Box::pin(GuestEndpoint::start(&invite, &room)))
                    .await?,
            );
        }
        exercise_players(
            &host,
            &guests,
            &invite.key,
            storage.path(),
            injection,
            mixed_routes,
        )
        .await
    };
    let result = timeout(Duration::from_secs(100), scenario)
        .await
        .map_err(|_| format!("{players}-player iroh scenario timed out"));
    tunnel::begin_teardown();
    join_all(guests.into_iter().map(GuestEndpoint::close)).await;
    host.close().await;
    trace.write()?;
    if export_diagnostics.is_some() || inject_host_receive || guest_stall {
        let directory = export_diagnostics
            .as_deref()
            .map_or(storage.path(), Path::new);
        std::fs::create_dir_all(directory).map_err(err)?;
        let report = diagnostics.export(directory).map_err(err)?;
        if guest_stall {
            if let Some(window) = tunnel::stall_window() {
                let data =
                    serde_json::from_slice(&std::fs::read(&report).map_err(err)?).map_err(err)?;
                verify_stall_diagnostics(&data, diagnostics_start, window)?;
            }
        }
        if inject_host_receive && matches!(&result, Ok(Ok(()))) {
            let report: Value =
                serde_json::from_slice(&std::fs::read(report).map_err(err)?).map_err(err)?;
            let sample = report["events"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|event| &event["data"])
                .find(|sample| {
                    sample["transport_event"] == "sample"
                        && sample["phase"] == "periodic"
                        && sample["role"] == "host"
                        && sample["host_udp_receive_errors"] == 1
                        && sample["host_udp_receive_recoveries"] == 1
                })
                .ok_or("no live host transport sample with one UDP receive error and recovery")?;
            println!(
                "host transport sample on link {}: 1 UDP receive error, 1 recovery",
                sample["link_id"]
            );
        }
    }
    result?
}

fn verify_stall_diagnostics(
    report: &Value,
    origin: Instant,
    (start, resume): FaultWindow,
) -> Result<()> {
    let events = report["events"]
        .as_array()
        .ok_or("missing diagnostics events")?;
    let queued = events
        .iter()
        .map(|event| &event["data"])
        .filter(|data| data["role"] == "guest")
        .filter_map(|data| data["quic_datagram_send_buffer_queued_payload_bytes"].as_u64())
        .max()
        .ok_or("missing guest QUIC queue samples")?;
    println!("guest peak queued DATAGRAM payload: {queued} bytes");
    if resume - start <= Duration::from_secs(5) {
        return Ok(());
    }
    let start_ms = (start - origin).as_millis() as u64;
    let resume_ms = (resume - origin).as_millis() as u64;
    let mut host = events.iter().filter_map(|event| {
        let data = &event["data"];
        (data["role"] == "host" && data["phase"] == "periodic")
            .then_some((event["elapsed_ms"].as_u64()?, data))
    });
    let (detected, stalled) = host
        .find(|(at, sample)| {
            (start_ms..resume_ms).contains(at) && sample["quic_receive_stalled"] == true
        })
        .ok_or("host did not flag the guest uplink stall")?;
    let idle = stalled["quic_receive_idle_ms"]
        .as_u64()
        .ok_or("missing QUIC receive idle time")?;
    let bytes = stalled["quic_udp_payload_bytes_received"]
        .as_u64()
        .ok_or("missing QUIC received bytes")?;
    let (cleared, _) = host
        .find(|(at, sample)| {
            *at >= resume_ms
                && sample["link_id"] == stalled["link_id"]
                && sample["quic_udp_payload_bytes_received"]
                    .as_u64()
                    .is_some_and(|total| total > bytes)
                && sample["quic_receive_stalled"] == false
                && sample["quic_receive_idle_ms"] == 0
        })
        .ok_or("host did not clear the QUIC stall after traffic resumed")?;
    println!(
        "host QUIC stall detected after {} ms (idle {idle} ms), cleared {} ms after resume",
        detected - start_ms,
        cleared - resume_ms
    );
    Ok(())
}

async fn exercise_players(
    host: &Host,
    guests: &[GuestEndpoint],
    key: &str,
    storage: &Path,
    injection: Option<crate::network::HostReceiveInjection>,
    mixed_routes: bool,
) -> Result<()> {
    let (host_ws, snapshot) = login(host.gateway, key, &host.credential, None).await?;
    rtp_trace::phase("room-admitted", 0);
    let room_id = snapshot["roomId"].as_str().ok_or("no room id")?;
    let host_id = snapshot["selfId"].as_str().ok_or("no host id")?;
    let mut lobbies = vec![(host_ws, host.gateway)];
    let mut tones = vec![(host_id.to_string(), 500.)];
    for (index, guest) in guests.iter().enumerate() {
        let frequency = 500. + 300. * (index + 1) as f64;
        let profile = Profile::load(storage.join(format!("guest-{index}")))?;
        let credential = profile.player_credential(&host.overlay.id());
        let (ws, snapshot) = login(guest.gateway, key, &credential, Some(guest.media)).await?;
        rtp_trace::phase("room-admitted", index + 1);
        let guest_id = snapshot["selfId"].as_str().ok_or("no guest id")?;
        if snapshot["roomId"] != room_id
            || snapshot["members"].as_array().map(Vec::len) != Some(index + 2)
        {
            return Err(format!("guest {guest_id} did not enter the host's room"));
        }
        lobbies.push((ws, guest.gateway));
        tones.push((guest_id.to_string(), frequency));
    }
    let players = tones.len();
    let active_talkers = match std::env::var("DUIPIN_TEST_ACTIVE_TALKERS") {
        Ok(value) => value
            .parse::<usize>()
            .ok()
            .filter(|value| (1..=players).contains(value))
            .ok_or_else(|| format!("DUIPIN_TEST_ACTIVE_TALKERS must be in 1..={players}"))?,
        Err(_) => players,
    };
    let pause_playout = std::env::var("DUIPIN_TEST_PLAYOUT_PAUSE").as_deref() == Ok("1");
    let pause_sender = std::env::var("DUIPIN_TEST_SENDER_PAUSE").as_deref() == Ok("1");
    let relay_stall = tunnel::host_relay_stall_requested();
    let narrow_audio = std::env::var("DUIPIN_TEST_NARROW_AUDIO").as_deref() == Ok("1");
    let bitrate = std::env::var("DUIPIN_TEST_AUDIO_KBPS").ok();
    let red = std::env::var("DUIPIN_TEST_AUDIO_RED").ok();
    let encoder = TestEncoder::parse(bitrate.as_deref(), red.as_deref(), narrow_audio)?;
    let override_encoder = narrow_audio || bitrate.is_some() || red.is_some();
    let sfu_audio_loss = std::env::var("DUIPIN_TEST_SFU_AUDIO_LOSS").as_deref() == Ok("1");
    if (override_encoder || sfu_audio_loss)
        && (players != MAX_PLAYERS
            || mixed_routes
            || !tunnel::local_relay_requested()
            || active_talkers != players)
    {
        return Err(
            "codec and loss comparison requires five active players on the local relay".into(),
        );
    }
    println!(
        "test voice encoder: {} kb/s Opus, {}",
        encoder.kbps,
        if encoder.red { "RED" } else { "no RED" }
    );
    let inject_fault = injection.is_some() || relay_stall || pause_playout || pause_sender;
    if inject_fault && active_talkers != players {
        return Err("fault drills require continuous tones from all players".into());
    }
    let stagger_rtc = std::env::var("DUIPIN_TEST_STAGGER_RTC").as_deref() == Ok("1");
    let mut calls = join_all(lobbies.iter_mut().zip(&tones).enumerate().map(
        |(player, ((ws, gateway), (id, _)))| async move {
            let token = ticket(ws, room_id).await?;
            if stagger_rtc {
                // Change the RTC setup overlap while keeping the UDP tunnel,
                // synthetic feeds and marker schedule identical.
                tokio::time::sleep(Duration::from_millis(350 * player as u64)).await;
            }
            let url = format!("ws://127.0.0.1:{gateway}");
            rtp_trace::phase("rtc-start", player);
            let result = timeout(Duration::from_secs(25), async {
                let join = join_microphone(&url, &token);
                if override_encoder {
                    TEST_ENCODER.scope(encoder, join).await
                } else {
                    join.await
                }
            })
            .await
            .map_err(|_| format!("{id} timed out joining LiveKit"))?
            .map_err(|e| format!("{id} LiveKit join: {e}"))?;
            rtp_trace::phase("rtc-ready", player);
            Ok::<_, String>(result)
        },
    ))
    .await;
    let messages: Vec<_> = tones
        .iter()
        .enumerate()
        .map(|(index, (id, _))| (id.as_str(), format!("player {} in voice", index + 1)))
        .collect();
    let probe = Arc::new(AudioProbe {
        warmup_start: (active_talkers != players).then(Instant::now),
        players,
        active_talkers,
        long_run: inject_fault
            || active_talkers != players
            || std::env::var("DUIPIN_TEST_LONG_VOICE_PROBE").as_deref() == Ok("1"),
        pause_playout,
        pause_sender,
        inject_fault,
        ..Default::default()
    });
    let mut feeds = JoinSet::new();
    let exercise = async {
        let tones = &tones;
        let probe = &probe;
        let chat_start = Barrier::new(tones.len() + 2);
        let chat_start = &chat_start;
        let mut listeners = Vec::new();
        for (index, (call, (id, frequency))) in calls.iter_mut().zip(tones).enumerate() {
            let (room, events, source) = call.as_mut().map_err(|e| e.clone())?;
            let guest = index.checked_sub(1).map(|index| &guests[index]);
            let feed_source = source.clone();
            let feed_probe_state = probe.clone();
            let frequency = *frequency;
            // Give each synthetic source its own clock so the test models device callbacks.
            let runtime = tokio::runtime::Handle::current();
            feeds.spawn_blocking(move || {
                runtime.block_on(feed_probe(
                    &feed_source,
                    frequency,
                    index,
                    &feed_probe_state,
                ))
            });
            listeners.push(async move {
                let paths = hear_other_players(events, id, tones, chat_start, index, probe).await?;
                if let Some(guest) = guest {
                    verify_guest_media(room, guest).await?;
                }
                Ok::<_, String>(paths)
            });
        }
        let chat = async {
            verify_iroh_routes(guests, mixed_routes).await?;
            chat_start.wait().await;
            let start = probe.schedule();
            let end = start + Duration::from_millis(probe.marker_window_ms());
            rtp_trace::phase_at("probe-start", 0, start.into_std());
            rtp_trace::phase_at("probe-end", 0, end.into_std());
            if sfu_audio_loss {
                let starts_at = start + Duration::from_millis(12 * probe.marker_slot_ms());
                // Audio-only tracks use LiveKit's registered Opus (111) and RED (63) types.
                let payload_type = if encoder.red { 63 } else { 111 };
                SFU_AUDIO_LOSS
                    .set(Mutex::new(SfuAudioLoss {
                        starts_at,
                        payload_type,
                        dropped: HashMap::new(),
                    }))
                    .map_err(|_| "SFU audio loss fixture initialized twice")?;
                rtp_trace::phase_at("sfu-audio-loss-start", 0, starts_at.into_std());
            }
            println!(
                "measuring {active_talkers} of {players} active PCM senders for {} ms (staggered RTC start: {stagger_rtc})",
                probe.observation_ms()
            );
            let injected_at = if let Some(sender) = injection {
                // Start after the first markers have played on all paths.
                let inject_at = probe.schedule() + Duration::from_millis(2_880);
                tokio::time::sleep_until(inject_at).await;
                let (ack, observed) = tokio::sync::oneshot::channel();
                sender.send(ack).await.map_err(err)?;
                let (at, port) = timeout_at(inject_at + Duration::from_millis(200), observed)
                    .await
                    .map_err(|_| "host UDP receive fault missed the marker gap")?
                    .map_err(err)?;
                println!(
                    "injected host UDP receive error on live SFU flow at +{:.1} ms, local port {port}",
                    (at - probe.schedule()).as_secs_f64() * 1000.
                );
                Some(at)
            } else {
                None
            };
            let relay_window = if relay_stall {
                // In the two-player drill the next reverse marker starts 360 ms
                // into the hold, before withheld ACKs can exhaust the send window.
                let offset_ms = if tunnel::guest_uplink_stall_requested() {
                    2_200
                } else {
                    2_880
                };
                tokio::time::sleep_until(probe.schedule() + Duration::from_millis(offset_ms)).await;
                let report = tunnel::stall_host_relay()
                    .await?
                    .ok_or("host relay stall fixture was not started")?;
                println!(
                    "host relay forwarding held for {:.1} ms, proxy held {} of {} bytes",
                    (report.resumed_at - report.started_at).as_secs_f64() * 1000.,
                    report.held_bytes,
                    report.buffer_limit
                );
                rtp_trace::phase_at("relay-stall-start", 0, report.started_at.into_std());
                rtp_trace::phase_at("relay-stall-resume", 0, report.resumed_at.into_std());
                Some((report.started_at, report.resumed_at))
            } else {
                None
            };
            let exchanges = lobbies
                .iter_mut()
                .zip(&messages)
                .map(|((ws, _), (id, text))| chat_in_call(ws, room_id, id, text, &messages));
            let contention = async {
                if std::env::var("DUIPIN_TEST_CPU_CONTENTION").as_deref() == Ok("1") {
                    let _workers = CpuContention::start();
                    tokio::time::sleep_until(probe.deadline()).await;
                }
                Ok(())
            };
            tokio::try_join!(try_join_all(exchanges), contention)?;
            Ok::<_, String>((injected_at, relay_window))
        };
        let relay_uplink = async {
            chat_start.wait().await;
            observe_relay_uplink(probe).await
        };
        let verification = async {
            let (directions, (injected_at, relay_window), ()) =
                tokio::try_join!(try_join_all(listeners), chat, relay_uplink)?;
            let (decoded, rendered): (Vec<_>, Vec<_>) = directions.into_iter().unzip();
            let decoded = decoded.into_iter().flatten().collect::<Vec<_>>();
            let rendered = rendered.into_iter().flatten().collect::<Vec<_>>();
            let mut recovery = Ok(());
            if let Some(at) = injected_at {
                for path in decoded.iter().chain(&rendered) {
                    let heard_before = probe.sent[path.sender][0]
                        .get()
                        .zip(path.marks[0])
                        .is_some_and(|(&sent, delay)| sent + delay < at);
                    if !heard_before || path.marks[MARKER_COUNT - 1].is_none() {
                        recovery = Err(format!(
                            "player {} -> {} did not play markers before and after the UDP receive fault",
                            path.sender + 1,
                            path.receiver + 1
                        ));
                    }
                }
                if recovery.is_ok() {
                    println!(
                        "verified pre-fault and post-fault markers and post-fault shared chat"
                    );
                }
            }
            if let Some(window) = probe.playout_pause.get().copied() {
                let affected = || rendered.iter().filter(|path| path.receiver == 1);
                if affected().any(|path| {
                    !path
                        .injected_playout_pause
                        .is_some_and(|pause| pause >= Duration::from_millis(45))
                }) {
                    recovery = Err(
                        "injected playout pause was not measured on every affected path".into(),
                    );
                }
                recovery = recovery.and(report_recovery(
                    "local playout pause",
                    "mixed callback",
                    window,
                    probe,
                    affected(),
                ));
            }
            if let Some(window) = probe.sender_pause.get().copied() {
                recovery = recovery.and(report_recovery(
                    "local capture pause",
                    "decoded",
                    window,
                    probe,
                    decoded.iter().filter(|path| path.sender == 1),
                ));
                recovery = recovery.and(report_recovery(
                    "local capture pause",
                    "mixed callback",
                    window,
                    probe,
                    rendered.iter().filter(|path| path.sender == 1),
                ));
            }
            // A single injected receive error has no hold interval.
            for (fault, window) in [
                ("host UDP receive fault", injected_at.map(|at| (at, at))),
                ("host relay forwarding stall", relay_window),
            ] {
                if let Some(window) = window {
                    for (endpoint, paths) in [("decoded", &decoded), ("mixed callback", &rendered)]
                    {
                        recovery =
                            recovery.and(report_recovery(fault, endpoint, window, probe, paths));
                    }
                }
            }
            if relay_window.is_some() {
                println!("verified post-stall shared chat");
            }
            if (pause_playout && probe.playout_pause.get().is_none())
                || (pause_sender && probe.sender_pause.get().is_none())
            {
                recovery = Err("requested local pause did not run".into());
            }
            for (sender, (gap, capture)) in probe
                .max_input_gap_us
                .iter()
                .zip(&probe.max_capture_call_us)
                .take(players)
                .enumerate()
            {
                println!(
                    "sender {} max PCM injection gap: {:.1} ms, max capture call: {:.1} ms, frames={}",
                    sender + 1,
                    gap.load(Ordering::Relaxed) as f64 / 1000.,
                    capture.load(Ordering::Relaxed) as f64 / 1000.,
                    probe.input_frames[sender].load(Ordering::Relaxed),
                );
            }
            let timing = probe.check_timing();
            let quality = if tunnel::guest_uplink_stall_requested() {
                let window = relay_window.ok_or("missing guest uplink stall")?;
                let rtc = rtp_trace::report_guest_stall(window, probe.deadline());
                let decoded = report_guest_stall("decoded", &decoded, probe, window);
                let rendered = report_guest_stall("mixed callback", &rendered, probe, window);
                rtc.and(decoded).and(rendered)
            } else {
                let decoded = report_probe("decoded", &decoded, probe);
                println!("mixed callback low-level runs describe the entire receiver mix");
                decoded.and(report_probe("mixed callback", &rendered, probe))
            };
            if sfu_audio_loss {
                let loss = SFU_AUDIO_LOSS.get().unwrap().lock().unwrap();
                let tracks = loss.dropped.len();
                let expected = (players - 1).pow(2);
                let packets: usize = loss.dropped.values().map(|&count| usize::from(count)).sum();
                println!(
                    "injected SFU->guest SRTP loss: {packets} packets across {tracks} receiver tracks; up to {LOSS_PACKETS_PER_TRACK} consecutive packets per track (RTP payload type {})",
                    loss.payload_type,
                );
                if tracks != expected || packets != expected * usize::from(LOSS_PACKETS_PER_TRACK) {
                    return Err(format!(
                        "expected a complete burst on all {expected} receiver tracks"
                    ));
                }
            }
            let uplink = if rtp_trace::timeline_requested()
                || tunnel::limited_relay_requested()
                || tunnel::host_relay_outgoing_bytes().is_some()
            {
                let start = probe.schedule().into_std();
                let end = start + Duration::from_millis(probe.marker_window_ms());
                let budget = (players == DEFAULT_PLAYERS
                    && !mixed_routes
                    && tunnel::limited_relay_requested())
                .then_some(800.);
                rtp_trace::report_sfu_uplink(start, end, budget)
            } else {
                Ok(())
            };
            timing.and(recovery).and(uplink).and(quality)
        };
        tokio::select! {
            result = feeds.join_next() => {
                result.ok_or("no PCM senders")?.map_err(err)??;
                Err("PCM sender stopped during verification".into())
            }
            result = verification => result,
        }
    };
    let mut result = timeout(
        Duration::from_millis(probe.observation_ms() + 24_000),
        exercise,
    )
    .await
    .unwrap_or_else(|_| Err(format!("{players}-player media and chat timed out")));
    probe.stop.store(true, Ordering::Relaxed);
    while let Some(feed) = feeds.join_next().await {
        result = result.and(feed.map_err(err).and_then(|result| result));
    }
    join_all(
        calls
            .iter()
            .filter_map(|call| call.as_ref().ok().map(|(room, _, _)| room.close())),
    )
    .await;
    result?;
    let routes = verify_iroh_routes(guests, mixed_routes).await?;
    let relay_count = routes.iter().filter(|&&route| route == "relay").count();
    let host_routes = timeout(Duration::from_secs(3), async {
        loop {
            let summary = host.overlay.connection_summary();
            if (summary.direct, summary.relay, summary.unknown)
                == (guests.len() - relay_count, relay_count, 0)
            {
                return summary;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| {
        format!(
            "unexpected host link counts for guest routes {routes:?}: {:?}",
            host.overlay.connection_summary()
        )
    })?;
    println!(
        "verified {} decoded and mixed PCM paths and {players}-player chat through iroh {}",
        players * (players - 1),
        routes.join(", ")
    );
    println!(
        "host counted {} direct and {} relay connections",
        host_routes.direct, host_routes.relay
    );
    Ok(())
}

async fn verify_iroh_routes(guests: &[GuestEndpoint], mixed: bool) -> Result<Vec<&'static str>> {
    let expected = (0..guests.len())
        .map(|index| {
            if tunnel::expect_relay() && (!mixed || index % 2 != 0) {
                "relay"
            } else {
                "direct"
            }
        })
        .collect::<Vec<_>>();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let selected = guests
            .iter()
            .map(GuestEndpoint::selected_transport)
            .collect::<Vec<_>>();
        if selected
            .iter()
            .copied()
            .eq(expected.iter().copied().map(Some))
        {
            return Ok(expected);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "iroh route mismatch: expected {expected:?}, selected {selected:?}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn observe_relay_uplink(probe: &AudioProbe) -> Result<()> {
    if tunnel::host_relay_outgoing_bytes().is_none() {
        return Ok(());
    }
    tokio::time::sleep_until(probe.schedule()).await;
    let start = Instant::now();
    let before = tunnel::host_relay_outgoing_bytes().unwrap();
    tokio::time::sleep_until(probe.schedule() + Duration::from_millis(probe.marker_window_ms()))
        .await;
    let bytes = tunnel::host_relay_outgoing_bytes().unwrap() - before;
    let seconds = start.elapsed().as_secs_f64();
    println!(
        "host outer relay uplink: {:.1} kb/s TCP payload, {bytes} bytes over {seconds:.3} s",
        bytes as f64 * 8. / (seconds * 1000.)
    );
    if bytes == 0 {
        return Err("no relayed host TCP payload during the measurement".into());
    }
    Ok(())
}

fn report_guest_stall(
    endpoint: &str,
    paths: &[MeasuredPath],
    probe: &AudioProbe,
    (started, resumed): FaultWindow,
) -> Result<()> {
    // Whole-call delivery percentages would charge the intentional outage as
    // loss. Count every post-resume input, including markers missing at EOF.
    let budget = Duration::from_millis(MARKER_BUDGET_MS);
    let mut failures = Vec::new();
    for sender in 0..=1 {
        let label = if sender == 0 {
            "host -> guest"
        } else {
            "guest -> host"
        };
        let path = paths
            .iter()
            .find(|p| p.sender == sender && p.receiver == 1 - sender)
            .ok_or_else(|| format!("missing {endpoint} {label}"))?;
        let mut reverse_live = false;
        let mut replayed = 0;
        let mut fresh = 0;
        let mut timely = 0;
        for (sent, delay) in probe.sent[sender].iter().zip(path.marks) {
            let sent = *sent
                .get()
                .ok_or("missing input marker during guest stall drill")?;
            if sent < started {
                if delay.is_none_or(|delay| sent + delay >= started) {
                    return Err(format!("{endpoint} {label} missing pre-stall marker"));
                }
            } else if sent < resumed {
                if let Some(delay) = delay {
                    if sent + delay < resumed {
                        if sender == 1 {
                            return Err(format!("{endpoint} guest marker crossed stalled uplink"));
                        }
                        reverse_live = true;
                    } else {
                        replayed += 1;
                    }
                }
            } else {
                fresh += 1;
                timely += usize::from(delay.is_some_and(|delay| delay <= budget));
            }
        }
        println!("{endpoint} {label}: {replayed} held markers heard after resume, {timely}/{fresh} fresh markers within {MARKER_BUDGET_MS} ms");
        if sender == 0 && !reverse_live {
            failures.push(format!(
                "{endpoint} no live reverse marker during guest stall"
            ));
        }
        if fresh < 2 || timely != fresh {
            failures.push(format!(
                "{endpoint} {label} fresh markers timely: {timely}/{fresh}"
            ));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join(", "))
    }
}

fn report_recovery<'a>(
    fault: &str,
    endpoint: &str,
    (started, resumed): FaultWindow,
    probe: &AudioProbe,
    paths: impl IntoIterator<Item = &'a MeasuredPath>,
) -> Result<()> {
    let mut result = Ok(());
    for path in paths {
        let previous = path
            .recognition_times
            .iter()
            .rev()
            .find(|&&at| at < started);
        let after = path.recognition_times.iter().find(|&&at| at >= resumed);
        let (Some(&previous), Some(&after)) = (previous, after) else {
            result = Err(format!(
                "{endpoint} {} -> {}: no tone before and after {fault}",
                path.sender + 1,
                path.receiver + 1
            ));
            continue;
        };
        let longest = path
            .recognition_times
            .windows(2)
            .filter(|pair| pair[1] >= started && pair[0] <= resumed)
            .map(|pair| (pair[1] - pair[0]).saturating_sub(Duration::from_millis(10)))
            .max()
            .unwrap_or_default();
        println!(
            "{fault}, {endpoint} {} -> {}: first recognized tone {:.1} ms after resume, last before / first after {:.1} ms apart, longest overlapping tone interruption {:.1} ms",
            path.sender + 1,
            path.receiver + 1,
            (after - resumed).as_secs_f64() * 1000.,
            (after - previous).as_secs_f64() * 1000.,
            longest.as_secs_f64() * 1000.,
        );
        // Select by actual input time, before looking at detections. Old queued
        // tones and a later successful rotation cannot prove prompt recovery.
        let next = probe.sent[path.sender]
            .iter()
            .enumerate()
            .find_map(|(number, sent)| {
                let wait = sent.get()?.checked_duration_since(resumed)?;
                Some((number, wait))
            });
        let label = format!(
            "{fault}, {endpoint} {} -> {}",
            path.sender + 1,
            path.receiver + 1
        );
        let Some((number, wait)) = next else {
            result = Err(format!("{label}: no fresh input after resume"));
            continue;
        };
        println!(
            "{label}: waited {:.1} ms for fresh input marker {number}",
            wait.as_secs_f64() * 1000.,
        );
        let Some(delay) = path.marks[number] else {
            println!("{label}: missing fresh marker {number}");
            result = Err(format!("{label}: missing fresh marker {number}"));
            continue;
        };
        println!(
            "{label}: fresh marker {number} heard {:.1} ms after resume, {:.1} ms after input",
            (wait + delay).as_secs_f64() * 1000.,
            delay.as_secs_f64() * 1000.,
        );
        if delay > Duration::from_millis(MARKER_BUDGET_MS) {
            result = Err(format!("{label}: late fresh marker {number}"));
        }
    }
    result
}

async fn hear_other_players(
    events: &mut UnboundedReceiver<RoomEvent>,
    listener: &str,
    tones: &[(String, f64)],
    chat_start: &Barrier,
    receiver: usize,
    probe: &Arc<AudioProbe>,
) -> Result<(Vec<MeasuredPath>, Vec<MeasuredPath>)> {
    let mut pending: Vec<_> = tones
        .iter()
        .enumerate()
        .filter(|(_, (id, _))| id != listener)
        .collect();
    let mut tracks = Vec::new();
    let timeline = rtp_trace::timeline_requested() || tunnel::guest_uplink_stall_requested();
    let mut samplers = JoinSet::new();
    let mut warmup = JoinSet::new();
    while !pending.is_empty() {
        let event = timeout(Duration::from_secs(12), events.recv())
            .await
            .map_err(|_| format!("{listener} waiting for audio tracks from {pending:?}"))?
            .ok_or("subscriber event stream ended")?;
        match event {
            RoomEvent::TrackSubscribed {
                track: RemoteTrack::Audio(track),
                participant,
                ..
            } => {
                if let Some(index) = pending
                    .iter()
                    .position(|(_, (id, _))| *id == participant.identity().as_str())
                {
                    let (sender, (id, frequency)) = pending.swap_remove(index);
                    rtp_trace::marker(
                        "rtc-subscribed",
                        sender,
                        Some(receiver),
                        0,
                        Instant::now().into_std(),
                    );
                    if timeline {
                        samplers.spawn(sample_inbound_timeline(track.clone(), sender, receiver));
                    }
                    let warmup_track = track.clone();
                    let frequency = *frequency;
                    warmup.spawn(async move {
                        let onset = timeout(
                            Duration::from_secs(8),
                            verify_tone(&warmup_track, frequency),
                        )
                        .await
                        .map_err(|_| {
                            format!("player {} did not hear player {}", receiver + 1, sender + 1)
                        })??;
                        rtp_trace::marker(
                            "warmup-tone-onset",
                            sender,
                            Some(receiver),
                            0,
                            onset.into_std(),
                        );
                        rtp_trace::marker(
                            "first-tone",
                            sender,
                            Some(receiver),
                            0,
                            Instant::now().into_std(),
                        );
                        Ok::<_, String>(())
                    });
                    tracks.push((track, id, frequency, sender));
                }
            }
            RoomEvent::Disconnected { reason } => {
                return Err(format!("{listener} disconnected: {reason:?}"));
            }
            _ => {}
        }
    }
    while let Some(result) = warmup.join_next().await {
        result.map_err(err)??;
    }
    let baseline = if !timeline && std::env::var("DUIPIN_TEST_RTC_STATS").as_deref() == Ok("1") {
        Some(
            try_join_all(
                tracks
                    .iter()
                    .map(|(track, _, _, _)| inbound_audio_stats(track)),
            )
            .await?,
        )
    } else {
        None
    };
    chat_start.wait().await;
    let playback = ScenarioPlayback::new(
        tracks
            .iter()
            .map(|(track, id, _, _)| (track.clone(), (*id).clone()))
            .collect(),
        48_000,
    );
    let senders = tracks
        .iter()
        .map(|(_, _, frequency, sender)| (*sender, *frequency))
        .collect();
    let decoded = try_join_all(tracks.iter().map(|(track, _, frequency, sender)| {
        measure_track(track, *frequency, *sender, receiver, probe)
    }));
    let rendered = measure_playout(playback, receiver, probe.clone(), senders);
    let paths = tokio::try_join!(decoded, rendered)?;
    samplers.shutdown().await;
    if let Some(baseline) = baseline {
        let final_stats = try_join_all(
            tracks
                .iter()
                .map(|(track, _, _, _)| inbound_audio_stats(track)),
        )
        .await?;
        for (((_, _, _, sender), before), after) in tracks.iter().zip(baseline).zip(final_stats) {
            if before.stream.ssrc != after.stream.ssrc {
                return Err(format!(
                    "receive stream changed for {} -> {}",
                    sender + 1,
                    receiver + 1
                ));
            }
            let emitted = after
                .inbound
                .jitter_buffer_emitted_count
                .saturating_sub(before.inbound.jitter_buffer_emitted_count);
            let average_delay_ms = 1000.0
                * (after.inbound.jitter_buffer_delay - before.inbound.jitter_buffer_delay)
                / emitted as f64;
            println!(
                "RTP {} -> {}: lost={}, discarded={}, concealed={} samples ({} silent), mean jitter buffer={average_delay_ms:.1} ms ({emitted} emitted)",
                sender + 1,
                receiver + 1,
                after.received.packets_lost - before.received.packets_lost,
                after.inbound.packets_discarded.saturating_sub(before.inbound.packets_discarded),
                after.inbound.concealed_samples.saturating_sub(before.inbound.concealed_samples),
                after.inbound.silent_concealed_samples.saturating_sub(before.inbound.silent_concealed_samples),
            );
        }
    }
    Ok(paths)
}

async fn sample_inbound_timeline(track: RemoteAudioTrack, sender: usize, receiver: usize) {
    let mut interval = tokio::time::interval(TIMELINE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        // A subscribed track can predate its first inbound RTP stats.
        if let Ok(stats) = inbound_audio_stats(&track).await {
            rtp_trace::rtc(sender, receiver, stats);
        }
    }
}

async fn inbound_audio_stats(track: &RemoteAudioTrack) -> Result<InboundRtpStats> {
    timeout(Duration::from_secs(3), track.get_stats())
        .await
        .map_err(|_| "timed out reading inbound RTP stats")?
        .map_err(err)?
        .into_iter()
        .find_map(|stat| match stat {
            RtcStats::InboundRtp(stream) if stream.stream.kind == "audio" => Some(stream),
            _ => None,
        })
        .ok_or_else(|| "the subscribed audio track had no inbound RTP stats".into())
}

async fn chat_in_call(
    ws: &mut Socket,
    room: &str,
    sender: &str,
    text: &str,
    messages: &[(&str, String)],
) -> Result<()> {
    send(
        ws,
        json!({"type":"chat","roomId":room,"text":text,"requestId":1}),
    )
    .await?;
    let mut pending: Vec<_> = messages.iter().collect();
    let mut acknowledged = false;
    while !acknowledged || !pending.is_empty() {
        let next = event(ws, |event| {
            event["type"] == "snapshot" || event["requestId"] == 1
        })
        .await
        .map_err(|e| {
            format!("{sender} chat, acknowledged={acknowledged}, missing {pending:?}: {e}")
        })?;
        if next["requestId"] == 1 {
            if next["type"] != "result" || !next["error"].is_null() {
                return Err(format!("{sender} chat was not acknowledged: {next}"));
            }
            acknowledged = true;
        }
        if let Some(received) = next["messages"].as_array() {
            pending.retain(|(id, text)| {
                !received
                    .iter()
                    .any(|message| message["authorId"] == *id && message["text"] == *text)
            });
        }
    }
    Ok(())
}

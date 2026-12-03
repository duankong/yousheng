use super::*;
use crate::voice::PeerGain;
use livekit::prelude::RemoteTrackPublication;
use std::sync::atomic::AtomicUsize;
use tokio::sync::{mpsc, watch};

const SPEECH: f64 = 500.0;
const FIRST_TONE: f64 = 1700.0;
const OPENING_FRAMES: usize = 4;
const SAMPLE_WINDOW: Duration = Duration::from_millis(900);
// v1.13.11 can inject one second of comfort-noise frames after applying mute.
const PAUSE_SETTLE: Duration = Duration::from_millis(1300);

enum Signal {
    Silence,
    Tone,
    Start(Arc<OpeningTone>),
}

#[derive(Default)]
struct OpeningTone {
    first_frame_at: OnceLock<Instant>,
    submitted_frames: AtomicUsize,
}

async fn feed(
    source: NativeAudioSource,
    frequency: f64,
    signal: watch::Receiver<Signal>,
    submitted: Arc<AtomicU64>,
) -> Result<()> {
    let tone = |hz: f64| {
        std::array::from_fn::<_, 480, _>(|i| {
            (7000.0 * (std::f64::consts::TAU * i as f64 * hz / 48_000.0).sin()) as i16
        })
    };
    let regular = tone(frequency);
    let first = tone(FIRST_TONE);
    let silence = [0; 480];
    let period = Duration::from_millis(10);
    let mut next = Instant::now();
    loop {
        thread::sleep(next.saturating_duration_since(Instant::now()));
        if signal.has_changed().is_err() {
            return Ok(());
        }
        // Pace 10 ms frames on a dedicated thread, as in the four-player probe.
        let started = Instant::now();
        let missed = started.saturating_duration_since(next).as_millis() / period.as_millis();
        next += period * (1 + missed as u32);
        let (samples, opening) = match &*signal.borrow() {
            Signal::Silence => (&silence, None),
            Signal::Start(opening)
                if opening.submitted_frames.load(Ordering::Relaxed) < OPENING_FRAMES =>
            {
                (&first, Some(opening.clone()))
            }
            _ => (&regular, None),
        };
        source
            .capture_frame(&AudioFrame {
                data: samples.as_slice().into(),
                sample_rate: 48_000,
                num_channels: 1,
                samples_per_channel: 480,
            })
            .await
            .map_err(err)?;
        submitted.fetch_add(1, Ordering::Relaxed);
        if let Some(opening) = opening {
            opening.first_frame_at.get_or_init(|| started);
            opening.submitted_frames.fetch_add(1, Ordering::Relaxed);
        }
    }
}

async fn subscribed(
    events: &mut UnboundedReceiver<RoomEvent>,
    count: usize,
) -> Result<std::collections::HashMap<String, (RemoteAudioTrack, RemoteTrackPublication)>> {
    let mut tracks = std::collections::HashMap::new();
    while tracks.len() < count {
        match events.recv().await {
            Some(RoomEvent::TrackSubscribed {
                track: RemoteTrack::Audio(track),
                publication,
                participant,
            }) => {
                tracks.insert(participant.identity().to_string(), (track, publication));
            }
            Some(RoomEvent::Disconnected { reason }) => {
                return Err(format!("receiver disconnected: {reason:?}"));
            }
            None => return Err("receiver event channel closed".into()),
            _ => (),
        }
    }
    Ok(tracks)
}

async fn track_bytes<const N: usize>(tracks: [&RemoteAudioTrack; N]) -> Result<[u64; N]> {
    let mut received = [0; N];
    for (bytes, stats) in received
        .iter_mut()
        .zip(try_join_all(tracks.into_iter().map(inbound_audio_stats)).await?)
    {
        *bytes = stats.inbound.bytes_received;
    }
    Ok(received)
}

async fn rtp_window<const N: usize>(tracks: [&RemoteAudioTrack; N]) -> Result<[u64; N]> {
    let start = track_bytes(tracks).await?;
    tokio::time::sleep(SAMPLE_WINDOW).await;
    let end = track_bytes(tracks).await?;
    Ok(std::array::from_fn(|index| {
        end[index].saturating_sub(start[index])
    }))
}

struct RenderedAudio {
    at: Instant,
    speech: bool,
    first_tone: bool,
    peak: u16,
}

async fn render_audio(
    playback: Arc<std::sync::Mutex<ScenarioPlayback>>,
    samples: mpsc::Sender<RenderedAudio>,
) {
    let mut clock = tokio::time::interval(Duration::from_millis(10));
    clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        clock.tick().await;
        let mut output = [0; 480];
        let at = {
            let mut playback = playback.lock().unwrap();
            let at = Instant::now();
            playback.render(&mut output);
            at
        };
        let frame = RenderedAudio {
            at,
            speech: contains_tone(&output, SPEECH),
            first_tone: contains_tone(&output, FIRST_TONE),
            // The interpolator can carry samples from the preceding callback.
            peak: output[2..]
                .iter()
                .map(|sample| sample.unsigned_abs())
                .max()
                .unwrap(),
        };
        if samples.try_send(frame).is_err() && samples.is_closed() {
            break;
        }
    }
}

#[derive(Default)]
struct ObservedOnset {
    pcm: Option<Instant>,
    opening: Option<Instant>,
    speech: Option<Instant>,
    rendered_blocks: usize,
    max_peak: u16,
}

async fn observe_onset(
    audio: &mut mpsc::Receiver<RenderedAudio>,
    started: Instant,
) -> Result<ObservedOnset> {
    let mut heard = ObservedOnset::default();
    while let Ok(frame) = timeout_at(started + Duration::from_millis(900), audio.recv()).await {
        let frame = frame.ok_or("audio render finished")?;
        if frame.at < started {
            continue;
        }
        heard.rendered_blocks += 1;
        heard.max_peak = heard.max_peak.max(frame.peak);
        if frame.peak > 300 {
            heard.pcm.get_or_insert(frame.at);
        }
        if frame.first_tone {
            heard.opening.get_or_insert(frame.at);
        }
        if frame.speech {
            heard.speech = Some(frame.at);
            break;
        }
    }
    Ok(heard)
}

async fn first_sound(
    audio: &mut mpsc::Receiver<RenderedAudio>,
    started: Instant,
) -> Result<Duration> {
    let heard = observe_onset(audio, started).await?;
    let speech = heard.speech.ok_or("no sustained tone after unmute")?;
    Ok(heard.opening.unwrap_or(speech) - started)
}

async fn probe(host: &Host, path: &Path, invite_key: &str, players: usize) -> Result<()> {
    let mut lobbies = Vec::new();
    let (owner, room) = login(host.gateway, invite_key, &host.credential, None).await?;
    let room_id = room["roomId"].as_str().ok_or("no room id")?;
    lobbies.push((
        owner,
        room["selfId"].as_str().ok_or("no owner id")?.to_owned(),
    ));
    for index in 1..players {
        let profile = Profile::load(path.join(format!("listener-{index}")))?;
        let credential = profile.player_credential(&host.overlay.id());
        let (socket, room) = login(host.gateway, invite_key, &credential, None).await?;
        if room["members"].as_array().map(Vec::len) != Some(index + 1) {
            return Err(format!("player {index} did not enter the room"));
        }
        lobbies.push((
            socket,
            room["selfId"].as_str().ok_or("no player id")?.to_owned(),
        ));
    }
    let url = format!("ws://127.0.0.1:{}", host.gateway);
    let mut calls = try_join_all(lobbies.iter_mut().map(|(socket, _)| async {
        let token = ticket(socket, room_id).await?;
        join_microphone(&url, &token).await
    }))
    .await?;
    let mut feeds = JoinSet::new();
    let mut signals = Vec::new();
    let mut lobby_tasks = JoinSet::new();
    let mut identities = Vec::new();
    let mut submitted = Vec::new();
    for (index, ((mut socket, identity), (_, _, source))) in
        lobbies.into_iter().zip(&calls).enumerate()
    {
        lobby_tasks.spawn(async move { keep_alive(&mut socket).await });
        identities.push(identity);
        let (signal, input) = watch::channel(Signal::Tone);
        let frames = Arc::new(AtomicU64::new(0));
        let runtime = tokio::runtime::Handle::current();
        let source = source.clone();
        let count = frames.clone();
        feeds.spawn_blocking(move || {
            runtime.block_on(feed(source, 200.0 + 300.0 * index as f64, input, count))
        });
        signals.push(signal);
        submitted.push(frames);
    }
    let measure = async {
        let (receiver, mirror) = calls.split_at_mut(2);
        let (listen, other) = tokio::try_join!(
            subscribed(&mut receiver[0].1, players - 1),
            subscribed(&mut mirror[0].1, players - 1),
        )?;
        let player = &identities[1];
        let (track, publication) = &listen[player];
        let control = [&listen[&identities[2]].0, &other[player].0];
        let tracks = [track, control[0], control[1]];
        let playback = Arc::new(std::sync::Mutex::new(ScenarioPlayback::new(
            vec![(track.clone(), player.clone())],
            48_000,
        )));
        let gain = |muted, volume| {
            playback
                .lock()
                .unwrap()
                .set_peer_gain(player, PeerGain { muted, volume });
        };
        let (send_audio, mut audio) = mpsc::channel(512);
        let mut renders = JoinSet::new();
        renders.spawn(render_audio(playback.clone(), send_audio));

        timeout(Duration::from_secs(8), async {
            // TrackSubscribed can predate the first RTP packet on the control tracks.
            while !track_bytes(tracks)
                .await
                .is_ok_and(|bytes| bytes.into_iter().all(|received| received != 0))
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(|_| "target and control tracks did not all begin receiving RTP")?;
        first_sound(&mut audio, Instant::now()).await?;
        let active = rtp_window(tracks).await?;
        gain(true, 100);
        let local_mute = rtp_window(tracks).await?;
        let started = Instant::now();
        gain(false, 100);
        let local_resume = first_sound(&mut audio, started).await?;
        gain(true, 100);
        publication.set_enabled(false);
        tokio::time::sleep(PAUSE_SETTLE).await;
        let paused = rtp_window(tracks).await?;
        let started = Instant::now();
        publication.set_enabled(true);
        gain(false, 100);
        let active_resume = first_sound(&mut audio, started).await;
        signals[1].send_replace(Signal::Silence);
        tokio::time::sleep(Duration::from_millis(800)).await;
        let idle = rtp_window(tracks).await?;
        println!(
            "{players} players over direct SFU, bytes per {} ms [target at receiver, other track at receiver, target at other receiver]: active={active:?} local_mute={local_mute:?} paused={paused:?} idle_target={idle:?}, active resume local={local_resume:?} paused={active_resume:?}",
            SAMPLE_WINDOW.as_millis()
        );
        if active.iter().chain(&local_mute).any(|bytes| *bytes < 1_000)
            || paused[0] > local_mute[0] / 10
            || paused[1..].iter().any(|bytes| *bytes < 1_000)
        {
            return Err("invalid bandwidth comparison: expected an active sender and two active controls, with only the selected route paused".into());
        }

        for (mode, mute, pause, trials) in [
            ("sender-only", false, false, 3),
            ("local-mute", true, false, 6),
            ("sfu-pause", true, true, 6),
        ] {
            let mut pcm_delays = Vec::new();
            let mut opening_delays = Vec::new();
            let mut speech_delays = Vec::new();
            for _ in 0..trials {
                gain(mute, 100);
                signals[1].send_replace(Signal::Silence);
                if pause {
                    publication.set_enabled(false);
                }
                tokio::time::sleep(PAUSE_SETTLE).await;
                let bytes_before = track_bytes([track, control[1]]).await?;
                let frames_before = submitted[1].load(Ordering::Relaxed);
                while audio.try_recv().is_ok() {}
                let started = Instant::now();
                gain(false, 100);
                if pause {
                    publication.set_enabled(true);
                }
                let opening = Arc::new(OpeningTone::default());
                signals[1].send_replace(Signal::Start(opening.clone()));
                let heard = observe_onset(&mut audio, started).await?;
                let sent = opening.submitted_frames.load(Ordering::Relaxed);
                if sent != OPENING_FRAMES {
                    return Err(format!("{mode} submitted only {sent}/{OPENING_FRAMES} opening frames"));
                }
                if heard.speech.is_none() {
                    let frames = submitted[1].load(Ordering::Relaxed) - frames_before;
                    let bytes_after = track_bytes([track, control[1]]).await?;
                    let received: [u64; 2] =
                        std::array::from_fn(|index| bytes_after[index].saturating_sub(bytes_before[index]));
                    let mix = playback.lock().unwrap().sample();
                    println!(
                        "{players} players {mode}, sustained tone timeout: input frames={frames}, target/mirror RTP bytes={received:?}, rendered blocks={}, max peak={}, pcm={}",
                        heard.rendered_blocks, heard.max_peak, mix["pcm"],
                    );
                }
                let first = *opening.first_frame_at.get().unwrap();
                for (delays, observed) in [
                    (&mut pcm_delays, heard.pcm),
                    (&mut opening_delays, heard.opening),
                    (&mut speech_delays, heard.speech),
                ] {
                    delays.push(observed.map(|at| at.saturating_duration_since(first).as_millis()));
                }
            }
            println!("{players} players {mode}, opening submission to PCM peak > 300: {pcm_delays:?} ms; to 40 ms opening marker: {opening_delays:?} ms; to sustained tone: {speech_delays:?} ms");
            if mode == "sender-only" && speech_delays.iter().all(Option::is_none) {
                return Err("sender-only control did not detect the sustained tone within 900 ms".into());
            }
        }

        gain(false, 25);
        let started = Instant::now();
        let peak = timeout(Duration::from_secs(3), async {
            while let Some(frame) = audio.recv().await {
                if frame.at >= started && frame.speech {
                    return Ok(frame.peak);
                }
            }
            Err("audio render ended")
        })
        .await
        .map_err(|_| "render did not continue during peer gain check")??;
        if peak > 2_500 {
            return Err(format!("peer gain of 25% produced peak {peak}"));
        }
        gain(true, 100);
        let muted_at = Instant::now();
        let frame = timeout(Duration::from_secs(1), async {
            while let Some(frame) = audio.recv().await {
                if frame.at >= muted_at {
                    return Ok(frame);
                }
            }
            Err("audio render ended")
        })
        .await
        .map_err(|_| "audio render timed out during mute")??;
        if frame.peak != 0 {
            return Err(format!("explicit local mute produced peak {}", frame.peak));
        }

        for enabled in [false, true].into_iter().cycle().take(80) {
            gain(!enabled, 100);
            publication.set_enabled(enabled);
        }
        let rapid_resume = first_sound(&mut audio, Instant::now()).await;
        let after_toggles = rtp_window(tracks).await?;
        println!(
            "{players} players after 80 same-turn toggles, local enabled={}, resume={rapid_resume:?}, bytes={after_toggles:?}",
            publication.is_enabled(),
        );
        Ok(())
    }
    .await;
    drop(signals);
    while feeds.join_next().await.is_some() {}
    join_all(calls.into_iter().map(|(room, _, _)| async move {
        let _ = room.close().await;
    }))
    .await;
    measure
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "set DUIPIN_TEST_SUBSCRIPTION_PROBE=1 to measure candidate subscription behavior"]
async fn measure_peer_mute_subscription_tradeoff() -> Result<()> {
    if std::env::var("DUIPIN_TEST_SUBSCRIPTION_PROBE").as_deref() != Ok("1") {
        println!("set DUIPIN_TEST_SUBSCRIPTION_PROBE=1 to run the subscription probe");
        return Ok(());
    }
    for players in [4, 8] {
        let storage = tempfile::tempdir().map_err(err)?;
        let profile = Profile::load(storage.path().join("owner"))?;
        let binary = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/livekit-server.exe");
        let host = Host::start(
            &HostIdentity::from(&profile),
            &binary,
            profile.settings.nickname,
            crate::diagnostics::Diagnostics::default(),
        )
        .await?;
        let result = timeout(
            Duration::from_secs(55),
            probe(&host, storage.path(), &profile.invite_key, players),
        )
        .await;
        host.close().await;
        result.map_err(|_| format!("{players}-player subscription probe timed out"))??;
    }
    Ok(())
}

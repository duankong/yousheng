use super::{
    devices::{DeviceDirection, DeviceStage},
    Mixer,
};
use crate::diagnostics::{Diagnostics, Event};
use futures_util::{Stream, StreamExt};
use livekit::{
    prelude::{ConnectionState, Room},
    rtc_engine::SessionStats,
    webrtc::stats::{InboundRtpStats, RtcStats},
};
use serde::Serialize;
use std::{
    collections::HashMap,
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
const MAX_INBOUND_AUDIO_STREAMS: usize = 32;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum VoiceEvent {
    Status {
        call_id: u64,
        elapsed_ms: u64,
        #[serde(flatten)]
        state: VoiceState,
    },
    Sample {
        call_id: u64,
        elapsed_ms: u64,
        local_window_ms: u64,
        rtc: Option<RtcAudioStats>,
        rtc_poll: Option<RtcPoll>,
        pcm: Option<PcmStats>,
        pcm_window_ms: Option<u64>,
        capture: Option<CaptureStats>,
        playback: Option<PlaybackStats>,
    },
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum VoiceState {
    Connecting,
    Connected,
    ConnectFailed,
    ConnectCancelled,
    Reconnecting,
    Reconnected,
    Disconnected,
    DeviceError {
        direction: DeviceDirection,
        stage: DeviceStage,
    },
    DeviceConfigurationFailed {
        direction: DeviceDirection,
        stage: DeviceStage,
    },
    DeviceRecovered,
    DeviceConfigured,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct RtcPoll {
    status: RtcPollStatus,
    started_elapsed_ms: u64,
    duration_ms: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum RtcPollStatus {
    Success,
    Error,
    Timeout,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct RtcAudioStats {
    inbound_audio: Vec<InboundAudioStats>,
    inbound_audio_truncated: bool,
    publisher_webrtc_rtt_ms: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
struct InboundAudioStats {
    stream_id: u64,
    delta_window_ms: Option<f64>,
    packets_received_total: u64,
    packets_lost_total: i64,
    jitter_ms: Option<f64>,
    jitter_buffer_residence_ms: Option<f64>,
    jitter_buffer_target_ms: Option<f64>,
    jitter_buffer_minimum_ms: Option<f64>,
    concealed_samples_total: u64,
    silent_concealed_samples_total: u64,
    inserted_samples_for_deceleration_total: u64,
    removed_samples_for_acceleration_total: u64,
    concealment_events_total: u64,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub(crate) struct PcmStats {
    pub(super) peak_track_queue_samples: usize,
    pub(super) max_enqueue_lock_wait_us: u64,
    pub(super) trimmed_samples_total: u64,
    pub(super) expired_samples_total: u64,
    pub(super) unfilled_track_samples_total: u64,
    pub(super) enqueue_to_mix: Option<PcmResidenceStats>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(crate) struct PcmResidenceStats {
    mixed_source_samples: u64,
    p95_us: u64,
    p99_us: u64,
    max_us: u64,
}

#[derive(Default)]
pub(super) struct PcmResidenceWindow {
    mixed_source_samples: u64,
    max_us: u64,
    durations: TimingHistogram,
}

impl PcmResidenceWindow {
    pub(super) fn record(&mut self, duration: Duration, samples: usize) {
        let micros = duration.as_micros() as u64;
        self.mixed_source_samples += samples as u64;
        self.max_us = self.max_us.max(micros);
        self.durations.record_weighted(micros, samples as u64);
    }

    pub(super) fn sample(&mut self) -> Option<PcmResidenceStats> {
        let Self {
            mixed_source_samples,
            max_us,
            durations,
        } = std::mem::take(self);
        Some(PcmResidenceStats {
            mixed_source_samples,
            p95_us: durations.percentile(mixed_source_samples, 95, max_us)?,
            p99_us: durations.percentile(mixed_source_samples, 99, max_us)?,
            max_us,
        })
    }
}

#[derive(Default)]
pub(super) struct MixerTiming {
    lock_count: u64,
    total_wait_us: u64,
    max_wait_us: u64,
}

impl MixerTiming {
    pub(super) fn record(&mut self, waited: Duration) {
        let waited = waited.as_micros() as u64;
        self.lock_count += 1;
        self.total_wait_us += waited;
        self.max_wait_us = self.max_wait_us.max(waited);
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct PlaybackStats {
    callback_count: u64,
    callback_interval_count: u64,
    callback_interval_us_total: u64,
    max_callback_interval_us: u64,
    callback_duration_us_total: u64,
    max_callback_duration_us: u64,
    callback_over_budget_count: u64,
    callback_duration_p95_us: Option<u64>,
    callback_duration_p99_us: Option<u64>,
    mixer_lock_count: u64,
    mixer_wait_us_total: u64,
    max_mixer_wait_us: u64,
    max_callback_mixer_wait_us: u64,
    callback_mixer_wait_p95_us: Option<u64>,
    callback_mixer_wait_p99_us: Option<u64>,
    max_callback_frames: usize,
    skipped_callbacks: u64,
}

// A fixed-size histogram keeps observations allocation-free on the output thread.
// Percentiles report the upper edge of the containing bucket, capped at the observed max.
#[derive(Default)]
struct TimingHistogram([u64; 20]);

impl TimingHistogram {
    fn record(&mut self, micros: u64) {
        self.record_weighted(micros, 1);
    }

    fn record_weighted(&mut self, micros: u64, count: u64) {
        let bucket = (u64::BITS - micros.leading_zeros()) as usize;
        let last = self.0.len() - 1;
        self.0[bucket.min(last)] += count;
    }

    fn percentile(&self, count: u64, percentile: u64, max: u64) -> Option<u64> {
        if count == 0 {
            return None;
        }
        let mut rank = (count * percentile).div_ceil(100);
        for (bucket, observed) in self.0.iter().enumerate() {
            if *observed >= rank {
                return Some(if bucket == self.0.len() - 1 {
                    max
                } else {
                    max.min((1 << bucket) - 1)
                });
            }
            rank -= observed;
        }
        Some(max)
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CaptureStats {
    submitted_frames: u64,
    input_callback_to_worker: DurationStats,
    first_sample_to_sdk: DurationStats,
    sdk_submission: DurationStats,
}

#[derive(Clone, Debug, Serialize)]
struct DurationStats {
    p95_us: u64,
    p99_us: u64,
    max_us: u64,
}

#[derive(Default)]
struct DurationWindow {
    histogram: TimingHistogram,
    max_us: u64,
}

impl DurationWindow {
    fn record(&mut self, duration: Duration) {
        let micros = duration.as_micros() as u64;
        self.max_us = self.max_us.max(micros);
        self.histogram.record(micros);
    }

    fn stats(&self, count: u64) -> DurationStats {
        DurationStats {
            p95_us: self.histogram.percentile(count, 95, self.max_us).unwrap(),
            p99_us: self.histogram.percentile(count, 99, self.max_us).unwrap(),
            max_us: self.max_us,
        }
    }
}

#[derive(Default)]
struct CaptureWindow {
    submitted_frames: u64,
    input_callback_to_worker: DurationWindow,
    first_sample_to_sdk: DurationWindow,
    sdk_submission: DurationWindow,
}

#[derive(Default)]
pub(super) struct CaptureTiming(Mutex<CaptureWindow>);

impl CaptureTiming {
    pub(super) fn record(
        &self,
        input_callback_to_worker: Duration,
        first_sample_to_sdk: Duration,
        sdk_submission: Duration,
    ) {
        let mut window = self.0.lock().unwrap();
        window.submitted_frames += 1;
        window
            .input_callback_to_worker
            .record(input_callback_to_worker);
        window.first_sample_to_sdk.record(first_sample_to_sdk);
        window.sdk_submission.record(sdk_submission);
    }

    fn sample(&self) -> Option<CaptureStats> {
        let window = std::mem::take(&mut *self.0.lock().unwrap());
        let submitted_frames = window.submitted_frames;
        (submitted_frames != 0).then(|| CaptureStats {
            submitted_frames,
            input_callback_to_worker: window.input_callback_to_worker.stats(submitted_frames),
            first_sample_to_sdk: window.first_sample_to_sdk.stats(submitted_frames),
            sdk_submission: window.sdk_submission.stats(submitted_frames),
        })
    }
}

#[derive(Default)]
struct PlaybackWindow {
    stats: PlaybackStats,
    duration: TimingHistogram,
    mixer_wait: TimingHistogram,
}

#[derive(Default)]
pub(super) struct PlaybackTiming {
    window: Mutex<PlaybackWindow>,
    skipped_callbacks: AtomicU64,
}

impl PlaybackTiming {
    pub(super) fn record(
        &self,
        interval: Option<Duration>,
        duration: Duration,
        frames: usize,
        rate: u32,
        mixer: MixerTiming,
    ) {
        let Ok(mut window) = self.window.try_lock() else {
            self.skipped_callbacks.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let over_budget = duration.as_secs_f64() * f64::from(rate) > frames as f64;
        let duration = duration.as_micros() as u64;
        window.duration.record(duration);
        window.mixer_wait.record(mixer.total_wait_us);
        let stats = &mut window.stats;
        stats.callback_count += 1;
        stats.callback_duration_us_total += duration;
        stats.max_callback_duration_us = stats.max_callback_duration_us.max(duration);
        stats.callback_over_budget_count += u64::from(over_budget);
        stats.max_callback_frames = stats.max_callback_frames.max(frames);
        if let Some(interval) = interval {
            let interval = interval.as_micros() as u64;
            stats.callback_interval_count += 1;
            stats.callback_interval_us_total += interval;
            stats.max_callback_interval_us = stats.max_callback_interval_us.max(interval);
        }
        stats.mixer_lock_count += mixer.lock_count;
        stats.mixer_wait_us_total += mixer.total_wait_us;
        stats.max_mixer_wait_us = stats.max_mixer_wait_us.max(mixer.max_wait_us);
        stats.max_callback_mixer_wait_us =
            stats.max_callback_mixer_wait_us.max(mixer.total_wait_us);
    }

    pub(super) fn sample(&self) -> Option<PlaybackStats> {
        let mut window = self.window.lock().unwrap();
        let PlaybackWindow {
            mut stats,
            duration,
            mixer_wait,
        } = std::mem::take(&mut *window);
        stats.skipped_callbacks = self.skipped_callbacks.swap(0, Ordering::Relaxed);
        drop(window);
        let count = stats.callback_count;
        let max_duration = stats.max_callback_duration_us;
        let max_wait = stats.max_callback_mixer_wait_us;
        stats.callback_duration_p95_us = duration.percentile(count, 95, max_duration);
        stats.callback_duration_p99_us = duration.percentile(count, 99, max_duration);
        stats.callback_mixer_wait_p95_us = mixer_wait.percentile(count, 95, max_wait);
        stats.callback_mixer_wait_p99_us = mixer_wait.percentile(count, 99, max_wait);
        (count != 0 || stats.skipped_callbacks != 0).then_some(stats)
    }
}

#[derive(Clone)]
pub(super) struct CallDiagnostics {
    diagnostics: Diagnostics,
    call_id: u64,
    started: Instant,
    state: Arc<Mutex<CallState>>,
}

#[derive(Default)]
struct CallState {
    ended: bool,
    connection_epoch: u64,
    reconnecting: bool,
}

pub(super) struct ConnectingCall(Option<CallDiagnostics>);

impl ConnectingCall {
    pub(super) fn begin(diagnostics: &Diagnostics) -> Self {
        let call = CallDiagnostics {
            diagnostics: diagnostics.clone(),
            call_id: diagnostics.next_id(),
            started: Instant::now(),
            state: Default::default(),
        };
        call.status(VoiceState::Connecting);
        Self(Some(call))
    }

    pub(super) fn finish(mut self) -> CallDiagnostics {
        self.0.take().unwrap()
    }
}

impl Drop for ConnectingCall {
    fn drop(&mut self) {
        if let Some(call) = &self.0 {
            call.status(VoiceState::ConnectCancelled);
        }
    }
}

impl CallDiagnostics {
    pub(super) fn status(&self, state: VoiceState) {
        let mut call = self.state.lock().unwrap();
        if !call.ended {
            match state {
                VoiceState::Disconnected => call.ended = true,
                VoiceState::Reconnecting | VoiceState::Reconnected => {
                    call.connection_epoch += 1;
                    call.reconnecting = matches!(state, VoiceState::Reconnecting);
                }
                _ => (),
            }
            self.diagnostics.record(Event::Voice(VoiceEvent::Status {
                call_id: self.call_id,
                elapsed_ms: self.elapsed_ms(),
                state,
            }));
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub(super) async fn sample(
        self,
        room: Arc<Room>,
        mix: Arc<Mutex<Mixer>>,
        capture: Arc<CaptureTiming>,
        playback: Arc<PlaybackTiming>,
    ) {
        let mut interval = tokio::time::interval(SAMPLE_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let ticks = futures_util::stream::poll_fn(move |cx| {
            interval.poll_tick(cx).map(|_| Some(Instant::now()))
        });
        self.sample_with(
            ticks,
            || room.connection_state(),
            || room.get_stats(),
            || {
                (
                    mix.try_lock().ok().map(|mut mixer| mixer.sample_pcm()),
                    capture.sample(),
                    playback.sample(),
                )
            },
        )
        .await;
    }

    async fn sample_with<F, E>(
        &self,
        mut ticks: impl Stream<Item = Instant> + Unpin,
        connection_state: impl Fn() -> ConnectionState,
        mut get_stats: impl FnMut() -> F,
        mut collect_local: impl FnMut() -> (
            Option<PcmStats>,
            Option<CaptureStats>,
            Option<PlaybackStats>,
        ),
    ) where
        F: Future<Output = Result<SessionStats, E>>,
    {
        let mut request = std::pin::pin!(None::<tokio::time::Timeout<F>>);
        let mut request_started = Instant::now();
        let mut completed = None;
        let mut previous_local = None;
        let mut pcm_window_started = None;
        let mut previous_epoch = 0;
        let mut tracker = RtcStatsTracker::default();
        loop {
            let tick = tokio::select! {
                biased;
                report = async { request.as_mut().as_pin_mut().unwrap().await },
                    if request.is_some() => {
                    request.set(None);
                    if connection_state() == ConnectionState::Connected {
                        completed = Some((request_started, Instant::now(), report));
                    }
                    continue;
                }
                tick = ticks.next() => tick,
            };
            let Some(now) = tick else {
                break;
            };

            let state = self.state.lock().unwrap();
            let connection = connection_state();
            if state.ended || connection == ConnectionState::Disconnected {
                break;
            }
            let connected = connection == ConnectionState::Connected && !state.reconnecting;
            if !connected || state.connection_epoch != previous_epoch {
                // Allow only one RTC request and discard any result from an earlier connection.
                request.set(None);
                completed = None;
                tracker.streams.clear();
                previous_epoch = state.connection_epoch;
            }

            let pcm_started = pcm_window_started.get_or_insert(now);
            // The initial tick starts polling RTC and opens the first local window.
            if let Some(window_started) = previous_local.replace(now) {
                let (pcm, capture, playback) = collect_local();
                let pcm_window_ms = pcm.as_ref().map(|_| {
                    let started = std::mem::replace(pcm_started, now);
                    now.duration_since(started).as_millis() as u64
                });
                let (rtc_poll, rtc) = match completed.take() {
                    None => (None, None),
                    Some((started, finished, result)) => {
                        let (status, rtc) = match result {
                            Ok(Ok(stats)) => (
                                RtcPollStatus::Success,
                                Some(
                                    tracker.sample(&stats.publisher_stats, stats.subscriber_stats),
                                ),
                            ),
                            Ok(Err(_)) => (RtcPollStatus::Error, None),
                            Err(_) => (RtcPollStatus::Timeout, None),
                        };
                        let poll = RtcPoll {
                            status,
                            started_elapsed_ms: started.duration_since(self.started).as_millis()
                                as u64,
                            duration_ms: finished.duration_since(started).as_millis() as u64,
                        };
                        (Some(poll), rtc)
                    }
                };
                self.diagnostics.record(Event::Voice(VoiceEvent::Sample {
                    call_id: self.call_id,
                    elapsed_ms: now.duration_since(self.started).as_millis() as u64,
                    local_window_ms: now.duration_since(window_started).as_millis() as u64,
                    rtc,
                    rtc_poll,
                    pcm,
                    pcm_window_ms,
                    capture,
                    playback,
                }));
            }

            if connected && request.is_none() {
                request_started = Instant::now();
                request.set(Some(tokio::time::timeout(SAMPLE_INTERVAL, get_stats())));
            }
        }
    }
}

#[derive(Default)]
struct RtcStatsTracker {
    next_id: u64,
    streams: HashMap<(String, u32), StreamSnapshot>,
}

struct StreamSnapshot {
    stream_id: u64,
    timestamp_us: i64,
    packets_received: u64,
    emitted: u64,
    delay: f64,
    target_delay: f64,
    minimum_delay: f64,
    concealed_samples: u64,
    silent_concealed_samples: u64,
    inserted_samples: u64,
    removed_samples: u64,
    concealment_events: u64,
}

impl StreamSnapshot {
    fn from_stats(stats: &InboundRtpStats) -> Self {
        Self {
            stream_id: 0,
            timestamp_us: stats.rtc.timestamp,
            packets_received: stats.received.packets_received,
            emitted: stats.inbound.jitter_buffer_emitted_count,
            delay: stats.inbound.jitter_buffer_delay,
            target_delay: stats.inbound.jitter_buffer_target_delay,
            minimum_delay: stats.inbound.jitter_buffer_minimum_delay,
            concealed_samples: stats.inbound.concealed_samples,
            silent_concealed_samples: stats.inbound.silent_concealed_samples,
            inserted_samples: stats.inbound.inserted_samples_for_deceleration,
            removed_samples: stats.inbound.removed_samples_for_acceleration,
            concealment_events: stats.inbound.concealment_events,
        }
    }

    fn continues(&self, previous: &Self) -> bool {
        self.timestamp_us >= previous.timestamp_us
            && self.packets_received >= previous.packets_received
            && self.emitted >= previous.emitted
            && self.delay >= previous.delay
            && self.target_delay >= previous.target_delay
            && self.minimum_delay >= previous.minimum_delay
            && self.concealed_samples >= previous.concealed_samples
            && self.silent_concealed_samples >= previous.silent_concealed_samples
            && self.inserted_samples >= previous.inserted_samples
            && self.removed_samples >= previous.removed_samples
            && self.concealment_events >= previous.concealment_events
    }
}

impl RtcStatsTracker {
    fn sample(&mut self, publisher: &[RtcStats], subscriber: Vec<RtcStats>) -> RtcAudioStats {
        let mut previous = std::mem::take(&mut self.streams);
        let mut inbound = subscriber.into_iter().filter_map(|stat| match stat {
            RtcStats::InboundRtp(stats) if stats.stream.kind == "audio" => Some(stats),
            _ => None,
        });
        let inbound_audio = inbound
            .by_ref()
            .take(MAX_INBOUND_AUDIO_STREAMS)
            .map(|stats| {
                let mut current = StreamSnapshot::from_stats(&stats);
                let key = (stats.rtc.id, stats.stream.ssrc);
                let prior = previous
                    .remove(&key)
                    .filter(|prior| current.continues(prior));
                if let Some(prior) = &prior {
                    current.stream_id = prior.stream_id;
                } else {
                    self.next_id += 1;
                    current.stream_id = self.next_id;
                }
                let average_ms = |delay: fn(&StreamSnapshot) -> f64| {
                    let prior = prior.as_ref()?;
                    let emitted = current.emitted - prior.emitted;
                    (emitted > 0)
                        .then(|| (delay(&current) - delay(prior)) / emitted as f64)
                        .and_then(seconds_to_ms)
                };
                let delta_window_ms = prior
                    .as_ref()
                    .filter(|prior| prior.timestamp_us > 0)
                    .map(|prior| current.timestamp_us - prior.timestamp_us)
                    .filter(|delta| *delta > 0)
                    .map(|delta| delta as f64 / 1000.0);
                let report = InboundAudioStats {
                    stream_id: current.stream_id,
                    delta_window_ms,
                    packets_received_total: current.packets_received,
                    packets_lost_total: stats.received.packets_lost,
                    jitter_ms: seconds_to_ms(stats.received.jitter),
                    jitter_buffer_residence_ms: average_ms(|stream| stream.delay),
                    jitter_buffer_target_ms: average_ms(|stream| stream.target_delay),
                    jitter_buffer_minimum_ms: average_ms(|stream| stream.minimum_delay),
                    concealed_samples_total: current.concealed_samples,
                    silent_concealed_samples_total: current.silent_concealed_samples,
                    inserted_samples_for_deceleration_total: current.inserted_samples,
                    removed_samples_for_acceleration_total: current.removed_samples,
                    concealment_events_total: current.concealment_events,
                };
                self.streams.insert(key, current);
                report
            })
            .collect();
        let publisher_webrtc_rtt_ms = publisher.iter().find_map(|stat| match stat {
            RtcStats::RemoteInboundRtp(stats)
                if stats.stream.kind == "audio"
                    && stats.remote_inbound.round_trip_time_measurements > 0 =>
            {
                seconds_to_ms(stats.remote_inbound.round_trip_time)
            }
            _ => None,
        });
        RtcAudioStats {
            inbound_audio,
            inbound_audio_truncated: inbound.next().is_some(),
            publisher_webrtc_rtt_ms,
        }
    }
}

fn seconds_to_ms(seconds: f64) -> Option<f64> {
    let ms = seconds * 1000.0;
    (ms.is_finite() && ms >= 0.0).then_some(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_error_export_preserves_status_and_omits_private_details() {
        let diagnostics = Diagnostics::default();
        let call = ConnectingCall::begin(&diagnostics).finish();
        let error = super::super::devices::select("1:private-device", true).unwrap_err();
        call.status(VoiceState::DeviceError {
            direction: error.direction,
            stage: error.stage,
        });
        let directory = tempfile::tempdir().unwrap();
        let path = diagnostics.export(directory.path()).unwrap();
        let document: serde_json::Value =
            serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
        let events = &document["events"];
        assert_eq!(events[0]["data"]["state"], "connecting");
        let data = &events[1]["data"];
        assert_eq!(data["kind"], "status");
        assert_eq!(data["state"], "device_error");
        assert_eq!(data["direction"], "input");
        assert_eq!(data["stage"], "legacy_selection");
        assert!(!document.to_string().contains("private-device"));
        assert!(!document.to_string().contains(&error.message));
    }

    fn samples(diagnostics: &Diagnostics) -> Vec<serde_json::Value> {
        let directory = tempfile::tempdir().unwrap();
        let path = diagnostics.export(directory.path()).unwrap();
        let document: serde_json::Value =
            serde_json::from_reader(std::fs::File::open(path).unwrap()).unwrap();
        document["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["category"] == "voice" && event["data"]["kind"] == "sample")
            .map(|event| event["data"].clone())
            .collect()
    }

    #[tokio::test]
    async fn drains_local_windows_while_rtc_is_pending() {
        let diagnostics = Diagnostics::default();
        let call = ConnectingCall::begin(&diagnostics).finish();
        let capture = CaptureTiming::default();
        let (tick, mut ticks) = tokio::sync::mpsc::unbounded_channel();
        let ticks = futures_util::stream::poll_fn(move |cx| ticks.poll_recv(cx));
        let (finish_stats, stats) = tokio::sync::oneshot::channel();
        let mut stats = Some(stats);
        let mut sampler = Box::pin(call.sample_with(
            ticks,
            || ConnectionState::Connected,
            || {
                let result = stats.take();
                async move {
                    match result {
                        Some(result) => result.await.unwrap(),
                        None => std::future::pending::<Result<SessionStats, ()>>().await,
                    }
                }
            },
            || (None, capture.sample(), None),
        ));
        let start = Instant::now();
        tick.send(start).unwrap();
        assert!(futures_util::poll!(&mut sampler).is_pending());

        capture.record(Duration::ZERO, Duration::ZERO, Duration::ZERO);
        tick.send(start + SAMPLE_INTERVAL).unwrap();
        assert!(futures_util::poll!(&mut sampler).is_pending());
        let local = samples(&diagnostics);
        assert_eq!(local.len(), 1);
        assert_eq!(local[0]["capture"]["submitted_frames"], 1);
        assert!(local[0]["rtc"].is_null());

        finish_stats
            .send(Ok(report_at(10, 100, 2.0, 1_000_000)))
            .unwrap();
        tick.send(start + 2 * SAMPLE_INTERVAL).unwrap();
        assert!(futures_util::poll!(&mut sampler).is_pending());
        let local = samples(&diagnostics);
        assert_eq!(local.len(), 2);
        assert!(local[1]["capture"].is_null());
        assert_eq!(
            local[1]["rtc"]["inbound_audio"][0]["packets_received_total"],
            10
        );
    }

    #[tokio::test]
    async fn pcm_window_covers_skipped_drains() {
        let diagnostics = Diagnostics::default();
        let call = ConnectingCall::begin(&diagnostics).finish();
        let (tick, mut ticks) = tokio::sync::mpsc::unbounded_channel();
        let ticks = futures_util::stream::poll_fn(move |cx| ticks.poll_recv(cx));
        let pcm_ready = std::cell::Cell::new(false);
        let mut sampler = Box::pin(call.sample_with(
            ticks,
            || ConnectionState::Connected,
            std::future::pending::<Result<SessionStats, ()>>,
            || (pcm_ready.get().then(PcmStats::default), None, None),
        ));
        let start = Instant::now();
        for (index, ready) in (0..).zip([false, false, true, false, true]) {
            pcm_ready.set(ready);
            tick.send(start + index * SAMPLE_INTERVAL).unwrap();
            assert!(futures_util::poll!(&mut sampler).is_pending());
        }

        let local = samples(&diagnostics);
        let pcm_windows: Vec<_> = local
            .iter()
            .map(|sample| sample["pcm_window_ms"].clone())
            .collect();
        assert_eq!(
            pcm_windows,
            [
                serde_json::Value::Null,
                4000.into(),
                serde_json::Value::Null,
                4000.into()
            ]
        );
        assert!(local.iter().all(|sample| sample["local_window_ms"] == 2000));
    }

    #[tokio::test]
    async fn rtc_keeps_the_last_good_baseline_after_error_and_timeout() {
        let diagnostics = Diagnostics::default();
        let call = ConnectingCall::begin(&diagnostics).finish();
        let (tick, mut ticks) = tokio::sync::mpsc::unbounded_channel();
        let ticks = futures_util::stream::poll_fn(move |cx| ticks.poll_recv(cx));
        let mut results = [
            Some(Ok(report_at(10, 100, 2.0, 1_000_000))),
            Some(Err(())),
            None,
            Some(Ok(report_at(30, 300, 8.0, 7_000_000))),
        ]
        .into_iter();
        let mut sampler = Box::pin(call.sample_with(
            ticks,
            || ConnectionState::Connected,
            || {
                let result = results.next().flatten();
                async move {
                    match result {
                        Some(result) => result,
                        None => std::future::pending().await,
                    }
                }
            },
            || (None, None, None),
        ));

        let start = Instant::now();
        tick.send(start).unwrap();
        assert!(futures_util::poll!(&mut sampler).is_pending());
        for index in 1..=4 {
            if index == 3 {
                tokio::time::sleep(SAMPLE_INTERVAL).await;
            }
            tick.send(start + index * SAMPLE_INTERVAL).unwrap();
            assert!(futures_util::poll!(&mut sampler).is_pending());
        }

        let local = samples(&diagnostics);
        assert_eq!(local.len(), 4);
        assert_eq!(local[0]["rtc_poll"]["status"], "success");
        assert_eq!(local[1]["rtc_poll"]["status"], "error");
        assert!(local[1]["rtc"].is_null());
        assert_eq!(local[2]["rtc_poll"]["status"], "timeout");
        assert!(local[2]["rtc"].is_null());
        assert_eq!(local[3]["rtc_poll"]["status"], "success");
        assert_eq!(
            local[3]["rtc"]["inbound_audio"][0]["stream_id"],
            local[0]["rtc"]["inbound_audio"][0]["stream_id"]
        );
        assert_eq!(
            local[3]["rtc"]["inbound_audio"][0]["delta_window_ms"],
            6000.0
        );
        assert_eq!(
            local[3]["rtc"]["inbound_audio"][0]["jitter_buffer_residence_ms"],
            30.0
        );
    }

    #[tokio::test]
    async fn rtc_discards_old_requests_on_reconnect_and_disconnect() {
        let diagnostics = Diagnostics::default();
        let call = ConnectingCall::begin(&diagnostics).finish();
        let (tick, mut ticks) = tokio::sync::mpsc::unbounded_channel();
        let ticks = futures_util::stream::poll_fn(move |cx| ticks.poll_recv(cx));
        let (complete_old, old) = tokio::sync::oneshot::channel::<Result<SessionStats, ()>>();
        let (complete_final, final_report) = tokio::sync::oneshot::channel();
        let (first, initial) = tokio::sync::oneshot::channel();
        let (complete_new, new) = tokio::sync::oneshot::channel();
        first.send(Ok(report_at(10, 100, 2.0, 1_000_000))).unwrap();
        let mut results = [initial, old, new, final_report].into_iter();
        let mut sampler = Box::pin(call.sample_with(
            ticks,
            || ConnectionState::Connected,
            || {
                let result = results.next().unwrap();
                async move { result.await.unwrap() }
            },
            || (None, None, None),
        ));

        let start = Instant::now();
        tick.send(start).unwrap();
        tick.send(start + SAMPLE_INTERVAL).unwrap();
        assert!(futures_util::poll!(&mut sampler).is_pending());
        call.status(VoiceState::Reconnecting);
        call.status(VoiceState::Reconnected);
        complete_old
            .send(Ok(report_at(20, 200, 4.0, 3_000_000)))
            .unwrap();
        tick.send(start + 2 * SAMPLE_INTERVAL).unwrap();
        assert!(futures_util::poll!(&mut sampler).is_pending());

        complete_new
            .send(Ok(report_at(30, 300, 6.0, 5_000_000)))
            .unwrap();
        tick.send(start + 3 * SAMPLE_INTERVAL).unwrap();
        assert!(futures_util::poll!(&mut sampler).is_pending());
        call.status(VoiceState::Disconnected);
        complete_final
            .send(Ok(report_at(40, 400, 8.0, 7_000_000)))
            .unwrap();
        tick.send(start + 4 * SAMPLE_INTERVAL).unwrap();
        assert!(futures_util::poll!(&mut sampler).is_ready());

        let local = samples(&diagnostics);
        assert_eq!(local.len(), 3);
        assert!(local[1]["rtc"].is_null());
        assert!(local[1]["rtc_poll"].is_null());
        assert_ne!(
            local[2]["rtc"]["inbound_audio"][0]["stream_id"],
            local[0]["rtc"]["inbound_audio"][0]["stream_id"]
        );
        assert_eq!(
            local[2]["rtc"]["inbound_audio"][0]["packets_received_total"],
            30
        );
        assert!(local[2]["rtc"]["inbound_audio"][0]["delta_window_ms"].is_null());
    }

    #[test]
    fn reports_playback_callback_metrics_per_sampling_window() {
        let playback = PlaybackTiming::default();
        playback.record(
            None,
            Duration::from_micros(40),
            480,
            48_000,
            MixerTiming {
                lock_count: 1,
                total_wait_us: 5,
                max_wait_us: 5,
            },
        );
        playback.record(
            Some(Duration::from_millis(12)),
            Duration::from_micros(20_100),
            960,
            48_000,
            MixerTiming {
                lock_count: 2,
                total_wait_us: 17,
                max_wait_us: 12,
            },
        );
        let stats = serde_json::to_value(playback.sample()).unwrap();
        assert_eq!(
            stats,
            serde_json::json!({
                "callback_count": 2,
                "callback_interval_count": 1,
                "callback_interval_us_total": 12000,
                "max_callback_interval_us": 12000,
                "callback_duration_us_total": 20140,
                "max_callback_duration_us": 20100,
                "callback_over_budget_count": 1,
                "callback_duration_p95_us": 20100,
                "callback_duration_p99_us": 20100,
                "mixer_lock_count": 3,
                "mixer_wait_us_total": 22,
                "max_mixer_wait_us": 12,
                "max_callback_mixer_wait_us": 17,
                "callback_mixer_wait_p95_us": 17,
                "callback_mixer_wait_p99_us": 17,
                "max_callback_frames": 960,
                "skipped_callbacks": 0
            })
        );
        assert!(playback.sample().is_none());
    }

    #[test]
    fn timing_percentiles_use_bounded_buckets_and_preserve_tail_maximum() {
        let mut timing = TimingHistogram::default();
        assert_eq!(timing.percentile(0, 95, 0), None);
        for _ in 0..99 {
            timing.record(40);
        }
        timing.record(900_000);
        assert_eq!(timing.percentile(100, 95, 900_000), Some(63));
        assert_eq!(timing.percentile(100, 100, 900_000), Some(900_000));
    }

    #[test]
    fn capture_intervals_sample_successful_sdk_submissions_and_reset() {
        let capture = CaptureTiming::default();
        assert!(capture.sample().is_none());
        for _ in 0..99 {
            capture.record(
                Duration::from_micros(100),
                Duration::from_millis(20),
                Duration::from_micros(30),
            );
        }
        capture.record(
            Duration::from_millis(10),
            Duration::from_millis(30),
            Duration::from_millis(2),
        );
        let stats = capture.sample().unwrap();
        assert_eq!(stats.submitted_frames, 100);
        assert_eq!(stats.input_callback_to_worker.p99_us, 127);
        assert_eq!(stats.first_sample_to_sdk.max_us, 30_000);
        assert_eq!(stats.sdk_submission.max_us, 2_000);
        assert!(capture.sample().is_none());
    }

    fn inbound(ssrc: u32, packets: u64, emitted: u64, delay: f64) -> RtcStats {
        serde_json::from_value(serde_json::json!({
            "type": "inbound-rtp",
            "id": "sdk-stat-identifier",
            "trackIdentifier": "private-track-name",
            "transportId": "private-transport-identifier",
            "kind": "audio",
            "ssrc": ssrc,
            "packetsReceived": packets,
            "packetsLost": -1,
            "jitter": 0.005,
            "jitterBufferEmittedCount": emitted,
            "jitterBufferDelay": delay,
            "jitterBufferTargetDelay": emitted as f64 * 0.05,
            "jitterBufferMinimumDelay": emitted as f64 * 0.02,
            "concealedSamples": 24,
            "silentConcealedSamples": 8,
            "insertedSamplesForDeceleration": 60,
            "removedSamplesForAcceleration": 20,
            "concealmentEvents": 1,
        }))
        .unwrap()
    }

    fn report_at(packets: u64, emitted: u64, delay: f64, timestamp: i64) -> SessionStats {
        let mut stat = inbound(123, packets, emitted, delay);
        let RtcStats::InboundRtp(inbound) = &mut stat else {
            unreachable!()
        };
        inbound.rtc.timestamp = timestamp;
        SessionStats {
            publisher_stats: vec![],
            subscriber_stats: vec![stat],
        }
    }

    #[test]
    fn exports_allowlisted_statistics_and_interval_jitter_buffer_residence() {
        let mut tracker = RtcStatsTracker::default();
        let first = tracker.sample(&[], vec![inbound(98765, 10, 100, 2.0)]);
        assert_eq!(first.inbound_audio[0].jitter_buffer_residence_ms, None);

        let second = tracker.sample(&[], vec![inbound(98765, 30, 300, 8.0)]);
        let stream = &second.inbound_audio[0];
        assert_eq!(stream.stream_id, first.inbound_audio[0].stream_id);
        assert_eq!(stream.jitter_buffer_residence_ms, Some(30.0));
        assert_eq!(
            serde_json::to_value(stream).unwrap(),
            serde_json::json!({
                "stream_id": 1,
                "delta_window_ms": null,
                "packets_received_total": 30,
                "packets_lost_total": -1,
                "jitter_ms": 5.0,
                "jitter_buffer_residence_ms": 30.0,
                "jitter_buffer_target_ms": 50.0,
                "jitter_buffer_minimum_ms": 20.0,
                "concealed_samples_total": 24,
                "silent_concealed_samples_total": 8,
                "inserted_samples_for_deceleration_total": 60,
                "removed_samples_for_acceleration_total": 20,
                "concealment_events_total": 1,
            })
        );
    }

    #[test]
    fn reset_missing_and_replaced_streams_start_new_baselines() {
        let mut tracker = RtcStatsTracker::default();
        let first = tracker.sample(&[], vec![inbound(1, 10, 100, 2.0)]);
        let reset = tracker.sample(&[], vec![inbound(1, 2, 10, 0.2)]);
        let replaced = tracker.sample(&[], vec![inbound(2, 40, 400, 8.0)]);
        tracker.sample(&[], vec![]);
        let returned = tracker.sample(&[], vec![inbound(2, 50, 500, 10.0)]);
        for (index, sample) in [first, reset, replaced, returned].iter().enumerate() {
            let stream = &sample.inbound_audio[0];
            assert_eq!(stream.stream_id, (index + 1) as u64);
            assert_eq!(stream.jitter_buffer_residence_ms, None);
        }
    }

    #[test]
    fn caps_audio_streams_and_reports_publisher_rtt_only_after_measurement() {
        let mut tracker = RtcStatsTracker::default();
        let publisher = [
            ("video", 1, 0.300),
            ("audio", 0, 0.120),
            ("audio", 2, 0.020),
        ]
        .map(|(kind, measurements, rtt)| {
            serde_json::from_value(serde_json::json!({
                "type": "remote-inbound-rtp",
                "kind": kind,
                "roundTripTime": rtt,
                "roundTripTimeMeasurements": measurements,
            }))
            .unwrap()
        });
        let streams = (0..MAX_INBOUND_AUDIO_STREAMS + 1)
            .map(|index| inbound(index as u32, 10, 100, 2.0))
            .collect();
        let report = tracker.sample(&publisher, streams);
        assert_eq!(report.inbound_audio.len(), MAX_INBOUND_AUDIO_STREAMS);
        assert_eq!(tracker.streams.len(), MAX_INBOUND_AUDIO_STREAMS);
        assert!(report.inbound_audio_truncated);
        assert_eq!(report.publisher_webrtc_rtt_ms, Some(20.0));
    }
}

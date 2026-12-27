mod audio;
mod devices;
mod diagnostics;
#[cfg(test)]
mod scenario_playback;

pub(crate) use diagnostics::VoiceEvent;
#[cfg(test)]
pub(crate) use scenario_playback::ScenarioPlayback;

use cpal::traits::StreamTrait;
use futures_util::StreamExt;
use livekit::{
    prelude::*,
    webrtc::{
        audio_source::{native::NativeAudioSource, AudioSourceOptions},
        audio_stream::native::{NativeAudioStream, NativeAudioStreamOptions},
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter};
use tokio::{
    sync::{mpsc, oneshot, watch, Mutex as AsyncMutex, MutexGuard, Notify, OwnedMutexGuard},
    task::JoinHandle,
};

use crate::diagnostics::Diagnostics;
use audio::{AudioIo, CallAudio, CaptureControl, PreparedAudioIo, BLOCK, RATE};
pub use devices::AudioDevices;
use devices::{DeviceDirection, DeviceError, DeviceStage};
use diagnostics::{
    CallDiagnostics, CaptureTiming, ConnectingCall, PcmResidenceWindow, PcmStats, PlaybackTiming,
    VoiceState,
};

// Decoded WebRTC sink frames are typically 10 ms each.
const SDK_PCM_QUEUE_FRAMES: usize = 3;
const NORMAL_PLAYOUT_SAMPLES: usize = 4 * BLOCK;
const MIN_PCM_QUEUE_SAMPLES: usize = 6 * BLOCK;
const NORMAL_PCM_MAX_AGE: Duration = Duration::from_millis(80);
const PLAYOUT_PAUSE_MARGIN: Duration = Duration::from_millis(20);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AudioSettings {
    pub mode: String,
    pub muted: bool,
    pub threshold: u16,
    pub input_gain: u16,
    pub output_gain: u16,
    pub output_muted: bool,
    pub noise_suppression: bool,
    pub echo_cancellation: bool,
    pub input_device: String,
    pub output_device: String,
    pub shortcut: String,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            mode: "open".into(),
            muted: false,
            threshold: 40,
            input_gain: 100,
            output_gain: 100,
            output_muted: false,
            noise_suppression: true,
            echo_cancellation: true,
            input_device: String::new(),
            output_device: String::new(),
            shortcut: "F8".into(),
        }
    }
}

impl AudioSettings {
    fn same_devices(&self, other: &Self) -> bool {
        self.input_device == other.input_device && self.output_device == other.output_device
    }

    fn playback_gain(&self) -> f32 {
        if self.output_muted {
            0.0
        } else {
            f32::from(self.output_gain) / 100.0
        }
    }

    fn speaker_preview_target(&self, expected_gain: u16) -> Option<(&str, f32)> {
        let gain = self.playback_gain();
        (gain != 0.0 && self.output_gain == expected_gain)
            .then_some((self.output_device.as_str(), gain))
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerGain {
    pub volume: u16,
    pub muted: bool,
}

impl Default for PeerGain {
    fn default() -> Self {
        Self {
            volume: 100,
            muted: false,
        }
    }
}

struct Task(JoinHandle<()>);
impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct VoiceTrack {
    player: String,
    gain: f32,
    samples: VecDeque<i16>,
    batches: VecDeque<PcmBatch>,
    _pump: Task,
}

struct PcmBatch {
    ready_at: Instant,
    enqueued_at: Instant,
    samples: usize,
}

impl VoiceTrack {
    fn expired_samples(&self, cutoff: Instant) -> usize {
        self.batches
            .iter()
            .take_while(|batch| batch.ready_at < cutoff)
            .map(|batch| batch.samples)
            .sum()
    }

    fn advance_pcm_batches(&mut self, mut samples: usize, mut consume: impl FnMut(usize, Instant)) {
        while samples != 0 {
            let batch = self.batches.front_mut().unwrap();
            let count = samples.min(batch.samples);
            consume(count, batch.enqueued_at);
            samples -= count;
            batch.samples -= count;
            if batch.samples == 0 {
                self.batches.pop_front();
            }
        }
    }
}

#[derive(Default)]
struct Mixer {
    tracks: HashMap<TrackSid, VoiceTrack>,
    peers: HashMap<String, PeerGain>,
    callback_samples: usize,
    last_playout_callback: Option<Instant>,
    playout_cutoff: Option<Instant>,
    pcm_stats: PcmStats,
    pcm_residence: PcmResidenceWindow,
}

impl Mixer {
    fn gain(&self, player: &str) -> f32 {
        let pref = self.peers.get(player).copied().unwrap_or_default();
        if pref.muted {
            0.0
        } else {
            f32::from(pref.volume) / 100.0
        }
    }

    fn set_peer_gain(&mut self, id: String, gain: PeerGain) {
        self.peers.insert(id.clone(), gain);
        let scale = self.gain(&id);
        for track in self.tracks.values_mut().filter(|track| track.player == id) {
            track.gain = scale;
        }
    }

    fn playout_limit(&self) -> usize {
        // Keep at most 40 ms on typical devices. A longer device callback
        // needs enough PCM for its full request plus one incoming sink frame.
        NORMAL_PLAYOUT_SAMPLES.max(self.callback_samples.saturating_add(BLOCK))
    }

    fn pcm_queue_capacity(&self) -> usize {
        MIN_PCM_QUEUE_SAMPLES.max(self.playout_limit())
    }

    fn mix_block(
        &mut self,
        output: &mut [f32],
        muted: bool,
        callback_samples: Option<usize>,
        mixed_at: Instant,
    ) {
        let limit = if let Some(callback_samples) = callback_samples {
            // Allow for either device callback size when the request changes.
            let expected_interval = Duration::from_micros(
                self.callback_samples.max(callback_samples) as u64 * 1_000_000 / u64::from(RATE),
            );
            let resumed = self
                .last_playout_callback
                .replace(mixed_at)
                .is_some_and(|previous| {
                    mixed_at - previous > expected_interval + PLAYOUT_PAUSE_MARGIN
                });
            self.callback_samples = callback_samples;
            // After a pause, shorten the backlog once and keep two sink frames
            // of headroom for short callbacks. Longer buffers keep their usual limit.
            let normal_limit = self.playout_limit();
            let limit = if resumed {
                normal_limit.min(callback_samples.saturating_add(2 * BLOCK))
            } else {
                normal_limit
            };
            // Leave a full callback's worth of time on devices with longer buffers.
            let max_age = NORMAL_PCM_MAX_AGE.max(Duration::from_micros(
                (limit + BLOCK) as u64 * 1_000_000 / u64::from(RATE),
            ));
            self.playout_cutoff = mixed_at.checked_sub(max_age);
            limit
        } else {
            // Only trim queue depth once. PCM can arrive between mix blocks,
            // so apply the same age cutoff throughout this device callback.
            usize::MAX
        };
        let cutoff = self.playout_cutoff;
        output.fill(0.0);
        for track in self.tracks.values_mut() {
            let expired = cutoff.map_or(0, |cutoff| track.expired_samples(cutoff));
            let stale = track.samples.len().saturating_sub(limit).max(expired);
            let count = (track.samples.len() - stale).min(output.len());
            let audible = !muted && track.gain != 0.0;
            track.advance_pcm_batches(stale, |_, _| {});
            track.advance_pcm_batches(count, |samples, enqueued_at| {
                if audible {
                    self.pcm_residence.record(mixed_at - enqueued_at, samples);
                }
            });
            let queued = track.samples.drain(..stale + count);
            self.pcm_stats.trimmed_samples_total += stale as u64;
            self.pcm_stats.expired_samples_total += expired as u64;
            if audible {
                self.pcm_stats.unfilled_track_samples_total += (output.len() - count) as u64;
                for (mixed, sample) in output.iter_mut().zip(queued.skip(stale)) {
                    *mixed += f32::from(sample) * track.gain;
                }
            }
        }
    }

    fn push_remote_pcm(
        &mut self,
        sid: &TrackSid,
        samples: &[i16],
        ready_at: Instant,
        enqueued_at: Instant,
    ) -> bool {
        let limit = self.pcm_queue_capacity();
        let Some(track) = self.tracks.get_mut(sid) else {
            return false;
        };
        let skipped_input = samples.len().saturating_sub(limit);
        let samples = &samples[skipped_input..];
        let stale = track.samples.len().saturating_sub(limit - samples.len());
        track.samples.drain(..stale);
        track.advance_pcm_batches(stale, |_, _| {});
        track.samples.extend(samples.iter().copied());
        if !samples.is_empty() {
            track.batches.push_back(PcmBatch {
                ready_at,
                enqueued_at,
                samples: samples.len(),
            });
            let wait_us = enqueued_at.duration_since(ready_at).as_micros() as u64;
            self.pcm_stats.max_enqueue_lock_wait_us =
                self.pcm_stats.max_enqueue_lock_wait_us.max(wait_us);
        }
        self.pcm_stats.trimmed_samples_total += (skipped_input + stale) as u64;
        self.pcm_stats.peak_track_queue_samples = self
            .pcm_stats
            .peak_track_queue_samples
            .max(track.samples.len());
        true
    }

    fn sample_pcm(&mut self) -> PcmStats {
        let depth = self
            .tracks
            .values()
            .map(|track| track.samples.len())
            .max()
            .unwrap_or(0);
        let mut sample = self.pcm_stats;
        sample.peak_track_queue_samples = sample.peak_track_queue_samples.max(depth);
        sample.enqueue_to_mix = self.pcm_residence.sample();
        self.pcm_stats.peak_track_queue_samples = depth;
        self.pcm_stats.max_enqueue_lock_wait_us = 0;
        sample
    }

    fn begin_call(&mut self) {
        self.last_playout_callback = None;
        self.playout_cutoff = None;
        self.pcm_stats = PcmStats::default();
        self.pcm_residence = PcmResidenceWindow::default();
    }
}

fn status(app: &AppHandle, state: &str, message: Option<&str>) {
    let _ = app.emit(
        "voice-status",
        serde_json::json!({ "state":state, "message":message }),
    );
}

fn preview_status(app: &AppHandle, error: &str) {
    let _ = app.emit("voice-preview-error", error);
}

fn silence(app: &AppHandle) {
    let _ = app.emit("speakers", Vec::<String>::new());
    let _ = app.emit("voice-level", serde_json::json!({"level":0}));
}

struct Session {
    room: Arc<Room>,
    devices: Arc<CallDevices>,
    configure: mpsc::Sender<ConfigureDevices>,
    stop_devices: watch::Sender<Option<StopDevices>>,
    recovery: JoinHandle<()>,
    events: Task,
    diagnostics: CallDiagnostics,
}

#[derive(Clone, Copy)]
enum StopDevices {
    Stop,
    ResumePreview,
}

struct ConfigureDevices {
    revision: u64,
    previous: AudioSettings,
    requested: AudioSettings,
    complete: oneshot::Sender<Result<ReadyCall, String>>,
}

type ConfigureResult = oneshot::Receiver<Result<ReadyCall, String>>;

struct ReadyCall {
    // On abort let the live mic resume before WASAPI joins the candidate threads.
    _source: OwnedMutexGuard<NativeAudioSource>,
    opened: PreparedAudioIo,
    room: Arc<Room>,
    devices: Arc<CallDevices>,
    stopped: watch::Receiver<Option<StopDevices>>,
    diagnostics: CallDiagnostics,
    _handoff: OwnedMutexGuard<()>,
}

#[derive(Default)]
struct CallDevices {
    current: Mutex<CurrentDevices>,
    changed: Arc<Notify>,
}

#[derive(Default)]
struct CurrentDevices {
    io: Option<AudioIo>,
    error: Option<DeviceError>,
    stopping: bool,
    pending: Option<u64>,
}

impl CurrentDevices {
    fn owns_input(&self) -> bool {
        self.io.is_some() || self.stopping
    }

    fn is_requested(&self, revision: Option<u64>) -> bool {
        self.pending == revision
    }

    fn take_io(&mut self) -> Option<AudioIo> {
        let old = self.io.take();
        self.stopping = old.is_some();
        old
    }

    fn queue_switch(
        &mut self,
        configure: &mpsc::Sender<ConfigureDevices>,
        previous: AudioSettings,
        requested: AudioSettings,
    ) -> Result<ConfigureResult, String> {
        let (complete, response) = oneshot::channel();
        let revision = self.pending.unwrap_or(0).wrapping_add(1);
        configure
            .try_send(ConfigureDevices {
                revision,
                previous,
                requested,
                complete,
            })
            .map_err(|_| "声音设备正在切换，请稍后重试".to_owned())?;
        self.pending = Some(revision);
        Ok(response)
    }
}

#[derive(Debug, PartialEq)]
enum DeviceReadiness {
    Starting,
    Ready,
    Failed {
        direction: DeviceDirection,
        stage: DeviceStage,
        input_active: bool,
    },
}

impl DeviceReadiness {
    fn from_status(
        reopen_error: Option<&DeviceError>,
        stream_error: Option<DeviceError>,
        active: bool,
    ) -> Self {
        // A failed replacement can report a different direction than the installed stream.
        if let Some(error) = reopen_error.or(stream_error.as_ref()) {
            let input_active = active
                && stream_error
                    .as_ref()
                    .is_none_or(|fault| fault.direction == DeviceDirection::Output);
            Self::Failed {
                direction: error.direction,
                stage: error.stage,
                input_active,
            }
        } else if active {
            Self::Ready
        } else {
            Self::Starting
        }
    }

    fn needs_retry(&self) -> bool {
        match self {
            Self::Starting => true,
            Self::Ready => false,
            Self::Failed { stage, .. } => !matches!(
                stage,
                DeviceStage::LegacySelection | DeviceStage::InvalidSelection
            ),
        }
    }
}

impl CallDevices {
    fn readiness(&self) -> DeviceReadiness {
        let current = self.current.lock().unwrap();
        DeviceReadiness::from_status(
            current.error.as_ref(),
            current.io.as_ref().and_then(AudioIo::failure),
            current.io.as_ref().is_some_and(AudioIo::active),
        )
    }

    fn stop(&self, stopped: &watch::Sender<Option<StopDevices>>, end: StopDevices) {
        let current = self.current.lock().unwrap();
        stopped.send_if_modified(|stop| {
            if stop.is_none()
                || matches!(
                    (*stop, end),
                    (Some(StopDevices::ResumePreview), StopDevices::Stop)
                )
            {
                *stop = Some(end);
                true
            } else {
                false
            }
        });
        if let Some(io) = current.io.as_ref() {
            io.deactivate();
        }
    }
}

fn call_is_active(state: ConnectionState) -> bool {
    state != ConnectionState::Disconnected
}

fn call_owns_input(state: ConnectionState, has_io: bool) -> bool {
    call_is_active(state) || has_io
}

#[derive(Default)]
struct Preview {
    requested: bool,
    input: Option<AudioIo>,
}

impl Preview {
    fn needs_input_change(&self, in_call: bool, input_changed: bool) -> bool {
        self.requested
            && !in_call
            && (input_changed || self.input.as_ref().is_some_and(AudioIo::failed))
    }
}

struct SpeakerPreviewGuard<'a>(&'a Mutex<Option<cpal::Stream>>);

impl Drop for SpeakerPreviewGuard<'_> {
    fn drop(&mut self) {
        stop_speaker_preview(self.0);
    }
}

fn stop_speaker_preview(stream: &Mutex<Option<cpal::Stream>>) {
    let stopped = stream.lock().unwrap().take();
    drop(stopped);
}

struct UninstalledRoom<'a> {
    room: Option<Arc<Room>>,
    closing: &'a mut Option<ClosingRoom>,
}

impl Drop for UninstalledRoom<'_> {
    fn drop(&mut self) {
        if let Some(room) = self.room.take() {
            *self.closing = Some(ClosingRoom::new(room));
        }
    }
}

struct ClosingRoom {
    audio: Option<JoinHandle<()>>,
    signaling: JoinHandle<()>,
}

impl ClosingRoom {
    fn new(room: Arc<Room>) -> Self {
        Self {
            audio: None,
            signaling: tokio::spawn(async move {
                let _ = room.close().await;
            }),
        }
    }
}

async fn wait_for_audio_close(closing: &mut Option<ClosingRoom>) {
    if let Some(closing) = closing.as_mut() {
        if let Some(audio) = closing.audio.as_mut() {
            let _ = audio.await;
            closing.audio.take();
        }
    }
}

async fn wait_for_room_close(closing: &mut Option<ClosingRoom>) {
    if let Some(room) = closing.as_mut() {
        let _ = tokio::time::timeout(Duration::from_secs(4), &mut room.signaling).await;
        closing.take();
    }
}

#[derive(Clone)]
struct AudioControls {
    app: AppHandle,
    preview: Arc<Mutex<Preview>>,
    speaker_stream: Arc<Mutex<Option<cpal::Stream>>>,
    speaker_handoff: Arc<AsyncMutex<()>>,
    settings: watch::Sender<AudioSettings>,
    capture_control: Arc<CaptureControl>,
    mix: Arc<Mutex<Mixer>>,
}

impl AudioControls {
    fn prepare_io(
        &self,
        settings: &AudioSettings,
        call: Option<&CallAudio>,
        call_changed: Option<Arc<Notify>>,
    ) -> Result<PreparedAudioIo, DeviceError> {
        PreparedAudioIo::open(
            &self.app,
            settings,
            self.settings.subscribe(),
            self.capture_control.clone(),
            self.mix.clone(),
            call.cloned(),
            call_changed,
        )
    }

    fn apply_settings(&self, previous: &AudioSettings, settings: AudioSettings) {
        self.capture_control.configure(
            &settings,
            previous.mode != settings.mode || previous.shortcut != settings.shortcut,
        );
        self.settings.send_replace(settings);
    }

    fn take_preview_for_call(&self) -> Option<AudioIo> {
        self.preview.lock().unwrap().input.take()
    }

    async fn resume_preview(&self) -> Result<(), String> {
        {
            let preview = self.preview.lock().unwrap();
            if !preview.requested || preview.input.as_ref().is_some_and(|io| !io.failed()) {
                return Ok(());
            }
        }
        let prefs = self.settings.borrow().clone();
        let input = self.prepare_preview(&prefs).await;
        let mut preview = self.preview.lock().unwrap();
        if preview.requested
            && preview.input.as_ref().is_none_or(AudioIo::failed)
            && self.settings.borrow().input_device == prefs.input_device
        {
            self.install_preview(&mut preview, input?);
        }
        Ok(())
    }

    async fn prepare_preview(&self, prefs: &AudioSettings) -> Result<PreparedAudioIo, String> {
        let audio = self.clone();
        let prefs = prefs.clone();
        let input = tokio::task::spawn_blocking(move || -> Result<_, String> {
            let input = audio.prepare_io(&prefs, None, None)?;
            input.start()?;
            Ok(input)
        })
        .await
        .map_err(|error| format!("麦克风准备失败：{error}"))??;
        input.ready().await?;
        Ok(input)
    }

    fn install_preview(&self, preview: &mut Preview, input: PreparedAudioIo) {
        retire_io(preview.input.take());
        preview_status(&self.app, "");
        preview.input = Some(input.activate_preview());
    }
}

fn retire_io(old: Option<AudioIo>) {
    if let Some(old) = old {
        old.deactivate();
        tokio::spawn(old.stop());
    }
}

struct DeviceRecovery {
    audio: AudioControls,
    devices: Arc<CallDevices>,
    room: Arc<Room>,
    call: CallAudio,
    diagnostics: CallDiagnostics,
}

impl DeviceRecovery {
    async fn run(
        self,
        mut requests: mpsc::Receiver<ConfigureDevices>,
        mut stopped: watch::Receiver<Option<StopDevices>>,
    ) {
        let mut retry = tokio::time::interval(Duration::from_secs(2));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while stopped.borrow().is_none() {
            let request = tokio::select! {
                biased;
                _ = stopped.changed() => break,
                request = requests.recv() => match request {
                    Some(request) => Some(request),
                    None => break,
                },
                _ = retry.tick() => None,
            };
            if request.is_none() && !self.devices.readiness().needs_retry() {
                continue;
            }
            let result = self.prepare(request.as_ref(), &mut stopped).await;
            if let Some(request) = request {
                let mut current = self.devices.current.lock().unwrap();
                if current.is_requested(Some(request.revision)) {
                    current.pending = None;
                }
                drop(current);
                if let Err(error) = &result {
                    self.diagnostics
                        .status(VoiceState::DeviceConfigurationFailed {
                            direction: error.direction,
                            stage: error.stage,
                        });
                }
                let _ = request
                    .complete
                    .send(result.map_err(String::from).and_then(|ready| {
                        ready.ok_or_else(|| "声音设置变更已取消，请重试".to_owned())
                    }));
            } else if let Err(error) = result {
                let mut current = self.devices.current.lock().unwrap();
                if current.io.as_ref().is_none_or(AudioIo::failed) {
                    current.error = Some(error);
                }
            }
            self.devices.changed.notify_one();
        }
        let old = self.devices.current.lock().unwrap().take_io();
        self.stop_current(old).await;
        let resume_preview = matches!(*stopped.borrow(), Some(StopDevices::ResumePreview));
        if resume_preview {
            if let Err(error) = self.audio.resume_preview().await {
                preview_status(&self.audio.app, &error);
            }
        }
    }

    fn is_current(
        &self,
        request: Option<&ConfigureDevices>,
        opened_for: &AudioSettings,
        stopped: &watch::Receiver<Option<StopDevices>>,
        current: &CurrentDevices,
    ) -> bool {
        let settings = self.audio.settings.borrow();
        stopped.borrow().is_none()
            && call_is_active(self.room.connection_state())
            && current.is_requested(request.map(|request| request.revision))
            && request.map_or_else(
                || settings.same_devices(opened_for),
                |request| !request.complete.is_closed() && *settings == request.previous,
            )
    }

    fn can_replace(
        &self,
        request: Option<&ConfigureDevices>,
        settings: &AudioSettings,
        stopped: &watch::Receiver<Option<StopDevices>>,
    ) -> bool {
        self.is_current(
            request,
            settings,
            stopped,
            &self.devices.current.lock().unwrap(),
        )
    }

    async fn prepare(
        &self,
        request: Option<&ConfigureDevices>,
        stopped: &mut watch::Receiver<Option<StopDevices>>,
    ) -> Result<Option<ReadyCall>, DeviceError> {
        let settings = request.map_or_else(
            || self.audio.settings.borrow().clone(),
            |request| request.requested.clone(),
        );
        let handoff = tokio::select! {
            biased;
            _ = stopped.changed() => return Ok(None),
            guard = self.audio.speaker_handoff.clone().lock_owned() => guard,
        };
        if !self.can_replace(request, &settings, stopped) {
            return Ok(None);
        }
        let audio = self.audio.clone();
        let prefs = settings.clone();
        let call = self.call.clone();
        let changed = self.devices.changed.clone();
        let replacement = tokio::task::spawn_blocking(move || -> Result<_, DeviceError> {
            stop_speaker_preview(&audio.speaker_stream);
            let opened = audio.prepare_io(&prefs, Some(&call), Some(changed))?;
            opened.start()?;
            Ok(opened)
        })
        .await
        .map_err(|error| {
            DeviceError::new(
                DeviceDirection::Both,
                DeviceStage::Prepare,
                format!("声音设备准备失败：{error}"),
            )
        })?;
        if !self.can_replace(request, &settings, stopped) {
            return Ok(None);
        }
        let opened = replacement?;
        tokio::select! {
            biased;
            _ = stopped.changed() => return Ok(None),
            ready = opened.ready() => ready?,
        }
        if !self.can_replace(request, &settings, stopped) {
            return Ok(None);
        }
        if request.is_some() {
            // Drain the in-flight SDK submission before taking the profile lock. A queued
            // worker must recheck its stream after acquiring this same source.
            let source = tokio::select! {
                biased;
                _ = stopped.changed() => return Ok(None),
                source = self.call.source.clone().lock_owned() => source,
            };
            return Ok(Some(ReadyCall {
                _source: source,
                opened,
                room: self.room.clone(),
                devices: self.devices.clone(),
                stopped: stopped.clone(),
                diagnostics: self.diagnostics.clone(),
                _handoff: handoff,
            }));
        }
        let old = {
            let mut current = self.devices.current.lock().unwrap();
            if !self.is_current(None, &settings, stopped, &current) {
                return Ok(None);
            }
            if let Some(error) = opened.failure() {
                return Err(error);
            }
            current.take_io()
        };
        self.stop_current(old).await;
        if !self.can_replace(None, &settings, stopped) {
            return Ok(None);
        }
        let audio = self.audio.clone();
        let preview = tokio::task::spawn_blocking(move || audio.take_preview_for_call()).await;
        if let Ok(Some(preview)) = preview {
            preview.stop().await;
        }
        let mut current = self.devices.current.lock().unwrap();
        if self.is_current(None, &settings, stopped, &current) {
            opened.activate_call()?;
            current.error = None;
            current.io = Some(opened.into_io());
            preview_status(&self.audio.app, "");
        }
        Ok(None)
    }

    async fn stop_current(&self, old: Option<AudioIo>) {
        if let Some(old) = old {
            old.stop().await;
            self.devices.current.lock().unwrap().stopping = false;
        }
    }
}

pub(crate) async fn join_microphone(
    url: &str,
    token: &str,
) -> Result<(Room, mpsc::UnboundedReceiver<RoomEvent>, NativeAudioSource), String> {
    // The local signaling bridge handles the dual-PC WebSocket protocol.
    let mut options = RoomOptions::default();
    options.single_peer_connection = false;
    options.join_retries = 1;
    // WASAPI's actual, post-gain speaker mix is supplied to our WebRTC APM.
    // Enabling the SDK's automatic ADM as well would play the peers twice.
    let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 0);
    let track =
        LocalAudioTrack::create_audio_track("microphone", RtcAudioSource::Native(source.clone()));
    let publish = TrackPublishOptions {
        source: TrackSource::Microphone,
        audio_encoding: Some(livekit::options::audio::SPEECH.encoding),
        dtx: true,
        ..Default::default()
    };
    #[cfg(test)]
    let publish = {
        let mut publish = publish;
        crate::scenario_tests::configure_test_encoder(&mut publish);
        publish
    };
    options
        .publish_tracks
        .push((LocalTrack::Audio(track), publish));
    let (room, events) = Room::connect(url, token, options)
        .await
        .map_err(|e| e.to_string())?;
    Ok((room, events, source))
}

pub(crate) struct PreparedSettings<'a> {
    audio: &'a AudioControls,
    previous: AudioSettings,
    requested: &'a AudioSettings,
    target: SettingsTarget<'a>,
}

enum SettingsTarget<'a> {
    Call(Box<ReadyCall>),
    Local {
        _session: MutexGuard<'a, Option<Session>>,
        input: Option<Box<PreparedAudioIo>>,
    },
}

impl PreparedSettings<'_> {
    pub(crate) fn commit<T>(self, save: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let Self {
            audio,
            previous,
            requested,
            target,
        } = self;
        match target {
            SettingsTarget::Call(call) => {
                let mut current = call.devices.current.lock().unwrap();
                let (opened, saved) = save_if_ready(call.opened, || {
                    if call.stopped.borrow().is_some()
                        || !call_is_active(call.room.connection_state())
                    {
                        return Err("语音已断开，请重试声音设置".into());
                    }
                    save()
                })?;
                retire_io(current.io.take());
                retire_io(audio.take_preview_for_call());
                audio.apply_settings(&previous, requested.clone());
                // A device lost during the write belongs to the committed selection.
                // Report it through normal recovery, never reopen the old microphone.
                current.error = opened.activate_call().err();
                current.io = Some(opened.into_io());
                drop(current);
                call.devices.changed.notify_one();
                call.diagnostics.status(VoiceState::DeviceConfigured);
                preview_status(&audio.app, "");
                Ok(saved)
            }
            SettingsTarget::Local { _session, input } => {
                let (input, saved) = if let Some(input) = input {
                    let (input, saved) = save_if_ready(*input, save)?;
                    (Some(input), saved)
                } else {
                    (None, save()?)
                };
                audio.apply_settings(&previous, requested.clone());
                if let Some(input) = input {
                    audio.install_preview(&mut audio.preview.lock().unwrap(), input);
                }
                Ok(saved)
            }
        }
    }
}

fn save_if_ready<T>(
    opened: PreparedAudioIo,
    save: impl FnOnce() -> Result<T, String>,
) -> Result<(PreparedAudioIo, T), String> {
    let result = match opened.failure() {
        Some(error) => Err(error.message),
        None => save(),
    };
    match result {
        Ok(saved) => Ok((opened, saved)),
        Err(error) => {
            // WASAPI joins the callback thread on drop. Keep that out of the profile lock.
            tokio::task::spawn_blocking(move || drop(opened));
            Err(error)
        }
    }
}

pub struct VoiceEngine {
    session: AsyncMutex<Option<Session>>,
    transition: AsyncMutex<Option<ClosingRoom>>,
    audio: AudioControls,
    speaker_preview: AsyncMutex<()>,
}

impl VoiceEngine {
    pub fn new(app: AppHandle) -> Self {
        Self {
            session: AsyncMutex::new(None),
            transition: AsyncMutex::new(None),
            audio: AudioControls {
                app,
                preview: Default::default(),
                speaker_stream: Default::default(),
                speaker_handoff: Default::default(),
                settings: watch::channel(AudioSettings::default()).0,
                capture_control: Arc::new(CaptureControl::default()),
                mix: Default::default(),
            },
            speaker_preview: AsyncMutex::new(()),
        }
    }

    pub(crate) async fn connect(&self, url: &str, token: &str, diagnostics: &Diagnostics) {
        let mut closing = self.transition.lock().await;
        {
            let mut slot = self.session.lock().await;
            if let Some(old) = slot.take() {
                *closing = Some(self.stop(old));
            }
            wait_for_audio_close(&mut closing).await;
        }
        wait_for_room_close(&mut closing).await;
        self.set_ptt(false);
        let connecting = ConnectingCall::begin(diagnostics);
        status(&self.audio.app, "connecting", None);
        let (room, events, source) = match join_microphone(url, token).await {
            Ok(joined) => joined,
            Err(error) => {
                connecting.finish().status(VoiceState::ConnectFailed);
                silence(&self.audio.app);
                status(&self.audio.app, "error", Some(&error));
                return;
            }
        };
        let mut pending = UninstalledRoom {
            room: Some(Arc::new(room)),
            closing: &mut closing,
        };
        let mut slot = self.session.lock().await;
        let room = pending.room.take().unwrap();
        drop(pending);
        let diagnostics = connecting.finish();
        if !call_is_active(room.connection_state()) {
            diagnostics.status(VoiceState::Disconnected);
            silence(&self.audio.app);
            status(&self.audio.app, "disconnected", None);
            *closing = Some(ClosingRoom::new(room));
            return;
        }
        self.audio.mix.lock().unwrap().begin_call();
        let call = CallAudio {
            source: Arc::new(AsyncMutex::new(source)),
            capture_timing: Arc::new(CaptureTiming::default()),
            playback_timing: Arc::new(PlaybackTiming::default()),
        };
        let devices = Arc::new(CallDevices::default());
        let (configure, requests) = mpsc::channel(1);
        let (stop_devices, stopped) = watch::channel(None);
        let events = Task(tokio::spawn(room_events(
            self.audio.clone(),
            events,
            devices.clone(),
            stop_devices.clone(),
            room.clone(),
            call.clone(),
            diagnostics.clone(),
        )));
        let recovery = tokio::spawn(
            DeviceRecovery {
                audio: self.audio.clone(),
                devices: devices.clone(),
                room: room.clone(),
                call,
                diagnostics: diagnostics.clone(),
            }
            .run(requests, stopped),
        );
        *slot = Some(Session {
            room,
            devices,
            configure,
            stop_devices,
            recovery,
            events,
            diagnostics,
        });
    }

    fn stop(&self, session: Session) -> ClosingRoom {
        session
            .devices
            .stop(&session.stop_devices, StopDevices::Stop);
        let mut closing = ClosingRoom::new(session.room);
        session.events.0.abort();
        let audio = self.audio.clone();
        closing.audio = Some(tokio::spawn(async move {
            let mut events = session.events;
            let _ = (&mut events.0).await;
            audio.mix.lock().unwrap().tracks.clear();
            let _ = session.recovery.await;
            session.diagnostics.status(VoiceState::Disconnected);
            silence(&audio.app);
        }));
        closing
    }

    pub async fn disconnect(&self) {
        let mut closing = self.transition.lock().await;
        self.set_ptt(false);
        {
            let mut slot = self.session.lock().await;
            if let Some(session) = slot.take() {
                *closing = Some(self.stop(session));
            }
            wait_for_audio_close(&mut closing).await;
            status(&self.audio.app, "disconnected", None);
            if let Err(error) = self.audio.resume_preview().await {
                preview_status(&self.audio.app, &error);
            }
        }
        wait_for_room_close(&mut closing).await;
    }

    pub async fn monitor(&self, active: bool) -> Result<(), String> {
        let slot = self.session.lock().await;
        let in_call = slot.as_ref().is_some_and(|session| {
            let current = session.devices.current.lock().unwrap();
            call_owns_input(session.room.connection_state(), current.owns_input())
        });
        self.audio.preview.lock().unwrap().requested = active;
        self.audio.capture_control.set_monitoring(active);
        if !active || in_call {
            let old = self.audio.preview.lock().unwrap().input.take();
            if old.is_some() {
                retire_io(old);
                let _ = self
                    .audio
                    .app
                    .emit("voice-level", serde_json::json!({"level":0}));
            }
            preview_status(&self.audio.app, "");
        } else {
            self.audio.resume_preview().await?;
        }
        Ok(())
    }

    pub(crate) async fn prepare_settings<'a>(
        &'a self,
        settings: &'a AudioSettings,
    ) -> Result<PreparedSettings<'a>, String> {
        if !matches!(settings.mode.as_str(), "open" | "activation" | "ptt")
            || settings.threshold > 100
            || settings.input_gain > 200
            || settings.output_gain > 150
        {
            return Err("声音设置超出范围".into());
        }
        let slot = self.session.lock().await;
        let previous = self.audio.settings.borrow().clone();
        let mut in_call = false;
        let mut response = None;
        if let Some(session) = slot.as_ref() {
            let mut current = session.devices.current.lock().unwrap();
            let network = session.room.connection_state();
            in_call = call_owns_input(network, current.owns_input());
            if call_is_active(network) && !previous.same_devices(settings) {
                response = Some(current.queue_switch(
                    &session.configure,
                    previous.clone(),
                    settings.clone(),
                )?);
            }
        }
        let target = if let Some(response) = response {
            drop(slot);
            let call = response
                .await
                .map_err(|_| "语音已断开，请重试声音设置".to_owned())??;
            SettingsTarget::Call(Box::new(call))
        } else {
            let change_input = self
                .audio
                .preview
                .lock()
                .unwrap()
                .needs_input_change(in_call, previous.input_device != settings.input_device);
            let input = if change_input {
                Some(Box::new(self.audio.prepare_preview(settings).await?))
            } else {
                None
            };
            if previous.output_device != settings.output_device {
                stop_speaker_preview(&self.audio.speaker_stream);
            }
            SettingsTarget::Local {
                _session: slot,
                input,
            }
        };
        Ok(PreparedSettings {
            audio: &self.audio,
            previous,
            requested: settings,
            target,
        })
    }

    pub async fn preview_speaker_volume(&self, expected_gain: u16) -> Result<(), String> {
        let Some((device, gain)) = self
            .audio
            .settings
            .borrow()
            .speaker_preview_target(expected_gain)
            .map(|(device, gain)| (device.to_owned(), gain))
        else {
            return Ok(());
        };
        let _preview = self.speaker_preview.lock().await;
        let mut prepared = None;
        let finished = loop {
            let _handoff = self.audio.speaker_handoff.lock().await;
            {
                let slot = match self.session.try_lock() {
                    Ok(slot) => slot,
                    Err(_) => {
                        drop(_handoff);
                        drop(self.session.lock().await);
                        continue;
                    }
                };
                if self
                    .audio
                    .settings
                    .borrow()
                    .speaker_preview_target(expected_gain)
                    != Some((device.as_str(), gain))
                {
                    return Ok(());
                }
                let io = slot
                    .as_ref()
                    .map(|session| session.devices.current.lock().unwrap());
                if io.as_ref().is_some_and(|current| {
                    current
                        .io
                        .as_ref()
                        .is_some_and(|io| io.preview_speaker(gain))
                }) {
                    return Ok(());
                }
                if let Some(opened) = prepared.take() {
                    let (speaker, finished): (cpal::Stream, _) = opened?;
                    if let Err(error) = speaker.play() {
                        drop(io);
                        drop(slot);
                        return Err(format!("无法启动播放设备：{error}"));
                    }
                    *self.audio.speaker_stream.lock().unwrap() = Some(speaker);
                    break finished;
                }
            }
            let output_device = device.clone();
            let control = self.audio.capture_control.clone();
            prepared = Some(
                tokio::task::spawn_blocking(move || {
                    audio::speaker_preview::prepare_on_device(&output_device, control, gain)
                })
                .await
                .unwrap_or_else(|error| Err(format!("扬声器试听准备失败：{error}"))),
            );
        };
        let _speaker = SpeakerPreviewGuard(&self.audio.speaker_stream);
        let result = audio::speaker_preview::wait_until_played(finished).await;
        if self.audio.speaker_stream.lock().unwrap().is_none() {
            Ok(())
        } else {
            result
        }
    }

    pub async fn devices(&self) -> Result<AudioDevices, String> {
        devices::enumerate()
    }

    pub async fn set_peer_gain(&self, id: String, gain: PeerGain) -> Result<(), String> {
        if gain.volume > 200 {
            return Err("队友音量超出范围".into());
        }
        self.audio.mix.lock().unwrap().set_peer_gain(id, gain);
        Ok(())
    }

    pub fn set_ptt(&self, pressed: bool) {
        self.audio.capture_control.set_ptt(pressed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_pcm(mix: &mut Mixer, sid: &TrackSid, samples: &[i16], at: Instant) {
        assert!(mix.push_remote_pcm(sid, samples, at, at));
    }

    #[test]
    fn speaker_preview_requires_the_requested_output_and_live_gain() {
        let mut settings = AudioSettings {
            output_device: "headset".to_owned(),
            ..AudioSettings::default()
        };
        let (device, gain) = settings
            .speaker_preview_target(100)
            .map(|(device, gain)| (device.to_owned(), gain))
            .unwrap();
        assert_eq!((device.as_str(), gain), ("headset", 1.0));
        assert_eq!(settings.speaker_preview_target(120), None);
        settings.output_device = "speakers".to_owned();
        assert_ne!(
            settings.speaker_preview_target(100),
            Some((device.as_str(), gain))
        );
        settings.output_muted = true;
        assert_eq!(settings.speaker_preview_target(100), None);
        settings.output_muted = false;
        settings.output_gain = 0;
        assert_eq!(settings.speaker_preview_target(0), None);
    }

    #[test]
    fn disconnected_call_cannot_recover_audio() {
        assert!(!call_is_active(ConnectionState::Disconnected));
        assert!(call_is_active(ConnectionState::Connected));
        assert!(call_is_active(ConnectionState::Reconnecting));
    }

    #[test]
    fn recoverable_call_reserves_input_until_call_audio_is_stopped() {
        assert!(call_owns_input(ConnectionState::Connected, false));
        assert!(call_owns_input(ConnectionState::Reconnecting, false));
        assert!(call_owns_input(ConnectionState::Disconnected, true));
        assert!(!call_owns_input(ConnectionState::Disconnected, false));
    }

    #[test]
    fn output_failure_tracks_the_installed_microphone_during_retries() {
        let output = DeviceError::new(
            DeviceDirection::Output,
            DeviceStage::Callback,
            "lost".into(),
        );
        let input = DeviceError::new(DeviceDirection::Input, DeviceStage::Open, "busy".into());
        let failed = |direction, stage, input_active| DeviceReadiness::Failed {
            direction,
            stage,
            input_active,
        };
        assert_eq!(
            DeviceReadiness::from_status(Some(&output), None, false),
            failed(DeviceDirection::Output, DeviceStage::Callback, false)
        );
        assert_eq!(
            DeviceReadiness::from_status(None, Some(output.clone()), true),
            failed(DeviceDirection::Output, DeviceStage::Callback, true)
        );
        assert_eq!(
            DeviceReadiness::from_status(Some(&input), Some(output.clone()), true),
            failed(DeviceDirection::Input, DeviceStage::Open, true)
        );
        assert_eq!(
            DeviceReadiness::from_status(Some(&output), Some(input), true),
            failed(DeviceDirection::Output, DeviceStage::Callback, false)
        );
    }

    #[test]
    fn reopen_failure_supersedes_the_installed_stream_error_until_recovery() {
        let old = DeviceError::new(DeviceDirection::Input, DeviceStage::Callback, "lost".into());
        let latest = DeviceError::new(DeviceDirection::Output, DeviceStage::Open, "busy".into());
        let first = DeviceReadiness::from_status(None, Some(old.clone()), true);
        let retry = DeviceReadiness::from_status(Some(&latest), Some(old.clone()), true);
        assert_eq!(
            first,
            DeviceReadiness::Failed {
                direction: old.direction,
                stage: old.stage,
                input_active: false,
            }
        );
        assert_eq!(
            retry,
            DeviceReadiness::Failed {
                direction: latest.direction,
                stage: latest.stage,
                input_active: false,
            }
        );
        assert!(retry == DeviceReadiness::from_status(Some(&latest), Some(old), true));
        assert!(DeviceReadiness::from_status(None, None, true) == DeviceReadiness::Ready);
    }

    #[test]
    fn stale_device_ids_wait_for_selection_while_unplugged_devices_retry() {
        let devices = CallDevices::default();
        assert!(devices.readiness().needs_retry());
        for id in ["1:old-mic", "invalid"] {
            devices.current.lock().unwrap().error = Some(devices::select(id, true).unwrap_err());
            assert!(!devices.readiness().needs_retry());
        }
        devices.current.lock().unwrap().error = Some(DeviceError::new(
            DeviceDirection::Input,
            DeviceStage::SelectedUnavailable,
            "disconnected".into(),
        ));
        assert!(devices.readiness().needs_retry());
    }

    #[tokio::test]
    async fn queued_device_switch_supersedes_a_delayed_retry() {
        let devices = Arc::new(CallDevices::default());
        let opening = devices.clone();
        let (started, wait_started) = oneshot::channel();
        let (opened, wait_opened) = oneshot::channel();
        let retry = tokio::spawn(async move {
            assert!(opening.current.lock().unwrap().is_requested(None));
            started.send(()).unwrap();
            wait_opened.await.unwrap();
            opening.current.lock().unwrap().is_requested(None)
        });
        wait_started.await.unwrap();

        let (configure, mut requests) = mpsc::channel(1);
        let requested = AudioSettings {
            input_device: "headset".into(),
            ..AudioSettings::default()
        };
        let response = devices
            .current
            .lock()
            .unwrap()
            .queue_switch(&configure, AudioSettings::default(), requested)
            .unwrap();
        opened.send(()).unwrap();
        assert!(!retry.await.unwrap());

        let request = requests.recv().await.unwrap();
        assert_eq!(request.requested.input_device, "headset");
        assert!(devices
            .current
            .lock()
            .unwrap()
            .is_requested(Some(request.revision)));
        assert!(request
            .complete
            .send(Err("device unavailable".into()))
            .is_ok());
        assert!(matches!(response.await.unwrap(), Err(error) if error == "device unavailable"));
    }

    fn add_track(mix: &mut Mixer, id: &str, mut samples: VecDeque<i16>) -> TrackSid {
        let sid: TrackSid = format!("TR_{id}").try_into().unwrap();
        mix.tracks.insert(
            sid.clone(),
            VoiceTrack {
                player: id.into(),
                gain: 1.0,
                samples: VecDeque::new(),
                batches: VecDeque::new(),
                _pump: Task(tokio::spawn(std::future::pending())),
            },
        );
        push_pcm(mix, &sid, samples.make_contiguous(), Instant::now());
        sid
    }

    fn played_sample(mix: &Mutex<Mixer>, master: f32) -> f32 {
        let mut sample = 0.0;
        audio::Playback::new(48_000).render(0..2, master, mix, |_, value| sample = value);
        sample
    }

    #[test]
    fn selecting_a_device_retries_a_missing_preview_only_while_it_is_requested() {
        let mut preview = Preview::default();
        assert!(!preview.needs_input_change(false, true));
        preview.requested = true;
        assert!(!preview.needs_input_change(true, true));
        assert!(!preview.needs_input_change(false, false));
        assert!(preview.needs_input_change(false, true));
    }

    #[tokio::test]
    async fn playout_discards_stale_pcm_before_reaching_the_speaker() {
        let mut mix = Mixer::default();
        let sid = add_track(&mut mix, "one", VecDeque::new());
        push_pcm(&mut mix, &sid, &[2048; 2880], Instant::now());
        push_pcm(&mut mix, &sid, &[4096; 1920], Instant::now());
        let mix = Mutex::new(mix);
        assert_eq!(played_sample(&mix, 1.0), 0.125);
        let mut mix = mix.lock().unwrap();
        let pcm = mix.sample_pcm();
        assert_eq!(pcm.peak_track_queue_samples, 2880);
        assert_eq!(pcm.trimmed_samples_total, 2880);
        assert_eq!(pcm.unfilled_track_samples_total, 0);
        assert!(mix.sample_pcm().peak_track_queue_samples < pcm.peak_track_queue_samples);
    }

    #[tokio::test]
    async fn after_a_playout_pause_only_fresh_samples_from_a_short_queue_are_mixed() {
        let mut mix = Mixer::default();
        let paused = add_track(&mut mix, "paused", VecDeque::new());
        let steady = add_track(&mut mix, "steady", VecDeque::new());
        let start = Instant::now();
        push_pcm(&mut mix, &paused, &[2048; BLOCK], start);
        let resumed = start + Duration::from_millis(400);
        push_pcm(&mut mix, &paused, &[4096; BLOCK], resumed);
        push_pcm(&mut mix, &steady, &[8192; BLOCK], resumed);

        let mut output = [0.0; BLOCK];
        mix.mix_block(&mut output, false, Some(BLOCK), resumed);
        assert_eq!(output, [12288.0; BLOCK]);
        let pcm = mix.sample_pcm();
        assert_eq!(pcm.trimmed_samples_total, BLOCK as u64);
        assert_eq!(pcm.expired_samples_total, BLOCK as u64);
        assert_eq!(pcm.unfilled_track_samples_total, 0);
    }

    #[tokio::test]
    async fn resumed_playout_releases_a_short_callback_backlog_once() {
        let mut mix = Mixer::default();
        let sid = add_track(&mut mix, "one", VecDeque::new());
        let start = Instant::now();
        let tick = |frame: u64| start + Duration::from_millis(frame * 10);
        let mut output = [0.0; BLOCK];
        push_pcm(&mut mix, &sid, &[1024; BLOCK], tick(0));
        mix.mix_block(&mut output, false, Some(BLOCK), tick(0));

        for frame in 1..=4 {
            push_pcm(&mut mix, &sid, &[frame as i16 * 1024; BLOCK], tick(frame));
        }
        mix.mix_block(&mut output, false, Some(BLOCK), tick(4));
        assert!(output.iter().all(|&sample| sample == 2048.0));
        assert_eq!(mix.tracks[&sid].samples.len(), 2 * BLOCK);

        for frame in 5..=200 {
            push_pcm(&mut mix, &sid, &[frame as i16; BLOCK], tick(frame));
            mix.mix_block(&mut output, false, Some(BLOCK), tick(frame));
        }
        assert!(output.iter().all(|&sample| sample == 198.0));
        assert_eq!(mix.tracks[&sid].samples.len(), 2 * BLOCK);

        for frame in 201..=202 {
            mix.mix_block(&mut output, false, Some(BLOCK), tick(frame));
            assert!(output.iter().all(|&sample| sample == (frame - 2) as f32));
        }
        let pcm = mix.sample_pcm();
        assert_eq!(pcm.trimmed_samples_total, BLOCK as u64);
        assert_eq!(pcm.expired_samples_total, 0);
        assert_eq!(pcm.unfilled_track_samples_total, 0);
    }

    #[tokio::test]
    async fn shorter_playout_callback_accounts_for_the_previous_device_interval() {
        let mut mix = Mixer::default();
        let sid = add_track(&mut mix, "one", VecDeque::new());
        let start = Instant::now();
        let mut output = [0.0; BLOCK];
        mix.mix_block(&mut output, false, Some(5 * BLOCK), start);

        for frame in 1..=4 {
            push_pcm(
                &mut mix,
                &sid,
                &[frame as i16 * 1024; BLOCK],
                start + Duration::from_millis(frame * 10),
            );
        }
        mix.mix_block(
            &mut output,
            false,
            Some(BLOCK),
            start + Duration::from_millis(50),
        );
        assert!(output.iter().all(|&sample| sample == 1024.0));
        assert_eq!(mix.tracks[&sid].samples.len(), 3 * BLOCK);
        assert_eq!(mix.sample_pcm().trimmed_samples_total, 0);
    }

    #[tokio::test]
    async fn playout_expires_pcm_that_waited_before_enqueue() {
        let mut mixer = Mixer::default();
        let sid = add_track(&mut mixer, "one", VecDeque::new());
        let mix = Mutex::new(mixer);
        // Model the clock at which the pump dequeued the frame, before the
        // mixer lock became available. Avoid sleeping on a real callback clock.
        let waiting_since = Instant::now() - Duration::from_millis(100);
        assert!(queue_decoded_pcm(&mix, &sid, &[2048; BLOCK], waiting_since));
        assert!(queue_decoded_pcm(
            &mix,
            &sid,
            &[4096; BLOCK],
            Instant::now()
        ));
        let mut mix = mix.lock().unwrap();
        let mut output = [0.0; BLOCK];
        mix.mix_block(&mut output, false, Some(BLOCK), Instant::now());
        assert!(output.iter().all(|&sample| sample == 4096.0));
        let pcm = mix.sample_pcm();
        assert_eq!(pcm.expired_samples_total, BLOCK as u64);
        assert!(pcm.max_enqueue_lock_wait_us >= 100_000);
        assert_eq!(mix.sample_pcm().max_enqueue_lock_wait_us, 0);
    }

    #[tokio::test]
    async fn playout_checks_the_age_of_pcm_enqueued_between_mix_blocks() {
        for (blocks, age_ms, expected, expired) in
            [(2, 100, 4096, BLOCK), (2, 5, 2048, 0), (12, 110, 2048, 0)]
        {
            let mut mixer = Mixer::default();
            let sid = add_track(&mut mixer, "one", VecDeque::new());
            let mix = Mutex::new(mixer);
            let mut played = 0.0;
            audio::Playback::new(RATE).render(0..blocks * BLOCK, 1.0, &mix, |frame, sample| {
                if frame == BLOCK - 1 {
                    let start = mix.lock().unwrap().last_playout_callback.unwrap();
                    let waiting_since = start - Duration::from_millis(age_ms);
                    assert!(queue_decoded_pcm(&mix, &sid, &[2048; BLOCK], waiting_since));
                    assert!(queue_decoded_pcm(&mix, &sid, &[4096; BLOCK], start));
                }
                if frame == BLOCK + 1 {
                    played = sample;
                }
            });
            assert_eq!(played, expected as f32 / 32768.0);
            let pcm = mix.lock().unwrap().sample_pcm();
            assert_eq!(pcm.expired_samples_total, expired as u64);
            assert_eq!(pcm.trimmed_samples_total, expired as u64);
        }
    }

    #[tokio::test]
    async fn playout_age_budget_accounts_for_a_long_device_callback() {
        let mut mix = Mixer::default();
        let sid = add_track(&mut mix, "one", VecDeque::new());
        let start = Instant::now();
        let demand = 12 * BLOCK;
        let mut output = [0.0; BLOCK];
        push_pcm(&mut mix, &sid, &[4096; BLOCK], start);
        mix.mix_block(
            &mut output,
            false,
            Some(demand),
            start + Duration::from_millis(110),
        );
        assert_eq!(output, [4096.0; BLOCK]);
        assert_eq!(mix.sample_pcm().expired_samples_total, 0);
    }

    #[tokio::test]
    async fn pcm_residence_counts_only_source_samples_mixed_in_the_window() {
        let mut mixer = Mixer::default();
        let sid = add_track(&mut mixer, "one", VecDeque::new());
        push_pcm(&mut mixer, &sid, &[2048; 2000], Instant::now());
        push_pcm(&mut mixer, &sid, &[4096; 1000], Instant::now());
        let mix = Mutex::new(mixer);
        let mut playback = audio::Playback::new(48_000);
        let mut output = [0.0; 1000];
        playback.render(0..output.len(), 1.0, &mix, |frame, sample| {
            output[frame] = sample;
        });
        assert_eq!(output[1], 0.0625);
        assert_eq!(output[920], 0.0625);
        assert_eq!(output[921], 0.125);

        let sample = serde_json::to_value(mix.lock().unwrap().sample_pcm()).unwrap();
        assert_eq!(sample["trimmed_samples_total"], 1080);
        assert_eq!(sample["enqueue_to_mix"]["mixed_source_samples"], 1000);
        let next = serde_json::to_value(mix.lock().unwrap().sample_pcm()).unwrap();
        assert!(next["enqueue_to_mix"].is_null());

        playback.render(0..700, 0.0, &mix, |_, sample| assert_eq!(sample, 0.0));
        playback.render(0..300, 1.0, &mix, |_, _| {});
        let next = serde_json::to_value(mix.lock().unwrap().sample_pcm()).unwrap();
        assert_eq!(next["unfilled_track_samples_total"], 80);
        assert_eq!(next["enqueue_to_mix"]["mixed_source_samples"], 220);

        let mut mixer = mix.lock().unwrap();
        push_pcm(&mut mixer, &sid, &[8192; 480], Instant::now());
        mixer.tracks.remove(&sid);
        drop(mixer);
        playback.render(0..480, 1.0, &mix, |_, _| {});
        let empty = serde_json::to_value(mix.lock().unwrap().sample_pcm()).unwrap();
        assert!(empty["enqueue_to_mix"].is_null());
    }

    #[tokio::test]
    async fn pcm_residence_weights_each_track_sample_at_its_mix_time() {
        let mut mix = Mixer::default();
        let first = add_track(&mut mix, "first", VecDeque::new());
        let second = add_track(&mut mix, "second", VecDeque::new());
        let start = Instant::now();
        push_pcm(&mut mix, &first, &[2048; 3], start);
        push_pcm(&mut mix, &first, &[], start);
        push_pcm(
            &mut mix,
            &second,
            &[4096; 150],
            start + Duration::from_millis(8),
        );

        mix.mix_block(
            &mut [0.0; 100],
            false,
            None,
            start + Duration::from_millis(10),
        );
        let first = serde_json::to_value(mix.sample_pcm()).unwrap();
        assert_eq!(
            first["enqueue_to_mix"],
            serde_json::json!({
                "mixed_source_samples": 103,
                "p95_us": 2047,
                "p99_us": 10_000,
                "max_us": 10_000
            })
        );

        mix.mix_block(
            &mut [0.0; 50],
            false,
            None,
            start + Duration::from_millis(14),
        );
        let second = serde_json::to_value(mix.sample_pcm()).unwrap();
        assert_eq!(
            second["enqueue_to_mix"],
            serde_json::json!({
                "mixed_source_samples": 50,
                "p95_us": 6000,
                "p99_us": 6000,
                "max_us": 6000
            })
        );
    }

    #[tokio::test]
    async fn playout_queue_adapts_to_the_device_callback_length() {
        let mix = Mutex::new(Mixer::default());
        let sid = add_track(&mut mix.lock().unwrap(), "one", VecDeque::new());
        let mut playback = audio::Playback::new(44_100);
        playback.render(0..2205, 1.0, &mix, |_, _| {});
        push_pcm(
            &mut mix.lock().unwrap(),
            &sid,
            &[4096; 2400],
            Instant::now(),
        );
        let mut played = 0.0;
        playback.render(0..2205, 1.0, &mix, |_, sample| played = sample);
        assert_eq!(played, 0.125);

        let mut mixer = mix.lock().unwrap();
        push_pcm(&mut mixer, &sid, &[4096; 480], Instant::now());
        push_pcm(&mut mixer, &sid, &[8192; 1920], Instant::now());
        drop(mixer);
        assert_eq!(played_sample(&mix, 1.0), 0.25);
    }

    #[tokio::test]
    async fn playout_keeps_all_pcm_when_the_device_callback_gets_longer() {
        let mix = Mutex::new(Mixer::default());
        let sid = add_track(&mut mix.lock().unwrap(), "one", VecDeque::new());
        let mut playback = audio::Playback::new(44_100);
        playback.render(0..441, 1.0, &mix, |_, _| {});

        let levels = [2048, 4096, 6144, 8192, 10240];
        for level in levels {
            push_pcm(
                &mut mix.lock().unwrap(),
                &sid,
                &[level; BLOCK],
                Instant::now(),
            );
        }

        let mut played = [0.0; 2205];
        playback.render(0..played.len(), 1.0, &mix, |frame, sample| {
            played[frame] = sample;
        });
        for (block, level) in played.chunks_exact(441).zip(levels) {
            let expected = f32::from(level) / 32768.0;
            assert!(
                block.iter().all(|&sample| sample == expected),
                "expected a full block at {expected}, got {} to {}",
                block[0],
                block[440]
            );
        }
        let pcm = serde_json::to_value(mix.lock().unwrap().sample_pcm()).unwrap();
        assert_eq!(pcm["enqueue_to_mix"]["mixed_source_samples"], 2400);
    }

    #[tokio::test]
    async fn resampled_playout_is_continuous_across_mix_blocks_and_callbacks() {
        let queued: VecDeque<i16> = (0..1600).map(|index| 2048 + index * 8).collect();
        let render = |callbacks: &[usize]| {
            let mix = Mutex::new(Mixer::default());
            add_track(&mut mix.lock().unwrap(), "one", queued.clone());
            let mut playback = audio::Playback::new(44_100);
            let mut played = Vec::new();
            for &frames in callbacks {
                playback.render(0..frames, 1.0, &mix, |_, sample| played.push(sample));
            }
            played
        };
        let played = render(&[143, 955, 233]);
        assert_eq!(played, render(&[1331]));
        assert_eq!(played[0], 0.0);
        assert_eq!(played[441], 5880.0 / 32768.0);
        assert_eq!(played[882], 9720.0 / 32768.0);
    }

    #[tokio::test]
    async fn mix_scales_and_mutes_each_listener_track_before_master_gain() {
        let mut mix = Mixer::default();
        for (id, sample) in [("one", 2048), ("two", 4096)] {
            add_track(&mut mix, id, VecDeque::from(vec![sample; 10]));
        }
        let mix = Mutex::new(mix);
        assert_eq!(played_sample(&mix, 1.0), 6144.0 / 32768.0);
        mix.lock().unwrap().set_peer_gain(
            "one".into(),
            PeerGain {
                volume: 200,
                muted: false,
            },
        );
        assert_eq!(played_sample(&mix, 1.0), 8192.0 / 32768.0);
        mix.lock().unwrap().set_peer_gain(
            "one".into(),
            PeerGain {
                volume: 200,
                muted: true,
            },
        );
        assert_eq!(played_sample(&mix, 1.0), 4096.0 / 32768.0);
        mix.lock().unwrap().set_peer_gain(
            "one".into(),
            PeerGain {
                volume: 200,
                muted: false,
            },
        );
        let mut prefs: AudioSettings = serde_json::from_value(serde_json::json!({
            "outputGain": 50
        }))
        .unwrap();
        assert!(!prefs.output_muted);
        prefs.output_muted = true;
        assert_eq!(played_sample(&mix, prefs.playback_gain()), 0.0);
        assert!(mix
            .lock()
            .unwrap()
            .tracks
            .values()
            .all(|track| track.samples.len() == 2));
        assert_eq!(serde_json::to_value(&prefs).unwrap()["outputMuted"], true);
        prefs.output_muted = false;
        assert_eq!(played_sample(&mix, prefs.playback_gain()), 4096.0 / 32768.0);
    }
}

pub(crate) fn remote_pcm_stream(track: &RemoteAudioTrack) -> NativeAudioStream {
    NativeAudioStream::with_options(
        track.rtc_track(),
        RATE as i32,
        1,
        NativeAudioStreamOptions {
            queue_size_frames: Some(SDK_PCM_QUEUE_FRAMES),
        },
    )
}

fn attach_remote_track(mix: &Arc<Mutex<Mixer>>, track: RemoteAudioTrack, player: String) {
    let sid = track.sid();
    let mut stream = remote_pcm_stream(&track);
    let weak = Arc::downgrade(mix);
    let key = sid.clone();
    let capacity = mix.lock().unwrap().pcm_queue_capacity();
    let samples = VecDeque::with_capacity(capacity);
    let batches = VecDeque::with_capacity(capacity.div_ceil(BLOCK) + 1);
    let mut mix = mix.lock().unwrap();
    let gain = mix.gain(&player);
    let pump = Task(tokio::spawn(async move {
        while let Some(frame) = stream.next().await {
            let ready_at = Instant::now();
            let Some(mix) = weak.upgrade() else { break };
            if !queue_decoded_pcm(&mix, &key, &frame.data, ready_at) {
                break;
            }
        }
    }));
    mix.tracks.insert(
        sid,
        VoiceTrack {
            player,
            gain,
            samples,
            batches,
            _pump: pump,
        },
    );
}

fn queue_decoded_pcm(
    mix: &Mutex<Mixer>,
    sid: &TrackSid,
    samples: &[i16],
    ready_at: Instant,
) -> bool {
    let mut mix = mix.lock().unwrap();
    mix.push_remote_pcm(sid, samples, ready_at, Instant::now())
}

async fn room_events(
    audio: AudioControls,
    mut events: mpsc::UnboundedReceiver<RoomEvent>,
    devices: Arc<CallDevices>,
    stop_devices: watch::Sender<Option<StopDevices>>,
    room: Arc<Room>,
    call: CallAudio,
    diagnostics: CallDiagnostics,
) {
    let mut reason = None;
    let app = &audio.app;
    let mix = &audio.mix;
    let sampler = Task(tokio::spawn(diagnostics.clone().sample(
        room.clone(),
        mix.clone(),
        call.capture_timing.clone(),
        call.playback_timing.clone(),
    )));
    let mut network_ready = true;
    let mut connected_once = false;
    let mut device_failure = None;
    let mut shown = Some(DeviceReadiness::Starting);
    loop {
        let event = tokio::select! {
            biased;
            event = events.recv() => match event { Some(event) => Some(event), None => break },
            _ = devices.changed.notified() => None,
        };
        match event {
            Some(RoomEvent::TrackSubscribed {
                track: RemoteTrack::Audio(track),
                participant,
                ..
            }) => {
                attach_remote_track(mix, track, participant.identity().to_string());
                continue;
            }
            Some(RoomEvent::TrackUnsubscribed {
                track: RemoteTrack::Audio(track),
                ..
            }) => {
                mix.lock().unwrap().tracks.remove(&track.sid());
                continue;
            }
            Some(RoomEvent::ActiveSpeakersChanged { speakers }) => {
                let ids: Vec<_> = speakers
                    .iter()
                    .map(|speaker| speaker.identity().to_string())
                    .collect();
                let _ = app.emit("speakers", ids);
                continue;
            }
            Some(RoomEvent::Reconnecting) => {
                network_ready = false;
                diagnostics.status(VoiceState::Reconnecting);
                silence(app);
                status(app, "reconnecting", None);
                continue;
            }
            Some(RoomEvent::Reconnected) => {
                network_ready = true;
                diagnostics.status(VoiceState::Reconnected);
                shown = None;
            }
            Some(RoomEvent::Disconnected { reason: why }) => {
                reason = Some(format!("{why:?}"));
                break;
            }
            None => (),
            Some(_) => continue,
        }
        if !network_ready
            || stop_devices.borrow().is_some()
            || room.connection_state() != ConnectionState::Connected
        {
            continue;
        }
        let readiness = devices.readiness();
        if shown.as_ref() == Some(&readiness) {
            continue;
        }
        match &readiness {
            DeviceReadiness::Starting => {}
            DeviceReadiness::Ready => {
                if device_failure.take().is_some() {
                    diagnostics.status(VoiceState::DeviceRecovered);
                }
                if !connected_once {
                    diagnostics.status(VoiceState::Connected);
                }
                connected_once = true;
                status(app, "connected", None);
            }
            DeviceReadiness::Failed {
                direction,
                stage,
                input_active,
            } => {
                let failure = (*direction, *stage);
                if device_failure != Some(failure) {
                    diagnostics.status(VoiceState::DeviceError {
                        direction: *direction,
                        stage: *stage,
                    });
                    device_failure = Some(failure);
                }
                let _ = app.emit(
                    "voice-status",
                    serde_json::json!({
                        "state": "device-error",
                        "direction": direction,
                        "stage": stage,
                        "inputActive": input_active,
                    }),
                );
            }
        }
        shown = Some(readiness);
    }
    drop(sampler);
    devices.stop(&stop_devices, StopDevices::ResumePreview);
    mix.lock().unwrap().tracks.clear();
    diagnostics.status(VoiceState::Disconnected);
    silence(app);
    status(app, "disconnected", reason.as_deref());
}

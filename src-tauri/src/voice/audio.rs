use std::{
    borrow::Cow,
    future::poll_fn,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex, OnceLock,
    },
    task::Poll,
    time::{Duration, Instant},
};

use super::devices::{self, DeviceDirection, DeviceError, DeviceStage};
use super::{preview_status, AudioSettings, Mixer, Task};
use cpal::{
    traits::{DeviceTrait, StreamTrait},
    FromSample, Sample, SampleFormat, SizedSample,
};
use crossbeam_queue::ArrayQueue;
use futures_util::task::AtomicWaker;
use livekit::webrtc::{
    audio_frame::AudioFrame, audio_source::native::NativeAudioSource,
    native::apm::AudioProcessingModule,
};
use tauri::{AppHandle, Emitter};
use tokio::sync::{watch, Mutex as AsyncMutex, MutexGuard, Notify};

use super::diagnostics::{CaptureTiming, MixerTiming, PlaybackTiming};
use speaker_preview::SpeakerTone;

pub(super) const RATE: u32 = 48_000;
pub(super) const BLOCK: usize = 480;

const CAPTURE_QUEUE_BLOCKS: usize = 5;
const CAPTURE_MAX_BACKLOG: Duration = Duration::from_millis(50);
const CAPTURE_TIMESTAMP_TOLERANCE: Duration = Duration::from_millis(2);
const REFERENCE_QUEUE_BLOCKS: usize = 8;

const MUTE: u64 = 1;
const PTT_MODE: u64 = 2;
const PTT_PRESSED: u64 = 4;
const FLAG_BITS: u32 = 3;
const FLAGS: u64 = MUTE | PTT_MODE | PTT_PRESSED;

pub(super) struct CaptureControl {
    started_at: Instant,
    // The low bits hold the current controls; the high bits hold the last open edge in ns.
    state: AtomicU64,
    monitor: AtomicBool,
    echo: AtomicBool,
    playback_gain: AtomicU32,
}

impl Default for CaptureControl {
    fn default() -> Self {
        let prefs = AudioSettings::default();
        Self {
            started_at: Instant::now(),
            state: AtomicU64::new(0),
            monitor: AtomicBool::new(false),
            echo: AtomicBool::new(prefs.echo_cancellation),
            playback_gain: AtomicU32::new(prefs.playback_gain().to_bits()),
        }
    }
}

impl CaptureControl {
    fn closed(state: u64) -> bool {
        state & MUTE != 0 || state & (PTT_MODE | PTT_PRESSED) == PTT_MODE
    }

    fn update(&self, mask: u64, flags: u64, at: Instant) {
        let mut state = self.state.load(Ordering::Relaxed);
        loop {
            let next = (state & !mask) | flags;
            let next = if Self::closed(state) && !Self::closed(next) {
                let nanos = at.saturating_duration_since(self.started_at).as_nanos() as u64;
                let opened_at = (state >> FLAG_BITS).max(nanos);
                (opened_at << FLAG_BITS) | (next & FLAGS)
            } else {
                next
            };
            if next == state {
                return;
            }
            match self.state.compare_exchange_weak(
                state,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(current) => state = current,
            }
        }
    }

    pub(super) fn configure(&self, prefs: &AudioSettings, reset_ptt: bool) {
        let mut mask = MUTE | PTT_MODE;
        if reset_ptt {
            mask |= PTT_PRESSED;
        }
        let flags = (u64::from(prefs.muted) * MUTE) | (u64::from(prefs.mode == "ptt") * PTT_MODE);
        self.update(mask, flags, Instant::now());
        self.echo.store(prefs.echo_cancellation, Ordering::Relaxed);
        self.playback_gain
            .store(prefs.playback_gain().to_bits(), Ordering::Relaxed);
    }

    pub(super) fn set_ptt(&self, pressed: bool) {
        self.update(
            PTT_PRESSED,
            u64::from(pressed) * PTT_PRESSED,
            Instant::now(),
        );
    }

    pub(super) fn set_monitoring(&self, active: bool) {
        self.monitor.store(active, Ordering::Relaxed);
    }

    fn playback_gain(&self) -> f32 {
        f32::from_bits(self.playback_gain.load(Ordering::Relaxed))
    }

    fn blocked_prefix(&self, block: &CaptureBlock, now: Instant) -> usize {
        let state = self.state.load(Ordering::Relaxed);
        if Self::closed(state)
            || now.saturating_duration_since(block.ready_at) > CAPTURE_MAX_BACKLOG
        {
            return BLOCK;
        }
        let opened_at = self.started_at + Duration::from_nanos(state >> FLAG_BITS);
        block.samples_before(opened_at)
    }
}

struct CaptureBlock {
    samples: [i16; BLOCK],
    captured_at: Instant,
    ready_at: Instant,
    callback_at: Instant,
    #[cfg(test)]
    last_sample_at: Instant,
}

impl CaptureBlock {
    fn samples_before(&self, at: Instant) -> usize {
        let elapsed = at.saturating_duration_since(self.captured_at);
        (elapsed.as_nanos() * u128::from(RATE))
            .div_ceil(1_000_000_000)
            .min(BLOCK as u128) as usize
    }
}

struct CaptureQueue {
    blocks: ArrayQueue<CaptureBlock>,
    ready: AtomicWaker,
}

impl CaptureQueue {
    fn new() -> Self {
        Self {
            blocks: ArrayQueue::new(CAPTURE_QUEUE_BLOCKS),
            ready: AtomicWaker::new(),
        }
    }

    fn push(&self, block: CaptureBlock) {
        self.blocks.force_push(block);
        self.ready.wake();
    }

    async fn recv(&self) -> CaptureBlock {
        tokio::task::consume_budget().await;
        poll_fn(|context| {
            if let Some(block) = self.blocks.pop() {
                return Poll::Ready(block);
            }
            self.ready.register(context.waker());
            // A push between the first pop and registration had no waker to notify.
            self.blocks.pop().map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }
}

struct ReferenceBlock {
    samples: [i16; BLOCK],
    played_at: Instant,
}

// Both hardware callbacks deliver actual samples at the device's native rate.
// The phase is carried across callbacks, including for 44.1 kHz devices.
struct Framer {
    rate: u32,
    phase: u32,
    previous: f32,
    filled: usize,
    samples: [i16; BLOCK],
    first_sample: Instant,
}

impl Framer {
    fn new(rate: u32) -> Self {
        Self {
            rate,
            phase: 0,
            previous: 0.0,
            filled: 0,
            samples: [0; BLOCK],
            first_sample: Instant::now(),
        }
    }

    fn reset(&mut self) {
        self.phase = 0;
        self.filled = 0;
        self.previous = 0.0;
    }

    fn push(
        &mut self,
        sample: f32,
        stamp: impl Fn(u32) -> Instant,
        mut emit: impl FnMut(&[i16; BLOCK], Instant, u32),
    ) {
        self.phase += RATE;
        while self.phase >= self.rate {
            self.phase -= self.rate;
            let value = sample + (self.previous - sample) * (self.phase as f32 / RATE as f32);
            if self.filled == 0 {
                self.first_sample = stamp(self.phase);
            }
            self.samples[self.filled] = (value * 32768.0) as i16;
            self.filled += 1;
            if self.filled == BLOCK {
                emit(&self.samples, self.first_sample, self.phase);
                self.filled = 0;
            }
        }
        self.previous = sample;
    }
}

fn sample_time(packet_start: Instant, index: usize, phase: u32, device_rate: u64) -> Instant {
    let offset = Duration::from_nanos(index as u64 * 1_000_000_000 / device_rate);
    let interpolation =
        Duration::from_nanos(u64::from(phase) * 1_000_000_000 / (u64::from(RATE) * device_rate));
    (packet_start + offset)
        .checked_sub(interpolation)
        .unwrap_or(packet_start)
}

fn capture_packet_start(
    callback_at: Instant,
    timestamp: cpal::InputStreamTimestamp,
    packet_duration: Duration,
) -> (Instant, bool) {
    // WASAPI uses QPC time. A zero capture stamp can be left by a failed timestamp read.
    let reported_delay = if cfg!(windows) && timestamp.capture == cpal::StreamInstant::new(0, 0) {
        None
    } else {
        timestamp.callback.checked_duration_since(timestamp.capture)
    };
    let measured_start = reported_delay
        .filter(|&delay| delay >= packet_duration)
        .and_then(|delay| callback_at.checked_sub(delay));
    (
        measured_start.unwrap_or_else(|| callback_at - packet_duration),
        measured_start.is_some(),
    )
}

fn capture_ready_at(
    lowest_device_delay: &mut Option<Duration>,
    callback_at: Instant,
    last_sample_at: Option<Instant>,
) -> Instant {
    let Some(last_sample_at) = last_sample_at else {
        return callback_at;
    };
    // Count extra device backlog and time spent in our queue, excluding the device's fixed delay.
    let delay = callback_at.saturating_duration_since(last_sample_at);
    let baseline = lowest_device_delay.get_or_insert(delay);
    *baseline = (*baseline).min(delay);
    callback_at - (delay - *baseline)
}

struct CaptureInput {
    channels: usize,
    framer: Framer,
    lowest_device_delay: Option<Duration>,
    next_capture: Option<(cpal::StreamInstant, cpal::StreamInstant)>,
}

impl CaptureInput {
    fn new(channels: usize, rate: u32) -> Self {
        Self {
            channels,
            framer: Framer::new(rate),
            lowest_device_delay: None,
            next_capture: None,
        }
    }

    fn packet<T: Copy>(
        &mut self,
        samples: &[T],
        timestamp: cpal::InputStreamTimestamp,
        callback_at: Instant,
        input: &CaptureQueue,
    ) where
        f32: FromSample<T>,
    {
        let device_rate = u64::from(self.framer.rate);
        let frames_in_packet = samples.chunks_exact(self.channels);
        let packet_frames = frames_in_packet.len();
        if packet_frames == 0 {
            return;
        }
        let packet_duration =
            Duration::from_nanos((packet_frames as u64 * 1_000_000_000).div_ceil(device_rate));
        let (mut packet_start, measured_timing) =
            capture_packet_start(callback_at, timestamp, packet_duration);
        // Compare sample times on the device clock so callback scheduling can vary.
        let mut capture = measured_timing.then_some((timestamp.capture, timestamp.callback));
        if let Some((expected, previous_callback)) = self
            .next_capture
            .filter(|&(_, previous)| !measured_timing || timestamp.callback >= previous)
        {
            if !measured_timing {
                // Even the callback stamp can be invalid. Advance by the sample
                // count and wait for a valid pair before inferring a clock reset.
                capture = Some((expected, previous_callback));
            } else if expected.duration_since(timestamp.capture) > CAPTURE_TIMESTAMP_TOLERANCE {
                capture = Some((expected, timestamp.callback));
                let projected = cpal::InputStreamTimestamp {
                    capture: expected,
                    ..timestamp
                };
                let (start, plausible) =
                    capture_packet_start(callback_at, projected, packet_duration);
                if plausible {
                    packet_start = start;
                }
            } else if timestamp.capture.duration_since(expected) > CAPTURE_TIMESTAMP_TOLERANCE {
                self.framer.reset();
            }
        }
        self.next_capture = capture
            .and_then(|(start, callback)| Some((start.checked_add(packet_duration)?, callback)));

        for (index, frame) in frames_in_packet.enumerate() {
            let sum = frame
                .iter()
                .map(|sample| f32::from_sample(*sample))
                .sum::<f32>();
            self.framer.push(
                sum / self.channels as f32,
                |phase| sample_time(packet_start, index, phase, device_rate),
                |samples, captured_at, last_phase| {
                    let last_sample_at = sample_time(packet_start, index, last_phase, device_rate);
                    input.push(CaptureBlock {
                        samples: *samples,
                        captured_at,
                        ready_at: capture_ready_at(
                            &mut self.lowest_device_delay,
                            callback_at,
                            measured_timing.then_some(last_sample_at),
                        ),
                        callback_at,
                        #[cfg(test)]
                        last_sample_at,
                    });
                },
            );
        }
    }
}

const INPUT_READY: u8 = 1;
const OUTPUT_READY: u8 = 2;

#[derive(Default)]
struct StreamState {
    callbacks: AtomicU8,
    active: AtomicBool,
    active_since: OnceLock<Instant>,
    fault: Mutex<Option<DeviceError>>,
    changed: Notify,
    call_changed: Option<Arc<Notify>>,
    preview: Option<AppHandle>,
    output_failed: AtomicBool,
    speaker_preview: AtomicU32,
}

impl StreamState {
    fn request_speaker(&self, gain: f32) -> bool {
        if !self.active() || self.output_failed.load(Ordering::Relaxed) {
            return false;
        }
        self.speaker_preview
            .store(gain.to_bits(), Ordering::Relaxed);
        true
    }

    fn callback(&self, stream: u8) {
        self.callbacks.fetch_or(stream, Ordering::Release);
        self.changed.notify_one();
    }

    fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    async fn capture_source<'a, T>(&self, source: &'a AsyncMutex<T>) -> Option<MutexGuard<'a, T>> {
        let guard = source.lock().await;
        self.active().then_some(guard)
    }

    fn activate(&self) {
        self.active_since.get_or_init(Instant::now);
        self.active.store(true, Ordering::Release);
    }

    fn set_active(&self, active: bool) {
        let fault = self.fault.lock().unwrap();
        if active {
            self.activate();
        } else {
            self.active.store(false, Ordering::Release);
        }
        if let (true, Some(preview), Some(error)) = (active, &self.preview, fault.as_ref()) {
            preview_status(preview, &error.message);
        }
    }

    fn activate_if_healthy(&self) -> Result<(), DeviceError> {
        let fault = self.fault.lock().unwrap();
        if let Some(error) = fault.as_ref() {
            return Err(error.clone());
        }
        self.activate();
        Ok(())
    }

    fn fail(&self, error: DeviceError) {
        let mut fault = self.fault.lock().unwrap();
        // A later input failure ends the live microphone warning even if playback failed first.
        let input_lost = self.active()
            && error.direction == DeviceDirection::Input
            && fault
                .as_ref()
                .is_some_and(|old| old.direction == DeviceDirection::Output);
        if fault.is_none() || input_lost {
            if self.active() {
                if let Some(preview) = &self.preview {
                    preview_status(preview, &error.message);
                }
                if let Some(changed) = &self.call_changed {
                    changed.notify_one();
                }
            }
            *fault = Some(error);
            self.changed.notify_one();
        }
    }

    async fn wait_ready(&self, required: u8) -> Result<(), DeviceError> {
        loop {
            {
                let fault = self.fault.lock().unwrap();
                if let Some(error) = fault.as_ref() {
                    return Err(error.clone());
                }
                if self.callbacks.load(Ordering::Acquire) & required == required {
                    return Ok(());
                }
            }
            self.changed.notified().await;
        }
    }
}

type ErrorCallback = Box<dyn FnMut(cpal::Error) + Send>;

fn error_handler(state: &Arc<StreamState>, output: bool) -> ErrorCallback {
    let state = state.clone();
    Box::new(move |error| {
        use cpal::ErrorKind::{DeviceChanged, RealtimeDenied, Xrun};
        // CPAL continues delivering samples after a route change or overrun.
        if matches!(error.kind(), DeviceChanged | RealtimeDenied | Xrun) {
            return;
        }
        if output {
            state.output_failed.store(true, Ordering::Relaxed);
        }
        let (direction, device) = if output {
            (DeviceDirection::Output, "扬声器")
        } else {
            (DeviceDirection::Input, "麦克风")
        };
        state.fail(DeviceError::new(
            direction,
            DeviceStage::Callback,
            format!("{device}已停止：{error}，请在声音设置中重新选择设备"),
        ))
    })
}

fn capture<T: SizedSample>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    input: Arc<CaptureQueue>,
    state: Arc<StreamState>,
    err: ErrorCallback,
) -> Result<cpal::Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    let mut capture = CaptureInput::new(usize::from(config.channels), config.sample_rate);
    let mut priority = devices::CallbackPriority::default();
    let mut first = true;
    device.build_input_stream(
        config,
        move |samples: &[T], info| {
            priority.enter();
            if first {
                state.callback(INPUT_READY);
                first = false;
            }
            if !state.active() {
                return;
            }
            capture.packet(samples, info.timestamp(), Instant::now(), &input);
        },
        err,
        None,
    )
}

pub(super) struct Playback {
    rate: u32,
    prev: f32,
    next: f32,
    phase: u32,
    mixed: [f32; BLOCK],
}

impl Playback {
    pub(super) fn new(rate: u32) -> Self {
        Self {
            rate,
            prev: 0.0,
            next: 0.0,
            phase: rate,
            mixed: [0.0; BLOCK],
        }
    }

    pub(super) fn render<Frame>(
        &mut self,
        frames: impl ExactSizeIterator<Item = Frame>,
        master: f32,
        mix: &Mutex<Mixer>,
        mut write: impl FnMut(Frame, f32),
    ) -> MixerTiming {
        let mut timing = MixerTiming::default();
        let muted = master == 0.0;
        if muted {
            // Drop the two interpolator samples from the previous, audible callback.
            self.prev = 0.0;
            self.next = 0.0;
        }
        let Some(last_frame) = frames.len().checked_sub(1) else {
            return timing;
        };
        // Consume exactly the source samples this callback needs, including
        // any fractional phase carried over from the previous callback.
        let callback_samples = ((u64::from(self.phase) + last_frame as u64 * u64::from(RATE))
            / u64::from(self.rate)) as usize;
        let mut new_callback = Some(callback_samples);
        let mut remaining = callback_samples;
        let (mut offset, mut end) = (0, 0);
        for frame in frames {
            while self.phase >= self.rate {
                if offset == end {
                    end = remaining.min(BLOCK);
                    let waited = {
                        let started = Instant::now();
                        let mut mix = mix.lock().unwrap();
                        let locked = Instant::now();
                        mix.mix_block(&mut self.mixed[..end], muted, new_callback.take(), locked);
                        locked - started
                    };
                    timing.record(waited);
                    remaining -= end;
                    offset = 0;
                }
                self.phase -= self.rate;
                self.prev = self.next;
                self.next = (self.mixed[offset] * master / 32768.0).clamp(-1.0, 1.0);
                offset += 1;
            }
            let sample =
                self.prev + (self.next - self.prev) * (self.phase as f32 / self.rate as f32);
            self.phase += RATE;
            write(frame, sample);
        }
        timing
    }
}

fn play<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    mix: Arc<Mutex<Mixer>>,
    control: Arc<CaptureControl>,
    state: Arc<StreamState>,
    reference: Arc<ArrayQueue<ReferenceBlock>>,
    timing: Arc<PlaybackTiming>,
    err: ErrorCallback,
) -> Result<cpal::Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let device_rate = config.sample_rate;
    let mut reference_framer = Framer::new(device_rate);
    let mut playback = Playback::new(device_rate);
    let mut tone = SpeakerTone::new(device_rate);
    let mut priority = devices::CallbackPriority::default();
    let mut previous_callback = None;
    let mut first = true;
    device.build_output_stream(
        config,
        move |buffer: &mut [T], info| {
            let callback_at = Instant::now();
            priority.enter();
            if first {
                state.callback(OUTPUT_READY);
                first = false;
            }
            if !state.active() {
                buffer.fill(T::EQUILIBRIUM);
                return;
            }
            let packet_start = if control.echo.load(Ordering::Relaxed) {
                let time = info.timestamp();
                Some(callback_at + time.playback.duration_since(time.callback))
            } else {
                reference_framer.reset();
                None
            };
            let master = control.playback_gain();
            let requested = state.speaker_preview.swap(0, Ordering::Relaxed);
            if requested != 0 && requested == master.to_bits() {
                tone.start(master);
            }
            let frames = buffer.chunks_exact_mut(channels);
            let frame_count = frames.len();
            let mut index = 0;
            let mut write_frame = |frame: &mut [T], sample: f32| {
                let output = T::from_sample(sample.clamp(-1.0, 0.999_969_5));
                frame.fill(output);
                if let Some(packet_start) = packet_start {
                    reference_framer.push(
                        f32::from_sample(output),
                        |phase| sample_time(packet_start, index, phase, u64::from(device_rate)),
                        |samples, played_at, _| {
                            reference.force_push(ReferenceBlock {
                                samples: *samples,
                                played_at,
                            });
                        },
                    );
                    index += 1;
                }
            };
            let mixer_timing = if tone.keep_playing_at(master) {
                // Include the local cue in the echo-canceller's playback reference.
                playback.render(frames, master, &mix, |frame, sample| {
                    write_frame(frame, sample + tone.next_sample());
                })
            } else {
                playback.render(frames, master, &mix, write_frame)
            };
            let interval = previous_callback
                .replace(callback_at)
                .map(|previous| callback_at - previous);
            timing.record(
                interval,
                callback_at.elapsed(),
                frame_count,
                device_rate,
                mixer_timing,
            );
        },
        err,
        None,
    )
}

#[derive(Clone)]
pub(super) struct CallAudio {
    pub(super) source: Arc<AsyncMutex<NativeAudioSource>>,
    pub(super) capture_timing: Arc<CaptureTiming>,
    pub(super) playback_timing: Arc<PlaybackTiming>,
}

pub(super) struct AudioIo {
    worker: Task,
    input: cpal::Stream,
    output: Option<cpal::Stream>,
    state: Arc<StreamState>,
}

pub(super) struct PreparedAudioIo {
    app: AppHandle,
    settings: watch::Receiver<AudioSettings>,
    control: Arc<CaptureControl>,
    call: Option<CallAudio>,
    input: cpal::Stream,
    output: Option<cpal::Stream>,
    capture: Arc<CaptureQueue>,
    reference: Arc<ArrayQueue<ReferenceBlock>>,
    state: Arc<StreamState>,
}

// Types returned by WASAPI's shared-mode GetMixFormat.
macro_rules! build_stream {
    ($format:expr, $build:ident, $($arg:expr),+) => {
        match $format {
            SampleFormat::F32 => $build::<f32>($($arg),+),
            SampleFormat::F64 => $build::<f64>($($arg),+),
            SampleFormat::I16 => $build::<i16>($($arg),+),
            SampleFormat::I24 => $build::<cpal::I24>($($arg),+),
            SampleFormat::I32 => $build::<i32>($($arg),+),
            SampleFormat::I64 => $build::<i64>($($arg),+),
            SampleFormat::U8 => $build::<u8>($($arg),+),
            _ => Err(cpal::ErrorKind::UnsupportedConfig.into()),
        }
    };
}

pub(super) mod speaker_preview;

impl AudioIo {
    pub(super) fn failed(&self) -> bool {
        self.state.fault.lock().unwrap().is_some()
    }

    pub(super) fn failure(&self) -> Option<DeviceError> {
        self.state.fault.lock().unwrap().clone()
    }

    pub(super) fn active(&self) -> bool {
        self.state.active()
    }

    pub(super) fn preview_speaker(&self, gain: f32) -> bool {
        self.output.is_some() && self.state.request_speaker(gain)
    }

    pub(super) fn deactivate(&self) {
        self.state.set_active(false);
        self.worker.0.abort();
    }

    pub(super) async fn stop(self) {
        self.deactivate();
        let Self {
            mut worker,
            input,
            output,
            ..
        } = self;
        let streams = tokio::task::spawn_blocking(move || drop((input, output)));
        let _ = (&mut worker.0).await;
        let _ = streams.await;
    }
}

impl PreparedAudioIo {
    pub(super) fn open(
        app: &AppHandle,
        prefs: &AudioSettings,
        settings: watch::Receiver<AudioSettings>,
        control: Arc<CaptureControl>,
        mix: Arc<Mutex<Mixer>>,
        call: Option<CallAudio>,
        call_changed: Option<Arc<Notify>>,
    ) -> Result<Self, DeviceError> {
        let input = devices::select(&prefs.input_device, true)?;
        let state = Arc::new(StreamState {
            preview: call.is_none().then(|| app.clone()),
            call_changed,
            ..Default::default()
        });
        let input_queue = Arc::new(CaptureQueue::new());
        let reference = Arc::new(ArrayQueue::new(REFERENCE_QUEUE_BLOCKS));
        let input = devices::open_stream(&input, true, |format| {
            build_stream!(
                format.sample_format(),
                capture,
                &input,
                format.config(),
                input_queue.clone(),
                state.clone(),
                error_handler(&state, false)
            )
        })
        .map_err(|message| DeviceError::new(DeviceDirection::Input, DeviceStage::Open, message))?;
        let output = if let Some(call) = &call {
            let output = devices::select(&prefs.output_device, false)?;
            let stream = devices::open_stream(&output, false, |format| {
                build_stream!(
                    format.sample_format(),
                    play,
                    &output,
                    format.config(),
                    mix.clone(),
                    control.clone(),
                    state.clone(),
                    reference.clone(),
                    call.playback_timing.clone(),
                    error_handler(&state, true)
                )
            })
            .map_err(|message| {
                DeviceError::new(DeviceDirection::Output, DeviceStage::Open, message)
            })?;
            Some(stream)
        } else {
            None
        };
        Ok(Self {
            app: app.clone(),
            settings,
            control,
            call,
            input,
            output,
            capture: input_queue,
            reference,
            state,
        })
    }

    pub(super) fn start(&self) -> Result<(), DeviceError> {
        if let Some(output) = &self.output {
            output.play().map_err(|e| {
                DeviceError::new(
                    DeviceDirection::Output,
                    DeviceStage::Start,
                    format!("无法启动播放设备：{e}"),
                )
            })?;
        }
        self.input.play().map_err(|e| {
            DeviceError::new(
                DeviceDirection::Input,
                DeviceStage::Start,
                format!("无法启动麦克风：{e}"),
            )
        })
    }

    pub(super) async fn ready(&self) -> Result<(), DeviceError> {
        let required = if self.output.is_some() {
            INPUT_READY | OUTPUT_READY
        } else {
            INPUT_READY
        };
        tokio::time::timeout(Duration::from_secs(2), self.state.wait_ready(required))
            .await
            .map_err(|_| {
                let (direction, device) =
                    match required & !self.state.callbacks.load(Ordering::Acquire) {
                        INPUT_READY => (DeviceDirection::Input, "麦克风"),
                        OUTPUT_READY => (DeviceDirection::Output, "播放设备"),
                        _ => (DeviceDirection::Both, "麦克风和播放设备"),
                    };
                DeviceError::new(
                    direction,
                    DeviceStage::CallbackTimeout,
                    format!("等待{device}启动超时"),
                )
            })?
    }

    pub(super) fn failure(&self) -> Option<DeviceError> {
        self.state.fault.lock().unwrap().clone()
    }

    pub(super) fn activate_call(&self) -> Result<(), DeviceError> {
        self.state.activate_if_healthy()
    }

    pub(super) fn activate_preview(self) -> AudioIo {
        self.state.set_active(true);
        self.into_io()
    }

    pub(super) fn into_io(self) -> AudioIo {
        let Self {
            app,
            settings,
            control,
            call,
            input,
            output,
            capture,
            reference,
            state,
        } = self;
        let stream = state.clone();
        let worker = Task(tokio::spawn(async move {
            if let Err(error) =
                process(&app, settings, control, call, capture, reference, &stream).await
            {
                stream.fail(DeviceError::new(
                    DeviceDirection::Input,
                    DeviceStage::Processing,
                    error,
                ));
            }
        }));
        AudioIo {
            input,
            output,
            worker,
            state,
        }
    }
}

// The meter maps RMS between -60 dBFS and full scale onto the slider's 0..100.
fn input_level(samples: &[i16]) -> u16 {
    let power = samples
        .iter()
        .map(|&s| (f32::from(s) / 32768.0).powi(2))
        .sum::<f32>()
        / samples.len() as f32;
    ((1.0 + power.max(1e-6).log10() / 6.0) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u16
}

#[derive(Default)]
struct Gate {
    hangover: u8,
}
impl Gate {
    fn open(&mut self, threshold: Option<u16>, level: u16) -> bool {
        let Some(threshold) = threshold else {
            self.hangover = 0;
            return true;
        };
        if level >= threshold {
            self.hangover = 22;
            true
        } else if self.hangover > 0 {
            self.hangover -= 1;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
struct Meter {
    ticks: u8,
    peak: u16,
}

impl Meter {
    fn update(&mut self, level: Option<u16>) -> Option<u16> {
        let Some(level) = level else {
            *self = Self::default();
            return None;
        };
        self.peak = self.peak.max(level);
        self.ticks += 1;
        if self.ticks == 6 {
            return Some(std::mem::take(self).peak);
        }
        None
    }
}

fn apply_input_gain(samples: &mut [i16], input_gain: u16) {
    if input_gain != 100 {
        let gain = f32::from(input_gain) / 100.0;
        for sample in samples {
            *sample = (f32::from(*sample) * gain) as i16;
        }
    }
}

fn process_capture_samples(
    apm: &mut AudioProcessingModule,
    samples: &mut [i16; BLOCK],
    blocked: usize,
    input_gain: u16,
    monitoring: bool,
) -> Result<Option<u16>, String> {
    let raw_level = (monitoring && blocked != 0).then(|| {
        let mut raw = *samples;
        apply_input_gain(&mut raw, input_gain);
        input_level(&raw)
    });
    samples[..blocked].fill(0);
    apm.process_stream(samples, RATE as i32, 1)
        .map_err(|e| e.to_string())?;
    if blocked < BLOCK {
        apply_input_gain(samples, input_gain);
    }
    Ok(raw_level.or_else(|| monitoring.then(|| input_level(samples))))
}

async fn process(
    app: &AppHandle,
    settings: watch::Receiver<AudioSettings>,
    control: Arc<CaptureControl>,
    call: Option<CallAudio>,
    input: Arc<CaptureQueue>,
    reference: Arc<ArrayQueue<ReferenceBlock>>,
    stream: &StreamState,
) -> Result<(), String> {
    let Some(&active_since) = stream.active_since.get() else {
        return Ok(());
    };
    let mut effects: Option<(bool, bool, AudioProcessingModule)> = None;
    let mut gate = Gate::default();
    let mut meter = Meter::default();
    let mut render_delay = 0_i128;
    loop {
        let mut block = input.recv().await;
        if !stream.active() {
            return Ok(());
        }
        // The first callback after activation can contain earlier hardware samples.
        let before_start = block.samples_before(active_since);
        if before_start == BLOCK {
            continue;
        }
        block.samples[..before_start].fill(0);
        let worker_at = Instant::now();
        let echo = call.is_some() && control.echo.load(Ordering::Relaxed);
        let (noise, activation, input_gain, threshold) = {
            let prefs = settings.borrow();
            (
                prefs.noise_suppression,
                prefs.mode == "activation",
                prefs.input_gain,
                prefs.threshold,
            )
        };
        if effects
            .as_ref()
            .is_none_or(|current| (current.0, current.1) != (echo, noise))
        {
            render_delay = 0;
            effects = Some((
                echo,
                noise,
                AudioProcessingModule::new(echo, false, true, noise),
            ));
        }
        let apm = &mut effects.as_mut().unwrap().2;
        for _ in 0..REFERENCE_QUEUE_BLOCKS {
            let Some(mut played) = reference.pop() else {
                break;
            };
            if echo {
                let analyzed_at = Instant::now();
                render_delay = if played.played_at >= analyzed_at {
                    (played.played_at - analyzed_at).as_nanos() as i128
                } else {
                    -((analyzed_at - played.played_at).as_nanos() as i128)
                };
                apm.process_reverse_stream(&mut played.samples, RATE as i32, 1)
                    .map_err(|e| e.to_string())?;
            }
        }
        if echo {
            let capture_delay = block.captured_at.elapsed().as_nanos() as i128;
            let delay_ms = ((render_delay + capture_delay) / 1_000_000).clamp(0, 500) as i32;
            apm.set_stream_delay_ms(delay_ms)
                .map_err(|e| e.to_string())?;
        }
        let monitoring = control.monitor.load(Ordering::Relaxed);
        let blocked = if call.is_some() {
            before_start.max(control.blocked_prefix(&block, Instant::now()))
        } else {
            0
        };
        let meter_level =
            process_capture_samples(apm, &mut block.samples, blocked, input_gain, monitoring)?;
        if let Some(call) = &call {
            let Some(source) = stream.capture_source(&call.source).await else {
                return Ok(());
            };
            let activation_threshold = (activation && blocked < BLOCK).then_some(threshold);
            let level = activation_threshold.map_or(0, |_| {
                if blocked == 0 {
                    meter_level.unwrap_or_else(|| input_level(&block.samples))
                } else {
                    input_level(&block.samples[blocked..])
                }
            });
            let blocked = if gate.open(activation_threshold, level) {
                blocked.max(control.blocked_prefix(&block, Instant::now()))
            } else {
                BLOCK
            };
            block.samples[..blocked].fill(0);
            let frame = AudioFrame {
                data: Cow::Borrowed(&block.samples),
                sample_rate: RATE,
                num_channels: 1,
                samples_per_channel: BLOCK as u32,
            };
            let submitted_at = Instant::now();
            source
                .capture_frame(&frame)
                .await
                .map_err(|e| e.to_string())?;
            call.capture_timing.record(
                worker_at.saturating_duration_since(block.callback_at),
                submitted_at.saturating_duration_since(block.captured_at),
                submitted_at.elapsed(),
            );
        }
        if let Some(peak) =
            meter.update(meter_level.filter(|_| control.monitor.load(Ordering::Relaxed)))
        {
            let _ = app.emit("voice-level", serde_json::json!({"level":peak}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_fault_after_output_loss_updates_the_live_input_warning() {
        let state = StreamState::default();
        state.set_active(true);
        state.fail(DeviceError::new(
            DeviceDirection::Output,
            DeviceStage::Callback,
            "lost".into(),
        ));
        assert!(state.active());
        state.fail(DeviceError::new(
            DeviceDirection::Input,
            DeviceStage::Processing,
            "stopped".into(),
        ));
        let fault = state.fault.lock().unwrap();
        assert_eq!(fault.as_ref().unwrap().direction, DeviceDirection::Input);
    }

    #[test]
    fn a_stopped_call_output_rejects_speaker_preview() {
        let state = StreamState::default();
        state.set_active(true);
        assert!(state.request_speaker(1.0));
        state.set_active(false);
        assert!(!state.request_speaker(1.0));
    }

    #[tokio::test]
    async fn a_preview_waits_for_input_only_and_propagates_startup_failure() {
        let state = StreamState::default();
        let ready = state.wait_ready(INPUT_READY);
        tokio::pin!(ready);
        assert!(futures_util::poll!(&mut ready).is_pending());
        state.callback(INPUT_READY);
        assert_eq!(ready.await, Ok(()));

        let failed = StreamState::default();
        let error = DeviceError::new(
            DeviceDirection::Input,
            DeviceStage::Callback,
            "input failed".into(),
        );
        failed.fail(error.clone());
        failed.callback(INPUT_READY);
        assert_eq!(failed.wait_ready(INPUT_READY).await, Err(error));
    }

    #[tokio::test]
    async fn a_retired_worker_cannot_submit_queued_audio_after_a_source_handoff() {
        let state = StreamState::default();
        state.set_active(true);
        let source = tokio::sync::Mutex::new(Vec::new());
        let switching = source.lock().await;
        let old = async {
            for sample in 0..CAPTURE_QUEUE_BLOCKS {
                let Some(mut sink) = state.capture_source(&source).await else {
                    return;
                };
                sink.push(sample);
            }
        };
        tokio::pin!(old);
        assert!(futures_util::poll!(&mut old).is_pending());
        state.set_active(false);
        drop(switching);
        old.await;
        assert!(source.lock().await.is_empty());
    }

    #[test]
    fn a_new_stream_excludes_only_the_samples_before_activation() {
        let state = StreamState::default();
        state.set_active(true);
        let start = *state.active_since.get().unwrap();
        for (age, blocked) in [(15, BLOCK), (5, BLOCK / 2), (0, 0)] {
            let block = CaptureBlock {
                samples: [123; BLOCK],
                captured_at: start - Duration::from_millis(age),
                ready_at: start,
                callback_at: start,
                last_sample_at: start,
            };
            assert_eq!(block.samples_before(start), blocked);
        }
    }

    #[tokio::test]
    async fn both_stream_callbacks_are_required_and_startup_faults_win() {
        let state = StreamState::default();
        let ready = state.wait_ready(INPUT_READY | OUTPUT_READY);
        tokio::pin!(ready);
        assert!(futures_util::poll!(&mut ready).is_pending());
        state.callback(INPUT_READY);
        assert!(futures_util::poll!(&mut ready).is_pending());
        let error = DeviceError::new(
            DeviceDirection::Output,
            DeviceStage::Callback,
            "WASAPI failed to start playback".into(),
        );
        state.fail(error.clone());
        state.callback(OUTPUT_READY);
        assert_eq!(ready.await, Err(error));

        let working = StreamState::default();
        working.callback(OUTPUT_READY);
        working.callback(INPUT_READY);
        assert_eq!(working.wait_ready(INPUT_READY | OUTPUT_READY).await, Ok(()));
        assert!(!working.active());
        let error = DeviceError::new(
            DeviceDirection::Output,
            DeviceStage::Callback,
            "WASAPI failed after its first output callback".into(),
        );
        working.fail(error.clone());
        assert_eq!(working.activate_if_healthy(), Err(error));
        assert!(!working.active());
    }

    #[test]
    fn speaker_tone_is_brief_and_scales_with_the_selected_gain() {
        for rate in [44_100, 48_000] {
            let render = |gain| {
                let mut tone = SpeakerTone::new(rate);
                assert_eq!(tone.next_sample(), 0.0);
                tone.start(gain);
                let samples: Vec<_> = (0..rate / 10).map(|_| tone.next_sample()).collect();
                assert_eq!(samples[0], 0.0);
                assert_eq!(samples.last(), Some(&0.0));
                assert_eq!(tone.next_sample(), 0.0);
                samples.into_iter().map(f32::abs).fold(0.0, f32::max)
            };
            let normal = render(1.0);
            assert!((0.05..0.2).contains(&normal));
            assert!((render(0.25) / normal - 0.25).abs() < 1e-6);
        }
    }

    #[test]
    fn speaker_tone_cancels_when_output_is_muted() {
        let mut tone = SpeakerTone::new(48_000);
        tone.start(1.0);
        assert!(tone.keep_playing_at(1.0));
        assert!(!tone.keep_playing_at(0.0));
        assert!(!tone.keep_playing_at(1.0));
    }

    #[test]
    fn failed_output_rejects_speaker_preview_requests() {
        let state = Arc::new(StreamState::default());
        state.set_active(true);
        let mut report = error_handler(&state, true);
        report(cpal::ErrorKind::Xrun.into());
        assert!(state.fault.lock().unwrap().is_none());
        assert!(state.request_speaker(0.5));
        assert_eq!(
            state.speaker_preview.swap(0, Ordering::Relaxed),
            0.5f32.to_bits()
        );

        report(cpal::ErrorKind::DeviceNotAvailable.into());
        let fault = state.fault.lock().unwrap().clone().unwrap();
        assert_eq!(fault.direction, DeviceDirection::Output);
        assert_eq!(fault.stage, DeviceStage::Callback);
        assert!(!state.request_speaker(0.5));
        assert_eq!(state.speaker_preview.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    #[ignore = "measures the local speaker callback with silent PCM"]
    async fn inspect_playback_cadence() {
        if std::env::var("DUIPIN_TEST_PLAYBACK_CADENCE").as_deref() != Ok("1") {
            return;
        }
        let device = devices::select("", false).unwrap();
        let mix = Arc::new(Mutex::new(Mixer::default()));
        let control = Arc::new(CaptureControl::default());
        let state = Arc::new(StreamState::default());
        state.set_active(true);
        let reference = Arc::new(ArrayQueue::new(REFERENCE_QUEUE_BLOCKS));
        let timing = Arc::new(PlaybackTiming::default());
        let stream = devices::open_stream(&device, false, |format| {
            build_stream!(
                format.sample_format(),
                play,
                &device,
                format.config(),
                mix.clone(),
                control.clone(),
                state.clone(),
                reference.clone(),
                timing.clone(),
                Box::new(|error| eprintln!("playback probe: {error}"))
            )
        })
        .unwrap();
        stream.play().unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        drop(stream);
        let stats = timing.sample().expect("no playback callback was observed");
        let stats = serde_json::to_value(stats).unwrap();
        assert!(stats["callback_count"].as_u64().unwrap() > 1);
        assert!(stats["mixer_lock_count"].as_u64().unwrap() > 0);
        assert!(stats["max_callback_frames"].as_u64().unwrap() > 0);
        println!("WASAPI playback: {stats}");
    }

    #[tokio::test]
    #[ignore = "measures the local microphone without publishing audio"]
    async fn inspect_capture_cadence() {
        if std::env::var("DUIPIN_TEST_CAPTURE_CADENCE").as_deref() != Ok("1") {
            return;
        }
        let device = devices::select("", true).unwrap();
        let queue = Arc::new(CaptureQueue::new());
        let state = Arc::new(StreamState::default());
        state.set_active(true);
        let stream = devices::open_stream(&device, true, |format| {
            build_stream!(
                format.sample_format(),
                capture,
                &device,
                format.config(),
                queue.clone(),
                state.clone(),
                Box::new(|err| eprintln!("capture probe: {err}"))
            )
        })
        .unwrap();
        stream.play().unwrap();
        let mut previous = tokio::time::timeout(Duration::from_secs(2), queue.recv())
            .await
            .expect("microphone did not deliver the first block");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut gaps = Vec::new();
        let mut sample_gaps = Vec::new();
        let mut capture_ages = Vec::new();
        while let Ok(block) = tokio::time::timeout_at(deadline, queue.recv()).await {
            let callback_at = block.callback_at;
            capture_ages.push(
                callback_at
                    .saturating_duration_since(block.last_sample_at)
                    .as_micros(),
            );
            gaps.push(
                callback_at
                    .saturating_duration_since(previous.callback_at)
                    .as_micros(),
            );
            sample_gaps.push(
                block
                    .captured_at
                    .saturating_duration_since(previous.captured_at)
                    .as_micros(),
            );
            previous = block;
            if gaps.len() >= 800 {
                break;
            }
        }
        drop(stream);
        assert_eq!(
            gaps.len(),
            800,
            "microphone did not deliver the sample window"
        );
        for (label, mut intervals) in [
            ("callback cadence", gaps),
            ("capture cadence", sample_gaps),
            ("last sample age at callback", capture_ages),
        ] {
            intervals.sort_unstable();
            let short = intervals.iter().filter(|&&gap| gap < 3_000).count();
            let long = intervals.iter().filter(|&&gap| gap > 16_000).count();
            println!(
                "{label}: {} intervals, min={} us p50={} us p99={} us max={} us, <3ms={short}, >16ms={long}",
                intervals.len(),
                intervals[0],
                intervals[399],
                intervals[791],
                intervals[799],
            );
        }
    }

    #[test]
    fn gated_samples_do_not_reach_the_send_apm_or_hide_the_local_meter() {
        let mut apm = AudioProcessingModule::new(false, false, true, false);
        let mut muted = [12_000; BLOCK];
        let meter = process_capture_samples(&mut apm, &mut muted, BLOCK, 50, true).unwrap();
        assert_eq!(meter, Some(input_level(&[6_000; BLOCK])));
        assert_eq!(muted, [0; BLOCK]);

        let mut reopened = [0; BLOCK];
        assert_eq!(
            process_capture_samples(&mut apm, &mut reopened, 0, 100, false).unwrap(),
            None
        );
        assert_eq!(reopened, [0; BLOCK]);
    }

    #[test]
    fn partially_blocked_pcm_keeps_the_new_samples() {
        let mut apm = AudioProcessingModule::new(false, false, false, false);
        let mut split = [12_000; BLOCK];
        let meter = process_capture_samples(&mut apm, &mut split, BLOCK / 2, 50, true).unwrap();
        assert_eq!(meter, Some(input_level(&[6_000; BLOCK])));
        assert_eq!(&split[..BLOCK / 2], &[0; BLOCK / 2]);
        assert_eq!(&split[BLOCK / 2..], &[6_000; BLOCK / 2]);
    }

    #[test]
    fn invalid_capture_timing_places_the_whole_packet_before_the_callback() {
        let callback = Instant::now();
        let duration = Duration::from_millis(20);
        let device_callback = cpal::StreamInstant::new(100, 0);
        let capture_times = [
            cpal::StreamInstant::new(100, 1),
            device_callback,
            device_callback
                .checked_sub(Duration::from_millis(1))
                .unwrap(),
            #[cfg(windows)]
            cpal::StreamInstant::new(0, 0),
        ];
        for capture in capture_times {
            let timestamp = cpal::InputStreamTimestamp {
                callback: device_callback,
                capture,
            };
            let (start, measured) = capture_packet_start(callback, timestamp, duration);
            assert!(!measured);
            assert_eq!(callback.duration_since(start), duration);
            assert!(sample_time(start, 881, 0, 44_100) < callback);
        }
        let reported = Duration::from_millis(35);
        let timestamp = cpal::InputStreamTimestamp {
            callback: device_callback,
            capture: device_callback.checked_sub(reported).unwrap(),
        };
        assert_eq!(
            capture_packet_start(callback, timestamp, duration),
            (callback - reported, true)
        );
    }

    fn capture_timestamp(sample_ms: u32, callback_ms: u32) -> cpal::InputStreamTimestamp {
        cpal::InputStreamTimestamp {
            capture: cpal::StreamInstant::new(100, sample_ms * 1_000_000),
            callback: cpal::StreamInstant::new(100, callback_ms * 1_000_000),
        }
    }

    #[test]
    fn capture_discards_partial_audio_across_a_sample_timestamp_gap() {
        for (rate, first_fresh_sample) in [(48_000, 16_384), (44_100, 15_052)] {
            let mut capture = CaptureInput::new(1, rate);
            let queue = CaptureQueue::new();
            let control = CaptureControl::default();
            let start = control.started_at;
            let time = |ms| start + Duration::from_millis(ms);
            let half_block = (rate / 200) as usize;
            let old = vec![0.25f32; half_block];
            let fresh = vec![0.5f32; half_block];
            let rest = vec![0.5f32; (rate / 100) as usize - half_block];

            control.update(PTT_MODE, PTT_MODE, time(10));
            capture.packet(&old, capture_timestamp(20, 35), time(35), &queue);
            control.update(PTT_PRESSED, PTT_PRESSED, time(80));
            capture.packet(&fresh, capture_timestamp(140, 155), time(155), &queue);
            assert!(
                queue.blocks.is_empty(),
                "the old and fresh halves were joined"
            );

            capture.packet(&rest, capture_timestamp(145, 160), time(160), &queue);
            let block = queue
                .blocks
                .pop()
                .expect("the fresh halves should form a block");
            assert_eq!(block.samples[0], first_fresh_sample);
            assert_eq!(block.samples[1..], [16_384; BLOCK - 1]);
            assert_eq!(control.blocked_prefix(&block, time(160)), 0);
        }
    }

    #[test]
    fn capture_detects_a_gap_after_an_unreliable_timestamp() {
        for rate in [44_100, 48_000] {
            for unreliable in [
                capture_timestamp(36, 36),
                capture_timestamp(3, 36),
                capture_timestamp(0, 0),
            ] {
                let mut capture = CaptureInput::new(1, rate);
                let queue = CaptureQueue::new();
                let control = CaptureControl::default();
                let time = |ms| control.started_at + Duration::from_millis(ms);
                let first = (rate / 200) as usize;
                let middle = (rate / 1000) as usize;
                let rest = (rate / 100) as usize - first - middle;
                control.update(PTT_MODE, PTT_MODE, time(10));
                capture.packet(
                    &vec![0.25f32; first],
                    capture_timestamp(20, 35),
                    time(35),
                    &queue,
                );
                capture.packet(&vec![0.25f32; middle], unreliable, time(36), &queue);
                control.update(PTT_PRESSED, PTT_PRESSED, time(80));
                capture.packet(
                    &vec![0.5f32; rest],
                    capture_timestamp(140, 155),
                    time(155),
                    &queue,
                );
                assert!(queue.blocks.is_empty(), "joined samples across a gap");

                capture.packet(
                    &vec![0.5f32; first + middle],
                    capture_timestamp(144, 159),
                    time(159),
                    &queue,
                );
                let block = queue.blocks.pop().unwrap();
                assert_eq!(block.samples[1..], [16_384; BLOCK - 1]);
                assert_eq!(control.blocked_prefix(&block, time(159)), 0);
            }
        }
    }

    #[test]
    fn continuous_capture_keeps_partial_audio_across_late_callbacks() {
        for rate in [44_100, 48_000] {
            let mut capture = CaptureInput::new(1, rate);
            let queue = CaptureQueue::new();
            let start = Instant::now();
            let time = |ms| start + Duration::from_millis(ms);
            let first = (rate / 250) as usize;
            let rest = (rate / 100) as usize - first;
            capture.packet(
                &vec![0.25f32; first],
                capture_timestamp(20, 35),
                time(35),
                &queue,
            );
            capture.packet(
                &vec![0.25f32; rest],
                capture_timestamp(25, 95),
                time(120),
                &queue,
            );

            let block = queue
                .blocks
                .pop()
                .expect("continuous audio should form a block");
            assert_eq!(block.samples[1..], [8192; BLOCK - 1]);
        }
    }

    #[test]
    fn unreliable_capture_timing_preserves_continuous_audio() {
        for unreliable in [capture_timestamp(38, 38), capture_timestamp(3, 38)] {
            let mut capture = CaptureInput::new(1, RATE);
            let queue = CaptureQueue::new();
            let start = Instant::now();
            let time = |ms| start + Duration::from_millis(ms);
            capture.packet(&[0.25f32; 144], capture_timestamp(20, 35), time(35), &queue);
            capture.packet(&[0.25f32; 144], unreliable, time(38), &queue);
            capture.packet(
                &[0.25f32; 192],
                capture_timestamp(26, 95),
                time(120),
                &queue,
            );

            let block = queue
                .blocks
                .pop()
                .expect("all three packets should form a block");
            assert_eq!(block.samples, [8192; BLOCK]);
        }
    }

    #[test]
    fn backward_capture_stamp_uses_expected_sample_time_for_push_to_talk() {
        for (callback_ms, blocked) in [(145, 0), (210, BLOCK)] {
            let mut capture = CaptureInput::new(1, RATE);
            let queue = CaptureQueue::new();
            let control = CaptureControl::default();
            let start = control.started_at;
            let time = |ms| start + Duration::from_millis(ms);
            control.update(PTT_MODE, PTT_MODE, time(110));
            capture.packet(
                &[0.25f32; BLOCK],
                capture_timestamp(120, 135),
                time(135),
                &queue,
            );
            queue.blocks.pop().unwrap();

            control.update(PTT_PRESSED, PTT_PRESSED, time(125));
            capture.packet(
                &[0.5f32; BLOCK],
                capture_timestamp(1, callback_ms as u32),
                time(callback_ms),
                &queue,
            );

            let block = queue.blocks.pop().unwrap();
            assert_eq!(block.captured_at, time(130));
            assert_eq!(control.blocked_prefix(&block, time(callback_ms)), blocked);
        }
    }

    #[test]
    fn capture_uses_a_new_clock_epoch_when_the_callback_stamp_also_rewinds() {
        let mut capture = CaptureInput::new(1, RATE);
        let queue = CaptureQueue::new();
        let start = Instant::now();
        let time = |ms| start + Duration::from_millis(ms);
        // The new timestamps are internally consistent, with a lower raw clock origin.
        capture.packet(
            &[0.25f32; BLOCK],
            capture_timestamp(160, 200),
            time(200),
            &queue,
        );
        queue.blocks.pop().unwrap();
        capture.packet(
            &[0.5f32; BLOCK],
            capture_timestamp(140, 190),
            time(220),
            &queue,
        );

        let block = queue.blocks.pop().unwrap();
        assert_eq!(block.captured_at, time(170));
        assert_eq!(block.samples, [16_384; BLOCK]);
    }

    #[tokio::test]
    async fn capture_queue_wakes_a_waiting_consumer() {
        use std::{
            future::Future,
            sync::atomic::AtomicUsize,
            task::{Context, Poll},
        };

        #[derive(Default)]
        struct WakeCount(AtomicUsize);

        impl futures_util::task::ArcWake for WakeCount {
            fn wake_by_ref(count: &Arc<Self>) {
                count.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let queue = Arc::new(CaptureQueue::new());
        let now = Instant::now();
        let mut receive = Box::pin(queue.recv());
        let count = Arc::new(WakeCount::default());
        let waker = futures_util::task::waker(count.clone());
        let mut context = Context::from_waker(&waker);
        assert!(receive.as_mut().poll(&mut context).is_pending());
        let producer = queue.clone();
        std::thread::spawn(move || {
            producer.push(CaptureBlock {
                samples: [123; BLOCK],
                captured_at: now,
                ready_at: now,
                callback_at: now,
                last_sample_at: now,
            });
        })
        .join()
        .unwrap();
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
        let Poll::Ready(block) = receive.as_mut().poll(&mut context) else {
            panic!("producer wake left the capture queue pending");
        };
        assert_eq!(block.samples, [123; BLOCK]);
    }

    #[test]
    fn capture_queue_keeps_the_most_recent_blocks() {
        let queue = CaptureQueue::new();
        let now = Instant::now();
        for sample in 0..=CAPTURE_QUEUE_BLOCKS as i16 {
            queue.push(CaptureBlock {
                samples: [sample; BLOCK],
                captured_at: now,
                ready_at: now,
                callback_at: now,
                last_sample_at: now,
            });
        }
        for sample in 1..=CAPTURE_QUEUE_BLOCKS as i16 {
            assert_eq!(queue.blocks.pop().unwrap().samples, [sample; BLOCK]);
        }
        assert!(queue.blocks.is_empty());
    }

    #[test]
    fn stale_capture_is_silenced_after_a_worker_stall() {
        let control = CaptureControl::default();
        let now = control.started_at + Duration::from_millis(10);
        let block = CaptureBlock {
            samples: [123; BLOCK],
            captured_at: now - Duration::from_millis(10),
            ready_at: now,
            callback_at: now,
            last_sample_at: now,
        };
        assert_eq!(control.blocked_prefix(&block, now + CAPTURE_MAX_BACKLOG), 0);
        assert_eq!(
            control.blocked_prefix(&block, now + CAPTURE_MAX_BACKLOG + Duration::from_micros(1)),
            BLOCK
        );
    }

    #[test]
    fn capture_limits_new_backlog_on_devices_with_high_fixed_delay() {
        let control = CaptureControl::default();
        let mut baseline = None;
        for (offset, device_delay, blocked) in [
            (200, Some(70), 0),
            (210, None, 0),
            (220, Some(70), 0),
            (290, Some(130), BLOCK),
            (300, Some(119), 0),
            (310, Some(70), 0),
        ] {
            let callback = control.started_at + Duration::from_millis(offset);
            let last_sample_at = device_delay.map(|ms| callback - Duration::from_millis(ms));
            let timing = last_sample_at.unwrap_or(callback);
            let block = CaptureBlock {
                samples: [123; BLOCK],
                captured_at: timing - Duration::from_millis(10),
                ready_at: capture_ready_at(&mut baseline, callback, last_sample_at),
                callback_at: callback,
                last_sample_at: timing,
            };
            assert_eq!(control.blocked_prefix(&block, callback), blocked);
        }
    }

    #[test]
    fn reopening_excludes_old_capture_and_keeps_new_samples_in_the_first_block() {
        let control = CaptureControl::default();
        let start = control.started_at;
        let block = CaptureBlock {
            samples: [123; BLOCK],
            captured_at: start,
            ready_at: start + Duration::from_millis(10),
            callback_at: start + Duration::from_millis(10),
            last_sample_at: start + Duration::from_millis(10),
        };
        let closed = start + Duration::from_millis(2);
        let opened = start + Duration::from_millis(5);
        control.update(MUTE, MUTE, closed);
        assert_eq!(control.blocked_prefix(&block, closed), BLOCK);
        control.update(MUTE, 0, opened);
        assert_eq!(control.blocked_prefix(&block, block.ready_at), BLOCK / 2);

        let older = CaptureBlock {
            captured_at: block.captured_at - Duration::from_millis(10),
            ..block
        };
        assert_eq!(control.blocked_prefix(&older, block.ready_at), BLOCK);

        control.update(PTT_MODE | PTT_PRESSED, PTT_MODE, closed);
        control.update(PTT_PRESSED, PTT_PRESSED, opened);
        control.update(PTT_PRESSED, 0, start + Duration::from_millis(8));
        control.update(PTT_PRESSED, PTT_PRESSED, start + Duration::from_millis(10));
        assert_eq!(control.blocked_prefix(&block, block.ready_at), BLOCK);
        let first_pressed = CaptureBlock {
            captured_at: block.ready_at,
            ..block
        };
        assert_eq!(control.blocked_prefix(&first_pressed, block.ready_at), 0);
    }

    #[test]
    fn activation_holds_the_gate_for_twenty_two_quiet_blocks() {
        let mut gate = Gate::default();
        assert!(!gate.open(Some(40), 5));
        assert!(gate.open(Some(40), 50));
        for _ in 0..22 {
            assert!(gate.open(Some(40), 5));
        }
        assert!(!gate.open(Some(40), 5));
        assert!(gate.open(Some(40), 50));
        assert!(gate.open(None, 0));
        assert!(!gate.open(Some(40), 5));
        assert_eq!(input_level(&[0; BLOCK]), 0);
    }

    #[test]
    fn a_closed_meter_resets_its_peak_and_reporting_interval() {
        let mut meter = Meter::default();
        assert_eq!(meter.update(Some(100)), None);
        assert_eq!(meter.update(None), None);
        for _ in 0..5 {
            assert_eq!(meter.update(Some(1)), None);
        }
        assert_eq!(meter.update(Some(15)), Some(15));
    }

    #[test]
    fn resampling_keeps_exact_ten_millisecond_frames() {
        for rate in [16_000, 44_100, 48_000, 96_000] {
            let mut block_count = 0;
            let mut framer = Framer::new(rate);
            let now = Instant::now();
            for _ in 0..rate / 10 {
                framer.push(
                    0.5,
                    |_| now,
                    |samples, _, _| {
                        assert_eq!(samples[BLOCK - 1], 16384);
                        block_count += 1;
                    },
                );
            }
            assert_eq!(block_count, 10);
        }
    }
}

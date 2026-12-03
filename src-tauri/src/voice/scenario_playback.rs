use super::{attach_remote_track, audio::Playback, diagnostics::PlaybackTiming, Mixer, PeerGain};
use livekit::prelude::RemoteAudioTrack;
use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

pub(crate) struct ScenarioPlayback {
    mixer: Arc<Mutex<Mixer>>,
    playback: Playback,
    timing: PlaybackTiming,
    rate: u32,
    previous_callback: Option<Instant>,
}

impl ScenarioPlayback {
    pub(crate) fn new(tracks: Vec<(RemoteAudioTrack, String)>, rate: u32) -> Self {
        let mixer = Arc::new(Mutex::new(Mixer::default()));
        for (track, player) in tracks {
            attach_remote_track(&mixer, track, player);
        }
        Self {
            mixer,
            playback: Playback::new(rate),
            timing: PlaybackTiming::default(),
            rate,
            previous_callback: None,
        }
    }

    pub(crate) fn render(&mut self, output: &mut [i16]) {
        let started = Instant::now();
        let frames = output.len();
        let interval = self
            .previous_callback
            .replace(started)
            .map(|at| started - at);
        let timing = self
            .playback
            .render(output.iter_mut(), 1.0, &self.mixer, |frame, sample| {
                *frame = (sample * 32768.0) as i16;
            });
        self.timing
            .record(interval, started.elapsed(), frames, self.rate, timing);
    }

    pub(crate) fn set_peer_gain(&self, player: &str, gain: PeerGain) {
        self.mixer
            .lock()
            .unwrap()
            .set_peer_gain(player.to_owned(), gain);
    }

    pub(crate) fn sample(&self) -> serde_json::Value {
        let pcm = self.mixer.try_lock().ok().map(|mut mix| mix.sample_pcm());
        serde_json::json!({ "pcm": pcm, "playback": self.timing.sample() })
    }
}

use iroh::EndpointId;
use livekit::webrtc::stats::InboundRtpStats;
use std::{
    fs::File,
    io::{BufWriter, Write},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::Instant,
};

const CAPACITY: usize = 200_000;
static TRACE: OnceLock<Mutex<Trace>> = OnceLock::new();

enum Event {
    Packet {
        peer: EndpointId,
        flow: u16,
        sequence: u16,
        timestamp: u32,
        ssrc: u32,
        payload_type: u8,
        bytes: usize,
    },
    Marker {
        sender: usize,
        receiver: Option<usize>,
        number: usize,
    },
    Phase {
        player: usize,
    },
    Rtc {
        sender: usize,
        receiver: usize,
        stats: Box<InboundRtpStats>,
    },
    Playout {
        receiver: usize,
        missed_periods: u64,
        max_lateness_us: u64,
        stats: Box<serde_json::Value>,
    },
}

struct Trace {
    start: Instant,
    events: Vec<(Instant, &'static str, Event)>,
}

pub(super) struct TraceFile(Option<PathBuf>);

impl TraceFile {
    pub(super) fn start(measure_uplink: bool) -> Result<Self, String> {
        if explicitly_disabled() {
            println!("RTP trace explicitly disabled for this comparison");
            return Ok(Self(None));
        }
        let path = std::env::var_os("DUIPIN_TEST_RTP_TRACE").map(PathBuf::from);
        if measure_uplink || path.is_some() {
            TRACE
                .set(Mutex::new(Trace {
                    start: Instant::now(),
                    events: Vec::with_capacity(CAPACITY),
                }))
                .map_err(|_| "RTP trace initialized twice")?;
        }
        Ok(Self(path))
    }

    pub(super) fn write(self) -> Result<(), String> {
        let Some(path) = self.0 else { return Ok(()) };
        let trace = TRACE.get().unwrap().lock().unwrap();
        if trace.events.len() == CAPACITY {
            return Err("RTP trace reached its capture limit".into());
        }
        let mut file = BufWriter::new(File::create(path).map_err(super::err)?);
        for (time, stage, event) in &trace.events {
            let us = time.saturating_duration_since(trace.start).as_micros();
            match event {
                Event::Packet {
                    peer,
                    flow,
                    sequence,
                    timestamp,
                    ssrc,
                    payload_type,
                    bytes,
                } => {
                    writeln!(
                        file,
                        "{stage},{us},{peer},{flow},{ssrc},{sequence},{timestamp},{payload_type},{bytes}"
                    )
                }
                Event::Phase { player } => writeln!(file, "{stage},{us},{}", player + 1),
                Event::Rtc {
                    sender,
                    receiver,
                    stats,
                } => {
                    let inbound = &stats.inbound;
                    writeln!(
                        file,
                        "{stage},{us},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                        sender + 1,
                        receiver + 1,
                        stats.stream.ssrc,
                        stats.received.packets_received,
                        stats.received.packets_lost,
                        stats.received.jitter,
                        inbound.jitter_buffer_emitted_count,
                        inbound.jitter_buffer_delay,
                        inbound.jitter_buffer_target_delay,
                        inbound.jitter_buffer_minimum_delay,
                        inbound.concealed_samples,
                        inbound.silent_concealed_samples,
                        inbound.inserted_samples_for_deceleration,
                        inbound.removed_samples_for_acceleration,
                    )
                }
                Event::Playout {
                    receiver,
                    missed_periods,
                    max_lateness_us,
                    stats,
                } => {
                    // The JSON object is the final quoted CSV field.
                    let stats = stats.to_string().replace('"', "\"\"");
                    writeln!(
                        file,
                        "{stage},{us},{},{missed_periods},{max_lateness_us},\"{stats}\"",
                        receiver + 1,
                    )
                }
                Event::Marker {
                    sender,
                    receiver,
                    number,
                } => {
                    let receiver = receiver.map_or(0, |receiver| receiver + 1);
                    writeln!(
                        file,
                        "{stage},{us},{},{receiver},{}",
                        sender + 1,
                        number + 1
                    )
                }
            }
            .map_err(super::err)?;
        }
        file.flush().map_err(super::err)
    }
}

pub(super) fn report_sfu_uplink(
    start: Instant,
    end: Instant,
    max_kbps: Option<f64>,
) -> Result<(), String> {
    if explicitly_disabled() {
        println!("SRTP uplink budget check skipped because the RTP trace is disabled");
        return Ok(());
    }
    let trace = TRACE.get().ok_or("SFU uplink capture was not started")?;
    let trace = trace.lock().unwrap();
    if trace.events.len() == CAPACITY {
        return Err("RTP trace reached its capture limit".into());
    }
    let mut packets = 0;
    let mut bytes = 0;
    for (at, stage, event) in &trace.events {
        if *stage == "sfu-out" && (start..end).contains(at) {
            if let Event::Packet { bytes: size, .. } = event {
                packets += 1;
                bytes += size;
            }
        }
    }
    if packets == 0 {
        return Err("no outbound SFU SRTP packets captured during the PCM probe".into());
    }
    let seconds = (end - start).as_secs_f64();
    let kbps = 8. * bytes as f64 / (seconds * 1000.);
    println!(
        "host uplink at the SFU proxy: {kbps:.1} kb/s SRTP, {packets} packets, {bytes} bytes over {seconds:.1} s"
    );
    if let Some(max_kbps) = max_kbps.filter(|&budget| kbps > budget) {
        return Err(format!(
            "host relay SRTP uplink exceeded budget ({kbps:.1} > {max_kbps:.0} kb/s)"
        ));
    }
    Ok(())
}

pub(super) fn report_guest_stall(
    (started, resumed): super::FaultWindow,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    use std::time::Duration;

    let trace = TRACE
        .get()
        .ok_or("guest stall requires RTP tracing")?
        .lock()
        .unwrap();
    let started = started.into_std();
    let resumed = resumed.into_std();
    let deadline = deadline.into_std();
    // Let the in-flight loopback datagrams ahead of the TCP hold drain.
    let held = started + Duration::from_millis(100)..resumed;
    let packets = |stage| {
        trace
            .events
            .iter()
            .filter(|(at, name, _)| *name == stage && held.contains(at))
            .count()
    };
    let sent = packets("guest-out");
    let forwarded = packets("sfu-in");
    let reverse = packets("guest-in");
    let mut last = held.start;
    let mut longest = Duration::ZERO;
    for (at, stage, _) in &trace.events {
        if *stage == "guest-in" && held.contains(at) {
            longest = longest.max(at.saturating_duration_since(last));
            last = *at;
        }
    }
    longest = longest.max(resumed.saturating_duration_since(last));
    println!("during guest stall: {sent} guest SRTP sent, {forwarded} reached SFU, {reverse} reverse received, longest reverse packet gap {longest:?}");
    if sent == 0 || forwarded != 0 || reverse == 0 {
        return Err("expected one-way guest uplink interruption".into());
    }
    for (phase, window) in [
        ("before", started - Duration::from_secs(2)..started),
        ("held", held),
        ("resumed", resumed..resumed + Duration::from_secs(3)),
        ("tail", deadline - Duration::from_secs(3)..deadline),
    ] {
        for sender in 0..=1 {
            let mut samples = trace
                .events
                .iter()
                .filter_map(|(at, _, event)| match event {
                    Event::Rtc {
                        sender: id, stats, ..
                    } if *id == sender && window.contains(at) => Some(stats),
                    _ => None,
                });
            let label = if sender == 0 {
                "host -> guest"
            } else {
                "guest -> host"
            };
            let missing = || format!("{phase} {label}: insufficient RTC samples");
            let first = samples.next().ok_or_else(missing)?;
            let last = samples.next_back().ok_or_else(missing)?;
            if first.stream.ssrc != last.stream.ssrc {
                return Err(format!("{phase} {label}: receive stream changed"));
            }
            let before = &first.inbound;
            let after = &last.inbound;
            let emitted = after
                .jitter_buffer_emitted_count
                .saturating_sub(before.jitter_buffer_emitted_count);
            let delay = |seconds: f64| {
                if emitted > 0 && seconds >= 0.0 {
                    format!("{:.1}", seconds * 1_000. / emitted as f64)
                } else {
                    "n/a".into()
                }
            };
            println!("{phase} {label}: jitter buffer residence={} ms, target={} ms, minimum={} ms, emitted={emitted}, concealed={} samples",
                delay(after.jitter_buffer_delay - before.jitter_buffer_delay),
                delay(after.jitter_buffer_target_delay - before.jitter_buffer_target_delay),
                delay(after.jitter_buffer_minimum_delay - before.jitter_buffer_minimum_delay),
                after.concealed_samples.saturating_sub(before.concealed_samples),
            );
            if phase == "tail" && emitted == 0 {
                return Err(format!("{label}: jitter buffer did not resume"));
            }
        }
    }
    Ok(())
}

fn record(at: Instant, stage: &'static str, event: Event) {
    if let Some(trace) = TRACE.get() {
        let mut trace = trace.lock().unwrap();
        if trace.events.len() < CAPACITY {
            trace.events.push((at, stage, event));
        }
    }
}

pub(crate) fn packet(stage: &'static str, peer: EndpointId, flow: u16, data: &[u8]) {
    // RTP and RTCP share the UDP transport. SRTP leaves these RTP header fields clear.
    if TRACE.get().is_none()
        || data.len() < 12
        || data[0] >> 6 != 2
        || (192..=223).contains(&data[1])
    {
        return;
    }
    record(
        Instant::now(),
        stage,
        Event::Packet {
            peer,
            flow,
            sequence: u16::from_be_bytes(data[2..4].try_into().unwrap()),
            timestamp: u32::from_be_bytes(data[4..8].try_into().unwrap()),
            ssrc: u32::from_be_bytes(data[8..12].try_into().unwrap()),
            payload_type: data[1] & 0x7f,
            bytes: data.len(),
        },
    );
}

pub(super) fn timeline_requested() -> bool {
    TRACE.get().is_some() && std::env::var_os("DUIPIN_TEST_RTP_TRACE").is_some()
}

fn explicitly_disabled() -> bool {
    std::env::var("DUIPIN_TEST_DISABLE_RTP_TRACE").as_deref() == Ok("1")
}

pub(super) fn phase(stage: &'static str, player: usize) {
    phase_at(stage, player, Instant::now());
}

pub(super) fn phase_at(stage: &'static str, player: usize, at: Instant) {
    record(at, stage, Event::Phase { player });
}

pub(super) fn rtc(sender: usize, receiver: usize, stats: InboundRtpStats) {
    record(
        Instant::now(),
        "rtc",
        Event::Rtc {
            sender,
            receiver,
            stats: Box::new(stats),
        },
    );
}

pub(super) fn playout(
    receiver: usize,
    at: Instant,
    missed_periods: u64,
    max_lateness_us: u64,
    stats: serde_json::Value,
) {
    record(
        at,
        "playout",
        Event::Playout {
            receiver,
            missed_periods,
            max_lateness_us,
            stats: Box::new(stats),
        },
    );
}

pub(super) fn marker(
    stage: &'static str,
    sender: usize,
    receiver: Option<usize>,
    number: usize,
    at: Instant,
) {
    record(
        at,
        stage,
        Event::Marker {
            sender,
            receiver,
            number,
        },
    );
}

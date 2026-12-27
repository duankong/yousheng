use std::{
    future::Future,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{tcp, TcpListener, TcpStream},
    sync::{mpsc, oneshot},
    time::{sleep_until, timeout, timeout_at, Instant},
};

const BUFFER_LIMIT: usize = 4096;
const STALL_ENV: &str = "DUIPIN_TEST_HOST_RELAY_STALL_MS";
const GUEST_STALL_ENV: &str = "DUIPIN_TEST_GUEST_UPLINK_STALL_MS";

pub(in crate::scenario_tests) struct HostRelayStallReport {
    pub started_at: Instant,
    pub resumed_at: Instant,
    pub held_bytes: usize,
    pub buffer_limit: usize,
}

type StallRequest = oneshot::Sender<HostRelayStallReport>;

struct HostRelayProbe {
    stats: Arc<HostRelayStats>,
    stall: Option<(Duration, mpsc::Sender<StallRequest>)>,
}

#[derive(Default)]
struct HostRelayStats {
    outgoing_bytes: AtomicU64,
    closing: AtomicBool,
    stall_window: OnceLock<(Instant, Instant)>,
}

// The accounting and trigger belong to the measured scenario. Only its host
// gets the proxy URL, and the single-connection fixture rejects extra callers.
tokio::task_local! {
    static HOST_RELAY_PROBE: HostRelayProbe;
}

pub(super) fn requested_stall() -> Result<Option<Duration>, String> {
    let (name, range) = if guest_uplink_stall_requested() {
        if std::env::var_os(STALL_ENV).is_some() {
            return Err("choose one relay stall direction".into());
        }
        (GUEST_STALL_ENV, 3_000..=12_000)
    } else {
        (STALL_ENV, 1..=5_000)
    };
    match std::env::var_os(name) {
        Some(value) => value
            .to_str()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| range.contains(value))
            .map(|value| Some(Duration::from_millis(value)))
            .ok_or_else(|| format!("{name} must be in {range:?} ms")),
        None => Ok(None),
    }
}

pub(in crate::scenario_tests) fn host_relay_stall_requested() -> bool {
    std::env::var_os(STALL_ENV).is_some() || guest_uplink_stall_requested()
}

pub(in crate::scenario_tests) fn guest_uplink_stall_requested() -> bool {
    std::env::var_os(GUEST_STALL_ENV).is_some()
}

pub(in crate::scenario_tests) fn stall_window() -> Option<(Instant, Instant)> {
    HOST_RELAY_PROBE.with(|probe| probe.stats.stall_window.get().copied())
}

pub(in crate::scenario_tests) fn begin_teardown() {
    let _ = HOST_RELAY_PROBE.try_with(|probe| probe.stats.closing.store(true, Ordering::Relaxed));
}

pub(in crate::scenario_tests) fn host_relay_outgoing_bytes() -> Option<u64> {
    HOST_RELAY_PROBE
        .try_with(|probe| probe.stats.outgoing_bytes.load(Ordering::Relaxed))
        .ok()
}

pub(in crate::scenario_tests) async fn stall_host_relay(
) -> Result<Option<HostRelayStallReport>, String> {
    let Some((duration, requests)) = HOST_RELAY_PROBE
        .try_with(|probe| probe.stall.clone())
        .ok()
        .flatten()
    else {
        return Ok(None);
    };
    let (ack, report) = oneshot::channel();
    let report = timeout(duration + Duration::from_secs(3), async {
        requests
            .send(ack)
            .await
            .map_err(|_| "host relay proxy cannot be stalled again")?;
        report
            .await
            .map_err(|_| "host relay stream closed before the stall finished")
    })
    .await
    .map_err(|_| "host relay stall timed out")??;
    if report.held_bytes == 0 {
        return Err("no bytes arrived in the stalled relay direction".into());
    }
    Ok(Some(report))
}

pub(super) async fn with_host_proxy<F: Future<Output = Result<(), String>>>(
    relay: SocketAddr,
    duration: Option<Duration>,
    test: F,
) -> Result<(), String> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|error| error.to_string())?;
    let address = listener.local_addr().map_err(|error| error.to_string())?;
    let url = url::Url::parse(&format!("http://{address}")).map_err(|error| error.to_string())?;
    let (requests, receiver) = mpsc::channel(1);
    let stats = Arc::new(HostRelayStats::default());
    let probe = HostRelayProbe {
        stats: stats.clone(),
        stall: duration.map(|delay| (delay, requests)),
    };
    let serve = serve(listener, relay, duration, receiver, &stats);
    let test = HOST_RELAY_PROBE.scope(
        probe,
        crate::network::TEST_HOST_RELAY_PROXY.scope(url, test),
    );
    tokio::select! {
        biased;
        result = serve => result.map_err(|error| format!("host relay proxy: {error}")),
        result = test => {
            let bytes = stats.outgoing_bytes.load(Ordering::Relaxed);
            println!("host relay proxy forwarded {bytes} TCP payload bytes toward the relay after CONNECT");
            result?;
            if bytes == 0 {
                return Err("host relay proxy did not carry traffic".into());
            }
            if duration.is_some() && stats.stall_window.get().is_none() {
                return Err("requested host relay stall did not complete with held bytes".into());
            }
            Ok(())
        }
    }
}

async fn serve(
    listener: TcpListener,
    address: SocketAddr,
    duration: Option<Duration>,
    requests: mpsc::Receiver<StallRequest>,
    stats: &HostRelayStats,
) -> io::Result<()> {
    let host = wait_for_connect(&listener, address).await?;
    let first = connect_and_copy(host, address, duration, requests, stats);
    let extra_connect = wait_for_connect(&listener, address);
    tokio::pin!(extra_connect);
    tokio::select! {
        biased;
        extra = &mut extra_connect => { extra?; }
        result = first => {
            // Windows can reset CONNECT when the endpoints close. Preserve the
            // finished measurement and let the test flush its trace in that case.
            if let Err(error) = result {
                if error.kind() != io::ErrorKind::ConnectionReset || !stats.closing.load(Ordering::Relaxed) {
                    return Err(error);
                }
            }
            extra_connect.await?;
        }
    }
    Err(io::Error::other("expected exactly one host CONNECT"))
}

async fn wait_for_connect(listener: &TcpListener, address: SocketAddr) -> io::Result<TcpStream> {
    let connect = format!("CONNECT {address} HTTP/1.1\r\n");
    let ping = format!("GET http://{address}/ping HTTP/1.1\r\n");
    let portal = format!("GET http://{}/generate_204 HTTP/1.1\r\n", address.ip());
    loop {
        let (mut host, _) = listener.accept().await?;
        let mut header = [0; BUFFER_LIMIT];
        let Ok(Ok(size)) =
            timeout(Duration::from_secs(3), read_header(&mut host, &mut header)).await
        else {
            continue;
        };
        let header = &header[..size];
        if header.starts_with(connect.as_bytes()) {
            return Ok(host);
        }
        // Iroh also sends latency and captive portal probes through its HTTP proxy.
        // Forward only these fixed local requests outside the measured CONNECT.
        let probe = if header.starts_with(ping.as_bytes()) {
            Some(("/ping", ping.len()))
        } else if header.starts_with(portal.as_bytes()) {
            Some(("/generate_204", portal.len()))
        } else {
            None
        };
        if let Some((path, request_line_len)) = probe {
            let forward = async {
                let mut relay = TcpStream::connect(address).await?;
                let request = format!("GET {path} HTTP/1.1\r\nConnection: close\r\n");
                relay.write_all(request.as_bytes()).await?;
                relay.write_all(&header[request_line_len..]).await?;
                tokio::io::copy(&mut relay, &mut host).await?;
                host.shutdown().await
            };
            let _ = timeout(Duration::from_secs(3), forward).await;
        }
    }
}

async fn read_header(host: &mut TcpStream, header: &mut [u8]) -> io::Result<usize> {
    // Read exactly through the headers so no subsequent CONNECT bytes are consumed.
    for size in 1..=header.len() {
        host.read_exact(&mut header[size - 1..size]).await?;
        if header[..size].ends_with(b"\r\n\r\n") {
            return Ok(size);
        }
    }
    Err(io::Error::other("local relay proxy header too large"))
}

async fn connect_and_copy(
    mut host: TcpStream,
    address: SocketAddr,
    duration: Option<Duration>,
    requests: mpsc::Receiver<StallRequest>,
    stats: &HostRelayStats,
) -> io::Result<()> {
    let mut relay = TcpStream::connect(address).await?;
    host.set_nodelay(true)?;
    relay.set_nodelay(true)?;
    host.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    println!("host relay proxy established one CONNECT to {address}");

    let (host_read, host_write) = host.split();
    let (relay_read, relay_write) = relay.split();
    // For a single guest, holding relay -> host stalls the guest's uplink,
    // including QUIC acknowledgements. The opposite TCP half keeps forwarding.
    let stall = duration.map(|delay| (delay, requests));
    let (outgoing, incoming) = if guest_uplink_stall_requested() {
        (None, stall)
    } else {
        (stall, None)
    };
    tokio::try_join!(
        copy_direction(host_read, relay_write, outgoing, stats, true),
        copy_direction(relay_read, host_write, incoming, stats, false)
    )?;
    Ok(())
}

async fn copy_direction(
    mut reader: tcp::ReadHalf<'_>,
    mut writer: tcp::WriteHalf<'_>,
    mut stall: Option<(Duration, mpsc::Receiver<StallRequest>)>,
    stats: &HostRelayStats,
    outgoing: bool,
) -> io::Result<()> {
    let mut buffer = [0; BUFFER_LIMIT];
    loop {
        let size = tokio::select! {
            biased;
            request = async { stall.as_mut()?.1.recv().await }, if stall.is_some() => {
                let (delay, _) = stall.take().unwrap();
                let Some(request) = request else { continue };
                let started_at = Instant::now();
                let resume_at = started_at + delay;
                // Hold at most a single read. Further bytes stay in the kernel TCP
                // buffers. The independent reverse copy continues to run.
                let held_bytes = match timeout_at(resume_at, reader.read(&mut buffer)).await {
                    Ok(result) => result?,
                    Err(_) => 0,
                };
                sleep_until(resume_at).await;
                let resumed_at = Instant::now();
                if held_bytes > 0 {
                    stats.stall_window.set((started_at, resumed_at)).unwrap();
                }
                let _ = request.send(HostRelayStallReport {
                    started_at,
                    resumed_at,
                    held_bytes,
                    buffer_limit: buffer.len(),
                });
                held_bytes
            }
            read = reader.read(&mut buffer) => read?,
        };
        if size == 0 {
            return writer.shutdown().await;
        }
        writer.write_all(&buffer[..size]).await?;
        if outgoing {
            stats
                .outgoing_bytes
                .fetch_add(size as u64, Ordering::Relaxed);
        }
    }
}

async fn connect_test_host(relay: &TcpListener) -> (TcpStream, TcpStream) {
    let address = relay.local_addr().unwrap();
    let proxy = crate::network::TEST_HOST_RELAY_PROXY.with(|url| url.port().unwrap());
    let mut host = TcpStream::connect((Ipv4Addr::LOCALHOST, proxy))
        .await
        .unwrap();
    host.write_all(format!("CONNECT {address} HTTP/1.1\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = [0; 39];
    host.read_exact(&mut response).await.unwrap();
    assert_eq!(&response, b"HTTP/1.1 200 Connection Established\r\n\r\n");
    let (mut relay, _) = relay.accept().await.unwrap();
    host.write_all(b"warmup").await.unwrap();
    let mut warmup = [0; 6];
    relay.read_exact(&mut warmup).await.unwrap();
    assert_eq!(&warmup, b"warmup");
    (host, relay)
}

#[tokio::test]
async fn relay_probes_do_not_consume_the_host_connect_slot() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let relay = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = relay.local_addr().unwrap();
    let probe = |target: String, expected: &'static str| {
        let relay = &relay;
        async move {
            let port = crate::network::TEST_HOST_RELAY_PROXY.with(|url| url.port().unwrap());
            let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();
            client
                .write_all(format!("GET {target} HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let (mut server, _) = relay.accept().await.unwrap();
            let mut request = String::new();
            BufReader::new(&mut server)
                .read_line(&mut request)
                .await
                .unwrap();
            assert_eq!(request, format!("GET {expected} HTTP/1.1\r\n"));
            let response = b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n";
            server.write_all(response).await.unwrap();
            server.shutdown().await.unwrap();
            let mut result = Vec::new();
            client.read_to_end(&mut result).await.unwrap();
            assert_eq!(result, response);
        }
    };
    let exchange = async {
        probe(format!("http://{address}/ping"), "/ping").await;
        assert_eq!(host_relay_outgoing_bytes(), Some(0));
        let (_host, _upstream) = connect_test_host(&relay).await;
        probe(
            format!("http://{}/generate_204", address.ip()),
            "/generate_204",
        )
        .await;
        assert_eq!(host_relay_outgoing_bytes(), Some(6));
        Ok(())
    };
    timeout(
        Duration::from_secs(5),
        with_host_proxy(address, None, exchange),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn relay_proxy_rejects_a_requested_stall_that_was_never_triggered() {
    let relay = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = relay.local_addr().unwrap();
    let exchange = async {
        let _connected = connect_test_host(&relay).await;
        Ok(())
    };
    let result = timeout(
        Duration::from_secs(5),
        with_host_proxy(address, Some(Duration::from_millis(300)), exchange),
    )
    .await
    .unwrap();
    assert_eq!(
        result.unwrap_err(),
        "requested host relay stall did not complete with held bytes"
    );
}

#[tokio::test]
async fn host_relay_stall_holds_a_bounded_chunk_and_keeps_reverse_traffic_live() {
    let relay = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let relay_addr = relay.local_addr().unwrap();
    let duration = Duration::from_millis(300);
    let exchange = async {
        let (mut host, mut relay) = connect_test_host(&relay).await;
        let before = host_relay_outgoing_bytes().unwrap();
        let send_while_stalled = async {
            // Poll the trigger before sending the remaining test bytes.
            tokio::task::yield_now().await;
            let packet: Vec<u8> = (0..9000).map(|index| (index % 251) as u8).collect();
            host.write_all(&packet).await.unwrap();
            relay.write_all(b"reverse").await.unwrap();
            let mut reverse = [0; 7];
            host.read_exact(&mut reverse).await.unwrap();
            let reverse_at = Instant::now();
            assert_eq!(&reverse, b"reverse");
            assert_eq!(host_relay_outgoing_bytes(), Some(before));
            let mut received = vec![0; packet.len()];
            relay.read_exact(&mut received).await.unwrap();
            assert_eq!(received, packet);
            assert_eq!(host_relay_outgoing_bytes(), Some(before + 9000));
            reverse_at
        };
        let (report, reverse_at) = tokio::join!(biased; stall_host_relay(), send_while_stalled);
        let report = report?.unwrap();
        assert!(reverse_at < report.resumed_at);
        assert!(report.resumed_at - report.started_at >= duration);
        assert!((1..=4096).contains(&report.held_bytes));
        Ok(())
    };
    timeout(
        Duration::from_secs(5),
        with_host_proxy(relay_addr, Some(duration), exchange),
    )
    .await
    .unwrap()
    .unwrap();
}

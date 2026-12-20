//! Internet speed test (TS SpeedtestHelper, `api/System/SpeedtestApi`): ping, download and upload
//! against the speed test server, with the progress published as `notify_speedtest_update`.
//!
//! Deviations: the upload bodies carry a `Content-Length` (TS sent them chunked); ping and upload
//! requests give up after a while, and a stalled download ends at its deadline.
use crate::{abstracts::api::{api_error, FnApi}, internal::{log, runtime}, macros::js, server::{apis::register, registry}};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::{net::Ipv4Addr, sync::{atomic::{AtomicU64, Ordering}, Arc, LazyLock, Mutex, MutexGuard}, time::{Duration, Instant}};

const BASE_URL: &str = "https://brrt.tludwig.dev";
const NOTIFY_INTERVAL: Duration = Duration::from_millis(150);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The sizes and timings of a run (a parameter so the tests take milliseconds).
#[derive(Clone)]
struct Params { base: String, ping_samples: usize, download_streams: usize, download: Duration, upload_streams: usize, upload_bytes: u64, upload_chunk: u64 }

impl Default for Params {
    fn default() -> Self {
        Self { base: BASE_URL.into(), ping_samples: 5, download_streams: 6, download: Duration::from_secs(12), upload_streams: 6, upload_bytes: 20 * 1024 * 1024, upload_chunk: 256 * 1024 }
    }
}

/// The tests never reach the real server: they get an address nothing listens on unless they override it.
#[cfg(test)]
static TEST_PARAMS: Mutex<Option<Params>> = Mutex::new(None);

fn params() -> Params {
    #[cfg(test)]
    return TEST_PARAMS.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| Params { base: "http://127.0.0.1:9".into(), ..Params::default() });
    #[cfg(not(test))]
    Params::default()
}

// ---- state ----------------------------------------------------------------------------------

#[derive(Clone)]
struct Speedtest { running: bool, stage: &'static str, ping_ms: Option<f64>, download_mbps: Option<f64>, upload_mbps: Option<f64>, error: Option<String>, started_at: Option<String>, finished_at: Option<String> }

impl Default for Speedtest {
    fn default() -> Self { Self { running: false, stage: "idle", ping_ms: None, download_mbps: None, upload_mbps: None, error: None, started_at: None, finished_at: None } }
}

impl Speedtest {
    fn to_json(&self) -> Value {
        let number = |value: Option<f64>| value.map_or(Value::Null, js::number);
        json!({"running": self.running, "stage": self.stage, "ping_ms": number(self.ping_ms), "download_mbps": number(self.download_mbps), "upload_mbps": number(self.upload_mbps),
            "error": self.error, "started_at": self.started_at, "finished_at": self.finished_at})
    }
}

#[derive(Default)]
struct Shared { state: Speedtest, last_notify: Option<Instant> }

static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(Default::default);

fn shared() -> MutexGuard<'static, Shared> { SHARED.lock().unwrap_or_else(|e| e.into_inner()) }

fn now_iso() -> String { chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true) }

/// TS `getSpeedtestState`.
pub fn state() -> Value { shared().state.to_json() }

/// Changes the state; the notify is sent when forced or when the last one is old enough.
fn change(force: bool, update: impl FnOnce(&mut Speedtest)) {
    let payload = {
        let mut shared = shared();
        update(&mut shared.state);
        let due = force || shared.last_notify.is_none_or(|at| at.elapsed() >= NOTIFY_INTERVAL);
        if due { shared.last_notify = Some(Instant::now()); Some(shared.state.to_json()) } else { None }
    };
    if let Some(payload) = payload { registry::notify("notify_speedtest_update", payload); }
}

/// Publishes the idle state, so clients that connect have one to start with.
pub fn init() { change(true, |_| {}); }

// ---- measuring ------------------------------------------------------------------------------

fn mbps(bytes: u64, start: Instant) -> f64 { bytes as f64 * 8.0 / start.elapsed().as_secs_f64().max(0.001) / 1_000_000.0 }

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    sorted.get(sorted.len() / 2).copied().unwrap_or(0.0)
}

fn url(params: &Params, path: &str) -> String { format!("{}{path}?n={}", params.base, rand::random::<f64>()) }

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

/// TS `family: 4`: the download connections are IPv4 only.
static DOWNLOAD_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder().local_address(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED)).pool_max_idle_per_host(6).build().unwrap_or_default()
});

fn check(response: &reqwest::Response, message: &str) -> Result<()> {
    if response.status().is_success() { Ok(()) } else { bail!("{message}: HTTP {}", response.status().as_u16()) }
}

async fn measure_ping(params: &Params) -> Result<f64> {
    let mut samples = Vec::new();
    for _ in 0..params.ping_samples {
        let start = Instant::now();
        let response = CLIENT.get(url(params, "/upload")).header("cache-control", "no-store").timeout(REQUEST_TIMEOUT).send().await?;
        check(&response, "speedtest ping failed")?;
        response.bytes().await?;
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
        let ping = median(&samples);
        change(true, |state| state.ping_ms = Some(ping));
    }
    Ok(median(&samples))
}

/// One download request; ends at the deadline (an error after it is the expected end).
async fn download_once(params: &Params, deadline: tokio::time::Instant, start: Instant, total: &AtomicU64) -> Result<()> {
    let sent = DOWNLOAD_CLIENT.get(url(params, "/downloading")).header("cache-control", "no-cache").send();
    let mut response = match tokio::time::timeout_at(deadline, sent).await {
        Err(_) => return Ok(()),
        Ok(Ok(response)) => response,
        Ok(Err(error)) => return if tokio::time::Instant::now() >= deadline { Ok(()) } else { Err(error.into()) },
    };
    check(&response, "speedtest download failed")?;
    loop {
        match tokio::time::timeout_at(deadline, response.chunk()).await {
            Err(_) => return Ok(()),
            Ok(Ok(Some(chunk))) => {
                if tokio::time::Instant::now() >= deadline { return Ok(()); }
                let received = total.fetch_add(chunk.len() as u64, Ordering::Relaxed) + chunk.len() as u64;
                let speed = mbps(received, start);
                change(false, |state| state.download_mbps = Some(speed));
            }
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(error)) => return if tokio::time::Instant::now() >= deadline { Ok(()) } else { Err(error.into()) },
        }
    }
}

async fn measure_download(params: &Params) -> Result<f64> {
    let start = Instant::now();
    let deadline = tokio::time::Instant::now() + params.download;
    let total = Arc::new(AtomicU64::new(0));
    let workers = (0..params.download_streams).map(|_| {
        let (params, total) = (params.clone(), total.clone());
        async move { while tokio::time::Instant::now() < deadline { download_once(&params, deadline, start, &total).await?; } Ok::<(), anyhow::Error>(()) }
    });
    futures_util::future::try_join_all(workers).await?;
    let speed = mbps(total.load(Ordering::Relaxed), start);
    change(true, |state| state.download_mbps = Some(speed));
    Ok(speed)
}

async fn measure_upload(params: &Params) -> Result<f64> {
    let start = Instant::now();
    let total = Arc::new(AtomicU64::new(0));
    let streams = (0..params.upload_streams).map(|_| {
        let (params, total) = (params.clone(), total.clone());
        async move {
            // The progress is counted as the body is pulled.
            let body = futures_util::stream::unfold(0u64, {
                let (params, total) = (params.clone(), total.clone());
                move |sent| {
                    let (params, total) = (params.clone(), total.clone());
                    async move {
                        if sent >= params.upload_bytes { return None; }
                        let size = params.upload_chunk.min(params.upload_bytes - sent);
                        let sent_total = total.fetch_add(size, Ordering::Relaxed) + size;
                        let speed = mbps(sent_total, start);
                        change(false, |state| state.upload_mbps = Some(speed));
                        Some((Ok::<Vec<u8>, std::io::Error>(vec![0u8; size as usize]), sent + size))
                    }
                }
            });
            let response = CLIENT.post(url(&params, "/upload")).header("content-length", params.upload_bytes).body(reqwest::Body::wrap_stream(body)).timeout(REQUEST_TIMEOUT * 2).send().await?;
            check(&response, "speedtest upload failed")?;
            response.bytes().await?;
            Ok::<(), anyhow::Error>(())
        }
    });
    futures_util::future::try_join_all(streams).await?;
    let speed = mbps(total.load(Ordering::Relaxed), start);
    change(true, |state| state.upload_mbps = Some(speed));
    Ok(speed)
}

/// TS `executeSpeedtest` after the state is set.
async fn execute(params: Params) {
    let result: Result<(f64, f64, f64)> = async {
        log::regular("start speedtest");
        let ping = measure_ping(&params).await?;
        change(true, |state| { state.ping_ms = Some(ping); state.stage = "download"; });
        let download = measure_download(&params).await?;
        change(true, |state| { state.download_mbps = Some(download); state.stage = "upload"; });
        let upload = measure_upload(&params).await?;
        change(true, |state| { state.running = false; state.stage = "finished"; state.upload_mbps = Some(upload); state.finished_at = Some(now_iso()); });
        Ok((ping, download, upload))
    }.await;
    match result {
        Ok((ping, download, upload)) => log::regular(&format!("speedtest finished: ping={ping:.0}ms download={download:.1}Mbps upload={upload:.1}Mbps")),
        Err(error) => {
            let message = error.to_string();
            log::warn(&format!("speedtest failed: {message}"));
            change(true, |state| { state.running = false; state.stage = "error"; state.error = Some(message); state.finished_at = Some(now_iso()); });
        }
    }
}

/// TS `startSpeedtest`: the state right after starting, `None` when a test is already running.
/// The state is set before the work is spawned, so the answer already shows the first stage.
fn start() -> Option<Value> {
    {
        let mut shared = shared();
        if shared.state.running { return None; }
        shared.state = Speedtest { running: true, stage: "ping", started_at: Some(now_iso()), ..Speedtest::default() };
        shared.last_notify = None;
    }
    change(true, |_| {});
    let started = state();
    let params = params();
    runtime::spawn(execute(params));
    Some(started)
}

pub fn register_apis() -> Result<(), String> {
    register(FnApi::post("speedtest", "speedtest", |data| async move {
        let action = data.get("action").filter(|value| !value.is_null()).map_or_else(|| "start".to_owned(), js::to_string).to_lowercase();
        match action.as_str() {
            "status" | "get" => json!({"status": "okay", "speedtest": state()}),
            "start" | "run" => match start() {
                Some(started) => json!({"status": "okay", "speedtest": started}),
                None => json!({"status": "busy", "speedtest": state()}),
            },
            other => api_error(anyhow!("unknown speedtest action: {other}")),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpListener};

    /// The state is global, so these tests run one after another.
    static SERIAL: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

    /// A speed test server: `GET /upload` and `POST /upload` answer `ping_status`, `/downloading` streams data.
    async fn serve(ping_status: u16) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut buffer = [0u8; 65536];
                    let (head_end, length) = loop {
                        let Ok(read) = socket.read(&mut buffer).await else { return };
                        if read == 0 { return; }
                        data.extend_from_slice(&buffer[..read]);
                        let text = String::from_utf8_lossy(&data).into_owned();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let length = text[..end].lines().find_map(|line| line.to_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
                            break (end + 4, length);
                        }
                    };
                    let head = String::from_utf8_lossy(&data[..head_end]).into_owned();
                    while data.len() < head_end + length {
                        let Ok(read) = socket.read(&mut buffer).await else { return };
                        if read == 0 { return; }
                        data.extend_from_slice(&buffer[..read]);
                    }
                    if head.starts_with("GET /downloading") {
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n").await;
                        let block = vec![1u8; 32768];
                        for _ in 0..200 { if socket.write_all(&block).await.is_err() { return; } tokio::time::sleep(Duration::from_millis(5)).await; }
                    } else {
                        let _ = socket.write_all(format!("HTTP/1.1 {ping_status} X\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok").as_bytes()).await;
                    }
                });
            }
        });
        format!("http://{address}")
    }

    fn use_server(base: String) {
        *TEST_PARAMS.lock().unwrap() = Some(Params { base, ping_samples: 3, download_streams: 2, download: Duration::from_millis(300), upload_streams: 2, upload_bytes: 512 * 1024, upload_chunk: 64 * 1024 });
        *shared() = Shared::default();
    }

    async fn finished() -> Value {
        for _ in 0..200 { tokio::time::sleep(Duration::from_millis(50)).await; if state()["running"] == false { break; } }
        state()
    }

    #[tokio::test]
    async fn the_tests_never_reach_the_real_server() {
        let _guard = SERIAL.lock().await;
        *TEST_PARAMS.lock().unwrap() = None;
        assert!(!params().base.contains("tludwig"));
        assert_eq!(params().base, "http://127.0.0.1:9");
    }

    #[test]
    fn medians_and_speeds() {
        assert_eq!((median(&[5.0, 1.0, 3.0]), median(&[4.0, 1.0]), median(&[])), (3.0, 4.0, 0.0));
        let start = Instant::now() - Duration::from_secs(2);
        assert!((mbps(2_500_000, start) - 10.0).abs() < 0.5);
    }

    #[test]
    fn the_state_has_the_ts_shape() {
        let json = Speedtest::default().to_json();
        assert_eq!(json.to_string(), r#"{"running":false,"stage":"idle","ping_ms":null,"download_mbps":null,"upload_mbps":null,"error":null,"started_at":null,"finished_at":null}"#);
    }

    #[tokio::test]
    async fn a_run_measures_ping_download_and_upload() {
        let _guard = SERIAL.lock().await;
        use_server(serve(200).await);
        let started = start().unwrap();
        assert_eq!((started["running"].clone(), started["stage"].clone(), started["ping_ms"].clone()), (json!(true), json!("ping"), Value::Null));
        assert!(start().is_none(), "a second start while running is busy");
        let result = finished().await;
        assert_eq!((result["stage"].clone(), result["error"].clone()), (json!("finished"), Value::Null), "{result}");
        for key in ["ping_ms", "download_mbps", "upload_mbps"] { assert!(result[key].as_f64().is_some_and(|value| value > 0.0), "{key}: {result}"); }
        assert!(result["finished_at"].as_str().unwrap().ends_with('Z'));
        assert!(start().is_some(), "a new run can start afterwards");
        finished().await;
        *TEST_PARAMS.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn a_failing_server_ends_in_the_error_stage() {
        let _guard = SERIAL.lock().await;
        use_server(serve(500).await);
        start().unwrap();
        let result = finished().await;
        assert_eq!((result["stage"].clone(), result["running"].clone(), result["error"].clone()), (json!("error"), json!(false), json!("speedtest ping failed: HTTP 500")));
        assert!(result["finished_at"].is_string());
        // nothing listens on the default test address
        *TEST_PARAMS.lock().unwrap() = None;
        *shared() = Shared::default();
        start().unwrap();
        assert_eq!(finished().await["stage"], "error");
    }
}

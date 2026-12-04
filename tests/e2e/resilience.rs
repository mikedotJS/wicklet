//! Timeouts, memory limits, recycling, queues and isolation.

use crate::harness::{client, service, socket, Server};
use std::time::{Duration, Instant};

fn chaos(extra: &str) -> Server {
    Server::start(&format!(
        "{}{}",
        socket("chaos"),
        service("chaos", "chaos", extra)
    ))
}

async fn get(s: &Server, path: &str) -> (u16, String) {
    let r = client().get(s.path(path)).send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

async fn generation(s: &Server) -> String {
    let (status, body) = get(s, "/generation").await;
    assert_eq!(status, 200, "{body}");
    body
}

/// The runtime must answer `expected`, be replaced, and keep serving.
async fn assert_recycled(s: &mut Server, path: &str, expected: u16) {
    let before = generation(s).await;
    let started = Instant::now();
    let (status, body) = get(s, path).await;
    assert_eq!(status, expected, "{path}: {body}");
    assert!(started.elapsed() < Duration::from_secs(10), "{path} hung");
    assert_ne!(generation(s).await, before, "{path} kept the same runtime");
    assert!(s.alive(), "{path} killed the process");
}

#[tokio::test]
async fn runaway_handlers_time_out() {
    let mut s = chaos("timeout_ms = 500");
    for path in ["/spin", "/await-spin", "/microtask-spin", "/never"] {
        assert_recycled(&mut s, path, 504).await;
    }
}

#[tokio::test]
async fn uncaught_errors_discard_the_runtime() {
    let mut s = chaos("");
    assert_recycled(&mut s, "/uncaught", 500).await;
    assert_recycled(&mut s, "/not-a-response", 500).await;
    // The response is sent before the stray timer error is noticed.
    assert_recycled(&mut s, "/timer-throws", 200).await;

    let before = generation(&s).await;
    // Depending on timing the error beats the flush of the response head.
    if let Ok(r) = client().get(s.path("/broken-stream")).send().await {
        assert_eq!(r.status(), 200);
        assert!(r.bytes().await.is_err(), "a truncated body looked complete");
    }
    assert_ne!(generation(&s).await, before);
}

#[tokio::test]
async fn memory_limit_discards_the_runtime() {
    let mut s = chaos("memory_limit_mb = 16");
    // Hono's onError answers 500, yet the runtime must not survive.
    assert_recycled(&mut s, "/oom", 500).await;
    assert_recycled(&mut s, "/oom-bytes", 500).await;
    let (status, _) = get(&s, "/stack").await;
    assert!(status == 500, "stack overflow -> {status}");
    assert!(s.alive());
}

#[tokio::test]
async fn native_apis_survive_an_exhausted_heap() {
    let mut s = chaos("memory_limit_mb = 8\ntimeout_ms = 3000");
    for slack in [0, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 500, 2000] {
        let (status, body) = get(&s, &format!("/brink/{slack}")).await;
        assert!(s.alive(), "slack {slack} killed the process");
        assert!(
            [200, 500, 504].contains(&status),
            "{slack}: {status} {body}"
        );
        assert_eq!(get(&s, "/generation").await.0, 200, "slack {slack}");
    }
}

#[tokio::test]
async fn discarding_with_pending_work_is_safe() {
    let mut s = chaos("");
    for _ in 0..20 {
        assert_eq!(get(&s, "/leftovers").await.0, 200);
        assert_recycled(&mut s, "/uncaught", 500).await;
    }
    assert_eq!(get(&s, "/unhandled").await.0, 200);
    s.expect_log("unhandled rejection");
}

#[tokio::test]
async fn wait_until_runs_after_the_response() {
    let mut s = chaos("");
    let before = generation(&s).await;
    let started = Instant::now();
    assert_eq!(get(&s, "/wait-until").await, (200, "now".into()));
    assert!(started.elapsed() < Duration::from_millis(150));
    // The instance stays busy until the background work ends.
    assert_eq!(generation(&s).await, before);
    assert!(started.elapsed() >= Duration::from_millis(180));
    s.expect_log("wait-until finished");
    s.expect_log("waitUntil rejected");
}

#[tokio::test]
async fn failures_stay_in_their_service() {
    let mut s = Server::start(&format!(
        "[[socket]]\nlisten = \"127.0.0.1:0\"\nroutes = [{{ path = \"/hits\", service = \"calm\" }}, {{ service = \"chaos\" }}]\n{}{}",
        service("chaos", "chaos", "timeout_ms = 1000"),
        service("calm", "other", ""),
    ));
    assert_eq!(get(&s, "/hits").await.1, r#"{"hits":1,"shared":null}"#);
    let url = s.path("/spin");
    let spinning = tokio::spawn(async move { client().get(url).send().await.unwrap().status() });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    assert_eq!(get(&s, "/hits").await.0, 200);
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(spinning.await.unwrap(), 504);
    assert_recycled(&mut s, "/uncaught", 500).await;
    // The other service kept its state: it was never restarted.
    assert_eq!(get(&s, "/hits").await.1, r#"{"hits":3,"shared":null}"#);
}

fn api_pool(extra: &str) -> Server {
    Server::start(&format!(
        "{}[admin]\nlisten = \"127.0.0.1:0\"\n{}{}",
        socket("api"),
        service(
            "api",
            "api",
            &format!("bindings.OTHER = {{ service = \"other\" }}\n{extra}")
        ),
        service("other", "other", "")
    ))
}

async fn burst(s: &Server, count: usize) -> Vec<u16> {
    let c = client();
    let requests = (0..count).map(|_| {
        let request = c.get(s.path("/sleep/300"));
        async move { request.send().await.unwrap().status().as_u16() }
    });
    futures_util::future::join_all(requests).await
}

#[tokio::test]
async fn instances_run_requests_in_parallel() {
    let s = api_pool("instances = 4");
    let started = Instant::now();
    assert_eq!(burst(&s, 4).await, [200; 4]);
    assert!(started.elapsed() < Duration::from_millis(900));
}

#[tokio::test]
async fn full_queue_returns_503_and_metrics_count_it() {
    let s = api_pool("instances = 1\nqueue_capacity = 2");
    let mut statuses = burst(&s, 6).await;
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 200, 200, 503, 503, 503]);

    let admin = s.admin.clone().unwrap();
    let c = client();
    let expected = [
        "runtime_requests_total{service=\"api\"} 3",
        "runtime_rejected_total{service=\"api\"} 3",
        "runtime_errors_total{service=\"api\"} 0",
        "runtime_recycles_total{service=\"api\"} 0",
        "runtime_queue_depth{service=\"api\"} 0",
        "runtime_active_requests{service=\"api\"} 0",
    ];
    // A response reaches the client just before its instance is counted idle.
    let deadline = Instant::now() + Duration::from_secs(5);
    let metrics = loop {
        let url = format!("{admin}/__runtime/metrics");
        let metrics = c.get(url).send().await.unwrap().text().await.unwrap();
        let missing = expected
            .iter()
            .find(|line| !metrics.lines().any(|l| l == **line));
        let Some(missing) = missing else {
            break metrics;
        };
        assert!(Instant::now() < deadline, "missing `{missing}`:\n{metrics}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let value = |prefix: &str| -> u64 {
        let line = metrics.lines().find(|l| l.starts_with(prefix)).unwrap();
        line.rsplit(' ').next().unwrap().parse().unwrap()
    };
    assert!(value("runtime_rss_bytes ") > 1 << 20);
    assert!(value("runtime_heap_bytes{service=\"api\"") > 100_000);
    // Metrics are not served on the public socket.
    let r = c.get(s.path("/__runtime/metrics")).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(
        c.get(format!("{admin}/")).send().await.unwrap().status(),
        404
    );
}

#[tokio::test]
async fn memory_is_stable_across_many_requests() {
    let s = Server::start(&format!(
        "{}[admin]\nlisten = \"127.0.0.1:0\"\n{}",
        socket("chaos"),
        service("chaos", "chaos", "memory_limit_mb = 16")
    ));
    let c = client();
    let admin = s.admin.clone().unwrap();
    let heap = || async {
        let text = c
            .get(format!("{admin}/__runtime/metrics"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let line = text
            .lines()
            .find(|l| l.starts_with("runtime_heap_bytes{"))
            .unwrap()
            .to_owned();
        let recycled = text.contains("runtime_recycles_total{service=\"chaos\"} 0");
        assert!(recycled, "{text}");
        line.rsplit(' ').next().unwrap().parse::<usize>().unwrap()
    };
    let hammer = |n: usize| {
        let c = c.clone();
        let url = s.path("/leak");
        async move {
            for _ in 0..n {
                let r = c.get(&url).send().await.unwrap();
                assert_eq!(r.bytes().await.unwrap().len(), 100_000);
            }
        }
    };
    hammer(300).await;
    let warm = heap().await;
    hammer(1500).await;
    let after = heap().await;
    assert!(after < warm + (2 << 20), "heap grew from {warm} to {after}");
}

#[tokio::test]
async fn timers_end_with_their_request() {
    let s = chaos("");
    for _ in 0..3 {
        assert_eq!(get(&s, "/start-ticking").await.0, 200);
    }
    assert_eq!(get(&s, "/ticks").await.1, r#"{"ticks":0}"#);
}

/// A client that stalls mid-upload must not hold the only instance.
#[tokio::test]
async fn stalled_uploads_do_not_pin_an_instance() {
    use tokio::io::AsyncWriteExt;
    let s = chaos("timeout_ms = 20000");
    let address = s.url.strip_prefix("http://").unwrap();
    let mut stalled = tokio::net::TcpStream::connect(address).await.unwrap();
    stalled
        .write_all(
            b"POST /generation HTTP/1.1\r\nHost: x\r\nContent-Length: 1000\r\n\r\n0123456789",
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    assert_eq!(get(&s, "/generation").await.0, 200);
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// Chunked uploads declare no length; they must not hold the instance either.
#[tokio::test]
async fn trickled_chunked_uploads_do_not_pin_an_instance() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let s = chaos("timeout_ms = 60000");
    let address = s.url.strip_prefix("http://").unwrap();
    let mut slow = tokio::net::TcpStream::connect(address).await.unwrap();
    slow.write_all(
        b"POST /generation HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n",
    )
    .await
    .unwrap();
    let (mut read, mut write) = slow.into_split();
    let trickle = tokio::spawn(async move {
        // Never idle long enough to trip a per-chunk timeout.
        while write.write_all(b"1\r\nx\r\n").await.is_ok() {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let started = Instant::now();
    assert_eq!(get(&s, "/generation").await.0, 200);
    assert!(started.elapsed() < Duration::from_secs(2));
    // The upload as a whole has a deadline.
    let mut reply = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(20), read.read(&mut reply))
        .await
        .expect("the slow upload was never refused")
        .unwrap();
    assert!(String::from_utf8_lossy(&reply[..n]).contains("408"));
    trickle.abort();
}

#[tokio::test]
async fn a_client_that_never_reads_is_disconnected() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let s = chaos("memory_limit_mb = 64");
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let address = s.url.strip_prefix("http://").unwrap().parse().unwrap();
    let mut deaf = socket.connect(address).await.unwrap();
    deaf.write_all(b"GET /huge HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    // The kernel may still grow its buffer a few times, which restarts the
    // 10 s stall timer: give it the time to settle.
    tokio::time::sleep(Duration::from_secs(45)).await;
    let mut total = 0;
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match tokio::time::timeout(Duration::from_secs(3), deaf.read(&mut chunk)).await {
            Ok(Ok(0) | Err(_)) => break,
            Ok(Ok(n)) => total += n,
            Err(_) => panic!("the connection was still open after {total} bytes"),
        }
    }
    assert!(total < 8 << 20, "the whole response was still being held");
}

#[tokio::test]
async fn an_unusable_host_header_is_refused_without_a_restart() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let s = chaos("");
    let before = generation(&s).await;
    let mut stream = tokio::net::TcpStream::connect(s.url.strip_prefix("http://").unwrap())
        .await
        .unwrap();
    stream
        .write_all(b"GET /generation HTTP/1.1\r\nHost: x:99999\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
    assert_eq!(generation(&s).await, before);
}

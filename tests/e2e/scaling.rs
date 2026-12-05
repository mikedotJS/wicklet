//! `max_instances`: instances added while requests wait, retired once unneeded.

use crate::harness::{bundle, client, service, socket, Server};
use std::time::{Duration, Instant};

const SCALING: &str = "max_instances = 4\nscale_down_after_ms = 1000";

fn config(extra: &str) -> String {
    format!(
        "{}[admin]\nlisten = \"127.0.0.1:0\"\n{}{}",
        socket("api"),
        service(
            "api",
            "api",
            &format!("bindings.OTHER = {{ service = \"other\" }}\n{extra}")
        ),
        service("other", "other", "")
    )
}

/// Sends `count` requests at once and returns their statuses.
async fn burst(s: &Server, path: &str, count: usize) -> Vec<u16> {
    let c = client();
    let requests = (0..count).map(|_| {
        let request = c.get(s.path(path));
        async move { request.send().await.unwrap().status().as_u16() }
    });
    futures_util::future::join_all(requests).await
}

async fn instances(s: &Server, service: &str) -> usize {
    let url = format!("{}/__runtime/metrics", s.admin.as_ref().unwrap());
    let metrics = client().get(url).send().await.unwrap();
    let metrics = metrics.text().await.unwrap();
    let prefix = format!("runtime_instances{{service=\"{service}\"}} ");
    let line = metrics.lines().find_map(|l| l.strip_prefix(&prefix));
    line.unwrap_or_else(|| panic!("{metrics}")).parse().unwrap()
}

async fn wait_for_instances(s: &Server, service: &str, wanted: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let now = instances(s, service).await;
        if now == wanted {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{service}: {now} instances, not {wanted}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The highest instance count seen while `work` runs.
async fn peak<T>(s: &Server, work: impl std::future::Future<Output = T>) -> (usize, T) {
    tokio::pin!(work);
    let mut highest = 0;
    loop {
        tokio::select! {
            result = &mut work => return (highest, result),
            () = tokio::time::sleep(Duration::from_millis(20)) => {
                highest = highest.max(instances(s, "api").await);
            }
        }
    }
}

#[tokio::test]
async fn grows_to_the_maximum_then_returns_to_the_minimum() {
    let s = Server::start(&config(SCALING));
    assert_eq!(instances(&s, "api").await, 1);
    // Several cycles: nothing is lost while instances come and go.
    for _ in 0..3 {
        let (highest, statuses) = peak(&s, burst(&s, "/sleep/300", 16)).await;
        assert_eq!(statuses, [200; 16]);
        assert_eq!(highest, 4);
        wait_for_instances(&s, "api", 1).await;
        assert_eq!(burst(&s, "/sleep/1", 1).await, [200]);
    }
}

#[tokio::test]
async fn a_fixed_pool_never_changes() {
    let s = Server::start(&config("instances = 2\nscale_down_after_ms = 1000"));
    let (highest, statuses) = peak(&s, burst(&s, "/sleep/300", 8)).await;
    assert_eq!((highest, statuses), (2, vec![200; 8]));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(instances(&s, "api").await, 2);
}

/// Light steady traffic reaches every instance in turn; the surplus must still
/// be retired, down to what the traffic needs.
#[tokio::test]
async fn shrinks_under_light_traffic() {
    let s = Server::start(&config(SCALING));
    burst(&s, "/sleep/300", 16).await;
    assert_eq!(instances(&s, "api").await, 4);
    let deadline = Instant::now() + Duration::from_secs(30);
    while instances(&s, "api").await > 1 {
        assert!(Instant::now() < deadline, "never shrank");
        assert_eq!(burst(&s, "/sleep/1", 1).await, [200]);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Two clients, each sending its next request as soon as the last is answered,
/// bring the pool down to two instances and keep it there. A hiccup may add one
/// for a quiet period, a fifth of the window, hence "most of the time". Growing
/// on held places instead left two instances 3 to 47 % of the time.
#[tokio::test]
async fn keeps_what_the_load_needs() {
    let s = Server::start(&config(SCALING));
    burst(&s, "/sleep/300", 16).await;
    let began = Instant::now();
    let until = began + Duration::from_secs(10);
    let one_client = || async {
        let c = client();
        while Instant::now() < until {
            let r = c.get(s.path("/sleep/1")).send().await.unwrap();
            assert_eq!(r.text().await.unwrap(), "slept");
        }
    };
    let sampler = async {
        let mut counts = Vec::new();
        while Instant::now() < until {
            // The first seconds are the way down from the burst.
            if began.elapsed() > Duration::from_secs(5) {
                counts.push(instances(&s, "api").await);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        counts
    };
    let (_, _, counts) = tokio::join!(one_client(), one_client(), sampler);
    let two = counts.iter().filter(|n| **n == 2).count();
    assert!(counts.iter().all(|n| *n >= 2), "{counts:?}");
    assert!(
        two * 10 >= counts.len() * 6,
        "{two}/{} at two",
        counts.len()
    );
}

#[tokio::test]
async fn recycling_in_a_grown_pool_keeps_the_count() {
    let s = Server::start(&config(&format!("{SCALING}\ntimeout_ms = 1500")));
    let (slow, quick) = tokio::join!(burst(&s, "/sleep/5000", 3), burst(&s, "/sleep/100", 8));
    assert_eq!(slow, [504; 3]);
    assert_eq!(quick, [200; 8]);
    assert!(instances(&s, "api").await <= 4);
    wait_for_instances(&s, "api", 1).await;
    assert_eq!(burst(&s, "/sleep/100", 8).await, [200; 8]);
}

/// The target of a service binding grows from an instance thread.
#[tokio::test]
async fn a_called_service_grows() {
    let both = |name: &str, extra: &str| service(name, "api", &format!("{SCALING}\n{extra}"));
    let s = Server::start(&format!(
        "{}[admin]\nlisten = \"127.0.0.1:0\"\n{}{}",
        socket("front"),
        both("front", "bindings.OTHER = { service = \"back\" }"),
        both("back", "")
    ));
    assert_eq!(burst(&s, "/service/sleep/300", 12).await, [200; 12]);
    assert!(instances(&s, "back").await > 1);
    wait_for_instances(&s, "back", 1).await;
}

/// Instance threads of the service `api`, from their names.
#[cfg(target_os = "linux")]
fn instance_threads(s: &Server) -> usize {
    std::fs::read_dir(format!("/proc/{}/task", s.pid()))
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .filter(|name| name.starts_with("api-"))
        .count()
}

#[tokio::test]
async fn reload_and_shutdown_while_grown() {
    // The bundle is built before the server needs it.
    bundle("api");
    let mut s = Server::start(&config("max_instances = 4\nscale_down_after_ms = 60000"));
    for _ in 0..3 {
        assert_eq!(burst(&s, "/sleep/100", 8).await, [200; 8]);
        assert_eq!(instances(&s, "api").await, 4);
        s.signal("HUP");
        wait_for_instances(&s, "api", 1).await;
        // The replaced pool's threads end, though none was due to retire.
        #[cfg(target_os = "linux")]
        {
            let deadline = Instant::now() + Duration::from_secs(10);
            while instance_threads(&s) != 1 {
                assert!(
                    Instant::now() < deadline,
                    "{} threads",
                    instance_threads(&s)
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    burst(&s, "/sleep/100", 8).await;
    s.signal("TERM");
    assert!(s.wait_exit(Duration::from_secs(15)).success());
}

/// The warm instance must not be retired in favour of one still loading: if
/// that load then fails, nothing is left to serve.
#[tokio::test]
async fn a_failed_load_leaves_the_minimum_serving() {
    let dir = tempfile::tempdir().unwrap();
    // Loads fine at startup; any later load is slow and then fails.
    let since = std::time::SystemTime::now() + Duration::from_secs(5);
    let since = since
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let source = format!(
        "if (Date.now() > {since}) {{
            const end = Date.now() + 2500; while (Date.now() < end) {{}}
            throw new Error('cannot load')
        }}
        export default {{ async fetch() {{
            await new Promise((resolve) => setTimeout(resolve, 300))
            return new Response('ok')
        }} }}"
    );
    std::fs::write(dir.path().join("a.js"), source).unwrap();
    let mut s = Server::start_in(
        dir,
        "[[socket]]\nlisten = \"127.0.0.1:0\"\nroutes = [{ service = \"api\" }]\n\
         [[service]]\nname = \"api\"\nentry = \"a.js\"\nmax_instances = 2\nscale_down_after_ms = 1000\n",
        &[],
    );
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(burst(&s, "/", 2).await, [200; 2]);
    // Long after the quiet period, and after the load has failed.
    s.expect_log("cannot add an instance");
    let r = client()
        .get(s.path("/"))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("no instance left to answer");
    assert_eq!(r.status(), 200);
}

/// Many quick requests: none waits long by itself, but the queue never empties.
#[tokio::test]
async fn sustained_quick_requests_grow_the_pool() {
    let s = Server::start(&config(SCALING));
    let until = Instant::now() + Duration::from_secs(3);
    let one_client = || async {
        let c = client();
        while Instant::now() < until {
            let r = c.get(s.path("/")).send().await.unwrap();
            assert_eq!(r.status(), 200);
            r.bytes().await.unwrap();
        }
    };
    let load = futures_util::future::join_all((0..24).map(|_| one_client()));
    let (highest, _) = peak(&s, load).await;
    assert_eq!(highest, 4);
}

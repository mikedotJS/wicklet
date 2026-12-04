//! Startup validation, shutdown, reload, compile and run.

use crate::harness::{client, service, socket, Server, BIN};
use std::{
    path::Path,
    process::{Command, Output},
    time::{Duration, Instant},
};

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn app(dir: &Path, name: &str, body: &str) {
    std::fs::write(
        dir.join(name),
        format!("export default {{ async fetch(request, env, ctx) {{ {body} }} }}"),
    )
    .unwrap();
}

const ONE: &str = "[[socket]]\nlisten = \"127.0.0.1:0\"\nroutes = [{ service = \"a\" }]\n[[service]]\nname = \"a\"\nentry = \"a.js\"\n";

#[test]
fn check_reports_broken_bundles_and_config() {
    let dir = tempfile::tempdir().unwrap();
    let check = |source: &str, extra: &str| {
        std::fs::write(dir.path().join("a.js"), source).unwrap();
        std::fs::write(dir.path().join("c.toml"), format!("{ONE}{extra}")).unwrap();
        run(dir.path(), &["check", "c.toml"])
    };
    let good = "export default { fetch: () => new Response('') }";
    assert!(check(good, "").status.success());
    for (source, extra, reason) in [
        ("export default {}", "", "must expose fetch"),
        ("throw new Error('at load')", "", "at load"),
        ("syntax error(", "", "app.js:1"),
        ("import fs from 'node:fs'; export default {}", "", "node:fs"),
        ("process.env.X; export default {}", "", "process"),
        ("for (;;) {}", "timeout_ms = 300\n", "service `a`"),
        ("await new Promise(() => {})", "timeout_ms = 300\n", "did not finish"),
        ("const hoard = []; for (;;) hoard.push(new Array(10000).fill(0)); export default {}", "memory_limit_mb = 4\n", "memory"),
        (good, "bindings.K = { env = \"HONO_RUNTIME_UNSET\" }\n", "is not set"),
        (good, "unknown = 1\n", "unknown field"),
        (good, "[[service]]\nname = \"b\"\nentry = \"missing.js\"\n", "cannot read"),
        (good, "bindings.D = { sqlite = \"d.db\" }\n[[service]]\nname = \"b\"\nentry = \"a.js\"\nbindings.D = { sqlite = \"./d.db\" }\n", "cannot share"),
    ] {
        let started = Instant::now();
        let output = check(source, extra);
        assert!(!output.status.success(), "accepted: {source} {extra}");
        assert!(text(&output).contains(reason), "{source} {extra}: {}", text(&output));
        assert!(started.elapsed() < Duration::from_secs(20));
    }
}

#[tokio::test]
async fn sigterm_drains_in_flight_work() {
    let mut s = Server::start(&format!(
        "{}{}{}",
        socket("chaos"),
        service("chaos", "chaos", ""),
        service("api", "api", "bindings.OTHER = { service = \"chaos\" }")
    ));
    // `waitUntil` work must finish too.
    assert_eq!(
        client()
            .get(s.path("/wait-until"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    s.signal("TERM");
    let status = s.wait_exit(Duration::from_secs(10));
    assert!(status.success(), "{status}");
    s.expect_log("wait-until finished");

    let mut s = Server::start(&format!(
        "{}{}{}",
        socket("api"),
        service("api", "api", "bindings.OTHER = { service = \"other\" }"),
        service("other", "other", "")
    ));
    let url = s.path("/sleep/700");
    let slow = tokio::spawn(async move {
        client()
            .get(url)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    s.signal("INT");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        client().get(s.path("/")).send().await.is_err(),
        "still accepting connections"
    );
    assert_eq!(slow.await.unwrap(), "slept");
    assert!(s.wait_exit(Duration::from_secs(10)).success());
}

#[tokio::test]
async fn sighup_swaps_services_without_dropping_requests() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    app(&path, "a.js", "await new Promise(r => setTimeout(r, request.url.endsWith('slow') ? 800 : 0)); return new Response('v1')");
    let mut s = Server::start_in(dir, ONE, &[]);
    let c = client();
    let body = |p: String| {
        let request = c.get(p);
        async move { request.send().await.unwrap().text().await.unwrap() }
    };
    assert_eq!(body(s.path("/")).await, "v1");

    let slow = tokio::spawn(body(s.path("/slow")));
    tokio::time::sleep(Duration::from_millis(200)).await;
    app(&path, "a.js", "return new Response('v2')");
    s.signal("HUP");
    s.expect_log("configuration reloaded");
    assert_eq!(body(s.path("/")).await, "v2");
    assert_eq!(slow.await.unwrap(), "v1");

    // A broken bundle or config leaves the running version alone.
    std::fs::write(path.join("a.js"), "nope(").unwrap();
    s.signal("HUP");
    s.expect_log("reload failed");
    assert_eq!(body(s.path("/")).await, "v2");
    assert!(s.alive());

    // A new socket and route take effect.
    app(&path, "a.js", "return new Response('v3')");
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(
        path.join("config.toml"),
        format!(
            "{ONE}[[socket]]\nlisten = \"127.0.0.1:{port}\"\nroutes = [{{ service = \"a\" }}]\n"
        ),
    )
    .unwrap();
    s.signal("HUP");
    s.expect_log(&format!(":{port}"));
    assert_eq!(body(format!("http://127.0.0.1:{port}/")).await, "v3");
}

#[tokio::test]
async fn watch_recreates_a_changed_service() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    app(&path, "a.js", "return new Response('one')");
    let mut s = Server::start_in(dir, ONE, &["--watch"]);
    let c = client();
    // Editors replace files rather than rewrite them.
    app(&path, "next.js", "return new Response('two')");
    std::fs::rename(path.join("next.js"), path.join("a.js")).unwrap();
    s.expect_log("reloaded service `a`");
    let r = c.get(s.path("/")).send().await.unwrap();
    assert_eq!(r.text().await.unwrap(), "two");
    std::fs::write(path.join("a.js"), "broken(").unwrap();
    s.expect_log("keeping previous `a`");
    let r = c.get(s.path("/")).send().await.unwrap();
    assert_eq!(r.text().await.unwrap(), "two");
}

#[tokio::test]
async fn compile_produces_a_standalone_binary() {
    let build = tempfile::tempdir().unwrap();
    std::fs::write(
        build.path().join("c.toml"),
        format!(
            "{}{}{}",
            socket("data"),
            service(
                "data",
                "data",
                "bindings.DB = { sqlite = \"state/app.sqlite\" }"
            ),
            service("other", "other", "")
        ),
    )
    .unwrap();
    let output = run(build.path(), &["compile", "c.toml", "-o", "server"]);
    assert!(output.status.success(), "{}", text(&output));

    // Moved alone: no config, no bundles.
    let deploy = tempfile::tempdir().unwrap();
    let binary = deploy.path().join("server");
    std::fs::copy(build.path().join("server"), &binary).unwrap();
    let mut command = Command::new(&binary);
    command.current_dir("/");
    let state = deploy.path().join("state/app.sqlite");
    let s = Server::spawn(command, deploy, false);
    let c = client();
    assert_eq!(c.post(s.path("/reset")).send().await.unwrap().status(), 200);
    let r = c
        .post(s.path("/items"))
        .body(r#"{"name":"compiled"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    assert!(state.exists(), "data must resolve next to the binary");
}

#[test]
fn run_executes_a_script_once() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    std::fs::write(
        p.join("plain.js"),
        "await new Promise(r => setTimeout(r, 10)); console.log('ran', new URL('http://x/y').pathname)",
    )
    .unwrap();
    let output = run(p, &["run", "plain.js"]);
    assert!(output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("ran /y"), "{}", text(&output));

    std::fs::write(
        p.join("fail.js"),
        "export default () => { throw new Error('migration broke') }",
    )
    .unwrap();
    let output = run(p, &["run", "fail.js"]);
    assert!(!output.status.success());
    assert!(
        text(&output).contains("migration broke"),
        "{}",
        text(&output)
    );

    app(p, "a.js", "return new Response('')");
    std::fs::write(
        p.join("c.toml"),
        format!("{ONE}bindings.DB = {{ sqlite = \"m.db\" }}\n"),
    )
    .unwrap();
    std::fs::write(
        p.join("migrate.js"),
        "export default async (env) => { await env.DB.batch([{ sql: 'CREATE TABLE t(v)' }, { sql: 'INSERT INTO t VALUES (7)' }]); console.log('rows', (await env.DB.query('SELECT v FROM t')).rows[0][0]) }",
    )
    .unwrap();
    let output = run(
        p,
        &["run", "migrate.js", "--config", "c.toml", "--service", "a"],
    );
    assert!(output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("rows 7"), "{}", text(&output));
}

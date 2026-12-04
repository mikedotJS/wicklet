//! SQLite, Drizzle and outbound fetch.

use crate::harness::{client, service, socket, Server};
use http_body_util::{BodyExt, Full};
use hyper::{body::Bytes, service::service_fn, Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::{convert::Infallible, time::Duration};

fn data(extra: &str) -> Server {
    Server::start(&format!(
        "{}{}",
        socket("data"),
        service(
            "data",
            "data",
            &format!("bindings.DB = {{ sqlite = \"db/app.sqlite\" }}\n{extra}")
        )
    ))
}

async fn json_of(response: reqwest::Response) -> Value {
    let status = response.status();
    let text = response.text().await.unwrap();
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("{status}: {text}"))
}

#[tokio::test]
async fn sqlite_types_batches_and_drizzle_crud() {
    let s = data("");
    let c = client();
    c.post(s.path("/reset")).send().await.unwrap();

    let r = json_of(c.get(s.path("/types")).send().await.unwrap()).await;
    assert_eq!(
        r,
        json!({
            "int": 42, "float": 1.5, "text": "été 😀", "blob": [0, 1, 255], "isBytes": true,
            "nil": null, "bool": 1, "big": 1_099_511_627_776u64,
            "huge": "9007199254740993", "hugeType": "bigint"
        })
    );

    let create = |name: &str| c.post(s.path("/items")).json(&json!({"name": name})).send();
    let r = create("first").await.unwrap();
    assert_eq!(r.status(), 201);
    assert_eq!(json_of(r).await, json!({"id": 1, "name": "first"}));
    create("second").await.unwrap();
    // Constraint violations surface as errors.
    assert_eq!(create("first").await.unwrap().status(), 500);

    let r = json_of(c.get(s.path("/items/2")).send().await.unwrap()).await;
    assert_eq!(r, json!({"id": 2, "name": "second"}));
    assert_eq!(
        c.get(s.path("/items/99")).send().await.unwrap().status(),
        404
    );
    c.put(s.path("/items/2"))
        .json(&json!({"name": "renamed"}))
        .send()
        .await
        .unwrap();
    c.delete(s.path("/items/1")).send().await.unwrap();
    let r = json_of(c.get(s.path("/items")).send().await.unwrap()).await;
    assert_eq!(r, json!([{"id": 2, "name": "renamed"}]));

    let r = json_of(c.get(s.path("/drizzle-extras")).send().await.unwrap()).await;
    assert_eq!(
        r,
        json!({"count": [{"n": 1}], "first": [{"id": 2, "name": "renamed"}], "values": [[2, "renamed"]], "none": null})
    );

    assert_eq!(
        c.post(s.path("/batch-fail")).send().await.unwrap().status(),
        409
    );
    let r = json_of(c.get(s.path("/items")).send().await.unwrap()).await;
    assert_eq!(
        r.as_array().unwrap().len(),
        1,
        "batch was not rolled back: {r}"
    );
}

#[tokio::test]
async fn transactions_are_isolated_between_instances() {
    let s = data("instances = 2");
    let c = client();
    c.post(s.path("/reset")).send().await.unwrap();

    let doomed = c.post(s.path("/tx/doomed?fail&wait=300")).send();
    let other = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Must wait for the open transaction instead of joining it.
        c.post(s.path("/items"))
            .json(&json!({"name": "outside"}))
            .send()
            .await
    };
    let (doomed, other) = tokio::join!(doomed, other);
    assert_eq!(doomed.unwrap().status(), 409);
    assert_eq!(other.unwrap().status(), 201);
    assert_eq!(
        c.post(s.path("/tx/kept")).send().await.unwrap().status(),
        200
    );

    // A transaction left open is rolled back with its request.
    c.post(s.path("/begin-and-forget")).send().await.unwrap();
    assert_eq!(
        c.post(s.path("/tx/after")).send().await.unwrap().status(),
        200
    );

    let r = json_of(c.get(s.path("/items")).send().await.unwrap()).await;
    let names: Vec<_> = r
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["outside", "kept", "after"]);
}

#[tokio::test]
async fn database_cannot_reach_other_files() {
    let s = data("");
    let c = client();
    let r = json_of(c.get(s.path("/denied")).send().await.unwrap()).await;
    for key in ["attach", "vacuum", "extension", "multiple"] {
        assert_ne!(r[key], "ALLOWED", "{key} was allowed");
    }
    assert!(!std::path::Path::new("/tmp/hono-runtime-escape.sqlite").exists());
    // A runaway statement is interrupted by the host.
    let r = c.get(s.path("/runaway")).send().await.unwrap();
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("interrupt"));
    assert_eq!(c.post(s.path("/reset")).send().await.unwrap().status(), 200);
}

/// A tiny upstream for outbound requests.
async fn upstream() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let handler = service_fn(|request: Request<hyper::body::Incoming>| async move {
                    let path = request.uri().path().to_owned();
                    let method = request.method().to_string();
                    let ask = request
                        .headers()
                        .get("x-ask")
                        .map_or(String::new(), |v| v.to_str().unwrap().to_owned());
                    let body = request.into_body().collect().await.unwrap().to_bytes();
                    let mut response = Response::builder().header("x-upstream", "yes");
                    let reply = match path.as_str() {
                        "/echo" => format!("{method} {ask} {}", String::from_utf8_lossy(&body)),
                        "/slow" => {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            "slow".into()
                        }
                        "/big" => "x".repeat(2 << 20),
                        "/hop" => {
                            response = response.status(302).header("location", "/echo");
                            String::new()
                        }
                        "/escape" => {
                            response = response
                                .status(302)
                                .header("location", "http://localhost:1/secret");
                            String::new()
                        }
                        _ => "?".into(),
                    };
                    Ok::<_, Infallible>(response.body(Full::new(Bytes::from(reply))).unwrap())
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), handler)
                    .await;
            });
        }
    });
    origin
}

#[tokio::test]
async fn outbound_fetch_is_restricted() {
    let origin = upstream().await;
    let s = Server::start(&format!(
        "{}{}",
        socket("net"),
        service(
            "net",
            "net",
            "instances = 4\nfetch_allow = [\"127.0.0.1\"]\nfetch_timeout_ms = 1000\nfetch_max_response_mb = 1"
        )
    ));
    let c = client();
    let proxy = |query: String| {
        let request = c.post(s.path(&format!("/proxy?{query}"))).body("data");
        async move { request.send().await.unwrap() }
    };

    let r = json_of(proxy(format!("to=http://{origin}/echo")).await).await;
    assert_eq!(r["body"], "POST proxied data");
    assert_eq!(
        (r["status"].as_u64(), r["from"].as_str()),
        (Some(200), Some("yes"))
    );
    assert_eq!(r["redirected"], false);

    let r = json_of(proxy(format!("to=http://{origin}/hop")).await).await;
    assert_eq!(r["redirected"], true, "{r}");
    assert!(r["url"].as_str().unwrap().ends_with("/echo"));
    let r = json_of(proxy(format!("to=http://{origin}/hop&redirect=manual")).await).await;
    assert_eq!(r["status"], 302);

    for (query, reason) in [
        ("to=http://example.com/".to_owned(), "denied"),
        // Same machine, but not the allowed name.
        (
            format!(
                "to=http://localhost:{}/echo",
                origin.split(':').nth(1).unwrap()
            ),
            "denied",
        ),
        ("to=file:///etc/passwd".to_owned(), "denied"),
        (format!("to=http://{origin}/escape"), "denied"),
        (format!("to=http://{origin}/slow"), "tim"),
        (format!("to=http://{origin}/big"), "too large"),
    ] {
        let r = proxy(query.clone()).await;
        assert_eq!(r.status(), 502, "{query}");
        let error = json_of(r).await["error"].as_str().unwrap().to_lowercase();
        assert!(error.contains(reason), "{query}: {error}");
    }
    let r = json_of(proxy(format!("to=http://{origin}/slow&abort=100")).await).await;
    assert_eq!(r["name"], "TimeoutError", "{r}");

    let r = c
        .get(s.path(&format!("/pipe?to=http://{origin}/echo")))
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["x-upstream"], "yes");
    assert_eq!(r.text().await.unwrap(), "GET  ");
}

#[tokio::test]
async fn timeout_inside_a_transaction_loses_nothing_else() {
    let s = data("instances = 2\ntimeout_ms = 400");
    let c = client();
    c.post(s.path("/reset")).send().await.unwrap();
    let r = c.get(s.path("/slow-transaction")).send().await.unwrap();
    assert_eq!(r.status(), 504);
    // Let the abandoned statement finish.
    tokio::time::sleep(Duration::from_secs(4)).await;
    for name in ["a", "b", "c"] {
        let r = c
            .post(s.path("/items"))
            .json(&json!({"name": name}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
    }
    let r = json_of(c.get(s.path("/items")).send().await.unwrap()).await;
    let names: Vec<_> = r
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["a", "b", "c"]);
}

#[tokio::test]
async fn unawaited_queries_finish_and_release_the_database() {
    let s = data("instances = 2\ntimeout_ms = 8000");
    let c = client();
    c.post(s.path("/reset")).send().await.unwrap();
    assert_eq!(c.get(s.path("/forget")).send().await.unwrap().status(), 200);
    tokio::time::sleep(Duration::from_secs(3)).await;
    // Whichever instance takes these, none may find the database locked.
    for _ in 0..4 {
        let started = std::time::Instant::now();
        let r = json_of(c.get(s.path("/items")).send().await.unwrap()).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        let names: Vec<_> = r
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["name"].as_str().unwrap())
            .collect();
        assert!(
            names.contains(&"unawaited") && names.contains(&"forgotten-write"),
            "{names:?}"
        );
    }
}

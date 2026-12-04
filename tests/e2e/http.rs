//! Routing, bodies, middlewares, streaming and the in-runtime Web API checks.

use crate::harness::{client, service, socket, Server};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

fn api() -> Server {
    Server::start(&format!(
        "{}{}{}",
        socket("api"),
        service(
            "api",
            "api",
            "instances = 2\nmax_body_mb = 1\nbindings.OTHER = { service = \"other\" }\nbindings.GREETING = { env = \"HOME\" }\nbindings.PASSWORDS = { argon2id = { memory_kib = 1024, iterations = 1 } }"
        ),
        service("other", "other", ""),
    ))
}

async fn json_of(response: reqwest::Response) -> Value {
    let status = response.status();
    let text = response.text().await.unwrap();
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("{status}: {text}"))
}

#[tokio::test]
async fn routing_headers_and_bodies() {
    let s = api();
    let c = client();
    let get = |p: &str| c.get(s.path(p)).send();

    let r = json_of(
        get("/hello/%C3%A9t%C3%A9?q=a+b%26&tag=1&tag=2")
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(r, json!({"hello": "été", "q": "a b&", "all": ["1", "2"]}));

    let r = json_of(get("/url?x=%20").await.unwrap()).await;
    assert_eq!(r["url"], format!("{}/url?x=%20", s.url));
    assert_eq!(r["path"], "/url");

    let r = c
        .get(s.path("/headers"))
        .header("x-ask", "ping")
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["x-reply"], "ping");
    let cookies: Vec<_> = r.headers().get_all("set-cookie").iter().collect();
    assert_eq!(cookies, ["a=1", "b=2"]);
    assert_eq!(json_of(r).await["x-ask"], "ping");

    let r = c
        .post(s.path("/json"))
        .json(&json!({"n": [1, "é"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    assert_eq!(json_of(r).await, json!({"got": {"n": [1, "é"]}}));

    let r = c.post(s.path("/text")).body("héllo").send().await.unwrap();
    assert_eq!(r.text().await.unwrap(), "héllo");

    let bytes: Vec<u8> = (0..300_000).map(|i| (i % 256) as u8).collect();
    let r = c
        .post(s.path("/binary"))
        .body(bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.content_length(), Some(bytes.len() as u64));
    assert_eq!(r.bytes().await.unwrap(), bytes);

    let r = c
        .post(s.path("/echo-stream"))
        .body(bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["x-streamed"], "1");
    assert_eq!(r.bytes().await.unwrap(), bytes);

    let form = reqwest::multipart::Form::new().text("name", "Ada").part(
        "file",
        reqwest::multipart::Part::text("contents")
            .file_name("a.txt")
            .mime_str("text/plain")
            .unwrap(),
    );
    let r = json_of(
        c.post(s.path("/form"))
            .multipart(form)
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        r,
        json!({"name": "Ada", "file": {"name": "a.txt", "type": "text/plain", "size": 8, "text": "contents"}})
    );
    let r = c
        .post(s.path("/form"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body("name=Grace+H")
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await, json!({"name": "Grace H"}));

    let r = c.head(s.path("/head")).send().await.unwrap();
    assert_eq!(
        (r.status().as_u16(), &r.headers()["x-head"]),
        (200, &"yes".parse().unwrap())
    );
    assert_eq!(r.bytes().await.unwrap().len(), 0);

    for code in [200, 204, 304, 451] {
        assert_eq!(
            get(&format!("/status/{code}")).await.unwrap().status(),
            code
        );
    }
    let r = get("/redirect").await.unwrap();
    assert_eq!(
        (r.status().as_u16(), &r.headers()["location"]),
        (302, &"/hello/redirected".parse().unwrap())
    );

    let r = get("/nowhere").await.unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(json_of(r).await, json!({"error": "not found"}));
    let r = get("/error").await.unwrap();
    assert_eq!(r.status(), 500);
    assert_eq!(json_of(r).await, json!({"error": "internal"}));
    let r = get("/http-error").await.unwrap();
    assert_eq!(
        (r.status().as_u16(), r.text().await.unwrap().as_str()),
        (418, "teapot")
    );

    let r = json_of(get("/env").await.unwrap()).await;
    assert_eq!(r["greeting"], std::env::var("HOME").unwrap());
    assert_eq!(r["keys"], json!(["GREETING", "OTHER", "PASSWORDS"]));
}

/// A body cut off at the limit cannot be drained, so the connection will
/// close: the response must say so, or the client reuses it. Whether hyper
/// noticed on its own was a race, hence the repetitions.
#[tokio::test]
async fn a_cut_off_upload_announces_the_closing_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let s = api();
    let address = s.url.trim_start_matches("http://");
    for _ in 0..20 {
        let stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let (mut read, mut write) = stream.into_split();
        let upload = tokio::spawn(async move {
            let head = "POST /binary HTTP/1.1\r\nhost: x\r\ntransfer-encoding: chunked\r\n\r\n";
            let _ = write.write_all(head.as_bytes()).await;
            let chunk = [b"10000\r\n".to_vec(), vec![0; 1 << 16], b"\r\n".to_vec()].concat();
            for _ in 0..24 {
                if write.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            write
        });
        let mut response = vec![0; 4096];
        let n = read.read(&mut response).await.unwrap();
        let head = String::from_utf8_lossy(&response[..n]).to_lowercase();
        assert!(head.contains("connection: close"), "{head}");
        drop(upload.await);
    }
}

#[tokio::test]
async fn body_limit_and_malformed_requests() {
    let s = api();
    let c = client();
    let big = vec![0u8; 2 << 20];
    let r = c
        .post(s.path("/binary"))
        .body(big.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
    // Without a declared length the limit applies while reading.
    let chunks = futures_util::stream::iter(
        big.chunks(64 * 1024)
            .map(|c| Ok::<_, std::io::Error>(c.to_vec()))
            .collect::<Vec<_>>(),
    );
    let r = c
        .post(s.path("/binary"))
        .body(reqwest::Body::wrap_stream(chunks))
        .send()
        .await;
    // The server may close before the upload completes.
    if let Ok(r) = r {
        assert!(r.status().is_client_error() || r.status().is_server_error());
    }
    // A body the handler never reads must not freeze a kept-alive connection.
    for _ in 0..3 {
        let r = c
            .post(s.path("/hello/x"))
            .body(vec![0u8; 900_000])
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
        let r = c
            .get(s.path("/"))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
    }
    let r = c
        .post(s.path("/json"))
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 500);

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let address = s.url.strip_prefix("http://").unwrap();
    for (request, expected) in [
        (
            "GET / HTTP/1.1\r\nHost: a b\r\nConnection: close\r\n\r\n",
            "400",
        ),
        (
            "GET / HTTP/1.1\r\nHost: user@evil\r\nConnection: close\r\n\r\n",
            "400",
        ),
        (
            "OPTIONS * HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
            "400",
        ),
        ("GARBAGE\r\n\r\n", "400"),
    ] {
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        let _ = stream.read_to_string(&mut reply).await;
        assert!(reply.contains(expected), "{request:?} -> {reply:?}");
    }
    assert_eq!(c.get(s.path("/")).send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn hono_middlewares() {
    let s = api();
    let c = client();

    let r = c
        .get(s.path("/mw/hello"))
        .header("origin", "http://client.test")
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["access-control-allow-origin"], "*");
    assert_eq!(r.headers()["x-frame-options"], "SAMEORIGIN");
    assert!(r.headers().contains_key("server-timing"));
    let id = r.headers()["x-request-id"].to_str().unwrap().to_owned();
    assert_eq!(json_of(r).await["id"], id);
    let r = c
        .request(reqwest::Method::OPTIONS, s.path("/mw/hello"))
        .header("origin", "http://client.test")
        .header("access-control-request-method", "PUT")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    assert!(r.headers()["access-control-allow-methods"]
        .to_str()
        .unwrap()
        .contains("PUT"));

    let r = c.get(s.path("/etag/page")).send().await.unwrap();
    let tag = r.headers()["etag"].clone();
    assert_eq!(r.text().await.unwrap(), "cache me");
    let r = c
        .get(s.path("/etag/page"))
        .header("if-none-match", tag)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 304);

    assert_eq!(
        c.get(s.path("/basic/in")).send().await.unwrap().status(),
        401
    );
    let r = c
        .get(s.path("/basic/in"))
        .basic_auth("ada", Some("lovelace"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.text().await.unwrap(), "in");
    assert_eq!(
        c.get(s.path("/bearer/in"))
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        c.get(s.path("/bearer/in"))
            .bearer_auth("s3cret")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        c.post(s.path("/limited"))
            .body("short")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        c.post(s.path("/limited"))
            .body("x".repeat(50))
            .send()
            .await
            .unwrap()
            .status(),
        413
    );
    assert_eq!(
        c.get(s.path("/mw-timeout")).send().await.unwrap().status(),
        504
    );

    let token = json_of(c.get(s.path("/jwt/token")).send().await.unwrap()).await;
    let token = token["token"].as_str().unwrap();
    let r = c
        .get(s.path("/jwt/private"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await["sub"], "ada");
    let r = c
        .get(s.path("/jwt/private"))
        .bearer_auth(format!("{token}x"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    let r = c.get(s.path("/cookie/set")).send().await.unwrap();
    let cookies = r
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_owned())
        .collect::<Vec<_>>()
        .join("; ");
    let r = c
        .get(s.path("/cookie/get"))
        .header("cookie", &cookies)
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await, json!({"signed": "trusted"}));
    let forged = cookies.replace("trusted", "forged");
    let r = c
        .get(s.path("/cookie/get"))
        .header("cookie", forged)
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await, json!({"signed": false}));
}

#[tokio::test]
async fn responses_stream_incrementally() {
    let s = api();
    let c = client();
    let started = Instant::now();
    let mut r = c.get(s.path("/stream")).send().await.unwrap();
    assert_eq!(r.chunk().await.unwrap().unwrap(), "first\n");
    assert!(
        started.elapsed() < Duration::from_millis(350),
        "first chunk was held back"
    );
    assert_eq!(r.chunk().await.unwrap().unwrap(), "second\n");
    assert!(started.elapsed() >= Duration::from_millis(350));
    assert!(r.chunk().await.unwrap().is_none());

    let r = c.get(s.path("/stream-text")).send().await.unwrap();
    assert_eq!(r.text().await.unwrap(), "a\nb\nc\n");
    let r = c.get(s.path("/sse")).send().await.unwrap();
    assert_eq!(r.headers()["content-type"], "text/event-stream");
    assert_eq!(
        r.text().await.unwrap(),
        "event: tick\ndata: one\nid: 1\n\ndata: two\n\n"
    );

    // Disconnecting from an endless stream frees both instances.
    for _ in 0..2 {
        let mut r = c.get(s.path("/forever-stream")).send().await.unwrap();
        assert!(r.chunk().await.unwrap().is_some());
        drop(r);
    }
    let started = Instant::now();
    for _ in 0..4 {
        assert_eq!(c.get(s.path("/")).send().await.unwrap().status(), 200);
    }
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn service_bindings() {
    let s = api();
    let c = client();
    let r = c
        .post(s.path("/service/echo"))
        .header("x-ask", "across")
        .body("payload")
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["x-from"], "other");
    assert_eq!(
        json_of(r).await,
        json!({"service": "other", "method": "POST", "x": "across", "body": "payload"})
    );
    // The target only sees its own bindings.
    let r = c.get(s.path("/service/env")).send().await.unwrap();
    assert_eq!(json_of(r).await, json!({"keys": []}));
    assert_eq!(
        c.get(s.path("/service/missing"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

#[tokio::test]
async fn passwords() {
    let s = api();
    let c = client();
    let r = c
        .post(s.path("/password"))
        .json(&json!({"password": "correct horse", "attempt": "correct horse"}))
        .send()
        .await
        .unwrap();
    let r = json_of(r).await;
    assert_eq!(r["ok"], true);
    let hash = r["hash"].as_str().unwrap();
    assert!(hash.starts_with("$argon2id$v=19$m=1024,t=1,p=1$"), "{hash}");
    let verify = |password: &str, hash: String| {
        c.post(s.path("/password/verify"))
            .json(&json!({"password": password, "hash": hash}))
            .send()
    };
    let r = json_of(verify("wrong", hash.to_owned()).await.unwrap()).await;
    assert_eq!(r, json!({"ok": false}));
    // A forged cost must not make the host allocate gigabytes.
    let forged = hash.replace("m=1024", "m=4194304");
    let r = verify("correct horse", forged).await.unwrap();
    assert_eq!(r.status(), 400);
    assert!(json_of(r).await["error"]
        .as_str()
        .unwrap()
        .contains("ceiling"));
}

#[tokio::test]
async fn web_apis_inside_the_runtime() {
    let s = Server::start(&format!("{}{}", socket("web"), service("web", "web", "")));
    let c = client();
    let names = json_of(c.get(s.path("/")).send().await.unwrap()).await;
    let mut failures = Vec::new();
    for name in names.as_array().unwrap() {
        let name = name.as_str().unwrap();
        let r = c.get(s.path(&format!("/{name}"))).send().await.unwrap();
        let status = r.status();
        let body = r.text().await.unwrap();
        if status != 200 {
            failures.push(format!("{name}: {status} {body}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn host_and_path_routing() {
    let s = Server::start(&format!(
        "[[socket]]\nlisten = \"127.0.0.1:0\"\nroutes = [{{ host = \"api.example.test\", service = \"a\" }}, {{ path = \"/echo/*\", service = \"b\" }}]\n{}{}",
        service("a", "api", "bindings.OTHER = { service = \"b\" }"),
        service("b", "other", ""),
    ));
    let c = client();
    let r = c
        .get(s.path("/"))
        .header("host", "API.example.test:80")
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(r).await, json!({"ok": true}));
    let r = c.get(s.path("/echo")).send().await.unwrap();
    assert_eq!(json_of(r).await["service"], "other");
    assert_eq!(c.get(s.path("/")).send().await.unwrap().status(), 404);
}

//! The sample application, with its real configuration: signup, login,
//! migrations and CRUD across three services.

use crate::harness::{client, Server, BIN};
use serde_json::{json, Value};
use std::{path::Path, process::Command, sync::Once};

fn example() -> std::path::PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("example");
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        let npm = |args: &[&str]| {
            let status = Command::new("npm").args(args).current_dir(&dir).status();
            assert!(status.unwrap().success(), "npm {args:?}");
        };
        if !dir.join("node_modules").exists() {
            npm(&["ci"]);
        }
        npm(&["run", "--silent", "build"]);
    });
    dir
}

/// The shipped config on free ports, next to copies of the bundles.
fn deploy() -> (tempfile::TempDir, String) {
    let source = example();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("dist")).unwrap();
    for name in ["api", "auth", "greeter", "migrate"] {
        let file = format!("dist/{name}.js");
        std::fs::copy(source.join(&file), dir.path().join(&file)).unwrap();
    }
    let config = std::fs::read_to_string(source.join("config.toml"))
        .unwrap()
        .replace("127.0.0.1:8080", "127.0.0.1:0")
        .replace("127.0.0.1:9090", "127.0.0.1:0");
    std::fs::write(dir.path().join("config.toml"), &config).unwrap();
    (dir, config)
}

#[tokio::test]
async fn signup_login_and_crud() {
    let (dir, config) = deploy();
    let secrets = [("JWT_SECRET", "test-secret"), ("GREETING", "Salut")];
    for attempt in 0..2 {
        let output = Command::new(BIN)
            .current_dir(dir.path())
            .args([
                "run",
                "dist/migrate.js",
                "--config",
                "config.toml",
                "--service",
                "auth",
            ])
            .envs(secrets)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let applied = String::from_utf8_lossy(&output.stdout).contains("applied 0001_init");
        assert_eq!(applied, attempt == 0, "migrations must run exactly once");
    }
    let path = dir.path().join("config.toml");
    std::fs::write(&path, &config).unwrap();
    let mut command = Command::new(BIN);
    command.arg("serve").arg(&path).envs(secrets);
    let s = Server::spawn(command, dir, true);
    let c = client();
    let post = |path: &str, body: Value| c.post(s.path(path)).json(&body).send();
    let ada = json!({"email": "ada@example.test", "password": "analytical engine"});

    let r = post("/auth/signup", ada.clone()).await.unwrap();
    assert_eq!(r.status(), 201);
    assert_eq!(
        post("/auth/signup", ada.clone()).await.unwrap().status(),
        409
    );
    let short = json!({"email": "a@b.test", "password": "short"});
    assert_eq!(post("/auth/signup", short).await.unwrap().status(), 400);
    let wrong = json!({"email": "ada@example.test", "password": "difference engine"});
    assert_eq!(post("/auth/login", wrong).await.unwrap().status(), 401);
    let r: Value = post("/auth/login", ada)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = r["token"].as_str().unwrap().to_owned();

    assert_eq!(c.get(s.path("/notes")).send().await.unwrap().status(), 401);
    let note = c
        .post(s.path("/notes"))
        .bearer_auth(&token)
        .json(&json!({"title": "first"}))
        .send()
        .await
        .unwrap();
    assert_eq!(note.status(), 201);
    let id = note.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
    let url = s.path(&format!("/notes/{id}"));
    let r = c
        .put(&url)
        .bearer_auth(&token)
        .json(&json!({"title": "second"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = c
        .get(s.path("/notes"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!([{"id": id, "title": "second"}])
    );
    assert_eq!(
        c.delete(&url)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(
        c.delete(&url)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );

    let r = c.get(s.path("/hello/Ada?q=1")).send().await.unwrap();
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"message": "Salut, Ada!", "q": "1"})
    );
    let r = c.get(s.path("/count")).send().await.unwrap();
    assert_eq!(r.text().await.unwrap(), "1\n2\n3\n4\n5\n");

    let metrics = c
        .get(format!("{}/__runtime/metrics", s.admin.clone().unwrap()))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for service in ["api", "auth", "greeter"] {
        assert!(metrics.contains(&format!("runtime_requests_total{{service=\"{service}\"}}")));
    }
}

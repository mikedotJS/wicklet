//! The `files` binding: contents, confinement, uploads and isolation.

use crate::harness::{client, service, socket, Server, BIN};
use serde_json::{json, Value};
use std::{path::Path, process::Command, time::Duration};
use tempfile::TempDir;

fn config(extra: &str) -> String {
    format!(
        "{}{}",
        socket("files"),
        service(
            "files",
            "files",
            &format!("bindings.FILES = {{ files = \"store\" }}\n{extra}")
        )
    )
}

fn start(dir: TempDir, extra: &str) -> (Server, std::path::PathBuf) {
    let store = dir.path().join("store");
    (Server::start_in(dir, &config(extra), &[]), store)
}

async fn json_of(request: reqwest::RequestBuilder) -> Value {
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("{status}: {text}"))
}

/// Every file under `dir`, temporary ones included.
fn on_disk(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if entry.file_type().unwrap().is_dir() {
            found.extend(on_disk(&entry.path()).iter().map(|n| format!("{name}/{n}")));
        } else {
            found.push(name);
        }
    }
    found.sort();
    found
}

#[tokio::test]
async fn stores_reads_lists_and_deletes() {
    let (s, store) = start(tempfile::tempdir().unwrap(), "");
    let c = client();
    let r = json_of(c.get(s.path("/kinds"))).await;
    assert_eq!(
        r,
        json!({
            "string": "été", "bytes": [0, 1, 255], "buffer": [2, 3], "blob": {"a": 1},
            "stream": "streamed", "empty": [0, ""], "dated": true, "missing": null,
            "directory": null, "deleted": [true, false], "rejected": true
        })
    );

    let r = c
        .put(s.path("/file?key=docs/deep/a.txt"))
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(
        r.json::<Value>().await.unwrap(),
        json!({"key": "docs/deep/a.txt", "size": 5})
    );
    assert_eq!(
        std::fs::read(store.join("docs/deep/a.txt")).unwrap(),
        b"hello"
    );
    let r = c
        .get(s.path("/file?key=docs/deep/a.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["x-size"], "5");
    assert_eq!(r.text().await.unwrap(), "hello");

    let r = json_of(c.get(s.path("/list?prefix=docs/"))).await;
    assert_eq!(r["truncated"], false);
    assert_eq!(r["objects"][0]["key"], "docs/deep/a.txt");
    assert_eq!(r["objects"][0]["size"], 5);
    assert_eq!(r["objects"].as_array().unwrap().len(), 1);
    let r = json_of(c.get(s.path("/list?prefix=kinds/b"))).await;
    let keys: Vec<_> = r["objects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["kinds/blob", "kinds/buffer", "kinds/bytes"]);

    let r = json_of(c.delete(s.path("/file?key=docs/deep/a.txt"))).await;
    assert_eq!(r, true);
    let r = c
        .get(s.path("/file?key=docs/deep/a.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    let r = json_of(c.get(s.path("/replace"))).await;
    assert_eq!(r, json!({"old": [400_000, "old "], "new": "new"}));
}

#[tokio::test]
async fn nothing_escapes_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("outside.txt"), "secret").unwrap();
    std::fs::write(dir.path().join("outside.txt"), "secret").unwrap();
    // `a` exists, so that `a/../..` is really walked.
    std::fs::create_dir_all(dir.path().join("store/a")).unwrap();
    let link = |target: &Path, name: &str| {
        std::os::unix::fs::symlink(target, dir.path().join("store").join(name)).unwrap();
    };
    link(outside.path(), "link");
    link(&outside.path().join("outside.txt"), "filelink");
    let beside = dir.path().join("outside.txt");
    let (s, store) = start(dir, "");
    let c = client();

    let r = json_of(c.get(s.path("/escape"))).await;
    for (call, outcome) in r.as_object().unwrap() {
        // Writing or deleting a link replaces or removes the link itself,
        // which is inside; what it points to is checked below.
        if call == "put filelink" || call == "delete filelink" {
            continue;
        }
        let missing = outcome == "allowed: null" && call == "get dir/";
        assert!(outcome == "denied" || missing, "{call}: {outcome}");
    }
    assert!(!store.join("filelink").is_symlink());
    assert_eq!(std::fs::read_to_string(&beside).unwrap(), "secret");
    assert_eq!(on_disk(outside.path()), ["outside.txt"]);
    assert_eq!(
        std::fs::read_to_string(outside.path().join("outside.txt")).unwrap(),
        "secret"
    );
}

#[tokio::test]
async fn uploads_larger_than_the_heap_are_streamed() {
    let (s, store) = start(
        tempfile::tempdir().unwrap(),
        "memory_limit_mb = 8\nmax_body_mb = 32",
    );
    let c = client();
    let data: Vec<u8> = (0..24usize << 20).map(|i| (i % 251) as u8).collect();
    let r = json_of(c.put(s.path("/file?key=big")).body(data.clone())).await;
    assert_eq!(r["size"], data.len());
    assert!(std::fs::read(store.join("big")).unwrap() == data);
    let back = c.get(s.path("/file?key=big")).send().await.unwrap();
    assert!(back.bytes().await.unwrap() == data);

    // Over the request limit: nothing is stored.
    let r = c
        .put(s.path("/file?key=huge"))
        .body(vec![0u8; 33 << 20])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 413);
    assert_eq!(on_disk(&store), ["big"]);
}

#[tokio::test]
async fn unfinished_uploads_leave_nothing_behind() {
    let (s, store) = start(tempfile::tempdir().unwrap(), "timeout_ms = 1500");
    let c = client();
    let r = c.get(s.path("/broken")).send().await.unwrap();
    assert!(r.text().await.unwrap().contains("source failed"));
    assert!(on_disk(&store).is_empty(), "{:?}", on_disk(&store));

    let r = c.get(s.path("/endless")).send().await.unwrap();
    assert_eq!(r.status(), 504);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(on_disk(&store).is_empty(), "{:?}", on_disk(&store));

    // An upload the app did not await is complete when the request is.
    c.get(s.path("/unawaited")).send().await.unwrap();
    let r = json_of(c.get(s.path("/list"))).await;
    assert_eq!(r["objects"][0]["size"], 1_000_000);
}

#[tokio::test]
async fn open_files_are_bounded_and_released() {
    let (s, _) = start(tempfile::tempdir().unwrap(), "memory_limit_mb = 32");
    let c = client();
    for _ in 0..3 {
        let r = json_of(c.get(s.path("/hold?n=64"))).await;
        assert_eq!(r, json!({"opened": 64}), "released at the end of a request");
    }
    let r = json_of(c.get(s.path("/hold?n=65"))).await;
    assert_eq!(r["opened"], 64);
    assert!(r["error"].as_str().unwrap().contains("too many files"));
}

#[tokio::test]
async fn a_killed_process_shows_no_partial_file() {
    let (s, store) = start(tempfile::tempdir().unwrap(), "");
    let url = s.path("/endless");
    let upload = tokio::spawn(async move { client().get(url).send().await.map(drop) });
    while on_disk(&store).is_empty() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    s.signal("KILL");
    let _ = upload.await;
    let left = on_disk(&store);
    assert!(
        left.iter().all(|name| name.starts_with(".upload-")),
        "{left:?}"
    );
}

#[tokio::test]
async fn deep_keys_are_refused() {
    let (s, _) = start(tempfile::tempdir().unwrap(), "");
    let r = json_of(client().get(s.path("/deep"))).await;
    assert_eq!(
        r,
        json!({"deep": false, "long": false, "levels": false, "deepest": true})
    );
}

/// Listing must not hold one descriptor per directory.
#[tokio::test]
async fn listing_many_directories_needs_few_descriptors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, config("")).unwrap();
    let mut command = Command::new("sh");
    command.args(["-c", "ulimit -n 128; exec \"$0\" serve \"$1\"", BIN]);
    command.arg(&path);
    let s = Server::spawn(command, dir, false);
    let c = client();
    assert_eq!(c.get(s.path("/many")).send().await.unwrap().status(), 200);
    let r = json_of(c.get(s.path("/list?prefix=many/"))).await;
    assert_eq!(r["objects"].as_array().unwrap().len(), 400, "{r}");
}

/// `--watch` reloads one service; the layout rules still apply.
#[tokio::test]
async fn watch_reload_keeps_services_apart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    std::fs::copy(crate::harness::bundle("files"), root.join("b.js")).unwrap();
    let config = |b_files: &str| {
        format!(
            "{}{}[[service]]\nname = \"b\"\nentry = \"b.js\"\nbindings.FILES = {{ files = \"{b_files}\" }}\n",
            socket("b"),
            service("a", "files", "bindings.DB = { sqlite = \"a-data/a.sqlite\" }"),
        )
    };
    let mut s = Server::start_in(dir, &config("b-data"), &["--watch"]);
    std::fs::write(root.join("config.toml"), config("a-data")).unwrap();
    let mut bundle = std::fs::read_to_string(root.join("b.js")).unwrap();
    bundle.push_str("\n// changed\n");
    std::fs::write(root.join("b.js"), bundle).unwrap();
    s.expect_log("would expose");
    let r = json_of(client().get(s.path("/list"))).await;
    assert_eq!(r["objects"], json!([]), "the old layout is still served");
}

#[test]
fn directories_that_expose_other_things_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let check = |extra: String| {
        let path = dir.path().join("config.toml");
        std::fs::write(&path, extra).unwrap();
        let out = Command::new(BIN).arg("check").arg(&path).output().unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let one = |bindings: &str| service("a", "files", bindings);
    let two = |first: &str, second: &str| {
        format!(
            "{}{}",
            service("a", "files", first),
            service("b", "files", second)
        )
    };
    for (config, expected) in [
        (one("bindings.F = { files = \".\" }"), "configuration"),
        (one("bindings.F = { files = \"..\" }"), "configuration"),
        (
            one("bindings.F = { files = \"data\" }\nbindings.DB = { sqlite = \"data/db.sqlite\" }"),
            "would expose",
        ),
        (
            two(
                "bindings.F = { files = \"shared\" }",
                "bindings.F = { files = \"shared\" }",
            ),
            "overlaps",
        ),
        (
            two(
                "bindings.F = { files = \"outer\" }",
                "bindings.F = { files = \"outer/inner\" }",
            ),
            "overlaps",
        ),
        (
            two(
                "bindings.F = { files = \"mine\" }",
                "bindings.DB = { sqlite = \"mine/b.sqlite\" }",
            ),
            "would expose",
        ),
    ] {
        let (ok, error) = check(config.clone());
        assert!(!ok && error.contains(expected), "{config}\n{error}");
    }
    let (ok, error) = check(two(
        "bindings.F = { files = \"files-a\" }\nbindings.DB = { sqlite = \"db/a.sqlite\" }",
        "bindings.F = { files = \"files-b\" }",
    ));
    assert!(ok, "{error}");
}

#[tokio::test]
async fn a_service_without_the_binding_has_no_files() {
    let s = Server::start(&format!("{}{}", socket("a"), service("a", "files", "")));
    let r = client().get(s.path("/list")).send().await.unwrap();
    assert_eq!(r.status(), 500);
}

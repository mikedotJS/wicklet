//! Starts the real binary on free ports with real, esbuild-bundled Hono apps.

use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, Once},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

pub const BIN: &str = env!("CARGO_BIN_EXE_hono-runtime");

fn apps_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/apps")
}

fn npm(args: &[&str]) {
    let status = Command::new("npm")
        .args(args)
        .current_dir(apps_dir())
        .status()
        .expect("npm is required to bundle the test apps");
    assert!(status.success(), "npm {args:?} failed");
}

/// Path of a bundled test app.
pub fn bundle(name: &str) -> String {
    static BUILD: Once = Once::new();
    BUILD.call_once(|| {
        if !apps_dir().join("node_modules").exists() {
            npm(&["ci"]);
        }
        npm(&["run", "--silent", "build"]);
    });
    apps_dir()
        .join(format!("dist/{name}.js"))
        .display()
        .to_string()
}

pub fn service(name: &str, app: &str, extra: &str) -> String {
    format!(
        "[[service]]\nname = \"{name}\"\nentry = \"{}\"\n{extra}\n",
        bundle(app)
    )
}

/// A single socket on a free port routing everything to `service`.
pub fn socket(service: &str) -> String {
    format!("[[socket]]\nlisten = \"127.0.0.1:0\"\nroutes = [{{ service = \"{service}\" }}]\n")
}

pub struct Server {
    child: Child,
    pub url: String,
    pub admin: Option<String>,
    _dir: TempDir,
    log: Arc<Mutex<Vec<String>>>,
}

impl Server {
    pub fn start(config: &str) -> Self {
        Self::start_in(tempfile::tempdir().unwrap(), config, &[])
    }

    pub fn start_in(dir: TempDir, config: &str, args: &[&str]) -> Self {
        let path = dir.path().join("config.toml");
        std::fs::write(&path, config).unwrap();
        let mut command = Command::new(BIN);
        command.arg("serve").arg(&path).args(args);
        Self::spawn(command, dir, config.contains("[admin]"))
    }

    pub fn spawn(mut command: Command, dir: TempDir, admin: bool) -> Self {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("cannot start the runtime");
        let log = Arc::new(Mutex::new(Vec::new()));
        for pipe in [
            Box::new(child.stdout.take().unwrap()) as Box<dyn std::io::Read + Send>,
            Box::new(child.stderr.take().unwrap()),
        ] {
            let log = log.clone();
            thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    log.lock().unwrap().push(line);
                }
            });
        }
        let mut server = Self {
            child,
            url: String::new(),
            admin: None,
            _dir: dir,
            log,
        };
        server.url = server
            .expect_log("listening on ")
            .replace("listening on ", "");
        if admin {
            let line = server.expect_log("admin listening on ");
            server.admin = Some(line.replace("admin listening on ", ""));
        }
        server
    }

    pub fn log(&self) -> String {
        self.log.lock().unwrap().join("\n")
    }

    fn find(&self, needle: &str) -> Option<String> {
        let log = self.log.lock().unwrap();
        // "listening on" must not match the admin line.
        log.iter()
            .find(|l| l.contains(needle) && (needle != "listening on " || !l.starts_with("admin")))
            .cloned()
    }

    pub fn expect_log(&mut self, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(line) = self.find(needle) {
                return line;
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                thread::sleep(Duration::from_millis(100));
                panic!("runtime exited ({status}):\n{}", self.log());
            }
            assert!(
                Instant::now() < deadline,
                "`{needle}` never logged:\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn path(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }

    #[cfg(target_os = "linux")]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    pub fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .unwrap();
        assert!(status.success());
    }

    pub fn wait_exit(&mut self, limit: Duration) -> ExitStatus {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "still running:\n{}", self.log());
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if thread::panicking() {
            eprintln!("--- runtime log ---\n{}", self.log());
        }
    }
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .no_proxy()
        .build()
        .unwrap()
}

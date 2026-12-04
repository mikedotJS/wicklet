//! HTTP listeners, routing, reload, admin socket and graceful shutdown.

use crate::{
    config::{self, Config},
    engine::{closing, plain, HttpResponse, Script},
    host::{files, net},
    metrics,
    pool::{self, Pool, Registry},
};
use anyhow::{Context as _, Result};
use http_body_util::Limited;
use hyper::{
    body::{Body as _, Incoming},
    header,
    service::service_fn,
    Request,
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    server::graceful::GracefulShutdown,
};
use notify::{RecursiveMode, Watcher};
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    signal::unix::{signal, SignalKind},
    sync::{mpsc, watch, Semaphore},
};
use tokio_io_timeout::TimeoutStream;

const MAX_CONNECTIONS: usize = 4096;
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// Bytes of a body read before taking an instance.
const PREBUFFER: usize = 64 << 10;
/// Time allowed to send them, and the base allowance for a longer body.
const BODY_GRACE: Duration = Duration::from_secs(10);
/// A response write stalled this long closes the connection.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

/// Where the configuration and bundles come from.
pub enum App {
    /// A TOML file; bundles are read from disk and can be reloaded.
    Files(PathBuf),
    /// Embedded by `compile`; relative data paths resolve against `base`.
    Embedded {
        config: Box<Config>,
        scripts: HashMap<String, Script>,
        base: PathBuf,
    },
}

pub struct Loaded {
    pub config: Config,
    pub base: PathBuf,
    pub scripts: HashMap<String, Script>,
}

impl App {
    pub fn load(&self) -> Result<Loaded> {
        match self {
            Self::Embedded {
                config,
                scripts,
                base,
            } => Ok(Loaded {
                config: (**config).clone(),
                base: base.clone(),
                scripts: scripts.clone(),
            }),
            Self::Files(path) => {
                let (config, _) = Config::load(path)?;
                let base = base_of(path);
                let mut scripts = HashMap::new();
                for service in &config.services {
                    scripts.insert(service.name.clone(), read_script(&base, service)?);
                }
                Ok(Loaded {
                    config,
                    base,
                    scripts,
                })
            }
        }
    }
}

pub fn base_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_owned(),
        _ => PathBuf::from("."),
    }
}

fn read_script(base: &Path, service: &config::Service) -> Result<Script> {
    let path = base.join(&service.entry);
    let source = std::fs::read_to_string(&path)
        .with_context(|| format!("service `{}`: cannot read {}", service.name, path.display()))?;
    Ok(Script::Source(source.into()))
}

/// Starts every service of a loaded app. Nothing is published unless all of
/// them load.
pub async fn build_pools(
    loaded: &Loaded,
    registry: &Arc<Registry>,
) -> Result<HashMap<String, Arc<Pool>>> {
    let main = tokio::runtime::Handle::current();
    let mut prepared = Vec::new();
    for service in &loaded.config.services {
        let grants = pool::grants(service, &loaded.base, registry, &main)?;
        let script = loaded
            .scripts
            .get(&service.name)
            .with_context(|| format!("no bundle for service `{}`", service.name))?;
        prepared.push((service, grants, script.clone()));
    }
    // After every database and directory exists, so that paths resolve.
    files::check_isolation(&loaded.config, &loaded.base)?;
    let starting = prepared
        .into_iter()
        .map(|(service, grants, script)| async move {
            let pool = Pool::start(service, grants, script).await?;
            anyhow::Ok((service.name.clone(), pool))
        });
    Ok(futures_util::future::try_join_all(starting)
        .await?
        .into_iter()
        .collect())
}

type Routes = Arc<RwLock<HashMap<SocketAddr, Arc<Vec<config::Route>>>>>;

#[derive(Clone)]
struct Shared {
    registry: Arc<Registry>,
    routes: Routes,
}

fn routes_for(config: &Config) -> HashMap<SocketAddr, Arc<Vec<config::Route>>> {
    config
        .sockets
        .iter()
        .map(|s| (s.listen, Arc::new(s.routes.clone())))
        .collect()
}

async fn handle(request: Request<Incoming>, address: SocketAddr, shared: Shared) -> HttpResponse {
    let (mut parts, body) = request.into_parts();
    let authority = parts
        .uri
        .authority()
        .map(|a| a.to_string())
        .or_else(|| {
            parts
                .headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| address.to_string());
    let Ok(authority) = authority.parse::<hyper::http::uri::Authority>() else {
        return plain(400, "Bad Request");
    };
    if authority.as_str().contains('@') {
        return plain(400, "Bad Request");
    }
    let path = parts.uri.path();
    if !path.starts_with('/') {
        return plain(400, "Bad Request");
    }
    let routes = shared
        .routes
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&address)
        .cloned();
    let Some(route) = routes.as_ref().and_then(|routes| {
        routes
            .iter()
            .filter(|r| r.matches(authority.host(), path))
            // `max_by_key` keeps the last of equals; the first listed wins.
            .rev()
            .max_by_key(|r| r.specificity())
    }) else {
        return plain(404, "Not Found");
    };
    let Some(pool) = shared.registry.pool(&route.service) else {
        return plain(503, "Service Unavailable");
    };
    let declared: Option<u64> = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    if declared.is_some_and(|n| n > pool.max_body as u64) {
        tokio::spawn(net::drain(net::boxed(body)));
        return plain(413, "Payload Too Large");
    }
    let path_and_query = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let Ok(uri) = format!("http://{authority}{path_and_query}").parse() else {
        return plain(400, "Bad Request");
    };
    // hyper accepts authorities that `new Request(url)` rejects; refusing them
    // in the engine would cost a runtime per request.
    if reqwest::Url::parse(&format!("http://{authority}{path_and_query}")).is_err() {
        return plain(400, "Bad Request");
    }
    parts.uri = uri;
    let body = net::boxed(Limited::new(body, pool.max_body));
    // A slow upload must not hold an instance: the start of every body is read
    // first (all of it, for most), and the rest may not dawdle.
    let body = if body.is_end_stream() {
        body
    } else {
        let read = net::read_ahead(body, PREBUFFER);
        match tokio::time::timeout(BODY_GRACE, read).await {
            Ok(Ok(body)) => net::paced(body, BODY_GRACE),
            Ok(Err(e)) if e.to_string().contains("length limit exceeded") => {
                return closing(plain(413, "Payload Too Large"))
            }
            Ok(Err(_)) => return plain(400, "Bad Request"),
            Err(_) => return plain(408, "Request Timeout"),
        }
    };
    pool.call(Request::from_parts(parts, body)).await
}

async fn accept_loop(
    listener: TcpListener,
    address: SocketAddr,
    shared: Shared,
    mut stop: watch::Receiver<bool>,
    connections: Arc<Semaphore>,
    graceful: Arc<GracefulShutdown>,
    admin: bool,
) {
    loop {
        let permit = tokio::select! {
            permit = connections.clone().acquire_owned() => permit,
            _ = stop.changed() => break,
        };
        let Ok(permit) = permit else { break };
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = stop.changed() => break,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(e) => {
                // Typically out of file descriptors: back off instead of spinning.
                eprintln!("accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        // A client that stops reading would otherwise keep its response in
        // memory, and a connection slot, for ever.
        let mut stream = TimeoutStream::new(stream);
        stream.set_write_timeout(Some(WRITE_TIMEOUT));
        let shared = shared.clone();
        let service = service_fn(move |request| {
            let shared = shared.clone();
            async move {
                let response = if admin {
                    metrics::serve(&request, &shared.registry)
                } else {
                    handle(request, address, shared).await
                };
                Ok::<_, std::convert::Infallible>(response)
            }
        });
        let connection = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HEADER_TIMEOUT)
            .serve_connection(TokioIo::new(Box::pin(stream)), service);
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            let _ = connection.await;
            drop(permit);
        });
    }
}

struct Listeners {
    shared: Shared,
    connections: Arc<Semaphore>,
    graceful: Arc<GracefulShutdown>,
    stops: Vec<(SocketAddr, watch::Sender<bool>)>,
}

impl Listeners {
    async fn bind(address: SocketAddr) -> Result<TcpListener> {
        TcpListener::bind(address)
            .await
            .with_context(|| format!("cannot listen on {address}"))
    }

    fn spawn(&mut self, listener: TcpListener, address: SocketAddr, admin: bool) {
        let local = listener.local_addr().unwrap_or(address);
        eprintln!(
            "{} on http://{local}",
            if admin {
                "admin listening"
            } else {
                "listening"
            }
        );
        let (stop, stopped) = watch::channel(false);
        tokio::spawn(accept_loop(
            listener,
            address,
            self.shared.clone(),
            stopped,
            if admin {
                Arc::new(Semaphore::new(16))
            } else {
                self.connections.clone()
            },
            self.graceful.clone(),
            admin,
        ));
        self.stops.push((address, stop));
    }
}

/// Publishes a freshly loaded app. In-flight requests finish on the old pools.
async fn reload(app: &App, listeners: &mut Listeners, admin: Option<SocketAddr>) -> Result<()> {
    let loaded = app.load()?;
    // Bind new sockets before changing anything.
    let mut added = Vec::new();
    for socket in &loaded.config.sockets {
        if !listeners.stops.iter().any(|(a, _)| *a == socket.listen) {
            added.push((Listeners::bind(socket.listen).await?, socket.listen));
        }
    }
    let pools = build_pools(&loaded, &listeners.shared.registry).await?;
    listeners.shared.registry.replace(pools);
    *listeners
        .shared
        .routes
        .write()
        .unwrap_or_else(|e| e.into_inner()) = routes_for(&loaded.config);
    let wanted: HashSet<SocketAddr> = loaded.config.sockets.iter().map(|s| s.listen).collect();
    listeners
        .stops
        .retain(|(address, _)| wanted.contains(address) || Some(*address) == admin);
    for (listener, address) in added {
        listeners.spawn(listener, address, false);
    }
    Ok(())
}

/// Rebuilds the services whose bundle changed.
async fn reload_bundles(
    app: &App,
    registry: &Arc<Registry>,
    seen: &mut HashMap<String, Arc<str>>,
) -> Result<()> {
    let loaded = app.load()?;
    let main = tokio::runtime::Handle::current();
    for service in &loaded.config.services {
        let Some(Script::Source(source)) = loaded.scripts.get(&service.name) else {
            continue;
        };
        if seen.get(&service.name) == Some(source) || registry.pool(&service.name).is_none() {
            continue;
        }
        let grants = pool::grants(service, &loaded.base, registry, &main)?;
        // The configuration is read again here, so check its layout again.
        files::check_isolation(&loaded.config, &loaded.base)?;
        match Pool::start(service, grants, Script::Source(source.clone())).await {
            Ok(pool) => {
                registry.insert(pool);
                eprintln!("reloaded service `{}`", service.name);
            }
            Err(e) => eprintln!("keeping previous `{}`: {e:#}", service.name),
        }
        seen.insert(service.name.clone(), source.clone());
    }
    Ok(())
}

fn sources(loaded: &Loaded) -> HashMap<String, Arc<str>> {
    loaded
        .scripts
        .iter()
        .filter_map(|(name, script)| match script {
            Script::Source(source) => Some((name.clone(), source.clone())),
            Script::Bytecode(_) => None,
        })
        .collect()
}

/// Watches bundle directories; editors and esbuild replace files, so the
/// directory is watched rather than the file.
fn watch_bundles(loaded: &Loaded) -> Result<(notify::RecommendedWatcher, mpsc::Receiver<()>)> {
    let (changed, changes) = mpsc::channel(1);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.is_ok_and(|e| !e.kind.is_access()) {
            let _ = changed.try_send(());
        }
    })?;
    let directories: HashSet<PathBuf> = loaded
        .config
        .services
        .iter()
        .map(|s| base_of(&loaded.base.join(&s.entry)))
        .collect();
    for directory in directories {
        watcher.watch(&directory, RecursiveMode::NonRecursive)?;
    }
    Ok((watcher, changes))
}

pub async fn serve(app: App, watch: bool) -> Result<()> {
    // Registered first so that a signal during startup is not fatal.
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;

    let loaded = app.load()?;
    let registry = Arc::new(Registry::default());
    registry.replace(build_pools(&loaded, &registry).await?);
    let shared = Shared {
        registry: registry.clone(),
        routes: Arc::new(RwLock::new(routes_for(&loaded.config))),
    };
    let mut listeners = Listeners {
        shared,
        connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        graceful: Arc::new(GracefulShutdown::new()),
        stops: Vec::new(),
    };
    let admin = loaded.config.admin.as_ref().map(|a| a.listen);
    let mut bound = Vec::new();
    for socket in &loaded.config.sockets {
        bound.push((Listeners::bind(socket.listen).await?, socket.listen, false));
    }
    if let Some(address) = admin {
        bound.push((Listeners::bind(address).await?, address, true));
    }
    // Watching before announcing readiness, so no change is missed.
    let mut seen = sources(&loaded);
    let mut watching = match watch {
        true => Some(watch_bundles(&loaded)?),
        false => None,
    };
    for (listener, address, is_admin) in bound {
        listeners.spawn(listener, address, is_admin);
    }

    loop {
        let change = async {
            match watching.as_mut() {
                Some((_, changes)) => changes.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = interrupt.recv() => break,
            _ = terminate.recv() => break,
            _ = hangup.recv() => match reload(&app, &mut listeners, admin).await {
                Ok(()) => {
                    eprintln!("configuration reloaded");
                    if let Ok(loaded) = app.load() {
                        seen = sources(&loaded);
                    }
                }
                Err(e) => eprintln!("reload failed, still serving the previous configuration: {e:#}"),
            },
            Some(()) = change => {
                // Let the bundler finish writing.
                tokio::time::sleep(Duration::from_millis(150)).await;
                if let Some((_, changes)) = watching.as_mut() {
                    while changes.try_recv().is_ok() {}
                }
                if let Err(e) = reload_bundles(&app, &registry, &mut seen).await {
                    eprintln!("reload failed: {e:#}");
                }
            }
        }
    }

    eprintln!("shutting down");
    // Stops the accept loops and closes the listening sockets.
    listeners.stops.clear();
    let Listeners { graceful, .. } = listeners;
    let drain = async {
        match Arc::try_unwrap(graceful) {
            Ok(graceful) => graceful.shutdown().await,
            Err(shared) => {
                // The accept loops release their handle as they exit.
                let mut shared = shared;
                loop {
                    tokio::task::yield_now().await;
                    match Arc::try_unwrap(shared) {
                        Ok(graceful) => break graceful.shutdown().await,
                        Err(again) => shared = again,
                    }
                }
            }
        }
        // `waitUntil` work outlives its connection.
        for pool in registry.all() {
            pool.idle().await;
        }
    };
    tokio::select! {
        () = drain => {}
        () = tokio::time::sleep(SHUTDOWN_GRACE) => eprintln!("grace period over, exiting"),
        _ = interrupt.recv() => eprintln!("interrupted, exiting"),
    }
    Ok(())
}

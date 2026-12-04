//! A service's instances: one thread per QuickJS runtime, one shared queue.

use crate::{
    alloc::HeapStats,
    config::{self, Binding},
    engine::{plain, Engine, HttpRequest, HttpResponse, Script},
    host::{db, files, net, password, Grants},
};
use anyhow::{bail, Context as _, Result};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        Arc, RwLock,
    },
    time::Duration,
};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

const THREAD_STACK: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub struct Metrics {
    pub requests: AtomicU64,
    pub rejected: AtomicU64,
    pub errors: AtomicU64,
    pub recycles: AtomicU64,
    pub active: AtomicUsize,
}

struct Job {
    request: HttpRequest,
    reply: oneshot::Sender<HttpResponse>,
    _slot: OwnedSemaphorePermit,
}

pub struct Pool {
    pub name: String,
    pub max_body: usize,
    pub metrics: Metrics,
    pub heaps: Vec<Arc<HeapStats>>,
    /// One permit per instance plus one per queue place.
    slots: Arc<Semaphore>,
    capacity: usize,
    jobs: async_channel::Sender<Job>,
}

/// Everything needed to (re)build one engine.
struct Blueprint {
    grants: Arc<Grants>,
    script: Script,
    memory_limit: usize,
    timeout: Duration,
}

impl Blueprint {
    async fn build(&self, heap: Arc<HeapStats>) -> Result<Engine> {
        Engine::new(
            self.grants.clone(),
            &self.script,
            self.memory_limit,
            self.timeout,
            heap,
            true,
        )
        .await
    }
}

/// Opens databases and resolves environment variables for a service.
pub fn grants(
    service: &config::Service,
    base: &Path,
    registry: &Arc<Registry>,
    main: &tokio::runtime::Handle,
    database_owners: &mut HashMap<std::path::PathBuf, String>,
) -> Result<Arc<Grants>> {
    let mut dbs = HashMap::new();
    let mut vars = BTreeMap::new();
    let mut stores = HashMap::new();
    for (name, binding) in &service.bindings {
        match binding {
            Binding::Sqlite(path) => {
                let path = base.join(path);
                let database = db::open(&path)?;
                let canonical = path.canonicalize()?;
                if let Some(owner) = database_owners.insert(canonical, service.name.clone()) {
                    if owner != service.name {
                        bail!(
                            "services `{owner}` and `{}` cannot share a database file",
                            service.name
                        );
                    }
                    bail!("service `{owner}` binds the same database twice");
                }
                dbs.insert(name.clone(), database);
            }
            Binding::Env(variable) => {
                let value = std::env::var(variable)
                    .with_context(|| format!("environment variable `{variable}` is not set"))?;
                vars.insert(name.clone(), value);
            }
            Binding::Argon2id(params) => password::validate(*params)?,
            Binding::Service(_) => {}
            Binding::Files(path) => {
                stores.insert(name.clone(), files::Store::open(&base.join(path))?);
            }
        }
    }
    let outbound = net::Outbound::new(
        &service.fetch_allow,
        Duration::from_millis(service.fetch_timeout_ms),
        service.fetch_max_response_mb << 20,
    )?;
    Ok(Arc::new(Grants {
        bindings: service.bindings.clone(),
        vars,
        dbs,
        stores,
        outbound,
        registry: registry.clone(),
        main: main.clone(),
    }))
}

impl Pool {
    /// Spawns the instances and waits for every one to load the bundle.
    pub async fn start(
        service: &config::Service,
        grants: Arc<Grants>,
        script: Script,
    ) -> Result<Arc<Self>> {
        let (jobs, queue) = async_channel::unbounded::<Job>();
        let blueprint = Arc::new(Blueprint {
            grants,
            script,
            memory_limit: service.memory_limit_mb << 20,
            timeout: Duration::from_millis(service.timeout_ms),
        });
        let capacity = service.instances + service.queue_capacity;
        let pool = Arc::new(Self {
            name: service.name.clone(),
            max_body: service.max_body_mb << 20,
            metrics: Metrics::default(),
            heaps: (0..service.instances).map(|_| Arc::default()).collect(),
            slots: Arc::new(Semaphore::new(capacity)),
            capacity,
            jobs,
        });
        // Instances load side by side.
        let mut loading = Vec::new();
        for (index, heap) in pool.heaps.iter().cloned().enumerate() {
            let (ready, loaded) = oneshot::channel();
            let blueprint = blueprint.clone();
            let queue = queue.clone();
            // A weak handle: holding the pool would keep its queue open forever.
            let owner = Arc::downgrade(&pool);
            let name = format!("{}-{index}", service.name);
            std::thread::Builder::new()
                .name(name.clone())
                .stack_size(THREAD_STACK)
                .spawn(move || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime,
                        Err(e) => {
                            let _ = ready.send(Err(e.into()));
                            return;
                        }
                    };
                    runtime.block_on(worker(blueprint, queue, heap, owner, ready, name));
                })?;
            loading.push(loaded);
        }
        for loaded in loading {
            loaded
                .await
                .context("instance thread died while loading")?
                .with_context(|| format!("service `{}`", service.name))?;
        }
        Ok(pool)
    }

    /// Queues a request; `503` when the queue is full.
    pub async fn call(&self, request: HttpRequest) -> HttpResponse {
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            tokio::spawn(net::drain(request.into_body()));
            self.metrics.rejected.fetch_add(1, Relaxed);
            let mut response = plain(503, "Service Unavailable");
            response.headers_mut().insert(
                hyper::header::RETRY_AFTER,
                hyper::header::HeaderValue::from_static("1"),
            );
            return response;
        };
        self.metrics.requests.fetch_add(1, Relaxed);
        let (reply, response) = oneshot::channel();
        let job = Job {
            request,
            reply,
            _slot: slot,
        };
        if self.jobs.send(job).await.is_err() {
            return plain(503, "Service Unavailable");
        }
        response
            .await
            .unwrap_or_else(|_| plain(500, "Internal Server Error"))
    }

    /// Requests admitted but not yet being executed.
    pub fn queue_depth(&self) -> usize {
        self.jobs.len()
    }

    /// Resolves once nothing is queued or running, `waitUntil` work included.
    pub async fn idle(&self) {
        let all = u32::try_from(self.capacity).unwrap_or(u32::MAX);
        let _ = self.slots.acquire_many(all).await;
    }
}

async fn worker(
    blueprint: Arc<Blueprint>,
    queue: async_channel::Receiver<Job>,
    heap: Arc<HeapStats>,
    owner: std::sync::Weak<Pool>,
    ready: oneshot::Sender<Result<()>>,
    name: String,
) {
    let mut engine = match blueprint.build(heap.clone()).await {
        Ok(engine) => {
            let _ = ready.send(Ok(()));
            Some(engine)
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    while let Ok(job) = queue.recv().await {
        // The client gave up while the request was queued.
        if job.reply.is_closed() {
            continue;
        }
        let pool = owner.upgrade();
        let metrics = pool.as_ref().map(|p| &p.metrics);
        if engine.is_none() {
            match blueprint.build(heap.clone()).await {
                Ok(built) => engine = Some(built),
                Err(e) => {
                    eprintln!("[{name}] cannot recreate runtime: {e:#}");
                    let _ = job.reply.send(plain(500, "Internal Server Error"));
                    continue;
                }
            }
        }
        let Some(current) = engine.as_mut() else {
            continue;
        };
        if let Some(m) = metrics {
            m.active.fetch_add(1, Relaxed);
        }
        if let Err(e) = current.handle(job.request, job.reply).await {
            eprintln!("[{name}] request failed: {e:#}");
            if let Some(m) = metrics {
                m.errors.fetch_add(1, Relaxed);
            }
        }
        let discard = current.unhealthy();
        if let Some(m) = metrics {
            m.active.fetch_sub(1, Relaxed);
        }
        if discard {
            eprintln!("[{name}] runtime discarded and recreated");
            if let Some(m) = metrics {
                m.recycles.fetch_add(1, Relaxed);
            }
            // Drop first so both heaps never coexist.
            engine = None;
            match blueprint.build(heap.clone()).await {
                Ok(built) => engine = Some(built),
                Err(e) => eprintln!("[{name}] cannot recreate runtime: {e:#}"),
            }
        }
        // Released only now, so a recycle counts against capacity.
        drop(job._slot);
    }
}

/// Current pools, swapped as a whole on reload.
#[derive(Default)]
pub struct Registry(RwLock<HashMap<String, Arc<Pool>>>);

impl Registry {
    pub fn pool(&self, name: &str) -> Option<Arc<Pool>> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    pub fn all(&self) -> Vec<Arc<Pool>> {
        let mut pools: Vec<_> = self
            .0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        pools.sort_by(|a, b| a.name.cmp(&b.name));
        pools
    }

    pub fn replace(&self, pools: HashMap<String, Arc<Pool>>) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = pools;
    }

    pub fn insert(&self, pool: Arc<Pool>) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pool.name.clone(), pool);
    }
}

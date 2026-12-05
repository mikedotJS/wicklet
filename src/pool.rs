//! A service's instances: one thread per QuickJS runtime, one shared queue.
//! With `max_instances`, instances are added while requests wait and retired
//! once unneeded.

use crate::{
    alloc::HeapStats,
    config::{self, Binding},
    engine::{plain, Engine, HttpRequest, HttpResponse, Script},
    host::{db, files, net, password, Grants},
};
use anyhow::{Context as _, Result};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        Arc, Mutex, MutexGuard, RwLock, Weak,
    },
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

const THREAD_STACK: usize = 4 * 1024 * 1024;
/// An instance is added once a request has waited this long, or the queue has
/// not emptied for this long: about what loading one takes.
const PATIENCE: Duration = Duration::from_millis(10);
/// Pause after an extra instance failed to load.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(5);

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
    /// Dropped when an instance takes the job, which ends the caller's wait.
    taken: Option<oneshot::Sender<()>>,
}

pub struct Pool {
    pub name: String,
    pub max_body: usize,
    pub metrics: Metrics,
    scale: Mutex<Scale>,
    min: usize,
    max: usize,
    quiet: Duration,
    /// One permit per possible instance plus one per queue place.
    slots: Arc<Semaphore>,
    capacity: usize,
    jobs: async_channel::Sender<Job>,
    /// Handed to each instance.
    queue: async_channel::Receiver<Job>,
    blueprint: Arc<Blueprint>,
    /// Requests not yet answered. Unlike `slots`, it does not count the ones
    /// whose instance is only finishing up.
    unanswered: AtomicUsize,
}

/// Counts a request as unanswered until dropped, cancellation included.
struct Unanswered<'a>(&'a AtomicUsize);

impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

struct Scale {
    /// One place per possible instance, free or taken.
    places: Vec<Option<Instance>>,
    /// When every instance was last needed.
    last_full: Instant,
    /// When the queue was last seen empty.
    drained: Instant,
    retry_at: Instant,
}

struct Instance {
    heap: Arc<HeapStats>,
    state: State,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Loading,
    Ready,
    /// Retired; its place stays taken until its engine is gone.
    Leaving,
}

impl Scale {
    /// Instances serving, or about to.
    fn live(&self) -> usize {
        let instances = self.places.iter().flatten();
        instances.filter(|i| i.state != State::Leaving).count()
    }

    fn loading(&self) -> usize {
        let instances = self.places.iter().flatten();
        instances.filter(|i| i.state == State::Loading).count()
    }

    fn ready(&self) -> usize {
        let instances = self.places.iter().flatten();
        instances.filter(|i| i.state == State::Ready).count()
    }

    fn set(&mut self, index: usize, state: State) {
        if let Some(instance) = &mut self.places[index] {
            instance.state = state;
        }
    }

    fn add(&mut self) -> Option<(usize, Arc<HeapStats>)> {
        let index = self.places.iter().position(Option::is_none)?;
        let heap = Arc::<HeapStats>::default();
        self.places[index] = Some(Instance {
            heap: heap.clone(),
            state: State::Loading,
        });
        Some((index, heap))
    }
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
) -> Result<Arc<Grants>> {
    let mut dbs = HashMap::new();
    let mut vars = BTreeMap::new();
    let mut stores = HashMap::new();
    for (name, binding) in &service.bindings {
        match binding {
            Binding::Sqlite(path) => {
                let database = db::open(&base.join(path))?;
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
    /// Spawns the minimum instances and waits for each to load the bundle.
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
        let min = service.instances;
        let max = service.max_instances.unwrap_or(min);
        let capacity = max + service.queue_capacity;
        let pool = Arc::new(Self {
            name: service.name.clone(),
            max_body: service.max_body_mb << 20,
            metrics: Metrics::default(),
            scale: Mutex::new(Scale {
                places: (0..max).map(|_| None).collect(),
                last_full: Instant::now(),
                drained: Instant::now(),
                retry_at: Instant::now(),
            }),
            min,
            max,
            quiet: Duration::from_millis(service.scale_down_after_ms),
            slots: Arc::new(Semaphore::new(capacity)),
            capacity,
            jobs,
            queue,
            blueprint,
            unanswered: AtomicUsize::new(0),
        });
        // Instances load side by side.
        let mut loading = Vec::new();
        for _ in 0..min {
            let (ready, loaded) = oneshot::channel();
            let (index, heap) = pool.scale().add().context("no free instance")?;
            pool.spawn(index, heap, Some(ready))?;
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

    fn scale(&self) -> MutexGuard<'_, Scale> {
        self.scale.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `ready` reports the load; without it, a failure frees the place.
    fn spawn(
        self: &Arc<Self>,
        index: usize,
        heap: Arc<HeapStats>,
        ready: Option<oneshot::Sender<Result<()>>>,
    ) -> Result<()> {
        let worker = Worker {
            blueprint: self.blueprint.clone(),
            queue: self.queue.clone(),
            heap,
            // A weak handle: holding the pool would keep its queue open forever.
            owner: Arc::downgrade(self),
            name: format!("{}-{index}", self.name),
            index,
            // A fixed pool never wakes up to retire.
            quiet: (self.max > self.min).then_some(self.quiet),
        };
        std::thread::Builder::new()
            .name(worker.name.clone())
            .stack_size(THREAD_STACK)
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(e) => return worker.failed(ready, e.into()),
                };
                let (owner, index) = (worker.owner.clone(), worker.index);
                if runtime.block_on(worker.run(ready)) {
                    if let Some(pool) = owner.upgrade() {
                        pool.left(index);
                    }
                }
            })?;
        Ok(())
    }

    /// Adds an instance if more requests are queued than instances are about
    /// to take them.
    fn grow(self: &Arc<Self>) {
        let added = {
            let mut scale = self.scale();
            if self.jobs.len() <= scale.loading() {
                return;
            }
            scale.last_full = Instant::now();
            if Instant::now() >= scale.retry_at {
                scale.add()
            } else {
                None
            }
        };
        if let Some((index, heap)) = added {
            if let Err(e) = self.spawn(index, heap, None) {
                eprintln!("[{}] cannot add an instance: {e:#}", self.name);
                self.release(index);
            }
        }
    }

    fn note_drained(&self) {
        if self.jobs.is_empty() {
            self.scale().drained = Instant::now();
        }
    }

    /// Requests quicker than `PATIENCE` can still pile up without end.
    fn backlogged(&self) -> bool {
        !self.jobs.is_empty() && self.scale().drained.elapsed() >= PATIENCE
    }

    /// Restarts the quiet period while every instance has a request to answer.
    fn note_demand(&self) {
        if self.max == self.min {
            return;
        }
        let mut scale = self.scale();
        if self.unanswered.load(Relaxed) >= scale.live() {
            scale.last_full = Instant::now();
        }
    }

    /// Gives back the place of an instance that could not load.
    fn release(&self, index: usize) {
        let mut scale = self.scale();
        scale.places[index] = None;
        scale.retry_at = Instant::now() + RETRY_AFTER_FAILURE;
    }

    /// Gives back the place of a retired instance, its engine now dropped.
    fn left(self: &Arc<Self>, index: usize) {
        self.scale().places[index] = None;
        // A request may have arrived while the place was still taken.
        self.grow();
    }

    /// Whether instance `index` should stop: more than the minimum have loaded
    /// and not all instances have been needed for a while. One per quiet
    /// period. One still loading does not count: it may yet fail.
    fn retire(&self, index: usize) -> bool {
        let mut scale = self.scale();
        let live = scale.live();
        let unneeded = scale.ready() > self.min
            && self.jobs.is_empty()
            && self.unanswered.load(Relaxed) < live
            && scale.last_full.elapsed() >= self.quiet;
        if unneeded {
            scale.set(index, State::Leaving);
            scale.last_full = Instant::now();
        }
        unneeded
    }

    /// Queues a request; `503` when the queue is full.
    pub async fn call(self: &Arc<Self>, request: HttpRequest) -> HttpResponse {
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
        // Only a pool that can grow needs to know how long requests wait.
        let (taken, waiting) = (self.max > self.min).then(oneshot::channel).unzip();
        let job = Job {
            request,
            reply,
            _slot: slot,
            taken,
        };
        if self.max > self.min {
            self.note_drained();
        }
        if self.jobs.send(job).await.is_err() {
            return plain(503, "Service Unavailable");
        }
        self.unanswered.fetch_add(1, Relaxed);
        let _unanswered = Unanswered(&self.unanswered);
        self.note_demand();
        if let Some(waiting) = waiting {
            if self.backlogged() || tokio::time::timeout(PATIENCE, waiting).await.is_err() {
                self.grow();
            }
        }
        let answer = response.await;
        // Demand lasted until now.
        self.note_demand();
        answer.unwrap_or_else(|_| plain(500, "Internal Server Error"))
    }

    /// Requests admitted but not yet being executed.
    pub fn queue_depth(&self) -> usize {
        self.jobs.len()
    }

    /// The heap of every existing instance, by instance number.
    pub fn heaps(&self) -> Vec<(usize, Arc<HeapStats>)> {
        let scale = self.scale();
        let places = scale.places.iter().enumerate();
        places
            .filter_map(|(index, i)| Some((index, i.as_ref()?.heap.clone())))
            .collect()
    }

    /// Resolves once nothing is queued or running, `waitUntil` work included.
    pub async fn idle(&self) {
        let all = u32::try_from(self.capacity).unwrap_or(u32::MAX);
        let _ = self.slots.acquire_many(all).await;
    }
}

/// Why an instance gets no further request.
enum Stop {
    Retired,
    /// The pool is gone.
    Closed,
}

/// One instance thread.
struct Worker {
    blueprint: Arc<Blueprint>,
    queue: async_channel::Receiver<Job>,
    heap: Arc<HeapStats>,
    owner: Weak<Pool>,
    name: String,
    index: usize,
    quiet: Option<Duration>,
}

impl Worker {
    fn failed(&self, ready: Option<oneshot::Sender<Result<()>>>, error: anyhow::Error) {
        match ready {
            Some(ready) => drop(ready.send(Err(error))),
            None => {
                eprintln!("[{}] cannot add an instance: {error:#}", self.name);
                if let Some(pool) = self.owner.upgrade() {
                    pool.release(self.index);
                }
            }
        }
    }

    fn retire(&self) -> bool {
        self.quiet.is_some()
            && self
                .owner
                .upgrade()
                .is_some_and(|pool| pool.retire(self.index))
    }

    /// The next request.
    async fn next(&self) -> std::result::Result<Job, Stop> {
        let Some(quiet) = self.quiet else {
            return self.queue.recv().await.map_err(|_| Stop::Closed);
        };
        loop {
            // Dropping a pending `recv` takes nothing from the queue.
            match tokio::time::timeout(quiet, self.queue.recv()).await {
                Ok(job) => return job.map_err(|_| Stop::Closed),
                Err(_) if self.retire() => return Err(Stop::Retired),
                Err(_) => {}
            }
        }
    }

    /// Returns whether this instance retired.
    async fn run(self, ready: Option<oneshot::Sender<Result<()>>>) -> bool {
        let mut engine = match self.blueprint.build(self.heap.clone()).await {
            Ok(engine) => Some(engine),
            Err(e) => {
                self.failed(ready, e);
                return false;
            }
        };
        if let Some(pool) = self.owner.upgrade() {
            pool.scale().set(self.index, State::Ready);
        }
        if let Some(ready) = ready {
            let _ = ready.send(Ok(()));
        }
        let name = &self.name;
        loop {
            let job = match self.next().await {
                Ok(job) => job,
                Err(Stop::Retired) => return true,
                Err(Stop::Closed) => return false,
            };
            if job.taken.is_some() {
                if let Some(pool) = self.owner.upgrade() {
                    pool.note_drained();
                }
            }
            drop(job.taken);
            // The client gave up while the request was queued.
            if job.reply.is_closed() {
                continue;
            }
            let pool = self.owner.upgrade();
            let metrics = pool.as_ref().map(|p| &p.metrics);
            if engine.is_none() {
                match self.blueprint.build(self.heap.clone()).await {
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
                match self.blueprint.build(self.heap.clone()).await {
                    Ok(built) => engine = Some(built),
                    Err(e) => eprintln!("[{name}] cannot recreate runtime: {e:#}"),
                }
            }
            // Released only now, so a recycle counts against capacity.
            drop(job._slot);
            // Checked after work too: under light steady traffic no instance
            // stays idle long enough to time out.
            if self.retire() {
                return true;
            }
        }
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

//! One QuickJS-ng runtime holding one loaded bundle.
//!
//! An `Engine` lives on a single thread and handles one request at a time.

use crate::{
    alloc::{HeapStats, LimitedAllocator},
    config::Binding,
    host::{
        self,
        net::{self, BoxBody, BoxError},
        Bytes, Grants, Host, SharedBody,
    },
};
use anyhow::{anyhow, bail, Context as _, Result};
use hyper::body::{Body as _, Bytes as Data, Frame};
use rquickjs::{
    async_with,
    function::{Async, Func},
    module::WriteOptions,
    AsyncContext, AsyncRuntime, CatchResultExt, Ctx, Function, Module, Object, Promise, Value,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        Arc, LazyLock,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

/// `src/js/runtime.js`, compiled by `build.rs`.
const RUNTIME_BYTECODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/runtime.qjsc"));
const MAX_JS_STACK: usize = 512 * 1024;

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_ms() -> u64 {
    EPOCH.elapsed().as_millis() as u64
}

/// An application bundle, as source or as QuickJS bytecode.
#[derive(Clone)]
pub enum Script {
    Source(Arc<str>),
    /// Only ever produced by `compile_bytecode` of this same binary.
    Bytecode(Arc<[u8]>),
}

pub type HttpRequest = hyper::Request<BoxBody>;
pub type HttpResponse = hyper::Response<BoxBody>;

pub fn plain(status: u16, message: &str) -> HttpResponse {
    let mut response = hyper::Response::new(net::full(message.to_owned()));
    *response.status_mut() =
        hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::INTERNAL_SERVER_ERROR);
    response.headers_mut().insert(
        hyper::header::CONTENT_TYPE,
        hyper::header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// Compiles an ES module without running it.
pub async fn compile_bytecode(name: &str, source: &str) -> Result<Vec<u8>> {
    let runtime = AsyncRuntime::new()?;
    let context = AsyncContext::full(&runtime).await?;
    let (name, source) = (name.to_owned(), source.to_owned());
    async_with!(context => |ctx| {
        Module::declare(ctx.clone(), name, source)
            .and_then(|m| m.write(WriteOptions::default()))
            .catch(&ctx)
            .map_err(|e| anyhow!("{e}"))
    })
    .await
}

fn install_globals(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
    llrt_exceptions::init(ctx)?;
    llrt_events::init(ctx)?;
    llrt_abort::init(ctx)?;
    llrt_url::init(ctx)?;
    llrt_util::init(ctx)?;
    llrt_buffer::init(ctx)?;
    llrt_crypto::init(ctx)?;
    llrt_console::init(ctx)?;
    // Node's Buffer comes with the Blob module; the runtime does not offer it.
    ctx.globals().remove("Buffer")
}

fn binding_descriptors<'js>(ctx: &Ctx<'js>, grants: &Grants) -> rquickjs::Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;
    for (name, binding) in &grants.bindings {
        let entry = Object::new(ctx.clone())?;
        entry.set(
            "kind",
            match binding {
                Binding::Sqlite(_) => "sqlite",
                Binding::Argon2id(_) => "argon2id",
                Binding::Service(_) => "service",
                Binding::Env(_) => "env",
                Binding::Files(_) => "files",
            },
        )?;
        if let Some(value) = grants.vars.get(name) {
            entry.set("value", value.as_str())?;
        }
        object.set(name.as_str(), entry)?;
    }
    Ok(object)
}

/// A body cut off at the limit cannot be drained, so the connection closes
/// after this response. Saying so keeps clients from reusing it.
pub fn closing(mut response: HttpResponse) -> HttpResponse {
    let close = hyper::header::HeaderValue::from_static("close");
    response
        .headers_mut()
        .insert(hyper::header::CONNECTION, close);
    response
}

#[derive(Default)]
struct Responder {
    /// Set once reading the request body has hit its size limit.
    cut_off: Rc<Cell<bool>>,
    /// Set once the deadline has interrupted this request.
    interrupted: Arc<AtomicBool>,
    request_body: Option<(SharedBody, tokio::runtime::Handle)>,
    reply: Option<oneshot::Sender<HttpResponse>>,
    chunks: Option<mpsc::Sender<Result<Frame<Data>, BoxError>>>,
}

impl Responder {
    fn head(status: u16, headers: &[Vec<String>], body: BoxBody) -> Result<HttpResponse> {
        let mut builder = hyper::Response::builder().status(status);
        for pair in headers {
            let [name, value] = pair.as_slice() else {
                bail!("invalid header");
            };
            if !net::is_hop_header(name) {
                builder = builder.header(name.as_str(), net::header_value(value)?);
            }
        }
        Ok(builder.body(body)?)
    }

    /// Discards a request body nobody is reading, off the JS thread: an unread
    /// body stalls its connection, and dropping it resets one still uploading.
    fn release_request_body(&mut self) {
        let Some((body, main)) = self.request_body.take() else {
            return;
        };
        if let Some(unread) = body.try_lock().ok().and_then(|mut b| b.take()) {
            main.spawn(net::drain(unread));
        }
    }

    fn respond(&mut self, response: Result<HttpResponse>) {
        if let Some(reply) = self.reply.take() {
            // Frameworks can catch the interruption and answer with their own
            // error page: it is still a timeout.
            let response = if self.interrupted.load(Relaxed) {
                Ok(plain(504, "Gateway Timeout"))
            } else {
                response
            };
            let response = response.unwrap_or_else(|e| {
                eprintln!("invalid response: {e:#}");
                plain(500, "Internal Server Error")
            });
            let response = if self.cut_off.get() {
                closing(response)
            } else {
                response
            };
            let _ = reply.send(response);
        }
    }
}

fn responder_object<'js>(
    ctx: &Ctx<'js>,
    responder: &Rc<RefCell<Responder>>,
) -> rquickjs::Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;

    let r = responder.clone();
    object.set(
        "send",
        Func::from(move |status: u16, headers: Vec<Vec<String>>, body: Bytes| {
            let body = body.0.map_or_else(net::empty, net::full);
            let mut r = r.borrow_mut();
            r.release_request_body();
            r.respond(Responder::head(status, &headers, body));
        }),
    )?;

    let r = responder.clone();
    object.set(
        "start",
        Func::from(move |status: u16, headers: Vec<Vec<String>>| {
            let (tx, rx) = mpsc::channel(4);
            let body = net::channel(rx);
            let mut r = r.borrow_mut();
            r.chunks = Some(tx);
            r.respond(Responder::head(status, &headers, body));
        }),
    )?;

    let r = responder.clone();
    object.set(
        "write",
        Func::from(Async(move |chunk: Bytes| {
            let tx = r.borrow().chunks.clone();
            // `false` tells JS the client is gone.
            async move {
                match (tx, chunk.0) {
                    (Some(tx), Some(bytes)) => tx.send(Ok(Frame::data(bytes.into()))).await.is_ok(),
                    (tx, None) => tx.is_some(),
                    (None, _) => false,
                }
            }
        })),
    )?;

    let r = responder.clone();
    object.set(
        "finish",
        Func::from(move || {
            let mut r = r.borrow_mut();
            r.release_request_body();
            r.chunks = None;
        }),
    )?;

    Ok(object)
}

pub struct Engine {
    // Declaration order is drop order: the context must go before its runtime.
    context: AsyncContext,
    _runtime: AsyncRuntime,
    host: Rc<Host>,
    heap: Arc<HeapStats>,
    deadline: Arc<AtomicU64>,
    interrupted: Arc<AtomicBool>,
    timeout: Duration,
    failed: bool,
}

impl Engine {
    /// Builds a runtime, installs the Web APIs and evaluates the bundle.
    /// With `serve`, the default export must have a `fetch` method.
    pub async fn new(
        grants: Arc<Grants>,
        script: &Script,
        memory_limit: usize,
        timeout: Duration,
        heap: Arc<HeapStats>,
        serve: bool,
    ) -> Result<Self> {
        let runtime =
            AsyncRuntime::new_with_alloc(LimitedAllocator::new(memory_limit, heap.clone()))
                .context("cannot create the JS runtime (memory limit too low?)")?;
        runtime.set_max_stack_size(MAX_JS_STACK).await;
        let deadline = Arc::new(AtomicU64::new(now_ms() + timeout.as_millis() as u64));
        let interrupted = Arc::new(AtomicBool::new(false));
        let (watched, fired) = (deadline.clone(), interrupted.clone());
        runtime
            .set_interrupt_handler(Some(Box::new(move || {
                let late = now_ms() > watched.load(Relaxed);
                if late {
                    fired.store(true, Relaxed);
                }
                late
            })))
            .await;
        runtime
            .set_host_promise_rejection_tracker(Some(Box::new(
                |_ctx, _promise, reason, handled| {
                    if !handled {
                        if let Some(e) = reason.as_exception() {
                            eprintln!("unhandled rejection: {e}");
                        }
                    }
                },
            )))
            .await;
        let context = AsyncContext::full(&runtime).await?;
        let host = Host::new(grants);
        let script = script.clone();

        let setup = {
            let host = host.clone();
            async_with!(context => |ctx| {
                let run = async {
                    install_globals(&ctx).catch(&ctx).map_err(|e| anyhow!("{e}"))?;
                    let caught = |e: rquickjs::CaughtError<'_>| anyhow!("{e}");

                    // SAFETY: produced by `build.rs` with this same QuickJS.
                    let layer = unsafe { Module::load(ctx.clone(), RUNTIME_BYTECODE) }.catch(&ctx).map_err(caught)?;
                    let (_, done) = layer.eval().catch(&ctx).map_err(caught)?;
                    done.finish::<()>().catch(&ctx).map_err(caught)?;

                    let init: Function = ctx.globals().get("__init").catch(&ctx).map_err(caught)?;
                    let native = host::object(&ctx, &host).catch(&ctx).map_err(caught)?;
                    let bindings = binding_descriptors(&ctx, &host.grants).catch(&ctx).map_err(caught)?;
                    init.call::<_, ()>((native, bindings)).catch(&ctx).map_err(caught)?;

                    let module = match &script {
                        Script::Source(source) => Module::declare(ctx.clone(), "app.js", source.as_bytes()),
                        // SAFETY: bytecode is only embedded by this binary's `compile`.
                        Script::Bytecode(bytes) => unsafe { Module::load(ctx.clone(), bytes) },
                    }
                    .catch(&ctx)
                    .map_err(caught)?;
                    let (module, evaluated) = module.eval().catch(&ctx).map_err(caught)?;
                    evaluated.into_future::<()>().await.catch(&ctx).map_err(caught)?;

                    let default: Value = module.get("default").unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
                    let name = if serve { "__serve" } else { "__run" };
                    let entry: Function = ctx.globals().get(name).catch(&ctx).map_err(caught)?;
                    let promise: Promise = entry.call((default,)).catch(&ctx).map_err(caught)?;
                    promise.into_future::<()>().await.catch(&ctx).map_err(caught)
                };
                run.await
            })
        };
        // The interrupt handler stops synchronous loops, the timer stops
        // promises that never settle.
        tokio::time::timeout(timeout, setup)
            .await
            .map_err(|_| anyhow!("bundle did not finish loading within {timeout:?}"))??;
        if heap.exhausted.load(Relaxed) {
            bail!("memory limit reached while loading the bundle");
        }
        deadline.store(u64::MAX, Relaxed);

        Ok(Self {
            context,
            _runtime: runtime,
            host,
            heap,
            deadline,
            interrupted,
            timeout,
            failed: false,
        })
    }

    /// Whether this engine must be discarded.
    pub fn unhealthy(&self) -> bool {
        self.failed
            || self.interrupted.load(Relaxed)
            || self.host.uncaught.get()
            || self.heap.exhausted.load(Relaxed)
    }

    /// Runs one request, replying as soon as the response head is known, and
    /// returns once the body is written and `waitUntil` work has settled.
    pub async fn handle(
        &mut self,
        request: HttpRequest,
        reply: oneshot::Sender<HttpResponse>,
    ) -> Result<()> {
        let too_large = Rc::new(Cell::new(false));
        let responder = Rc::new(RefCell::new(Responder {
            cut_off: too_large.clone(),
            reply: Some(reply),
            interrupted: self.interrupted.clone(),
            ..Responder::default()
        }));
        let (parts, body) = request.into_parts();
        let url = parts.uri.to_string();
        let method = parts.method.to_string();
        let headers: Vec<Vec<String>> = parts
            .headers
            .iter()
            .map(|(k, v)| vec![k.to_string(), net::header_text(v.as_bytes())])
            .collect();
        let has_body = !body.is_end_stream()
            && !matches!(parts.method, hyper::Method::GET | hyper::Method::HEAD);

        let body = has_body.then(|| host::shared(body));
        let main = self.host.grants.main.clone();
        responder.borrow_mut().request_body = body.clone().map(|b| (b, main));

        self.deadline
            .store(now_ms() + self.timeout.as_millis() as u64, Relaxed);
        let run = {
            let host = self.host.clone();
            let responder = responder.clone();
            let too_large = too_large.clone();
            let context = &self.context;
            async_with!(context => |ctx| {
                let run = async {
                    let read = match body {
                        Some(body) => host::reader(&ctx, body, move |e| {
                            if e.contains("length limit exceeded") {
                                too_large.set(true);
                            }
                        })?,
                        None => Value::new_null(ctx.clone()),
                    };
                    let out = responder_object(&ctx, &responder)?;
                    let dispatch: Function = ctx.globals().get("__dispatch")?;
                    let promise: Promise = dispatch.call((method, url, headers, read, out))?;
                    promise.into_future::<()>().await?;
                    // Queries the app did not await still complete.
                    host.session.idle().await;
                    Ok::<_, rquickjs::Error>(())
                };
                run.await.catch(&ctx).map_err(|e| anyhow!("{e}"))
            })
        };
        let outcome = tokio::time::timeout(self.timeout, run).await;
        let expired = outcome.is_err() || now_ms() > self.deadline.load(Relaxed);
        self.deadline.store(u64::MAX, Relaxed);
        self.host.session.finish_request();
        self.host.files.finish_request();

        let result = match outcome {
            Ok(result) => result,
            Err(_) => Err(anyhow!("request exceeded {:?}", self.timeout)),
        };
        let mut responder = responder.borrow_mut();
        if result.is_err() {
            self.failed = true;
            if responder.reply.is_some() {
                let (status, message) = if too_large.get() {
                    (413, "Payload Too Large")
                } else if expired {
                    (504, "Gateway Timeout")
                } else {
                    (500, "Internal Server Error")
                };
                responder.respond(Ok(plain(status, message)));
            } else if let Some(chunks) = responder.chunks.take() {
                // Truncate rather than pretend the body is complete.
                let _ = chunks.try_send(Err("response stream aborted".into()));
            }
        }
        responder.release_request_body();
        responder.chunks = None;
        result
    }
}

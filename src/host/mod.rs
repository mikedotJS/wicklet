//! The native functions handed to the JS runtime layer, and the conversions
//! between Rust and JS values. They are passed as an argument to `__init`, never
//! exposed as globals.

pub mod db;
pub mod files;
pub mod net;
pub mod password;

use crate::{
    config::{Argon2Params, Binding},
    pool::Registry,
};
use anyhow::{anyhow, bail, Context as _, Result};
use rquickjs::{
    function::{Async, Func},
    Array, ArrayBuffer, BigInt, Ctx, Exception, FromJs, IntoJs, Object, TypedArray, Value,
};
use rusqlite::types::Value as Sql;
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    rc::Rc,
    sync::Arc,
    time::Duration,
};
use tokio::sync::{oneshot, Mutex};

const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

/// What a service is granted, shared by all of its instances.
pub struct Grants {
    pub bindings: BTreeMap<String, Binding>,
    /// Values of `env` bindings, resolved at startup.
    pub vars: BTreeMap<String, String>,
    pub dbs: HashMap<String, db::Db>,
    pub stores: HashMap<String, files::Store>,
    pub outbound: net::Outbound,
    pub registry: Arc<Registry>,
    pub main: tokio::runtime::Handle,
}

/// One engine's host state.
pub struct Host {
    pub grants: Arc<Grants>,
    pub session: db::Session,
    pub files: OpenFiles,
    /// Set when JS reports an error nothing caught; the engine is recycled.
    pub uncaught: Cell<bool>,
    timers: RefCell<HashMap<u32, oneshot::Sender<()>>>,
}

impl Host {
    pub fn new(grants: Arc<Grants>) -> Rc<Self> {
        let session = db::Session::new(grants.dbs.clone());
        Rc::new(Self {
            grants,
            session,
            files: OpenFiles::default(),
            uncaught: Cell::new(false),
            timers: RefCell::default(),
        })
    }

    fn argon(&self, binding: &str) -> Result<Argon2Params> {
        match self.grants.bindings.get(binding) {
            Some(Binding::Argon2id(params)) => Ok(*params),
            _ => bail!("binding denied: {binding}"),
        }
    }

    fn store(&self, binding: &str) -> Result<files::Store> {
        let store = self.grants.stores.get(binding);
        store.cloned().context("files binding denied")
    }

    /// Runs filesystem work off the JS thread.
    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.grants.main.spawn_blocking(work).await?
    }

    async fn file_write(&self, id: u32, bytes: Vec<u8>) -> Result<()> {
        let upload = self.files.upload(id)?;
        let mut slot = upload.writer.lock().await;
        let mut writer = slot.take().context("upload is closed")?;
        // A failed write drops the writer, which removes the partial file.
        *slot = Some(
            self.blocking(move || writer.write(&bytes).map(|()| writer))
                .await?,
        );
        Ok(())
    }

    async fn file_commit(&self, id: u32) -> Result<f64> {
        let upload = self.files.take(id)?;
        let writer = upload.writer.lock().await.take();
        let writer = writer.context("upload is closed")?;
        let size = self.blocking(move || writer.commit()).await?;
        Ok(size as f64)
    }

    async fn service(
        &self,
        binding: &str,
        method: String,
        url: String,
        headers: Vec<Vec<String>>,
        body: Option<Vec<u8>>,
    ) -> Result<NetResponse> {
        let Some(Binding::Service(target)) = self.grants.bindings.get(binding) else {
            bail!("binding denied: {binding}");
        };
        let pool = self
            .grants
            .registry
            .pool(target)
            .context("service missing")?;
        let mut request = hyper::Request::builder()
            .method(method.as_str())
            .uri(url.as_str());
        for pair in &headers {
            let [name, value] = pair.as_slice() else {
                bail!("invalid header");
            };
            request = request.header(name.as_str(), net::header_value(value)?);
        }
        // Bodies are copied between services, never shared.
        let body = body.map_or_else(net::empty, net::full);
        let response = pool.call(request.body(body)?).await;
        Ok(NetResponse::new(response, url))
    }
}

/// A file being uploaded. The ticket keeps the request open until the app has
/// committed or dropped it, awaited or not.
struct Upload {
    writer: Mutex<Option<files::Writer>>,
    _ticket: db::Ticket,
}

/// What the current request has open in `files` bindings.
#[derive(Default)]
pub struct OpenFiles {
    next: Cell<u32>,
    uploads: RefCell<HashMap<u32, Rc<Upload>>>,
    readers: RefCell<Vec<SharedBody>>,
}

impl OpenFiles {
    fn add(&self, writer: files::Writer, ticket: db::Ticket) -> u32 {
        let id = self.next.get().wrapping_add(1);
        self.next.set(id);
        let upload = Upload {
            writer: Mutex::new(Some(writer)),
            _ticket: ticket,
        };
        self.uploads.borrow_mut().insert(id, Rc::new(upload));
        id
    }

    fn upload(&self, id: u32) -> Result<Rc<Upload>> {
        let upload = self.uploads.borrow().get(&id).cloned();
        upload.context("upload is closed")
    }

    fn take(&self, id: u32) -> Result<Rc<Upload>> {
        let upload = self.uploads.borrow_mut().remove(&id);
        upload.context("upload is closed")
    }

    /// Discards unfinished uploads and closes files nobody read to the end.
    pub fn finish_request(&self) {
        self.uploads.borrow_mut().clear();
        for reader in self.readers.borrow_mut().drain(..) {
            if let Ok(mut body) = reader.try_lock() {
                *body = None;
            }
        }
    }
}

/// `[size, modified, read]`, or `null` for a missing file.
struct Opened(Option<(files::Info, SharedBody)>);

impl<'js> IntoJs<'js> for Opened {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let Some((info, body)) = self.0 else {
            return Ok(Value::new_null(ctx.clone()));
        };
        let out = Array::new(ctx.clone())?;
        out.set(0, info.size as f64)?;
        out.set(1, info.modified as f64)?;
        out.set(2, reader(ctx, body, |_| {})?)?;
        Ok(out.into_value())
    }
}

impl<'js> IntoJs<'js> for files::Listing {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let objects = Array::new(ctx.clone())?;
        for (i, (key, info)) in self.objects.into_iter().enumerate() {
            let object = Object::new(ctx.clone())?;
            object.set("key", key)?;
            object.set("size", info.size as f64)?;
            object.set("modified", info.modified as f64)?;
            objects.set(i, object)?;
        }
        let out = Object::new(ctx.clone())?;
        out.set("objects", objects)?;
        out.set("truncated", self.truncated)?;
        Ok(out.into_value())
    }
}

/// A host result; `Err` becomes a thrown JS `Error`.
pub struct Reply<T>(pub Result<T>);

impl<'js, T: IntoJs<'js>> IntoJs<'js> for Reply<T> {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        match self.0 {
            Ok(value) => value.into_js(ctx),
            Err(e) => Err(Exception::throw_message(ctx, &format!("{e:#}"))),
        }
    }
}

/// Bytes crossing into JS as a `Uint8Array`, or `null`.
pub struct Chunk(pub Option<Vec<u8>>);

impl<'js> IntoJs<'js> for Chunk {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        match self.0 {
            Some(bytes) => TypedArray::new_copy(ctx.clone(), bytes)?.into_js(ctx),
            None => Ok(Value::new_null(ctx.clone())),
        }
    }
}

/// Optional bytes received from JS (`null`, `Uint8Array` or `ArrayBuffer`).
pub struct Bytes(pub Option<Vec<u8>>);

fn buffer_bytes(value: &Value<'_>) -> Option<Vec<u8>> {
    let object = value.as_object()?;
    if let Some(array) = object.as_typed_array::<u8>() {
        return array.as_bytes().map(<[u8]>::to_vec);
    }
    ArrayBuffer::from_object(object.clone())?
        .as_bytes()
        .map(<[u8]>::to_vec)
}

impl<'js> FromJs<'js> for Bytes {
    fn from_js(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Self> {
        if value.is_null() || value.is_undefined() {
            return Ok(Self(None));
        }
        buffer_bytes(&value)
            .map(|b| Self(Some(b)))
            .ok_or_else(|| Exception::throw_type(ctx, "expected bytes"))
    }
}

fn sql_param<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Sql> {
    let reject = || Exception::throw_type(ctx, "unsupported SQLite parameter");
    if value.is_null() || value.is_undefined() {
        Ok(Sql::Null)
    } else if let Some(b) = value.as_bool() {
        Ok(Sql::Integer(b.into()))
    } else if let Some(i) = value.as_int() {
        Ok(Sql::Integer(i.into()))
    } else if let Some(f) = value.as_float() {
        Ok(if f.fract() == 0.0 && f.abs() <= MAX_SAFE_INTEGER as f64 {
            Sql::Integer(f as i64)
        } else {
            Sql::Real(f)
        })
    } else if let Some(s) = value.as_string() {
        Ok(Sql::Text(s.to_string()?))
    } else if value.type_of() == rquickjs::Type::BigInt {
        Ok(Sql::Integer(BigInt::from_js(ctx, value)?.to_i64()?))
    } else {
        buffer_bytes(&value).map(Sql::Blob).ok_or_else(reject)
    }
}

pub struct Params(Vec<Sql>);

impl<'js> FromJs<'js> for Params {
    fn from_js(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Self> {
        let array = Array::from_js(ctx, value)?;
        let mut out = Vec::with_capacity(array.len());
        for item in array.iter::<Value>() {
            out.push(sql_param(ctx, item?)?);
        }
        Ok(Self(out))
    }
}

/// `[{ sql, params, method }]` as given to `env.DB.batch`.
pub struct Batch(Vec<(String, Vec<Sql>, String)>);

impl<'js> FromJs<'js> for Batch {
    fn from_js(ctx: &Ctx<'js>, value: Value<'js>) -> rquickjs::Result<Self> {
        let array = Array::from_js(ctx, value)?;
        let mut out = Vec::with_capacity(array.len());
        for item in array.iter::<Object>() {
            let item = item?;
            let params: Option<Params> = item.get("params")?;
            let method: Option<String> = item.get("method")?;
            out.push((
                item.get("sql")?,
                params.map_or_else(Vec::new, |p| p.0),
                method.unwrap_or_else(|| "all".into()),
            ));
        }
        Ok(Self(out))
    }
}

fn sql_js<'js>(ctx: &Ctx<'js>, value: Sql) -> rquickjs::Result<Value<'js>> {
    match value {
        Sql::Null => Ok(Value::new_null(ctx.clone())),
        Sql::Integer(n) => match i32::try_from(n) {
            Ok(small) => small.into_js(ctx),
            Err(_) if n.unsigned_abs() <= MAX_SAFE_INTEGER as u64 => (n as f64).into_js(ctx),
            Err(_) => BigInt::from_i64(ctx.clone(), n)?.into_js(ctx),
        },
        Sql::Real(n) => n.into_js(ctx),
        Sql::Text(s) => s.into_js(ctx),
        Sql::Blob(b) => TypedArray::new_copy(ctx.clone(), b)?.into_js(ctx),
    }
}

fn row_js<'js>(ctx: &Ctx<'js>, row: Vec<Sql>) -> rquickjs::Result<Array<'js>> {
    let array = Array::new(ctx.clone())?;
    for (i, value) in row.into_iter().enumerate() {
        array.set(i, sql_js(ctx, value)?)?;
    }
    Ok(array)
}

impl<'js> IntoJs<'js> for db::Rows {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let result = Object::new(ctx.clone())?;
        let mut rows = self.rows.into_iter();
        // Drizzle's sqlite-proxy expects `get` to yield the row itself.
        if self.method == db::Method::Get {
            match rows.next() {
                Some(row) => result.set("rows", row_js(ctx, row)?)?,
                None => result.set("rows", Value::new_undefined(ctx.clone()))?,
            }
        } else {
            let all = Array::new(ctx.clone())?;
            for (i, row) in rows.enumerate() {
                all.set(i, row_js(ctx, row)?)?;
            }
            result.set("rows", all)?;
        }
        Ok(result.into_value())
    }
}

/// A response from outbound fetch or a service binding:
/// `[status, headers, url, read]`.
pub struct NetResponse {
    response: hyper::Response<net::BoxBody>,
    url: String,
}

impl NetResponse {
    fn new(response: hyper::Response<net::BoxBody>, url: String) -> Self {
        Self { response, url }
    }
}

/// A body being read from JS. The host empties it once the response is
/// complete, because an unread request body stalls its connection.
pub type SharedBody = Rc<Mutex<Option<net::BoxBody>>>;

pub fn shared(body: net::BoxBody) -> SharedBody {
    Rc::new(Mutex::new(Some(body)))
}

/// `read()` resolving to the next chunk, `null` at the end.
pub fn reader<'js>(
    ctx: &Ctx<'js>,
    body: SharedBody,
    on_error: impl Fn(&str) + 'static,
) -> rquickjs::Result<Value<'js>> {
    let on_error = Rc::new(on_error);
    Func::from(Async(move || {
        let body = body.clone();
        let on_error = on_error.clone();
        async move {
            let mut body = body.lock().await;
            let chunk = match body.as_mut() {
                Some(body) => net::next_chunk(body).await,
                None => Err(anyhow!("body is no longer available")),
            };
            if let Err(e) = &chunk {
                on_error(&e.to_string());
            }
            Reply(chunk.map(|c| Chunk(c.map(Vec::from))))
        }
    }))
    .into_js(ctx)
}

impl<'js> IntoJs<'js> for NetResponse {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let (parts, body) = self.response.into_parts();
        let headers: Vec<Vec<String>> = parts
            .headers
            .iter()
            .map(|(k, v)| vec![k.to_string(), net::header_text(v.as_bytes())])
            .collect();
        let out = Array::new(ctx.clone())?;
        out.set(0, parts.status.as_u16())?;
        out.set(1, headers)?;
        out.set(2, self.url)?;
        out.set(3, reader(ctx, shared(body), |_| {})?)?;
        Ok(out.into_value())
    }
}

struct Parts(Vec<net::Part>);

impl<'js> IntoJs<'js> for Parts {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let out = Array::new(ctx.clone())?;
        for (i, (name, file, mime, bytes)) in self.0.into_iter().enumerate() {
            let part = Array::new(ctx.clone())?;
            part.set(0, name)?;
            part.set(1, file)?;
            part.set(2, mime)?;
            part.set(3, TypedArray::new_copy(ctx.clone(), bytes)?)?;
            out.set(i, part)?;
        }
        Ok(out.into_value())
    }
}

struct List(Vec<db::Rows>);

impl<'js> IntoJs<'js> for List {
    fn into_js(self, ctx: &Ctx<'js>) -> rquickjs::Result<Value<'js>> {
        let out = Array::new(ctx.clone())?;
        for (i, rows) in self.0.into_iter().enumerate() {
            out.set(i, rows)?;
        }
        Ok(out.into_value())
    }
}

fn statements(batch: Vec<(String, Vec<Sql>, String)>) -> Result<Vec<db::Statement>> {
    batch
        .into_iter()
        .map(|(sql, params, method)| {
            Ok(db::Statement {
                sql,
                params,
                method: db::Method::parse(&method)?,
            })
        })
        .collect()
}

/// Builds the object `__init` receives.
pub fn object<'js>(ctx: &Ctx<'js>, host: &Rc<Host>) -> rquickjs::Result<Object<'js>> {
    let object = Object::new(ctx.clone())?;

    let h = host.clone();
    object.set(
        "timer",
        Func::from(Async(move |id: u32, ms: f64| {
            let (cancel, cancelled) = oneshot::channel();
            h.timers.borrow_mut().insert(id, cancel);
            let h = h.clone();
            async move {
                let delay = Duration::from_millis(ms.clamp(0.0, i32::MAX as f64) as u64);
                tokio::select! {
                    () = tokio::time::sleep(delay) => {
                        h.timers.borrow_mut().remove(&id);
                        true
                    }
                    _ = cancelled => false,
                }
            }
        })),
    )?;

    let h = host.clone();
    object.set(
        "cancelTimer",
        Func::from(move |id: u32| {
            if let Some(cancel) = h.timers.borrow_mut().remove(&id) {
                let _ = cancel.send(());
            }
        }),
    )?;

    let h = host.clone();
    object.set(
        "uncaught",
        Func::from(move |message: String| {
            eprintln!("uncaught error: {message}");
            h.uncaught.set(true);
        }),
    )?;

    object.set("log", Func::from(|message: String| eprintln!("{message}")))?;

    let h = host.clone();
    object.set(
        "fetch",
        Func::from(Async(
            move |method: String,
                  url: String,
                  headers: Vec<Vec<String>>,
                  body: Bytes,
                  redirect: String| {
                let outbound = h.grants.outbound.clone();
                let main = h.grants.main.clone();
                async move {
                    let task = main.spawn(async move {
                        outbound
                            .send(&method, &url, &headers, body.0, &redirect)
                            .await
                    });
                    Reply(match task.await {
                        Ok(result) => result.map(|(r, url)| NetResponse::new(r, url)),
                        Err(e) => Err(anyhow!("fetch task failed: {e}")),
                    })
                }
            },
        )),
    )?;

    let h = host.clone();
    object.set(
        "service",
        Func::from(Async(
            move |binding: String,
                  method: String,
                  url: String,
                  headers: Vec<Vec<String>>,
                  body: Bytes| {
                let h = h.clone();
                async move { Reply(h.service(&binding, method, url, headers, body.0).await) }
            },
        )),
    )?;

    let h = host.clone();
    object.set(
        "query",
        Func::from(Async(
            move |binding: String, sql: String, params: Params, method: String| {
                let h = h.clone();
                let ticket = h.session.ticket();
                async move {
                    let _ticket = ticket;
                    let run = async {
                        let batch = statements(vec![(sql, params.0, method)])?;
                        let mut rows = h
                            .session
                            .execute(&h.grants.main, &binding, batch, false)
                            .await?;
                        rows.pop().context("no result")
                    };
                    Reply(run.await)
                }
            },
        )),
    )?;

    let h = host.clone();
    object.set(
        "batch",
        Func::from(Async(move |binding: String, batch: Batch| {
            let h = h.clone();
            let ticket = h.session.ticket();
            async move {
                let _ticket = ticket;
                let run = async {
                    let batch = statements(batch.0)?;
                    h.session
                        .execute(&h.grants.main, &binding, batch, true)
                        .await
                        .map(List)
                };
                Reply(run.await)
            }
        })),
    )?;

    let h = host.clone();
    object.set(
        "hash",
        Func::from(Async(move |binding: String, secret: String| {
            let h = h.clone();
            async move {
                let run = async {
                    let params = h.argon(&binding)?;
                    password::hash(&h.grants.main, secret, params).await
                };
                Reply(run.await)
            }
        })),
    )?;

    let h = host.clone();
    object.set(
        "verify",
        Func::from(Async(
            move |binding: String, secret: String, phc: String| {
                let h = h.clone();
                async move {
                    let run = async {
                        let params = h.argon(&binding)?;
                        password::verify(&h.grants.main, secret, phc, params).await
                    };
                    Reply(run.await)
                }
            },
        )),
    )?;

    let h = host.clone();
    object.set(
        "fileGet",
        Func::from(Async(move |binding: String, key: String| {
            let h = h.clone();
            let ticket = h.session.ticket();
            async move {
                let _ticket = ticket;
                let run = async {
                    let store = h.store(&binding)?;
                    let found = h.blocking(move || store.get(&key)).await?;
                    Ok(Opened(found.map(|(info, body)| {
                        let body = shared(body);
                        h.files.readers.borrow_mut().push(body.clone());
                        (info, body)
                    })))
                };
                Reply(run.await)
            }
        })),
    )?;

    let h = host.clone();
    object.set(
        "fileCreate",
        Func::from(Async(move |binding: String, key: String| {
            let h = h.clone();
            let ticket = h.session.ticket();
            async move {
                let run = async {
                    let store = h.store(&binding)?;
                    let writer = h.blocking(move || store.create(&key)).await?;
                    Ok(h.files.add(writer, ticket))
                };
                Reply(run.await)
            }
        })),
    )?;

    let h = host.clone();
    object.set(
        "fileWrite",
        Func::from(Async(move |id: u32, bytes: Bytes| {
            let h = h.clone();
            async move { Reply(h.file_write(id, bytes.0.unwrap_or_default()).await) }
        })),
    )?;

    let h = host.clone();
    object.set(
        "fileCommit",
        Func::from(Async(move |id: u32| {
            let h = h.clone();
            async move { Reply(h.file_commit(id).await) }
        })),
    )?;

    let h = host.clone();
    object.set(
        "fileAbort",
        Func::from(move |id: u32| drop(h.files.take(id))),
    )?;

    let h = host.clone();
    object.set(
        "fileDelete",
        Func::from(Async(move |binding: String, key: String| {
            let h = h.clone();
            let ticket = h.session.ticket();
            async move {
                let _ticket = ticket;
                let run = async {
                    let store = h.store(&binding)?;
                    h.blocking(move || store.delete(&key)).await
                };
                Reply(run.await)
            }
        })),
    )?;

    let h = host.clone();
    object.set(
        "fileList",
        Func::from(Async(move |binding: String, prefix: String| {
            let h = h.clone();
            let ticket = h.session.ticket();
            async move {
                let _ticket = ticket;
                let run = async {
                    let store = h.store(&binding)?;
                    h.blocking(move || store.list(&prefix)).await
                };
                Reply(run.await)
            }
        })),
    )?;

    object.set(
        "multipart",
        Func::from(Async(|content_type: String, body: Bytes| async move {
            Reply(
                net::parse_multipart(&content_type, body.0.unwrap_or_default())
                    .await
                    .map(Parts),
            )
        })),
    )?;

    Ok(object)
}

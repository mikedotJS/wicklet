//! SQLite binding: one connection per service binding, shared by its instances.
//!
//! A request that leaves a transaction open (Drizzle's `db.transaction`, or a
//! hand-written `BEGIN`) keeps the connection locked until it commits, rolls
//! back or ends, so other instances can never join or observe it.

use anyhow::{bail, Context as _, Result};
use rusqlite::{
    limits::Limit,
    types::{Value, ValueRef},
    Connection,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::Path,
    rc::Rc,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, OwnedMutexGuard};

pub type Db = Arc<Mutex<Connection>>;

/// A locked connection. Releasing it, however it happens (request end, engine
/// discarded, abandoned task), rolls back whatever is still open.
struct Locked(OwnedMutexGuard<Connection>);

impl Drop for Locked {
    fn drop(&mut self) {
        if !self.0.is_autocommit() {
            eprintln!("rolling back a transaction left open by a request");
            let _ = self.0.execute_batch("ROLLBACK");
        }
    }
}

/// Upper bound on rows' payload returned by one statement.
const MAX_RESULT_BYTES: usize = 32 * 1024 * 1024;
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn open(path: &Path) -> Result<Db> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "foreign_keys", true)?;
    // ATTACH and VACUUM INTO would reach files outside the granted database.
    conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_RESULT_BYTES as i32)?;
    Ok(Arc::new(Mutex::new(conn)))
}

#[derive(Clone, Copy, PartialEq)]
pub enum Method {
    All,
    Get,
    Run,
    Values,
}

impl Method {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "all" => Self::All,
            "get" => Self::Get,
            "run" => Self::Run,
            "values" => Self::Values,
            other => bail!("unknown query method `{other}`"),
        })
    }
}

pub struct Statement {
    pub sql: String,
    pub params: Vec<Value>,
    pub method: Method,
}

pub struct Rows {
    pub method: Method,
    pub rows: Vec<Vec<Value>>,
}

fn run(conn: &Connection, statement: &Statement) -> Result<Rows> {
    let mut prepared = conn.prepare(&statement.sql)?;
    let columns = prepared.column_count();
    let params = rusqlite::params_from_iter(statement.params.iter());
    let mut rows = Vec::new();
    if columns == 0 {
        prepared.execute(params)?;
    } else {
        let mut cursor = prepared.query(params)?;
        let mut bytes = 0usize;
        while let Some(row) = cursor.next()? {
            let mut out = Vec::with_capacity(columns);
            for i in 0..columns {
                let value = match row.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => Value::Integer(n),
                    ValueRef::Real(n) => Value::Real(n),
                    ValueRef::Text(t) => Value::Text(std::str::from_utf8(t)?.to_owned()),
                    ValueRef::Blob(b) => Value::Blob(b.to_vec()),
                };
                bytes += match &value {
                    Value::Text(t) => t.len(),
                    Value::Blob(b) => b.len(),
                    _ => 8,
                };
                out.push(value);
            }
            if bytes > MAX_RESULT_BYTES {
                bail!("query result too large");
            }
            rows.push(out);
            if statement.method == Method::Get {
                break;
            }
        }
    }
    Ok(Rows {
        method: statement.method,
        rows,
    })
}

type Slot = Rc<Mutex<Option<Locked>>>;

/// Counts a query from the moment JS issues it until it settles.
pub struct Ticket(Rc<Cell<usize>>);

impl Drop for Ticket {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

/// Returns to the caller once. Unlike `tokio::task::yield_now` it does not wait
/// for a turn of the I/O driver, which costs a third of the throughput.
async fn yield_to_jobs() {
    let mut yielded = false;
    std::future::poll_fn(|context| {
        if std::mem::replace(&mut yielded, true) {
            return Poll::Ready(());
        }
        context.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// One engine's view of its databases.
#[derive(Default)]
pub struct Session {
    dbs: HashMap<String, Db>,
    held: RefCell<HashMap<String, Slot>>,
    pending: Rc<Cell<usize>>,
    /// Whether the current request issued any query.
    issued: Cell<bool>,
}

impl Session {
    pub fn new(dbs: HashMap<String, Db>) -> Self {
        Self {
            dbs,
            ..Self::default()
        }
    }

    fn slot(&self, binding: &str) -> Slot {
        self.held
            .borrow_mut()
            .entry(binding.to_owned())
            .or_default()
            .clone()
    }

    /// Runs `statements` off the JS thread; as a single transaction when
    /// `atomic`.
    pub async fn execute(
        &self,
        main: &tokio::runtime::Handle,
        binding: &str,
        statements: Vec<Statement>,
        atomic: bool,
    ) -> Result<Vec<Rows>> {
        let db = self.dbs.get(binding).context("database denied")?.clone();
        let slot = self.slot(binding);
        // Serialises concurrent queries made by one request.
        let mut held = slot.lock().await;
        let guard = match held.take() {
            Some(guard) => guard,
            None => Locked(db.lock_owned().await),
        };
        let task = main.spawn_blocking(move || {
            let mut locked = guard;
            let guard = &mut locked.0;
            let deadline = Instant::now() + STATEMENT_TIMEOUT;
            guard.progress_handler(1000, Some(move || Instant::now() > deadline));
            let result = (|| {
                if !atomic {
                    return statements.iter().map(|s| run(guard, s)).collect();
                }
                if !guard.is_autocommit() {
                    bail!("batch cannot run inside an open transaction");
                }
                let tx = guard.transaction()?;
                let rows = statements
                    .iter()
                    .map(|s| run(&tx, s))
                    .collect::<Result<Vec<_>>>()?;
                tx.commit()?;
                Ok(rows)
            })();
            guard.progress_handler(0, None::<fn() -> bool>);
            // Released here unless a transaction is open: nothing may depend on
            // this engine being polled again to free the database.
            let open = !guard.is_autocommit();
            (open.then_some(locked), result)
        });
        let (open, result) = task.await?;
        *held = open;
        result
    }

    pub fn ticket(&self) -> Ticket {
        self.issued.set(true);
        self.pending.set(self.pending.get() + 1);
        Ticket(self.pending.clone())
    }

    /// Resolves once every query is done, awaited by the app or not, including
    /// those chained on them. Must be polled while the JS context is driven.
    pub async fn idle(&self) {
        // Free for the requests that never touch a database.
        if !self.issued.replace(false) {
            return;
        }
        loop {
            // Lets continuations of the last query run and issue the next.
            yield_to_jobs().await;
            if self.pending.get() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Rolls back whatever the request left open.
    pub fn finish_request(&self) {
        for slot in self.held.borrow().values() {
            // A query still in flight keeps the slot; the engine is then
            // discarded by the caller, which drops the connection.
            if let Ok(mut held) = slot.try_lock() {
                *held = None;
            }
        }
    }
}

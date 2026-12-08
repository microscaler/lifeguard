//! [`BatchWriter`]: coroutines push rows; one flusher writes them in batches.
//!
//! Ingest-style code that loops `record.insert(&exec)` pays one round trip per row. A
//! `BatchWriter` buffers rows and writes them with [`super::insert_many`] /
//! [`super::upsert_many`] when [`BatchWriterConfig::max_rows`] rows are buffered or
//! [`BatchWriterConfig::max_delay`] has passed since the oldest buffered row, whichever is first.
//!
//! # Semantics
//!
//! * **Backpressure.** At most [`BatchWriterConfig::capacity`] rows wait to be written. `push`
//!   parks the caller (coroutine or thread) until there is room, so a slow database slows its
//!   producers instead of growing memory.
//! * **Ordering.** One flusher writes batches strictly in push order, so for any key a later
//!   push is never overwritten by an earlier one. Within one batch, [`WriteMode::Upsert`] keeps
//!   only the **last** row per key (PostgreSQL rejects a statement that updates the same row
//!   twice), which is the same last-write-wins result.
//! * **Delivery.** A failed write is retried only when that cannot write a row twice, decided
//!   from the typed failure ([`super::FailureKind`]):
//!   - **always retried** (up to [`BatchWriterConfig::retries`] times, with backoff): the
//!     connection failed before the statement was sent, a serialization failure (`40001`) or
//!     deadlock (`40P01`), or a pool acquire timeout;
//!   - **after send** (connection lost, reply timeout): never for [`WriteMode::Insert`]. A
//!     [`WriteMode::Upsert`] is retried only when replaying it converges to the same rows: `DO
//!     NOTHING`, or every update assignment a plain `col = EXCLUDED.col`
//!     (`OnConflict::update_columns`). An assignment with an expression (`n = t.n + EXCLUDED.n`)
//!     is not retried;
//!   - **data errors** (`22xxx`, `23xxx`) are never retried: they go through the
//!     [`super::BatchFailure`] policy (Strict: the batch goes to the error handler; Bisect: only
//!     the bad rows do);
//!   - anything else is not retried.
//!
//!   A retry resumes at the failing part: chunks before it were committed and are not written
//!   again. Rows that are not retried go to the error handler (dead letter) with the
//!   [`BatchError`], whose `kind` tells the caller what happened (a [`super::FailureKind::ConnectionLost`]
//!   insert may or may not have been applied); the writer carries on.
//! * **Shutdown.** [`BatchWriter::flush`] writes everything buffered and returns.
//!   [`BatchWriter::close`] flushes and stops the flusher. Dropping an open writer closes it
//!   (best effort, bounded wait); prefer an explicit `close` so errors are seen.

use super::{insert_many, upsert_many, BatchError, BatchOptions, FailureKind};
use crate::active_model::{ActiveModelBehavior, ActiveModelTrait};
use crate::executor::LifeExecutor;
use crate::query::traits::{FromRow, LifeEntityName, LifeModelTrait};
use may::sync::mpsc;
use may::sync::Semphore;
use sea_query::{Alias, Iden, OnConflict, PostgresQueryBuilder, Query};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How a [`BatchWriter`] writes its rows.
#[derive(Clone)]
pub enum WriteMode<C> {
    /// Plain multi-row `INSERT`.
    Insert,
    /// `INSERT .. ON CONFLICT ..`, de-duplicated per batch on `key` (last row wins).
    Upsert {
        /// The conflict clause, e.g. `OnConflict::columns([..]).update_columns([..])`.
        on_conflict: OnConflict,
        /// Columns identifying a row (normally the conflict target).
        key: Vec<C>,
    },
}

/// Tuning for a [`BatchWriter`].
#[derive(Debug, Clone)]
pub struct BatchWriterConfig {
    /// Write when this many rows are buffered.
    pub max_rows: usize,
    /// Write when the oldest buffered row has waited this long.
    pub max_delay: Duration,
    /// Rows that may wait to be written before `push` blocks.
    pub capacity: usize,
    /// Retries of a failed batch before it goes to the error handler (only for failures that are
    /// safe to retry; see the [module docs](self)).
    pub retries: u32,
    /// Delay before the first retry; doubles per retry.
    pub retry_backoff: Duration,
    /// Chunking and failure policy for each write. The default is strict (the entity's
    /// `#[batch_failure]`, if any, applies); with [`super::BatchFailure::Bisect`] a row the
    /// database rejects goes to the error handler alone and the rest of its batch is written.
    pub options: BatchOptions,
}

impl Default for BatchWriterConfig {
    fn default() -> Self {
        Self {
            max_rows: 500,
            max_delay: Duration::from_millis(50),
            capacity: 10_000,
            retries: 3,
            retry_backoff: Duration::from_millis(100),
            options: BatchOptions::default(),
        }
    }
}

/// Counters of a [`BatchWriter`] (all monotonic).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BatchWriterStats {
    /// Rows accepted by `push`.
    pub pushed: u64,
    /// Rows written (statements reported them affected; `DO NOTHING` skips are not counted).
    pub written: u64,
    /// Rows dropped as duplicates of a later row with the same key in the same batch.
    pub superseded: u64,
    /// Batches written.
    pub batches: u64,
    /// Retries of failed batches.
    pub retries: u64,
    /// Rows handed to the error handler after the last retry failed.
    pub failed: u64,
}

#[derive(Default)]
struct Counters {
    pushed: AtomicU64,
    written: AtomicU64,
    superseded: AtomicU64,
    batches: AtomicU64,
    retries: AtomicU64,
    failed: AtomicU64,
}

enum Msg<R> {
    Row(R),
    Flush(mpsc::Sender<()>),
}

type ErrorHandler<R> = Arc<dyn Fn(&BatchError, Vec<R>) + Send + Sync>;

/// A buffered, batching writer for one entity. See the [module docs](self).
pub struct BatchWriter<R: Send + 'static> {
    tx: Option<mpsc::Sender<Msg<R>>>,
    room: Arc<Semphore>,
    counters: Arc<Counters>,
    closed: Arc<AtomicBool>,
    flusher: Option<may::coroutine::JoinHandle<()>>,
}

impl<R> BatchWriter<R>
where
    R: ActiveModelTrait + ActiveModelBehavior + Send + 'static,
    R::Entity: LifeEntityName + Default + Iden + Clone + 'static,
    <R::Entity as LifeModelTrait>::Column: Copy + Iden + Send + Sync + 'static,
    <R::Entity as LifeModelTrait>::Model: FromRow,
{
    /// Start a writer and its flusher. `on_error` receives batches that still failed after the
    /// last retry (log them, or keep them for replay).
    pub fn new<X>(
        executor: X,
        mode: WriteMode<<R::Entity as LifeModelTrait>::Column>,
        config: BatchWriterConfig,
        on_error: impl Fn(&BatchError, Vec<R>) + Send + Sync + 'static,
    ) -> Self
    where
        X: LifeExecutor + Send + Sync + 'static,
    {
        let (tx, rx) = mpsc::channel::<Msg<R>>();
        let room = Arc::new(Semphore::new(config.capacity.max(1)));
        let counters = Arc::new(Counters::default());
        let closed = Arc::new(AtomicBool::new(false));
        let flusher = {
            let room = Arc::clone(&room);
            let counters = Arc::clone(&counters);
            let on_error: ErrorHandler<R> = Arc::new(on_error);
            may::go!(
                may::coroutine::Builder::new()
                    .name("lifeguard-batch-writer".to_owned())
                    .stack_size(crate::pool::pooled::job_stack_size().max(64 * 1024)), // words: 512 KiB
                move || run_flusher(&executor, &mode, &config, &rx, &room, &counters, &on_error)
            )
        };
        Self {
            tx: Some(tx),
            room,
            counters,
            closed,
            // Spawning only fails for a name with a NUL byte; the name is a constant.
            flusher: flusher.ok(),
        }
    }
}

impl<R: Send + 'static> BatchWriter<R> {
    /// Queue one row. Parks while [`BatchWriterConfig::capacity`] rows are already waiting.
    ///
    /// # Errors
    ///
    /// Returns the row back when the writer is closed.
    pub fn push(&self, row: R) -> Result<(), R> {
        if self.closed.load(Ordering::Acquire) {
            return Err(row);
        }
        self.room.wait();
        let Some(tx) = &self.tx else {
            self.room.post();
            return Err(row);
        };
        match tx.send(Msg::Row(row)) {
            Ok(()) => {
                self.counters.pushed.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
            Err(std::sync::mpsc::SendError(Msg::Row(row))) => {
                self.room.post();
                Err(row)
            }
            Err(std::sync::mpsc::SendError(Msg::Flush(_))) => unreachable_flush(),
        }
    }

    /// Write everything pushed so far; returns once it has been written (or handed to the error
    /// handler).
    pub fn flush(&self) {
        let Some(tx) = &self.tx else {
            return;
        };
        let (done_tx, done_rx) = mpsc::channel();
        if tx.send(Msg::Flush(done_tx)).is_ok() {
            let _ = done_rx.recv();
        }
    }

    /// Flush and stop the flusher.
    pub fn close(mut self) -> BatchWriterStats {
        self.shutdown(None);
        self.stats()
    }

    /// Current counters.
    #[must_use]
    pub fn stats(&self) -> BatchWriterStats {
        let c = &self.counters;
        BatchWriterStats {
            pushed: c.pushed.load(Ordering::Relaxed),
            written: c.written.load(Ordering::Relaxed),
            superseded: c.superseded.load(Ordering::Relaxed),
            batches: c.batches.load(Ordering::Relaxed),
            retries: c.retries.load(Ordering::Relaxed),
            failed: c.failed.load(Ordering::Relaxed),
        }
    }

    fn shutdown(&mut self, wait: Option<Duration>) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // Dropping the sender ends the flusher's receive loop after it drains what is queued.
        self.tx = None;
        if let Some(h) = self.flusher.take() {
            match wait {
                None => {
                    let _ = h.join();
                }
                Some(limit) => {
                    let deadline = Instant::now() + limit;
                    // `is_done` is deprecated for `is_finished` since may 0.3.53; kept so this crate still builds on an
                    // earlier may (sesame-idam pins a fork rev from before it). Switch once every consumer is on 0.3.53.
                    #[allow(deprecated)]
                    let done = || h.is_done();
                    while !done() && Instant::now() < deadline {
                        may::coroutine::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
    }
}

impl<R: Send + 'static> Drop for BatchWriter<R> {
    fn drop(&mut self) {
        self.shutdown(Some(Duration::from_secs(30)));
    }
}

#[cold]
fn unreachable_flush() -> ! {
    #[allow(clippy::panic)]
    {
        panic!("push only sends rows")
    }
}

#[allow(clippy::needless_pass_by_value)]
fn run_flusher<R, X>(
    executor: &X,
    mode: &WriteMode<<R::Entity as LifeModelTrait>::Column>,
    config: &BatchWriterConfig,
    rx: &mpsc::Receiver<Msg<R>>,
    room: &Semphore,
    counters: &Counters,
    on_error: &ErrorHandler<R>,
) where
    R: ActiveModelTrait + ActiveModelBehavior + Send + 'static,
    R::Entity: LifeEntityName + Default + Iden + Clone + 'static,
    <R::Entity as LifeModelTrait>::Column: Copy + Iden + 'static,
    <R::Entity as LifeModelTrait>::Model: FromRow,
    X: LifeExecutor,
{
    let max_rows = config.max_rows.max(1);
    let mut buf: Vec<R> = Vec::with_capacity(max_rows);
    let mut waiters: Vec<mpsc::Sender<()>> = Vec::new();
    let mut oldest: Option<Instant> = None;
    loop {
        let msg = match oldest {
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
            Some(t) => {
                let left = config.max_delay.saturating_sub(t.elapsed());
                match rx.recv_timeout(left) {
                    Ok(m) => Some(m),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        };
        let mut force = msg.is_none();
        match msg {
            Some(Msg::Row(r)) => {
                if buf.is_empty() {
                    oldest = Some(Instant::now());
                }
                buf.push(r);
            }
            Some(Msg::Flush(done)) => {
                waiters.push(done);
                force = true;
            }
            None => {}
        }
        if force || buf.len() >= max_rows {
            write_batch(
                executor,
                mode,
                config,
                std::mem::take(&mut buf),
                room,
                counters,
                on_error,
            );
            oldest = None;
            for w in waiters.drain(..) {
                let _ = w.send(());
            }
        }
    }
    // Sender dropped: write what is left.
    write_batch(executor, mode, config, buf, room, counters, on_error);
    for w in waiters {
        let _ = w.send(());
    }
}

fn write_batch<R, X>(
    executor: &X,
    mode: &WriteMode<<R::Entity as LifeModelTrait>::Column>,
    config: &BatchWriterConfig,
    rows: Vec<R>,
    room: &Semphore,
    counters: &Counters,
    on_error: &ErrorHandler<R>,
) where
    R: ActiveModelTrait + ActiveModelBehavior + Send + 'static,
    R::Entity: LifeEntityName + Default + Iden + Clone + 'static,
    <R::Entity as LifeModelTrait>::Column: Copy + Iden + 'static,
    <R::Entity as LifeModelTrait>::Model: FromRow,
    X: LifeExecutor,
{
    if rows.is_empty() {
        return;
    }
    let n_in = rows.len();
    let rows = match mode {
        WriteMode::Insert => rows,
        WriteMode::Upsert { key, .. } => last_per_key(rows, key),
    };
    counters
        .superseded
        .fetch_add((n_in - rows.len()) as u64, Ordering::Relaxed);
    let mut opts = config.options.clone();
    opts.returning = false;
    let mut attempt = 0u32;
    let exec: &dyn LifeExecutor = executor;
    let replay_safe = match mode {
        WriteMode::Insert => false,
        WriteMode::Upsert { on_conflict, .. } => upsert_replay_safe(on_conflict),
    };
    let mut rows = rows;
    loop {
        let res = match mode {
            WriteMode::Insert => insert_many(exec, &rows, &opts),
            WriteMode::Upsert { on_conflict, .. } => {
                upsert_many(exec, &rows, on_conflict.clone(), &opts)
            }
        };
        match res {
            Ok(out) => {
                counters
                    .written
                    .fetch_add(out.rows_affected, Ordering::Relaxed);
                counters.batches.fetch_add(1, Ordering::Relaxed);
                if !out.failed.is_empty() {
                    // Rows bisection isolated: hand each to the error handler on its own.
                    counters
                        .failed
                        .fetch_add(out.failed.len() as u64, Ordering::Relaxed);
                    let mut slots: Vec<Option<R>> = rows.into_iter().map(Some).collect();
                    for f in out.failed {
                        log::warn!(
                            "lifeguard batch writer: row {} rejected ({}): {}",
                            f.index,
                            f.sqlstate.as_deref().unwrap_or("-"),
                            f.error
                        );
                        if let Some(row) = slots.get_mut(f.index).and_then(Option::take) {
                            let e = BatchError {
                                chunk: 0,
                                rows: f.index..f.index + 1,
                                rows_written_before: out.rows_affected,
                                source: f.error,
                                // Bisect isolated it: the database rejected this row.
                                kind: FailureKind::Data,
                            };
                            on_error(&e, vec![row]);
                        }
                    }
                }
                break;
            }
            Err(e) => {
                // Parts before the failing one were committed: never write them again, and do not
                // hand them to the error handler either.
                let start = e.rows.start.min(rows.len());
                let rows_left = rows.split_off(start);
                counters
                    .written
                    .fetch_add(e.rows_written_before, Ordering::Relaxed);
                if attempt < config.retries && retry_allowed(e.kind, replay_safe) {
                    attempt += 1;
                    counters.retries.fetch_add(1, Ordering::Relaxed);
                    log::warn!(
                        "lifeguard batch writer: retry {attempt} ({:?}) after: {e}",
                        e.kind
                    );
                    rows = rows_left;
                    may::coroutine::sleep(config.retry_backoff * 2u32.saturating_pow(attempt - 1));
                    continue;
                }
                counters
                    .failed
                    .fetch_add(rows_left.len() as u64, Ordering::Relaxed);
                log::error!(
                    "lifeguard batch writer: handing {} rows to the error handler ({:?}, after {attempt} retries): {e}",
                    rows_left.len(),
                    e.kind
                );
                on_error(&e, rows_left);
                break;
            }
        }
    }
    for _ in 0..n_in {
        room.post();
    }
}

/// Whether a failure of `kind` may be retried by the writer. Data errors never are: they belong
/// to the [`super::BatchFailure`] policy.
const fn retry_allowed(kind: FailureKind, replay_safe: bool) -> bool {
    match kind {
        FailureKind::NotSent | FailureKind::Transient => true,
        FailureKind::ConnectionLost | FailureKind::ReplyTimeout => replay_safe,
        _ => false,
    }
}

/// `true` when replaying an upsert with this conflict clause converges to the same rows: `DO
/// NOTHING`, or `DO UPDATE` whose every assignment is a plain `col = EXCLUDED.col`. Decided from
/// the clause SeaQuery renders, conservatively: anything that is not exactly that shape
/// (expressions, sub-queries) is not replay-safe.
pub(crate) fn upsert_replay_safe(on_conflict: &OnConflict) -> bool {
    let sql = Query::insert()
        .into_table(Alias::new("t"))
        .columns([Alias::new("c")])
        .values_panic([1.into()])
        .on_conflict(on_conflict.clone())
        .to_string(PostgresQueryBuilder);
    let Some(i) = sql.find(" ON CONFLICT ") else {
        return false;
    };
    let clause = &sql[i..];
    if clause.contains(" DO NOTHING") {
        return true;
    }
    let Some(j) = clause.find(" DO UPDATE SET ") else {
        return false;
    };
    let set = &clause[j + " DO UPDATE SET ".len()..];
    // A conditional plain update is still idempotent; the condition itself is not inspected.
    let set = set.split(" WHERE ").next().unwrap_or(set);
    set.split(", ").all(|a| {
        let Some((lhs, rhs)) = a.split_once(" = ") else {
            return false;
        };
        let col = lhs.trim();
        col.len() > 2
            && col.starts_with('"')
            && col.ends_with('"')
            && !col[1..col.len() - 1].contains('"')
            && rhs.trim() == format!("\"excluded\".{col}")
    })
}

/// Keep the last row per key, in the order each key was last seen.
fn last_per_key<R>(rows: Vec<R>, key: &[<R::Entity as LifeModelTrait>::Column]) -> Vec<R>
where
    R: ActiveModelTrait,
    <R::Entity as LifeModelTrait>::Column: Copy,
{
    if key.is_empty() {
        return rows;
    }
    let mut last: HashMap<String, usize> = HashMap::with_capacity(rows.len());
    for (i, r) in rows.iter().enumerate() {
        let k: Vec<_> = key.iter().map(|c| r.get(*c)).collect();
        last.insert(format!("{k:?}"), i);
    }
    let mut keep: Vec<usize> = last.into_values().collect();
    keep.sort_unstable();
    let mut rows: Vec<Option<R>> = rows.into_iter().map(Some).collect();
    keep.into_iter().filter_map(|i| rows[i].take()).collect()
}

#[cfg(test)]
mod replay_tests {
    use super::upsert_replay_safe;
    use sea_query::{Alias, Expr, OnConflict};

    #[test]
    fn plain_update_columns_and_do_nothing_are_replay_safe() {
        let oc = OnConflict::column(Alias::new("id"))
            .update_columns([Alias::new("qty"), Alias::new("note")])
            .to_owned();
        assert!(upsert_replay_safe(&oc));
        let oc = OnConflict::column(Alias::new("id")).do_nothing().to_owned();
        assert!(upsert_replay_safe(&oc));
    }

    #[test]
    fn expressions_are_not_replay_safe() {
        let oc = OnConflict::column(Alias::new("id"))
            .value(Alias::new("qty"), Expr::cust("t.qty + EXCLUDED.qty"))
            .to_owned();
        assert!(!upsert_replay_safe(&oc));
        let oc = OnConflict::column(Alias::new("id"))
            .update_column(Alias::new("note"))
            .value(Alias::new("qty"), Expr::val(1))
            .to_owned();
        assert!(!upsert_replay_safe(&oc));
    }
}

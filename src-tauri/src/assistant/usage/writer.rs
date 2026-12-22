use super::{DbPool, Observation};
use futures::{
    future::{join_all, BoxFuture, Shared},
    FutureExt,
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::{AbortHandle, JoinHandle},
    time::{timeout, timeout_at, Instant},
};

struct Writer {
    sender: Option<mpsc::Sender<Observation>>,
    task: Shared<BoxFuture<'static, bool>>,
    abort: AbortHandle,
}
impl Writer {
    fn new(sender: mpsc::Sender<Observation>, task: JoinHandle<()>) -> Self {
        Self {
            sender: Some(sender),
            abort: task.abort_handle(),
            task: task.map(|result| result.is_ok()).boxed().shared(),
        }
    }
}
#[derive(Default)]
struct Writers {
    active: HashMap<PathBuf, Writer>,
    closing: HashSet<PathBuf>,
    shutdown: Option<Instant>,
    exiting: bool,
}
static WRITERS: LazyLock<Mutex<Writers>> = LazyLock::new(Default::default);
static LOSS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
pub(super) fn lost(pool: &DbPool, reason: &'static str, count: usize) {
    lost_at(pool.connect_options().get_filename(), reason, count);
}
fn lost_at(path: &Path, reason: &'static str, count: usize) {
    if LOSS.lock().is_ok_and(|mut loss| loss.insert(path.into())) {
        tracing::warn!(reason, count, "Usage observations dropped");
    }
}
pub(super) fn loss(path: &Path) -> bool {
    LOSS.lock().map_or(true, |loss| loss.contains(path))
}

pub(super) fn enqueue(row: Observation) {
    enqueue_into(&WRITERS, row);
}
fn enqueue_into(registry: &Mutex<Writers>, row: Observation) {
    let pool = row.context.pool.clone();
    let Ok(mut writers) = registry.lock() else {
        return lost(&pool, "queue", 1);
    };
    let options = pool.connect_options();
    let path = options.get_filename();
    if writers.shutdown.is_some() || pool.is_closed() || writers.closing.contains(path) {
        return lost(&pool, "closed", 1);
    }
    let writer = writers.active.entry(path.into()).or_insert_with(|| {
        let (sender, mut receiver) = mpsc::channel(256);
        let task = tokio::spawn(async move {
            let mut rows: Vec<Observation> = Vec::with_capacity(32);
            while receiver.recv_many(&mut rows, 32).await > 0 {
                let pool = &rows[0].context.pool;
                if !matches!(
                    timeout(Duration::from_secs(1), save(pool, &rows)).await,
                    Ok(Ok(()))
                ) {
                    lost(pool, "write", rows.len());
                }
                rows.clear();
            }
        });
        Writer::new(sender, task)
    });
    if writer
        .sender
        .as_ref()
        .is_none_or(|sender| sender.try_send(row).is_err())
    {
        lost(&pool, "queue", 1);
    }
}

pub(crate) struct Closing(PathBuf);
impl Drop for Closing {
    fn drop(&mut self) {
        if let Ok(mut writers) = WRITERS.lock() {
            writers.closing.remove(&self.0);
        }
    }
}

// The deletion owner holds this until SQLx itself rejects late submissions.
pub(crate) async fn close_writer(pool: &DbPool) -> Closing {
    let path = pool.connect_options().get_filename().to_owned();
    if let Ok(mut writers) = WRITERS.lock() {
        writers.closing.insert(path.clone());
    }
    let guard = Closing(path);
    drain(pool).await;
    guard
}

// Deletion and exit may be waiting for the same worker. Close its channel
// once and let both callers observe the same completion without holding a lock.
fn stop(
    path: PathBuf,
    writer: &mut Writer,
    deadline: Instant,
) -> impl std::future::Future<Output = ()> + 'static {
    drop(writer.sender.take());
    let task = writer.task.clone();
    let abort = writer.abort.clone();
    async move {
        if !matches!(timeout_at(deadline, task).await, Ok(true)) {
            abort.abort();
            lost_at(&path, "close", 1);
        }
    }
}

pub(crate) async fn drain(pool: &DbPool) {
    let path = pool.connect_options().get_filename().to_owned();
    let wait = WRITERS.lock().ok().and_then(|mut writers| {
        writers.active.get_mut(&path).map(|writer| {
            stop(
                path.clone(),
                writer,
                Instant::now() + Duration::from_secs(1),
            )
        })
    });
    if let Some(wait) = wait {
        wait.await;
        if let Ok(mut writers) = WRITERS.lock() {
            writers.active.remove(&path);
        }
    }
}

pub(crate) async fn shutdown() {
    shutdown_writers(&WRITERS, true).await;
}

async fn shutdown_writers(registry: &Mutex<Writers>, exiting: bool) {
    let pending = {
        let Ok(mut writers) = registry.lock() else {
            return;
        };
        writers.exiting |= exiting;
        let deadline = *writers
            .shutdown
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(1));
        writers
            .active
            .iter_mut()
            .map(|(path, writer)| stop(path.clone(), writer, deadline))
            .collect::<Vec<_>>()
    };
    join_all(pending).await;
    if let Ok(mut writers) = registry.lock() {
        writers.active.clear();
    }
}

#[cfg(windows)]
pub(crate) fn before_installer_exit() {
    // The updater calls this synchronous hook on a Tauri runtime worker.
    tokio::task::block_in_place(|| {
        tauri::async_runtime::block_on(shutdown_writers(&WRITERS, false));
    });
}

#[cfg(windows)]
pub(crate) fn installer_failed() {
    if let Ok(mut writers) = WRITERS.lock() {
        if !writers.exiting {
            writers.shutdown = None;
        }
    }
}

async fn save(pool: &DbPool, rows: &[Observation]) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    for row in rows {
        let ctx = &row.context;
        let counts = &row.counts;
        let model = (!row.model.is_empty()).then_some(&row.model);
        let origin = if row.mixed {
            "mixed"
        } else if row.reported.is_some() {
            "reported"
        } else if model.is_some() {
            "requested"
        } else {
            "unknown"
        };
        let measured = row.gap.is_none();
        let partial = row.gap == Some("partial");
        let bind = |sql: &'static str| {
            sqlx::query(sql)
                .bind(&row.attempt)
                .bind(row.unit)
                .bind(&ctx.session)
                .bind(&ctx.task)
                .bind(&ctx.run)
                .bind(row.received)
                .bind(ctx.purpose)
                .bind(row.transport)
                .bind(&ctx.connection)
                .bind(&ctx.protocol)
                .bind(model)
                .bind(&row.reported)
                .bind(origin)
                .bind(if row.transport == "api" {
                    "request"
                } else {
                    "aggregate"
                })
                .bind(row.outcome)
                .bind(row.gap)
                .bind(counts.input.filter(|_| partial))
                .bind(counts.output.filter(|_| partial))
                .bind(counts.input.filter(|_| measured))
                .bind(counts.output.filter(|_| measured))
                .bind(counts.read.filter(|_| measured))
                .bind(counts.write.filter(|_| measured))
                .bind(counts.reasoning.filter(|_| measured))
        };
        let inserted = bind(
            "INSERT INTO assistant_usage (
                attempt_id, unit_id, session_id, task_id, run_id, received_ms, purpose,
                transport, connection_id, protocol_id, requested_model, reported_model,
                origin, scope, outcome, gap, partial_input, partial_output,
                input, output, cache_read, cache_write, reasoning
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(attempt_id, unit_id) DO NOTHING",
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        // Compare only on redelivery, under the same write lock. SQLite's
        // row-value IS treats two absent optional fields as equal.
        if inserted == 0
            && bind(
                "SELECT 1 FROM assistant_usage WHERE attempt_id=? AND unit_id=?
             AND (session_id, task_id, run_id, received_ms, purpose, transport,
                  connection_id, protocol_id, requested_model, reported_model,
                  origin, scope, outcome, gap, partial_input, partial_output,
                  input, output, cache_read, cache_write, reasoning)
             IS (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .fetch_optional(&mut *tx)
            .await?
            .is_none()
        {
            lost(pool, "integrity", 1);
        }
    }
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::usage::{Context, Counts, Scope};
    use crate::db::test_support::{pool_migrated_before, run_all_migrations};
    use std::sync::Arc;

    #[tokio::test]
    async fn usage_migration_preserves_existing_sessions_and_duplicate_writes_are_idempotent() {
        let pool = pool_migrated_before(20261221000000).await;
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        run_all_migrations(&pool).await;
        run_all_migrations(&pool).await;
        let context = Arc::new(Context {
            pool: pool.clone(),
            session: "s".into(),
            task: None,
            run: None,
            purpose: "manual",
            connection: "c".into(),
            protocol: "anthropic".into(),
            model: "m".into(),
        });
        let mut rows = [100, 60, 60]
            .into_iter()
            .enumerate()
            .map(|(index, input)| Observation {
                context: context.clone(),
                attempt: index.to_string(),
                unit: "all",
                transport: "api",
                model: "m".into(),
                reported: None,
                mixed: false,
                outcome: "ok",
                received: 10,
                gap: None,
                counts: Counts {
                    input: Some(input),
                    output: Some(0),
                    ..Counts::default()
                },
            })
            .collect::<Vec<_>>();
        save(&pool, &rows).await.unwrap();
        save(&pool, &rows[2..]).await.unwrap();
        let options = pool.connect_options();
        assert!(!loss(options.get_filename()));
        rows[2].counts.output = Some(9);
        save(&pool, &rows[2..]).await.unwrap();
        assert!(loss(options.get_filename()));
        let totals = sqlx::query_as::<_, (i64, i64)>(
            "SELECT count(*),sum(input+output) FROM assistant_usage",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(totals, (3, 220));
    }

    fn test_attempt(pool: DbPool) -> crate::assistant::usage::Attempt {
        let scope = Scope(Some(Arc::new(Context {
            pool,
            session: "s".into(),
            task: None,
            run: None,
            purpose: "chat",
            connection: "c".into(),
            protocol: "p".into(),
            model: "m".into(),
        })));
        scope.cli().unwrap()
    }

    #[tokio::test]
    async fn usage_exit_persists_queued_observations_and_rejects_late_arrivals() {
        let (_root, pool) = crate::db::test_support::workspace_pool().await;
        let registry = Mutex::new(Writers::default());
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
            .execute(&pool).await.unwrap();
        let submit = || enqueue_into(&registry, test_attempt(pool.clone()).row.take().unwrap());
        for _ in 0..33 {
            submit();
        }
        shutdown_writers(&registry, true).await;
        let path = pool.connect_options().get_filename().to_owned();
        assert!(!loss(&path));
        submit();
        assert!(loss(&path));
        assert!(registry.lock().unwrap().active.is_empty());
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM assistant_usage")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 33);
    }

    #[tokio::test(start_paused = true)]
    async fn usage_exit_shares_one_deadline_across_blocked_writers_and_restart() {
        let root = tempfile::tempdir().unwrap();
        let registry = Mutex::new(Writers::default());
        for id in ["a", "b"] {
            let (sender, _receiver) = mpsc::channel(1);
            let task = tokio::spawn(std::future::pending::<()>());
            registry
                .lock()
                .unwrap()
                .active
                .insert(root.path().join(id), Writer::new(sender, task));
        }
        let start = Instant::now();
        shutdown_writers(&registry, true).await;
        shutdown_writers(&registry, true).await;
        // Tokio rounds timer deadlines up to a millisecond tick.
        assert!((1000..=1001).contains(&start.elapsed().as_millis()));
        for id in ["a", "b"] {
            assert!(loss(&root.path().join(id)));
        }
    }

    #[tokio::test]
    async fn usage_late_writer_cannot_register_between_drain_and_pool_close() {
        let (root, pool) = crate::db::test_support::workspace_pool().await;
        let path = pool.connect_options().get_filename().to_owned();
        let submit = |pool| test_attempt(pool).finish("ok");
        sqlx::query("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('s','{}',0,0)")
        .execute(&pool).await.unwrap();
        let guard = close_writer(&pool).await;
        assert!(!loss(&path));
        submit(pool.clone());
        assert!(loss(&path));
        assert!(!WRITERS.lock().unwrap().active.contains_key(&path));
        pool.close().await;
        drop(guard);
        submit(pool);
        assert!(!WRITERS.lock().unwrap().active.contains_key(&path));
        let reopened = crate::db::init_workspace_db(root.path(), &[])
            .await
            .unwrap();
        submit(reopened.clone());
        assert!(WRITERS.lock().unwrap().active.contains_key(&path));
        drain(&reopened).await;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM assistant_usage")
            .fetch_one(&reopened)
            .await
            .unwrap();
        assert_eq!(count, 1);
        crate::db::close_pool(&reopened).await;
    }
}

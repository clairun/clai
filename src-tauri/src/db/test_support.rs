//! Shared test fixtures for code that talks to a workspace database.
//!
//! Every test pool here is the **production** schema: a real
//! `<tempdir>/.clai/data.sqlite` opened through [`init_workspace_db`], which
//! applies the embedded `migrations/workspace/` files. Hand-writing
//! `CREATE TABLE` statements in a test module is the thing this module
//! exists to prevent — a copied schema silently drifts from the migrations
//! (missing foreign keys, phantom columns) and the tests keep passing
//! against a database production never had.

use crate::db::retry::{retry_busy, TxError};
use crate::db::{init_workspace_db, DbPool};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{ConnectOptions, Connection, SqliteConnection};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tempfile::TempDir;

/// Opens a fresh workspace database in a tempdir and returns it with the
/// directory that owns it.
///
/// Keep the returned [`TempDir`] alive for as long as the pool is used: it
/// deletes the directory — and the SQLite file inside it — when dropped.
///
/// The pool comes back **post-recovery**: `init_workspace_db` runs
/// `recover_interrupted_tasks` and `recover_stale_runs` on the first open of
/// a path in this process. Re-opening it does not recover again; use
/// [`restart`] to open it as a new process would.
pub(crate) async fn workspace_pool() -> (TempDir, DbPool) {
    let tmp = tempfile::tempdir().expect("failed to create tempdir for test workspace");
    let pool = init_workspace_db(tmp.path(), &[])
        .await
        .expect("failed to initialise test workspace DB");
    (tmp, pool)
}

/// A pool with every migration older than `version` applied. Tests seed it
/// with raw SQL: repository code targets the current schema, not this one.
pub(crate) async fn pool_migrated_before(version: i64) -> DbPool {
    // One connection: every connection to `:memory:` is its own database.
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(SqliteConnectOptions::new().in_memory(true))
        .await
        .unwrap();
    let mut before = sqlx::migrate!("./migrations/workspace");
    before.migrations = before
        .migrations
        .iter()
        .filter(|migration| migration.version < version)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    before.run(&pool).await.unwrap();
    pool
}

pub(crate) async fn run_all_migrations(pool: &DbPool) {
    sqlx::migrate!("./migrations/workspace")
        .run(pool)
        .await
        .unwrap();
}

/// Opens the workspace at `root` as the next process would, through
/// [`init_workspace_db`]: recovery runs again.
pub(crate) async fn restart(root: &Path) -> DbPool {
    let db_path = crate::config::workspace_config::data_path(root);
    if let Some(gates) = super::OPEN_GATES.get() {
        gates.lock().unwrap().remove(&db_path);
    }
    init_workspace_db(root, &[])
        .await
        .expect("failed to reopen test workspace DB")
}

/// A second pool on the workspace at `root` whose `busy_timeout` is 50 ms,
/// so a held write lock surfaces as `SQLITE_BUSY` in milliseconds, not the
/// production 5 s.
pub(crate) async fn short_busy_pool(root: &Path) -> DbPool {
    let options = SqliteConnectOptions::new()
        .filename(crate::config::workspace_config::data_path(root))
        .busy_timeout(Duration::from_millis(50))
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .expect("failed to open short-busy test pool")
}

/// A pool on the workspace at `root` with a single connection and a 50 ms
/// acquire timeout, so taking that connection exhausts it and every other
/// acquire fails with `PoolTimedOut` in milliseconds.
pub(crate) async fn one_connection_pool(root: &Path) -> DbPool {
    let options = SqliteConnectOptions::new()
        .filename(crate::config::workspace_config::data_path(root))
        .busy_timeout(Duration::from_millis(50))
        .foreign_keys(true);
    SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(50))
        .connect_with(options)
        .await
        .expect("failed to open one-connection test pool")
}

/// Runs `end` while another connection holds the write lock of the
/// workspace at `root` until two bounded transitions on `busy_pool`, started
/// after `end`, have given up; then releases it. Fails if `end` gave up first.
pub(crate) async fn under_a_lock_past_every_budget<T>(
    root: &Path,
    busy_pool: &DbPool,
    end: impl std::future::Future<Output = T>,
) -> T {
    let lock = hold_write_lock(root).await;
    let ended = AtomicBool::new(false);
    let (output, ()) = tokio::join!(
        async {
            let output = end.await;
            ended.store(true, Ordering::SeqCst);
            output
        },
        async {
            for _ in 0..2 {
                let gave_up = retry_busy(|| async {
                    busy_pool.begin_with("BEGIN IMMEDIATE").await?;
                    Ok::<_, TxError>(())
                })
                .await;
                assert!(gave_up.is_err(), "the lock is held");
            }
            assert!(
                !ended.load(Ordering::SeqCst),
                "the turn end gave up under the lock"
            );
            lock.release().await;
        }
    );
    output
}

/// Another process's writer: holds the write lock of the workspace at
/// `root` until [`WriteLock::release`] or drop.
pub(crate) struct WriteLock(Option<SqliteConnection>);

pub(crate) async fn hold_write_lock(root: &Path) -> WriteLock {
    let mut connection = SqliteConnectOptions::new()
        .filename(crate::config::workspace_config::data_path(root))
        .connect()
        .await
        .expect("failed to open lock-holder connection");
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut connection)
        .await
        .expect("failed to take the write lock");
    WriteLock(Some(connection))
}

impl WriteLock {
    pub(crate) async fn release(mut self) {
        let mut connection = self.0.take().expect("lock held");
        sqlx::query("COMMIT")
            .execute(&mut connection)
            .await
            .expect("failed to release the write lock");
        connection
            .close()
            .await
            .expect("failed to close lock holder");
    }

    /// Releases the lock `after` from now, in the background.
    pub(crate) fn release_after(self, after: Duration) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            self.release().await;
        })
    }
}

/// Inserts a `workspace_tasks` row, filling every NOT NULL column the real
/// schema declares. One builder for all test modules: when the table gains a
/// column, exactly one place needs to change.
pub(crate) async fn insert_task(
    pool: &DbPool,
    id: &str,
    status: &str,
    session_id: Option<&str>,
    error: Option<&str>,
) {
    sqlx::query(
        r#"
        INSERT INTO workspace_tasks
            (id, created_by_workspace_agent_id, assigned_to_workspace_agent_id,
             assigned_agent_definition_id, title, instructions, status, error,
             session_id, created_at, updated_at)
        VALUES (?, NULL, 'agent-1', 'agent-1', 'Title', 'Do it', ?, ?, ?, 1, 1)
        "#,
    )
    .bind(id)
    .bind(status)
    .bind(error)
    .bind(session_id)
    .execute(pool)
    .await
    .expect("failed to insert workspace_tasks row");
}

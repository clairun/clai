//! Retry for state transitions that must not be lost to a transient
//! `SQLITE_BUSY` / `SQLITE_LOCKED`, or, for the last writes of a turn, to a
//! pool with no free connection.
//!
//! A run, tool call or task left active because its terminal write lost a
//! lock race blocks its session until the app restarts, so those writes wait
//! the lock out instead of failing at the first `busy_timeout`. Only state
//! transitions use this: everything else still fails fast.

use std::fmt;
use std::future::Future;
use std::time::Duration;

use tokio::time::Instant;

const SQLITE_BUSY: i32 = 5;
const SQLITE_LOCKED: i32 = 6;

/// An error inside a retried operation. Only a database error can be
/// transient; text an inner helper already flattened is final.
#[derive(Debug)]
pub(crate) enum TxError {
    Db(sqlx::Error),
    Other(String),
}

impl TxError {
    fn is_busy(&self) -> bool {
        match self {
            TxError::Db(error) => is_busy(error),
            TxError::Other(_) => false,
        }
    }

    fn is_pool_timeout(&self) -> bool {
        matches!(self, TxError::Db(sqlx::Error::PoolTimedOut))
    }
}

impl From<sqlx::Error> for TxError {
    fn from(error: sqlx::Error) -> Self {
        TxError::Db(error)
    }
}

impl From<String> for TxError {
    fn from(error: String) -> Self {
        TxError::Other(error)
    }
}

impl fmt::Display for TxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TxError::Db(error) => error.fmt(f),
            TxError::Other(error) => f.write_str(error),
        }
    }
}

/// SQLite BUSY or LOCKED, extended codes (`SQLITE_BUSY_SNAPSHOT`, …) included.
fn is_busy(error: &sqlx::Error) -> bool {
    let sqlx::Error::Database(error) = error else {
        return false;
    };
    error
        .code()
        .and_then(|code| code.parse::<i32>().ok())
        .is_some_and(is_busy_code)
}

/// sqlx reports SQLite's extended result code; its low byte is the primary.
fn is_busy_code(code: i32) -> bool {
    matches!(code & 0xff, SQLITE_BUSY | SQLITE_LOCKED)
}

/// How long a state transition waits out BUSY/LOCKED.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Patience {
    /// About 30 s; then the error surfaces and fails the run it belongs to.
    Bounded,
    /// Until the write goes through: for the last writes of a turn, which
    /// nothing retries later. Also waits out a pool whose connections are all
    /// busy, since those connections are themselves waiting on the lock.
    /// Startup recovery covers an app that quits first.
    UntilDone,
}

struct RetryPolicy {
    first_delay: Duration,
    max_delay: Duration,
    /// No new attempt starts once it would begin after this much time.
    /// `None` retries until the lock is released.
    budget: Option<Duration>,
    /// Whether no free pool connection within the pool's acquire timeout is
    /// retried like BUSY.
    retries_pool_timeout: bool,
    /// At most one warning per this interval.
    report_every: Duration,
}

impl Patience {
    #[cfg(not(test))]
    fn policy(self) -> RetryPolicy {
        match self {
            Patience::Bounded => RetryPolicy {
                first_delay: Duration::from_millis(100),
                max_delay: Duration::from_secs(2),
                budget: Some(Duration::from_secs(30)),
                retries_pool_timeout: false,
                report_every: Duration::ZERO,
            },
            Patience::UntilDone => RetryPolicy {
                first_delay: Duration::from_millis(100),
                max_delay: Duration::from_secs(5),
                budget: None,
                retries_pool_timeout: true,
                report_every: Duration::from_secs(30),
            },
        }
    }

    /// The same shapes, scaled down so a test can hold a lock past them.
    #[cfg(test)]
    fn policy(self) -> RetryPolicy {
        match self {
            Patience::Bounded => RetryPolicy {
                first_delay: Duration::from_millis(10),
                max_delay: Duration::from_millis(40),
                budget: Some(Duration::from_millis(500)),
                retries_pool_timeout: false,
                report_every: Duration::ZERO,
            },
            Patience::UntilDone => RetryPolicy {
                first_delay: Duration::from_millis(10),
                max_delay: Duration::from_millis(100),
                budget: None,
                retries_pool_timeout: true,
                report_every: Duration::from_millis(500),
            },
        }
    }
}

/// [`retry_busy_with`] [`Patience::Bounded`].
pub(crate) async fn retry_busy<T, F, Fut>(op: F) -> Result<T, TxError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, TxError>>,
{
    retry_busy_with(Patience::Bounded, op).await
}

/// Runs `op` until it succeeds, fails with an error `patience` does not
/// retry, or `patience` runs out. Nothing a failed attempt did may be
/// observable: a transition of several statements opens and commits its
/// transaction inside `op`, so each attempt is all or nothing and nothing is
/// held between attempts.
pub(crate) async fn retry_busy_with<T, F, Fut>(patience: Patience, op: F) -> Result<T, TxError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, TxError>>,
{
    retry(&patience.policy(), op).await
}

async fn retry<T, F, Fut>(policy: &RetryPolicy, mut op: F) -> Result<T, TxError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, TxError>>,
{
    let started = Instant::now();
    let mut delay = policy.first_delay;
    let mut reported: Option<Instant> = None;
    loop {
        let error = match op().await {
            Err(error) if error.is_busy() => error,
            Err(error) if policy.retries_pool_timeout && error.is_pool_timeout() => error,
            result => return result,
        };
        let elapsed = started.elapsed();
        if policy.budget.is_some_and(|budget| elapsed + delay > budget) {
            return Err(error);
        }
        if reported.is_none_or(|at| at.elapsed() >= policy.report_every) {
            reported = Some(Instant::now());
            tracing::warn!(
                %error,
                elapsed_ms = elapsed.as_millis() as u64,
                retry_in_ms = delay.as_millis() as u64,
                "Database busy during a state transition; retrying"
            );
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(policy.max_delay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_support::{hold_write_lock, short_busy_pool, workspace_pool};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn busy_and_locked_are_recognised_by_their_primary_code() {
        // BUSY, LOCKED, BUSY_RECOVERY, BUSY_SNAPSHOT, LOCKED_SHAREDCACHE.
        for code in [5, 6, 261, 517, 262] {
            assert!(is_busy_code(code), "{code} is busy/locked");
        }
        // ERROR, CONSTRAINT, CONSTRAINT_UNIQUE, IOERR_LOCK (3850 & 0xff = 10).
        for code in [1, 19, 2067, 3850] {
            assert!(!is_busy_code(code), "{code} is not busy/locked");
        }
    }

    #[tokio::test]
    async fn an_error_that_is_not_busy_is_not_retried() {
        let errors: [fn() -> TxError; 2] = [
            || TxError::Db(sqlx::Error::RowNotFound),
            || TxError::Other("database is locked".into()),
        ];
        for (patience, error) in [Patience::Bounded, Patience::UntilDone]
            .into_iter()
            .flat_map(|patience| errors.map(|error| (patience, error)))
        {
            let attempts = AtomicUsize::new(0);
            let result: Result<(), TxError> = retry_busy_with(patience, || async {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(error())
            })
            .await;
            assert!(result.is_err());
            assert_eq!(attempts.load(Ordering::SeqCst), 1, "{patience:?}");
        }
    }

    #[tokio::test]
    async fn a_held_lock_is_retried_until_the_budget_runs_out() {
        let (tmp, _pool) = workspace_pool().await;
        let pool = short_busy_pool(tmp.path()).await;
        let _lock = hold_write_lock(tmp.path()).await;

        let policy = Patience::Bounded.policy();
        let budget = policy.budget.expect("bounded retries must have a deadline");
        // The 500 ms policy fits 13 sleeps: 10 ms, 20 ms, then eleven at 40 ms.
        // Capture each BUSY first so SQLite's real clock cannot consume the budget.
        let mut errors = Vec::new();
        for _ in 0..14 {
            errors.push(pool.begin_with("BEGIN IMMEDIATE").await.unwrap_err());
        }

        tokio::time::pause();
        let started = Instant::now();
        let result = retry_busy(|| {
            let error = errors.pop().expect("retried after exhausting the budget");
            std::future::ready(Err::<(), _>(TxError::from(error)))
        })
        .await;

        assert!(result.unwrap_err().is_busy());
        assert!(errors.is_empty(), "gave up with time for a retry");
        let elapsed = started.elapsed();
        assert!(elapsed <= budget && elapsed + policy.max_delay > budget);
    }

    #[tokio::test]
    async fn only_until_done_waits_for_a_free_connection() {
        for (patience, attempts_wanted) in [(Patience::Bounded, 1), (Patience::UntilDone, 3)] {
            let attempts = AtomicUsize::new(0);
            let result = retry_busy_with(patience, || async {
                if attempts.fetch_add(1, Ordering::SeqCst) + 1 < 3 {
                    Err(TxError::Db(sqlx::Error::PoolTimedOut))
                } else {
                    Ok(())
                }
            })
            .await;
            assert_eq!(result.is_ok(), attempts_wanted == 3, "{patience:?}");
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                attempts_wanted,
                "{patience:?}"
            );
        }
    }
}

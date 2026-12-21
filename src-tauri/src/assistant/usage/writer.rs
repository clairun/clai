use super::{DbPool, Observation};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::Duration,
};
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};

struct Writer {
    sender: mpsc::Sender<Observation>,
    task: JoinHandle<()>,
}
static WRITERS: LazyLock<Mutex<HashMap<PathBuf, Writer>>> = LazyLock::new(Default::default);
static LOSS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Default::default);
pub(super) fn lost(pool: &DbPool, reason: &'static str, count: usize) {
    if LOSS
        .lock()
        .is_ok_and(|mut loss| loss.insert(pool.connect_options().get_filename().into()))
    {
        tracing::warn!(reason, count, "Usage observations dropped");
    }
}
pub(super) fn loss(path: &Path) -> bool {
    LOSS.lock().map_or(true, |loss| loss.contains(path))
}

pub(super) fn enqueue(row: Observation) {
    let pool = row.context.pool.clone();
    if pool.is_closed() {
        return lost(&pool, "closed", 1);
    }
    let Ok(mut writers) = WRITERS.lock() else {
        return lost(&pool, "queue", 1);
    };
    let writer = writers
        .entry(pool.connect_options().get_filename().into())
        .or_insert_with(|| {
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
            Writer { sender, task }
        });
    if writer.sender.try_send(row).is_err() {
        lost(&pool, "queue", 1);
    }
}

pub(crate) async fn drain(pool: &DbPool) {
    let writer = WRITERS
        .lock()
        .ok()
        .and_then(|mut map| map.remove(pool.connect_options().get_filename()));
    if let Some(Writer { sender, mut task }) = writer {
        drop(sender);
        if !matches!(timeout(Duration::from_secs(1), &mut task).await, Ok(Ok(()))) {
            task.abort();
            lost(pool, "close", 1);
        }
    }
}
async fn save(pool: &DbPool, rows: &[Observation]) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    for row in rows {
        let ctx = &row.context;
        let counts = &row.counts;
        let model = (!row.model.is_empty()).then_some(&row.model);
        let origin = if row.reported.is_some() {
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
        };
        let inserted = bind(
            "INSERT INTO assistant_usage (
                attempt_id, unit_id, session_id, task_id, run_id, received_ms, purpose,
                transport, connection_id, protocol_id, requested_model, reported_model,
                origin, scope, outcome, gap, partial_input, partial_output,
                input, output, cache_read, cache_write
             ) VALUES (?, 'all', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(attempt_id, unit_id) DO NOTHING",
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        // Compare only on redelivery, under the same write lock. SQLite's
        // row-value IS treats two absent optional fields as equal.
        if inserted == 0
            && bind(
                "SELECT 1 FROM assistant_usage WHERE attempt_id=? AND unit_id='all'
             AND (session_id, task_id, run_id, received_ms, purpose, transport,
                  connection_id, protocol_id, requested_model, reported_model,
                  origin, scope, outcome, gap, partial_input, partial_output,
                  input, output, cache_read, cache_write, reasoning)
             IS (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL)",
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
    use crate::assistant::usage::{Context, Counts};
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
                transport: "api",
                model: "m".into(),
                reported: None,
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
}

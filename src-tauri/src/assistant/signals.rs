//! `session_signals`: the durable record of input a session still owes a run.
//! A content signal points at the message row written in the same
//! transaction; the message itself stays in `assistant_messages`.
//!
//! Lifecycle: `pending` → `claimed` by the run [`crate::assistant::dispatcher`]
//! starts for it, or `pending` → `consumed` when a live run takes it mid-run.

use serde::{Deserialize, Serialize};
use sqlx::{Row, SqliteConnection, SqliteExecutor};
use uuid::Uuid;

use crate::assistant::repository::{map_message_row, now_ms, reserve_message_order_on};
use crate::assistant::types::{AssistantMessage, ContentPart, MessageOrigin, MessageRole};
use crate::db::{enum_text, DbPool};

/// What a signal carries. Every kind so far is content: it has a message
/// row and reaches the model.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    UserMessage,
    /// Another agent wrote to this session, e.g. a task assignment.
    AgentMessage,
    /// A task this session assigned finished a cycle.
    TaskResult,
    /// A task this session assigned failed a cycle.
    TaskFailed,
}

/// A content signal and its message.
#[derive(Debug, Clone)]
pub struct SignalContent {
    pub message: AssistantMessage,
    /// The provider connection the sender chose; `None` joins any run.
    pub connection_id: Option<String>,
}

const CONTENT_COLUMNS: &str = "m.id, m.session_id, m.role, m.content_json, \
     m.provider_metadata_json, m.origin_json, m.created_at, m.order_key, s.connection_id";

fn map_content_row(row: &sqlx::sqlite::SqliteRow) -> Result<SignalContent, String> {
    Ok(SignalContent {
        message: map_message_row(row)?,
        connection_id: row.get("connection_id"),
    })
}

/// Records `message` as pending input for its session. Call inside the
/// transaction that inserts the message.
pub(crate) async fn insert_user_message_signal(
    conn: &mut SqliteConnection,
    message: &AssistantMessage,
    connection_id: &str,
) -> Result<(), String> {
    insert_signal(
        conn,
        SignalKind::UserMessage,
        message,
        None,
        Some(connection_id),
    )
    .await
}

async fn insert_signal(
    conn: &mut SqliteConnection,
    kind: SignalKind,
    message: &AssistantMessage,
    delivery_key: Option<&str>,
    connection_id: Option<&str>,
) -> Result<(), String> {
    sqlx::query(
        r#"
        INSERT INTO session_signals
            (id, target_session_id, kind, message_id, origin_json, delivery_key,
             connection_id, status, created_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', ?)
        "#,
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&message.session_id)
    .bind(enum_text(&kind)?)
    .bind(&message.id)
    .bind(json_text(&message.origin)?)
    .bind(delivery_key)
    .bind(connection_id)
    .bind(message.created_at)
    .execute(conn)
    .await
    .map_err(|e| format!("Failed to insert session signal: {}", e))?;
    Ok(())
}

fn json_text<T: Serialize>(value: &T) -> Result<String, String> {
    serde_json::to_string(value).map_err(|e| format!("Failed to serialize JSON: {}", e))
}

/// An automated event for a session: a user-role message with a non-user
/// origin plus its content signal.
pub(crate) struct NewEvent<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) kind: SignalKind,
    pub(crate) text: String,
    pub(crate) origin: MessageOrigin,
    /// At most one event is ever written per key.
    pub(crate) delivery_key: Option<String>,
    pub(crate) connection_id: Option<&'a str>,
}

/// Writes the event's message and signal. `None`, writing nothing, when the
/// target session was deleted, or when an event with the same delivery key
/// already exists — even if its message was deleted since. Call inside a
/// transaction.
pub(crate) async fn insert_event(
    conn: &mut SqliteConnection,
    event: NewEvent<'_>,
) -> Result<Option<AssistantMessage>, String> {
    let session: Option<i64> = sqlx::query_scalar("SELECT 1 FROM assistant_sessions WHERE id = ?")
        .bind(event.session_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| format!("Failed to read assistant session: {}", e))?;
    if session.is_none() {
        return Ok(None);
    }
    if let Some(key) = &event.delivery_key {
        let exists: Option<i64> =
            sqlx::query_scalar("SELECT 1 FROM session_signals WHERE delivery_key = ?")
                .bind(key)
                .fetch_optional(&mut *conn)
                .await
                .map_err(|e| format!("Failed to read session signal: {}", e))?;
        if exists.is_some() {
            return Ok(None);
        }
    }

    let order_key = reserve_message_order_on(conn, event.session_id).await?;
    let message = AssistantMessage {
        id: Uuid::new_v4().to_string(),
        session_id: event.session_id.to_string(),
        role: MessageRole::User,
        content: vec![ContentPart::Text { text: event.text }],
        created_at: now_ms(),
        order_key,
        provider_metadata: None,
        origin: event.origin,
    };
    sqlx::query(
        r#"
        INSERT INTO assistant_messages (id, session_id, role, content_json, origin_json, created_at, order_key)
        VALUES (?, ?, 'user', ?, ?, ?, ?)
        "#,
    )
    .bind(&message.id)
    .bind(&message.session_id)
    .bind(json_text(&message.content)?)
    .bind(json_text(&message.origin)?)
    .bind(message.created_at)
    .bind(message.order_key)
    .execute(&mut *conn)
    .await
    .map_err(|e| format!("Failed to create event message: {}", e))?;
    insert_signal(
        conn,
        event.kind,
        &message,
        event.delivery_key.as_deref(),
        event.connection_id,
    )
    .await?;
    sqlx::query("UPDATE assistant_sessions SET updated_at = ? WHERE id = ?")
        .bind(message.created_at)
        .bind(&message.session_id)
        .execute(&mut *conn)
        .await
        .map_err(|e| format!("Failed to update assistant session timestamp: {}", e))?;
    Ok(Some(message))
}

/// Agent-to-agent messages one sender may send per rolling hour: a workspace
/// agent, or another workspace as a whole.
pub(crate) const AGENT_SENDS_PER_HOUR: i64 = 60;
const HOUR_MS: i64 = 60 * 60 * 1000;

/// Fails with `budget_exceeded` when `sender_id` already sent
/// [`AGENT_SENDS_PER_HOUR`] agent messages in the last hour, the requests of
/// rejected tasks included, which have no signal until someone starts them.
/// Call inside the transaction that would write the next one.
pub(crate) async fn ensure_sender_budget(
    conn: &mut SqliteConnection,
    sender_id: &str,
) -> Result<(), String> {
    let sent: i64 = sqlx::query_scalar(
        r#"
        SELECT (SELECT COUNT(*) FROM session_signals
                WHERE created_at > ?1 AND kind = 'agent_message'
                  AND COALESCE(json_extract(origin_json, '$.agent.workspaceAgentId'),
                               json_extract(origin_json, '$.workspaceId')) = ?2)
             + (SELECT COUNT(*) FROM workspace_tasks
                WHERE created_at > ?1 AND failure_reason = 'rejected'
                  AND asked_by_workspace_id = ?2
                  AND NOT EXISTS (SELECT 1 FROM session_signals
                                  WHERE delivery_key = 'request:' || workspace_tasks.id))
        "#,
    )
    .bind(now_ms() - HOUR_MS)
    .bind(sender_id)
    .fetch_one(conn)
    .await
    .map_err(|e| format!("Failed to count agent messages: {}", e))?;
    if sent >= AGENT_SENDS_PER_HOUR {
        return Err(format!(
            "budget_exceeded: you already sent {AGENT_SENDS_PER_HOUR} task messages and assignments in the last hour; nothing was sent. Wait for results or ask the user."
        ));
    }
    Ok(())
}

/// Pending content signals of a session, oldest first. Claimed signals are
/// not listed: they already are the claiming run's input.
pub async fn list_open_content(
    pool: &DbPool,
    session_id: &str,
) -> Result<Vec<SignalContent>, String> {
    list_open_content_on(pool, session_id).await
}

/// [`list_open_content`] on any executor.
pub async fn list_open_content_on<'e>(
    executor: impl SqliteExecutor<'e>,
    session_id: &str,
) -> Result<Vec<SignalContent>, String> {
    let rows = sqlx::query(&format!(
        r#"
        SELECT {CONTENT_COLUMNS}
        FROM session_signals s
        JOIN assistant_messages m ON m.id = s.message_id
        WHERE s.target_session_id = ? AND s.status = 'pending'
        ORDER BY m.order_key ASC
        "#
    ))
    .bind(session_id)
    .fetch_all(executor)
    .await
    .map_err(|e| format!("Failed to list pending session signals: {}", e))?;

    rows.iter().map(map_content_row).collect()
}

/// Snapshot pending input and reserve its reply's order in one write transaction.
/// A new message cannot enter between the reservation and this read.
pub async fn list_open_content_for_request(
    pool: &DbPool,
    session_id: &str,
) -> Result<(i64, Vec<SignalContent>), String> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("Failed to start request boundary: {e}"))?;
    let order_key = reserve_message_order_on(&mut tx, session_id).await?;
    let rows = sqlx::query(&format!(
        "SELECT {CONTENT_COLUMNS} FROM session_signals s \
         JOIN assistant_messages m ON m.id = s.message_id \
         WHERE s.target_session_id = ? AND s.status = 'pending' \
         ORDER BY m.order_key ASC"
    ))
    .bind(session_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| format!("Failed to list pending content at request boundary: {e}"))?;
    let messages = rows
        .iter()
        .map(map_content_row)
        .collect::<Result<Vec<_>, _>>()?;
    tx.commit()
        .await
        .map_err(|e| format!("Failed to commit request boundary: {e}"))?;
    Ok((order_key, messages))
}

/// Sessions with pending content signals, the one waiting longest first.
pub async fn sessions_with_pending(pool: &DbPool) -> Result<Vec<String>, String> {
    sqlx::query_scalar(
        r#"
        SELECT target_session_id
        FROM session_signals
        WHERE status = 'pending'
        GROUP BY target_session_id
        ORDER BY MIN(created_at) ASC
        "#,
    )
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list sessions with pending signals: {}", e))
}

/// Message ids of [`list_open_content`].
pub async fn list_open_message_ids(pool: &DbPool, session_id: &str) -> Result<Vec<String>, String> {
    sqlx::query_scalar(
        r#"
        SELECT s.message_id
        FROM session_signals s
        JOIN assistant_messages m ON m.id = s.message_id
        WHERE s.target_session_id = ? AND s.status = 'pending'
        ORDER BY m.order_key ASC
        "#,
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("Failed to list pending session signal ids: {}", e))
}

/// Content claimed by or consumed by `run_id`, oldest first.
pub async fn list_content_for_run(
    pool: &DbPool,
    session_id: &str,
    run_id: &str,
) -> Result<Vec<SignalContent>, String> {
    list_content_for_run_on(pool, session_id, run_id).await
}

/// [`list_content_for_run`] on any executor.
pub async fn list_content_for_run_on<'e>(
    executor: impl SqliteExecutor<'e>,
    session_id: &str,
    run_id: &str,
) -> Result<Vec<SignalContent>, String> {
    let rows = sqlx::query(&format!(
        r#"
        SELECT {CONTENT_COLUMNS}
        FROM session_signals s
        JOIN assistant_messages m ON m.id = s.message_id
        WHERE s.target_session_id = ?
          AND (s.claimed_run_id = ? OR s.consumed_run_id = ?)
        ORDER BY m.order_key ASC
        "#
    ))
    .bind(session_id)
    .bind(run_id)
    .bind(run_id)
    .fetch_all(executor)
    .await
    .map_err(|e| format!("Failed to list session signals for run: {}", e))?;

    rows.iter().map(map_content_row).collect()
}

/// Claims every pending content signal of the session that targets
/// `connection_id` (or no connection) for `run_id`. Returns the claimed
/// message ids, each stamped with `run_id`.
pub(crate) async fn claim_batch(
    conn: &mut SqliteConnection,
    session_id: &str,
    run_id: &str,
    connection_id: &str,
) -> Result<Vec<String>, String> {
    let message_ids: Vec<String> = sqlx::query_scalar(
        r#"
        UPDATE session_signals
        SET status = 'claimed', claimed_run_id = ?
        WHERE target_session_id = ? AND status = 'pending'
          AND message_id IS NOT NULL
          AND (connection_id = ? OR connection_id IS NULL)
        RETURNING message_id
        "#,
    )
    .bind(run_id)
    .bind(session_id)
    .bind(connection_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| format!("Failed to claim session signals: {}", e))?;
    for message_id in &message_ids {
        stamp_run(&mut *conn, message_id, run_id).await?;
    }
    Ok(message_ids)
}

/// Attributes a delivered message to the run that took it.
async fn stamp_run(
    conn: &mut SqliteConnection,
    message_id: &str,
    run_id: &str,
) -> Result<(), String> {
    sqlx::query("UPDATE assistant_messages SET run_id = ? WHERE id = ? AND run_id IS NULL")
        .bind(run_id)
        .bind(message_id)
        .execute(conn)
        .await
        .map_err(|e| format!("Failed to attribute message to run: {}", e))?;
    Ok(())
}

/// Restart recovery: input claimed by a run that never started goes back to
/// `pending`, so the next kick dispatches it again. Run before
/// `recover_stale_runs` closes those runs.
pub(crate) async fn release_claims_of_unstarted_runs(
    conn: &mut SqliteConnection,
) -> Result<(), String> {
    const UNSTARTED: &str = "SELECT id FROM assistant_runs WHERE status = 'queued'";
    sqlx::query(&format!(
        "UPDATE session_signals SET status = 'pending', claimed_run_id = NULL
         WHERE status = 'claimed' AND claimed_run_id IN ({UNSTARTED})"
    ))
    .execute(&mut *conn)
    .await
    .map_err(|e| format!("Failed to release session signal claims: {}", e))?;
    sqlx::query(&format!(
        "UPDATE assistant_messages SET run_id = NULL WHERE run_id IN ({UNSTARTED})"
    ))
    .execute(&mut *conn)
    .await
    .map_err(|e| format!("Failed to release message attribution: {}", e))?;
    Ok(())
}

/// Marks the pending signals of `message_ids` consumed by a live run that
/// delivered them mid-run.
pub async fn consume(
    pool: &DbPool,
    session_id: &str,
    run_id: &str,
    message_ids: &[String],
) -> Result<(), String> {
    if message_ids.is_empty() {
        return Ok(());
    }
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("Failed to start signal consume transaction: {}", e))?;
    for message_id in message_ids {
        consume_one(&mut tx, session_id, run_id, message_id).await?;
    }
    tx.commit()
        .await
        .map_err(|e| format!("Failed to commit signal consume transaction: {}", e))
}

/// [`consume`] for one message, inside the caller's transaction.
pub(crate) async fn consume_one(
    conn: &mut SqliteConnection,
    session_id: &str,
    run_id: &str,
    message_id: &str,
) -> Result<(), String> {
    sqlx::query(
        r#"
        UPDATE session_signals
        SET status = 'consumed', consumed_run_id = ?
        WHERE target_session_id = ? AND message_id = ? AND status = 'pending'
        "#,
    )
    .bind(run_id)
    .bind(session_id)
    .bind(message_id)
    .execute(&mut *conn)
    .await
    .map_err(|e| format!("Failed to consume session signal: {}", e))?;
    stamp_run(conn, message_id, run_id).await
}

/// Deletes a user message whose signal is still pending, with the signal.
/// Returns `false`, touching nothing, once a run has claimed or consumed it:
/// the conditional delete is the atomic check against delivery.
pub async fn delete_pending_user_message(
    pool: &DbPool,
    session_id: &str,
    message_id: &str,
) -> Result<bool, String> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("Failed to start pending message delete transaction: {}", e))?;

    let removed = sqlx::query(
        r#"
        DELETE FROM session_signals
        WHERE message_id = ? AND target_session_id = ?
          AND kind = 'user_message' AND status = 'pending'
        "#,
    )
    .bind(message_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| format!("Failed to delete pending session signal: {}", e))?;
    if removed.rows_affected() == 0 {
        return Ok(false);
    }

    sqlx::query("DELETE FROM assistant_messages WHERE id = ?")
        .bind(message_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("Failed to delete assistant message: {}", e))?;

    tx.commit()
        .await
        .map_err(|e| format!("Failed to commit pending message delete transaction: {}", e))?;
    Ok(true)
}

/// Replaces the text of a user message whose signal is still pending.
/// Returns `None`, touching nothing, once a run has claimed or consumed it.
pub async fn edit_pending_user_message(
    pool: &DbPool,
    session_id: &str,
    message_id: &str,
    text: String,
) -> Result<Option<AssistantMessage>, String> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| format!("Failed to start pending message edit transaction: {}", e))?;

    let order: Option<(i64, i64)> = sqlx::query_as(
        r#"
        SELECT m.created_at, m.order_key
        FROM session_signals s
        JOIN assistant_messages m ON m.id = s.message_id
        WHERE s.message_id = ? AND s.target_session_id = ?
          AND s.kind = 'user_message' AND s.status = 'pending'
        "#,
    )
    .bind(message_id)
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| format!("Failed to read pending session signal: {}", e))?;
    let Some((created_at, order_key)) = order else {
        return Ok(None);
    };

    let message = AssistantMessage {
        id: message_id.to_string(),
        session_id: session_id.to_string(),
        role: MessageRole::User,
        content: vec![ContentPart::Text { text }],
        created_at,
        order_key,
        provider_metadata: None,
        origin: MessageOrigin::User,
    };
    let content_json = serde_json::to_string(&message.content)
        .map_err(|e| format!("Failed to serialize JSON: {}", e))?;
    sqlx::query("UPDATE assistant_messages SET content_json = ? WHERE id = ? AND session_id = ?")
        .bind(content_json)
        .bind(message_id)
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("Failed to update pending assistant message: {}", e))?;

    tx.commit()
        .await
        .map_err(|e| format!("Failed to commit pending message edit transaction: {}", e))?;
    Ok(Some(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::repository::{create_user_message, get_message};
    use crate::db::test_support::workspace_pool;

    async fn insert_session(pool: &DbPool, id: &str) {
        sqlx::query(
            "INSERT INTO assistant_sessions (id, context_json, created_at, updated_at)
             VALUES (?, '{}', 1, 1)",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn signal_rows_for(pool: &DbPool, message_id: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM session_signals WHERE message_id = ?")
            .bind(message_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn message_text(pool: &DbPool, message_id: &str) -> Option<String> {
        let message = get_message(pool, message_id).await.unwrap()?;
        message.content.into_iter().find_map(|part| match part {
            ContentPart::Text { text } => Some(text),
            _ => None,
        })
    }

    #[tokio::test]
    async fn delete_pending_user_message_removes_signal() {
        let (_tmp, pool) = workspace_pool().await;
        insert_session(&pool, "s1").await;

        // Pending → deleted, returns true.
        let pending = create_user_message(
            &pool,
            "s1".to_string(),
            "queued".to_string(),
            Some("conn-1"),
        )
        .await
        .unwrap();
        assert!(delete_pending_user_message(&pool, "s1", &pending.id)
            .await
            .unwrap());
        assert!(get_message(&pool, &pending.id).await.unwrap().is_none());
        assert_eq!(signal_rows_for(&pool, &pending.id).await, 0);

        // Already delivered → untouched, returns false.
        let delivered =
            create_user_message(&pool, "s1".to_string(), "taken".to_string(), Some("conn-1"))
                .await
                .unwrap();
        sqlx::query("UPDATE session_signals SET status = 'consumed' WHERE message_id = ?")
            .bind(&delivered.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(!delete_pending_user_message(&pool, "s1", &delivered.id)
            .await
            .unwrap());
        assert!(get_message(&pool, &delivered.id).await.unwrap().is_some());

        // Wrong session → untouched, returns false.
        let other =
            create_user_message(&pool, "s1".to_string(), "mine".to_string(), Some("conn-1"))
                .await
                .unwrap();
        assert!(
            !delete_pending_user_message(&pool, "other-session", &other.id)
                .await
                .unwrap()
        );
        assert!(get_message(&pool, &other.id).await.unwrap().is_some());

        // Never queued → untouched, returns false.
        let direct = create_user_message(&pool, "s1".to_string(), "direct".to_string(), None)
            .await
            .unwrap();
        assert!(!delete_pending_user_message(&pool, "s1", &direct.id)
            .await
            .unwrap());
        assert!(get_message(&pool, &direct.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn edit_pending_user_message_only_edits_pending() {
        let (_tmp, pool) = workspace_pool().await;
        insert_session(&pool, "s1").await;

        // Pending → edited; returns the updated message with original
        // created_at, and the signal stays pending (edit ≠ delivery).
        let pending =
            create_user_message(&pool, "s1".to_string(), "old".to_string(), Some("conn-1"))
                .await
                .unwrap();
        let updated = edit_pending_user_message(&pool, "s1", &pending.id, "new text".to_string())
            .await
            .unwrap()
            .expect("pending message should be editable");
        assert_eq!(updated.created_at, pending.created_at);
        assert_eq!(
            message_text(&pool, &pending.id).await.as_deref(),
            Some("new text")
        );
        assert_eq!(signal_rows_for(&pool, &pending.id).await, 1);

        // Already delivered → None, text untouched.
        let delivered =
            create_user_message(&pool, "s1".to_string(), "taken".to_string(), Some("conn-1"))
                .await
                .unwrap();
        sqlx::query("UPDATE session_signals SET status = 'consumed' WHERE message_id = ?")
            .bind(&delivered.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            edit_pending_user_message(&pool, "s1", &delivered.id, "nope".to_string())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            message_text(&pool, &delivered.id).await.as_deref(),
            Some("taken")
        );

        // Wrong session → None, untouched.
        let other =
            create_user_message(&pool, "s1".to_string(), "mine".to_string(), Some("conn-1"))
                .await
                .unwrap();
        assert!(
            edit_pending_user_message(&pool, "other-session", &other.id, "x".to_string())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            message_text(&pool, &other.id).await.as_deref(),
            Some("mine")
        );

        // Never queued → None, untouched.
        let direct = create_user_message(&pool, "s1".to_string(), "direct".to_string(), None)
            .await
            .unwrap();
        assert!(
            edit_pending_user_message(&pool, "s1", &direct.id, "x".to_string())
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            message_text(&pool, &direct.id).await.as_deref(),
            Some("direct")
        );
    }
}

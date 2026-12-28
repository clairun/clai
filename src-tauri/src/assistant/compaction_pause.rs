//! Pauses automatic compaction after a failed attempt.
//!
//! A pause is scoped to one session and route (connection and model), so a
//! viable replacement model is not blocked, and it is persisted so a restart
//! does not retry a failing summarizer at once. Switching back to a paused
//! route honours its unexpired pause. Manual and context-limit recovery
//! attempts ignore pauses; any successful compaction clears every pause of
//! the session.

use crate::assistant::types::ProviderConnection;
use crate::db::DbPool;
use sqlx::SqliteConnection;

/// How long automatic compaction stays paused after a failure.
pub const PAUSE_DURATION_MS: i64 = 30 * 60 * 1000;

fn model_key(connection: &ProviderConnection) -> &str {
    connection.model_id.trim()
}

/// The expiry of the route's pause, when one is active at `now_ms`.
pub async fn active_pause(
    pool: &DbPool,
    session_id: &str,
    connection: &ProviderConnection,
    now_ms: i64,
) -> Result<Option<i64>, String> {
    sqlx::query_scalar::<_, i64>(
        "SELECT paused_until FROM assistant_compaction_pauses
         WHERE session_id = ? AND connection_id = ? AND model_id = ? AND paused_until > ?",
    )
    .bind(session_id)
    .bind(&connection.id)
    .bind(model_key(connection))
    .bind(now_ms)
    .fetch_optional(pool)
    .await
    .map_err(|e| format!("Failed to read the compaction pause: {e}"))
}

/// Pause the route for [`PAUSE_DURATION_MS`] from `now_ms`, replacing any
/// earlier pause of it, and drop the session's expired pauses. Returns the
/// expiry. The caller owns the transaction, so it can check in the same
/// one that the failure still applies.
pub async fn start_pause_on(
    conn: &mut SqliteConnection,
    session_id: &str,
    connection: &ProviderConnection,
    now_ms: i64,
) -> Result<i64, String> {
    let paused_until = now_ms.saturating_add(PAUSE_DURATION_MS);
    sqlx::query(
        "DELETE FROM assistant_compaction_pauses WHERE session_id = ? AND paused_until <= ?",
    )
    .bind(session_id)
    .bind(now_ms)
    .execute(&mut *conn)
    .await
    .map_err(|e| format!("Failed to pause compaction: {e}"))?;
    sqlx::query(
        "INSERT INTO assistant_compaction_pauses (session_id, connection_id, model_id, paused_until)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (session_id, connection_id, model_id)
         DO UPDATE SET paused_until = excluded.paused_until",
    )
    .bind(session_id)
    .bind(&connection.id)
    .bind(model_key(connection))
    .bind(paused_until)
    .execute(&mut *conn)
    .await
    .map_err(|e| format!("Failed to pause compaction: {e}"))?;
    Ok(paused_until)
}

/// A compaction succeeded: clear every pause of the session.
pub async fn clear_session_pauses<'e>(
    executor: impl sqlx::SqliteExecutor<'e>,
    session_id: &str,
) -> Result<(), String> {
    sqlx::query("DELETE FROM assistant_compaction_pauses WHERE session_id = ?")
        .bind(session_id)
        .execute(executor)
        .await
        .map(|_| ())
        .map_err(|e| format!("Failed to clear compaction pauses: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(id: &str, model: &str) -> ProviderConnection {
        ProviderConnection {
            id: id.into(),
            name: id.into(),
            protocol_id: "openai".into(),
            provider_id: "openai".into(),
            auth_mode: crate::assistant::types::AuthMode::DeveloperApiKey,
            base_url: None,
            secret_ref: "s".into(),
            model_id: model.into(),
            thinking_level: None,
            account_label: None,
            enabled: true,
            created_at: 0,
            updated_at: 0,
            env: vec![],
        }
    }

    #[tokio::test]
    async fn pauses_are_per_route_persisted_expire_and_clear_on_success() {
        let (_dir, pool) = crate::db::test_support::workspace_pool().await;
        let session = crate::assistant::repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let a = route("conn-a", "model-1");
        let a_other_model = route("conn-a", "model-2");
        let b = route("conn-b", "model-1");
        let now = 1_000_000;

        let until = start_pause_on(&mut pool.acquire().await.unwrap(), &session.id, &a, now)
            .await
            .unwrap();
        assert_eq!(until, now + PAUSE_DURATION_MS);
        assert_eq!(
            active_pause(&pool, &session.id, &a, now).await.unwrap(),
            Some(until)
        );
        // Another model or connection is not blocked.
        assert_eq!(
            active_pause(&pool, &session.id, &a_other_model, now)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            active_pause(&pool, &session.id, &b, now).await.unwrap(),
            None
        );
        // Expiry boundary: paused one millisecond before, free at the expiry.
        assert_eq!(
            active_pause(&pool, &session.id, &a, until - 1)
                .await
                .unwrap(),
            Some(until)
        );
        assert_eq!(
            active_pause(&pool, &session.id, &a, until).await.unwrap(),
            None
        );

        // A later failure restarts the pause from its own time.
        let later = start_pause_on(
            &mut pool.acquire().await.unwrap(),
            &session.id,
            &a,
            now + 10,
        )
        .await
        .unwrap();
        assert_eq!(later, now + 10 + PAUSE_DURATION_MS);
        start_pause_on(&mut pool.acquire().await.unwrap(), &session.id, &b, now)
            .await
            .unwrap();

        // Rows hold only the scope and the expiry: no error text.
        let stored: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT * FROM assistant_compaction_pauses WHERE session_id = ? ORDER BY connection_id",
        )
        .bind(&session.id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            stored,
            vec![
                (session.id.clone(), "conn-a".into(), "model-1".into(), later),
                (
                    session.id.clone(),
                    "conn-b".into(),
                    "model-1".into(),
                    now + PAUSE_DURATION_MS
                ),
            ]
        );

        clear_session_pauses(&pool, &session.id).await.unwrap();
        assert_eq!(
            active_pause(&pool, &session.id, &a, now).await.unwrap(),
            None
        );
        assert_eq!(
            active_pause(&pool, &session.id, &b, now).await.unwrap(),
            None
        );
    }
}

use super::*;
use crate::assistant::{compaction_service, signals};
use crate::db::test_support::workspace_pool;
use serde_json::{json, Value};
use sqlx::{sqlite::SqliteConnectOptions, Connection};
use std::collections::BTreeMap;

async fn session(pool: &DbPool, id: &str) {
    sqlx::query("INSERT INTO assistant_sessions (id, context_json, created_at, updated_at) VALUES (?, '{}', 0, 0)")
        .bind(id).execute(pool).await.unwrap();
}

async fn row(pool: &DbPool, id: &str, role: &str, order: i64, parts: Value) {
    sqlx::query("INSERT INTO assistant_messages (session_id, id, role, created_at, order_key, content_json, provider_metadata_json) VALUES ('s', ?, ?, 1, ?, ?, ?)")
        .bind(id).bind(role).bind(order).bind(parts.to_string())
        .bind((id == "summary").then(|| json!({"source": COMPACTION_METADATA_SOURCE}).to_string()))
        .execute(pool).await.unwrap();
}

async fn text(pool: &DbPool, id: &str, role: &str, order: i64) {
    row(pool, id, role, order, json!([{"type":"text", "text":id}])).await;
}

async fn compaction(pool: &DbPool, boundary: &str, order: i64) {
    sqlx::query("INSERT INTO assistant_compactions (id,session_id,trigger,strategy,status,source_to_message_id,summary_message_id,protocol_id,model_id,created_at,completed_at) VALUES (?, 's','manual','local_summary','completed',?,'summary','test','test',?,?)")
        .bind(order.to_string()).bind(boundary).bind(order).bind(order).execute(pool).await.unwrap();
}

async fn full_on(
    conn: &mut SqliteConnection,
    session_id: &str,
) -> Result<(RunConversation, usize), String> {
    let rows = repository::list_messages_on(&mut *conn, session_id).await?;
    let latest = repository::latest_completed_compaction_on(conn, session_id).await?;
    Ok((
        RunConversation::from_history(&rows, latest.as_ref()),
        rows.len(),
    ))
}

fn equivalent(actual: &RunConversation, expected: &RunConversation) -> bool {
    actual.tokens == expected.tokens
        && actual.pending_ids == expected.pending_ids
        && actual.messages.len() == expected.messages.len()
        && actual
            .messages
            .iter()
            .zip(&expected.messages)
            .all(|(a, b)| serde_json::to_value(a).unwrap() == serde_json::to_value(b).unwrap())
}

async fn check(pool: &DbPool, path: &str, ids: &[&str]) {
    let mut tx = pool.begin().await.unwrap();
    let (mut actual, taken, _) = RunConversation::load_history_on(&mut tx, "s")
        .await
        .unwrap();
    actual.count_tokens();
    assert_eq!(taken, path);
    assert!(equivalent(&actual, &full_on(&mut tx, "s").await.unwrap().0));
    assert_eq!(
        actual
            .messages
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ids
    );
}

#[tokio::test]
async fn simple_boundaries_and_deleted_latest_boundary() {
    let (_dir, pool) = workspace_pool().await;
    session(&pool, "s").await;
    text(&pool, "user", "user", 1).await;
    text(&pool, "assistant", "assistant", 2).await;
    text(&pool, "summary", "assistant", 3).await;
    text(&pool, "tail", "user", 4).await;
    check(&pool, "full:no_compaction", &["user", "assistant", "tail"]).await;
    compaction(&pool, "user", 1).await;
    check(&pool, "bounded", &["summary", "assistant", "tail"]).await;
    compaction(&pool, "assistant", 2).await;
    check(&pool, "bounded", &["summary", "tail"]).await;
    repository::delete_message(&pool, "assistant")
        .await
        .unwrap();
    text(&pool, "replacement", "assistant", 2).await;
    check(&pool, "bounded", &["summary", "replacement", "tail"]).await;
}

fn call(id: &str) -> Value {
    json!({"type":"tool_use","tool_call_id":id,"tool_name":"test","arguments":{}})
}
fn result(id: &str) -> Value {
    json!({"type":"tool_result","tool_call_id":id,"payload":{"answer":42}})
}

#[tokio::test]
async fn tool_boundary_and_late_results() {
    let (_dir, pool) = workspace_pool().await;
    session(&pool, "s").await;
    text(&pool, "summary", "assistant", 1).await;
    row(&pool, "old", "assistant", 2, json!([call("p"), call("q")])).await;
    row(
        &pool,
        "issuer",
        "assistant",
        3,
        json!([call("x"), call("y")]),
    )
    .await;
    row(&pool, "next", "assistant", 4, json!([call("z")])).await;
    row(
        &pool,
        "boundary",
        "tool",
        5,
        json!([result("x"), result("y")]),
    )
    .await;
    text(&pool, "tail", "user", 6).await;
    row(&pool, "late", "tool", 7, json!([result("z")])).await;
    compaction(&pool, "boundary", 1).await;
    check(&pool, "bounded", &["summary", "next", "late", "tail"]).await;
    row(&pool, "older_result", "tool", 8, json!([result("p")])).await;
    check(&pool, "full:guard", &["summary", "next", "late", "tail"]).await;
}

#[tokio::test]
async fn foreign_compaction_references() {
    let (_dir, pool) = workspace_pool().await;
    session(&pool, "s").await;
    session(&pool, "foreign").await;
    text(&pool, "summary", "assistant", 1).await;
    text(&pool, "boundary", "assistant", 2).await;
    text(&pool, "tail", "user", 3).await;
    compaction(&pool, "boundary", 1).await;
    sqlx::query("UPDATE assistant_messages SET session_id = 'foreign' WHERE id = 'boundary'")
        .execute(&pool)
        .await
        .unwrap();
    check(&pool, "full:missing_ref", &["tail"]).await;
    sqlx::query("UPDATE assistant_messages SET session_id = CASE id WHEN 'summary' THEN 'foreign' ELSE 's' END").execute(&pool).await.unwrap();
    check(&pool, "full:missing_ref", &["boundary", "tail"]).await;
}

#[tokio::test]
async fn pending_rows_before_and_after_boundary() {
    let (_dir, pool) = workspace_pool().await;
    session(&pool, "s").await;
    text(&pool, "summary", "assistant", 1).await;
    text(&pool, "before", "user", 2).await;
    text(&pool, "boundary", "assistant", 3).await;
    text(&pool, "after", "user", 4).await;
    compaction(&pool, "boundary", 1).await;
    sqlx::query("INSERT INTO session_signals(id, target_session_id, kind, message_id, status, created_at) SELECT id,'s','user_message',id,'pending',created_at FROM assistant_messages WHERE role='user'").execute(&pool).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let (mut expected, _) = full_on(&mut tx, "s").await.unwrap();
    let pending = signals::list_open_content_on(&mut *tx, "s").await.unwrap();
    expected.refresh_pending(pending.into_iter().map(|signal| signal.message).collect());
    tx.commit().await.unwrap();
    let actual = compaction_service::load_with_pending(&pool, "s")
        .await
        .unwrap();
    assert_eq!(actual.pending_ids(), ["before", "after"]);
    assert!(equivalent(&actual, &expected));
}

#[tokio::test]
async fn skips_undecodable_content_before_window() {
    let (_dir, pool) = workspace_pool().await;
    session(&pool, "s").await;
    text(&pool, "summary", "assistant", 1).await;
    row(
        &pool,
        "invalid",
        "assistant",
        2,
        json!([{"type":"unknown"}]),
    )
    .await;
    text(&pool, "boundary", "user", 3).await;
    compaction(&pool, "boundary", 1).await;
    assert!(repository::list_messages(&pool, "s").await.is_err());
    let mut tx = pool.begin().await.unwrap();
    let (actual, path, _) = RunConversation::load_history_on(&mut tx, "s")
        .await
        .unwrap();
    assert_eq!(path, "bounded");
    assert_eq!(actual.messages.len(), 1);
    assert_eq!(actual.messages[0].id, "summary");
}

#[tokio::test]
#[ignore = "requires CLAI_BOUNDED_LOAD_DB"]
async fn compare_bounded_load_read_only() {
    let path = std::env::var_os("CLAI_BOUNDED_LOAD_DB").expect("set CLAI_BOUNDED_LOAD_DB");
    let options = SqliteConnectOptions::new().filename(path).read_only(true);
    let mut conn = SqliteConnection::connect_with(&options).await.unwrap();
    let sessions: Vec<String> = sqlx::query_scalar("SELECT id FROM assistant_sessions")
        .fetch_all(&mut conn)
        .await
        .unwrap();
    let mut paths = BTreeMap::new();
    let (mut skipped, mut mismatches, mut full_rows, mut load_rows) = (0, 0, 0, 0);
    for id in &sessions {
        let mut tx = conn.begin().await.unwrap();
        let Ok((full, rows)) = full_on(&mut tx, id).await else {
            skipped += 1;
            continue;
        };
        full_rows += rows;
        match RunConversation::load_history_on(&mut tx, id).await {
            Ok((mut actual, path, rows)) => {
                actual.count_tokens();
                *paths.entry(path).or_insert(0) += 1;
                load_rows += rows;
                mismatches += usize::from(!equivalent(&actual, &full));
            }
            Err(_) => mismatches += 1,
        }
        tx.commit().await.unwrap();
    }
    println!("sessions={} skipped={skipped} paths={paths:?} mismatches={mismatches} full_rows={full_rows} load_rows={load_rows}",sessions.len());
    assert_eq!(mismatches, 0);
}

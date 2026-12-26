//! Whether a workspace has finished: no live run, and nothing in its
//! database that a run would still pick up.

use crate::assistant::repository;
use crate::assistant::runtime;
use crate::assistant::signals;
use crate::assistant::workspace_tasks_repo;
use crate::db::DbPool;

/// What a workspace database still holds to be done.
#[derive(Debug, PartialEq, Eq)]
pub struct PendingWork {
    /// Runs that have not ended.
    pub run_ids: Vec<String>,
    /// Tasks that have not ended.
    pub task_ids: Vec<String>,
    /// Sessions with input no run has taken yet.
    pub session_ids: Vec<String>,
}

impl PendingWork {
    pub fn is_empty(&self) -> bool {
        self.run_ids.is_empty() && self.task_ids.is_empty() && self.session_ids.is_empty()
    }
}

pub async fn pending_work(pool: &DbPool) -> Result<PendingWork, String> {
    Ok(PendingWork {
        run_ids: repository::workspace_active_run_ids(pool).await?,
        task_ids: workspace_tasks_repo::open_task_ids(pool).await?,
        session_ids: signals::sessions_with_pending(pool).await?,
    })
}

/// Waits until the workspace is quiet: this process has no live run in it
/// and its database has no pending work. Returns the pending work instead
/// when no run is live to do it, so the wait would never end: a signal whose
/// connection is gone, or what a failed dispatch left behind. Nothing is
/// stopped or cleaned up then.
///
/// Work started by something other than the workspace's own runs while this
/// reads the database, such as a user's send, can be reported as left behind.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no host waits for a workspace yet")
)]
pub async fn run_until_quiet(workspace_id: &str, pool: &DbPool) -> Result<PendingWork, String> {
    loop {
        runtime::wait_idle(workspace_id).await;
        let pending = pending_work(pool).await?;
        if pending.is_empty() || runtime::is_idle(workspace_id) {
            return Ok(pending);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::host_tests::deps_without_user;
    use crate::assistant::types::{ContentPart, RunStatus, RunTrigger};
    use crate::assistant::{dispatcher, repository};
    use crate::db::test_support::{insert_task, workspace_pool};

    #[tokio::test]
    async fn pending_work_names_active_runs_open_tasks_and_untaken_input() {
        let (_tmp, pool) = workspace_pool().await;
        assert!(pending_work(&pool).await.unwrap().is_empty());

        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let run = repository::create_run(
            &pool,
            repository::CreateRunParams {
                session_id: session.id.clone(),
                status: RunStatus::Running,
                trigger: RunTrigger::UserMessage,
                connection_id: "conn".into(),
                protocol_id: "openai".into(),
                model_id: "model".into(),
                error: None,
            },
        )
        .await
        .unwrap();
        for (id, status) in [("open", "stopping"), ("ended", "completed")] {
            insert_task(&pool, id, status, None, None).await;
        }
        let waiting = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let text = ContentPart::Text { text: "go".into() };
        repository::create_user_message_with_content(
            &pool,
            waiting.id.clone(),
            vec![text],
            Some("conn"),
        )
        .await
        .unwrap();

        let pending = pending_work(&pool).await.unwrap();
        assert_eq!(
            pending,
            PendingWork {
                run_ids: vec![run.id],
                task_ids: vec!["open".to_string()],
                session_ids: vec![waiting.id],
            }
        );
    }

    /// A message for a connection that is gone can never start a run: the
    /// wait ends at once and says what is left.
    #[tokio::test]
    async fn input_that_no_run_can_take_ends_the_wait() {
        let (_tmp, pool) = workspace_pool().await;
        let mut deps = deps_without_user(pool.clone());
        // Its own workspace: other tests have live runs in theirs.
        deps.workspace_id = "ws-quiet-input".to_string();
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        let text = ContentPart::Text { text: "go".into() };
        let sent = dispatcher::send_message(&deps, &session, vec![text], "gone")
            .await
            .unwrap();
        assert!(sent.queued && sent.run.is_none());

        let wait = run_until_quiet(&deps.workspace_id, &pool);
        let left = tokio::time::timeout(std::time::Duration::from_secs(20), wait)
            .await
            .expect("nothing is running, so there is nothing to wait for")
            .unwrap();
        assert_eq!(left.session_ids, [session.id]);
        assert!(left.run_ids.is_empty() && left.task_ids.is_empty());
    }
}

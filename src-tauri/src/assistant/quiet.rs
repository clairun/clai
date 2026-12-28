//! Whether a workspace has finished: no live run, and nothing in its
//! database that a run would still pick up.

use crate::assistant::engine::AssistantDeps;
use crate::assistant::repository;
use crate::assistant::runtime;
use crate::assistant::tools::workspace_tasks;
use crate::assistant::workspace_tasks_repo;
use crate::db::DbPool;

/// What a workspace database still holds to be done.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PendingWork {
    /// Runs that have not ended.
    pub run_ids: Vec<String>,
    /// Tasks that have not ended.
    pub task_ids: Vec<String>,
    /// Sessions with input no run has taken, except what a stopped task
    /// leaves unread.
    pub session_ids: Vec<String>,
}

impl PendingWork {
    #[cfg_attr(
        not(any(test, target_os = "linux")),
        expect(dead_code, reason = "only `clai exec` waits for a workspace, on Linux")
    )]
    pub fn is_empty(&self) -> bool {
        self.run_ids.is_empty() && self.task_ids.is_empty() && self.session_ids.is_empty()
    }
}

pub async fn pending_work(pool: &DbPool) -> Result<PendingWork, String> {
    Ok(PendingWork {
        run_ids: repository::workspace_active_run_ids(pool).await?,
        task_ids: workspace_tasks_repo::open_task_ids(pool).await?,
        session_ids: workspace_tasks_repo::sessions_with_startable_input(pool, None).await?,
    })
}

/// Waits until the workspace is quiet: this process has no live run in it
/// and its database has no pending work. Returns the pending work instead
/// when no run is live to do it, so the wait would never end: input whose
/// connection is gone, or what a failed dispatch left behind. Nothing is
/// stopped or cleaned up then.
///
/// The answer describes a moment with no live run. Work that something
/// other than the workspace's own runs starts about then, such as a user's
/// send or the resume after a restart, can be reported as left behind.
#[cfg_attr(
    not(any(test, target_os = "linux")),
    expect(dead_code, reason = "only `clai exec` waits for a workspace, on Linux")
)]
pub async fn run_until_quiet(workspace_id: &str, pool: &DbPool) -> Result<PendingWork, String> {
    loop {
        runtime::wait_idle(workspace_id).await;
        let pending = pending_work(pool).await?;
        // A run that started during the read may not be in it.
        if runtime::is_idle(workspace_id) {
            return Ok(pending);
        }
    }
}

/// Stops the workspace until it is quiet: asks every open task to stop, as
/// its Stop button does, cancels every run that has not ended, and looks
/// again a moment later. Once is not enough: a stopped task reports to the
/// session that assigned it, which starts a run for the report, and that
/// run is live before the task's own run has gone.
#[cfg_attr(
    not(any(test, target_os = "linux")),
    expect(dead_code, reason = "only `clai exec` stops a workspace, on Linux")
)]
pub async fn stop_until_quiet(deps: &AssistantDeps) -> Result<(), String> {
    loop {
        let pending = pending_work(&deps.pool).await?;
        if pending.is_empty() && runtime::is_idle(&deps.workspace_id) {
            return Ok(());
        }
        for task_id in &pending.task_ids {
            if let Err(error) = workspace_tasks::stop_task(deps, task_id).await {
                tracing::warn!(task_id, error, "Failed to stop task");
            }
        }
        for run_id in &pending.run_ids {
            runtime::cancel_run(run_id);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::host_tests::deps_without_user;
    use crate::assistant::runtime::LiveRunKey;
    use crate::assistant::signals::{self, NewEvent, SignalKind};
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

    /// A stopped task keeps the results of its own subtasks unread; only a
    /// message sent after the stop resumes it.
    #[tokio::test]
    async fn input_left_on_a_stopped_task_is_not_pending_work() {
        let (_tmp, pool) = workspace_pool().await;
        let session = repository::create_session(&pool, Default::default())
            .await
            .unwrap();
        insert_task(&pool, "task", "stopped", Some(&session.id), None).await;
        let signal = async |kind| {
            let event = NewEvent {
                session_id: &session.id,
                kind,
                text: "text".to_string(),
                origin: Default::default(),
                delivery_key: None,
                connection_id: None,
            };
            let mut conn = pool.acquire().await.unwrap();
            signals::insert_event(&mut conn, event).await.unwrap();
        };

        signal(SignalKind::TaskResult).await;
        assert!(pending_work(&pool).await.unwrap().is_empty());

        signal(SignalKind::AgentMessage).await;
        let pending = pending_work(&pool).await.unwrap();
        assert_eq!(pending.session_ids, [session.id.as_str()]);
    }

    /// A run that starts while the database is read is waited for, also
    /// when the read finds nothing.
    #[tokio::test]
    async fn a_run_that_starts_during_the_read_is_waited_for() {
        const WS: &str = "ws-quiet-read";
        let (_tmp, pool) = workspace_pool().await;
        let first = runtime::register_run(LiveRunKey::new(WS, "first"), "run-1");
        let mut wait = std::pin::pin!(run_until_quiet(WS, &pool));
        assert!(futures::poll!(wait.as_mut()).is_pending());

        // With every connection held, the read cannot finish before the
        // second run is registered.
        let mut held = Vec::new();
        for _ in 0..pool.options().get_max_connections() {
            held.push(pool.acquire().await.unwrap());
        }
        drop(first);
        assert!(futures::poll!(wait.as_mut()).is_pending(), "reading");
        let second = runtime::register_run(LiveRunKey::new(WS, "second"), "run-2");
        drop(held);

        let early = tokio::time::timeout(std::time::Duration::from_millis(200), wait.as_mut());
        assert!(early.await.is_err(), "the second run is live");
        drop(second);
        let left = tokio::time::timeout(std::time::Duration::from_secs(20), wait).await;
        assert!(left.unwrap().unwrap().is_empty());
    }

    /// Stopping stops the open task and cancels the run that has not ended,
    /// and ends once that run has gone too.
    #[tokio::test]
    async fn stopping_stops_open_tasks_and_cancels_runs_until_none_is_live() {
        let (_tmp, pool) = workspace_pool().await;
        let mut deps = deps_without_user(pool.clone());
        deps.workspace_id = "ws-quiet-stop".to_string();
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
        let key = LiveRunKey::new(&deps.workspace_id, &session.id);
        let registration = runtime::register_run(key, &run.id);
        insert_task(&pool, "task", "queued", None, None).await;

        let mut stop = std::pin::pin!(stop_until_quiet(&deps));
        let token = registration.token();
        let cancelled = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            tokio::select! {
                _ = stop.as_mut() => panic!("the run has not ended"),
                () = token.cancelled() => {}
            }
        });
        cancelled.await.expect("the run is cancelled");
        let left = pending_work(&pool).await.unwrap();
        assert!(left.task_ids.is_empty(), "the task is stopped");

        repository::complete_run(&pool, &run.id, RunStatus::Cancelled, None, None)
            .await
            .unwrap();
        let early = tokio::time::timeout(std::time::Duration::from_millis(200), stop.as_mut());
        assert!(early.await.is_err(), "the run is live");
        drop(registration);
        let stopped = tokio::time::timeout(std::time::Duration::from_secs(20), stop).await;
        stopped.unwrap().unwrap();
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

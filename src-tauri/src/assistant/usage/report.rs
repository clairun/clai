//! A report owns one read-only connection and snapshot. No pool initialization.
use super::{now_ms, valid, writer};
use crate::{config::workspace_config::data_path, AppState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteRow},
    Connection, Row, SqliteConnection,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
mod analytics;

type Key = Vec<String>;
#[derive(Debug, Serialize, PartialEq)]
#[serde(tag = "code", rename_all = "camelCase")]
pub(crate) enum Failure {
    InvalidQuery,
    Cancelled,
    TooManyGroups,
    Unavailable,
    UpgradeRequired,
    Timeout,
    Overflow,
}
use Failure::{InvalidQuery, Overflow, Unavailable};
impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        if error
            .as_database_error()
            .is_some_and(|e| e.message().contains("integer overflow"))
        {
            Overflow
        } else {
            Unavailable
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tasks {
    ids: Key,
    descendants: bool,
}
#[derive(Default)]
enum Selection {
    #[default]
    All,
    Standalone,
    Tasks(Tasks),
}
fn selection<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Selection, D::Error> {
    Ok(Option::<Tasks>::deserialize(d)?.map_or(Selection::Standalone, Selection::Tasks))
}
#[derive(Deserialize, Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "camelCase")]
enum Group {
    Task,
    Model,
    Workspace,
    Day,
    Purpose,
    Provider,
    #[serde(skip_deserializing)]
    Status,
}
#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "camelCase")]
enum View {
    TaskLifetime,
    Analytics,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Query {
    request_id: String,
    workspace_ids: Key,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
    #[serde(default, deserialize_with = "selection")]
    task: Selection,
    view: Option<View>,
    model: Option<Key>,
    provider: Option<Key>,
    purpose: Option<String>,
    group_by: Option<Group>,
    // Filters of the analytics view. An absent one means "all".
    models: Option<Vec<Key>>,
    providers: Option<Vec<Key>>,
    purposes: Option<Key>,
    statuses: Option<Key>,
    tasks: Option<analytics::TaskFilter>,
    series: Option<analytics::Series>,
}
fn distinct<T: Eq + std::hash::Hash>(items: &[T]) -> bool {
    (1..=100).contains(&items.len()) && items.iter().collect::<HashSet<_>>().len() == items.len()
}
fn valid_model(key: &[String]) -> bool {
    key.iter().all(|s| valid(s))
        && match key {
            [_, o] => matches!(o.as_str(), "unknown" | "mixed"),
            [_, o, _] => matches!(o.as_str(), "requested" | "reported"),
            _ => false,
        }
}
fn valid_provider(key: &[String]) -> bool {
    matches!(key, [id, t] if valid(id) && matches!(t.as_str(), "api" | "cli"))
}
impl Query {
    fn parse(value: Value) -> Result<Self, Failure> {
        if value
            .as_object()
            .is_none_or(|obj| obj.iter().any(|(k, v)| k != "task" && v.is_null()))
        {
            return Err(InvalidQuery);
        }
        let q: Self = serde_json::from_value(value).map_err(|_| InvalidQuery)?;
        if !valid(&q.request_id) || q.workspace_ids.len() != 1 || !valid(&q.workspace_ids[0]) {
            return Err(InvalidQuery);
        }
        if let Selection::Tasks(t) = &q.task {
            if !distinct(&t.ids) || !t.ids.iter().all(|id| valid(id)) {
                return Err(InvalidQuery);
            }
        }
        let range = match (q.from_ms, q.to_ms) {
            (Some(a), Some(b)) if a >= 0 && a < b && b <= 253402300800000 => Some((a, b)),
            _ => None,
        };
        let grouped = q.model.is_some()
            || q.provider.is_some()
            || q.purpose.is_some()
            || q.group_by.is_some();
        let analytics = q.models.is_some()
            || q.providers.is_some()
            || q.purposes.is_some()
            || q.statuses.is_some()
            || q.tasks.is_some()
            || q.series.is_some();
        let accepted = match q.view {
            Some(View::TaskLifetime) => {
                matches!(&q.task, Selection::Tasks(t) if t.ids.len() == 1)
                    && q.from_ms.is_none()
                    && q.to_ms.is_none()
                    && !grouped
                    && !analytics
            }
            Some(View::Analytics) => {
                matches!(q.task, Selection::All)
                    && !grouped
                    && range.is_some_and(|(from, to)| analytics::valid(&q, from, to))
            }
            None => range.is_some() && q.group_by.is_some() && !analytics,
        };
        if !accepted
            || !q.model.as_ref().is_none_or(|key| valid_model(key))
            || !q.provider.as_ref().is_none_or(|key| valid_provider(key))
            || !matches!(q.purpose.as_deref(), None | Some("chat" | "summary"))
        {
            return Err(InvalidQuery);
        }
        Ok(q)
    }
}

// Long, because users prefer waiting to losing a large report. Nothing else may
// wait for it: cancelling a read stops it at its next progress callback.
const REPORT_BUDGET: Duration = Duration::from_secs(30);
type Request = (String, String);
struct Read {
    path: PathBuf,
    cancel: CancellationToken,
    closed: CancellationToken,
}
#[derive(Default)]
struct Reports {
    active: HashMap<Request, Read>,
    early: VecDeque<(Request, Instant)>,
    deleting: HashSet<PathBuf>,
    unconfirmed: HashSet<PathBuf>,
}
impl Reports {
    // Tauri dispatches the async report on its runtime. The synchronous
    // cancel command can arrive first. IDs are unique per invocation.
    fn take_early(&mut self, key: &Request) -> bool {
        let now = Instant::now();
        self.early.retain(|(_, expiry)| *expiry > now);
        let Some(index) = self.early.iter().position(|(request, _)| request == key) else {
            return false;
        };
        self.early.remove(index).is_some()
    }
}
static REPORTS: LazyLock<Mutex<Reports>> = LazyLock::new(Default::default);

// Keep a completed result cancellable until the command checks access again.
struct Registration(Request);
impl Drop for Registration {
    fn drop(&mut self) {
        if let Ok(mut reports) = REPORTS.lock() {
            if let Some(read) = reports.active.remove(&self.0) {
                if !read.closed.is_cancelled() {
                    reports.unconfirmed.insert(read.path);
                }
            }
        }
    }
}

pub(crate) struct Deletion(PathBuf);
impl Drop for Deletion {
    fn drop(&mut self) {
        if let Ok(mut reports) = REPORTS.lock() {
            reports.deleting.remove(&self.0);
        }
    }
}

// Keep admission closed through the wipe, including any index restoration.
pub(crate) async fn before_delete(root: &Path) -> Result<Deletion, String> {
    let path = data_path(root);
    let pending = {
        let mut reports = REPORTS.lock().map_err(|_| "Usage reports unavailable")?;
        if reports.unconfirmed.contains(&path) {
            return Err(
                "Could not confirm usage database shutdown. Restart before deleting.".into(),
            );
        }
        if !reports.deleting.insert(path.clone()) {
            return Err("Workspace deletion already in progress".into());
        }
        reports
            .active
            .values()
            .filter(|read| read.path == path)
            .map(|read| {
                read.cancel.cancel();
                read.closed.clone()
            })
            .collect::<Vec<_>>()
    };
    let guard = Deletion(path);
    tokio::time::timeout(Duration::from_secs(5), async {
        for closed in pending {
            closed.cancelled().await;
        }
    })
    .await
    .map_err(|_| "Usage reports still open. No files deleted. Retry or restart the app.")?;
    Ok(guard)
}

pub(crate) fn cancel(window: &str, id: String) {
    if !valid(&id) {
        return;
    }
    let key = (window.into(), id);
    if let Ok(mut reports) = REPORTS.lock() {
        if let Some(read) = reports.active.get(&key) {
            read.cancel.cancel();
        } else {
            reports.take_early(&key);
            if reports.early.len() >= 256 {
                reports.early.pop_front();
            }
            reports
                .early
                .push_back((key, Instant::now() + REPORT_BUDGET));
        }
    }
}

#[cfg(test)]
tokio::task_local! { pub(crate) static HOLD_READ: (CancellationToken, CancellationToken); }

fn check_read(token: &CancellationToken, deadline: Instant) -> Result<(), Failure> {
    if token.is_cancelled() {
        return Err(Failure::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(Failure::Timeout);
    }
    Ok(())
}

#[derive(Serialize)]
pub(crate) struct Workspace {
    id: String,
    title: String,
}

// The picker must not initialize databases for unselected workspaces.
pub(crate) fn workspaces(state: &AppState) -> Result<Vec<Workspace>, Failure> {
    let locators = state
        .workspace_index
        .read()
        .map_err(|_| Unavailable)?
        .locators_sorted();
    Ok(locators
        .into_iter()
        .map(|locator| Workspace {
            id: locator.id,
            title: locator.title,
        })
        .collect())
}

fn register(
    state: &AppState,
    id: &str,
    key: &Request,
    token: &CancellationToken,
    closed: &CancellationToken,
) -> Result<crate::workspace_index::WorkspaceLocator, Failure> {
    // Resolve access and register together so a completed deletion cannot
    // be followed by a late open using a stale locator.
    let index = state.workspace_index.read().map_err(|_| Unavailable)?;
    let location = index.locator(id).ok_or(Unavailable)?;
    let path = data_path(&location.root_path);
    let mut reports = REPORTS.lock().map_err(|_| Unavailable)?;
    if reports.deleting.contains(&path) {
        return Err(Unavailable);
    }
    if reports.active.contains_key(key) {
        return Err(InvalidQuery);
    }
    if reports.take_early(key) {
        return Err(Failure::Cancelled);
    }
    reports.active.insert(
        key.clone(),
        Read {
            path,
            cancel: token.clone(),
            closed: closed.clone(),
        },
    );
    Ok(location)
}

async fn provider_names(
    state: &AppState,
    token: &CancellationToken,
    deadline: Instant,
) -> Result<Names, Failure> {
    // A cancelled spawn_blocking task can still be waiting on the config
    // mutex. Keep its permit until the worker itself exits.
    static LOOKUP: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let names = async {
        let permit = LOOKUP.acquire().await.map_err(|_| Unavailable)?;
        check_read(token, deadline)?;
        let config = state.config_manager.clone();
        let stop = token.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let config = config.lock().map_err(|_| Unavailable)?;
            check_read(&stop, deadline)?;
            Ok::<Names, Failure>(
                config
                    .get_provider_connections()
                    .into_iter()
                    .map(|p| (p.id, p.name))
                    .collect(),
            )
        })
        .await
        .map_err(|_| Unavailable)?
    };
    tokio::select! {
        biased;
        () = token.cancelled() => Err(Failure::Cancelled),
        result = tokio::time::timeout_at(deadline.into(), names) => {
            result.map_err(|_| Failure::Timeout)?
        }
    }
}

pub(crate) async fn load(state: &AppState, window: &str, value: Value) -> Result<Value, Failure> {
    let q = Query::parse(value)?;
    let key = (window.to_owned(), q.request_id.clone());
    let token = CancellationToken::new();
    let closed = CancellationToken::new();
    let id = q.workspace_ids[0].clone();
    let location = register(state, &id, &key, &token, &closed)?;
    let deadline = Instant::now() + REPORT_BUDGET;
    let registration = Registration(key);
    let _cancel_on_drop = token.clone().drop_guard();
    // No SQLite worker exists until the open starts. A cancelled config
    // lookup must release the deletion barrier without requiring shutdown.
    let unopened = closed.drop_guard();
    let providers = if q.view == Some(View::TaskLifetime) {
        Names::new()
    } else {
        provider_names(state, &token, deadline).await?
    };
    check_read(&token, deadline)?;
    if state.workspace_root(&id).as_ref() != Some(&location.root_path) {
        return Err(Unavailable);
    }
    let stop = token.clone();
    let path = data_path(&location.root_path);
    let title = location.title;
    #[cfg(test)]
    let hold = HOLD_READ.try_with(Clone::clone).ok();
    // Dropping a SQLx future only disconnects the worker. Keep ownership
    // through connect and explicit shutdown even if the command disappears.
    let work = tokio::spawn(async move {
        let options = SqliteConnectOptions::new()
            .filename(&path)
            .read_only(true)
            .busy_timeout(Duration::from_millis(100));
        if let Err(failure) = check_read(&stop, deadline) {
            drop(unopened);
            return Ok((registration, Err(failure)));
        }
        let closed = unopened.disarm();
        let result = match SqliteConnection::connect_with(&options).await {
            // SQLITE_CANTOPEN releases its handle inside establish. Other
            // failures can come from SQLx setup PRAGMAs after starting the
            // worker, without giving us a connection to close. Fail closed.
            Err(error)
                if error.as_database_error().and_then(|e| e.code()).as_deref() == Some("14") =>
            {
                Err(Unavailable)
            }
            Err(error) => return Err(error.into()),
            Ok(mut db) => {
                #[cfg(test)]
                if let Some((opened, release)) = hold {
                    opened.cancel();
                    release.cancelled().await;
                }
                let result = async {
                    check_read(&stop, deadline)?;
                    db.lock_handle()
                        .await?
                        .set_progress_handler(10000, move || check_read(&stop, deadline).is_ok());
                    let mut tx = db.begin().await?;
                    let mut result = snapshot(&mut tx, &q, &title, &providers).await?;
                    tx.commit().await?;
                    result["writeLossPossible"] = json!(writer::loss(&path));
                    Ok::<_, Failure>(result)
                }
                .await;
                // No acknowledgement means deletion must continue to fail closed.
                db.close().await?;
                result
            }
        };
        closed.cancel();
        Ok::<_, Failure>((registration, result))
    });
    let reply = tokio::select! {
        biased;
        () = token.cancelled() => return Err(Failure::Cancelled),
        result = tokio::time::timeout_at(deadline.into(), work) => result.map_err(|_| Failure::Timeout)?,
    };
    let (_registration, result) = reply.map_err(|_| Unavailable)??;
    if state.workspace_root(&id).as_ref() != Some(&location.root_path) {
        return Err(Unavailable);
    }
    check_read(&token, deadline)?;
    result
}

const MODEL: &str = "CASE origin
    WHEN 'reported' THEN json_array(protocol_id, origin, reported_model)
    WHEN 'requested' THEN json_array(protocol_id, origin, requested_model)
    ELSE json_array(protocol_id, origin) END";
const PROVIDER: &str = "json_array(connection_id,transport)";
const PURPOSE: &str = "CASE WHEN purpose='chat' THEN 'chat' ELSE 'summary' END";
const STATUS: &str = "coalesce(gap,'counted')";
const RANGE: &str = "received_ms>=?1 AND received_ms<?2";
// The recursive step from the tasks in `tree` to their subtasks.
const SUBTASKS: &str =
    " UNION SELECT w.id FROM workspace_tasks w JOIN tree ON w.parent_task_id=tree.id";
// Read back by `Counts::read`, in this order.
const COUNTS: &str = "count(input), sum(input), sum(output),
    count(cache_read), sum(cache_read), count(cache_write), sum(cache_write),
    count(reasoning), sum(reasoning), count(partial_input), sum(partial_input),
    count(partial_output), sum(partial_output),
    count(*) FILTER(WHERE gap='unsupported'), count(*) FILTER(WHERE gap='absent'),
    count(*) FILTER(WHERE gap='interrupted'), count(*) FILTER(WHERE gap='ambiguous'),
    count(*) FILTER(WHERE gap='invalid'), count(*) FILTER(WHERE gap='partial')";
fn expression(group: Option<Group>) -> String {
    match group {
        Some(Group::Task) => {
            "CASE WHEN task_id IS NULL THEN json_array(?3) ELSE json_array(?3,task_id) END".into()
        }
        Some(Group::Workspace) => "json_array(?3)".into(),
        Some(Group::Model) => MODEL.into(),
        Some(Group::Provider) => PROVIDER.into(),
        Some(Group::Purpose) => format!("json_array({PURPOSE})"),
        Some(Group::Status) => format!("json_array({STATUS})"),
        Some(Group::Day) => "json_array(date(received_ms/1000,'unixepoch'))".into(),
        None => "'[]'".into(),
    }
}

// Split by purpose inside each group so the header and table share one scan.
async fn aggregate(db: &mut SqliteConnection, q: &Query) -> Result<Vec<SqliteRow>, Failure> {
    let mut filters = Vec::new();
    let mut params = Vec::new();
    if q.view.is_none() {
        filters.push(RANGE.to_owned());
    }
    match &q.task {
        Selection::All => {}
        Selection::Standalone => filters.push("task_id IS NULL".into()),
        Selection::Tasks(t) => {
            let descendants = if t.descendants { SUBTASKS } else { "" };
            filters.push(format!(
                "task_id IN (WITH RECURSIVE tree(id) AS (
                    SELECT id FROM workspace_tasks WHERE id IN (SELECT value FROM json_each(?{}))
                    {descendants}
                ) SELECT id FROM tree)",
                4 + params.len()
            ));
            params.push(json!(t.ids).to_string());
        }
    }
    for (expr, key) in [(MODEL, &q.model), (PROVIDER, &q.provider)] {
        if let Some(key) = key {
            filters.push(format!("{expr}=?{}", 4 + params.len()));
            params.push(json!(key).to_string());
        }
    }
    if let Some(purpose) = &q.purpose {
        filters.push(format!("{PURPOSE}=?{}", 4 + params.len()));
        params.push(purpose.clone());
    }
    // Two purposes per bucket at most, so a 1001st row proves overflow.
    let sql = format!(
        "SELECT {} AS bucket, {PURPOSE} AS kind, {COUNTS}
         FROM assistant_usage WHERE {} GROUP BY bucket, kind LIMIT 1001",
        expression(q.group_by),
        filters.join(" AND ")
    );
    let mut query = sqlx::query(&sql).bind(q.from_ms).bind(q.to_ms);
    // Numbered slots 1..3 are reserved even when some filters are absent.
    if !params.is_empty() || matches!(q.group_by, Some(Group::Task | Group::Workspace)) {
        query = query.bind(&q.workspace_ids[0]);
    }
    for p in params {
        query = query.bind(p);
    }
    Ok(query.fetch_all(db).await?)
}

const GAPS: [&str; 6] = [
    "unsupported",
    "absent",
    "interrupted",
    "ambiguous",
    "invalid",
    "partial",
];
const DETAILS: [&str; 5] = [
    "cacheRead",
    "cacheWrite",
    "reasoning",
    "partialInput",
    "partialOutput",
];
#[derive(Default)]
struct Counts {
    counted: i64,
    input: i64,
    output: i64,
    details: [(i64, i64); 5],
    gaps: [i64; 6],
}
fn add(value: &mut i64, n: i64) -> Result<(), Failure> {
    *value = value.checked_add(n).ok_or(Overflow)?;
    Ok(())
}
impl Counts {
    // `first` is the position of the `COUNTS` columns in the row.
    fn read(row: &SqliteRow, first: usize) -> Result<Self, Failure> {
        let mut column = first;
        let mut next = || -> Result<i64, Failure> {
            let n = row.try_get::<Option<i64>, _>(column)?;
            column += 1;
            Ok(n.unwrap_or_default())
        };
        let mut counts = Self {
            counted: next()?,
            input: next()?,
            output: next()?,
            ..Self::default()
        };
        for (n, sum) in &mut counts.details {
            *n = next()?;
            *sum = next()?;
        }
        for n in &mut counts.gaps {
            *n = next()?;
        }
        Ok(counts)
    }
    fn add(&mut self, other: &Self) -> Result<(), Failure> {
        add(&mut self.counted, other.counted)?;
        add(&mut self.input, other.input)?;
        add(&mut self.output, other.output)?;
        self.input.checked_add(self.output).ok_or(Overflow)?;
        for ((n, sum), (other_n, other_sum)) in self.details.iter_mut().zip(other.details) {
            add(n, other_n)?;
            add(sum, other_sum)?;
        }
        for (n, other) in self.gaps.iter_mut().zip(other.gaps) {
            add(n, other)?;
        }
        Ok(())
    }
    fn observations(&self) -> i64 {
        self.counted + self.gaps.iter().sum::<i64>()
    }
    fn total(&self) -> Option<i64> {
        (self.counted > 0).then_some(self.input + self.output)
    }
    fn missing(&self) -> String {
        self.gaps.iter().sum::<i64>().to_string()
    }
    fn value(&self) -> Value {
        let measured = |n: i64| (self.counted > 0).then(|| n.to_string());
        let mut result = json!({
            "input": measured(self.input), "output": measured(self.output),
            "total": self.total().map(|v| v.to_string()),
            "counted": self.counted.to_string(), "missing": self.missing()
        });
        for (key, (n, sum)) in DETAILS.into_iter().zip(self.details) {
            if n > 0 {
                result[key] = json!({"value":sum.to_string(),"reporters":n.to_string()});
            }
        }
        for (key, n) in GAPS.into_iter().zip(self.gaps) {
            if n > 0 {
                result["gaps"][key] = json!(n.to_string());
            }
        }
        result
    }
}

const STANDALONE: &str = "Workspace chat (no task)";
type Names = HashMap<String, String>;
type TasksById = BTreeMap<String, (String, Option<String>)>;
#[derive(Default)]
struct Labels {
    tasks: TasksById,
    models: Vec<Key>,
    providers: Vec<Key>,
    task_collisions: HashSet<String>,
    model_collisions: HashSet<String>,
    origin_collisions: HashSet<String>,
    provider_collisions: HashSet<String>,
}
fn provider_name(key: &[String], providers: &Names) -> String {
    format!(
        "{} ({})",
        providers.get(&key[0]).unwrap_or(&key[0]),
        key[1].to_uppercase()
    )
}
fn model_name(key: &[String]) -> String {
    match key[1].as_str() {
        "reported" => key[2].clone(),
        "requested" => format!("{} (requested)", key[2]),
        "mixed" => "Mixed models".into(),
        _ => "Unknown model".into(),
    }
}
fn status_name(status: &str) -> &str {
    match status {
        "counted" => "With counts",
        "unsupported" => "Unsupported",
        "absent" => "Not reported",
        "invalid" => "Invalid",
        "interrupted" => "Interrupted",
        "ambiguous" => "Ambiguous",
        "partial" => "Partly reported",
        other => other,
    }
}
// Match the workspace selector's JavaScript trim and whitespace collapse.
fn visible(text: &str) -> String {
    text.split(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
// A selector and a row may repeat the same key. Only distinct identities
// sharing a display name need a suffix.
fn collisions<'a>(entries: impl Iterator<Item = (String, &'a str)>) -> HashSet<String> {
    let mut seen = HashMap::new();
    let mut duplicates = HashSet::new();
    for (name, id) in entries {
        let name = visible(&name);
        if seen.insert(name.clone(), id).is_some_and(|old| old != id) {
            duplicates.insert(name);
        }
    }
    duplicates
}
impl Labels {
    async fn for_range(
        db: &mut SqliteConnection,
        q: &Query,
        grouped: &BTreeMap<Key, Counts>,
        providers: &Names,
    ) -> Result<Self, Failure> {
        let mut labels = Self::default();
        // A displayed task beyond the 501 selector entries must still be
        // distinguished from a deleted task. Seed all 501 choices + 500 rows
        // before following parents. Each path includes at most MAX_TASK_DEPTH
        // nodes, including its root.
        // UNION breaks cycles. Incomplete paths fall back to the task ID.
        let roots: Vec<_> = grouped
            .keys()
            .filter(|_| q.group_by == Some(Group::Task))
            .filter_map(|key| key.get(1))
            .collect();
        let sql = format!(
            "WITH RECURSIVE ancestors(id) AS (
                SELECT DISTINCT task_id FROM assistant_usage WHERE {RANGE} AND task_id IS NOT NULL
                UNION SELECT t.parent_task_id FROM workspace_tasks t JOIN ancestors a ON t.id=a.id
                WHERE t.parent_task_id IS NOT NULL
             ), choices AS (
                SELECT t.id FROM ancestors a JOIN workspace_tasks t ON t.id=a.id
                ORDER BY t.id LIMIT 501
             ), paths(id) AS (
                SELECT id FROM choices UNION SELECT value FROM json_each(?3)
                UNION SELECT t.parent_task_id FROM workspace_tasks t JOIN paths p ON t.id=p.id
                WHERE t.parent_task_id IS NOT NULL
                LIMIT ?4
             ) SELECT id, title, parent_task_id FROM workspace_tasks WHERE id IN paths"
        );
        let tasks: Vec<(String, String, Option<String>)> = sqlx::query_as(&sql)
            .bind(q.from_ms)
            .bind(q.to_ms)
            .bind(json!(roots).to_string())
            .bind((501 + 500) * crate::assistant::workspace_tasks_repo::MAX_TASK_DEPTH)
            .fetch_all(&mut *db)
            .await?;
        for (id, title, parent) in tasks {
            labels.tasks.insert(id, (title, parent));
        }
        for (expr, keys) in [
            (MODEL, &mut labels.models),
            (PROVIDER, &mut labels.providers),
        ] {
            let sql = format!(
                "SELECT DISTINCT {expr} FROM assistant_usage WHERE {RANGE} ORDER BY 1 LIMIT 501"
            );
            let rows: Vec<String> = sqlx::query_scalar(&sql)
                .bind(q.from_ms)
                .bind(q.to_ms)
                .fetch_all(&mut *db)
                .await?;
            for row in rows {
                keys.push(serde_json::from_str(&row).map_err(|_| Unavailable)?);
            }
        }
        // Deleted tasks appear in results but not in the live task selector.
        let deleted = roots
            .into_iter()
            .filter(|id| !labels.tasks.contains_key(*id));
        let ids: Vec<String> = labels.tasks.keys().chain(deleted).cloned().collect();
        let displayed = |group| -> Vec<Key> {
            grouped
                .keys()
                .filter(|_| q.group_by == Some(group))
                .cloned()
                .collect()
        };
        let models = [labels.models.clone(), displayed(Group::Model)].concat();
        let connections = [labels.providers.clone(), displayed(Group::Provider)].concat();
        labels.find_collisions(&ids, &models, &connections, providers);
        Ok(labels)
    }
    fn find_collisions(
        &mut self,
        tasks: &[String],
        models: &[Key],
        providers: &[Key],
        names: &Names,
    ) {
        self.task_collisions = collisions(tasks.iter().map(|id| (self.task_path(id), id.as_str())));
        // Settings prepends both task options regardless of the rows returned.
        self.task_collisions.insert("All tasks".into());
        self.task_collisions.insert(STANDALONE.into());
        let models = models.iter().map(|key| (model_name(key), key));
        self.model_collisions =
            collisions(models.clone().map(|(name, key)| (name, key[0].as_str())));
        self.origin_collisions = collisions(models.map(|(name, key)| (name, key[1].as_str())));
        // A reported model can match the built-in option verbatim. Provider
        // labels always include the transport.
        self.model_collisions.insert("All".into());
        self.provider_collisions = collisions(
            providers
                .iter()
                .map(|key| (provider_name(key, names), key[0].as_str())),
        );
    }
    fn task_path(&self, id: &str) -> String {
        let mut seen = HashSet::new();
        let mut path = Vec::new();
        let mut next = Some(id);
        while let Some(current) = next {
            if !seen.insert(current) {
                return id.into();
            }
            let Some((title, parent)) = self.tasks.get(current) else {
                return if current == id {
                    format!("{id} (deleted)")
                } else {
                    id.into()
                };
            };
            path.push(title.as_str());
            next = parent.as_deref();
        }
        path.reverse();
        path.join(" › ")
    }
    fn label(&self, group: Group, key: &[String], title: &str, providers: &Names) -> String {
        match group {
            Group::Workspace => title.into(),
            Group::Day => key[0].clone(),
            Group::Purpose => if key[0] == "chat" { "Chat" } else { "Summary" }.into(),
            Group::Status => status_name(&key[0]).into(),
            Group::Task => {
                let Some(id) = key.get(1) else {
                    return STANDALONE.into();
                };
                let path = self.task_path(id);
                if self.tasks.contains_key(id) && self.task_collisions.contains(&visible(&path)) {
                    format!("{path} · {id}")
                } else {
                    path
                }
            }
            Group::Provider | Group::Model => {
                let (name, duplicates) = if group == Group::Provider {
                    (provider_name(key, providers), &self.provider_collisions)
                } else {
                    (model_name(key), &self.model_collisions)
                };
                let display = visible(&name);
                let suffix = duplicates.contains(&display);
                let mut label = if group == Group::Model
                    && key[1] == "reported"
                    && self.origin_collisions.contains(&display)
                {
                    format!("{name} (reported)")
                } else {
                    name
                };
                if suffix {
                    label.push_str(" · ");
                    label.push_str(&key[0]);
                }
                label
            }
        }
    }
    fn options(
        &self,
        q: &Query,
        grouped: &BTreeMap<Key, Counts>,
        providers: &Names,
    ) -> (Value, BTreeMap<Key, String>) {
        let tasks: Vec<Key> = self
            .tasks
            .keys()
            .take(501)
            .map(|id| vec![q.workspace_ids[0].clone(), id.clone()])
            .collect();
        let mut options = json!({});
        let mut rows = BTreeMap::new();
        for (group, field, keys) in [
            (Group::Task, "tasks", &tasks),
            (Group::Model, "models", &self.models),
            (Group::Provider, "providers", &self.providers),
        ] {
            let displayed = grouped.keys().filter(|_| q.group_by == Some(group));
            let mut names: BTreeMap<_, _> = keys
                .iter()
                .chain(displayed)
                .map(|key| (key.clone(), self.label(group, key, "", providers)))
                .collect();
            distinguish_final_labels(&mut names);
            options[field] = Value::Array(
                keys.iter()
                    .map(|key| json!({"key":key,"label":names[key]}))
                    .collect(),
            );
            if q.group_by == Some(group) {
                rows = names;
            }
        }
        (options, rows)
    }
}

// A literal title can itself equal a generated label. Reserve every original
// label first. Each rejected number consumes a different reserved name, so
// the whole set takes at most twice its size in probes.
fn distinguish_final_labels(names: &mut BTreeMap<Key, String>) {
    let mut reserved = HashSet::new();
    let mut repeated = HashSet::new();
    for name in names.values() {
        let name = visible(name);
        if !reserved.insert(name.clone()) {
            repeated.insert(name);
        }
    }
    let mut number = 0;
    for name in names
        .values_mut()
        .filter(|name| repeated.contains(&visible(name)))
    {
        loop {
            number += 1;
            let candidate = format!("{name} · #{number}");
            if !reserved.contains(&visible(&candidate)) {
                *name = candidate;
                break;
            }
        }
    }
}
async fn snapshot(
    db: &mut SqliteConnection,
    q: &Query,
    title: &str,
    providers: &Names,
) -> Result<Value, Failure> {
    let read_ms = now_ms();
    let has_usage: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='assistant_usage')",
    )
    .fetch_one(&mut *db)
    .await?;
    if !has_usage {
        return Err(Failure::UpgradeRequired);
    }
    if q.view == Some(View::Analytics) {
        return analytics::snapshot(db, q, providers, read_ms).await;
    }
    let rows = aggregate(db, q).await?;
    let mut all = Counts::default();
    let mut chat = Counts::default();
    let mut summaries = Counts::default();
    let mut grouped = BTreeMap::<Key, Counts>::new();
    for row in rows {
        let counts = Counts::read(&row, 2)?;
        all.add(&counts)?;
        if row.try_get::<&str, _>(1)? == "chat" {
            chat.add(&counts)?;
        } else {
            summaries.add(&counts)?;
        }
        if q.group_by.is_some() {
            let key = serde_json::from_str(row.try_get(0)?).map_err(|_| Unavailable)?;
            grouped.entry(key).or_default().add(&counts)?;
            if grouped.len() > 500 {
                return Err(Failure::TooManyGroups);
            }
        }
    }
    let mut groups = Vec::new();
    let mut options = json!({"tasks":[],"models":[],"providers":[]});
    if let Some(group) = q.group_by {
        let labels = Labels::for_range(db, q, &grouped, providers).await?;
        let (choices, mut names) = labels.options(q, &grouped, providers);
        options = choices;
        let mut sorted: Vec<_> = grouped.into_iter().collect();
        sorted.sort_by(|(ka, a), (kb, b)| b.total().cmp(&a.total()).then_with(|| ka.cmp(kb)));
        for (key, counts) in sorted {
            let label = names
                .remove(&key)
                .unwrap_or_else(|| labels.label(group, &key, title, providers));
            groups.push(json!({"key":key,"label":label,"counts":counts.value()}));
        }
    }
    let id = &q.workspace_ids[0];
    Ok(json!({
        "requestId": q.request_id, "counts": all.value(), "groups": groups,
        "sources": [{"id": id, "status": "ok", "readMs": read_ms}],
        "writeLossPossible": false,
        "chat": chat.total().map(|n| n.to_string()),
        "summaries": summaries.total().map(|n| n.to_string()),
        "chatMissing": chat.missing(), "summaryMissing": summaries.missing(),
        "options": options
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::test_support::{insert_task, workspace_pool};

    fn lifetime(expand: bool) -> Value {
        json!({"requestId":"q","workspaceIds":["A"],"task":{"ids":["Parent"],"descendants":expand},"view":"taskLifetime"})
    }
    fn settings() -> Value {
        json!({"requestId":"q","workspaceIds":["A"],"fromMs":10,"toMs":14,"groupBy":"task"})
    }
    fn analytics() -> Value {
        json!({"requestId":"q","workspaceIds":["A"],"view":"analytics","fromMs":10,"toMs":14})
    }
    async fn report(db: &mut SqliteConnection, query: Value) -> Value {
        snapshot(db, &Query::parse(query).unwrap(), "A", &Names::new())
            .await
            .unwrap()
    }
    async fn report_state() -> (tempfile::TempDir, AppState) {
        let (root, pool) = workspace_pool().await;
        pool.close().await;
        let missing = root.path().join("unavailable");
        let mut index = crate::WorkspaceIndex::default();
        for (id, path, updated) in [("A", root.path().to_owned(), 2), ("B", missing.clone(), 1)] {
            index.insert_config(
                path,
                &crate::config::WorkspaceConfig::new(
                    id.into(),
                    "Select workspace".into(),
                    updated,
                    "manager".into(),
                ),
            );
        }
        let config = crate::ConfigManager::new_for_tests(
            Default::default(),
            root.path().join("config.json"),
        );
        let state = AppState::new_for_tests(config, index).unwrap();
        (root, state)
    }

    #[tokio::test]
    async fn usage_cancellation_before_dispatch_or_during_config_skips_sqlite() {
        use futures::FutureExt;
        let (root, state) = report_state().await;
        let opened = CancellationToken::new();
        let release = CancellationToken::new();
        release.cancel();
        let window = "usage-cancel";
        let read = || {
            HOLD_READ.scope(
                (opened.clone(), release.clone()),
                load(&state, window, settings()),
            )
        };

        let early = read();
        cancel(window, "q".into());
        load(&state, "other-window", settings()).await.unwrap();
        assert_eq!(early.await, Err(Failure::Cancelled));

        {
            // Poll synchronously with the lock held. Cancellation must finish
            // before the blocking config lookup is allowed to return.
            let _lock = state.config_manager.lock().unwrap();
            let owners = std::sync::Arc::strong_count(&state.config_manager);
            for _ in 0..64 {
                let mut waiting = Box::pin(read());
                assert!(waiting.as_mut().now_or_never().is_none());
                assert_eq!(read().now_or_never(), Some(Err(InvalidQuery)));
                cancel(window, "q".into());
                assert_eq!(
                    waiting.as_mut().now_or_never(),
                    Some(Err(Failure::Cancelled))
                );
                // Each detached worker retains its own config handle.
                assert!(std::sync::Arc::strong_count(&state.config_manager) <= owners + 1);
            }
        }
        drop(before_delete(root.path()).await.unwrap());
        assert!(!opened.is_cancelled());
        load(&state, window, settings()).await.unwrap();
    }

    #[tokio::test]
    async fn usage_analytics_names_connections_and_can_be_cancelled() {
        let (root, state) = report_state().await;
        let connection = json!({"id":"c1","name":"Personal","authMode":"developer_api_key","secretRef":"",
            "modelId":"m","enabled":true,"createdAt":0,"updatedAt":0});
        state
            .config_manager
            .lock()
            .unwrap()
            .add_provider_connection(serde_json::from_value(connection).unwrap())
            .unwrap();
        let mut query = analytics();
        query["providers"] = json!([["c1", "api"]]);
        let window = "usage-analytics";
        let named = load(&state, window, query.clone()).await.unwrap();
        assert_eq!(
            named["facets"]["provider"]["values"][0]["label"],
            "Personal (API)"
        );

        let opened = CancellationToken::new();
        let release = CancellationToken::new();
        let read = HOLD_READ.scope(
            (opened.clone(), release.clone()),
            load(&state, window, query),
        );
        let stop = async {
            opened.cancelled().await;
            cancel(window, "q".into());
        };
        let (result, ()) = tokio::join!(read, stop);
        assert_eq!(result, Err(Failure::Cancelled));
        release.cancel();
        drop(before_delete(root.path()).await.unwrap());
    }

    #[tokio::test]
    async fn usage_picker_and_report_leave_unselected_workspace_cold() {
        let (root, state) = report_state().await;
        let missing = root.path().join("unavailable");
        assert_eq!(
            json!(workspaces(&state).unwrap()),
            json!([
                {"id":"A","title":"Select workspace"}, {"id":"B","title":"Select workspace"}
            ])
        );
        let result = load(&state, "usage-picker", settings()).await.unwrap();
        assert_eq!(result["sources"][0]["id"], "A");
        assert!(state.workspace_index.read().unwrap().pool("B").is_none());
        assert!(!missing.exists());
    }

    #[test]
    fn usage_progress_reports_timeout_unless_cancelled() {
        let token = CancellationToken::new();
        let deadline = Instant::now();
        assert_eq!(check_read(&token, deadline), Err(Failure::Timeout));
        assert_eq!(json!(Failure::Timeout), json!({"code":"timeout"}));
        token.cancel();
        assert_eq!(check_read(&token, deadline), Err(Failure::Cancelled));
    }

    #[tokio::test]
    async fn usage_missing_table_requires_upgrade_on_read_only_connection() {
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        sqlx::query("PRAGMA query_only=ON")
            .execute(&mut db)
            .await
            .unwrap();
        for query in [settings(), lifetime(true), analytics()] {
            let error = snapshot(&mut db, &Query::parse(query).unwrap(), "A", &Names::new())
                .await
                .unwrap_err();
            assert_eq!(json!(error), json!({"code":"upgradeRequired"}));
        }
    }

    #[test]
    fn usage_query_rejects_mixed_views_or_invalid_scope() {
        for (mut query, field, value) in [
            (lifetime(false), "fromMs", json!(0)),
            (lifetime(false), "task", Value::Null),
            (settings(), "workspaceIds", json!(["A", "B"])),
            (settings(), "toMs", json!(10)),
            (settings(), "model", json!(["api", "unknown", "name"])),
            (
                settings(),
                "task",
                json!({"ids":["t","t"],"descendants":true}),
            ),
        ] {
            query[field] = value;
            assert!(matches!(Query::parse(query), Err(InvalidQuery)));
        }
        assert_eq!(json!(InvalidQuery), json!({"code":"invalidQuery"}));
    }
    #[tokio::test]
    async fn usage_lifetime_still_counts_every_descendant_above_the_settings_limit() {
        let (_tmp, pool) = workspace_pool().await;
        insert_task(&pool, "Parent", "completed", None, None).await;
        let mut db = pool.acquire().await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('S','{}',0,0);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<501)
             INSERT INTO workspace_tasks(id,assigned_to_workspace_agent_id,assigned_agent_definition_id,
                title,instructions,status,parent_task_id,created_at,updated_at)
             SELECT 't'||i,'a','a','task','work','completed','Parent',0,0 FROM n;
             INSERT INTO assistant_usage(attempt_id,unit_id,session_id,task_id,received_ms,purpose,
                transport,connection_id,protocol_id,origin,scope,outcome,input,output)
             SELECT id,'all','S',id,10,'chat','api','c','api1','unknown','request','ok',1,0
             FROM workspace_tasks WHERE parent_task_id='Parent';"
        ).execute(&mut *db).await.unwrap();
        let q = Query::parse(settings()).unwrap();
        assert_eq!(
            snapshot(&mut db, &q, "A", &Names::new()).await,
            Err(Failure::TooManyGroups)
        );
        let mut day = settings();
        day["groupBy"] = json!("day");
        let table = report(&mut db, day).await;
        assert_eq!(table["options"]["tasks"].as_array().unwrap().len(), 501);
        assert_eq!(table["groups"][0]["key"], json!(["1970-01-01"]));
        let mut selected = settings();
        selected["task"] = json!({"ids":["t99"],"descendants":false});
        let outside = report(&mut db, selected).await;
        assert_eq!(outside["groups"][0]["label"], "Title › task · t99");
        assert_eq!(outside["options"]["tasks"][0]["label"], "Title");
        assert_eq!(
            outside["options"]["tasks"][1],
            json!({"key":["A","t1"],"label":"Title › task · t1"})
        );
        assert_eq!(outside["options"]["tasks"].as_array().unwrap().len(), 501);
        assert_eq!(
            report(&mut db, lifetime(true)).await["counts"]["total"],
            "501"
        );
        insert_task(&pool, "zz", "completed", None, None).await;
        sqlx::raw_sql(
            "UPDATE workspace_tasks SET title='Outside' WHERE id='zz';
            UPDATE workspace_tasks SET parent_task_id='zz' WHERE id='t99';",
        )
        .execute(&mut *db)
        .await
        .unwrap();
        let mut selected = settings();
        selected["task"] = json!({"ids":["t99"],"descendants":false});
        let outside = report(&mut db, selected).await;
        assert_eq!(outside["groups"][0]["label"], "Outside › task");
        assert_eq!(outside["options"]["tasks"].as_array().unwrap().len(), 501);
    }

    #[tokio::test]
    async fn usage_selector_resolves_all_501_disjoint_four_level_paths() {
        let (_tmp, pool) = workspace_pool().await;
        let mut db = pool.acquire().await.unwrap();
        sqlx::raw_sql("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('S','{}',0,0);
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<501),
            levels(d) AS (VALUES(0),(1),(2),(3))
            INSERT INTO workspace_tasks(id,assigned_to_workspace_agent_id,assigned_agent_definition_id,
                title,instructions,status,parent_task_id,depth,created_at,updated_at)
            SELECT (3-d)||'-'||i,'a','a',d||'-'||i,'work','completed',
                CASE WHEN d>0 THEN (4-d)||'-'||i END,d,0,0 FROM n CROSS JOIN levels;
            INSERT INTO assistant_usage(attempt_id,unit_id,session_id,task_id,received_ms,purpose,
                transport,connection_id,protocol_id,origin,scope,outcome,input,output)
            SELECT id,'all','S',id,10,'chat','api','c','api1','unknown','request','ok',1,0
            FROM workspace_tasks WHERE depth=3;").execute(&mut *db).await.unwrap();
        let mut query = settings();
        query["groupBy"] = json!("day");
        let table = report(&mut db, query).await;
        let tasks = table["options"]["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 501);
        for task in tasks {
            let id = task["key"][1].as_str().unwrap().strip_prefix("0-").unwrap();
            assert_eq!(task["label"], format!("0-{id} › 1-{id} › 2-{id} › 3-{id}"));
        }
    }

    #[tokio::test]
    async fn usage_disambiguates_connections_and_builtin_options_in_rows_and_selectors() {
        let (_tmp, pool) = workspace_pool().await;
        insert_task(&pool, "t", "completed", Some("T"), None).await;
        let mut db = pool.acquire().await.unwrap();
        sqlx::raw_sql("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('S','{}',0,0),('T','{}',0,0);
            INSERT INTO assistant_usage(attempt_id,unit_id,session_id,task_id,received_ms,purpose,transport,connection_id,protocol_id,origin,scope,outcome,input,output) VALUES
            ('1','all','S',NULL,10,'chat','api','c1','anthropic','unknown','request','ok',3,0),
            ('2','all','T','t',11,'chat','api','c2','anthropic','unknown','request','ok',8,0);")
            .execute(&mut *db).await.unwrap();
        for title in ["Workspace chat (no task)", "All tasks"] {
            sqlx::query("UPDATE workspace_tasks SET title=? WHERE id='t'")
                .bind(title)
                .execute(&mut *db)
                .await
                .unwrap();
            let tasks = report(&mut db, settings()).await;
            let label = format!("{title} · t");
            assert_eq!(tasks["groups"][0]["label"], label);
            assert_eq!(tasks["groups"][0]["key"], json!(["A", "t"]));
            assert_eq!(tasks["groups"][1]["label"], "Workspace chat (no task)");
            assert_eq!(tasks["groups"][1]["key"], json!(["A"]));
            assert_eq!(
                tasks["options"]["tasks"],
                json!([{"key":["A","t"],"label":label}])
            );
        }
        sqlx::query("UPDATE assistant_usage SET origin='reported', reported_model='All'")
            .execute(&mut *db)
            .await
            .unwrap();
        let mut query = settings();
        query["groupBy"] = json!("model");
        let models = report(&mut db, query).await;
        assert_eq!(models["groups"][0]["label"], "All · anthropic");
        assert_eq!(
            models["options"]["models"],
            json!([{"key":["anthropic","reported","All"],"label":"All · anthropic"}])
        );
        sqlx::raw_sql("UPDATE assistant_usage SET reported_model='M (requested)' WHERE attempt_id='1';
            UPDATE assistant_usage SET origin='requested', requested_model='M', reported_model=NULL WHERE attempt_id='2';")
            .execute(&mut *db).await.unwrap();
        let mut query = settings();
        query["groupBy"] = json!("model");
        let models = report(&mut db, query).await;
        assert_eq!(models["groups"][0]["label"], "M (requested)");
        assert_eq!(models["groups"][1]["label"], "M (requested) (reported)");
        assert_eq!(
            models["options"]["models"][0]["label"],
            models["groups"][1]["label"]
        );
        assert_eq!(
            models["options"]["models"][1]["label"],
            models["groups"][0]["label"]
        );
        let names = Names::from([
            ("c1".into(), "Anthropic".into()),
            ("c2".into(), "Anthropic".into()),
        ]);
        let mut query = settings();
        query["groupBy"] = json!("provider");
        let table = snapshot(&mut db, &Query::parse(query).unwrap(), "A", &names)
            .await
            .unwrap();
        assert_eq!(table["counts"]["total"], "11");
        for (row, option, id, total) in [(0, 1, "c2", "8"), (1, 0, "c1", "3")] {
            let key = json!([id, "api"]);
            let label = format!("Anthropic (API) · {id}");
            let group = &table["groups"][row];
            assert_eq!(group["key"], key);
            assert_eq!(group["label"], label);
            assert_eq!(group["counts"]["total"], total);
            assert_eq!(
                table["options"]["providers"][option],
                json!({"key":key,"label":label})
            );
        }
    }

    #[tokio::test]
    async fn usage_literal_titles_cannot_shadow_generated_labels() {
        let (_tmp, pool) = workspace_pool().await;
        for id in ["a", "b", "c"] {
            insert_task(&pool, id, "completed", None, None).await;
        }
        let mut db = pool.acquire().await.unwrap();
        sqlx::raw_sql("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('S','{}',0,0);
            UPDATE workspace_tasks SET title=CASE id WHEN 'a' THEN 'All  tasks'
                WHEN 'b' THEN 'All tasks · a' ELSE 'All tasks · a ·  #1' END;
            INSERT INTO assistant_usage(attempt_id,unit_id,session_id,task_id,received_ms,purpose,
                transport,connection_id,protocol_id,origin,scope,outcome,input,output)
            SELECT id,'all','S',id,10,'chat','api','c','api1','unknown','request','ok',1,0 FROM workspace_tasks;")
            .execute(&mut *db).await.unwrap();
        let table = report(&mut db, settings()).await;
        assert_eq!(table["counts"]["total"], "3");
        let mut seen = HashSet::new();
        for (index, row) in table["groups"].as_array().unwrap().iter().enumerate() {
            assert!(seen.insert(visible(row["label"].as_str().unwrap())));
            let option = &table["options"]["tasks"][index];
            assert_eq!(option["key"], row["key"]);
            assert_eq!(option["label"], row["label"]);
        }
        assert_eq!(seen.len(), 3);
        assert_eq!(table["groups"][2]["label"], "All tasks · a ·  #1");
        sqlx::query("UPDATE workspace_tasks SET title=CASE id WHEN 'a' THEN 'Build docs' ELSE 'Build  docs' END WHERE id IN ('a','b')")
            .execute(&mut *db).await.unwrap();
        let table = report(&mut db, settings()).await;
        assert_eq!(table["groups"][0]["label"], "Build docs · a");
        assert_eq!(table["options"]["tasks"][1]["label"], "Build  docs · b");
    }

    #[tokio::test]
    async fn usage_model_and_provider_collisions_include_rows_beyond_selector_limit() {
        let (_tmp, pool) = workspace_pool().await;
        let mut db = pool.acquire().await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('S','{}',0,0);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<502)
             INSERT INTO assistant_usage(attempt_id,unit_id,session_id,received_ms,purpose,
                transport,connection_id,protocol_id,requested_model,origin,scope,outcome,input,output)
             SELECT 'r'||i,'all','S',10,CASE WHEN i>500 THEN 'chat' ELSE 'manual' END,
                'api',printf('c%03d',i),CASE WHEN i=502 THEN 'z' ELSE 'a' END,
                CASE WHEN i>500 THEN 'shared' ELSE 'm'||i END,'requested','request','ok',1,0 FROM n;"
        ).execute(&mut *db).await.unwrap();
        let mut query = settings();
        query["groupBy"] = json!("model");
        query["purpose"] = json!("chat");
        let table = report(&mut db, query.clone()).await;
        assert_eq!(table["counts"]["total"], "2");
        let options = table["options"]["models"].as_array().unwrap();
        assert_eq!(options.len(), 501);
        assert_eq!(options[500]["label"], "shared (requested) · a");
        let groups = table["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        for (row, protocol) in groups.iter().zip(["a", "z"]) {
            assert_eq!(row["key"], json!([protocol, "requested", "shared"]));
            assert_eq!(row["label"], format!("shared (requested) · {protocol}"));
        }
        query["groupBy"] = json!("provider");
        let names = Names::from([
            ("c501".into(), "Anthropic".into()),
            ("c502".into(), "Anthropic".into()),
        ]);
        let table = snapshot(&mut db, &Query::parse(query).unwrap(), "A", &names)
            .await
            .unwrap();
        let options = table["options"]["providers"].as_array().unwrap();
        assert_eq!(options.len(), 501);
        assert_eq!(options[0]["label"], "c001 (API)");
        assert_eq!(options[500]["label"], "Anthropic (API) · c501");
        assert_eq!(table["groups"][1]["label"], "Anthropic (API) · c502");
    }

    #[tokio::test]
    async fn usage_task_lifetime_and_settings_share_disjoint_counts_through_cycles() {
        let (_tmp, pool) = workspace_pool().await;
        insert_task(&pool, "Parent", "completed", Some("S"), None).await;
        insert_task(&pool, "Child", "completed", Some("T"), None).await;
        let mut db = pool.acquire().await.unwrap();
        sqlx::raw_sql("INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('S','{}',0,0),('T','{}',0,0);
 UPDATE workspace_tasks SET title=id,parent_task_id='Parent' WHERE id='Child';
 UPDATE workspace_tasks SET title=id WHERE id='Parent';
 INSERT INTO assistant_usage(attempt_id,unit_id,session_id,task_id,received_ms,purpose,transport,connection_id,protocol_id,reported_model,origin,scope,outcome,input,output,cache_read,gap) VALUES
 ('1','all','S','Parent',10,'chat','api','c1','api1','M','reported','request','ok',100,20,40,NULL),
 ('2','all','T','Child',11,'chat','cli','c2','cli1','N','reported','aggregate','ok',60,10,NULL,NULL),
 ('3','all','S','Parent',12,'manual','api','c1','api1','M','reported','request','ok',15,5,NULL,NULL),
 ('4','all','T','Child',13,'chat','cli','c2','cli1',NULL,'unknown','aggregate','error',NULL,NULL,NULL,'unsupported'),
 ('5','all','T','Child',14,'auto','cli','c2','cli1',NULL,'unknown','aggregate','ok',0,0,NULL,NULL);").execute(&mut *db).await.unwrap();
        let table = report(&mut db, settings()).await;
        assert_eq!(table["counts"]["total"], "210");
        assert_eq!(
            table["counts"]["cacheRead"],
            json!({"value":"40","reporters":"1"})
        );
        assert_eq!(table["groups"][1]["label"], "Parent › Child");
        assert_eq!(table["counts"]["gaps"], json!({"unsupported":"1"}));
        assert_eq!(table["chat"], "190");
        assert_eq!(table["summaries"], "20");
        let direct = report(&mut db, lifetime(false)).await;
        assert_eq!(direct["counts"]["total"], "140");
        assert_eq!(direct["groups"], json!([]));
        assert_eq!(
            direct["options"],
            json!({"tasks":[],"models":[],"providers":[]})
        );
        sqlx::query("UPDATE workspace_tasks SET parent_task_id='Child' WHERE id='Parent'")
            .execute(&mut *db)
            .await
            .unwrap();
        let tree = report(&mut db, lifetime(true)).await;
        assert_eq!(tree["counts"]["total"], "210");
        assert_eq!(tree["counts"]["counted"], "4");
        let mut filtered = settings();
        filtered["model"] = json!(["api1", "reported", "M"]);
        filtered["purpose"] = json!("summary");
        let filtered = report(&mut db, filtered).await;
        assert_eq!(filtered["counts"]["total"], "20");
        assert_eq!(filtered["options"]["models"].as_array().unwrap().len(), 3);
        assert_eq!(filtered["groups"][0]["label"], "Parent");
        sqlx::query("DELETE FROM workspace_tasks WHERE id='Parent'")
            .execute(&mut *db)
            .await
            .unwrap();
        let deleted = report(&mut db, settings()).await;
        assert_eq!(deleted["groups"][0]["label"], "Parent (deleted)");
        assert_eq!(deleted["groups"][1]["label"], "Child");
        assert_eq!(deleted["options"]["tasks"].as_array().unwrap().len(), 1);
        assert_eq!(
            report(&mut db, lifetime(true)).await["counts"]["counted"],
            "0"
        );
        sqlx::query("UPDATE workspace_tasks SET title='Parent (deleted)',parent_task_id=NULL WHERE id='Child'")
            .execute(&mut *db).await.unwrap();
        let collision = report(&mut db, settings()).await;
        assert_eq!(collision["groups"][0]["label"], "Parent (deleted)");
        assert_eq!(collision["groups"][1]["label"], "Parent (deleted) · Child");
        assert_eq!(
            collision["options"]["tasks"][0]["label"],
            collision["groups"][1]["label"]
        );
        assert_eq!(collision["counts"]["total"], "210");
        sqlx::query("DELETE FROM assistant_sessions WHERE id='S'")
            .execute(&mut *db)
            .await
            .unwrap();
        assert_eq!(report(&mut db, settings()).await["counts"]["total"], "70");
        let mut q = settings();
        q["fromMs"] = json!(13);
        let unsupported = report(&mut db, q.clone()).await;
        assert!(unsupported["counts"]["total"].is_null());
        assert_eq!(unsupported["counts"]["missing"], "1");
        q["fromMs"] = json!(14);
        q["toMs"] = json!(15);
        assert_eq!(report(&mut db, q).await["counts"]["total"], "0");
    }
}

//! The analytics view: the headline, five facets with counts and a time series,
//! all from one snapshot. Each filter is one SQL fragment, so the parts of a
//! reply cannot disagree about what a filter means.
use super::{
    distinct, distinguish_final_labels, expression, valid_model, valid_provider, Counts, Failure,
    Group, Key, Labels, Names, Query, Unavailable, COUNTS, GAPS, MODEL, PROVIDER, PURPOSE, RANGE,
    STATUS, SUBTASKS,
};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{
    sqlite::{Sqlite, SqliteArguments},
    Row, SqliteConnection,
};
use std::{
    cmp::Reverse,
    collections::{btree_map::Entry, BTreeMap},
};

const FACETS: [(Group, &str); 5] = [
    (Group::Model, "model"),
    (Group::Provider, "provider"),
    (Group::Purpose, "purpose"),
    (Group::Task, "task"),
    (Group::Status, "status"),
];
const LISTED: usize = 500;
const MAX_COMBINATIONS: usize = 50_000;
const MAX_BUCKETS: i64 = 400;
/// Split values with a series of their own. More than this become the first six
/// and Other.
const MAX_PARTS: usize = 7;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TaskFilter {
    ids: Key,
    standalone: bool,
    descendants: bool,
}

#[derive(Deserialize, Serialize, Clone, Copy)]
#[serde(rename_all = "camelCase")]
enum Bucket {
    Hour,
    Day,
    Week,
}
impl Bucket {
    /// The length, and how far a boundary lies before the epoch, in
    /// milliseconds. Weeks start on Monday and 1 January 1970 was a Thursday.
    fn size_and_offset(self) -> (i64, i64) {
        const HOUR: i64 = 3_600_000;
        const DAY: i64 = 24 * HOUR;
        match self {
            Self::Hour => (HOUR, 0),
            Self::Day => (DAY, 0),
            Self::Week => (7 * DAY, 3 * DAY),
        }
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Series {
    bucket: Bucket,
    split_by: Option<Group>,
}
fn valid_series(series: &Series, from_ms: i64, to_ms: i64) -> bool {
    let (size, offset) = series.bucket.size_and_offset();
    let bucket = |ms: i64| (ms + offset) / size;
    bucket(to_ms - 1) - bucket(from_ms) < MAX_BUCKETS
}

pub(super) fn valid(q: &Query, from_ms: i64, to_ms: i64) -> bool {
    let keys = |keys: &Option<Vec<Key>>, valid: fn(&[String]) -> bool| {
        keys.as_ref()
            .is_none_or(|keys| distinct(keys) && keys.iter().all(|key| valid(key)))
    };
    let names = |names: &Option<Key>, known: fn(&str) -> bool| {
        names
            .as_ref()
            .is_none_or(|names| distinct(names) && names.iter().all(|name| known(name)))
    };
    keys(&q.models, valid_model)
        && keys(&q.providers, valid_provider)
        && names(&q.purposes, |name| matches!(name, "chat" | "summary"))
        && names(&q.statuses, |name| {
            name == "counted" || GAPS.contains(&name)
        })
        && q.tasks.as_ref().is_none_or(|t| {
            if t.ids.is_empty() {
                t.standalone
            } else {
                distinct(&t.ids) && t.ids.iter().all(|id| super::valid(id))
            }
        })
        && q.series
            .as_ref()
            .is_none_or(|series| valid_series(series, from_ms, to_ms))
}

/// One condition per facet, in the order of `FACETS`, and the parameters they
/// use from `?4` on. Keys are compared as JSON text, so each parameter is
/// serialised here and never taken from the client as text.
struct Filters {
    sql: [String; 5],
    params: Vec<String>,
}
impl Filters {
    fn new(q: &Query) -> Self {
        let mut params = Vec::new();
        let mut one_of = |column: &str, values: Value| {
            if values.is_null() {
                return "1".to_owned();
            }
            params.push(values.to_string());
            let slot = 3 + params.len();
            format!("{column} IN (SELECT value FROM json_each(?{slot}))")
        };
        let model = one_of(MODEL, json!(q.models));
        let provider = one_of(PROVIDER, json!(q.providers));
        let purpose = one_of(PURPOSE, json!(q.purposes));
        let status = one_of(STATUS, json!(q.statuses));
        let task = q.tasks.as_ref().map_or("1".to_owned(), |t| {
            params.push(json!(t.ids).to_string());
            let slot = 3 + params.len();
            let standalone = if t.standalone {
                "task_id IS NULL OR "
            } else {
                ""
            };
            let subtasks = if t.descendants { SUBTASKS } else { "" };
            // Start from the requested IDs. A deleted task can still have usage.
            format!(
                "({standalone}task_id IN (WITH RECURSIVE tree(id) AS (
                    SELECT value FROM json_each(?{slot}){subtasks}
                ) SELECT id FROM tree))"
            )
        });
        Self {
            sql: [model, provider, purpose, task, status],
            params,
        }
    }
    /// Binds the range, the workspace, the filters and then `extra`.
    fn bind<'q>(
        &'q self,
        sql: &'q str,
        q: &'q Query,
        extra: Option<String>,
    ) -> sqlx::query::Query<'q, Sqlite, SqliteArguments<'q>> {
        let mut query = sqlx::query(sql)
            .bind(q.from_ms)
            .bind(q.to_ms)
            .bind(&q.workspace_ids[0]);
        for param in &self.params {
            query = query.bind(param);
        }
        query.bind(extra)
    }
    fn extra_slot(&self) -> usize {
        4 + self.params.len()
    }
}

#[derive(Default)]
struct FacetValue {
    key: Key,
    label: String,
    /// Rows with this value that pass the filters of every other facet.
    counts: Counts,
    /// Passes the filter of its own facet.
    included: bool,
    /// Named in the query.
    selected: bool,
}
impl FacetValue {
    /// Has rows that pass every filter.
    fn matches(&self) -> bool {
        self.included && self.counts.observations() > 0
    }
}
/// By the JSON text of the key.
type Values = BTreeMap<String, FacetValue>;
fn entry<'a>(values: &'a mut Values, text: &str) -> Result<&'a mut FacetValue, Failure> {
    match values.entry(text.to_owned()) {
        Entry::Occupied(value) => Ok(value.into_mut()),
        Entry::Vacant(slot) => {
            let key = serde_json::from_str(text).map_err(|_| Unavailable)?;
            Ok(slot.insert(FacetValue {
                key,
                ..FacetValue::default()
            }))
        }
    }
}

/// Reads every combination of facet values in the range, and folds each into
/// the headline and the facets.
async fn combinations(
    db: &mut SqliteConnection,
    q: &Query,
    filters: &Filters,
) -> Result<(Counts, [Values; 5]), Failure> {
    let keys = FACETS.map(|(group, _)| expression(group)).join(", ");
    // The keys decide every condition, so grouping by the keys is enough.
    let sql = format!(
        "SELECT {keys}, {}, {COUNTS} FROM assistant_usage WHERE {RANGE}
         GROUP BY 1, 2, 3, 4, 5 LIMIT {}",
        filters.sql.join(", "),
        MAX_COMBINATIONS + 1
    );
    let mut all = Counts::default();
    let mut facets: [Values; 5] = Default::default();
    let mut read = 0;
    let mut rows = filters.bind(&sql, q, None).fetch(db);
    while let Some(row) = rows.try_next().await? {
        read += 1;
        if read > MAX_COMBINATIONS {
            return Err(Failure::TooManyGroups);
        }
        let mut passes = [false; 5];
        for (index, passes) in passes.iter_mut().enumerate() {
            // NULL when a row without a task meets a list of tasks.
            *passes = row
                .try_get::<Option<bool>, _>(5 + index)?
                .unwrap_or_default();
        }
        let failed = passes.iter().filter(|passes| !**passes).count();
        let counts = Counts::read(&row, 10)?;
        if failed == 0 {
            all.add(&counts)?;
        }
        for (index, values) in facets.iter_mut().enumerate() {
            let value = entry(values, row.try_get(index)?)?;
            value.included = passes[index];
            let failed_here = usize::from(!passes[index]);
            if failed == failed_here {
                value.counts.add(&counts)?;
            }
        }
    }
    Ok((all, facets))
}

/// A selected value stays listed when the range has no rows for it.
fn add_selected(q: &Query, facets: &mut [Values; 5]) -> Result<(), Failure> {
    let workspace = &q.workspace_ids[0];
    let single = |names: &Option<Key>| -> Vec<Key> {
        names.iter().flatten().map(|n| vec![n.clone()]).collect()
    };
    let mut tasks = Vec::new();
    if let Some(t) = &q.tasks {
        tasks.extend(t.ids.iter().map(|id| vec![workspace.clone(), id.clone()]));
        if t.standalone {
            tasks.push(vec![workspace.clone()]);
        }
    }
    let selected = [
        q.models.clone().unwrap_or_default(),
        q.providers.clone().unwrap_or_default(),
        single(&q.purposes),
        tasks,
        single(&q.statuses),
    ];
    for (values, keys) in facets.iter_mut().zip(selected) {
        for key in keys {
            let value = entry(values, &json!(key).to_string())?;
            value.included = true;
            value.selected = true;
        }
    }
    Ok(())
}

/// Loads titles for the listed tasks and their ancestors. Ancestors without
/// usage of their own become values too, so a whole tree can be selected.
async fn add_ancestors(
    db: &mut SqliteConnection,
    q: &Query,
    filters: &Filters,
    tasks: &mut Values,
) -> Result<Labels, Failure> {
    let ids: Vec<_> = tasks.values().filter_map(|task| task.key.get(1)).collect();
    let ids = json!(ids).to_string();
    let [_, _, _, included, _] = &filters.sql;
    let sql = format!(
        "WITH RECURSIVE ancestors(id) AS (
            SELECT value FROM json_each(?{})
            UNION SELECT t.parent_task_id FROM workspace_tasks t JOIN ancestors a ON t.id=a.id
            WHERE t.parent_task_id IS NOT NULL
         ) SELECT task_id, title, parent_task_id, {included} FROM (
            SELECT id AS task_id, title, parent_task_id FROM workspace_tasks WHERE id IN ancestors
         )",
        filters.extra_slot()
    );
    let mut labels = Labels::default();
    for row in filters.bind(&sql, q, Some(ids)).fetch_all(db).await? {
        let id: String = row.try_get(0)?;
        let key = json!([q.workspace_ids[0], id]).to_string();
        entry(tasks, &key)?.included = row.try_get(3)?;
        labels.tasks.insert(id, (row.try_get(1)?, row.try_get(2)?));
    }
    Ok(labels)
}

struct Facet {
    values: Vec<FacetValue>,
    /// How many values match, listed or not. They come first.
    matching: usize,
    /// How many values are not listed.
    more: usize,
    /// The unlisted values that match: their sum and how many they are.
    rest: Counts,
    rest_values: usize,
}
impl Facet {
    /// Included values first, then by total, observations and key. The values
    /// arrive in key order and the sort is stable.
    fn new(values: Values) -> Result<Self, Failure> {
        let mut values: Vec<_> = values.into_values().collect();
        values.sort_by_key(|v| Reverse((v.included, v.counts.total(), v.counts.observations())));
        let matching = values.iter().filter(|v| v.matches()).count();
        let mut free = LISTED - values.iter().filter(|v| v.selected).count();
        let (values, unlisted): (Vec<_>, Vec<_>) = values.into_iter().partition(|v| {
            let fits = !v.selected && free > 0;
            free -= usize::from(fits);
            v.selected || fits
        });
        let mut rest = Counts::default();
        let mut rest_values = 0;
        for value in unlisted.iter().filter(|v| v.matches()) {
            rest.add(&value.counts)?;
            rest_values += 1;
        }
        Ok(Self {
            values,
            matching,
            more: unlisted.len(),
            rest,
            rest_values,
        })
    }
    fn keys(&self) -> Vec<Key> {
        self.values.iter().map(|v| v.key.clone()).collect()
    }
    fn json(&self) -> Value {
        let values: Vec<_> = self
            .values
            .iter()
            .map(|v| {
                json!({"key": v.key, "label": v.label, "counts": v.counts.value(),
                    "included": v.included})
            })
            .collect();
        let mut facet = json!({"values": values, "more": self.more,
            "restValues": self.rest_values});
        if self.rest_values > 0 {
            facet["rest"] = self.rest.value();
        }
        facet
    }
}

fn add_labels(facets: &mut [Facet; 5], mut labels: Labels, providers: &Names) {
    let [model, provider, _, task, _] = &*facets;
    let tasks: Vec<_> = task
        .values
        .iter()
        .filter_map(|v| v.key.get(1).cloned())
        .collect();
    labels.find_collisions(&tasks, &model.keys(), &provider.keys(), providers);
    for ((group, _), facet) in FACETS.into_iter().zip(facets) {
        let mut names: BTreeMap<Key, String> = facet
            .values
            .iter()
            .map(|v| (v.key.clone(), labels.label(group, &v.key, providers)))
            .collect();
        distinguish_final_labels(&mut names);
        for value in &mut facet.values {
            value.label = names[&value.key].clone();
        }
    }
}

/// Counts per bucket, split by the values of `facet` when there is one. Rows
/// beyond the first values are added up as Other inside SQL.
async fn time_series(
    db: &mut SqliteConnection,
    q: &Query,
    filters: &Filters,
    series: &Series,
    facet: Option<&Facet>,
) -> Result<Value, Failure> {
    let matching = facet.map_or(0, |facet| facet.matching);
    let own = if matching > MAX_PARTS {
        MAX_PARTS - 1
    } else {
        matching
    };
    let top = facet.map(|facet| &facet.values[..own]).unwrap_or_default();
    let keys: Vec<_> = top.iter().map(|v| &v.key).collect();
    let part = series.split_by.map_or("NULL".to_owned(), |group| {
        let key = expression(group);
        let slot = filters.extra_slot();
        format!("CASE WHEN {key} IN (SELECT value FROM json_each(?{slot})) THEN {key} END")
    });
    let (size, offset) = series.bucket.size_and_offset();
    let sql = format!(
        "SELECT (received_ms+{offset})/{size}*{size}-{offset}, {part}, {COUNTS}
         FROM assistant_usage WHERE {RANGE} AND {} GROUP BY 1, 2",
        filters.sql.join(" AND ")
    );
    let mut buckets = BTreeMap::<i64, (Counts, Vec<(usize, Counts)>)>::new();
    let extra = Some(json!(keys).to_string());
    for row in filters.bind(&sql, q, extra).fetch_all(db).await? {
        let key = row
            .try_get::<Option<&str>, _>(1)?
            .map(serde_json::from_str::<Key>)
            .transpose()
            .map_err(|_| Unavailable)?;
        // Other has no key and comes after every key.
        let position = keys.iter().position(|k| Some(*k) == key.as_ref());
        let counts = Counts::read(&row, 2)?;
        let (all, parts) = buckets.entry(row.try_get(0)?).or_default();
        all.add(&counts)?;
        parts.push((position.unwrap_or(own), counts));
    }
    let buckets: Vec<_> = buckets
        .into_iter()
        .map(|(start_ms, (all, mut parts))| {
            let mut bucket = json!({"startMs": start_ms, "counts": all.value()});
            if facet.is_some() {
                parts.sort_by_key(|(position, _)| *position);
                bucket["parts"] = parts
                    .iter()
                    .map(|(position, counts)| {
                        json!({"key": keys.get(*position), "counts": counts.value()})
                    })
                    .collect();
            }
            bucket
        })
        .collect();
    let options: Vec<_> = top
        .iter()
        .map(|v| json!({"key": v.key, "label": v.label}))
        .collect();
    let mut result = json!({
        "bucket": series.bucket, "keys": options, "otherValues": matching - own,
        "buckets": buckets
    });
    if let Some(group) = series.split_by {
        result["splitBy"] = json!(group);
    }
    Ok(result)
}

pub(super) async fn snapshot(
    db: &mut SqliteConnection,
    q: &Query,
    providers: &Names,
    read_ms: i64,
) -> Result<Value, Failure> {
    let filters = Filters::new(q);
    let (counts, mut values) = combinations(db, q, &filters).await?;
    add_selected(q, &mut values)?;
    let [_, _, _, tasks, _] = &mut values;
    let labels = add_ancestors(db, q, &filters, tasks).await?;
    let [model, provider, purpose, task, status] = values;
    let mut facets = [
        Facet::new(model)?,
        Facet::new(provider)?,
        Facet::new(purpose)?,
        Facet::new(task)?,
        Facet::new(status)?,
    ];
    add_labels(&mut facets, labels, providers);
    let mut report = json!({
        "requestId": q.request_id,
        "sources": [{"id": q.workspace_ids[0], "status": "ok", "readMs": read_ms}],
        "writeLossPossible": false,
        "counts": counts.value()
    });
    for ((_, name), facet) in FACETS.into_iter().zip(&facets) {
        report["facets"][name] = facet.json();
    }
    if let Some(series) = &q.series {
        let split = FACETS
            .iter()
            .position(|(group, _)| Some(*group) == series.split_by);
        let facet = split.map(|index| &facets[index]);
        report["series"] = time_series(db, q, &filters, series, facet).await?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::{
        super::{check_read, snapshot},
        *,
    };
    use crate::{config::workspace_config::data_path, db::test_support::workspace_pool};
    use sqlx::{pool::PoolConnection, sqlite::SqliteConnectOptions, Connection};
    use std::{
        path::Path,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::{Duration, Instant},
    };
    use tokio_util::sync::CancellationToken;

    const DAY: i64 = 86_400_000;
    const START: i64 = 1_797_552_000_000; // Friday 18 December 2026, UTC.

    fn query(fields: Value) -> Value {
        let mut query = json!({"requestId": "q", "workspaceIds": ["A"], "view": "analytics",
            "fromMs": START, "toMs": START + 4 * DAY});
        for (name, value) in fields.as_object().unwrap() {
            query[name] = value.clone();
        }
        query
    }
    fn task(id: &str, standalone: bool, descendants: bool) -> Value {
        json!({"ids": [id], "standalone": standalone, "descendants": descendants})
    }
    async fn try_report(db: &mut SqliteConnection, query: Value) -> Result<Value, Failure> {
        snapshot(db, &Query::parse(query)?, &Names::new()).await
    }
    async fn report(db: &mut SqliteConnection, fields: Value) -> Value {
        let report = try_report(db, query(fields)).await.unwrap();
        assert_adds_up(&report);
        report
    }

    async fn database(tasks: &str) -> (tempfile::TempDir, PoolConnection<Sqlite>) {
        let (root, pool) = workspace_pool().await;
        let mut db = pool.acquire().await.unwrap();
        sqlx::raw_sql(&format!(
            "INSERT INTO assistant_sessions(id,context_json,created_at,updated_at) VALUES('S','{{}}',0,0);
             WITH t(id,title,parent) AS ({tasks})
             INSERT INTO workspace_tasks(id,assigned_to_workspace_agent_id,assigned_agent_definition_id,
                title,instructions,status,parent_task_id,created_at,updated_at)
             SELECT id,'a','a',title,'work','completed',parent,0,0 FROM t;"
        ))
        .execute(&mut *db)
        .await
        .unwrap();
        (root, db)
    }
    /// Rows are (id, ms, task, purpose, connection, model, gap, partial input,
    /// input, output, cache read, reasoning).
    async fn insert(db: &mut SqliteConnection, rows: &str) {
        sqlx::raw_sql(&format!(
            "WITH r(id,ms,task,purpose,conn,model,gap,part,input,output,cached,reasoning) AS ({rows})
             INSERT INTO assistant_usage(attempt_id,unit_id,session_id,received_ms,task_id,purpose,
                transport,connection_id,protocol_id,reported_model,origin,scope,outcome,gap,
                partial_input,input,output,cache_read,reasoning)
             SELECT 'r'||id,'all','S',ms,task,purpose,CASE conn WHEN 'c1' THEN 'api' ELSE 'cli' END,
                conn,'anthropic',model,CASE WHEN model IS NULL THEN 'unknown' ELSE 'reported' END,
                'request','ok',gap,part,input,output,cached,reasoning FROM r;"
        ))
        .execute(db)
        .await
        .unwrap();
    }
    const TASKS: &str = "VALUES('P','Parent',NULL),('C','Child','P'),('Q','Other',NULL)";
    /// Four days with gaps, a day without rows, and rows one millisecond
    /// before and exactly at a day and week boundary.
    async fn four_days() -> (tempfile::TempDir, PoolConnection<Sqlite>) {
        let (root, mut db) = database(TASKS).await;
        insert(
            &mut db,
            "VALUES
             (1,1797588000000,'P','chat','c1','opus',NULL,NULL,100,20,40,5),
             (2,1797589800000,'C','chat','c1','opus',NULL,NULL,50,10,NULL,NULL),
             (3,1797591600000,'C','chat','c2','haiku','absent',NULL,NULL,NULL,NULL,NULL),
             (4,1797638399999,NULL,'auto','c1','opus',NULL,NULL,30,5,0,NULL),
             (5,1797757200000,'Q','chat','c2',NULL,'unsupported',NULL,NULL,NULL,NULL,NULL),
             (6,1797811199999,'Q','chat','c2','haiku','partial',12,NULL,NULL,NULL,NULL),
             (7,1797811200000,'P','chat','c1','haiku',NULL,NULL,0,0,NULL,NULL),
             (8,1797840000000,'Q','chat','c2','haiku',NULL,NULL,200,40,NULL,10)",
        )
        .await;
        (root, db)
    }
    /// One day and nine models. The last has only a gap.
    async fn nine_models() -> (tempfile::TempDir, PoolConnection<Sqlite>) {
        let (root, mut db) = database(TASKS).await;
        insert(
            &mut db,
            "SELECT column1,1797588000000,'P','chat','c1',column2,column3,NULL,column4,
                iif(column4 IS NULL,NULL,0),NULL,NULL
             FROM (VALUES(1,'m1',NULL,80),(2,'m2',NULL,70),(3,'m3',NULL,60),(4,'m4',NULL,50),
                (5,'m5',NULL,40),(6,'m6',NULL,30),(7,'m7',NULL,20),(8,'we\"ird é\\m',NULL,1),
                (9,'m8','interrupted',NULL))",
        )
        .await;
        (root, db)
    }

    /// Adds counts field by field. An unknown count has no field.
    fn sum<'a>(counts: impl IntoIterator<Item = &'a Value>) -> BTreeMap<String, i64> {
        fn visit(path: &str, value: &Value, sum: &mut BTreeMap<String, i64>) {
            match value {
                Value::Null => {}
                Value::Object(fields) => {
                    for (name, value) in fields {
                        visit(&format!("{path}/{name}"), value, sum);
                    }
                }
                _ => {
                    let n: i64 = value.as_str().unwrap().parse().unwrap();
                    *sum.entry(path.into()).or_default() += n;
                }
            }
        }
        let mut sum = BTreeMap::from([("/counted".into(), 0), ("/missing".into(), 0)]);
        for counts in counts {
            visit("", counts, &mut sum);
        }
        sum
    }
    fn assert_adds_up(report: &Value) {
        for (_, name) in FACETS {
            let facet = &report["facets"][name];
            let included = facet["values"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|value| value["included"] == true)
                .map(|value| &value["counts"]);
            assert_eq!(
                sum(included.chain(facet.get("rest"))),
                sum([&report["counts"]]),
                "{name}"
            );
            let has_rest = facet.get("rest").is_some();
            assert_eq!(facet["restValues"] != 0, has_rest, "{name}");
        }
        let Some(series) = report.get("series") else {
            return;
        };
        let buckets = series["buckets"].as_array().unwrap();
        assert_eq!(
            sum(buckets.iter().map(|bucket| &bucket["counts"])),
            sum([&report["counts"]])
        );
        for bucket in buckets {
            let parts = bucket.get("parts").and_then(Value::as_array);
            assert_eq!(parts.is_some(), series.get("splitBy").is_some());
            if let Some(parts) = parts {
                assert_eq!(
                    sum(parts.iter().map(|part| &part["counts"])),
                    sum([&bucket["counts"]])
                );
            }
        }
    }

    /// `240+ 4` is a total with gaps over four observations, `— 1` an unknown
    /// total and `·` no observations.
    fn shown(counts: &Value) -> String {
        let n = |field: &str| counts[field].as_str().unwrap().parse::<i64>().unwrap();
        let observations = n("counted") + n("missing");
        let plus = if n("missing") > 0 { "+" } else { "" };
        match counts["total"].as_str() {
            _ if observations == 0 => "·".into(),
            None => format!("— {observations}"),
            Some(total) => format!("{total}{plus} {observations}"),
        }
    }
    /// A `-` marks a value outside the filter of its own facet.
    fn listed(report: &Value, facet: &str) -> String {
        let values = report["facets"][facet]["values"].as_array().unwrap();
        let values = values.iter().map(|value| {
            let excluded = if value["included"] == true { "" } else { "-" };
            let label = value["label"].as_str().unwrap();
            format!("{excluded}{label} {}", shown(&value["counts"]))
        });
        values.collect::<Vec<_>>().join(" | ")
    }

    /// Each bucket as its UTC day in December and hour, its counts and its parts.
    fn charted(report: &Value) -> Vec<String> {
        let series = &report["series"];
        let keys = series["keys"].as_array().unwrap();
        let bucket = |bucket: &Value| {
            let hours = (bucket["startMs"].as_i64().unwrap() - START) / (DAY / 24);
            let (day, hour) = (18 + hours.div_euclid(24), hours.rem_euclid(24));
            let mut text = format!("{day} {hour:02}h {}", shown(&bucket["counts"]));
            for part in bucket["parts"].as_array().into_iter().flatten() {
                let label = match keys.iter().find(|option| option["key"] == part["key"]) {
                    Some(option) => option["label"].as_str().unwrap().to_owned(),
                    None => format!("Other ({})", series["otherValues"]),
                };
                text += &format!(" | {label} {}", shown(&part["counts"]));
            }
            text
        };
        let buckets = series["buckets"].as_array().unwrap();
        buckets.iter().map(bucket).collect()
    }

    /// Expected: headline, model, provider, purpose, task and status.
    async fn expect(db: &mut SqliteConnection, filters: Value, expected: [&str; 6]) {
        let report = report(db, filters.clone()).await;
        let [headline, facets @ ..] = expected;
        assert_eq!(shown(&report["counts"]), headline, "{filters}");
        for ((_, name), expected) in FACETS.into_iter().zip(facets) {
            assert_eq!(listed(&report, name), expected, "{filters} {name}");
        }
        // `report` checks that every split adds up under these filters.
        for split in ["model", "provider", "purpose", "task"] {
            let mut query = filters.clone();
            query["series"] = json!({"bucket": "day", "splitBy": split});
            self::report(db, query).await;
        }
    }

    #[tokio::test]
    async fn usage_analytics_counts_each_facet_under_the_filters_of_the_others() {
        let (_root, mut db) = four_days().await;
        expect(
            &mut db,
            json!({}),
            [
                "455+ 8",
                "haiku 240+ 4 | opus 215 3 | Unknown model — 1",
                "c2 (CLI) 240+ 4 | c1 (API) 215 4",
                "Chat 420+ 7 | Summary 35 1",
                "Other 240+ 3 | Parent 120 2 | Parent › Child 60+ 2 | \
                 Workspace chat (no task) 35 1",
                "With counts 455 5 | Not reported — 1 | Partly reported — 1 | Unsupported — 1",
            ],
        )
        .await;
        expect(
            &mut db,
            json!({"providers": [["c2", "cli"]]}),
            [
                "240+ 4",
                "haiku 240+ 3 | Unknown model — 1 | opus ·",
                "c2 (CLI) 240+ 4 | -c1 (API) 215 4",
                "Chat 240+ 4 | Summary ·",
                "Other 240+ 3 | Parent › Child — 1 | Parent · | Workspace chat (no task) ·",
                "With counts 240 1 | Not reported — 1 | Partly reported — 1 | Unsupported — 1",
            ],
        )
        .await;
        expect(
            &mut db,
            json!({"statuses": ["counted"]}),
            [
                "455 5",
                "haiku 240 2 | opus 215 3 | Unknown model ·",
                "c2 (CLI) 240 1 | c1 (API) 215 4",
                "Chat 420 4 | Summary 35 1",
                "Other 240 1 | Parent 120 2 | Parent › Child 60 1 | Workspace chat (no task) 35 1",
                "With counts 455 5 | -Not reported — 1 | -Partly reported — 1 | -Unsupported — 1",
            ],
        )
        .await;
        expect(
            &mut db,
            json!({"statuses": ["absent"]}),
            [
                "— 1",
                "haiku — 1 | opus · | Unknown model ·",
                "c2 (CLI) — 1 | c1 (API) ·",
                "Chat — 1 | Summary ·",
                "Parent › Child — 1 | Parent · | Other · | Workspace chat (no task) ·",
                "Not reported — 1 | -With counts 455 5 | -Partly reported — 1 | -Unsupported — 1",
            ],
        )
        .await;
        expect(
            &mut db,
            json!({"purposes": ["summary"]}),
            [
                "35 1",
                "opus 35 1 | haiku · | Unknown model ·",
                "c1 (API) 35 1 | c2 (CLI) ·",
                "Summary 35 1 | -Chat 420+ 7",
                "Workspace chat (no task) 35 1 | Parent › Child · | Parent · | Other ·",
                "With counts 35 1 | Not reported · | Partly reported · | Unsupported ·",
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn usage_analytics_combines_tasks_subtasks_and_chat_without_a_task() {
        let (_root, mut db) = four_days().await;
        let haiku = json!([["anthropic", "reported", "haiku"]]);
        let opus = json!([["anthropic", "reported", "opus"]]);
        expect(
            &mut db,
            json!({"tasks": task("P", false, true), "models": haiku}),
            [
                "0+ 2",
                "haiku 0+ 2 | -opus 180 2 | -Unknown model ·",
                "c1 (API) 0 1 | c2 (CLI) — 1",
                "Chat 0+ 2 | Summary ·",
                "Parent 0 1 | Parent › Child — 1 | -Other 240+ 2 | -Workspace chat (no task) ·",
                "With counts 0 1 | Not reported — 1 | Partly reported · | Unsupported ·",
            ],
        )
        .await;
        expect(
            &mut db,
            json!({"tasks": task("P", false, false), "models": haiku}),
            [
                "0 1",
                "haiku 0 1 | -opus 120 1 | -Unknown model ·",
                "c1 (API) 0 1 | c2 (CLI) ·",
                "Chat 0 1 | Summary ·",
                "Parent 0 1 | -Other 240+ 2 | -Parent › Child — 1 | -Workspace chat (no task) ·",
                "With counts 0 1 | Not reported · | Partly reported · | Unsupported ·",
            ],
        )
        .await;
        expect(
            &mut db,
            json!({"tasks": task("Q", true, false)}),
            [
                "275+ 4",
                "haiku 240+ 2 | opus 35 1 | Unknown model — 1",
                "c2 (CLI) 240+ 3 | c1 (API) 35 1",
                "Chat 240+ 3 | Summary 35 1",
                "Other 240+ 3 | Workspace chat (no task) 35 1 | \
                 -Parent 120 2 | -Parent › Child 60+ 2",
                "With counts 275 2 | Partly reported — 1 | Unsupported — 1 | Not reported ·",
            ],
        )
        .await;
        expect(
            &mut db,
            json!({"tasks": task("Q", false, false), "models": opus}),
            [
                "·",
                "opus · | -haiku 240+ 2 | -Unknown model — 1",
                "c1 (API) · | c2 (CLI) ·",
                "Chat · | Summary ·",
                "Other · | -Parent 120 1 | -Parent › Child 60 1 | -Workspace chat (no task) 35 1",
                "Not reported · | With counts · | Partly reported · | Unsupported ·",
            ],
        )
        .await;
        // A partial count is a gap with detail and adds nothing to the total.
        let other = report(&mut db, json!({"tasks": task("Q", false, false)})).await;
        assert_eq!(shown(&other["counts"]), "240+ 3");
        assert_eq!(
            other["counts"]["partialInput"],
            json!({"value": "12", "reporters": "1"})
        );
    }

    #[test]
    fn usage_analytics_rejects_invalid_or_mixed_filters() {
        let ids = |n: usize| (0..n).map(|i| format!("t{i}")).collect::<Vec<_>>();
        let tasks = |ids: Vec<String>, standalone: bool| json!({"tasks": {"ids": ids, "standalone": standalone, "descendants": true}});
        for valid in [
            json!({"models": [["p", "reported", "m"], ["p", "requested", "m"], ["p", "mixed"]]}),
            tasks(ids(100), false),
            tasks(ids(0), true),
            json!({"series": {"bucket": "hour"}, "toMs": START + 400 * DAY / 24}),
            json!({"series": {"bucket": "day"}, "toMs": START + 400 * DAY}),
            json!({"series": {"bucket": "week"}, "toMs": START + 399 * 7 * DAY}),
        ] {
            assert!(Query::parse(query(valid.clone())).is_ok(), "{valid}");
        }
        for invalid in [
            json!({"models": []}),
            json!({"models": null}),
            json!({"models": [["p", "unknown", "m"]]}),
            json!({"models": [["p", "mixed"], ["p", "mixed"]]}),
            json!({"providers": [["c1", "http"]]}),
            json!({"purposes": []}),
            json!({"purposes": ["auto"]}),
            json!({"statuses": ["zero"]}),
            json!({"statuses": ["absent", "absent"]}),
            tasks(ids(101), false),
            tasks(ids(0), false),
            tasks(vec!["t".into(), "t".into()], true),
            json!({"tasks": {"ids": ["t"], "descendants": true}}),
            json!({"toMs": START}),
            json!({"color": "red"}),
            json!({"series": {"bucket": "month"}}),
            json!({"series": {"bucket": "day", "splitBy": "status"}}),
            json!({"series": {"bucket": "day", "splitBy": "day"}}),
            json!({"series": {"bucket": "day"}, "toMs": START + 401 * DAY}),
            // 400 days long, but it touches 401 of them.
            json!({"series": {"bucket": "day"}, "fromMs": START + 1, "toMs": START + 400 * DAY + 1}),
            // The range starts on a Friday.
            json!({"series": {"bucket": "week"}, "toMs": START + 400 * 7 * DAY}),
        ] {
            let parsed = Query::parse(query(invalid.clone()));
            assert!(matches!(parsed, Err(Failure::InvalidQuery)), "{invalid}");
        }
    }

    #[tokio::test]
    async fn usage_analytics_selects_a_model_whose_name_needs_escaping() {
        let (_root, mut db) = nine_models().await;
        for name in [
            "we\"ird é\\m",
            "tab\there",
            "\u{1}\u{1f}\u{7f}",
            "a/b 'c' 🦀",
        ] {
            sqlx::query("UPDATE assistant_usage SET reported_model=? WHERE attempt_id='r8'")
                .bind(name)
                .execute(&mut *db)
                .await
                .unwrap();
            let key = json!(["anthropic", "reported", name]);
            let series = json!({"bucket": "day", "splitBy": "model"});
            let report = report(&mut db, json!({"models": [key], "series": series})).await;
            assert_eq!(shown(&report["counts"]), "1 1", "{name:?}");
            let models = report["facets"]["model"]["values"].as_array().unwrap();
            assert_eq!(models.len(), 9, "{name:?}");
            assert_eq!(models[0]["key"], key);
            assert_eq!(report["series"]["buckets"][0]["parts"][0]["key"], key);
        }
    }

    #[tokio::test]
    async fn usage_analytics_lists_deleted_tasks_and_ancestors_without_usage() {
        let (_root, mut db) =
            database("VALUES('P','P',NULL),('M','M','P'),('C','C','M'),('X','X',NULL)").await;
        insert(
            &mut db,
            "VALUES(1,1797588000000,'C','chat','c1','m',NULL,NULL,5,0,NULL,NULL),
                (2,1797588000000,'gone','chat','c1','m',NULL,NULL,7,0,NULL,NULL)",
        )
        .await;
        for (id, headline, tasks) in [
            (
                "P",
                "5 1",
                "P › M › C 5 1 | P › M · | P · | -gone (deleted) 7 1",
            ),
            (
                "gone",
                "7 1",
                "gone (deleted) 7 1 | -P › M › C 5 1 | -P › M · | -P ·",
            ),
        ] {
            let report = report(&mut db, json!({"tasks": task(id, false, true)})).await;
            assert_eq!(shown(&report["counts"]), headline);
            assert_eq!(listed(&report, "task"), tasks);
        }
    }

    #[tokio::test]
    async fn usage_analytics_lists_500_values_and_adds_up_the_rest() {
        // 501 children of a task without usage, and 100 unrelated tasks.
        let numbers = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<501)";
        let (_root, mut db) = database(&format!(
            "{numbers} SELECT 'Parent','Parent',NULL
             UNION ALL SELECT 't'||i,'task','Parent' FROM n
             UNION ALL SELECT 'u'||i,'unrelated',NULL FROM n WHERE i<=100"
        ))
        .await;
        insert(
            &mut db,
            &format!(
                "{numbers}, used(id,task) AS (SELECT i,'t'||i FROM n
                    UNION ALL SELECT 501+i,'u'||i FROM n WHERE i<=100)
                 SELECT id,1797588000000,task,'chat','c1','m',NULL,NULL,1,0,NULL,NULL FROM used"
            ),
        )
        .await;
        // Every case leaves 102 of the 602 tasks unlisted. The parent has no
        // usage, so it is one of them unless it is selected or sorts first.
        for (filter, total, rest, rest_values, first) in [
            (
                json!({}),
                json!("601"),
                json!("101"),
                101,
                "Parent › task · t1",
            ),
            (
                json!({"tasks": task("Parent", false, true)}),
                json!("501"),
                json!("2"),
                2,
                "Parent › task · t1",
            ),
            (
                json!({"tasks": task("t501", false, false)}),
                json!("1"),
                Value::Null,
                0,
                "Parent › task · t501",
            ),
            // Every task is included, but none has a row that matches.
            (
                json!({"purposes": ["summary"]}),
                Value::Null,
                Value::Null,
                0,
                "Parent",
            ),
        ] {
            let report = report(&mut db, filter.clone()).await;
            assert_eq!(report["counts"]["total"], total, "{filter}");
            let facet = &report["facets"]["task"];
            let values = facet["values"].as_array().unwrap();
            assert_eq!(values.len(), 500, "{filter}");
            assert_eq!(values[0]["label"], first, "{filter}");
            assert_eq!(facet["more"], 102, "{filter}");
            assert_eq!(facet["rest"]["total"], rest, "{filter}");
            assert_eq!(facet["restValues"], rest_values, "{filter}");
            if let Some(id) = filter["tasks"]["ids"].get(0) {
                assert!(values.iter().any(|value| value["key"][1] == *id));
            }
        }
    }

    #[tokio::test]
    async fn usage_analytics_fails_above_50_000_combinations() {
        let (_root, mut db) = database("SELECT 't','t',NULL").await;
        insert(
            &mut db,
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<50001)
             SELECT i,1797588000000,'t'||i,'chat','c1','m',NULL,NULL,1,0,NULL,NULL FROM n",
        )
        .await;
        assert_eq!(
            try_report(&mut db, query(json!({}))).await,
            Err(Failure::TooManyGroups)
        );
        sqlx::query("DELETE FROM assistant_usage WHERE attempt_id='r1'")
            .execute(&mut *db)
            .await
            .unwrap();
        let report = report(&mut db, json!({})).await;
        assert_eq!(report["counts"]["total"], "50000");
        assert_eq!(report["facets"]["task"]["more"], 49_500);
    }

    #[tokio::test]
    async fn usage_analytics_charts_utc_buckets_with_gaps_and_parts() {
        let (_root, mut db) = four_days().await;
        let haiku = json!([["anthropic", "reported", "haiku"]]);
        let cases: [(Value, &[&str]); 7] = [
            // Nothing was recorded on the 19th, so it has no bucket.
            (
                json!({"series": {"bucket": "day"}}),
                &["18 00h 215+ 4", "20 00h — 2", "21 00h 240 2"],
            ),
            (
                json!({"series": {"bucket": "week"}}),
                &["14 00h 215+ 6", "21 00h 240 2"],
            ),
            (
                json!({"series": {"bucket": "hour"}, "toMs": START + DAY}),
                &["18 10h 180 2", "18 11h — 1", "18 23h 35 1"],
            ),
            (
                json!({"series": {"bucket": "day", "splitBy": "model"}}),
                &[
                    "18 00h 215+ 4 | haiku — 1 | opus 215 3",
                    "20 00h — 2 | haiku — 1 | Unknown model — 1",
                    "21 00h 240 2 | haiku 240 2",
                ],
            ),
            (
                json!({"series": {"bucket": "day", "splitBy": "task"}}),
                &[
                    "18 00h 215+ 4 | Parent 120 1 | Parent › Child 60+ 2 | \
                     Workspace chat (no task) 35 1",
                    "20 00h — 2 | Other — 2",
                    "21 00h 240 2 | Other 240 1 | Parent 0 1",
                ],
            ),
            // A measured zero is a bucket.
            (
                json!({"series": {"bucket": "day"}, "models": haiku,
                    "tasks": task("P", false, false)}),
                &["21 00h 0 1"],
            ),
            (
                json!({"series": {"bucket": "day", "splitBy": "task"}, "models": haiku,
                    "purposes": ["summary"]}),
                &[],
            ),
        ];
        for (fields, expected) in cases {
            let report = report(&mut db, fields.clone()).await;
            assert_eq!(charted(&report), expected, "{fields}");
        }
        let report = report(&mut db, json!({"series": {"bucket": "day"}})).await;
        let friday = &report["series"]["buckets"][0]["counts"];
        assert_eq!(friday["counted"], "3");
        assert_eq!(
            friday["cacheRead"],
            json!({"value": "40", "reporters": "2"})
        );
        assert_eq!(friday["reasoning"], json!({"value": "5", "reporters": "1"}));
        assert!(friday.get("cacheWrite").is_none());
    }

    #[tokio::test]
    async fn usage_analytics_gives_other_a_series_only_above_seven_values() {
        let (_root, mut db) = nine_models().await;
        let fields = json!({"series": {"bucket": "day", "splitBy": "model"}});
        assert_eq!(
            charted(&report(&mut db, fields.clone()).await),
            [
                "18 00h 351+ 9 | m1 80 1 | m2 70 1 | m3 60 1 | m4 50 1 | m5 40 1 | m6 30 1 \
              | Other (3) 21+ 3"
            ]
        );
        sqlx::query("DELETE FROM assistant_usage WHERE attempt_id IN ('r8','r9')")
            .execute(&mut *db)
            .await
            .unwrap();
        let seven = report(&mut db, fields).await;
        assert_eq!(seven["series"]["keys"].as_array().unwrap().len(), 7);
        assert_eq!(seven["series"]["otherValues"], 0);
    }

    /// Runs a report as `load` does, but cancelled or past its deadline from
    /// progress callback `stop_at` on. Also returns the number of callbacks.
    async fn stopped(
        root: &Path,
        query: &Value,
        stop_at: usize,
        cancel: bool,
    ) -> (Result<Value, Failure>, usize) {
        let options = SqliteConnectOptions::new().filename(data_path(root));
        let mut db = SqliteConnection::connect_with(&options).await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let token = CancellationToken::new();
        let later = Instant::now() + Duration::from_secs(3600);
        db.lock_handle()
            .await
            .unwrap()
            .set_progress_handler(100, move || {
                let stop = seen.fetch_add(1, Ordering::Relaxed) + 1 >= stop_at;
                if stop && cancel {
                    token.cancel();
                }
                let deadline = if stop { Instant::now() } else { later };
                check_read(&token, deadline).is_ok()
            });
        let result = try_report(&mut db, query.clone()).await;
        db.close().await.unwrap();
        (result, calls.load(Ordering::Relaxed))
    }

    #[tokio::test]
    async fn usage_analytics_stops_inside_either_statement() {
        let (root, mut db) = database(TASKS).await;
        insert(
            &mut db,
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2000)
             SELECT i,1797588000000+i,'P','chat','c1','m',NULL,NULL,1,0,NULL,NULL FROM n",
        )
        .await;
        let facets = query(json!({}));
        let series = query(json!({"series": {"bucket": "day", "splitBy": "model"}}));
        let (result, facets_end) = stopped(root.path(), &facets, usize::MAX, false).await;
        assert!(result.is_ok());
        let (result, series_end) = stopped(root.path(), &series, usize::MAX, false).await;
        assert!(result.is_ok());
        // The series runs last, so these fall halfway into each statement.
        for stop_at in [facets_end / 2, facets_end.midpoint(series_end)] {
            for cancel in [true, false] {
                let (result, calls) = stopped(root.path(), &series, stop_at, cancel).await;
                assert_eq!(result, Err(Failure::Unavailable));
                assert_eq!(calls, stop_at, "SQLite kept running");
            }
        }
    }

    /// The frontend tests render the same files.
    async fn assert_fixture(db: &mut SqliteConnection, fixture: &str) {
        let mut fixture: Value = serde_json::from_str(fixture).unwrap();
        fixture["query"]["requestId"] = fixture["report"]["requestId"].clone();
        let mut report = try_report(db, fixture["query"].clone()).await.unwrap();
        report["sources"][0]["readMs"] = fixture["report"]["sources"][0]["readMs"].clone();
        assert_eq!(report, fixture["report"], "{}", fixture["query"]);
    }

    #[tokio::test]
    async fn usage_analytics_matches_the_frontend_fixtures() {
        macro_rules! fixture {
            ($name:literal) => {
                include_str!(concat!(
                    "../../../../../src/components/Usage/fixtures/",
                    $name
                ))
            };
        }
        let (_root, mut db) = four_days().await;
        assert_fixture(&mut db, fixture!("daily.json")).await;
        assert_fixture(&mut db, fixture!("provider-by-model.json")).await;
        assert_fixture(&mut db, fixture!("task-with-subtasks.json")).await;
        let (_root, mut db) = nine_models().await;
        assert_fixture(&mut db, fixture!("other-with-gaps.json")).await;
    }
}

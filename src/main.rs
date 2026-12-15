#[cfg(unix)]
mod capture;
mod coverage;
mod drift;
mod view;

use axum::{
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Extension, Json, Router,
};
use rmcp::transport::{
    streamable_http_server::session::never::NeverSessionManager, StreamableHttpServerConfig,
    StreamableHttpService,
};
use rmcp::{handler::server::wrapper::Parameters, schemars, tool, tool_router};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    env,
    io::Read,
    path::Path as FilePath,
    sync::{Arc, Mutex},
};
use subtle::ConstantTimeEq;

type Db = Arc<Mutex<Connection>>;
type ApiError = (StatusCode, &'static str);
type Identities = Arc<HashMap<String, String>>;

const PROXY_USAGE: &str =
    "usage: loomboard proxy --listen <loopback addr:port> --upstream <host:port>";
const PROXY_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn read_context_identities(path: &FilePath) -> Result<HashMap<String, String>, &'static str> {
    let mut file = std::fs::File::open(path).map_err(|_| "cannot open context identities")?;
    let metadata = file
        .metadata()
        .map_err(|_| "cannot inspect context identities")?;
    if !metadata.is_file() {
        return Err("context identities must be a regular file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("context identities file must be private");
        }
    }
    let mut contents = String::new();
    file.read_to_string(&mut contents)
        .map_err(|_| "cannot read context identities")?;
    serde_json::from_str(&contents).map_err(|_| "invalid context identity configuration")
}

#[derive(Clone, Default)]
struct ContextIdentities(Identities);

fn actor(headers: &HeaderMap, identities: &Identities) -> Result<String, ApiError> {
    let token = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("Bearer"))
        .map(|(_, token)| token.trim_start_matches(' '))
        .ok_or((StatusCode::UNAUTHORIZED, "authentication required"))?;
    identities
        .iter()
        .find_map(|(name, expected)| {
            if bool::from(expected.as_bytes().ct_eq(token.as_bytes())) {
                Some(name.clone())
            } else {
                None
            }
        })
        .ok_or((StatusCode::UNAUTHORIZED, "authentication required"))
}

fn purge_old_entries(db: &Connection, pin_pending: bool) -> rusqlite::Result<usize> {
    if !pin_pending {
        return db.execute(
            "DELETE FROM entries WHERE created_at < unixepoch()-7776000",
            [],
        );
    }
    db.execute("DELETE FROM entries WHERE created_at < unixepoch()-7776000 AND NOT EXISTS (SELECT 1 FROM handoffs h, json_each(CASE WHEN json_valid(h.content) THEN h.content ELSE '{}' END, '$.context_refs') ref WHERE h.format='signal-v1' AND h.acknowledged_at IS NULL AND h.cancelled_at IS NULL AND ref.value = entries.id)", [])
}

fn migrate_handoffs(db: &mut Connection) -> rusqlite::Result<()> {
    let tx = db.transaction()?;
    let has_format: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('handoffs') WHERE name='format')",
        [],
        |r| r.get(0),
    )?;
    if !has_format {
        tx.execute(
            "ALTER TABLE handoffs ADD COLUMN format TEXT NOT NULL DEFAULT 'legacy'",
            [],
        )?;
    }
    let has_cancelled: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('handoffs') WHERE name='cancelled_at')",
        [],
        |r| r.get(0),
    )?;
    if !has_cancelled {
        tx.execute("ALTER TABLE handoffs ADD COLUMN cancelled_at INTEGER", [])?;
    }
    let has_created: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('handoffs') WHERE name='created_at')",
        [],
        |r| r.get(0),
    )?;
    if !has_created {
        tx.execute("ALTER TABLE handoffs ADD COLUMN created_at INTEGER", [])?;
    }
    // A rolled-back writer can insert rows without a timestamp.
    tx.execute(
        "UPDATE handoffs SET created_at=unixepoch() WHERE created_at IS NULL",
        [],
    )?;
    tx.commit()
}

fn canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == b'-'
            } else {
                c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
            }
        })
}

fn migrate_entries(db: &mut Connection) -> rusqlite::Result<()> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let has_item: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('entries') WHERE name = 'item')",
        [],
        |row| row.get(0),
    )?;
    if !has_item {
        tx.execute("ALTER TABLE entries ADD COLUMN item TEXT", [])?;
    }
    let has_id: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('entries') WHERE name = 'id' AND type = 'INTEGER' AND pk = 1)",
        [],
        |row| row.get(0),
    )?;
    if !has_id {
        tx.execute_batch("CREATE TABLE entries_new(id INTEGER PRIMARY KEY AUTOINCREMENT, actor TEXT NOT NULL, topic TEXT NOT NULL, content TEXT NOT NULL, created_at INTEGER NOT NULL, item TEXT); INSERT INTO entries_new(id, actor, topic, content, created_at, item) SELECT rowid, actor, topic, content, created_at, item FROM entries; DROP TABLE entries; ALTER TABLE entries_new RENAME TO entries;")?;
    }
    let has_recipient: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('entries') WHERE name = 'recipient')",
        [],
        |row| row.get(0),
    )?;
    if !has_recipient {
        tx.execute("ALTER TABLE entries ADD COLUMN recipient TEXT", [])?;
    }
    tx.commit()
}

#[derive(Deserialize, Serialize, schemars::JsonSchema)]
struct Card {
    state: String,
    last_step: String,
    next_step: String,
    eta: String,
    blocker: String,
    links: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Handoff {
    id: String,
    recipient: String,
    action: String,
    context_refs: Vec<i64>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Signal {
    action: String,
    context_refs: Vec<i64>,
}

#[derive(Deserialize, Serialize, schemars::JsonSchema)]
struct Entry {
    topic: String,
    content: String,
    item: Option<String>,
    /// Advisory addressee hint for subscribers; entries stay publicly readable.
    to: Option<String>,
}

async fn add_entry(
    State(db): State<Db>,
    Extension(identities): Extension<Identities>,
    Extension(context_identities): Extension<ContextIdentities>,
    headers: HeaderMap,
    Json(entry): Json<Entry>,
) -> Result<StatusCode, ApiError> {
    insert_entry(db, identities, context_identities, headers, entry)?;
    Ok(StatusCode::CREATED)
}

fn insert_entry(
    db: Db,
    identities: Identities,
    context_identities: ContextIdentities,
    headers: HeaderMap,
    entry: Entry,
) -> Result<i64, ApiError> {
    let actor = actor(&headers, &identities).or_else(|_| actor(&headers, &context_identities.0))?;
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    db.execute(
        "INSERT INTO entries(actor, topic, content, item, recipient, created_at) VALUES (?1, ?2, ?3, ?4, ?5, unixepoch())",
        params![actor, entry.topic, entry.content, entry.item, entry.to],
    )
    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    Ok(db.last_insert_rowid())
}

const DECISIONS_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS decisions(id INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT NOT NULL, tags TEXT, scope TEXT, source_url TEXT, supersedes_id INTEGER, status TEXT NOT NULL DEFAULT 'active', expected_state TEXT, actor TEXT, dedupe_key TEXT UNIQUE, created_at INTEGER NOT NULL DEFAULT (unixepoch()));";

fn db_err<E>(_: E) -> ApiError {
    (StatusCode::INTERNAL_SERVER_ERROR, "database error")
}

/// A durable decision or wait. Summaries and links only; decisions never expire.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
struct Decision {
    /// Short summary, at most 500 characters.
    text: String,
    tags: Option<Vec<String>>,
    /// Bot or project names this applies to; empty means global.
    scope: Option<Vec<String>>,
    source_url: Option<String>,
    /// Marks this earlier decision as superseded.
    supersedes_id: Option<i64>,
    /// `active` (default) or `waiting-on:<who>`.
    status: Option<String>,
    /// Free-form JSON describing the state this decision expects.
    expected_state: Option<serde_json::Value>,
    /// Optional idempotency key: a repeat call returns the existing decision's id.
    dedupe_key: Option<String>,
}

fn list_ok(items: &[String]) -> bool {
    items.len() <= 20
        && items
            .iter()
            .all(|s| !s.is_empty() && s.chars().count() <= 64)
}

fn insert_decision(
    db: Db,
    identities: Identities,
    headers: HeaderMap,
    d: Decision,
) -> Result<i64, ApiError> {
    let actor = actor(&headers, &identities)?;
    let status = d.status.unwrap_or_else(|| "active".into());
    let tags = d.tags.unwrap_or_default();
    let scope = d.scope.unwrap_or_default();
    let expected = d.expected_state.map(|v| v.to_string());
    if d.text.trim().is_empty()
        || d.text.chars().count() > 500
        || !list_ok(&tags)
        || !list_ok(&scope)
        || d.source_url
            .as_ref()
            .is_some_and(|u| u.chars().count() > 500)
        || expected.as_ref().is_some_and(|e| e.chars().count() > 2000)
        || d.dedupe_key
            .as_ref()
            .is_some_and(|k| k.is_empty() || k.chars().count() > 128)
        || !(status == "active"
            || status
                .strip_prefix("waiting-on:")
                .is_some_and(|who| !who.is_empty() && who.chars().count() <= 64))
    {
        return Err((StatusCode::BAD_REQUEST, "invalid decision"));
    }
    let mut db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let tx = db.transaction().map_err(db_err)?;
    if let Some(key) = &d.dedupe_key {
        let existing = tx.query_row("SELECT id FROM decisions WHERE dedupe_key=?1", [key], |r| {
            r.get(0)
        });
        match existing {
            Ok(id) => return Ok(id),
            Err(rusqlite::Error::QueryReturnedNoRows) => {}
            Err(e) => return Err(db_err(e)),
        }
    }
    if let Some(old) = d.supersedes_id {
        retire(&tx, old)?;
    }
    tx.execute(
        "INSERT INTO decisions(text, tags, scope, source_url, supersedes_id, status, expected_state, actor, dedupe_key) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![d.text.trim(), serde_json::json!(tags).to_string(), serde_json::json!(scope).to_string(), d.source_url, d.supersedes_id, status, expected, actor, d.dedupe_key],
    )
    .map_err(db_err)?;
    let id = tx.last_insert_rowid();
    tx.commit().map_err(db_err)?;
    Ok(id)
}

async fn add_decision(
    State(db): State<Db>,
    Extension(identities): Extension<Identities>,
    headers: HeaderMap,
    Json(d): Json<Decision>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let id = insert_decision(db, identities, headers, d)?;
    Ok((StatusCode::CREATED, Json(serde_json::json!({ "id": id }))))
}

fn supersede_decision(
    db: &Db,
    identities: &Identities,
    headers: &HeaderMap,
    id: i64,
) -> Result<(), ApiError> {
    actor(headers, identities)?;
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    retire(&db, id)
}

/// Marks a decision superseded; a missing target is 404, an already superseded one 409.
fn retire(db: &Connection, id: i64) -> Result<(), ApiError> {
    let n = db
        .execute(
            "UPDATE decisions SET status='superseded' WHERE id=?1 AND status<>'superseded'",
            [id],
        )
        .map_err(db_err)?;
    if n == 0 {
        let exists: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM decisions WHERE id=?1)",
                [id],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        return Err(if exists {
            (StatusCode::CONFLICT, "decision already superseded")
        } else {
            (StatusCode::NOT_FOUND, "unknown decision")
        });
    }
    Ok(())
}

async fn supersede(
    State(db): State<Db>,
    Extension(identities): Extension<Identities>,
    headers: HeaderMap,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    supersede_decision(&db, &identities, &headers, id)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize, schemars::JsonSchema)]
struct DecisionQuery {
    /// Space-separated words, all matched case-insensitively against text and tags.
    q: Option<String>,
    /// Bot or project name; also returns global (empty scope) decisions.
    scope: Option<String>,
    /// Include superseded decisions (default false).
    include_superseded: Option<bool>,
    /// Page size, 1 to 200 (default 50, or 100 with only a scope).
    limit: Option<i64>,
    /// Rows to skip, newest first (default 0).
    offset: Option<i64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ScopeName {
    scope: String,
}

fn json_col(raw: Option<String>) -> serde_json::Value {
    raw.and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(serde_json::Value::Null)
}

async fn decisions(
    State(db): State<Db>,
    Query(filter): Query<DecisionQuery>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    find_decisions(db, filter, DecisionRead::Page)
}

/// Decisions matching the words plus those for the scope, in one call.
async fn preflight(
    State(db): State<Db>,
    Query(mut filter): Query<DecisionQuery>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    // A single capped check: paging applies only to the plain decisions read.
    filter.limit = None;
    filter.offset = None;
    find_decisions(db, filter, DecisionRead::Preflight)
}

enum DecisionRead {
    Page,
    Preflight,
    FullScope,
}

fn find_decisions(
    db: Db,
    filter: DecisionQuery,
    read: DecisionRead,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    let mut sql = String::from("SELECT id, text, tags, scope, source_url, supersedes_id, status, expected_state, actor, created_at FROM decisions WHERE 1=1");
    let mut args: Vec<String> = Vec::new();
    if filter.include_superseded != Some(true) {
        sql.push_str(" AND status<>'superseded'");
    }
    let mut words = Vec::new();
    for word in filter.q.as_deref().unwrap_or_default().split_whitespace() {
        let like = word
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        args.push(format!("%{like}%"));
        let n = args.len();
        words.push(format!(
            "(text LIKE ?{n} ESCAPE '\\' OR COALESCE(tags,'') LIKE ?{n} ESCAPE '\\')"
        ));
    }
    let words = (!words.is_empty()).then(|| format!("({})", words.join(" AND ")));
    let scoped = filter.scope.map(|scope| {
        args.push(scope);
        format!("(COALESCE(json_array_length(scope),0)=0 OR EXISTS (SELECT 1 FROM json_each(scope) WHERE value=?{}))", args.len())
    });
    let preflight = matches!(read, DecisionRead::Preflight);
    let default_limit = if scoped.is_some() && !preflight {
        100
    } else {
        50
    };
    let glue = if preflight { " OR " } else { " AND " };
    let conds: Vec<String> = words.into_iter().chain(scoped).collect();
    if !conds.is_empty() {
        sql.push_str(&format!(" AND ({})", conds.join(glue)));
    }
    sql.push_str(" ORDER BY id DESC");
    if !matches!(read, DecisionRead::FullScope) {
        let limit = filter.limit.unwrap_or(default_limit).clamp(1, 200);
        let offset = filter.offset.unwrap_or(0).max(0);
        sql.push_str(&format!(" LIMIT {limit} OFFSET {offset}"));
    }
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let mut stmt = db.prepare(&sql).map_err(db_err)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args), |row| {
            Ok(serde_json::json!({"id":row.get::<_,i64>(0)?, "text":row.get::<_,String>(1)?, "tags":json_col(row.get(2)?), "scope":json_col(row.get(3)?), "source_url":row.get::<_,Option<String>>(4)?, "supersedes_id":row.get::<_,Option<i64>>(5)?, "status":row.get::<_,String>(6)?, "expected_state":json_col(row.get(7)?), "actor":row.get::<_,Option<String>>(8)?, "created_at":row.get::<_,i64>(9)?}))
        })
        .map_err(db_err)?;
    Ok(Json(rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?))
}

#[derive(Deserialize)]
struct CorrectionQuery {
    days: Option<i64>,
}

fn repeat_corrections(db: &Connection, days: i64) -> rusqlite::Result<i64> {
    db.query_row("SELECT COUNT(*) FROM decisions n JOIN decisions o ON o.id=n.supersedes_id WHERE n.created_at - o.created_at <= ?1 * 86400 AND NOT EXISTS (SELECT value FROM json_each(COALESCE(n.scope,'[]')) EXCEPT SELECT value FROM json_each(COALESCE(o.scope,'[]'))) AND NOT EXISTS (SELECT value FROM json_each(COALESCE(o.scope,'[]')) EXCEPT SELECT value FROM json_each(COALESCE(n.scope,'[]')))", [days], |r| r.get(0))
}

async fn corrections(
    State(db): State<Db>,
    Query(q): Query<CorrectionQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let days = q.days.unwrap_or(14).clamp(1, 365);
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let count = repeat_corrections(&db, days).map_err(db_err)?;
    Ok(Json(serde_json::json!({"days": days, "count": count})))
}

#[derive(Default, Deserialize, schemars::JsonSchema)]
struct EntryFilter {
    actor: Option<String>,
    topic: Option<String>,
    item: Option<String>,
    /// Advisory addressee filter, exact match.
    to: Option<String>,
    /// Return entries with a larger id, oldest first.
    after_id: Option<i64>,
    since: Option<i64>,
    until: Option<i64>,
    before_time: Option<i64>,
    before_id: Option<i64>,
}

async fn entries(
    State(db): State<Db>,
    Query(filter): Query<EntryFilter>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    if filter.before_time.is_some() != filter.before_id.is_some() {
        return Err((StatusCode::BAD_REQUEST, "both cursor values are required"));
    }
    if filter.after_id.is_some() && filter.before_id.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "after_id cannot be combined with before cursor",
        ));
    }
    let (after, order) = if filter.after_id.is_some() {
        ("id > ?9", "id ASC")
    } else {
        ("?9 IS NULL", "created_at DESC, id DESC")
    };
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let mut stmt = db.prepare(&format!("SELECT actor, topic, content, created_at, item, id, recipient FROM entries WHERE created_at >= unixepoch() - 7776000 AND (?1 IS NULL OR actor = ?1) AND (?2 IS NULL OR topic = ?2) AND (?3 IS NULL OR created_at >= ?3) AND (?4 IS NULL OR created_at < ?4) AND (?5 IS NULL OR item = ?5) AND (?6 IS NULL OR (created_at, id) < (?6, ?7)) AND (?8 IS NULL OR recipient = ?8) AND {after} ORDER BY {order} LIMIT 200")).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    let rows = stmt.query_map(params![filter.actor, filter.topic, filter.since, filter.until, filter.item, filter.before_time, filter.before_id, filter.to, filter.after_id], |row| Ok(serde_json::json!({"actor": row.get::<_, String>(0)?, "topic": row.get::<_, String>(1)?, "content": row.get::<_, String>(2)?, "created_at": row.get::<_, i64>(3)?, "item": row.get::<_, Option<String>>(4)?, "id": row.get::<_, i64>(5)?, "to": row.get::<_, Option<String>>(6)?}))).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    Ok(Json(rows.collect::<Result<Vec<_>, _>>().map_err(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "database error")
    })?))
}

async fn get_handoff(
    State(db): State<Db>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let (id, sender, recipient, content, acknowledged_at, format, cancelled_at): (String,String,String,String,Option<i64>,String,Option<i64>) = db.query_row("SELECT id, sender, recipient, content, acknowledged_at, format, cancelled_at FROM handoffs WHERE id=?1", [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?))).map_err(|e| match e { rusqlite::Error::QueryReturnedNoRows => (StatusCode::NOT_FOUND, "unknown handoff"), _ => (StatusCode::INTERNAL_SERVER_ERROR, "database error") })?;
    let mut result = serde_json::json!({"id":id, "sender":sender, "recipient":recipient, "acknowledged_at":acknowledged_at});
    if format == "signal-v1" {
        let signal: Signal = serde_json::from_str(&content)
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "invalid stored signal"))?;
        result["action"] = signal.action.into();
        result["context_refs"] = serde_json::json!(signal.context_refs);
        result["cancelled_at"] = serde_json::json!(cancelled_at);
    } else if format == "legacy" {
        result["content"] = content.into();
    } else {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, "unknown handoff format"));
    }
    Ok(Json(result))
}

async fn get_entry(
    State(db): State<Db>,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    db.query_row("SELECT id, actor, topic, content, created_at, item, recipient FROM entries WHERE id=?1 AND (created_at >= unixepoch()-7776000 OR EXISTS (SELECT 1 FROM handoffs h, json_each(CASE WHEN json_valid(h.content) THEN h.content ELSE '{}' END, '$.context_refs') ref WHERE h.format='signal-v1' AND h.acknowledged_at IS NULL AND h.cancelled_at IS NULL AND ref.value=entries.id))", [id], |row| Ok(Json(serde_json::json!({"id":row.get::<_,i64>(0)?, "actor":row.get::<_,String>(1)?, "topic":row.get::<_,String>(2)?, "content":row.get::<_,String>(3)?, "created_at":row.get::<_,i64>(4)?, "item":row.get::<_,Option<String>>(5)?, "to":row.get::<_,Option<String>>(6)?})))).map_err(|e| match e { rusqlite::Error::QueryReturnedNoRows => (StatusCode::NOT_FOUND, "unknown context entry"), _ => (StatusCode::INTERNAL_SERVER_ERROR, "database error") })
}

async fn acknowledge(
    State(db): State<Db>,
    Extension(identities): Extension<Identities>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let actor = actor(&headers, &identities)?;
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let n = db.execute("UPDATE handoffs SET acknowledged_at=COALESCE(acknowledged_at, unixepoch()) WHERE id=?1 AND recipient=?2 AND cancelled_at IS NULL", params![id, actor]).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    if n == 0 {
        return Err((StatusCode::NOT_FOUND, "unknown handoff"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel_handoff(
    State(db): State<Db>,
    Extension(identities): Extension<Identities>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let actor = actor(&headers, &identities)?;
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let n = db.execute("UPDATE handoffs SET cancelled_at=COALESCE(cancelled_at, unixepoch()) WHERE id=?1 AND sender=?2 AND acknowledged_at IS NULL AND format='signal-v1'", params![id, actor]).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    if n == 0 {
        return Err((StatusCode::NOT_FOUND, "unknown handoff"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn put_card(
    State(db): State<Db>,
    Extension(identities): Extension<Identities>,
    headers: HeaderMap,
    Json(card): Json<Card>,
) -> Result<StatusCode, ApiError> {
    let actor = actor(&headers, &identities)?;
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let body =
        serde_json::to_string(&card).map_err(|_| (StatusCode::BAD_REQUEST, "invalid card"))?;
    db.execute("INSERT INTO cards(actor, body, updated_at) VALUES (?1, ?2, unixepoch()) ON CONFLICT(actor) DO UPDATE SET body=excluded.body, updated_at=excluded.updated_at", params![actor, body]).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn claim_card(
    State(db): State<Db>,
    Extension(identities): Extension<Identities>,
    headers: HeaderMap,
    Path(card): Path<String>,
) -> Result<StatusCode, ApiError> {
    let claimant = actor(&headers, &identities)?;
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let changed = db.execute("INSERT INTO card_claims(card, claimant) SELECT actor, ?2 FROM cards WHERE actor = ?1 ON CONFLICT(card) DO UPDATE SET claimant = excluded.claimant WHERE claimant = excluded.claimant", params![card, claimant]).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    if changed == 0 {
        return Err((StatusCode::CONFLICT, "card unavailable"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn release_card(
    State(db): State<Db>,
    Extension(identities): Extension<Identities>,
    headers: HeaderMap,
    Path(card): Path<String>,
) -> Result<StatusCode, ApiError> {
    let claimant = actor(&headers, &identities)?;
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let changed = db
        .execute(
            "DELETE FROM card_claims WHERE card = ?1 AND claimant = ?2",
            params![card, claimant],
        )
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    if changed == 0 {
        return Err((StatusCode::NOT_FOUND, "claim not found"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn cards(State(db): State<Db>) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let mut stmt = db
        .prepare("SELECT cards.body, cards.updated_at, cards.actor, card_claims.claimant FROM cards LEFT JOIN card_claims ON card_claims.card = cards.actor ORDER BY cards.actor")
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    let rows = stmt
        .query_map([], |row| {
            let body: String = row.get(0)?;
            let updated_at: i64 = row.get(1)?;
            let actor: String = row.get(2)?;
            let mut card = serde_json::from_str::<serde_json::Value>(&body).unwrap_or_default();
            if let Some(object) = card.as_object_mut() {
                object.insert("actor".into(), actor.into());
            }
            Ok(serde_json::json!({"card": card, "updated_at": updated_at, "claimed_by": row.get::<_, Option<String>>(3)?}))
        })
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    Ok(Json(rows.collect::<Result<Vec<_>, _>>().map_err(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "database error")
    })?))
}

async fn handoff(
    State(db): State<Db>,
    Extension(identities): Extension<Identities>,
    headers: HeaderMap,
    Json(h): Json<Handoff>,
) -> Result<StatusCode, ApiError> {
    let actor = actor(&headers, &identities)?;
    if !identities.contains_key(&h.recipient) {
        return Err((StatusCode::BAD_REQUEST, "unknown recipient"));
    }
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    if !canonical_uuid(&h.id)
        || h.action.trim().is_empty()
        || h.action.len() > 160
        || h.action
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        || h.context_refs.is_empty()
        || h.context_refs.len() > 20
        || h.context_refs.iter().any(|id| *id <= 0)
    {
        return Err((StatusCode::BAD_REQUEST, "invalid signal"));
    }
    let unique: HashSet<_> = h.context_refs.iter().collect();
    if unique.len() != h.context_refs.len() {
        return Err((StatusCode::BAD_REQUEST, "duplicate context references"));
    }
    for id in &h.context_refs {
        let exists: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM entries WHERE id=?1 AND created_at >= unixepoch()-7776000)", [id], |r| r.get(0)).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
        if !exists {
            return Err((StatusCode::BAD_REQUEST, "unknown context reference"));
        }
    }
    let content = serde_json::to_string(&Signal {
        action: h.action,
        context_refs: h.context_refs,
    })
    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "encoding error"))?;
    let changed = db.execute("INSERT INTO handoffs(id, sender, recipient, content, format, created_at) VALUES (?1, ?2, ?3, ?4, 'signal-v1', unixepoch()) ON CONFLICT(id) DO NOTHING", params![h.id, actor, h.recipient, content]).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    if changed == 0 {
        return Err((StatusCode::CONFLICT, "handoff id already exists"));
    }
    Ok(StatusCode::CREATED)
}

async fn pending(
    State(db): State<Db>,
    Path(recipient): Path<String>,
) -> Result<Json<Vec<String>>, ApiError> {
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let mut stmt = db
        .prepare(
            "SELECT id FROM handoffs WHERE recipient=?1 AND acknowledged_at IS NULL AND cancelled_at IS NULL ORDER BY rowid",
        )
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    let rows = stmt
        .query_map([recipient], |row| row.get(0))
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    Ok(Json(rows.collect::<Result<Vec<_>, _>>().map_err(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "database error")
    })?))
}

const DEFAULT_STALE_SECONDS: i64 = 3600;

#[derive(Default, Deserialize, schemars::JsonSchema)]
struct StaleQuery {
    /// Minimum age in seconds (default 3600).
    older_than: Option<i64>,
    /// Page size, 1 to 200 (default 50).
    limit: Option<i64>,
    /// Rows to skip, oldest first (default 0).
    offset: Option<i64>,
}

async fn stale(
    State(db): State<Db>,
    Query(q): Query<StaleQuery>,
) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    let older_than = q.older_than.unwrap_or(DEFAULT_STALE_SECONDS).max(0);
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let offset = q.offset.unwrap_or(0).max(0);
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let mut stmt = db.prepare("SELECT 'handoff', id, recipient, unixepoch()-created_at AS age FROM handoffs WHERE acknowledged_at IS NULL AND cancelled_at IS NULL AND created_at <= unixepoch()-?1 UNION ALL SELECT 'claim', card_claims.card, card_claims.claimant, unixepoch()-cards.updated_at FROM card_claims JOIN cards ON cards.actor = card_claims.card WHERE cards.updated_at <= unixepoch()-?1 ORDER BY age DESC, 2 LIMIT ?2 OFFSET ?3").map_err(db_err)?;
    let rows = stmt
        .query_map(params![older_than, limit, offset], |row| {
            Ok(serde_json::json!({"kind": row.get::<_, String>(0)?, "id": row.get::<_, String>(1)?, "owner": row.get::<_, String>(2)?, "age": row.get::<_, i64>(3)?}))
        })
        .map_err(db_err)?;
    Ok(Json(rows.collect::<Result<Vec<_>, _>>().map_err(db_err)?))
}

#[derive(Clone)]
struct BoardMcp {
    db: Db,
    identities: Identities,
    context_identities: ContextIdentities,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct HandoffId {
    id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct ContextId {
    id: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
struct CardId {
    card: String,
}

fn mcp_headers(context: &rmcp::service::RequestContext<rmcp::RoleServer>) -> HeaderMap {
    context
        .extensions
        .get::<axum::http::request::Parts>()
        .map(|parts| parts.headers.clone())
        .unwrap_or_default()
}

fn mcp_write_error((status, message): ApiError) -> rmcp::ErrorData {
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        rmcp::ErrorData::internal_error(message, None)
    } else {
        rmcp::ErrorData::invalid_request(message, None)
    }
}

#[tool_router(server_handler)]
impl BoardMcp {
    #[tool(description = "Cancel an unacknowledged signal sent by the authenticated agent")]
    async fn cancel_handoff(
        &self,
        Parameters(h): Parameters<HandoffId>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<String, rmcp::ErrorData> {
        cancel_handoff(
            State(self.db.clone()),
            Extension(self.identities.clone()),
            mcp_headers(&context),
            Path(h.id),
        )
        .await
        .map_err(mcp_write_error)?;
        Ok("handoff cancelled".into())
    }
    #[tool(description = "Read a context entry by ID")]
    async fn read_context_entry(
        &self,
        Parameters(entry): Parameters<ContextId>,
    ) -> Result<String, rmcp::ErrorData> {
        let Json(value) = get_entry(State(self.db.clone()), Path(entry.id))
            .await
            .map_err(mcp_write_error)?;
        serde_json::to_string(&value)
            .map_err(|_| rmcp::ErrorData::internal_error("board encoding failed", None))
    }
    #[tool(description = "List pending handoff IDs for the authenticated agent")]
    async fn list_pending_handoffs(
        &self,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<String, rmcp::ErrorData> {
        let recipient = actor(&mcp_headers(&context), &self.identities).map_err(mcp_write_error)?;
        let Json(result) = pending(State(self.db.clone()), Path(recipient))
            .await
            .map_err(mcp_write_error)?;
        serde_json::to_string(&result)
            .map_err(|_| rmcp::ErrorData::internal_error("board encoding failed", None))
    }

    #[tool(description = "Read a handoff by ID")]
    async fn read_handoff(
        &self,
        Parameters(h): Parameters<HandoffId>,
    ) -> Result<String, rmcp::ErrorData> {
        let Json(result) = get_handoff(State(self.db.clone()), Path(h.id))
            .await
            .map_err(mcp_write_error)?;
        serde_json::to_string(&result)
            .map_err(|_| rmcp::ErrorData::internal_error("board encoding failed", None))
    }

    #[tool(description = "Claim a card for the authenticated agent")]
    async fn claim_card(
        &self,
        Parameters(card): Parameters<CardId>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<String, rmcp::ErrorData> {
        claim_card(
            State(self.db.clone()),
            Extension(self.identities.clone()),
            mcp_headers(&context),
            Path(card.card),
        )
        .await
        .map_err(mcp_write_error)?;
        Ok("card claimed".into())
    }

    #[tool(description = "Release a card claimed by the authenticated agent")]
    async fn release_card(
        &self,
        Parameters(card): Parameters<CardId>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<String, rmcp::ErrorData> {
        release_card(
            State(self.db.clone()),
            Extension(self.identities.clone()),
            mcp_headers(&context),
            Path(card.card),
        )
        .await
        .map_err(mcp_write_error)?;
        Ok("claim released".into())
    }
    #[tool(description = "Write the authenticated agent's current card")]
    async fn write_card(
        &self,
        Parameters(card): Parameters<Card>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<String, rmcp::ErrorData> {
        put_card(
            State(self.db.clone()),
            Extension(self.identities.clone()),
            mcp_headers(&context),
            Json(card),
        )
        .await
        .map_err(mcp_write_error)?;
        Ok("card saved".into())
    }

    #[tool(description = "Append a context entry as the authenticated agent")]
    async fn write_context(
        &self,
        Parameters(entry): Parameters<Entry>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<String, rmcp::ErrorData> {
        let id = insert_entry(
            self.db.clone(),
            self.identities.clone(),
            self.context_identities.clone(),
            mcp_headers(&context),
            entry,
        )
        .map_err(mcp_write_error)?;
        Ok(format!("context saved: {id}"))
    }

    #[tool(description = "Create a handoff as the authenticated agent")]
    async fn create_handoff(
        &self,
        Parameters(h): Parameters<Handoff>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<String, rmcp::ErrorData> {
        handoff(
            State(self.db.clone()),
            Extension(self.identities.clone()),
            mcp_headers(&context),
            Json(h),
        )
        .await
        .map_err(mcp_write_error)?;
        Ok("handoff created".into())
    }

    #[tool(description = "Acknowledge a handoff addressed to the authenticated agent")]
    async fn ack_handoff(
        &self,
        Parameters(h): Parameters<HandoffId>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<String, rmcp::ErrorData> {
        acknowledge(
            State(self.db.clone()),
            Extension(self.identities.clone()),
            mcp_headers(&context),
            Path(h.id),
        )
        .await
        .map_err(mcp_write_error)?;
        Ok("handoff acknowledged".into())
    }
    #[tool(
        description = "Record a durable decision or wait (status waiting-on:<who>); supersedes_id retires an earlier one"
    )]
    async fn record_decision(
        &self,
        Parameters(d): Parameters<Decision>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<String, rmcp::ErrorData> {
        let id = insert_decision(
            self.db.clone(),
            self.identities.clone(),
            mcp_headers(&context),
            d,
        )
        .map_err(mcp_write_error)?;
        Ok(format!("decision saved: {id}"))
    }

    #[tool(
        description = "Search active and waiting decisions by space-separated words in text and tags, newest first"
    )]
    async fn search_decisions(
        &self,
        Parameters(filter): Parameters<DecisionQuery>,
    ) -> Result<String, rmcp::ErrorData> {
        let Json(result) = decisions(State(self.db.clone()), Query(filter))
            .await
            .map_err(mcp_write_error)?;
        serde_json::to_string(&result)
            .map_err(|_| rmcp::ErrorData::internal_error("board encoding failed", None))
    }

    #[tool(
        description = "List active and waiting decisions for a bot or project, plus global ones"
    )]
    async fn decisions_for_scope(
        &self,
        Parameters(s): Parameters<ScopeName>,
    ) -> Result<String, rmcp::ErrorData> {
        let filter = DecisionQuery {
            scope: Some(s.scope),
            ..Default::default()
        };
        let Json(result) = find_decisions(self.db.clone(), filter, DecisionRead::FullScope)
            .map_err(mcp_write_error)?;
        serde_json::to_string(&result)
            .map_err(|_| rmcp::ErrorData::internal_error("board encoding failed", None))
    }
    #[tool(description = "Mark a decision superseded by ID")]
    async fn supersede_decision(
        &self,
        Parameters(c): Parameters<ContextId>,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<String, rmcp::ErrorData> {
        supersede(
            State(self.db.clone()),
            Extension(self.identities.clone()),
            mcp_headers(&context),
            Path(c.id),
        )
        .await
        .map_err(mcp_write_error)?;
        Ok("decision superseded".into())
    }

    #[tool(
        description = "Before starting work: active and waiting decisions matching topic words (q) plus those for a scope, newest first"
    )]
    async fn preflight(
        &self,
        Parameters(filter): Parameters<DecisionQuery>,
    ) -> Result<String, rmcp::ErrorData> {
        let Json(result) = preflight(State(self.db.clone()), Query(filter))
            .await
            .map_err(mcp_write_error)?;
        serde_json::to_string(&result)
            .map_err(|_| rmcp::ErrorData::internal_error("board encoding failed", None))
    }

    #[tool(
        description = "List stale work, oldest first: unacknowledged handoffs and claimed cards not updated for older_than seconds"
    )]
    async fn list_stale_work(
        &self,
        Parameters(q): Parameters<StaleQuery>,
    ) -> Result<String, rmcp::ErrorData> {
        let Json(result) = stale(State(self.db.clone()), Query(q))
            .await
            .map_err(mcp_write_error)?;
        serde_json::to_string(&result)
            .map_err(|_| rmcp::ErrorData::internal_error("board encoding failed", None))
    }

    #[tool(description = "Read current board cards")]
    async fn read_cards(&self) -> Result<String, rmcp::ErrorData> {
        let Json(result) = cards(State(self.db.clone()))
            .await
            .map_err(|_| rmcp::ErrorData::internal_error("board read failed", None))?;
        serde_json::to_string(&result)
            .map_err(|_| rmcp::ErrorData::internal_error("board encoding failed", None))
    }

    #[tool(
        description = "Read context entries, optionally filtered by actor, topic, item and time"
    )]
    async fn read_context(
        &self,
        Parameters(filter): Parameters<EntryFilter>,
    ) -> Result<String, rmcp::ErrorData> {
        let Json(result) = entries(State(self.db.clone()), Query(filter))
            .await
            .map_err(|(status, message)| {
                if status == StatusCode::BAD_REQUEST {
                    rmcp::ErrorData::invalid_params(message, None)
                } else {
                    rmcp::ErrorData::internal_error("board read failed", None)
                }
            })?;
        serde_json::to_string(&result)
            .map_err(|_| rmcp::ErrorData::internal_error("board encoding failed", None))
    }
}

#[cfg(test)]
fn app(state: Db, identities: Identities) -> Router {
    app_with_context(state, identities, ContextIdentities::default())
}

async fn context_scope(
    State(scoped): State<ContextIdentities>,
    request: Request,
    next: Next,
) -> Response {
    if actor(request.headers(), &scoped.0).is_ok()
        && (request.method() != Method::POST || request.uri().path() != "/entries")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

fn app_with_context(
    state: Db,
    identities: Identities,
    context_identities: ContextIdentities,
) -> Router {
    let mcp_db = state.clone();
    let mcp_identities = identities.clone();
    let mcp_context_identities = context_identities.clone();
    let mut mcp_config = StreamableHttpServerConfig::default().enforce_origin_validation();
    mcp_config.legacy_session_mode = false;
    mcp_config.json_response = true;
    let mcp = StreamableHttpService::new(
        move || {
            Ok(BoardMcp {
                db: mcp_db.clone(),
                identities: mcp_identities.clone(),
                context_identities: mcp_context_identities.clone(),
            })
        },
        Arc::new(NeverSessionManager::default()),
        mcp_config,
    );
    Router::new()
        .nest_service("/mcp", mcp)
        .route("/", get(view::board))
        .route("/cards", get(cards).post(put_card))
        .route("/cards/{card}/claim", post(claim_card).delete(release_card))
        .route("/entries", get(entries).post(add_entry))
        .route("/entries/{id}", get(get_entry))
        .route("/decisions", get(decisions).post(add_decision))
        .route("/decisions/corrections", get(corrections))
        .route("/decisions/{id}/supersede", post(supersede))
        .route("/preflight", get(preflight))
        .route("/handoffs", post(handoff))
        .route("/handoffs/{id}", get(get_handoff))
        .route("/handoffs/{id}/ack", post(acknowledge))
        .route("/handoffs/{id}/cancel", post(cancel_handoff))
        .route("/pending/{recipient}", get(pending))
        .route("/stale", get(stale))
        .with_state(state)
        .layer(Extension(identities))
        .layer(Extension(context_identities.clone()))
        .layer(middleware::from_fn_with_state(
            context_identities,
            context_scope,
        ))
        .layer(middleware::map_response(
            |mut response: Response| async move {
                if response.status() == StatusCode::UNAUTHORIZED {
                    response.headers_mut().insert(
                        header::WWW_AUTHENTICATE,
                        header::HeaderValue::from_static("Bearer"),
                    );
                }
                response
            },
        ))
}

async fn serve_proxy(listener: tokio::net::TcpListener, upstream: String) {
    loop {
        let Ok((mut client, _)) = listener.accept().await else {
            continue;
        };
        let upstream = upstream.clone();
        tokio::spawn(async move {
            if let Ok(Ok(mut server)) = tokio::time::timeout(
                PROXY_CONNECT_TIMEOUT,
                tokio::net::TcpStream::connect(upstream),
            )
            .await
            {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            }
        });
    }
}

async fn proxy(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let [flag_listen, listen, flag_upstream, upstream] = args else {
        return Err(PROXY_USAGE.into());
    };
    let listen: std::net::SocketAddr = listen.parse()?;
    if flag_listen != "--listen" || flag_upstream != "--upstream" || !listen.ip().is_loopback() {
        return Err(PROXY_USAGE.into());
    }
    serve_proxy(
        tokio::net::TcpListener::bind(listen).await?,
        upstream.clone(),
    )
    .await;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str) {
        #[cfg(unix)]
        Some("capture") => capture::run(args.get(2)),
        Some("coverage") => std::process::exit(coverage::run(&args[2..])),
        _ => serve(),
    }
}

#[tokio::main]
async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().collect();
    if args.get(1).is_some_and(|command| command == "proxy") {
        return proxy(&args[2..]).await;
    }
    if args.get(1).is_some_and(|command| command == "drift-check") {
        return drift::run(&args[2..]).await;
    }
    let contents = std::fs::read_to_string(env::var("BOARD_IDENTITIES_FILE")?)?;
    let identities: HashMap<String, String> = serde_json::from_str(&contents).map_err(|error| {
        format!(
            "invalid identity configuration at line {}, column {}",
            error.line(),
            error.column()
        )
    })?;
    let context_identities: HashMap<String, String> =
        match env::var("BOARD_CONTEXT_IDENTITIES_FILE") {
            Ok(path) => read_context_identities(FilePath::new(&path))?,
            Err(env::VarError::NotPresent) => HashMap::new(),
            Err(_) => return Err("invalid context identity path".into()),
        };
    let tokens: HashSet<&String> = identities
        .values()
        .chain(context_identities.values())
        .collect();
    if identities.is_empty()
        || identities
            .keys()
            .chain(context_identities.keys())
            .any(|n| n.is_empty())
        || context_identities
            .keys()
            .any(|n| identities.contains_key(n))
        || tokens.len() != identities.len() + context_identities.len()
        || tokens.iter().any(|t| {
            t.len() < 32
                || !t
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        })
    {
        return Err("identity file must contain unique nonempty identities with distinct unpadded base64url tokens of at least 32 characters".into());
    }
    let mut db = Connection::open(env::var("BOARD_DB").unwrap_or_else(|_| "board.sqlite".into()))?;
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS cards(actor TEXT PRIMARY KEY, body TEXT NOT NULL, updated_at INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS handoffs(id TEXT PRIMARY KEY, sender TEXT NOT NULL, recipient TEXT NOT NULL, content TEXT NOT NULL, acknowledged_at INTEGER, format TEXT NOT NULL DEFAULT 'legacy', cancelled_at INTEGER); CREATE TABLE IF NOT EXISTS entries(actor TEXT NOT NULL, topic TEXT NOT NULL, content TEXT NOT NULL, created_at INTEGER NOT NULL);")?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS card_claims(card TEXT PRIMARY KEY, claimant TEXT NOT NULL);",
    )?;
    db.execute_batch(DECISIONS_SCHEMA)?;
    migrate_entries(&mut db)?;
    migrate_handoffs(&mut db)?;
    let pin_pending = match env::var("BOARD_PIN_PENDING_CONTEXT") {
        Ok(value) if value == "true" => true,
        Ok(value) if value == "false" => false,
        Err(env::VarError::NotPresent) => true,
        _ => return Err("invalid pending context retention setting".into()),
    };
    purge_old_entries(&db, pin_pending)?;
    let state = Arc::new(Mutex::new(db));
    let cleanup_db = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            interval.tick().await;
            if let Ok(db) = cleanup_db.lock() {
                if let Err(error) = purge_old_entries(&db, pin_pending) {
                    eprintln!("retention cleanup failed: {error}");
                }
            }
        }
    });
    let app = app_with_context(
        state,
        Arc::new(identities),
        ContextIdentities(Arc::new(context_identities)),
    );
    let port = env::var("BOARD_PORT")
        .unwrap_or_else(|_| "8787".into())
        .parse::<u16>()?;
    let listener = tokio::net::TcpListener::bind(("localhost", port)).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn proxy_forwards_bytes_both_ways() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (mut socket, _) = upstream.accept().await.unwrap();
            let mut buffer = [0; 4];
            socket.read_exact(&mut buffer).await.unwrap();
            socket.write_all(&buffer).await.unwrap();
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        tokio::spawn(serve_proxy(listener, upstream_addr));
        let mut client = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).await.unwrap();
        assert_eq!(reply, b"ping");
    }

    #[tokio::test]
    async fn competing_card_claims_have_one_owner() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE cards(actor TEXT PRIMARY KEY, body TEXT, updated_at INTEGER); CREATE TABLE card_claims(card TEXT PRIMARY KEY, claimant TEXT NOT NULL); INSERT INTO cards VALUES ('agent-a','{}',1)").unwrap();
        let router = app(
            Arc::new(Mutex::new(db)),
            Arc::new(HashMap::from([
                ("agent-a".into(), "a".repeat(32)),
                ("agent-b".into(), "b".repeat(32)),
            ])),
        );
        fn request(method: &str, token: char) -> Request<Body> {
            Request::builder()
                .method(method)
                .uri("/cards/agent-a/claim")
                .header(
                    "authorization",
                    format!("Bearer {}", token.to_string().repeat(32)),
                )
                .body(Body::empty())
                .unwrap()
        }
        let (a, b) = tokio::join!(
            router.clone().oneshot(request("POST", 'a')),
            router.clone().oneshot(request("POST", 'b'))
        );
        let (a, b) = (a.unwrap().status(), b.unwrap().status());
        assert!(matches!(
            (a, b),
            (StatusCode::NO_CONTENT, StatusCode::CONFLICT)
                | (StatusCode::CONFLICT, StatusCode::NO_CONTENT)
        ));
        let (owner, other) = if a == StatusCode::NO_CONTENT {
            ('a', 'b')
        } else {
            ('b', 'a')
        };
        assert_eq!(
            router
                .clone()
                .oneshot(request("DELETE", other))
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            router
                .clone()
                .oneshot(request("DELETE", owner))
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            router
                .oneshot(request("POST", other))
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn mcp_writes_use_request_identity_and_recipient() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE card_claims(card TEXT PRIMARY KEY, claimant TEXT NOT NULL); CREATE TABLE cards(actor TEXT PRIMARY KEY, body TEXT, updated_at INTEGER); CREATE TABLE handoffs(id TEXT PRIMARY KEY, sender TEXT, recipient TEXT, content TEXT, acknowledged_at INTEGER, format TEXT NOT NULL DEFAULT 'legacy', cancelled_at INTEGER, created_at INTEGER); CREATE TABLE entries(id INTEGER PRIMARY KEY, actor TEXT, topic TEXT, content TEXT, created_at INTEGER, item TEXT, recipient TEXT); INSERT INTO entries(id,actor,topic,content,created_at,item) VALUES (1,'agent-a','task','context',unixepoch(),NULL)").unwrap();
        let db = Arc::new(Mutex::new(db));
        let router = app(
            db.clone(),
            Arc::new(HashMap::from([
                ("agent-a".into(), "a".repeat(32)),
                ("agent-b".into(), "b".repeat(32)),
            ])),
        );
        async fn call(
            router: Router,
            token: Option<String>,
            name: &str,
            arguments: serde_json::Value,
        ) -> serde_json::Value {
            let mut request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "localhost")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-11-25");
            if let Some(token) = token {
                request = request.header("authorization", format!("Bearer {token}"));
            }
            let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}}).to_string();
            let response = router
                .oneshot(request.body(Body::from(body)).unwrap())
                .await
                .unwrap();
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap()
        }
        let card = serde_json::json!({"state":"active","last_step":"done","next_step":"test","eta":"soon","blocker":"none","links":"none"});
        let denied = call(router.clone(), None, "write_card", card.clone()).await;
        assert!(denied.get("error").is_some());
        let saved = call(router.clone(), Some("a".repeat(32)), "write_card", card).await;
        assert!(saved.get("result").is_some());
        assert_eq!(
            db.lock()
                .unwrap()
                .query_row("SELECT actor FROM cards", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "agent-a"
        );
        assert!(call(
            router.clone(),
            Some("a".repeat(32)),
            "claim_card",
            serde_json::json!({"card":"agent-a"})
        )
        .await
        .get("result")
        .is_some());
        assert!(call(
            router.clone(),
            Some("b".repeat(32)),
            "claim_card",
            serde_json::json!({"card":"agent-a"})
        )
        .await
        .get("error")
        .is_some());
        assert!(call(
            router.clone(),
            Some("a".repeat(32)),
            "release_card",
            serde_json::json!({"card":"agent-a"})
        )
        .await
        .get("result")
        .is_some());
        let context = call(
            router.clone(),
            Some("b".repeat(32)),
            "read_context_entry",
            serde_json::json!({"id":1}),
        )
        .await;
        assert!(context.to_string().contains("context"));
        let handoff = serde_json::json!({"id":"00000000-0000-4000-8000-000000000001","recipient":"agent-b","action":"work","context_refs":[1]});
        assert!(call(
            router.clone(),
            Some("a".repeat(32)),
            "create_handoff",
            handoff
        )
        .await
        .get("result")
        .is_some());
        assert!(call(
            router.clone(),
            None,
            "list_pending_handoffs",
            serde_json::json!({})
        )
        .await
        .get("error")
        .is_some());
        let sender_pending = call(
            router.clone(),
            Some("a".repeat(32)),
            "list_pending_handoffs",
            serde_json::json!({}),
        )
        .await;
        assert!(!sender_pending
            .to_string()
            .contains("00000000-0000-4000-8000-000000000001"));
        let recipient_pending = call(
            router.clone(),
            Some("b".repeat(32)),
            "list_pending_handoffs",
            serde_json::json!({}),
        )
        .await;
        assert!(recipient_pending
            .to_string()
            .contains("00000000-0000-4000-8000-000000000001"));
        let read = call(
            router.clone(),
            Some("b".repeat(32)),
            "read_handoff",
            serde_json::json!({"id":"00000000-0000-4000-8000-000000000001"}),
        )
        .await;
        assert!(read.to_string().contains("work"));
        assert!(call(
            router.clone(),
            Some("a".repeat(32)),
            "ack_handoff",
            serde_json::json!({"id":"00000000-0000-4000-8000-000000000001"})
        )
        .await
        .get("error")
        .is_some());
        assert!(call(
            router.clone(),
            Some("b".repeat(32)),
            "ack_handoff",
            serde_json::json!({"id":"00000000-0000-4000-8000-000000000001"})
        )
        .await
        .get("result")
        .is_some());
        let acknowledged = call(
            router,
            Some("b".repeat(32)),
            "list_pending_handoffs",
            serde_json::json!({}),
        )
        .await;
        assert!(!acknowledged
            .to_string()
            .contains("00000000-0000-4000-8000-000000000001"));
    }

    #[tokio::test]
    async fn mcp_write_context_returns_id_usable_as_context_ref() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE handoffs(id TEXT PRIMARY KEY, sender TEXT, recipient TEXT, content TEXT, acknowledged_at INTEGER, format TEXT NOT NULL DEFAULT 'legacy', cancelled_at INTEGER, created_at INTEGER); CREATE TABLE entries(id INTEGER PRIMARY KEY, actor TEXT, topic TEXT, content TEXT, created_at INTEGER, item TEXT); INSERT INTO entries VALUES (7,'agent-a','old','old',unixepoch(),NULL)").unwrap();
        migrate_entries(&mut db).unwrap();
        let db = Arc::new(Mutex::new(db));
        let router = app(
            db.clone(),
            Arc::new(HashMap::from([
                ("agent-a".into(), "a".repeat(32)),
                ("agent-b".into(), "b".repeat(32)),
            ])),
        );
        let call = |name: &str, arguments: serde_json::Value| {
            let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}}).to_string();
            let request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header("host", "localhost")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("mcp-protocol-version", "2025-11-25")
                .header("authorization", format!("Bearer {}", "a".repeat(32)))
                .body(Body::from(body))
                .unwrap();
            let router = router.clone();
            async move {
                let response = router.oneshot(request).await.unwrap();
                serde_json::from_slice::<serde_json::Value>(
                    &to_bytes(response.into_body(), usize::MAX).await.unwrap(),
                )
                .unwrap()
            }
        };
        let saved = call(
            "write_context",
            serde_json::json!({"topic":"task","content":"notes"}),
        )
        .await;
        let text = saved["result"]["content"][0]["text"].as_str().unwrap();
        let id: i64 = text
            .strip_prefix("context saved: ")
            .unwrap()
            .parse()
            .unwrap();
        let inserted: i64 = db
            .lock()
            .unwrap()
            .query_row("SELECT id FROM entries WHERE topic='task'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(id, inserted);
        assert_ne!(id, 7);
        let handoff = call(
            "create_handoff",
            serde_json::json!({"id":"00000000-0000-4000-8000-000000000003","recipient":"agent-b","action":"work","context_refs":[id]}),
        )
        .await;
        assert!(handoff.get("result").is_some(), "{handoff}");
        assert!(handoff["result"].get("isError").is_none_or(|e| e == false));
    }

    #[tokio::test]
    async fn mcp_exposes_board_read_tools() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE card_claims(card TEXT PRIMARY KEY, claimant TEXT NOT NULL); CREATE TABLE cards(actor TEXT, body TEXT, updated_at INTEGER); INSERT INTO cards VALUES ('agent-a','{}',1); CREATE TABLE entries(id INTEGER PRIMARY KEY, actor TEXT, topic TEXT, content TEXT, created_at INTEGER, item TEXT, recipient TEXT); INSERT INTO entries(id,actor,topic,content,created_at,item) VALUES (1,'agent-a','design','example',unixepoch(),'task-a')").unwrap();
        let router = app(Arc::new(Mutex::new(db)), Arc::new(HashMap::new()));
        let forbidden = router.clone().oneshot(Request::builder().method("POST").uri("/mcp").header("host", "localhost").header("origin", "https://untrusted.example").header("content-type", "application/json").header("accept", "application/json, text/event-stream").body(Body::from(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#)).unwrap()).await.unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
        let init = router.clone().oneshot(Request::builder().method("POST").uri("/mcp").header("host", "localhost").header("content-type", "application/json").header("accept", "application/json, text/event-stream").body(Body::from(r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#)).unwrap()).await.unwrap();
        assert_eq!(init.status(), StatusCode::OK);
        let list = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("mcp-protocol-version", "2025-11-25")
                    .body(Body::from(
                        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let list = to_bytes(list.into_body(), usize::MAX).await.unwrap();
        let list = std::str::from_utf8(&list).unwrap();
        assert!(list.contains("read_cards") && list.contains("read_context"));
        let response = router.clone().oneshot(Request::builder().method("POST").uri("/mcp").header("host", "localhost").header("content-type", "application/json").header("accept", "application/json, text/event-stream").header("mcp-protocol-version", "2025-11-25").body(Body::from(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_cards","arguments":{}}}"#)).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("agent-a"));
        let context = router.oneshot(Request::builder().method("POST").uri("/mcp").header("host", "localhost").header("content-type", "application/json").header("accept", "application/json, text/event-stream").header("mcp-protocol-version", "2025-11-25").body(Body::from(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_context","arguments":{"item":"task-a"}}}"#)).unwrap()).await.unwrap();
        let body = to_bytes(context.into_body(), usize::MAX).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("example"));
    }

    #[tokio::test]
    async fn context_pagination_keeps_entries_with_same_timestamp() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE entries(actor TEXT, topic TEXT, content TEXT, created_at INTEGER, item TEXT); WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<100) INSERT INTO entries SELECT 'agent-a','design','expired',unixepoch()-7776001,'task-a' FROM n; WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<201) INSERT INTO entries SELECT 'agent-a','design',cast(x as text),unixepoch(),'task-a' FROM n").unwrap();
        migrate_entries(&mut db).unwrap();
        let db = Arc::new(Mutex::new(db));
        let router = app(db.clone(), Arc::new(HashMap::new()));
        let first = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/entries?item=task-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let page: serde_json::Value =
            serde_json::from_slice(&to_bytes(first.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        let rows = page.as_array().unwrap();
        assert_eq!(rows.len(), 200);
        let cursor = &rows[199];
        {
            let db_guard = db.lock().unwrap();
            assert_eq!(purge_old_entries(&db_guard, false).unwrap(), 100);
            db_guard.execute_batch("VACUUM;").unwrap();
        }
        let uri = format!(
            "/entries?item=task-a&before_time={}&before_id={}",
            cursor["created_at"], cursor["id"]
        );
        let second = router
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let page: serde_json::Value =
            serde_json::from_slice(&to_bytes(second.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(page.as_array().unwrap().len(), 1);
        assert_eq!(page[0]["content"], "1");
    }

    #[tokio::test]
    async fn entries_migrate_and_filter_by_item() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE entries(actor TEXT, topic TEXT, content TEXT, created_at INTEGER); INSERT INTO entries VALUES ('agent-a','design','legacy',unixepoch())").unwrap();
        migrate_entries(&mut db).unwrap();
        migrate_entries(&mut db).unwrap();
        let router = app(
            Arc::new(Mutex::new(db)),
            Arc::new(HashMap::from([("agent-a".into(), "a".repeat(32))])),
        );
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/entries")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {}", "a".repeat(32)))
                    .body(Body::from(
                        r#"{"topic":"design","content":"new","item":"task-a"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/entries?item=task-a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let data: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(data.as_array().unwrap().len(), 1);
        assert_eq!(data[0]["actor"], "agent-a");
        assert_eq!(data[0]["item"], "task-a");
    }

    #[tokio::test]
    async fn entries_read_after_id_ascending_with_to_filter() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE entries(actor TEXT, topic TEXT, content TEXT, created_at INTEGER); INSERT INTO entries VALUES ('agent-a','signal','one',unixepoch()), ('agent-a','signal','two',unixepoch()), ('agent-a','signal','three',unixepoch())").unwrap();
        migrate_entries(&mut db).unwrap();
        db.execute(
            "UPDATE entries SET recipient='agent-b' WHERE content<>'two'",
            [],
        )
        .unwrap();
        let router = app(Arc::new(Mutex::new(db)), Arc::new(HashMap::new()));
        let read = |query: &'static str| {
            let router = router.clone();
            async move {
                let response = router
                    .oneshot(Request::builder().uri(query).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let data: serde_json::Value = serde_json::from_slice(
                    &to_bytes(response.into_body(), usize::MAX).await.unwrap(),
                )
                .unwrap();
                data.as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e["content"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(
            read("/entries?after_id=1&topic=signal").await,
            ["two", "three"]
        );
        assert_eq!(
            read("/entries?after_id=0&to=agent-b").await,
            ["one", "three"]
        );
        assert_eq!(read("/entries?to=agent-b").await, ["three", "one"]);
    }

    #[tokio::test]
    async fn context_filters_select_actor_topic_and_time() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE entries(actor TEXT, topic TEXT, content TEXT, created_at INTEGER); INSERT INTO entries VALUES ('agent-a','design','selected',unixepoch()-20), ('agent-b','design','other',unixepoch()-20), ('agent-a','review','other',unixepoch()-20), ('agent-a','design','older',unixepoch()-40)").unwrap();
        migrate_entries(&mut db).unwrap();
        let now: i64 = db
            .query_row("SELECT unixepoch()", [], |r| r.get(0))
            .unwrap();
        let router = app(Arc::new(Mutex::new(db)), Arc::new(HashMap::new()));
        let response = router
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/entries?actor=agent-a&topic=design&since={}&until={}",
                        now - 30,
                        now
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let data: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(data.as_array().unwrap().len(), 1);
        assert_eq!(data[0]["content"], "selected");
    }

    #[tokio::test]
    async fn card_routes_use_authenticated_writer_and_preserve_response_shape() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE card_claims(card TEXT PRIMARY KEY, claimant TEXT NOT NULL); CREATE TABLE cards(actor TEXT PRIMARY KEY, body TEXT NOT NULL, updated_at INTEGER NOT NULL); CREATE TABLE entries(id INTEGER PRIMARY KEY, actor TEXT, topic TEXT, content TEXT, created_at INTEGER, item TEXT, recipient TEXT); CREATE TABLE handoffs(id TEXT PRIMARY KEY, sender TEXT, recipient TEXT, content TEXT, acknowledged_at INTEGER, format TEXT NOT NULL DEFAULT 'legacy', cancelled_at INTEGER)").unwrap();
        let router = app(
            Arc::new(Mutex::new(db)),
            Arc::new(HashMap::from([("agent-a".into(), "a".repeat(32))])),
        );
        let page = router
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(page.status(), StatusCode::OK);
        assert!(page.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html"));
        let body = r#"{"actor":"agent-b","state":"active","last_step":"done","next_step":"test","eta":"soon","blocker":"none","links":"none"}"#;
        let unauthorized = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/cards")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(unauthorized.headers()[header::WWW_AUTHENTICATE], "Bearer");
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/cards")
                    .header("content-type", "application/json")
                    .header("authorization", format!("bEaReR  {}", "a".repeat(32)))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/cards")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let data: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(data[0]["card"]["actor"], "agent-a");
        assert_eq!(data[0]["card"]["state"], "active");
        assert!(data[0].get("actor").is_none());
    }

    #[tokio::test]
    async fn signals_require_existing_context_and_preserve_legacy_reads() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE entries(id INTEGER PRIMARY KEY, actor TEXT, topic TEXT, content TEXT, created_at INTEGER, item TEXT, recipient TEXT); INSERT INTO entries(id,actor,topic,content,created_at,item) VALUES (1,'agent-a','task','shared context',unixepoch(),NULL); CREATE TABLE handoffs(id TEXT PRIMARY KEY, sender TEXT, recipient TEXT, content TEXT, acknowledged_at INTEGER, format TEXT NOT NULL DEFAULT 'legacy', cancelled_at INTEGER, created_at INTEGER); INSERT INTO handoffs(id,sender,recipient,content,acknowledged_at) VALUES('old','agent-a','agent-b','legacy text',NULL)").unwrap();
        db.execute("INSERT INTO handoffs(id,sender,recipient,content) VALUES('json-legacy','agent-a','agent-b',?1)", [r#"{"action":"Review","context_refs":[1]}"#]).unwrap();
        let db = Arc::new(Mutex::new(db));
        let router = app(
            db.clone(),
            Arc::new(HashMap::from([
                ("agent-a".into(), "a".repeat(32)),
                ("agent-b".into(), "b".repeat(32)),
            ])),
        );
        let post = |body: &'static str| {
            Request::builder()
                .method("POST")
                .uri("/handoffs")
                .header("authorization", format!("Bearer {}", "a".repeat(32)))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        assert_eq!(
            router
                .clone()
                .oneshot(post(
                    r#"{"id":"invalid","recipient":"agent-b","action":"Review","context_refs":[1]}"#
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(router.clone().oneshot(post(r#"{"id":"00000000-0000-4000-8000-000000000002","recipient":"missing","action":"Review","context_refs":[1]}"#)).await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(router.clone().oneshot(post("{\"id\":\"00000000-0000-4000-8000-000000000002\",\"recipient\":\"agent-b\",\"action\":\"a\u{2028}b\",\"context_refs\":[1]}")).await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            router
                .clone()
                .oneshot(post(
                    r#"{"id":"00000000-0000-4000-8000-000000000002","recipient":"agent-b","action":"Review","context_refs":[99]}"#
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(!router
            .clone()
            .oneshot(post(
                r#"{"id":"new","recipient":"agent-b","content":"work"}"#
            ))
            .await
            .unwrap()
            .status()
            .is_success());
        assert_eq!(
            router
                .clone()
                .oneshot(post(
                    r#"{"id":"00000000-0000-4000-8000-000000000002","recipient":"agent-b","action":"Review","context_refs":[1]}"#
                ))
                .await
                .unwrap()
                .status(),
            StatusCode::CREATED
        );
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/handoffs/00000000-0000-4000-8000-000000000002")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let signal: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(signal["action"], "Review");
        assert_eq!(signal["context_refs"], serde_json::json!([1]));
        assert!(signal.get("content").is_none());
        db.lock()
            .unwrap()
            .execute(
                "UPDATE entries SET created_at=unixepoch()-7776001 WHERE id=1",
                [],
            )
            .unwrap();
        let pinned = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/entries/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pinned.status(), StatusCode::OK);
        let cancelled = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/handoffs/00000000-0000-4000-8000-000000000002/cancel")
                    .header("authorization", format!("Bearer {}", "a".repeat(32)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cancelled.status(), StatusCode::NO_CONTENT);
        let expired = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/entries/1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(expired.status(), StatusCode::NOT_FOUND);
        let ack = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/handoffs/00000000-0000-4000-8000-000000000002/ack")
                    .header("authorization", format!("Bearer {}", "b".repeat(32)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ack.status(), StatusCode::NOT_FOUND);
        let shaped = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/handoffs/json-legacy")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let shaped: serde_json::Value =
            serde_json::from_slice(&to_bytes(shaped.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert!(shaped.get("content").is_some());
        assert!(shaped.get("action").is_none());
        let legacy = router
            .oneshot(
                Request::builder()
                    .uri("/handoffs/old")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let legacy: serde_json::Value =
            serde_json::from_slice(&to_bytes(legacy.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(legacy["content"], "legacy text");
    }

    #[tokio::test]
    async fn context_identity_can_write_only_context() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE entries(id INTEGER PRIMARY KEY, actor TEXT, topic TEXT, content TEXT, created_at INTEGER, item TEXT, recipient TEXT); CREATE TABLE cards(actor TEXT PRIMARY KEY, body TEXT, updated_at INTEGER); CREATE TABLE handoffs(id TEXT PRIMARY KEY, sender TEXT, recipient TEXT, content TEXT, acknowledged_at INTEGER, format TEXT NOT NULL DEFAULT 'legacy', cancelled_at INTEGER); CREATE TABLE card_claims(card TEXT PRIMARY KEY, claimant TEXT)").unwrap();
        let router = app_with_context(
            Arc::new(Mutex::new(db)),
            Arc::new(HashMap::from([("agent-a".into(), "a".repeat(32))])),
            ContextIdentities(Arc::new(HashMap::from([("writer".into(), "b".repeat(32))]))),
        );
        let auth = format!("Bearer {}", "b".repeat(32));
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/entries")
                    .header("authorization", &auth)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"topic":"decision","content":"Review the change"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let card = router.clone().oneshot(Request::builder().method("POST").uri("/cards").header("authorization", &auth).header("content-type", "application/json").body(Body::from(r#"{"state":"working","last_step":"done","next_step":"test","eta":"soon","blocker":"none","links":"none"}"#)).unwrap()).await.unwrap();
        assert_eq!(card.status(), StatusCode::FORBIDDEN);
        let read = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/cards")
                    .header("authorization", &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(read.status(), StatusCode::FORBIDDEN);
        let handoff = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/handoffs")
                    .header("authorization", &auth)
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"id":"one","recipient":"agent-a","content":"test"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(handoff.status(), StatusCode::FORBIDDEN);
    }

    #[cfg(unix)]
    #[test]
    fn context_identities_reject_world_readable_file() {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!(
            "loomboard-context-identities-{}",
            std::process::id()
        ));
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_context_identities(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_context_identities(&path).is_ok());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn board_view_renders_and_escapes_content() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE card_claims(card TEXT PRIMARY KEY, claimant TEXT); CREATE TABLE cards(actor TEXT PRIMARY KEY, body TEXT, updated_at INTEGER); CREATE TABLE entries(id INTEGER PRIMARY KEY, actor TEXT, topic TEXT, content TEXT, created_at INTEGER, item TEXT, recipient TEXT); CREATE TABLE handoffs(id TEXT PRIMARY KEY, sender TEXT, recipient TEXT, content TEXT, acknowledged_at INTEGER, format TEXT NOT NULL DEFAULT 'legacy', cancelled_at INTEGER); INSERT INTO cards VALUES ('agent-a', '{\"state\":\"working\",\"last_step\":\"<script>alert(1)</script>\",\"next_step\":\"next\",\"eta\":\"<soon>\",\"blocker\":\"none\",\"links\":\"javascript:alert(1)\"}', unixepoch()); INSERT INTO handoffs(id,sender,recipient,content,acknowledged_at) VALUES ('one','agent-a','agent-b','<unsafe>',NULL)").unwrap();
        let router = app(Arc::new(Mutex::new(db)), Arc::new(HashMap::new()));
        let response = router
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = String::from_utf8(
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(body.contains("&lt;unsafe&gt;"));
        assert!(body.contains("ETA</span>&lt;soon&gt;"));
        assert!(!body.contains("<script>"));
        assert!(!body.contains("href=\"javascript:"));
        assert!(body.contains("Pending handoffs"));
    }

    #[test]
    fn retention_deletes_only_entries_older_than_90_days() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE entries(created_at INTEGER NOT NULL); INSERT INTO entries VALUES (unixepoch()-7776001), (unixepoch()-1)").unwrap();
        assert_eq!(purge_old_entries(&db, false).unwrap(), 1);
        assert_eq!(
            db.query_row("SELECT count(*) FROM entries", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn handoff_upgrade_preserves_legacy_format() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE handoffs(id TEXT PRIMARY KEY, content TEXT, acknowledged_at INTEGER); INSERT INTO handoffs VALUES('old','legacy',NULL)").unwrap();
        migrate_handoffs(&mut db).unwrap();
        migrate_handoffs(&mut db).unwrap();
        let format: String = db
            .query_row("SELECT format FROM handoffs WHERE id='old'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(format, "legacy");
    }

    #[tokio::test]
    async fn stale_lists_handoffs_written_during_rollback_after_reupgrade() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE handoffs(id TEXT PRIMARY KEY, sender TEXT NOT NULL, recipient TEXT NOT NULL, content TEXT NOT NULL, acknowledged_at INTEGER, format TEXT NOT NULL DEFAULT 'legacy', cancelled_at INTEGER);
             INSERT INTO handoffs(id, sender, recipient, content) VALUES ('existing', 'a', 'b', 'legacy');
             CREATE TABLE cards(actor TEXT PRIMARY KEY, body TEXT NOT NULL, updated_at INTEGER NOT NULL);
             CREATE TABLE card_claims(card TEXT PRIMARY KEY, claimant TEXT NOT NULL);",
        )
        .unwrap();

        migrate_handoffs(&mut db).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE handoffs SET created_at=1 WHERE id='existing' AND created_at IS NOT NULL",
                [],
            )
            .unwrap(),
            1
        );
        db.execute(
            "INSERT INTO handoffs(id, sender, recipient, content, format) VALUES (?1, ?2, ?3, ?4, 'signal-v1') ON CONFLICT(id) DO NOTHING",
            params!["rollback", "a", "b", r#"{"action":"Review","context_refs":[1]}"#],
        )
        .unwrap();

        migrate_handoffs(&mut db).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT created_at FROM handoffs WHERE id='existing'",
                [],
                |row| { row.get::<_, i64>(0) }
            )
            .unwrap(),
            1
        );
        let Json(rows) = stale(
            State(Arc::new(Mutex::new(db))),
            Query(StaleQuery {
                older_than: Some(0),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["existing", "rollback"]
        );
    }

    #[tokio::test]
    async fn stale_lists_old_pending_handoffs_and_idle_claims_oldest_first() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE handoffs(id TEXT PRIMARY KEY, sender TEXT, recipient TEXT, content TEXT, acknowledged_at INTEGER); INSERT INTO handoffs VALUES('old','a','agent-b','x',NULL),('acked','a','agent-b','x',1); CREATE TABLE cards(actor TEXT PRIMARY KEY, body TEXT, updated_at INTEGER); CREATE TABLE card_claims(card TEXT PRIMARY KEY, claimant TEXT NOT NULL); INSERT INTO cards VALUES('idle','{}',unixepoch()-9000),('fresh','{}',unixepoch()); INSERT INTO card_claims VALUES('idle','agent-c'),('fresh','agent-d')").unwrap();
        migrate_handoffs(&mut db).unwrap();
        db.execute_batch("UPDATE handoffs SET created_at=unixepoch()-5000")
            .unwrap();
        let router = app(Arc::new(Mutex::new(db)), Arc::new(HashMap::new()));
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/stale")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let rows: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(
            rows.as_array()
                .unwrap()
                .iter()
                .map(|r| (
                    r["kind"].as_str().unwrap(),
                    r["id"].as_str().unwrap(),
                    r["owner"].as_str().unwrap()
                ))
                .collect::<Vec<_>>(),
            [("claim", "idle", "agent-c"), ("handoff", "old", "agent-b")]
        );
        assert!(rows[0]["age"].as_i64().unwrap() >= 9000);
    }

    #[test]
    fn pending_signals_pin_entries_until_acknowledged_or_cancelled() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE entries(id INTEGER PRIMARY KEY, created_at INTEGER); INSERT INTO entries VALUES (1,unixepoch()-7776001),(2,unixepoch()-7776001),(3,unixepoch()-7776001),(4,unixepoch()-7776001); CREATE TABLE handoffs(id TEXT PRIMARY KEY, content TEXT NOT NULL, format TEXT NOT NULL, acknowledged_at INTEGER, cancelled_at INTEGER); INSERT INTO handoffs VALUES ('a','{\"action\":\"Review\",\"context_refs\":[1]}','signal-v1',NULL,NULL),('b','{\"action\":\"Review\",\"context_refs\":[2]}','signal-v1',NULL,NULL),('c','{\"action\":\"Review\",\"context_refs\":[3]}','legacy',NULL,NULL),('d','{\"action\":\"Review\",\"context_refs\":[4]}','signal-v1',unixepoch(),NULL)").unwrap();
        assert_eq!(purge_old_entries(&db, true).unwrap(), 2);
        db.execute_batch("UPDATE handoffs SET acknowledged_at=unixepoch() WHERE id='a'; UPDATE handoffs SET cancelled_at=unixepoch() WHERE id='b'").unwrap();
        assert_eq!(purge_old_entries(&db, true).unwrap(), 2);
        db.execute_batch("INSERT INTO entries VALUES (1,unixepoch()-7776001); UPDATE handoffs SET acknowledged_at=NULL WHERE id='a'").unwrap();
        assert_eq!(purge_old_entries(&db, false).unwrap(), 1);
    }

    #[tokio::test]
    async fn writer_identity_and_recipient_acknowledgement() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE handoffs(id TEXT PRIMARY KEY, sender TEXT NOT NULL, recipient TEXT NOT NULL, content TEXT NOT NULL, acknowledged_at INTEGER, format TEXT NOT NULL DEFAULT 'legacy', cancelled_at INTEGER, created_at INTEGER); CREATE TABLE entries(id INTEGER PRIMARY KEY, actor TEXT, topic TEXT, content TEXT, created_at INTEGER, item TEXT, recipient TEXT); INSERT INTO entries(id,actor,topic,content,created_at,item) VALUES (1,'agent-a','task','context',unixepoch(),NULL)").unwrap();
        let db = Arc::new(Mutex::new(db));
        let identities = Arc::new(HashMap::from([
            ("agent-a".into(), "a".repeat(32)),
            ("agent-b".into(), "b".repeat(32)),
        ]));
        assert_eq!(
            actor(&HeaderMap::new(), &identities).unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", "a".repeat(32)).parse().unwrap(),
        );
        assert_eq!(
            handoff(
                State(db.clone()),
                Extension(identities.clone()),
                headers.clone(),
                Json(Handoff {
                    id: "00000000-0000-4000-8000-000000000001".into(),
                    recipient: "agent-b".into(),
                    action: "work".into(),
                    context_refs: vec![1]
                })
            )
            .await
            .unwrap(),
            StatusCode::CREATED
        );
        assert_eq!(
            acknowledge(
                State(db.clone()),
                Extension(identities.clone()),
                headers,
                Path("00000000-0000-4000-8000-000000000001".into())
            )
            .await
            .unwrap_err()
            .0,
            StatusCode::NOT_FOUND
        );
        let mut recipient = HeaderMap::new();
        recipient.insert(
            "authorization",
            format!("Bearer {}", "b".repeat(32)).parse().unwrap(),
        );
        assert_eq!(
            acknowledge(
                State(db),
                Extension(identities),
                recipient,
                Path("00000000-0000-4000-8000-000000000001".into())
            )
            .await
            .unwrap(),
            StatusCode::NO_CONTENT
        );
    }

    #[tokio::test]
    async fn decisions_supersede_and_filter_by_scope() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(DECISIONS_SCHEMA).unwrap();
        let router = app(
            Arc::new(Mutex::new(db)),
            Arc::new(HashMap::from([("agent-a".into(), "a".repeat(32))])),
        );
        let post = |body: &'static str| {
            let request = Request::builder()
                .method("POST")
                .uri("/decisions")
                .header("authorization", format!("Bearer {}", "a".repeat(32)))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let router = router.clone();
            async move { router.oneshot(request).await.unwrap().status() }
        };
        let get = |uri: &'static str| {
            let router = router.clone();
            async move {
                let response = router
                    .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let rows: Vec<serde_json::Value> = serde_json::from_slice(
                    &to_bytes(response.into_body(), usize::MAX).await.unwrap(),
                )
                .unwrap();
                rows.iter()
                    .map(|r| r["id"].as_i64().unwrap())
                    .collect::<Vec<_>>()
            }
        };
        let created = StatusCode::CREATED;
        assert_eq!(
            post(r#"{"text":"Use Postgres","tags":["db"],"scope":["bot-a"]}"#).await,
            created
        );
        assert_eq!(
            post(r#"{"text":"Use SQLite","tags":["db"],"supersedes_id":1}"#).await,
            created
        );
        assert_eq!(
            post(r#"{"text":"Wait for review","status":"waiting-on:bot-b","scope":["bot-b"]}"#)
                .await,
            created
        );
        assert_eq!(post(r#"{"text":" "}"#).await, StatusCode::BAD_REQUEST);
        assert_eq!(
            post(r#"{"text":"x","supersedes_id":99}"#).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            post(r#"{"text":"데이터베이스는 SQLite 사용","tags":["결정"],"dedupe_key":"k1"}"#)
                .await,
            created
        );
        assert_eq!(
            post(r#"{"text":"duplicate","dedupe_key":"k1","supersedes_id":2}"#).await,
            created
        );
        assert_eq!(
            get("/decisions?q=%EB%8D%B0%EC%9D%B4%ED%84%B0%20%EA%B2%B0%EC%A0%95").await,
            [4]
        );
        assert_eq!(get("/decisions?q=duplicate").await, Vec::<i64>::new());
        assert_eq!(get("/decisions?q=DB%20sqlite").await, [2]);
        assert_eq!(get("/decisions?scope=bot-a").await, [4, 2]);
        assert_eq!(get("/decisions?scope=bot-b").await, [4, 3, 2]);
        assert_eq!(get("/decisions?q=db&include_superseded=true").await, [2, 1]);
        assert_eq!(get("/preflight?q=sqlite&scope=bot-b").await, [4, 3, 2]);
        assert_eq!(get("/preflight?scope=bot-a").await, [4, 2]);
        assert_eq!(get("/preflight?scope=bot-a&limit=1&offset=1").await, [4, 2]);
        let supersede = Request::builder()
            .method("POST")
            .uri("/decisions/3/supersede")
            .header("authorization", format!("Bearer {}", "a".repeat(32)))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(supersede).await.unwrap().status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(get("/decisions?scope=bot-b").await, [4, 2]);
        assert_eq!(get("/decisions?limit=1").await, [4]);
        assert_eq!(get("/decisions?limit=1&offset=1").await, [2]);
        assert_eq!(get("/decisions?limit=2&offset=1").await, [2]);
        assert_eq!(get("/decisions?limit=0&offset=2").await, Vec::<i64>::new());
        assert_eq!(
            post(r#"{"text":"Second replacement","supersedes_id":1}"#).await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            post(r#"{"text":"Retry","supersedes_id":1,"dedupe_key":"k1"}"#).await,
            created
        );
        assert_eq!(get("/decisions?q=Second").await, Vec::<i64>::new());
    }

    #[tokio::test]
    async fn decisions_for_scope_returns_every_matching_decision() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(DECISIONS_SCHEMA).unwrap();
        db.execute_batch(
            r#"WITH RECURSIVE ids(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM ids WHERE id < 201)
               INSERT INTO decisions(id, text, scope) SELECT id, 'Scoped', '["project-a"]' FROM ids;
               INSERT INTO decisions(id, text, scope, status) VALUES
                   (202, 'Global', '[]', 'active'),
                   (203, 'Waiting', '["project-a"]', 'waiting'),
                   (204, 'Superseded', '["project-a"]', 'superseded'),
                   (205, 'Other scope', '["project-b"]', 'active');"#,
        )
        .unwrap();
        let board = BoardMcp {
            db: Arc::new(Mutex::new(db)),
            identities: Arc::new(HashMap::new()),
            context_identities: ContextIdentities::default(),
        };
        let result = board
            .decisions_for_scope(Parameters(ScopeName {
                scope: "project-a".into(),
            }))
            .await
            .unwrap();
        let decisions: Vec<serde_json::Value> = serde_json::from_str(&result).unwrap();
        let ids: Vec<_> = decisions
            .iter()
            .map(|decision| decision["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, (1..=203).rev().collect::<Vec<_>>());
    }

    #[test]
    fn repeat_corrections_count_same_scope_replacements_within_days() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(DECISIONS_SCHEMA).unwrap();
        db.execute_batch("INSERT INTO decisions(id,text,scope,created_at) VALUES (1,'a','[\"bot-a\",\"bot-b\"]',0),(4,'d','[\"bot-a\"]',0),(6,'f','[]',0); INSERT INTO decisions(id,text,scope,supersedes_id,created_at) VALUES (2,'b','[\"bot-b\",\"bot-a\"]',1,86400),(3,'c','[\"bot-a\",\"bot-b\"]',2,86400*16),(5,'e','[\"bot-c\"]',4,86400),(7,'g','[]',6,86400*14)").unwrap();
        assert_eq!(repeat_corrections(&db, 14).unwrap(), 2);
        assert_eq!(repeat_corrections(&db, 15).unwrap(), 3);
        assert_eq!(repeat_corrections(&db, 1).unwrap(), 1);
    }
}

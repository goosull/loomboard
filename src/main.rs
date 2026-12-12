use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{
    env,
    sync::{Arc, Mutex},
};

type Db = Arc<Mutex<Connection>>;
type ApiError = (StatusCode, &'static str);

fn purge_old_entries(db: &Connection) -> rusqlite::Result<usize> {
    db.execute(
        "DELETE FROM entries WHERE created_at < unixepoch() - 7776000",
        [],
    )
}

#[derive(Deserialize, Serialize)]
struct Card {
    actor: String,
    state: String,
    last_step: String,
    next_step: String,
    eta: String,
    blocker: String,
    links: String,
}

#[derive(Deserialize)]
struct Handoff {
    id: String,
    sender: String,
    recipient: String,
    content: String,
}

#[derive(Deserialize, Serialize)]
struct Entry {
    actor: String,
    topic: String,
    content: String,
}

async fn add_entry(State(db): State<Db>, Json(entry): Json<Entry>) -> Result<StatusCode, ApiError> {
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    db.execute(
        "INSERT INTO entries(actor, topic, content, created_at) VALUES (?1, ?2, ?3, unixepoch())",
        params![entry.actor, entry.topic, entry.content],
    )
    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    Ok(StatusCode::CREATED)
}

async fn entries(State(db): State<Db>) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let mut stmt = db.prepare("SELECT actor, topic, content, created_at FROM entries WHERE created_at >= unixepoch() - 7776000 ORDER BY created_at DESC LIMIT 200").map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    let rows = stmt.query_map([], |row| Ok(serde_json::json!({"actor": row.get::<_, String>(0)?, "topic": row.get::<_, String>(1)?, "content": row.get::<_, String>(2)?, "created_at": row.get::<_, i64>(3)?}))).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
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
    db.query_row("SELECT id, sender, recipient, content, acknowledged_at FROM handoffs WHERE id=?1", [id], |row| Ok(Json(serde_json::json!({"id": row.get::<_, String>(0)?, "sender": row.get::<_, String>(1)?, "recipient": row.get::<_, String>(2)?, "content": row.get::<_, String>(3)?, "acknowledged_at": row.get::<_, Option<i64>>(4)?})))).map_err(|e| match e { rusqlite::Error::QueryReturnedNoRows => (StatusCode::NOT_FOUND, "unknown handoff"), _ => (StatusCode::INTERNAL_SERVER_ERROR, "database error") })
}

async fn acknowledge(State(db): State<Db>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let n = db.execute("UPDATE handoffs SET acknowledged_at=COALESCE(acknowledged_at, unixepoch()) WHERE id=?1", [id]).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    if n == 0 {
        return Err((StatusCode::NOT_FOUND, "unknown handoff"));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn put_card(State(db): State<Db>, Json(card): Json<Card>) -> Result<StatusCode, ApiError> {
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let body =
        serde_json::to_string(&card).map_err(|_| (StatusCode::BAD_REQUEST, "invalid card"))?;
    db.execute("INSERT INTO cards(actor, body, updated_at) VALUES (?1, ?2, unixepoch()) ON CONFLICT(actor) DO UPDATE SET body=excluded.body, updated_at=excluded.updated_at", params![card.actor, body]).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    Ok(StatusCode::NO_CONTENT)
}

async fn cards(State(db): State<Db>) -> Result<Json<Vec<serde_json::Value>>, ApiError> {
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let mut stmt = db
        .prepare("SELECT body, updated_at FROM cards ORDER BY actor")
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    let rows = stmt.query_map([], |row| {
        let body: String = row.get(0)?;
        let updated_at: i64 = row.get(1)?;
        Ok(serde_json::json!({"card": serde_json::from_str::<serde_json::Value>(&body).unwrap_or_default(), "updated_at": updated_at}))
    }).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    Ok(Json(rows.collect::<Result<Vec<_>, _>>().map_err(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "database error")
    })?))
}

async fn handoff(State(db): State<Db>, Json(h): Json<Handoff>) -> Result<StatusCode, ApiError> {
    let db = db
        .lock()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
    let changed = db.execute("INSERT INTO handoffs(id, sender, recipient, content) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(id) DO NOTHING", params![h.id, h.sender, h.recipient, h.content]).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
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
            "SELECT id FROM handoffs WHERE recipient=?1 AND acknowledged_at IS NULL ORDER BY rowid",
        )
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    let rows = stmt
        .query_map([recipient], |row| row.get(0))
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
    Ok(Json(rows.collect::<Result<Vec<_>, _>>().map_err(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "database error")
    })?))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let db = Connection::open(env::var("BOARD_DB").unwrap_or_else(|_| "board.sqlite".into()))?;
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS cards(actor TEXT PRIMARY KEY, body TEXT NOT NULL, updated_at INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS handoffs(id TEXT PRIMARY KEY, sender TEXT NOT NULL, recipient TEXT NOT NULL, content TEXT NOT NULL, acknowledged_at INTEGER); CREATE TABLE IF NOT EXISTS entries(actor TEXT NOT NULL, topic TEXT NOT NULL, content TEXT NOT NULL, created_at INTEGER NOT NULL);")?;
    purge_old_entries(&db)?;
    let state = Arc::new(Mutex::new(db));
    let cleanup_db = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            interval.tick().await;
            if let Ok(db) = cleanup_db.lock() {
                if let Err(error) = purge_old_entries(&db) {
                    eprintln!("retention cleanup failed: {error}");
                }
            }
        }
    });
    let app = Router::new()
        .route("/cards", get(cards).post(put_card))
        .route("/entries", get(entries).post(add_entry))
        .route("/handoffs", post(handoff))
        .route("/handoffs/{id}", get(get_handoff))
        .route("/handoffs/{id}/ack", post(acknowledge))
        .route("/pending/{recipient}", get(pending))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("localhost:8787").await?;
    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_deletes_only_entries_older_than_90_days() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE entries(created_at INTEGER NOT NULL); INSERT INTO entries VALUES (unixepoch()-7776001), (unixepoch()-1)").unwrap();
        assert_eq!(purge_old_entries(&db).unwrap(), 1);
        assert_eq!(
            db.query_row("SELECT count(*) FROM entries", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}

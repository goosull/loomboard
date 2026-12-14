use crate::{cards, entries, ApiError, Db, EntryFilter, Signal};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::Html,
    Json,
};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("—")
}

fn age(now: i64, time: Option<i64>) -> String {
    match time {
        None => "Time unavailable".into(),
        Some(time) => {
            let seconds = (now - time).max(0);
            if seconds < 60 {
                "Just now".into()
            } else if seconds < 3600 {
                format!("{}m ago", seconds / 60)
            } else if seconds < 86400 {
                format!("{}h ago", seconds / 3600)
            } else {
                format!("{}d ago", seconds / 86400)
            }
        }
    }
}

fn state(value: &str) -> &'static str {
    match value.to_ascii_lowercase().as_str() {
        "working" | "active" | "in progress" | "in_progress" => "working",
        "blocked" | "waiting" | "needs attention" => "blocked",
        "idle" | "done" | "completed" => "idle",
        _ => "other",
    }
}

fn link(value: &str) -> String {
    if let Ok(url) = reqwest::Url::parse(value) {
        if matches!(url.scheme(), "http" | "https") {
            return format!(
                "<a href=\"{}\" rel=\"noreferrer\">{}</a>",
                escape(url.as_str()),
                escape(value)
            );
        }
    }
    escape(value)
}

pub(crate) async fn board(State(db): State<Db>) -> Result<Html<String>, ApiError> {
    let Json(cards) = cards(State(db.clone())).await?;
    let Json(entries) = entries(State(db.clone()), Query(EntryFilter::default())).await?;
    let (handoffs, pending_count) = {
        let db = db
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database unavailable"))?;
        let pending_count: i64 = db
            .query_row(
                "SELECT COUNT(*) FROM handoffs WHERE acknowledged_at IS NULL AND cancelled_at IS NULL",
                [],
                |row| row.get(0),
            )
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
        let mut stmt = db.prepare("SELECT id, sender, recipient, content, acknowledged_at, format, cancelled_at FROM handoffs ORDER BY (acknowledged_at IS NULL AND cancelled_at IS NULL) DESC, rowid DESC LIMIT 50").map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                ))
            })
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?;
        (
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))?,
            pending_count,
        )
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "clock unavailable"))?
        .as_secs() as i64;
    let mut totals = [0, 0, 0];
    let mut card_html = String::new();
    for row in &cards {
        let card = &row["card"];
        let status = field(card, "state");
        let class = state(status);
        match class {
            "working" => totals[0] += 1,
            "idle" => totals[1] += 1,
            "blocked" => totals[2] += 1,
            _ => {}
        }
        let updated = row["updated_at"].as_i64();
        let stale = updated.is_some_and(|t| now.saturating_sub(t) > 3600);
        let claimed = row["claimed_by"].as_str().unwrap_or("Unclaimed");
        card_html.push_str(&format!("<article class=\"card{}\"><div class=\"cardtop\"><div class=\"actor\">{}</div><span class=\"badge {}\">{}</span></div><div class=\"meta\">{} · {}{}</div><div class=\"field\"><span class=\"label\">Item / links</span>{}</div><div class=\"field\"><span class=\"label\">Last step</span>{}</div><div class=\"field\"><span class=\"label\">Next step</span>{}</div><div class=\"field\"><span class=\"label\">ETA</span>{}</div><div class=\"field\"><span class=\"label\">Blocker</span>{}</div></article>", if stale {" stale"} else {""},escape(field(card,"actor")),class,escape(status),escape(claimed),age(now,updated),if stale {" · stale"}else{""},link(field(card,"links")),escape(field(card,"last_step")),escape(field(card,"next_step")),escape(field(card,"eta")),escape(field(card,"blocker"))));
    }
    if card_html.is_empty() {
        card_html.push_str("<p class=\"empty\">No cards yet.</p>");
    }
    let summary = [
        ("Working", totals[0]),
        ("Idle", totals[1]),
        ("Blocked", totals[2]),
        ("Pending handoffs", pending_count),
    ]
    .into_iter()
    .map(|(label, n)| format!("<div class=\"stat\"><strong>{n}</strong><span>{label}</span></div>"))
    .collect::<String>();
    let mut entry_html = String::new();
    for entry in entries.iter().take(30) {
        let content = field(entry, "content");
        let text = if content.chars().count() > 240 {
            format!(
                "<details><summary>Read context</summary><p>{}</p></details>",
                escape(content)
            )
        } else {
            format!("<p>{}</p>", escape(content))
        };
        entry_html.push_str(&format!("<article class=\"entry\"><span class=\"stamp\">{}</span><div class=\"entrytitle\">{} · {}</div><div class=\"meta\">{}</div>{}</article>",age(now,entry["created_at"].as_i64()),escape(field(entry,"topic")),escape(field(entry,"item")),escape(field(entry,"actor")),text));
    }
    if entry_html.is_empty() {
        entry_html.push_str("<p class=\"empty\">No context yet.</p>");
    }
    let mut handoff_html = String::new();
    for (id, sender, recipient, content, ack, format, cancelled) in &handoffs {
        let timing = if let Some(t) = cancelled {
            format!("Cancelled {}", age(now, Some(*t)))
        } else {
            ack.map(|t| format!("Acknowledged {}", age(now, Some(t))))
                .unwrap_or_else(|| "Pending · age unavailable".into())
        };
        let display = if format == "signal-v1" {
            let signal: Signal = serde_json::from_str(content)
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "invalid stored signal"))?;
            format!(
                "{} (context: {})",
                signal.action,
                signal
                    .context_refs
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else if format == "legacy" {
            content.clone()
        } else {
            return Err((StatusCode::INTERNAL_SERVER_ERROR, "unknown handoff format"));
        };
        let status = if cancelled.is_some() {
            "Cancelled"
        } else if ack.is_some() {
            "Done"
        } else {
            "Pending"
        };
        handoff_html.push_str(&format!("<article class=\"handoff\"><span class=\"stamp\">{}</span><span class=\"pill\">{}</span><div class=\"entrytitle\">{} → {}</div><div class=\"meta\">{}</div><p>{}</p></article>",escape(&timing),status,escape(sender),escape(recipient),escape(id),escape(&display)));
    }

    if handoff_html.is_empty() {
        handoff_html.push_str("<p class=\"empty\">No handoffs yet.</p>");
    }
    let template = include_str!("index.html");
    let (head, rest) = template.split_once("{{summary}}").unwrap();
    let (before_cards, rest) = rest.split_once("{{cards}}").unwrap();
    let (before_entries, rest) = rest.split_once("{{entries}}").unwrap();
    let (before_handoffs, tail) = rest.split_once("{{handoffs}}").unwrap();
    Ok(Html(format!(
        "{head}{summary}{before_cards}{card_html}{before_entries}{entry_html}{before_handoffs}{handoff_html}{tail}"
    )))
}

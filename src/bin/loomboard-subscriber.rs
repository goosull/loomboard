use reqwest::{Client, Url};
use rusqlite::{params, Connection};
use serde::Deserialize;
use std::{
    env,
    io::{Read, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const RETRY_MILLIS: i64 = 30_000;
const AUTOMATION_RUNS_LIMIT: &str = "20";
const STUCK_RUN_MILLIS: i64 = 2 * 60 * 60 * 1000;
const TERMINAL_RUN_STATUSES: [&str; 9] = [
    "completed",
    "failed",
    "cancelled",
    "canceled",
    "dispatch_failed",
    "skipped_precheck",
    "skipped_missed",
    "skipped_unavailable",
    "skipped_needs_interactive_auth",
];

static WAKE_LOG: OnceLock<PathBuf> = OnceLock::new();

fn record_wake(recipient: &str, target: &str, result: &str) {
    let line = format!(
        "{}\t{recipient}\t{target}\t{result}\n",
        now_millis().unwrap_or(0)
    );
    let file = WAKE_LOG.get().and_then(|path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    let _ = match file {
        Some(mut file) => file.write_all(line.as_bytes()),
        None => std::io::stderr().write_all(line.as_bytes()),
    };
}

#[derive(Deserialize)]
struct Config {
    board_url: String,
    state_file: String,
    wake_log: Option<PathBuf>,
    recipients: Vec<Recipient>,
}

#[derive(Deserialize)]
struct Recipient {
    id: String,
    webhook_url: Option<String>,
    ready_command: Option<Vec<String>>,
    ready: Option<AutomationReady>,
    wake_command: Option<Vec<String>>,
    /// Optional entry-wake mode, in addition to handoff wakes.
    entries: Option<EntryWake>,
}

/// Which board entries wake a recipient. With no filter nothing wakes.
#[derive(Deserialize)]
struct EntryWake {
    #[serde(default)]
    topics: Vec<String>,
    #[serde(default)]
    items: Vec<String>,
    /// A role matches topic `signal:<role>`.
    #[serde(default)]
    roles: Vec<String>,
    #[serde(default)]
    exclude_actors: Vec<String>,
}

#[derive(Deserialize)]
struct AutomationReady {
    automation: String,
    workspace: Option<String>,
    #[serde(default = "default_orca")]
    orca: String,
    #[serde(default = "default_ready_timeout_secs")]
    timeout_secs: u64,
}

fn default_orca() -> String {
    "orca".into()
}

fn default_ready_timeout_secs() -> u64 {
    4
}

fn workspace_idle(workspace: &str, agents: &serde_json::Value) -> bool {
    agents["ok"] == true
        && agents["result"]["agents"].as_array().is_some_and(|agents| {
            agents
                .iter()
                .all(|agent| agent["worktreeId"].as_str() != Some(workspace))
        })
}

fn runs_idle(automation: &str, runs: &serde_json::Value, now: i64) -> bool {
    runs["ok"] == true
        && runs["result"]["runs"].as_array().is_some_and(|runs| {
            runs.iter().all(|run| {
                let started = run["startedAt"].as_i64().max(run["createdAt"].as_i64());
                run["automationId"].as_str() == Some(automation)
                    && (run["status"]
                        .as_str()
                        .is_some_and(|status| TERMINAL_RUN_STATUSES.contains(&status))
                        || started.is_some_and(|started| started < now - STUCK_RUN_MILLIS))
            })
        })
}

async fn orca_json(ready: &AutomationReady, args: &[&str]) -> Option<serde_json::Value> {
    let output = tokio::time::timeout(
        Duration::from_secs(ready.timeout_secs),
        tokio::process::Command::new(&ready.orca)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    output
        .status
        .success()
        .then(|| serde_json::from_slice(&output.stdout).ok())
        .flatten()
}

async fn automation_ready(ready: &AutomationReady) -> bool {
    if let Some(workspace) = &ready.workspace {
        let agents = orca_json(ready, &["agent", "list", "--state", "working", "--json"]).await;
        if !agents.is_some_and(|agents| workspace_idle(workspace, &agents)) {
            return false;
        }
    }
    orca_json(
        ready,
        &[
            "automations",
            "runs",
            "--id",
            &ready.automation,
            "--limit",
            AUTOMATION_RUNS_LIMIT,
            "--json",
        ],
    )
    .await
    .zip(now_millis().ok())
    .is_some_and(|(runs, now)| runs_idle(&ready.automation, &runs, now))
}

impl EntryWake {
    fn matches(&self, recipient: &str, entry: &serde_json::Value) -> bool {
        let topic = entry["topic"].as_str().unwrap_or("");
        let actor = entry["actor"].as_str().unwrap_or("");
        if topic.starts_with("capture-")
            || topic == "loomboard-work"
            || self.exclude_actors.iter().any(|a| a == actor)
        {
            return false;
        }
        if entry["to"]
            .as_str()
            .is_some_and(|to| !to.is_empty() && to != recipient)
        {
            return false;
        }
        self.topics.iter().any(|t| t == topic)
            || topic
                .strip_prefix("signal:")
                .is_some_and(|role| self.roles.iter().any(|r| r == role))
            || entry["item"]
                .as_str()
                .is_some_and(|item| self.items.iter().any(|i| i == item))
    }
}

enum Ready {
    Command(Vec<String>),
    Automation(AutomationReady),
}

enum Wake {
    Webhook(Url),
    Command { ready: Ready, wake: Vec<String> },
}

async fn command(args: &[String]) -> Result<bool, &'static str> {
    command_with_timeout(args, Duration::from_secs(10), &[]).await
}

async fn command_with_timeout(
    args: &[String],
    duration: Duration,
    env: &[(&str, String)],
) -> Result<bool, &'static str> {
    let mut process = tokio::process::Command::new(&args[0]);
    process
        .args(&args[1..])
        .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);
    let mut child = process.spawn().map_err(|_| "command failed")?;
    #[cfg(unix)]
    let pid = child.id().ok_or("command failed")?;
    match tokio::time::timeout(duration, child.wait()).await {
        Ok(status) => Ok(status.map_err(|_| "command failed")?.success()),
        Err(_) => {
            #[cfg(unix)]
            let group_failed = unsafe { libc::kill(-(pid as i32), libc::SIGKILL) } != 0
                && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
            #[cfg(not(unix))]
            let group_failed = false;
            let _ = child.kill().await;
            if child.wait().await.is_err() || group_failed {
                Err("command cleanup failed")
            } else {
                Err("command timed out")
            }
        }
    }
}

fn private_config(path: &Path) -> Result<Config, &'static str> {
    let mut file = std::fs::File::open(path).map_err(|_| "cannot open configuration")?;
    let metadata = file
        .metadata()
        .map_err(|_| "cannot inspect configuration")?;
    if !metadata.is_file() {
        return Err("configuration must be a regular file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("configuration must be private");
        }
    }
    let mut input = String::new();
    file.read_to_string(&mut input)
        .map_err(|_| "cannot read configuration")?;
    serde_json::from_str(&input).map_err(|_| "invalid configuration")
}

fn trusted_url(value: &str) -> Result<Url, &'static str> {
    let url = Url::parse(value).map_err(|_| "invalid URL")?;
    let loopback = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if !url.username().is_empty()
        || url.password().is_some()
        || !(url.scheme() == "https" || url.scheme() == "http" && loopback)
    {
        return Err("URL must use HTTPS or loopback HTTP");
    }
    Ok(url)
}

fn reserve(db: &Connection, recipient: &str, id: &str, now: i64) -> rusqlite::Result<bool> {
    let changed = db.execute("INSERT INTO attempts(recipient, handoff, next_attempt) VALUES (?1, ?2, ?3) ON CONFLICT(recipient, handoff) DO UPDATE SET next_attempt = excluded.next_attempt WHERE attempts.next_attempt <= ?4", params![recipient, id, now + RETRY_MILLIS, now])?;
    Ok(changed == 1)
}

async fn poll(
    client: &Client,
    db: &Connection,
    board: &Url,
    recipient: &str,
    wake: &Wake,
    clock: impl FnOnce() -> Result<i64, &'static str>,
) -> Result<(), &'static str> {
    let mut pending = board.clone();
    pending
        .path_segments_mut()
        .map_err(|_| "invalid board URL")?
        .pop_if_empty()
        .push("pending")
        .push(recipient);
    let ids: Vec<String> = client
        .get(pending)
        .send()
        .await
        .map_err(|_| "pending request failed")?
        .error_for_status()
        .map_err(|_| "pending request failed")?
        .json()
        .await
        .map_err(|_| "invalid pending response")?;
    let pending_json = serde_json::to_string(&ids).map_err(|_| "invalid pending response")?;
    let cleared = db
        .prepare("DELETE FROM attempts WHERE recipient = ?1 AND handoff NOT IN (SELECT value FROM json_each(?2)) RETURNING handoff")
        .and_then(|mut statement| {
            statement
                .query_map(params![recipient, pending_json], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|_| "cannot prune wake state")?;
    for handoff in cleared {
        record_wake(
            recipient,
            &format!("handoff:{handoff}"),
            "no longer pending",
        );
    }
    if let Some(id) = ids.first() {
        if !is_ready(wake).await? {
            return Ok(());
        }
        let now = clock()?;
        if reserve(db, recipient, id, now).map_err(|_| "cannot reserve wake")? {
            let result = fire(client, wake, serde_json::json!({"handoff_id": id}), &[]).await;
            record_wake(
                recipient,
                &format!("handoff:{id}"),
                result.err().unwrap_or("woke"),
            );
            result?;
        }
    }
    Ok(())
}

fn now_millis() -> Result<i64, &'static str> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "clock error")?
        .as_millis() as i64)
}

async fn is_ready(wake: &Wake) -> Result<bool, &'static str> {
    match wake {
        Wake::Command {
            ready: Ready::Command(ready),
            ..
        } => command(ready).await,
        Wake::Command {
            ready: Ready::Automation(ready),
            ..
        } => Ok(automation_ready(ready).await),
        Wake::Webhook(_) => Ok(true),
    }
}

/// `env` is passed to a wake command; a webhook receives `body`.
async fn fire(
    client: &Client,
    wake: &Wake,
    body: serde_json::Value,
    env: &[(&str, String)],
) -> Result<(), &'static str> {
    match wake {
        Wake::Webhook(webhook) => {
            client
                .post(webhook.clone())
                .json(&body)
                .send()
                .await
                .map_err(|_| "wake request failed")?
                .error_for_status()
                .map_err(|_| "wake request failed")?;
        }
        Wake::Command { wake, .. } => {
            if !command_with_timeout(wake, Duration::from_secs(10), env).await? {
                return Err("wake command failed");
            }
        }
    }
    Ok(())
}

async fn fetch_entries(client: &Client, url: Url) -> Result<Vec<serde_json::Value>, &'static str> {
    client
        .get(url)
        .send()
        .await
        .map_err(|_| "entries request failed")?
        .error_for_status()
        .map_err(|_| "entries request failed")?
        .json()
        .await
        .map_err(|_| "invalid entries response")
}

/// One shared board read per cycle for all entry-mode recipients. Each recipient has a
/// last-seen entry id; a cycle sends at most one wake per recipient, with ids only. The
/// cursor moves only after a successful wake, so a failed wake retries after the cooldown.
async fn entry_poll(
    client: &Client,
    db: &Connection,
    board: &Url,
    targets: &[(&str, &Wake, &EntryWake)],
    clock: impl Fn() -> Result<i64, &'static str>,
) -> Result<(), &'static str> {
    let mut url = board.clone();
    url.path_segments_mut()
        .map_err(|_| "invalid board URL")?
        .pop_if_empty()
        .push("entries");
    let cursor = |id: &str| -> Option<i64> {
        db.query_row(
            "SELECT last_id FROM cursors WHERE recipient = ?1",
            [id],
            |r| r.get(0),
        )
        .ok()
    };
    if targets.iter().any(|(id, ..)| cursor(id).is_none()) {
        // New recipients start at the newest entry instead of replaying history.
        let newest = fetch_entries(client, url.clone()).await?;
        let newest = newest.first().and_then(|e| e["id"].as_i64()).unwrap_or(0);
        for (id, ..) in targets {
            db.execute(
                "INSERT OR IGNORE INTO cursors(recipient, last_id) VALUES (?1, ?2)",
                params![id, newest],
            )
            .map_err(|_| "cannot save cursor")?;
        }
    }
    // Each recipient advances on its own. One that is busy or failing keeps its cursor, and
    // one that was woken stops for this cycle (later matches wait for the next poll); both
    // are settled, and the others keep paging.
    let mut settled = std::collections::HashSet::new();
    while let Some(min) = targets
        .iter()
        .filter(|(id, ..)| !settled.contains(id))
        .filter_map(|(id, ..)| cursor(id))
        .min()
    {
        let mut page = url.clone();
        page.query_pairs_mut()
            .append_pair("after_id", &min.to_string());
        let entries = fetch_entries(client, page).await?;
        let Some(last) = entries.last().and_then(|e| e["id"].as_i64()) else {
            break;
        };
        for (id, wake, filter) in targets {
            if settled.contains(id) {
                continue;
            }
            let seen = cursor(id).unwrap_or(0);
            let newest = entries
                .iter()
                .rev()
                .take_while(|e| e["id"].as_i64().is_some_and(|n| n > seen))
                .find(|e| filter.matches(id, e));
            let mut woke = false;
            if let Some(entry) = newest {
                match wake_entry(client, db, id, wake, entry, clock()?).await {
                    Ok(true) => woke = true,
                    Ok(false) => {
                        settled.insert(*id);
                        continue;
                    }
                    Err(error) => {
                        eprintln!("{error}");
                        settled.insert(*id);
                        continue;
                    }
                }
            }
            db.execute(
                "UPDATE cursors SET last_id = ?2 WHERE recipient = ?1 AND last_id < ?2",
                params![id, last],
            )
            .map_err(|_| "cannot save cursor")?;
            if woke {
                settled.insert(*id);
            }
        }
        if entries.len() < 200 {
            break;
        }
    }
    Ok(())
}

/// Ok(false) means not ready or still cooling down; the caller keeps the cursor.
async fn wake_entry(
    client: &Client,
    db: &Connection,
    id: &str,
    wake: &Wake,
    entry: &serde_json::Value,
    now: i64,
) -> Result<bool, &'static str> {
    let key = format!("entry:{id}");
    if !is_ready(wake).await?
        || !reserve(db, &key, &entry["id"].to_string(), now).map_err(|_| "cannot reserve wake")?
    {
        return Ok(false);
    }
    let body = serde_json::json!({"entry_id": entry["id"], "topic": entry["topic"], "item": entry["item"], "actor": entry["actor"]});
    let text = |k: &str| entry[k].as_str().unwrap_or("").to_string();
    let env = [
        ("LOOMBOARD_ENTRY_ID", entry["id"].to_string()),
        ("LOOMBOARD_TOPIC", text("topic")),
        ("LOOMBOARD_ITEM", text("item")),
        ("LOOMBOARD_ACTOR", text("actor")),
    ];
    let result = fire(client, wake, body, &env).await;
    record_wake(
        id,
        &format!("entry:{}", entry["id"]),
        result.err().unwrap_or("woke"),
    );
    result?;
    db.execute("DELETE FROM attempts WHERE recipient = ?1", [&key])
        .map_err(|_| "cannot prune wake state")?;
    Ok(true)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = env::var("LOOMBOARD_SUBSCRIBER_CONFIG").map_err(|_| "missing configuration file")?;
    let config = private_config(Path::new(&path))?;
    let board = trusted_url(&config.board_url)?;
    if let Some(path) = config.wake_log {
        let _ = WAKE_LOG.set(path);
    }
    let mut seen = std::collections::HashSet::new();
    let recipients = config
        .recipients
        .into_iter()
        .map(|recipient| {
            if recipient.id.is_empty() || !seen.insert(recipient.id.clone()) {
                return Err("invalid recipient");
            }
            let ready = match (recipient.ready_command, recipient.ready) {
                (Some(ready), None) if !ready.is_empty() && !ready[0].is_empty() => {
                    Some(Ready::Command(ready))
                }
                (None, Some(ready)) if !ready.automation.is_empty() => {
                    Some(Ready::Automation(ready))
                }
                (None, None) => None,
                _ => return Err("invalid wake configuration"),
            };
            let wake = match (recipient.webhook_url, ready, recipient.wake_command) {
                (Some(url), None, None) => Wake::Webhook(trusted_url(&url)?),
                (None, Some(ready), Some(wake)) if !wake.is_empty() && !wake[0].is_empty() => {
                    Wake::Command { ready, wake }
                }
                _ => return Err("invalid wake configuration"),
            };
            Ok((recipient.id, wake, recipient.entries))
        })
        .collect::<Result<Vec<_>, &'static str>>()?;
    if recipients.is_empty() {
        return Err("no recipients configured".into());
    }
    let db = Connection::open(config.state_file).map_err(|_| "cannot open wake state")?;
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS cursors(recipient TEXT PRIMARY KEY, last_id INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS attempts(recipient TEXT NOT NULL, handoff TEXT NOT NULL, next_attempt INTEGER NOT NULL, PRIMARY KEY(recipient, handoff));").map_err(|_| "cannot initialize wake state")?;
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| "cannot initialize HTTP client")?;
    loop {
        for (recipient, wake, _) in &recipients {
            if let Err(error) = poll(&client, &db, &board, recipient, wake, now_millis).await {
                eprintln!("{error}");
            }
        }
        let targets: Vec<_> = recipients
            .iter()
            .filter_map(|(id, wake, entries)| Some((id.as_str(), wake, entries.as_ref()?)))
            .collect();
        if !targets.is_empty() {
            if let Err(error) = entry_poll(&client, &db, &board, &targets, now_millis).await {
                eprintln!("{error}");
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State,
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };

    type TestState = Arc<Mutex<(Vec<String>, Vec<String>)>>;
    type TestEntries = Arc<Mutex<Vec<serde_json::Value>>>;
    type TestHooks = Arc<Mutex<Vec<serde_json::Value>>>;

    #[tokio::test]
    async fn retries_wakes_and_serializes_each_recipient() {
        let log = env::temp_dir().join(format!("loomboard-wake-log-{}", std::process::id()));
        WAKE_LOG.set(log.clone()).unwrap();
        let state = Arc::new(Mutex::new((
            vec!["first".to_string(), "second".to_string()],
            Vec::<String>::new(),
        )));
        let received = Arc::new(AtomicBool::new(false));
        let marker = received.clone();
        let app = Router::new()
            .route(
                "/pending/{recipient}",
                get(move |State(s): State<TestState>| {
                    let marker = marker.clone();
                    async move {
                        marker.store(true, Ordering::SeqCst);
                        Json(s.lock().unwrap().0.clone())
                    }
                }),
            )
            .route(
                "/hook",
                post(
                    |State(s): State<TestState>, Json(body): Json<serde_json::Value>| async move {
                        let mut s = s.lock().unwrap();
                        s.1.push(body["handoff_id"].as_str().unwrap().to_owned());
                        if s.1.len() == 1 {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::NO_CONTENT
                        }
                    },
                ),
            )
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE attempts(recipient TEXT NOT NULL, handoff TEXT NOT NULL, next_attempt INTEGER NOT NULL, PRIMARY KEY(recipient, handoff));").unwrap();
        let hook = Wake::Webhook(base.join("/hook").unwrap());
        let client = Client::new();
        let busy = Wake::Command {
            ready: Ready::Command(vec!["/usr/bin/false".into()]),
            wake: vec!["/usr/bin/true".into()],
        };
        poll(&client, &db, &base, "agent-b", &busy, || Ok(100_000))
            .await
            .unwrap();
        let attempts: i64 = db
            .query_row("SELECT count(*) FROM attempts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(attempts, 0);
        let failed = Wake::Command {
            ready: Ready::Command(vec!["/usr/bin/true".into()]),
            wake: vec!["/usr/bin/false".into()],
        };
        assert!(
            poll(&client, &db, &base, "agent-b", &failed, || Ok(100_000))
                .await
                .is_err()
        );
        assert!(!reserve(&db, "agent-b", "first", 101_000).unwrap());
        let ready = Wake::Command {
            ready: Ready::Command(vec!["/usr/bin/true".into()]),
            wake: vec!["/usr/bin/true".into()],
        };
        poll(&client, &db, &base, "agent-b", &ready, || Ok(130_000))
            .await
            .unwrap();
        db.execute("DELETE FROM attempts WHERE recipient = 'agent-b'", [])
            .unwrap();
        assert!(poll(&client, &db, &base, "agent-a", &hook, || {
            assert!(received.load(Ordering::SeqCst));
            Ok(100_000)
        })
        .await
        .is_err());
        poll(&client, &db, &base, "agent-a", &hook, || Ok(101_000))
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().1, ["first"]);
        poll(&client, &db, &base, "agent-a", &hook, || Ok(130_000))
            .await
            .unwrap();
        state.lock().unwrap().0.remove(0);
        poll(&client, &db, &base, "agent-a", &hook, || Ok(131_000))
            .await
            .unwrap();
        assert_eq!(state.lock().unwrap().1, ["first", "first", "second"]);
        let remaining: i64 = db
            .query_row(
                "SELECT count(*) FROM attempts WHERE handoff = 'first'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
        state.lock().unwrap().0.clear();
        poll(&client, &db, &base, "agent-a", &hook, || Ok(132_000))
            .await
            .unwrap();
        let remaining: i64 = db
            .query_row("SELECT count(*) FROM attempts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
        let log_text = std::fs::read_to_string(&log).unwrap();
        std::fs::remove_file(log).unwrap();
        assert!(log_text.contains("\tagent-a\thandoff:first\twake request failed\n"));
        assert!(log_text.contains("\tagent-a\thandoff:first\twoke\n"));
        assert!(log_text.contains("\tagent-a\thandoff:first\tno longer pending\n"));
        server.abort();
    }

    #[tokio::test]
    async fn entry_wake_filters_coalesces_and_keeps_cursor_on_failure() {
        let entries = Arc::new(Mutex::new(vec![
            serde_json::json!({"id":1,"actor":"x","topic":"signal:engineer","item":null,"to":null}),
        ]));
        let hooks = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let app = Router::new()
            .route(
                "/entries",
                get(
                    |State(s): State<(TestEntries, TestHooks)>,
                     axum::extract::Query(q): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| async move {
                        let all = s.0.lock().unwrap().clone();
                        Json(match q.get("after_id") {
                            Some(n) => all
                                .into_iter()
                                .filter(|e| e["id"].as_i64() > n.parse().ok())
                                .collect::<Vec<_>>(),
                            None => all.into_iter().rev().collect::<Vec<_>>(),
                        })
                    },
                ),
            )
            .route(
                "/hook",
                post(
                    |State(s): State<(TestEntries, TestHooks)>,
                     Json(body): Json<serde_json::Value>| async move {
                        s.1.lock().unwrap().push(body);
                        StatusCode::NO_CONTENT
                    },
                ),
            )
            .with_state((entries.clone(), hooks.clone()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE cursors(recipient TEXT PRIMARY KEY, last_id INTEGER NOT NULL); CREATE TABLE attempts(recipient TEXT NOT NULL, handoff TEXT NOT NULL, next_attempt INTEGER NOT NULL, PRIMARY KEY(recipient, handoff));").unwrap();
        let hook = Wake::Webhook(base.join("/hook").unwrap());
        let filter = EntryWake {
            topics: vec![],
            items: vec![],
            roles: vec!["engineer".into()],
            exclude_actors: vec!["me".into()],
        };
        let targets = [("bot", &hook, &filter)];
        let client = Client::new();
        // First poll starts at the newest entry: history is not replayed.
        entry_poll(&client, &db, &base, &targets, || Ok(100_000))
            .await
            .unwrap();
        assert!(hooks.lock().unwrap().is_empty());
        {
            let mut e = entries.lock().unwrap();
            e.push(serde_json::json!({"id":2,"actor":"x","topic":"signal:engineer","item":"a","to":null}));
            e.push(serde_json::json!({"id":3,"actor":"me","topic":"signal:engineer","item":null,"to":null}));
            e.push(serde_json::json!({"id":4,"actor":"x","topic":"signal:chief","item":null,"to":null}));
            e.push(serde_json::json!({"id":5,"actor":"x","topic":"signal:engineer","item":"b","to":"other"}));
            e.push(serde_json::json!({"id":6,"actor":"y","topic":"signal:engineer","item":"c","to":"bot"}));
        }
        entry_poll(&client, &db, &base, &targets, || Ok(101_000))
            .await
            .unwrap();
        let sent = hooks.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0],
            serde_json::json!({"entry_id":6,"topic":"signal:engineer","item":"c","actor":"y"})
        );
        entry_poll(&client, &db, &base, &targets, || Ok(102_000))
            .await
            .unwrap();
        assert_eq!(hooks.lock().unwrap().len(), 1);
        // A failed wake leaves the cursor in place.
        let failing = Wake::Command {
            ready: Ready::Command(vec!["/usr/bin/true".into()]),
            wake: vec!["/usr/bin/false".into()],
        };
        entries.lock().unwrap().push(
            serde_json::json!({"id":7,"actor":"y","topic":"signal:engineer","item":null,"to":null}),
        );
        entry_poll(&client, &db, &base, &[("bot", &failing, &filter)], || {
            Ok(103_000)
        })
        .await
        .unwrap();
        let seen: i64 = db
            .query_row("SELECT last_id FROM cursors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seen, 6);
        server.abort();
    }

    #[test]
    fn automation_ready_needs_idle_workspace_and_no_recent_open_run() {
        let agents =
            serde_json::json!({"ok":true,"result":{"agents":[{"worktreeId":"folder:other"}]}});
        assert!(workspace_idle("folder:mine", &agents));
        assert!(!workspace_idle("folder:other", &agents));
        let now = 10 * STUCK_RUN_MILLIS;
        let run = |status: &str, at: i64| serde_json::json!({"automationId":"a1","status":status,"createdAt":at,"startedAt":at});
        let page = |runs: Vec<serde_json::Value>| serde_json::json!({"ok":true,"result":{"runs":runs,"nextCursor":"next"}});
        let old = now - STUCK_RUN_MILLIS - 1;
        let history = vec![run("completed", now), run("dispatched", old)];
        assert!(runs_idle("a1", &page(history.clone()), now));
        assert!(!runs_idle("a2", &page(history), now));
        assert!(!runs_idle(
            "a1",
            &page(vec![run("running", now - 1000)]),
            now
        ));
    }

    #[test]
    fn reservation_survives_restart() {
        let path = std::env::temp_dir().join(format!(
            "loomboard-test-{}-{}.sqlite",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE attempts(recipient TEXT NOT NULL, handoff TEXT NOT NULL, next_attempt INTEGER NOT NULL, PRIMARY KEY(recipient, handoff));").unwrap();
        assert!(reserve(&db, "agent-a", "first", 100_000).unwrap());
        drop(db);
        let db = Connection::open(&path).unwrap();
        assert!(!reserve(&db, "agent-a", "first", 129_000).unwrap());
        assert!(reserve(&db, "agent-a", "first", 130_000).unwrap());
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn timed_out_command_stops_descendants() {
        let marker = std::env::temp_dir().join(format!(
            "loomboard-timeout-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ready = marker.with_extension("ready");
        let args = vec![
            "/bin/sh".into(),
            "-c".into(),
            "(sleep 1; touch \"$1\") & touch \"$2\"; wait".into(),
            "runner".into(),
            marker.to_string_lossy().into_owned(),
            ready.to_string_lossy().into_owned(),
        ];
        assert_eq!(
            command_with_timeout(&args, Duration::from_millis(100), &[]).await,
            Err("command timed out")
        );
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(ready.exists());
        assert!(!marker.exists());
        std::fs::remove_file(ready).unwrap();
    }
}

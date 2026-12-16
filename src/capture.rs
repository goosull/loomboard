//! Capture tool counts for each turn.

use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

const TALLY_PREFIX: &str = "turn; tools ";

// The text scrub is retained for its Python parity tests.
#[cfg(test)]
static SCRUB: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    [
        (r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----", "[KEY]"),
        (r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}", "[JWT]"),
        (r"\b(?:sk|pk|rk)-[A-Za-z0-9_-]{16,}", "[APIKEY]"),
        (r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})", "[GHTOKEN]"),
        (r"\bxox[abprs]-[A-Za-z0-9-]{10,}", "[SLACKTOKEN]"),
        (r"\b(?:sb[ps]_[A-Za-z0-9_-]{16,}|AKIA[0-9A-Z]{16})", "[CLOUDKEY]"),
        (r#"(?i)\b[A-Z0-9_]*(?:TOKEN|SECRET|PASSWORD|PASSWD|KEY|AUTH|CREDENTIAL|COOKIE|SESSION)[A-Z0-9_]*\s*[=:]\s*(?:"[^"]*"|'[^']*'|\S+)"#, "[REDACTED]"),
        (r"(?i)\b(?:bearer|basic)\s+[A-Za-z0-9._~+/=-]{8,}", "[REDACTED]"),
        (r"(?i)\b[a-z][a-z0-9+.-]*://\S+", "[URL]"),
        (r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}", "[EMAIL]"),
        (r"\b01[016789][- ]?\d{3,4}[- ]?\d{4}\b|\+\d{1,3}[ -]?\d{2,4}[ -]?\d{3,4}[ -]?\d{4}\b", "[PHONE]"),
        (r"\b\d{6}-?[1-4]\d{6}\b", "[RRN]"),
        (r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b", "[UUID]"),
        (r"\b[0-9a-fA-F]{32,}\b", "[HEX]"),
        (r"[A-Za-z0-9+/_-]{40,}={0,2}", "[BLOB]"),
        (r#"(?:~|\.{1,2})?/(?:[^\s/`'"]+/)*[^\s/`'"]*"#, "[PATH]"),
        (r"\b[\w.-]+\.(?:tsx?|jsx?|py|sql|json|md|sh|toml|ya?ml|env|txt|html|css)\b", "[FILE]"),
    ]
    .into_iter()
    .map(|(pattern, rep)| (Regex::new(pattern).unwrap(), rep))
    .collect()
});
static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN|\beyJ[A-Za-z0-9_-]{8,}\.|\b(?:sk|pk|rk)-[A-Za-z0-9_-]{16,}|\bgh[pousr]_|\bxox[abprs]-|(?i:bearer\s+\S{8,})").unwrap()
});

#[cfg(test)]
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

#[cfg(test)]
fn scrub(s: &str, n: usize) -> String {
    let mut s = s.to_string();
    for (rx, rep) in SCRUB.iter() {
        s = rx.replace_all(&s, *rep).into_owned();
    }
    s.split(is_space)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(n)
        .collect()
}

fn append(path: &Path, line: &str) -> Option<()> {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .ok()?;
    file.write_all(format!("{line}\n").as_bytes()).ok()
}

fn take_jsonl(path: &Path) -> Option<Vec<String>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::InvalidData => return None,
        Err(_) => return Some(Vec::new()),
    };
    let lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    if lines
        .iter()
        .any(|l| serde_json::from_str::<Value>(l).is_err())
    {
        return None;
    }
    let _ = fs::remove_file(path);
    Some(lines)
}

pub fn run(bot: Option<&String>) -> ! {
    let _ = capture(bot);
    std::process::exit(0)
}

fn capture(bot: Option<&String>) -> Option<()> {
    let bot = bot?;
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).ok()?;
    let d: Value = serde_json::from_str(if input.is_empty() { "{}" } else { &input }).ok()?;
    d.as_object()?;
    let sid = match &d["session_id"] {
        Value::Null => "",
        Value::String(s) => s,
        _ => return None,
    };
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let cfg_dir = home.join(".config/loomboard/capture");
    let cfg: Value =
        serde_json::from_str(&fs::read_to_string(cfg_dir.join(format!("{bot}.json"))).ok()?)
            .ok()?;
    let state = home.join(".local/state/loomboard-capture").join(bot);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state)
        .ok()?;
    let key: String = Sha256::digest(sid.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()[..10]
        .into();
    let entry = capture_entry(&d, bot, &state, &key)?;
    if unsafe { libc::fork() } != 0 {
        return None;
    }
    unsafe { libc::setsid() };
    let token = fs::read_to_string(cfg_dir.join(format!("{bot}.token")))
        .ok()?
        .trim()
        .to_string();
    send(&cfg, &token, &state, entry)
}

fn capture_entry(d: &Value, bot: &str, state: &Path, key: &str) -> Option<String> {
    let tally = state.join(format!("tally-{key}.jsonl"));
    let ev = d["hook_event_name"].as_str();
    if let Some("PostToolUse" | "PostToolUseFailure") = ev {
        let tn = d["tool_name"].as_str().unwrap_or("");
        let valid = (1..=80).contains(&tn.chars().count())
            && tn
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_:.-".contains(c));
        let t = Value::from(if valid { tn } else { "[other]" });
        append(
            &tally,
            &format!("{{\"t\": {t}, \"ok\": {}}}", ev == Some("PostToolUse")),
        )?;
        return None;
    }
    if !matches!(ev, Some("Stop" | "SubagentStop")) {
        return None;
    }
    let rows = take_jsonl(&tally)?;
    if rows.is_empty() {
        return None;
    }
    let mut tools: Vec<(String, usize)> = Vec::new();
    let mut fails = 0;
    for row in &rows {
        let row: Value = serde_json::from_str(row).ok()?;
        let t = row["t"].as_str()?;
        if !row["ok"].as_bool()? {
            fails += 1;
        }
        match tools.iter_mut().find(|(k, _)| k == t) {
            Some(entry) => entry.1 += 1,
            None => tools.push((t.to_string(), 1)),
        }
    }
    tools.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let mut line = format!(
        "{TALLY_PREFIX}{}",
        tools
            .iter()
            .take(6)
            .map(|(k, v)| format!("{k}x{v}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    if fails > 0 {
        line += &format!("; fail {fails}");
    }
    line += &format!("; src: orca chat {key}");
    let content: String = line.chars().take(400).collect();
    if SECRET.is_match(&content) {
        return None;
    }
    Some(format!(
        "{{\"topic\": {}, \"content\": {}}}",
        Value::from(format!("capture-{bot}")),
        Value::from(content)
    ))
}

fn take_pending_tallies(path: &Path) -> Option<Vec<String>> {
    let mut queue = take_jsonl(path)?;
    // Older versions also queued entries with assistant text as the prefix.
    queue.retain(|row| {
        serde_json::from_str::<Value>(row).is_ok_and(|entry| {
            entry["summary"].is_null()
                && entry["content"]
                    .as_str()
                    .is_some_and(|content| content.starts_with(TALLY_PREFIX))
        })
    });
    Some(queue)
}

fn send(cfg: &Value, token: &str, state: &Path, entry: String) -> Option<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .build()
        .ok()?;
    let url = cfg["url"]
        .as_str()
        .map(|u| format!("{}/entries", u.trim_end_matches('/')));
    let pending = state.join("pending.jsonl");
    let mut queue = take_pending_tallies(&pending)?;
    queue.push(entry);
    runtime.block_on(async {
        for (i, body) in queue.iter().enumerate() {
            let mut ok = false;
            for _ in 0..2 {
                ok = match &url {
                    Some(url) => client
                        .post(url)
                        .bearer_auth(token)
                        .header("Content-Type", "application/json")
                        .body(body.clone())
                        .send()
                        .await
                        .is_ok_and(|r| matches!(r.status().as_u16(), 200 | 201)),
                    None => false,
                };
                if ok {
                    break;
                }
            }
            if !ok {
                let rest = &queue[i..];
                for row in &rest[rest.len().saturating_sub(200)..] {
                    append(&pending, row);
                }
                return;
            }
        }
    });
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRUB_GOLDEN: &[(&str, &str)] = &[
        ("key -----BEGIN TEST PRIVATE KEY-----\nfake\nfake\n-----END TEST PRIVATE KEY----- done", "key [KEY] done"),
        ("jwt eyJmYWtlLWhlYWRlcg.eyJmYWtlLWJvZHk.ZmFrZS1zaWduYXR1cmU end", "jwt [JWT] end"),
        ("keys sk-FAKEfakeFAKEfake0000 pk-test_fake_fake_fake_0 rk-short", "keys [APIKEY] [APIKEY] rk-short"),
        ("gh ghp_FAKEfakeFAKEfake00000 github_pat_FAKE_fake_FAKE_fake_000 gho_short", "gh [GHTOKEN] [GHTOKEN] gho_short"),
        ("slack xoxb-0000-fake-fake xoxp-short", "slack [SLACKTOKEN] xoxp-short"),
        ("cloud sbp_FAKEfakeFAKEfake0000 AKIAFAKEFAKEFAKEFAKE", "cloud [CLOUDKEY] [CLOUDKEY]"),
        ("env API_KEY=fakevalue password: \"two words\" session='a b' MY_TOKEN : x", "env [REDACTED] [REDACTED] [REDACTED] [REDACTED]"),
        ("Authorization: Bearer fakefakefake0000 then use bearer FAKEfake0000 and Basic ZmFrZTpmYWtl", "[REDACTED] fakefakefake0000 then use [REDACTED] and [REDACTED]"),
        ("see https://example.com/a?b=c and git+ssh://host/repo.git", "see [URL] and [URL]"),
        ("mail someone.fake@example.com now", "mail [EMAIL] now"),
        ("call 010-0000-0000 or 01012345678 or +82 10 0000 0000", "call [PHONE] or [PHONE] or [PHONE]"),
        ("rrn 900101-1234567 and 9001011234567", "rrn [RRN] and [RRN]"),
        ("id 123e4567-e89b-12d3-a456-426614174000 ok", "id [UUID] ok"),
        ("hash 0123456789abcdef0123456789abcdef01 ok", "hash [HEX] ok"),
        ("blob QUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVphYmNkZWZnaGlq== ok", "blob [BLOB] ok"),
        ("paths /home/user/project/src ~/notes/x ./rel/dir ../up a/b", "paths [PATH] [PATH] [PATH] [PATH] a[PATH]"),
        ("files notes.md config.toml app.tsx run.sh .env data.yaml", "files [FILE] [FILE] [FILE] [FILE] .env [FILE]"),
        ("한국어 설명과   공백\t\n정리\u{1f}끝 \u{a0} nbsp", "한국어 설명과 공백 정리 끝 nbsp"),
        ("plain text stays", "plain text stays"),
    ];
    const SECRET_GOLDEN: &[(&str, bool)] = &[
        ("bearer !!!!!!!!", true),
        ("ghp_x", true),
        ("gho_", true),
        ("xoxb-", true),
        ("-----BEGIN", true),
        ("eyJabcdefgh.", true),
        ("sk-aaaaaaaaaaaaaaaa", true),
        ("BEARER aaaaaaaa", true),
        ("bearer short", false),
        ("plain words", false),
        ("turn; tools Bashx2; src: orca chat 0123456789", false),
        ("xyzghp_x", false),
    ];

    #[test]
    fn scrub_matches_python_golden() {
        for (input, expected) in SCRUB_GOLDEN {
            assert_eq!(scrub(input, 200), *expected, "{input}");
        }
        assert_eq!(scrub(&"가".repeat(250), 200), "가".repeat(200));
        for (input, expected) in SECRET_GOLDEN {
            assert_eq!(SECRET.is_match(input), *expected, "{input}");
        }
    }

    #[test]
    fn capture_only_emits_tool_counts() {
        use serde_json::json;
        use std::time::{SystemTime, UNIX_EPOCH};

        let state = std::env::temp_dir().join(format!(
            "loomboard-capture-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
        let transcript = state.join("transcript.jsonl");
        fs::write(
            &transcript,
            json!({
                "type": "assistant",
                "message": {"content": [{"type": "text", "text": "DECISION: transcript marker"}]},
            })
            .to_string(),
        )
        .unwrap();
        let event = |d| capture_entry(&d, "fixture", &state, "0123456789");
        let message =
            "Ordinary assistant text\n- **PROGRESS:** private work\n> DECISION: private choice";
        let assistant_stop = event(json!({
            "hook_event_name": "Stop",
            "last_assistant_message": message,
        }));
        let tool_events = [
            event(json!({"hook_event_name": "PostToolUse", "tool_name": "Bash"})),
            event(json!({"hook_event_name": "PostToolUseFailure", "tool_name": "Bash"})),
            event(json!({"hook_event_name": "PostToolUse", "tool_name": "/private/fixture.txt"})),
        ];
        let turn = event(json!({
            "hook_event_name": "SubagentStop",
            "last_assistant_message": message,
            "transcript_path": transcript,
        }));
        let repeated_stop = event(json!({
            "hook_event_name": "Stop",
            "last_assistant_message": "Ordinary assistant text",
        }));
        event(json!({"hook_event_name": "PostToolUse", "tool_name": "ghp_x"}));
        let secret_stop = event(json!({"hook_event_name": "Stop"}));

        let pending = state.join("pending.jsonl");
        let queued_tally = json!({
            "topic": "capture-fixture",
            "content": "turn; tools Readx1; src: orca chat 0123456789",
        })
        .to_string();
        for content in [
            "PROGRESS: private work; tools Readx1; src: orca chat 0123456789",
            "DECISION: private choice; tools Readx1; src: orca chat 0123456789",
            "Ordinary assistant text; tools Readx1; src: orca chat 0123456789",
        ] {
            append(
                &pending,
                &json!({"topic": "capture-fixture", "content": content}).to_string(),
            )
            .unwrap();
        }
        append(
            &pending,
            &json!({
                "topic": "capture-fixture",
                "content": "turn; tools Readx1; src: orca chat 0123456789",
                "summary": "Ordinary assistant text",
            })
            .to_string(),
        )
        .unwrap();
        append(&pending, &queued_tally).unwrap();
        let queued = take_pending_tallies(&pending).unwrap();
        fs::remove_dir_all(&state).unwrap();

        assert!(assistant_stop.is_none());
        assert_eq!(tool_events, [None, None, None]);
        assert!(repeated_stop.is_none());
        assert!(secret_stop.is_none());
        assert_eq!(queued, [queued_tally]);
        let payload = turn.unwrap();
        let expected = "turn; tools Bashx2,[other]x1; fail 1; src: orca chat 0123456789";
        assert_eq!(
            serde_json::from_str::<Value>(&payload).unwrap(),
            json!({"topic": "capture-fixture", "content": expected})
        );
        let entry: crate::Entry = serde_json::from_str(&payload).unwrap();
        assert_eq!(entry.content, expected);
    }
}

use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Router,
};
use rmcp::{
    handler::server::wrapper::Parameters,
    model::{
        Implementation, ListResourcesResult, PaginatedRequestParams, ReadResourceRequestParams,
        ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ServerCapabilities,
        ServerConfig,
    },
    schemars,
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::{
        streamable_http_server::session::never::NeverSessionManager, StreamableHttpServerConfig,
        StreamableHttpService,
    },
    RoleServer, ServerHandler,
};
use serde::{Deserialize, Serialize};
use std::{
    env,
    io::Read,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use unicode_normalization::UnicodeNormalization;

const BOARD_URL: &str = "http://localhost:8787/entries";
const MAX_REQUEST: usize = 8192;
const MAX_PER_MINUTE: u32 = 120;
const STATUS_URI: &str = "loomboard://status";
const STATUS_LINE: &str = "loomboard-ingest ok";

fn token_file(path: &Path) -> Result<String, &'static str> {
    let mut file = std::fs::File::open(path).map_err(|_| "cannot open token file")?;
    let metadata = file.metadata().map_err(|_| "cannot inspect token file")?;
    if !metadata.is_file() {
        return Err("token must be a regular file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("token file must be private");
        }
    }
    let mut token = String::new();
    file.read_to_string(&mut token)
        .map_err(|_| "cannot read token file")?;
    let token = token.trim();
    if token.len() < 32
        || !token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err("invalid token format");
    }
    Ok(token.to_owned())
}

#[derive(Clone)]
struct Gateway {
    token: Arc<String>,
    board_token: Arc<String>,
    board_url: String,
    source_rules: Arc<Vec<SourceRule>>,
    client: reqwest::Client,
    rate: Arc<Mutex<(Instant, u32)>>,
    instructions: Option<String>,
}

async fn protect(State(gateway): State<Gateway>, request: Request, next: Next) -> Response {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let allowed = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(s, _)| s.eq_ignore_ascii_case("Bearer"))
        .is_some_and(|(_, v)| {
            bool::from(
                gateway
                    .token
                    .as_bytes()
                    .ct_eq(v.trim_start_matches(' ').as_bytes()),
            )
        });
    let status = if !allowed {
        Some(StatusCode::UNAUTHORIZED)
    } else {
        match gateway.rate.lock() {
            Ok(mut rate) => {
                if rate.0.elapsed() >= Duration::from_secs(60) {
                    *rate = (Instant::now(), 0);
                }
                if rate.1 >= MAX_PER_MINUTE {
                    Some(StatusCode::TOO_MANY_REQUESTS)
                } else {
                    rate.1 += 1;
                    None
                }
            }
            Err(_) => Some(StatusCode::SERVICE_UNAVAILABLE),
        }
    };
    if let Some(status) = status {
        eprintln!("{now} ingest_request status={}", status.as_u16());
        let mut response = status.into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, "Bearer".parse().unwrap());
        }
        return response;
    }
    let (parts, body) = request.into_parts();
    let body = match to_bytes(body, MAX_REQUEST).await {
        Ok(body) => body,
        Err(_) => {
            eprintln!("{now} ingest_request status=413");
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        }
    };
    let response = next.run(Request::from_parts(parts, Body::from(body))).await;
    eprintln!("{now} ingest_request status={}", response.status().as_u16());
    response
}

#[derive(Deserialize, schemars::JsonSchema)]
struct Context {
    kind: String,
    summary: String,
    source_url: String,
}

#[derive(Deserialize)]
struct SourceRuleConfig {
    origin: String,
    path_segments: Vec<String>,
    query_keys: std::collections::HashMap<String, String>,
}

#[derive(Clone)]
struct SourceRule {
    origin: String,
    path_segments: Vec<regex::Regex>,
    query_keys: std::collections::HashMap<String, regex::Regex>,
}

fn compile_shape(pattern: &str) -> Result<regex::Regex, &'static str> {
    if pattern.is_empty() || pattern.len() > 256 {
        return Err("invalid source rules");
    }
    regex::RegexBuilder::new(&format!(r"\A(?:{pattern})\z"))
        .size_limit(65536)
        .dfa_size_limit(65536)
        .build()
        .map_err(|_| "invalid source rules")
}

fn compile_rules(config: Vec<SourceRuleConfig>) -> Result<Vec<SourceRule>, &'static str> {
    if config.is_empty() {
        return Err("source rules cannot be empty");
    }
    config
        .into_iter()
        .map(|rule| {
            let url = reqwest::Url::parse(&rule.origin).map_err(|_| "invalid source rules")?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
                || url.origin().ascii_serialization() != rule.origin
                || rule.path_segments.is_empty()
                || rule.path_segments.len() > 20
            {
                return Err("invalid source rules");
            }
            let path_segments = rule
                .path_segments
                .iter()
                .map(|p| compile_shape(p))
                .collect::<Result<Vec<_>, _>>()?;
            let query_keys = rule
                .query_keys
                .into_iter()
                .map(|(key, pattern)| {
                    if key.is_empty()
                        || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                        || [
                            "token",
                            "secret",
                            "password",
                            "credential",
                            "api_key",
                            "authorization",
                        ]
                        .iter()
                        .any(|term| key.to_ascii_lowercase().contains(term))
                    {
                        return Err("invalid source rules");
                    }
                    Ok((key, compile_shape(&pattern)?))
                })
                .collect::<Result<std::collections::HashMap<_, _>, _>>()?;
            Ok(SourceRule {
                origin: rule.origin,
                path_segments,
                query_keys,
            })
        })
        .collect()
}

fn source_rules_file(path: &Path) -> Result<Vec<SourceRule>, &'static str> {
    let mut file = std::fs::File::open(path).map_err(|_| "cannot open source rules")?;
    let metadata = file.metadata().map_err(|_| "cannot inspect source rules")?;
    if !metadata.is_file() || metadata.len() > 65536 {
        return Err("invalid source rules");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("source rules must be private");
        }
    }
    let mut input = String::new();
    file.read_to_string(&mut input)
        .map_err(|_| "cannot read source rules")?;
    compile_rules(serde_json::from_str(&input).map_err(|_| "invalid source rules")?)
}

fn credential_pattern(value: &str) -> bool {
    let lower = value.to_lowercase();
    if [
        "-----begin",
        "private key",
        "postgres://",
        "postgresql://",
        "mysql://",
        "mongodb://",
        "mongodb+srv://",
        "redis://",
        "password=",
        "password:",
        "secret=",
        "secret:",
        "api_key=",
        "api_key:",
        "token=",
        "token:",
        "bearer ",
    ]
    .iter()
    .any(|v| lower.contains(v))
    {
        return true;
    }
    lower
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .any(|part| {
            ["sk-", "xoxb-", "xoxp-", "ghp_", "github_pat_", "akia"]
                .iter()
                .any(|prefix| part.starts_with(prefix) && part.len() >= prefix.len() + 12)
        })
}

fn iso_date(value: &str) -> bool {
    let b = value.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
}

/// Why `screen` rejected an entry: `error` is the stable code, `reason` names
/// the source rule that failed when `error` is `invalid_source`.
struct Reject {
    error: &'static str,
    reason: Option<&'static str>,
}

impl Reject {
    fn new(error: &'static str) -> Self {
        Self {
            error,
            reason: None,
        }
    }

    fn source(reason: &'static str) -> Self {
        Self {
            error: "invalid_source",
            reason: Some(reason),
        }
    }
}

fn screen(entry: &Context, rules: &[SourceRule]) -> Result<reqwest::Url, Reject> {
    if !matches!(entry.kind.as_str(), "summary" | "decision" | "action")
        || entry.summary.trim().is_empty()
        || entry.summary.len() > 600
        || entry.source_url.len() > 2048
    {
        return Err(Reject::new("invalid_entry"));
    }
    if entry.source_url.to_lowercase().contains("%2e") {
        return Err(Reject::source("encoded_dot"));
    }
    let mut url =
        reqwest::Url::parse(&entry.source_url).map_err(|_| Reject::source("unparseable"))?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(Reject::source("scheme_or_userinfo_or_fragment"));
    }
    if let Some(trimmed) = url.path().strip_suffix('/').map(str::to_owned) {
        url.set_path(&trimmed);
    }
    let segments = url
        .path()
        .strip_prefix('/')
        .ok_or(Reject::source("path"))?
        .split('/')
        .map(|segment| {
            let decoded = percent_encoding::percent_decode_str(segment)
                .decode_utf8()
                .map_err(|_| Reject::source("path"))?;
            let normalized: String = decoded.nfkc().collect();
            if normalized.is_empty()
                || normalized.len() > 128
                || normalized == "."
                || normalized == ".."
                || !normalized
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'))
                || credential_pattern(&normalized)
            {
                return Err(Reject::source("path"));
            }
            Ok(normalized)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut seen = std::collections::HashSet::new();
    let mut query = Vec::new();
    for (key, value) in url.query_pairs() {
        if !seen.insert(key.to_string())
            || value.is_empty()
            || value.len() > 128
            || !value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
            || credential_pattern(&value)
        {
            return Err(Reject::source("query"));
        }
        query.push((key.to_string(), value.to_string()));
    }
    let matched = rules.iter().any(|rule| {
        url.origin().ascii_serialization() == rule.origin
            && rule.path_segments.len() == segments.len()
            && rule
                .path_segments
                .iter()
                .zip(&segments)
                .all(|(pattern, value)| pattern.is_match(value))
            && query.iter().all(|(key, value)| {
                rule.query_keys
                    .get(key)
                    .is_some_and(|pattern| pattern.is_match(value))
            })
    });
    if !matched {
        return Err(Reject::source("no_matching_rule"));
    }
    let value: String = entry.summary.nfkc().collect::<String>().to_lowercase();
    if credential_pattern(&value) {
        return Err(Reject::new("credential_pattern"));
    }
    if value.contains('@')
        || [
            "social security",
            "passport number",
            "home address",
            "date of birth",
        ]
        .iter()
        .any(|term| value.contains(term))
    {
        return Err(Reject::new("personal_identifier"));
    }
    let date_filtered = value
        .split_whitespace()
        .map(|word| {
            if iso_date(word.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | ':'))) {
                "date"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let mut digits = 0;
    for ch in date_filtered.chars() {
        if ch.is_numeric() {
            digits += 1;
        } else if !matches!(ch, ' ' | '-' | '.' | '(' | ')' | '+') {
            digits = 0;
        }
        if digits >= 7 {
            return Err(Reject::new("personal_identifier"));
        }
    }
    if value.chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '\u{2028}'
                    | '\u{2029}'
                    | '"'
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | '«'
                    | '»'
                    | '‹'
                    | '›'
                    | '「'
                    | '」'
                    | '>'
            )
    }) {
        return Err(Reject::new("verbatim_pattern"));
    }
    if value
        .split(|c: char| {
            !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '=' || c == '/')
        })
        .any(|part| {
            part.len() >= 32
                && part.chars().any(|c| c.is_ascii_digit())
                && part.chars().any(|c| c.is_ascii_alphabetic())
        })
    {
        return Err(Reject::new("opaque_value"));
    }
    Ok(url)
}

#[derive(Serialize)]
struct BoardEntry {
    topic: String,
    content: String,
}

#[derive(Clone)]
struct Ingest {
    gateway: Gateway,
}

#[tool_router]
impl Ingest {
    #[tool(
        description = "Append a short derived summary with its source link; never submit raw content or secrets"
    )]
    async fn write_context(
        &self,
        Parameters(entry): Parameters<Context>,
    ) -> Result<String, rmcp::ErrorData> {
        let url = screen(&entry, &self.gateway.source_rules).map_err(|reject| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            eprintln!(
                "{now} context_write rejected={} reason={}",
                reject.error,
                reject.reason.unwrap_or("-")
            );
            rmcp::ErrorData::invalid_params(
                "entry rejected by screen",
                Some(serde_json::json!({ "error": reject.error, "reason": reject.reason })),
            )
        })?;
        let payload = BoardEntry {
            topic: entry.kind,
            content: format!("{}\nSource: {}", entry.summary, url),
        };
        let result = self
            .gateway
            .client
            .post(&self.gateway.board_url)
            .bearer_auth(self.gateway.board_token.as_str())
            .json(&payload)
            .send()
            .await;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        match result {
            Ok(response) if response.status().is_success() => {
                eprintln!("{now} context_write outcome=saved")
            }
            Ok(_) => {
                eprintln!("{now} context_write outcome=rejected");
                return Err(rmcp::ErrorData::internal_error(
                    "board rejected entry",
                    None,
                ));
            }
            Err(_) => {
                eprintln!("{now} context_write outcome=unknown");
                return Err(rmcp::ErrorData::internal_error(
                    "board request failed; outcome may be unknown",
                    None,
                ));
            }
        }
        Ok("context saved".into())
    }
}

#[tool_handler]
impl ServerHandler for Ingest {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        let config =
            ServerConfig::new(capabilities).with_server_info(Implementation::from_build_env());
        match &self.gateway.instructions {
            Some(text) => config.with_instructions(text.clone()),
            None => config,
        }
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, rmcp::ErrorData> {
        let status = Resource::new(STATUS_URI, "status").with_mime_type("text/plain");
        Ok(ListResourcesResult::with_all_items(vec![status]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, rmcp::ErrorData> {
        if request.uri != STATUS_URI {
            return Err(rmcp::ErrorData::resource_not_found(
                "Unknown resource",
                None,
            ));
        }
        let contents = ResourceContents::text(STATUS_LINE, STATUS_URI).with_mime_type("text/plain");
        Ok(ReadResourceResult::new(vec![contents]).into())
    }
}

fn app(gateway: Gateway) -> Router {
    let mcp_gateway = gateway.clone();
    let mut config = StreamableHttpServerConfig::default().enforce_origin_validation();
    config.legacy_session_mode = false;
    config.json_response = true;
    let service = StreamableHttpService::new(
        move || {
            Ok(Ingest {
                gateway: mcp_gateway.clone(),
            })
        },
        Arc::new(NeverSessionManager::default()),
        config,
    );
    Router::new()
        .nest_service("/mcp", service)
        .layer(middleware::from_fn_with_state(gateway, protect))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let token = token_file(Path::new(&env::var("INGEST_TOKEN_FILE")?))?;
    let board_token = token_file(Path::new(&env::var("INGEST_BOARD_TOKEN_FILE")?))?;
    if bool::from(token.as_bytes().ct_eq(board_token.as_bytes())) {
        return Err("tokens must be distinct".into());
    }
    let source_rules = source_rules_file(Path::new(&env::var("INGEST_SOURCE_RULES_FILE")?))?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(5))
        .build()?;
    let board_url = match env::var("INGEST_BOARD_PORT") {
        Ok(value) => format!("http://localhost:{}/entries", value.parse::<u16>()?),
        Err(env::VarError::NotPresent) => BOARD_URL.into(),
        Err(error) => return Err(error.into()),
    };
    let port = env::var("INGEST_PORT")
        .unwrap_or_else(|_| "8789".into())
        .parse::<u16>()?;
    let instructions = env::var("LOOMBOARD_SERVER_INSTRUCTIONS")
        .ok()
        .filter(|text| !text.is_empty());
    if instructions
        .as_ref()
        .is_some_and(|t| t.chars().count() > 2000)
    {
        return Err("LOOMBOARD_SERVER_INSTRUCTIONS exceeds 2000 characters".into());
    }
    let gateway = Gateway {
        token: Arc::new(token),
        board_token: Arc::new(board_token),
        board_url,
        source_rules: Arc::new(source_rules),
        client,
        rate: Arc::new(Mutex::new((Instant::now(), 0))),
        instructions,
    };
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    axum::serve(listener, app(gateway)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, http::Request};
    use tower::ServiceExt;

    fn test_rules() -> Vec<SourceRule> {
        compile_rules(vec![SourceRuleConfig {
            origin: "https://example.org".into(),
            path_segments: vec!["entry".into(), "(?:a|C[0-9]{3})".into()],
            query_keys: std::collections::HashMap::from([
                ("thread_ts".into(), "[0-9]{1,16}\\.[0-9]{1,6}".into()),
                ("cid".into(), "[A-Z][0-9]{1,8}".into()),
            ]),
        }])
        .unwrap()
    }

    #[test]
    fn screen_rejects_sensitive_patterns_and_missing_sources() {
        for value in [
            "password=example",
            "sk-abcdefghijklmnop1234",
            "-----BEGIN PRIVATE KEY-----",
            "postgres://example",
            "person@example.org",
            "+1 (555) 123-4567",
            "passport number: example",
            "A long quote: \"quoted source text\"",
            "c3ludGhldGljLXNlY3JldC0xMjM0NTY3OA==",
        ] {
            let entry = Context {
                kind: "summary".into(),
                summary: value.into(),
                source_url: "https://example.org/entry/a".into(),
            };
            assert!(
                screen(&entry, &test_rules()).is_err(),
                "synthetic example was accepted"
            );
        }
        let missing = Context {
            kind: "summary".into(),
            summary: "Review the change".into(),
            source_url: "".into(),
        };
        assert!(screen(&missing, &test_rules()).is_err());
        let large = Context {
            kind: "summary".into(),
            summary: "x".repeat(601),
            source_url: "https://example.org/entry/a".into(),
        };
        assert!(screen(&large, &test_rules()).is_err());
        let safe = Context {
            kind: "decision".into(),
            summary: "Review the change".into(),
            source_url: "https://example.org/entry/a".into(),
        };
        assert!(screen(&safe, &test_rules()).is_ok());
    }

    #[test]
    fn screen_checks_normalized_text_and_source_rules() {
        let make = |summary: &str, source: &str| Context {
            kind: "summary".into(),
            summary: summary.into(),
            source_url: source.into(),
        };
        assert!(screen(
            &make(
                "Review task-ready on 2026-12-14",
                "https://example.org/entry/a?thread_ts=12345.67&cid=C123"
            ),
            &test_rules()
        )
        .is_ok());
        for value in [
            "\u{ff50}assword=example",
            "Call \u{0661}\u{0662}\u{0663}\u{0664}\u{0665}\u{0666}\u{0667}",
            "Copy\u{2028}the text",
        ] {
            assert!(screen(&make(value, "https://example.org/entry/a"), &test_rules()).is_err());
        }
        for source in [
            "https://other.example/entry/a",
            "https://example.org/entry/Alice",
            "https://example.org/entry/a?cid=Alice",
            "https://example.org/entry/a?thread_ts=not-a-timestamp",
            "https://example.org/entry/%40person",
            "https://example.org/entry/%2Fsecret",
            "https://example.org/entry/a?access_token=abc",
            "https://example.org/entry/a?cid=one&cid=two",
        ] {
            assert!(screen(&make("Review the change", source), &test_rules()).is_err());
        }
    }

    #[test]
    fn screen_reports_source_reason_and_accepts_one_trailing_slash() {
        let make = |source: &str| Context {
            kind: "summary".into(),
            summary: "Review the change".into(),
            source_url: source.into(),
        };
        let reject = |source: &str| screen(&make(source), &test_rules()).err().unwrap();
        let bad = reject("https://example.org/entry/%40person");
        assert_eq!((bad.error, bad.reason), ("invalid_source", Some("path")));
        let bad = reject("http://example.org/entry/a");
        assert_eq!(bad.reason, Some("scheme_or_userinfo_or_fragment"));
        let bad = reject("https://other.example/entry/a");
        assert_eq!(bad.reason, Some("no_matching_rule"));
        assert_eq!(reject("https://example.org/entry/a//").reason, Some("path"));
        let url = screen(&make("https://example.org/entry/a/"), &test_rules()).ok();
        assert_eq!(
            url.map(|u| u.to_string()).as_deref(),
            Some("https://example.org/entry/a")
        );
    }

    #[tokio::test]
    async fn gateway_requires_token_and_only_lists_write_context() {
        let gateway = Gateway {
            token: Arc::new("a".repeat(32)),
            board_token: Arc::new("b".repeat(32)),
            board_url: BOARD_URL.into(),
            source_rules: Arc::new(test_rules()),
            client: reqwest::Client::new(),
            rate: Arc::new(Mutex::new((Instant::now(), 0))),
            instructions: None,
        };
        let router = app(gateway);
        let denied = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
        let oversized = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("authorization", format!("Bearer {}", "a".repeat(32)))
                    .body(Body::from("x".repeat(MAX_REQUEST + 1)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
        let exhausted = Gateway {
            token: Arc::new("a".repeat(32)),
            board_token: Arc::new("b".repeat(32)),
            board_url: BOARD_URL.into(),
            source_rules: Arc::new(test_rules()),
            client: reqwest::Client::new(),
            rate: Arc::new(Mutex::new((Instant::now(), MAX_PER_MINUTE))),
            instructions: None,
        };
        let limited = app(exhausted)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("authorization", format!("Bearer {}", "a".repeat(32)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        let listed = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("host", "localhost")
                    .header("authorization", format!("Bearer {}", "a".repeat(32)))
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("mcp-protocol-version", "2025-11-25")
                    .body(Body::from(
                        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(listed.status(), StatusCode::OK);
        let body = to_bytes(listed.into_body(), 65536).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let tools = json["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "write_context");
    }

    #[tokio::test]
    async fn initialize_returns_configured_instructions_only_when_set() {
        for configured in [Some("This board is private to its owner."), None] {
            let router = app(Gateway {
                token: Arc::new("a".repeat(32)),
                board_token: Arc::new("b".repeat(32)),
                board_url: BOARD_URL.into(),
                source_rules: Arc::new(test_rules()),
                client: reqwest::Client::new(),
                rate: Arc::new(Mutex::new((Instant::now(), 0))),
                instructions: configured.map(Into::into),
            });
            let response = router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/mcp")
                        .header("host", "localhost")
                        .header("authorization", format!("Bearer {}", "a".repeat(32)))
                        .header("content-type", "application/json")
                        .header("accept", "application/json, text/event-stream")
                        .body(Body::from(
                            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = to_bytes(response.into_body(), 65536).await.unwrap();
            let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(json["result"]["instructions"].as_str(), configured);
        }
    }

    #[tokio::test]
    async fn status_resource_is_listed_and_readable() {
        let router = app(Gateway {
            token: Arc::new("a".repeat(32)),
            board_token: Arc::new("b".repeat(32)),
            board_url: BOARD_URL.into(),
            source_rules: Arc::new(test_rules()),
            client: reqwest::Client::new(),
            rate: Arc::new(Mutex::new((Instant::now(), 0))),
            instructions: None,
        });
        let call = |body: &'static str| {
            let router = router.clone();
            async move {
                let response = router
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/mcp")
                            .header("host", "localhost")
                            .header("authorization", format!("Bearer {}", "a".repeat(32)))
                            .header("content-type", "application/json")
                            .header("accept", "application/json, text/event-stream")
                            .header("mcp-protocol-version", "2025-11-25")
                            .body(Body::from(body))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                let body = to_bytes(response.into_body(), 65536).await.unwrap();
                serde_json::from_slice::<serde_json::Value>(&body).unwrap()
            }
        };
        let listed =
            call(r#"{"jsonrpc":"2.0","id":1,"method":"resources/list","params":{}}"#).await;
        let resources = listed["result"]["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0]["uri"], STATUS_URI);
        assert_eq!(resources[0]["mimeType"], "text/plain");
        let read = call(
            r#"{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"loomboard://status"}}"#,
        )
        .await;
        assert_eq!(read["result"]["contents"][0]["text"], STATUS_LINE);
        let other = call(
            r#"{"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"loomboard://other"}}"#,
        )
        .await;
        assert_eq!(other["error"]["code"], -32002);
    }

    #[tokio::test]
    async fn write_context_forwards_a_derived_entry() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sender = Arc::new(Mutex::new(Some(tx)));
        let board = Router::new().route(
            "/entries",
            axum::routing::post(
                move |headers: axum::http::HeaderMap,
                      axum::Json(value): axum::Json<serde_json::Value>| {
                    let sender = sender.clone();
                    async move {
                        assert_eq!(
                            headers[header::AUTHORIZATION],
                            format!("Bearer {}", "b".repeat(32))
                        );
                        sender.lock().unwrap().take().unwrap().send(value).unwrap();
                        StatusCode::CREATED
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, board).await.unwrap() });
        let gateway = Gateway {
            token: Arc::new("a".repeat(32)),
            board_token: Arc::new("b".repeat(32)),
            board_url: BOARD_URL.into(),
            source_rules: Arc::new(test_rules()),
            client: reqwest::Client::builder()
                .proxy(reqwest::Proxy::http(format!("http://{address}")).unwrap())
                .build()
                .unwrap(),
            rate: Arc::new(Mutex::new((Instant::now(), 0))),
            instructions: None,
        };
        let ingest = Ingest { gateway };
        assert_eq!(
            ingest
                .write_context(Parameters(Context {
                    kind: "decision".into(),
                    summary: "Review the change".into(),
                    source_url: "https://example.org/entry/a".into()
                }))
                .await
                .unwrap(),
            "context saved"
        );
        let entry = rx.await.unwrap();
        assert_eq!(entry["topic"], "decision");
        assert_eq!(
            entry["content"],
            "Review the change\nSource: https://example.org/entry/a"
        );
        server.abort();
    }
}

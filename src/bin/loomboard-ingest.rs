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
    schemars, tool, tool_router,
    transport::{
        streamable_http_server::session::never::NeverSessionManager, StreamableHttpServerConfig,
        StreamableHttpService,
    },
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

const BOARD_URL: &str = "http://localhost:8787/entries";
const MAX_REQUEST: usize = 8192;
const MAX_PER_MINUTE: u32 = 120;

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
    client: reqwest::Client,
    rate: Arc<Mutex<(Instant, u32)>>,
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

fn screen(entry: &Context) -> Result<reqwest::Url, &'static str> {
    if !matches!(entry.kind.as_str(), "summary" | "decision" | "action")
        || entry.summary.trim().is_empty()
        || entry.summary.len() > 600
        || entry.source_url.len() > 2048
    {
        return Err("invalid_entry");
    }
    let url = reqwest::Url::parse(&entry.source_url).map_err(|_| "invalid_source")?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("invalid_source");
    }
    let value = entry.summary.to_lowercase();
    if [
        "password",
        "passphrase",
        "secret",
        "api_key",
        "api key",
        "access key",
        "token",
        "bearer ",
        "private key",
        "-----begin",
        "postgres://",
        "postgresql://",
        "mysql://",
        "mongodb://",
        "mongodb+srv://",
        "redis://",
        "xoxb-",
        "xoxp-",
        "ghp_",
        "github_pat_",
        "sk-",
    ]
    .iter()
    .any(|term| value.contains(term))
    {
        return Err("credential_pattern");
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
        return Err("personal_identifier");
    }
    let mut digits = 0;
    for ch in value.chars() {
        if ch.is_ascii_digit() {
            digits += 1;
        } else if !matches!(ch, ' ' | '-' | '.' | '(' | ')' | '+') {
            digits = 0;
        }
        if digits >= 7 {
            return Err("personal_identifier");
        }
    }
    if entry
        .summary
        .chars()
        .any(|ch| matches!(ch, '\n' | '\r' | '"' | '“' | '”' | '「' | '」' | '>'))
    {
        return Err("verbatim_pattern");
    }
    if entry
        .summary
        .split(|c: char| {
            !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '=' || c == '/')
        })
        .any(|part| {
            part.len() >= 32
                && part.chars().any(|c| c.is_ascii_digit())
                && part.chars().any(|c| c.is_ascii_alphabetic())
        })
    {
        return Err("opaque_value");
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

#[tool_router(server_handler)]
impl Ingest {
    #[tool(
        description = "Append a short derived summary with its source link; never submit raw content or secrets"
    )]
    async fn write_context(
        &self,
        Parameters(entry): Parameters<Context>,
    ) -> Result<String, rmcp::ErrorData> {
        let url = screen(&entry).map_err(|reason| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            eprintln!("{now} context_write rejected={reason}");
            rmcp::ErrorData::invalid_params("entry rejected by screen", None)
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
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(5))
        .build()?;
    let gateway = Gateway {
        token: Arc::new(token),
        board_token: Arc::new(board_token),
        board_url: BOARD_URL.into(),
        client,
        rate: Arc::new(Mutex::new((Instant::now(), 0))),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:8789").await?;
    axum::serve(listener, app(gateway)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::to_bytes, http::Request};
    use tower::ServiceExt;

    #[test]
    fn screen_rejects_sensitive_patterns_and_missing_sources() {
        for value in [
            "password=example",
            "sk-example",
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
                source_url: "https://example.org/entry".into(),
            };
            assert!(screen(&entry).is_err(), "synthetic example was accepted");
        }
        let missing = Context {
            kind: "summary".into(),
            summary: "Review the change".into(),
            source_url: "".into(),
        };
        assert!(screen(&missing).is_err());
        let large = Context {
            kind: "summary".into(),
            summary: "x".repeat(601),
            source_url: "https://example.org/entry".into(),
        };
        assert!(screen(&large).is_err());
        let safe = Context {
            kind: "decision".into(),
            summary: "Review the change".into(),
            source_url: "https://example.org/entry".into(),
        };
        assert!(screen(&safe).is_ok());
    }

    #[tokio::test]
    async fn gateway_requires_token_and_only_lists_write_context() {
        let gateway = Gateway {
            token: Arc::new("a".repeat(32)),
            board_token: Arc::new("b".repeat(32)),
            board_url: BOARD_URL.into(),
            client: reqwest::Client::new(),
            rate: Arc::new(Mutex::new((Instant::now(), 0))),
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
            client: reqwest::Client::new(),
            rate: Arc::new(Mutex::new((Instant::now(), MAX_PER_MINUTE))),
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
            client: reqwest::Client::builder()
                .proxy(reqwest::Proxy::http(format!("http://{address}")).unwrap())
                .build()
                .unwrap(),
            rate: Arc::new(Mutex::new((Instant::now(), 0))),
        };
        let ingest = Ingest { gateway };
        assert_eq!(
            ingest
                .write_context(Parameters(Context {
                    kind: "decision".into(),
                    summary: "Review the change".into(),
                    source_url: "https://example.org/entry".into()
                }))
                .await
                .unwrap(),
            "context saved"
        );
        let entry = rx.await.unwrap();
        assert_eq!(entry["topic"], "decision");
        assert_eq!(
            entry["content"],
            "Review the change\nSource: https://example.org/entry"
        );
        server.abort();
    }
}

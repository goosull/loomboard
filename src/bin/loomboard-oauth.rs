//! A local OAuth resource-server adapter for the context-only gateway.
use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get},
    Json, Router,
};
use serde::Deserialize;
use std::{
    env,
    io::Read,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const LIMIT: usize = 8192;
#[derive(Clone)]
struct Config {
    client: reqwest::Client,
    introspect: String,
    client_id: String,
    client_secret: Arc<String>,
    gateway_token: Arc<String>,
    issuer: String,
    resource: String,
    subject: String,
    gateway: String,
    rate: Arc<Mutex<(Instant, u32)>>,
}
#[derive(Deserialize)]
struct Introspection {
    active: bool,
    iss: Option<String>,
    sub: Option<String>,
    aud: Option<serde_json::Value>,
    scope: Option<String>,
    exp: Option<u64>,
}
fn private_file(path: &Path) -> Result<String, &'static str> {
    let mut f = std::fs::File::open(path).map_err(|_| "cannot open secret")?;
    let m = f.metadata().map_err(|_| "cannot inspect secret")?;
    if !m.is_file() || m.len() > 4096 {
        return Err("invalid secret file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if m.permissions().mode() & 0o077 != 0 {
            return Err("secret file must be private");
        }
    }
    let mut s = String::new();
    f.read_to_string(&mut s).map_err(|_| "cannot read secret")?;
    let s = s.trim();
    if s.is_empty() || s.chars().any(char::is_control) {
        return Err("invalid secret");
    }
    Ok(s.to_owned())
}
fn valid_claims(claims: &Introspection, c: &Config, now: u64) -> bool {
    let aud = match claims.aud.as_ref() {
        Some(serde_json::Value::String(s)) => s == &c.resource,
        Some(serde_json::Value::Array(a)) => a.iter().any(|v| v.as_str() == Some(&c.resource)),
        _ => false,
    };
    claims.active
        && claims.iss.as_deref() == Some(&c.issuer)
        && claims.sub.as_deref() == Some(&c.subject)
        && aud
        && claims.exp.is_some_and(|e| e > now)
        && claims
            .scope
            .as_deref()
            .is_some_and(|s| s.split_ascii_whitespace().any(|x| x == "write_context"))
}
async fn authorize(c: &Config, token: &str) -> bool {
    if token.is_empty() || token.len() > 4096 || token.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
        return false;
    }
    let encoded: String = reqwest::Url::parse("https://localhost/")
        .unwrap()
        .query_pairs_mut()
        .append_pair("token", token)
        .append_pair("client_id", &c.client_id)
        .append_pair("client_secret", c.client_secret.as_ref())
        .finish()
        .query()
        .unwrap()
        .to_owned();
    let response = c
        .client
        .post(&c.introspect)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(encoded)
        .send()
        .await;
    let Ok(response) = response else {
        return false;
    };
    if !response.status().is_success() || response.content_length().is_some_and(|n| n > 16384) {
        return false;
    }
    let Some(body) = bounded_response(response, 16384).await else {
        return false;
    };
    if body.len() > 16384 {
        return false;
    }
    let Ok(claims) = serde_json::from_slice::<Introspection>(&body) else {
        return false;
    };
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return false;
    };
    valid_claims(&claims, c, now.as_secs())
}
async fn bounded_response(mut response: reqwest::Response, max: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len().saturating_add(chunk.len()) > max {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}
async fn metadata(State(c): State<Config>) -> impl IntoResponse {
    Json(
        serde_json::json!({"resource": c.resource, "authorization_servers": [c.issuer], "scopes_supported": ["write_context"], "bearer_methods_supported": ["header"]}),
    )
}
fn valid_origin(headers: &axum::http::HeaderMap, resource: &str) -> bool {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let Some(value) = values.next() else {
        return true;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(value) = value.to_str() else {
        return false;
    };
    let Ok(origin) = reqwest::Url::parse(value) else {
        return false;
    };
    let Ok(resource) = reqwest::Url::parse(resource) else {
        return false;
    };
    origin.scheme() == "https"
        && origin.path() == "/"
        && origin.query().is_none()
        && origin.fragment().is_none()
        && origin.username().is_empty()
        && origin.password().is_none()
        && origin.origin() == resource.origin()
        && origin.origin().ascii_serialization() == value
}
async fn proxy(State(c): State<Config>, req: Request) -> Response {
    if !valid_origin(req.headers(), &c.resource) {
        eprintln!("oauth_request status=403");
        return StatusCode::FORBIDDEN.into_response();
    }
    let allowed = match c.rate.lock() {
        Ok(mut rate) => {
            if rate.0.elapsed() >= Duration::from_secs(60) {
                *rate = (Instant::now(), 0);
            }
            if rate.1 >= 120 {
                false
            } else {
                rate.1 += 1;
                true
            }
        }
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };
    if !allowed {
        eprintln!("oauth_request status=429");
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    if let Some(t) = token {
        if authorize(&c, t).await {
            let response = forward(&c, req).await;
            eprintln!("oauth_request status={}", response.status().as_u16());
            return response;
        }
    }
    eprintln!("oauth_request status=401");
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    if let Ok(challenge) = format!(
        "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
        c.resource.trim_end_matches("/mcp")
    )
    .parse()
    {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, challenge);
    }
    response
}
async fn forward(c: &Config, req: Request) -> Response {
    if req.uri().query().is_some() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let (parts, body) = req.into_parts();
    let Ok(body) = to_bytes(body, LIMIT).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let mut out = c
        .client
        .request(parts.method, &c.gateway)
        .bearer_auth(c.gateway_token.as_ref())
        .body(body);
    for name in [
        header::ACCEPT,
        header::CONTENT_TYPE,
        header::HeaderName::from_static("mcp-protocol-version"),
    ] {
        if let Some(value) = parts.headers.get(&name) {
            out = out.header(name, value);
        }
    }
    // MCP standard routing headers (Mcp-Method, Mcp-Name, Mcp-Param-*), which the
    // gateway checks against the body for protocol versions that require them.
    for (name, value) in &parts.headers {
        let n = name.as_str();
        if n == "mcp-method" || n == "mcp-name" || n.starts_with("mcp-param-") {
            out = out.header(name, value);
        }
    }
    let Ok(r) = out.send().await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let status = r.status();
    let content_type = r.headers().get(header::CONTENT_TYPE).cloned();
    let Some(bytes) = bounded_response(r, 1024 * 1024).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let mut result = (status, bytes).into_response();
    if let Some(v) = content_type {
        result.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    result
}
fn https_url(value: String) -> Result<String, Box<dyn std::error::Error>> {
    let u = reqwest::Url::parse(&value)?;
    if u.scheme() != "https"
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
    {
        return Err("expected HTTPS URL without user info, query or fragment".into());
    }
    Ok(value)
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let c = Config {
        client: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(5))
            .build()?,
        introspect: https_url(env::var("OAUTH_INTROSPECTION_URL")?)?,
        client_id: env::var("OAUTH_CLIENT_ID")?,
        client_secret: Arc::new(private_file(Path::new(&env::var(
            "OAUTH_CLIENT_SECRET_FILE",
        )?))?),
        gateway_token: Arc::new(private_file(Path::new(&env::var("INGEST_TOKEN_FILE")?))?),
        issuer: https_url(env::var("OAUTH_ISSUER")?)?,
        resource: https_url(env::var("OAUTH_RESOURCE")?)?,
        subject: env::var("OAUTH_SUBJECT")?,
        gateway: "http://127.0.0.1:8789/mcp".into(),
        rate: Arc::new(Mutex::new((Instant::now(), 0))),
    };
    if c.client_id.is_empty()
        || c.subject.is_empty()
        || reqwest::Url::parse(&c.resource)?.path() != "/mcp"
    {
        return Err("invalid OAuth configuration".into());
    }
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get(metadata))
        .route("/mcp", any(proxy))
        .with_state(c);
    axum::serve(tokio::net::TcpListener::bind("127.0.0.1:8790").await?, app).await?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn claims_fail_closed() {
        let c = Config {
            client: reqwest::Client::new(),
            introspect: String::new(),
            client_id: String::new(),
            client_secret: Arc::new(String::new()),
            gateway_token: Arc::new(String::new()),
            issuer: "https://issuer".into(),
            resource: "https://board/mcp".into(),
            subject: "owner".into(),
            gateway: String::new(),
            rate: Arc::new(Mutex::new((Instant::now(), 0))),
        };
        let mut v = serde_json::json!({"active":true,"iss":"https://issuer","sub":"owner","aud":["https://board/mcp"],"scope":"write_context","exp":101});
        assert!(valid_claims(
            &serde_json::from_value(v.clone()).unwrap(),
            &c,
            100
        ));
        for (key, bad) in [
            ("active", serde_json::json!(false)),
            ("iss", serde_json::json!("other")),
            ("sub", serde_json::json!("other")),
            ("aud", serde_json::json!(["other"])),
            ("scope", serde_json::json!("write_context_extra")),
            ("exp", serde_json::json!(100)),
        ] {
            let old = v[key].clone();
            v[key] = bad;
            assert!(!valid_claims(
                &serde_json::from_value(v.clone()).unwrap(),
                &c,
                100
            ));
            v[key] = old;
        }
    }
    #[test]
    fn origins_are_checked_against_the_public_resource() {
        let resource = "https://board.example/mcp";
        let mut h = axum::http::HeaderMap::new();
        assert!(valid_origin(&h, resource));
        h.insert(header::ORIGIN, "https://board.example".parse().unwrap());
        assert!(valid_origin(&h, resource));
        h.insert(header::ORIGIN, "https://foreign.example".parse().unwrap());
        assert!(!valid_origin(&h, resource));
        h.insert(
            header::ORIGIN,
            "https://board.example/path".parse().unwrap(),
        );
        assert!(!valid_origin(&h, resource));
        h.insert(header::ORIGIN, "null".parse().unwrap());
        assert!(!valid_origin(&h, resource));
    }
    #[tokio::test]
    async fn adapter_denies_wrong_tokens_and_never_forwards_them() {
        use axum::{body::Body, http::Request, routing::post};
        use tower::ServiceExt;
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = seen.clone();
        let introspection = Router::new().route("/introspect", post(|| async {
            Json(serde_json::json!({"active": true, "iss":"https://issuer", "sub":"owner", "aud":"https://board/mcp", "scope":"write_context", "exp": 4102444800u64}))
        }));
        let gateway = Router::new().route(
            "/mcp",
            post(move |headers: axum::http::HeaderMap| {
                let count = count.clone();
                async move {
                    let has = |n: &str| headers.contains_key(n);
                    if headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        == Some("Bearer internal")
                        && has("mcp-method")
                        && has("mcp-name")
                        && has("mcp-param-region")
                        && !has("x-unrelated")
                    {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        StatusCode::OK
                    } else {
                        StatusCode::UNAUTHORIZED
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let upstream = introspection.merge(gateway);
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let c = Config {
            client: reqwest::Client::new(),
            introspect: format!("http://{address}/introspect"),
            client_id: "client".into(),
            client_secret: Arc::new("secret".into()),
            gateway_token: Arc::new("internal".into()),
            issuer: "https://issuer".into(),
            resource: "https://board/mcp".into(),
            subject: "owner".into(),
            gateway: format!("http://{address}/mcp"),
            rate: Arc::new(Mutex::new((Instant::now(), 0))),
        };
        let router = Router::new().route("/mcp", any(proxy)).with_state(c);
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
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 0);
        let accepted = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::AUTHORIZATION, "Bearer external")
                    .header("mcp-method", "tools/call")
                    .header("mcp-name", "write_context")
                    .header("mcp-param-region", "x")
                    .header("x-unrelated", "y")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(accepted.status(), StatusCode::OK);
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
    #[tokio::test]
    #[ignore = "requires a locally configured OAuth fixture"]
    async fn real_authorization_server_fixture() {
        let fixture: serde_json::Value = serde_json::from_slice(
            &std::fs::read(std::env::var("OAUTH_FIXTURE_JSON").unwrap()).unwrap(),
        )
        .unwrap();
        let token = fixture["token"].as_str().unwrap();
        let c = Config {
            client: reqwest::Client::new(),
            introspect: std::env::var("OAUTH_FIXTURE_INTROSPECTION").unwrap(),
            client_id: std::env::var("OAUTH_FIXTURE_RESOURCE").unwrap(),
            client_secret: Arc::new(std::env::var("OAUTH_FIXTURE_SECRET").unwrap()),
            gateway_token: Arc::new(String::new()),
            issuer: std::env::var("OAUTH_FIXTURE_ISSUER").unwrap(),
            resource: std::env::var("OAUTH_FIXTURE_RESOURCE").unwrap(),
            subject: fixture["sub"].as_str().unwrap().into(),
            gateway: String::new(),
            rate: Arc::new(Mutex::new((Instant::now(), 0))),
        };
        assert!(authorize(&c, token).await);
        assert!(!authorize(&c, "invalid-fixture-token").await);
    }
}

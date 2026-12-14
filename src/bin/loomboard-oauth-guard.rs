//! Loopback front door for the authorization server's OAuth endpoints.
use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::any,
    Json, Router,
};
use std::{
    env,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_REQUEST: usize = 16 * 1024;
const MAX_RESPONSE: usize = 1024 * 1024;

#[derive(Clone)]
struct Guard {
    client: reqwest::Client,
    resource: String,
    auth_path: String,
    token_path: String,
    upstream: String,
    rate: Arc<Mutex<(Instant, u32)>>,
}

fn valid_path(path: &str) -> bool {
    path.starts_with('/')
        && !path.ends_with('/')
        && !path.contains("//")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-_".contains(&b))
}

fn valid_resource(encoded: &str, expected: &str) -> bool {
    if encoded.len() > MAX_REQUEST || encoded.bytes().any(|b| !(0x20..0x80).contains(&b)) {
        return false;
    }
    let bytes = encoded.as_bytes();
    for (i, byte) in bytes.iter().enumerate() {
        if *byte == b'%'
            && (i + 2 >= bytes.len()
                || !bytes[i + 1].is_ascii_hexdigit()
                || !bytes[i + 2].is_ascii_hexdigit())
        {
            return false;
        }
    }
    let Ok(url) = reqwest::Url::parse(&format!("https://fixture.invalid/?{encoded}")) else {
        return false;
    };
    let mut found = 0;
    for (key, value) in url.query_pairs() {
        // Request objects can override ordinary parameters at the IdP.
        if key == "request" || key == "request_uri" {
            return false;
        }
        if key == "resource" {
            found += 1;
            if value != expected {
                return false;
            }
        }
    }
    found == 1
}

fn valid_form_content_type(value: &str) -> bool {
    let mut parts = value.split(';');
    if !parts.next().is_some_and(|s| {
        s.trim()
            .eq_ignore_ascii_case("application/x-www-form-urlencoded")
    }) {
        return false;
    }
    match (parts.next(), parts.next()) {
        (None, None) => true,
        (Some(param), None) => param.trim().eq_ignore_ascii_case("charset=utf-8"),
        _ => false,
    }
}

fn invalid_target() -> Response {
    eprintln!("oauth_guard outcome=invalid_target");
    (
        StatusCode::BAD_REQUEST,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({"error":"invalid_target"})),
    )
        .into_response()
}

fn allowed_headers(headers: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for name in [
        header::ACCEPT,
        header::CONTENT_TYPE,
        header::AUTHORIZATION,
        header::COOKIE,
        header::USER_AGENT,
    ] {
        for value in headers.get_all(&name) {
            out.append(name.clone(), value.clone());
        }
    }
    out
}

async fn guarded(State(g): State<Guard>, req: Request) -> Response {
    let allowed = match g.rate.lock() {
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
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let is_auth = req.uri().path() == g.auth_path;
    let is_token = req.uri().path() == g.token_path;
    if !(is_auth && req.method() == Method::GET || is_token && req.method() == Method::POST) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let (parts, body) = req.into_parts();
    if is_token
        && (parts.uri.query().is_some()
            || parts.headers.get_all(header::CONTENT_TYPE).iter().count() != 1
            || !parts
                .headers
                .get(header::CONTENT_TYPE)
                .and_then(|h| h.to_str().ok())
                .is_some_and(valid_form_content_type))
    {
        return invalid_target();
    }
    let Ok(body) = to_bytes(body, MAX_REQUEST).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if is_auth && !body.is_empty() {
        return invalid_target();
    }
    let params = if is_auth {
        parts.uri.query().unwrap_or("")
    } else {
        match std::str::from_utf8(&body) {
            Ok(s) => s,
            Err(_) => return invalid_target(),
        }
    };
    if !valid_resource(params, &g.resource) {
        return invalid_target();
    }
    let mut url = format!("{}{}", g.upstream, parts.uri.path());
    if let Some(query) = parts.uri.query() {
        url.push('?');
        url.push_str(query);
    }
    let response = g
        .client
        .request(parts.method, url)
        .headers(allowed_headers(&parts.headers))
        .body(body)
        .send()
        .await;
    let Ok(mut response) = response else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let status = response.status();
    eprintln!("oauth_guard upstream_status={}", status.as_u16());
    let mut headers = HeaderMap::new();
    for name in [
        header::CONTENT_TYPE,
        header::CACHE_CONTROL,
        header::LOCATION,
        header::SET_COOKIE,
        header::WWW_AUTHENTICATE,
        header::PRAGMA,
        header::HeaderName::from_static("content-security-policy"),
        header::HeaderName::from_static("x-frame-options"),
        header::HeaderName::from_static("x-content-type-options"),
        header::HeaderName::from_static("referrer-policy"),
        header::HeaderName::from_static("strict-transport-security"),
    ] {
        for value in response.headers().get_all(&name) {
            headers.append(name.clone(), value.clone());
        }
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len().saturating_add(chunk.len()) <= MAX_RESPONSE => {
                bytes.extend_from_slice(&chunk)
            }
            Ok(None) => break,
            _ => return StatusCode::BAD_GATEWAY.into_response(),
        }
    }
    let mut out = (status, bytes).into_response();
    *out.headers_mut() = headers;
    out
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let resource = env::var("OAUTH_RESOURCE")?;
    let parsed = reqwest::Url::parse(&resource)?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("invalid resource URL".into());
    }
    let auth_path = env::var("OAUTH_AUTH_PATH")?;
    let token_path = env::var("OAUTH_TOKEN_PATH")?;
    if !valid_path(&auth_path) || !valid_path(&token_path) || auth_path == token_path {
        return Err("invalid endpoint paths".into());
    }
    // Fixed loopback upstream: never proxy bearer credentials to a configurable remote URL.
    let port: u16 = env::var("OAUTH_IDP_LOOPBACK_PORT")?.parse()?;
    if port == 0 || port == 8791 {
        return Err("invalid upstream port".into());
    }
    let g = Guard {
        client: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(5))
            .build()?,
        resource,
        auth_path: auth_path.clone(),
        token_path: token_path.clone(),
        upstream: format!("http://127.0.0.1:{port}"),
        rate: Arc::new(Mutex::new((Instant::now(), 0))),
    };
    let app = Router::new()
        .route(&auth_path, any(guarded))
        .route(&token_path, any(guarded))
        .with_state(g);
    axum::serve(tokio::net::TcpListener::bind("127.0.0.1:8791").await?, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exactly_one_resource_is_required() {
        let expected = "https://board.example/mcp";
        for input in [
            "",
            "scope=write_context",
            "resource=https%3A%2F%2Fother.example%2Fmcp",
            "resource=https%3A%2F%2Fboard.example%2Fmcp&resource=https%3A%2F%2Fboard.example%2Fmcp",
            "resource=https%3A%2F%2Fboard.example%2Fmcp&request=x",
            "resource=%ZZ",
        ] {
            assert!(!valid_resource(input, expected), "{input}");
        }
        assert!(valid_resource(
            "scope=x&resource=https%3A%2F%2Fboard.example%2Fmcp",
            expected
        ));
    }
    #[test]
    fn form_content_types_are_strict() {
        assert!(valid_form_content_type("application/x-www-form-urlencoded"));
        assert!(valid_form_content_type(
            "application/x-www-form-urlencoded; charset=UTF-8"
        ));
        assert!(!valid_form_content_type("application/json"));
        assert!(!valid_form_content_type(
            "application/x-www-form-urlencoded; charset=latin1"
        ));
    }
    #[test]
    fn endpoint_paths_are_literal() {
        assert!(valid_path("/realms/example/protocol/openid-connect/auth"));
        for p in [
            "/",
            "relative",
            "/a//b",
            "/a/../b",
            "/a/{anything}",
            "/a%2fb",
        ] {
            assert!(!valid_path(p));
        }
    }
    #[tokio::test]
    async fn auth_and_token_guard_before_upstream() {
        use axum::body::Body;
        use tower::ServiceExt;
        let reached = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = reached.clone();
        let upstream = Router::new()
            .route(
                "/auth",
                any(move || {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .route("/token", any(|| async { StatusCode::NO_CONTENT }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let guard = Guard {
            client: reqwest::Client::new(),
            resource: "https://board.example/mcp".into(),
            auth_path: "/auth".into(),
            token_path: "/token".into(),
            upstream: format!("http://{address}"),
            rate: Arc::new(Mutex::new((Instant::now(), 0))),
        };
        let app = Router::new()
            .route("/auth", any(guarded))
            .route("/token", any(guarded))
            .with_state(guard);
        for q in ["", "resource=https%3A%2F%2Fforeign.example%2Fmcp", "resource=https%3A%2F%2Fboard.example%2Fmcp&%72esource=https%3A%2F%2Fboard.example%2Fmcp"] {
            let r=app.clone().oneshot(Request::builder().uri(format!("/auth?{q}")).body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST);
            let r=app.clone().oneshot(Request::builder().method("POST").uri("/token").header(header::CONTENT_TYPE, "application/x-www-form-urlencoded").body(Body::from(q.to_owned())).unwrap()).await.unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        }
        assert_eq!(reached.load(std::sync::atomic::Ordering::SeqCst), 0);
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/auth?resource=https%3A%2F%2Fboard.example%2Fmcp")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        let r = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/token")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(
                        "grant_type=refresh_token&resource=https%3A%2F%2Fboard.example%2Fmcp",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }
}

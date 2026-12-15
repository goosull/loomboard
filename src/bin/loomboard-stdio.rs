use rmcp::{
    model::{
        CallToolRequestParams, CallToolResponse, ListToolsResult, PaginatedRequestParams,
        ServerCapabilities, ServerConfig,
    },
    service::{Peer, RequestContext, RoleClient, RoleServer, ServiceError},
    transport::{
        common::client_side_sse::NeverRetry, stdio,
        streamable_http_client::StreamableHttpClientTransportConfig, StreamableHttpClientTransport,
    },
    ErrorData, ServerHandler, ServiceExt,
};
use std::{
    env,
    ffi::OsString,
    io::Read,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

fn token_from_file(path: &Path) -> Result<String, &'static str> {
    let mut file = std::fs::File::open(path).map_err(|_| "cannot read token file")?;
    let metadata = file.metadata().map_err(|_| "cannot inspect token file")?;
    if !metadata.is_file() {
        return Err("token file must be a regular file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err("token file must not be accessible to group or others");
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

fn board_url(value: &str) -> Result<reqwest::Url, &'static str> {
    let url = reqwest::Url::parse(value).map_err(|_| "invalid board URL")?;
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
        return Err("board URL must use HTTPS or loopback HTTP");
    }
    Ok(url)
}

fn resolve_config(
    bot: Option<&str>,
    url: Option<OsString>,
    token_file: Option<OsString>,
    home: Option<OsString>,
) -> Result<(String, PathBuf), &'static str> {
    let url = url
        .map(|url| url.into_string().map_err(|_| "invalid board URL"))
        .transpose()?;
    let Some(bot) = bot else {
        return Ok((
            url.ok_or("missing board URL")?,
            token_file.ok_or("missing token file")?.into(),
        ));
    };
    if bot.is_empty()
        || !bot
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err("invalid bot id");
    }
    let token_file = match token_file {
        Some(path) => path.into(),
        None => Path::new(&home.ok_or("missing HOME")?)
            .join(".local/share/loomboard")
            .join(format!("{bot}.token")),
    };
    Ok((
        url.unwrap_or_else(|| "http://127.0.0.1:8788/mcp".into()),
        token_file,
    ))
}

fn upstream_error(error: ServiceError, write: bool) -> ErrorData {
    if error.is_authorization_required() {
        return ErrorData::invalid_request("board authorization rejected", None);
    }
    match error {
        ServiceError::McpError(error) => error,
        ServiceError::TransportSend(_)
        | ServiceError::TransportClosed
        | ServiceError::Timeout { .. }
            if write =>
        {
            ErrorData::internal_error("board transport failed; write outcome may be unknown", None)
        }
        _ => ErrorData::internal_error("board request failed", None),
    }
}

#[derive(Clone)]
struct Bridge {
    upstream: Peer<RoleClient>,
}

impl ServerHandler for Bridge {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.upstream
            .list_tools(request)
            .await
            .map_err(|error| upstream_error(error, false))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let write = matches!(
            request.name.as_ref(),
            "write_card"
                | "write_context"
                | "record_decision"
                | "supersede_decision"
                | "claim_card"
                | "release_card"
                | "create_handoff"
                | "ack_handoff"
                | "cancel_handoff"
        );
        self.upstream
            .call_tool(request)
            .await
            .map(CallToolResponse::Complete)
            .map_err(|error| upstream_error(error, write))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let bot = match args.next().as_deref() {
        Some("--bot") => Some(args.next().ok_or("missing bot id")?),
        _ => None,
    };
    let (url, token_path) = resolve_config(
        bot.as_deref(),
        env::var_os("LOOMBOARD_MCP_URL"),
        env::var_os("LOOMBOARD_TOKEN_FILE"),
        env::var_os("HOME"),
    )?;
    let url = board_url(&url)?;
    let token = token_from_file(&token_path)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| "cannot initialize HTTP client")?;
    let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str()).auth_header(token);
    config.allow_stateless = true;
    config.reinit_on_expired_session = false;
    config.retry_config = Arc::new(NeverRetry::default());
    let transport = StreamableHttpClientTransport::with_client(client, config);
    let upstream = ().serve(transport).await.map_err(|_| "cannot connect to board")?;
    let bridge = Bridge {
        upstream: upstream.peer().clone(),
    };
    bridge
        .serve(stdio())
        .await
        .map_err(|_| "cannot start bridge")?
        .waiting()
        .await
        .map_err(|_| "bridge stopped")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::response::IntoResponse;
    use rmcp::{
        tool, tool_router,
        transport::{
            streamable_http_server::session::never::NeverSessionManager,
            StreamableHttpServerConfig, StreamableHttpService,
        },
    };
    use std::sync::Arc;

    #[derive(Clone)]
    struct Board;

    #[tool_router(server_handler)]
    impl Board {
        #[tool(description = "Return a sample value")]
        fn read_sample(&self) -> String {
            "sample".into()
        }

        #[tool(description = "Reject a claim")]
        fn claim_card(&self) -> Result<String, ErrorData> {
            Err(ErrorData::invalid_request("card unavailable", None))
        }
    }

    #[test]
    fn board_urls_require_tls_except_on_loopback() {
        assert!(board_url("https://board.example/mcp").is_ok());
        assert!(board_url("http://127.0.0.1:8787/mcp").is_ok());
        assert!(board_url("http://board.example/mcp").is_err());
        assert_eq!(
            upstream_error(ServiceError::TransportClosed, true).message,
            "board transport failed; write outcome may be unknown"
        );
        assert_eq!(
            upstream_error(ServiceError::TransportClosed, false).message,
            "board request failed"
        );
        assert_eq!(
            upstream_error(ServiceError::UnexpectedResponse, true).message,
            "board request failed"
        );
    }

    #[test]
    fn bot_flag_defaults_only_unset_settings() {
        let home = Some("/home/u".into());
        assert_eq!(
            resolve_config(Some("codex-1"), None, None, home.clone()).unwrap(),
            (
                "http://127.0.0.1:8788/mcp".to_string(),
                PathBuf::from("/home/u/.local/share/loomboard/codex-1.token")
            )
        );
        assert_eq!(
            resolve_config(
                Some("codex-1"),
                Some("https://board.example/mcp".into()),
                Some("/t".into()),
                home.clone()
            )
            .unwrap(),
            ("https://board.example/mcp".to_string(), PathBuf::from("/t"))
        );
        assert!(resolve_config(Some("../x"), None, None, home.clone()).is_err());
        assert!(resolve_config(Some(""), None, None, home.clone()).is_err());
        assert!(resolve_config(None, None, None, home.clone()).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let bad = OsString::from_vec(vec![0xff]);
            assert_eq!(
                resolve_config(Some("codex-1"), Some(bad.clone()), None, home.clone()),
                Err("invalid board URL")
            );
            assert_eq!(
                resolve_config(Some("codex-1"), None, Some(bad.clone()), home)
                    .unwrap()
                    .1,
                PathBuf::from(bad)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn token_file_requires_private_regular_file() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let path =
            std::env::temp_dir().join(format!("loomboard-token-test-{}", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(&mut file, "a".repeat(32).as_bytes()).unwrap();
        assert_eq!(token_from_file(&path).unwrap(), "a".repeat(32));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(token_from_file(&path).is_err());
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn bridge_forwards_discovery_and_tool_calls() {
        let mut config = StreamableHttpServerConfig::default().enforce_origin_validation();
        config.legacy_session_mode = false;
        config.json_response = true;
        let service = StreamableHttpService::new(
            || Ok(Board),
            Arc::new(NeverSessionManager::default()),
            config,
        );
        let app =
            axum::Router::new()
                .nest_service("/mcp", service)
                .layer(axum::middleware::from_fn(
                    |request: axum::extract::Request, next: axum::middleware::Next| async move {
                        if request
                            .headers()
                            .get("authorization")
                            .and_then(|h| h.to_str().ok())
                            != Some("Bearer aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                        {
                            return axum::http::StatusCode::UNAUTHORIZED.into_response();
                        }
                        next.run(request).await
                    },
                ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config =
            StreamableHttpClientTransportConfig::with_uri(format!("http://{addr}/mcp"))
                .auth_header("a".repeat(32));
        config.allow_stateless = true;
        let upstream = ()
            .serve(StreamableHttpClientTransport::with_client(
                reqwest::Client::new(),
                config,
            ))
            .await
            .unwrap();
        let bridge = Bridge {
            upstream: upstream.peer().clone(),
        };
        let (client_io, server_io) = tokio::io::duplex(65536);
        let bridge_task = tokio::spawn(async move {
            bridge
                .serve(server_io)
                .await
                .unwrap()
                .waiting()
                .await
                .unwrap();
        });
        let client = ().serve(client_io).await.unwrap();
        assert!(client
            .list_tools(None)
            .await
            .unwrap()
            .tools
            .iter()
            .any(|tool| tool.name == "read_sample"));
        let result = client
            .call_tool(CallToolRequestParams::new("read_sample"))
            .await
            .unwrap();
        assert!(format!("{result:?}").contains("sample"));
        let error = client
            .call_tool(CallToolRequestParams::new("claim_card"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ServiceError::McpError(error) if error.message == "card unavailable")
        );
        client.cancel().await.unwrap();
        bridge_task.await.unwrap();
        server.abort();
    }
}

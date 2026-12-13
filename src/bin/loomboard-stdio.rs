use rmcp::{
    model::{
        CallToolRequestParams, CallToolResponse, ListToolsResult, PaginatedRequestParams,
        ServerCapabilities, ServerConfig,
    },
    service::{Peer, RequestContext, RoleClient, RoleServer},
    transport::{
        stdio, streamable_http_client::StreamableHttpClientTransportConfig,
        StreamableHttpClientTransport,
    },
    ErrorData, ServerHandler, ServiceExt,
};
use std::env;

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
            .map_err(|_| ErrorData::internal_error("board request failed", None))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.upstream
            .call_tool(request)
            .await
            .map(CallToolResponse::Complete)
            .map_err(|_| {
                ErrorData::internal_error("board request failed; outcome may be unknown", None)
            })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = env::var("LOOMBOARD_MCP_URL").map_err(|_| "missing board URL")?;
    let token_path = env::var("LOOMBOARD_TOKEN_FILE").map_err(|_| "missing token file")?;
    let token = std::fs::read_to_string(token_path).map_err(|_| "cannot read token file")?;
    let token = token.trim();
    if token.len() < 32
        || !token
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        return Err("invalid token format".into());
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| "cannot initialize HTTP client")?;
    let mut config = StreamableHttpClientTransportConfig::with_uri(url).auth_header(token);
    config.allow_stateless = true;
    config.reinit_on_expired_session = false;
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
        client.cancel().await.unwrap();
        bridge_task.await.unwrap();
        server.abort();
    }
}

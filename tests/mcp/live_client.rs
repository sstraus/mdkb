//! A live rmcp client connected to an `McpServer` over an in-memory transport.
//!
//! rmcp's default client handler answers `roots/list` with an empty list, as
//! Grok 1.0.92 does on the wire (captured 2026-11-29).

use mdkb::mcp::server::McpServer;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ContentBlock};

pub type Client<C> = rmcp::service::RunningService<rmcp::RoleClient, C>;

/// Serve `server` to `client` over an in-memory transport.
pub async fn connect<C>(server: McpServer, client: C) -> (Client<C>, tokio::task::JoinHandle<()>)
where
    C: rmcp::ClientHandler,
{
    let (server_io, client_io) = tokio::io::duplex(1 << 16);
    let server = tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("server handshake");
        let _ = running.waiting().await;
    });
    let client = client.serve(client_io).await.expect("client handshake");
    (client, server)
}

/// Call `tool` with JSON `arguments`: the text, or the error message.
pub async fn call<C: rmcp::ClientHandler>(
    client: &Client<C>,
    tool: &'static str,
    arguments: serde_json::Value,
) -> Result<String, String> {
    let params = CallToolRequestParams::new(tool)
        .with_arguments(arguments.as_object().cloned().unwrap_or_default());
    let result = client.call_tool(params).await.map_err(|e| e.to_string())?;
    let text: String = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    if result.is_error == Some(true) {
        return Err(text);
    }
    Ok(text)
}

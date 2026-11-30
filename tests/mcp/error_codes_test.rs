//! Input refusals use invalid-params; store failures stay internal (story 100-6cf8).

use std::sync::Arc;

use mdkb::daemon::registry::RepoRegistry;
use mdkb::mcp::server::McpServer;
use rmcp::model::{CallToolRequestParams, ErrorCode};

use super::live_client::{Client, connect};

/// The JSON-RPC error code `tool` fails with.
async fn error_code<C: rmcp::ClientHandler>(
    client: &Client<C>,
    tool: &'static str,
    arguments: serde_json::Value,
) -> (ErrorCode, String) {
    let params = CallToolRequestParams::new(tool)
        .with_arguments(arguments.as_object().cloned().unwrap_or_default());
    match client.call_tool(params).await {
        Err(rmcp::ServiceError::McpError(error)) => (error.code, error.message.to_string()),
        other => panic!("{tool} must fail with a JSON-RPC error, got {other:?}"),
    }
}

fn registry(tmp: &tempfile::TempDir) -> Arc<RepoRegistry> {
    Arc::new(RepoRegistry::new(mdkb::DaemonConfig {
        whitelist_dirs: vec![std::env::temp_dir().to_string_lossy().to_string()],
        state_dir: Some(tmp.path().join("state")),
        ..mdkb::DaemonConfig::default()
    }))
}

#[tokio::test]
async fn mcp_multi_root_refusal_is_invalid_params() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = registry(&tmp);
    for name in ["a", "b"] {
        let root = tmp.path().join(name);
        std::fs::create_dir_all(root.join(".mdkb")).unwrap();
        registry.get_or_open(&root).unwrap();
    }
    let (client, handle) = connect(McpServer::global(registry), ()).await;

    let (code, message) = error_code(&client, "get", serde_json::json!({ "id": "x" })).await;
    handle.abort();

    assert!(message.contains("repos are in scope"), "{message}");
    assert_eq!(
        code,
        ErrorCode::INVALID_PARAMS,
        "a missing root choice is the caller's input"
    );
}

/// Unix only: the store is made unreadable through permissions.
#[cfg(unix)]
#[tokio::test]
async fn mcp_store_open_failure_stays_internal_error() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let broken = tmp.path().join("broken");
    // A real store; then its index cannot be read and its directory cannot be
    // written, so recovery cannot quarantine it either.
    drop(mdkb::core::Context::init(&broken).unwrap());
    let mdkb_dir = broken.join(".mdkb");
    let index = mdkb_dir.join("index.sqlite");
    std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::set_permissions(&mdkb_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let (client, handle) = connect(McpServer::global(registry(&tmp)), ()).await;

    let (code, message) = error_code(
        &client,
        "get",
        serde_json::json!({ "id": "x", "root": broken.display().to_string() }),
    )
    .await;
    handle.abort();
    std::fs::set_permissions(&mdkb_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&index, std::fs::Permissions::from_mode(0o600)).unwrap();

    assert_eq!(
        code,
        ErrorCode::INTERNAL_ERROR,
        "a store that cannot be opened is not the caller's input: {message}"
    );
}

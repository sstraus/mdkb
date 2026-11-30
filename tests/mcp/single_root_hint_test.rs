//! A single-repo refusal names only arguments the same tool accepts (story 101-645e).

use std::sync::Arc;

use mdkb::daemon::registry::RepoRegistry;
use mdkb::mcp::server::McpServer;

use super::live_client::{call, connect};

#[tokio::test]
async fn single_root_refusal_names_no_wildcard() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = Arc::new(RepoRegistry::new(mdkb::DaemonConfig {
        whitelist_dirs: vec![std::env::temp_dir().to_string_lossy().to_string()],
        state_dir: Some(tmp.path().join("state")),
        max_active_repos: 10,
        ..mdkb::DaemonConfig::default()
    }));
    // More stores than the refusal lists, so it has to say how to see the rest.
    for i in 0..7 {
        let root = tmp.path().join(format!("repo{i}"));
        std::fs::create_dir_all(root.join(".mdkb")).unwrap();
        registry.get_or_open(&root).unwrap();
    }
    let (client, handle) = connect(McpServer::global(registry), ()).await;

    let message = call(&client, "get", serde_json::json!({ "id": "x" }))
        .await
        .expect_err("no root and seven stores");
    handle.abort();

    assert!(message.contains("7 repos are in scope"), "{message}");
    assert!(
        !message.contains('*'),
        "get refuses root=\"*\"; do not suggest it: {message}"
    );
    assert!(
        message.contains("repos tool"),
        "must say where the full list is: {message}"
    );
}

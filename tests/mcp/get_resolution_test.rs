//! MCP `get` resolves document references the way CLI `get` does (story 098-3807).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mdkb::daemon::registry::RepoRegistry;
use mdkb::mcp::server::McpServer;

use super::live_client::{call, connect};

/// Front matter and CRLF line ends, as many real documents have.
const BODY: &str = "---\r\nstatus: draft\r\n---\r\n\r\n# Protocol filter\r\n\r\nThe filter rewrites provider requests.\r\n\r\nSecond paragraph with the details.\r\n";

struct Fixture {
    _tmp: tempfile::TempDir,
    /// Holds `docs/integrations/protocol-filter.md` in collection `docs`.
    store: PathBuf,
    registry: Arc<RepoRegistry>,
}

/// Two stores open, so a `root`-less single-repo call has no default.
fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let other = tmp.path().join("other");
    seed(&store);
    std::fs::create_dir_all(other.join(".mdkb")).unwrap();
    let registry = Arc::new(RepoRegistry::new(mdkb::DaemonConfig {
        whitelist_dirs: vec![std::env::temp_dir().to_string_lossy().to_string()],
        state_dir: Some(tmp.path().join("state")),
        ..mdkb::DaemonConfig::default()
    }));
    registry.get_or_open(&store).unwrap();
    registry.get_or_open(&other).unwrap();
    Fixture {
        store: mdkb::domain::canonicalize_plain(&store).unwrap(),
        _tmp: tmp,
        registry,
    }
}

/// Index the document the way `update` stores it: collection `docs` at
/// `docs/`, path relative to the collection.
fn seed(root: &Path) {
    let file = root.join("docs/integrations/protocol-filter.md");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, BODY).unwrap();
    let ctx = mdkb::core::Context::init(root).unwrap();
    let now = chrono::Utc::now().timestamp();
    mdkb::store::collections::add_collection(
        &ctx.conn,
        &mdkb::domain::Collection {
            name: "docs".to_string(),
            path: "docs".to_string(),
            pattern: "**/*.md".to_string(),
            source: "manual".to_string(),
            created_at: now,
            updated_at: now,
        },
    )
    .unwrap();
    let doc = mdkb::domain::Document {
        id: 0,
        collection: "docs".to_string(),
        relative_path: "integrations/protocol-filter.md".to_string(),
        hash: mdkb::store::documents::compute_hash(BODY),
        title: Some("Protocol filter".to_string()),
        metadata: None,
        file_modified_at: now,
        indexed_at: now,
        status: Some("current".to_string()),
    };
    mdkb::store::documents::index_document(&ctx.conn, &doc, BODY).unwrap();
}

#[tokio::test]
async fn mcp_get_resolves_repo_relative_document_path() {
    let f = fixture();
    let (client, handle) = connect(McpServer::global(Arc::clone(&f.registry)), ()).await;

    let got = call(
        &client,
        "get",
        serde_json::json!({
            "id": "docs/integrations/protocol-filter.md",
            "root": f.store.display().to_string(),
        }),
    )
    .await;
    handle.abort();

    let text = got.expect("the repo-relative path resolves, as it does in the CLI");
    assert!(text.contains("rewrites provider requests"), "{text}");
}

#[tokio::test]
async fn mcp_get_absolute_path_selects_its_store_without_root() {
    let f = fixture();
    let (client, handle) = connect(McpServer::global(Arc::clone(&f.registry)), ()).await;
    let absolute = f.store.join("docs/integrations/protocol-filter.md");

    let got = call(
        &client,
        "get",
        serde_json::json!({ "id": absolute.display().to_string() }),
    )
    .await;
    handle.abort();

    let text = got.expect("the absolute path names its store; no root is needed");
    assert!(text.contains("rewrites provider requests"), "{text}");
}

// --- Not found names the case and the next call (story 099-76f3) ---

#[tokio::test]
async fn mcp_get_source_file_points_to_source_search() {
    let f = fixture();
    std::fs::create_dir_all(f.store.join("src")).unwrap();
    std::fs::write(f.store.join("src/oauth.rs"), "fn login() {}\n").unwrap();
    let (client, handle) = connect(McpServer::global(Arc::clone(&f.registry)), ()).await;

    let got = call(
        &client,
        "get",
        serde_json::json!({ "id": "src/oauth.rs", "root": f.store.display().to_string() }),
    )
    .await;
    handle.abort();

    let message = got.expect_err("a source file is not a document");
    assert!(
        message.contains(r#"scope="source""#) && message.contains(r#"path="src/oauth.rs""#),
        "must name the call that reads this file: {message}"
    );
}

#[tokio::test]
async fn mcp_get_missing_id_lists_forms_tried() {
    let f = fixture();
    let (client, handle) = connect(McpServer::global(Arc::clone(&f.registry)), ()).await;

    let got = call(
        &client,
        "get",
        serde_json::json!({ "id": "docs/nowhere.md", "root": f.store.display().to_string() }),
    )
    .await;
    handle.abort();

    let message = got.expect_err("no such document");
    assert!(
        message.contains("nowhere.md") && message.contains("Tried"),
        "must list the forms tried: {message}"
    );
    assert!(
        message.contains("will not succeed"),
        "must say a retry cannot work: {message}"
    );
}

// --- format means the same on documents and memory (story 102-fab0) ---

#[tokio::test]
async fn mcp_get_document_summary_returns_first_paragraph() {
    let f = fixture();
    let (client, handle) = connect(McpServer::global(Arc::clone(&f.registry)), ()).await;

    let got = call(
        &client,
        "get",
        serde_json::json!({
            "id": "docs/integrations/protocol-filter.md",
            "root": f.store.display().to_string(),
            "format": "summary",
        }),
    )
    .await;
    handle.abort();

    let text = got.expect("summary of a document");
    assert!(text.contains("rewrites provider requests"), "{text}");
    assert!(
        !text.contains("Second paragraph"),
        "summary is the first paragraph only: {text}"
    );
    assert!(
        !text.contains("status: draft"),
        "front matter is not the first paragraph: {text}"
    );
    assert!(
        text.starts_with("# Protocol filter"),
        "summary starts with the title: {text}"
    );
}

#[tokio::test]
async fn mcp_get_unknown_format_is_rejected() {
    let f = fixture();
    let (client, handle) = connect(McpServer::global(Arc::clone(&f.registry)), ()).await;

    let got = call(
        &client,
        "get",
        serde_json::json!({
            "id": "docs/integrations/protocol-filter.md",
            "root": f.store.display().to_string(),
            "format": "brief",
        }),
    )
    .await;
    handle.abort();

    let message = got.expect_err("an unknown format is not silently ignored");
    assert!(
        message.contains("summary"),
        "must list the accepted formats: {message}"
    );
}

// --- format on batch and glob ids (story 104-328b) ---

#[tokio::test]
async fn mcp_get_batch_summary_shapes_each_document() {
    let f = fixture();
    let (client, handle) = connect(McpServer::global(Arc::clone(&f.registry)), ()).await;

    let got = call(
        &client,
        "get",
        serde_json::json!({
            "id": "docs/integrations/protocol-filter.md,docs/nowhere.md",
            "root": f.store.display().to_string(),
            "format": "summary",
        }),
    )
    .await;
    handle.abort();

    let text = got.expect("one id of the batch resolves");
    assert!(text.contains("rewrites provider requests"), "{text}");
    assert!(
        !text.contains("Second paragraph"),
        "summary applies to each batch document: {text}"
    );
}

#[tokio::test]
async fn mcp_get_history_on_a_glob_is_refused() {
    let f = fixture();
    let (client, handle) = connect(McpServer::global(Arc::clone(&f.registry)), ()).await;

    let got = call(
        &client,
        "get",
        serde_json::json!({
            "id": "integrations/*.md",
            "root": f.store.display().to_string(),
            "format": "history",
        }),
    )
    .await;
    handle.abort();

    let message = got.expect_err("history on a glob is not silently ignored");
    assert!(message.contains("single id"), "{message}");
}

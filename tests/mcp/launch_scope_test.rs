//! The scope of a client that declares no roots (story 103-87e5).
//!
//! Grok 1.0.92 sends no `roots` capability and answers `roots/list` with an
//! empty list (captured 2026-11-29). rmcp's default client handler does the
//! same, so these tests use it as the client over an in-memory transport.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::live_client::{Client, call, connect};
use mdkb::daemon::registry::RepoRegistry;
use mdkb::mcp::server::{LAUNCH_DIR_META, McpServer};
use rmcp::model::{ClientInfo, RequestMetaObject};

struct Fixture {
    _tmp: tempfile::TempDir,
    /// The store the client was launched in.
    launched: PathBuf,
    /// A store another session opened in the same daemon.
    other: PathBuf,
    registry: Arc<RepoRegistry>,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let launched = tmp.path().join("launched");
    let other = tmp.path().join("other");
    for dir in [&launched, &other] {
        std::fs::create_dir_all(dir.join(".mdkb")).unwrap();
    }
    let registry = Arc::new(RepoRegistry::new(mdkb::DaemonConfig {
        whitelist_dirs: vec![std::env::temp_dir().to_string_lossy().to_string()],
        state_dir: Some(tmp.path().join("state")),
        ..mdkb::DaemonConfig::default()
    }));
    registry.get_or_open(&launched).unwrap();
    registry.get_or_open(&other).unwrap();
    Fixture {
        launched: mdkb::domain::canonicalize_plain(&launched).unwrap(),
        other: mdkb::domain::canonicalize_plain(&other).unwrap(),
        _tmp: tmp,
        registry,
    }
}

/// Write memory entry `id` with no `root`. The store that receives the file
/// is the store the call meant; `status` names no root, so it cannot show that.
async fn rootless_write<C: rmcp::ClientHandler>(
    client: &Client<C>,
    id: &str,
) -> Result<(), String> {
    let arguments = serde_json::json!({
        "id": id,
        "title": "launch scope probe",
        "content": "Probe entry for the launch-directory scope.",
        "entry_type": "topic",
        "tags": [],
    });
    call(client, "memory_write", arguments).await.map(|_| ())
}

fn has_entry(root: &Path, id: &str) -> bool {
    root.join(".mdkb/memory/entries")
        .join(format!("{id}.md"))
        .is_file()
}

#[tokio::test]
async fn rootless_client_scope_is_launch_directory() {
    let f = fixture();
    let server = McpServer::global(Arc::clone(&f.registry)).with_launch_dir(f.launched.clone());

    let (client, handle) = connect(server, ()).await;
    let written = rootless_write(&client, "launch-probe").await;
    handle.abort();

    written.expect("a rootless write is served");
    assert!(
        has_entry(&f.launched, "launch-probe"),
        "the entry belongs in the launch store"
    );
    assert!(
        !has_entry(&f.other, "launch-probe"),
        "another session's store is not in scope"
    );
}

#[tokio::test]
async fn daemon_connection_scope_is_proxy_launch_directory() {
    let f = fixture();
    // The daemon's per-connection server knows no launch directory; the proxy
    // carries it in `initialize` `_meta`.
    let server = McpServer::global(Arc::clone(&f.registry));
    let mut client = ClientInfo::default();
    let mut meta = RequestMetaObject::default();
    meta.0.0.insert(
        LAUNCH_DIR_META.to_string(),
        serde_json::Value::String(f.launched.display().to_string()),
    );
    client.meta = Some(meta);

    let (client, handle) = connect(server, client).await;
    let written = rootless_write(&client, "proxy-probe").await;
    handle.abort();

    written.expect("a rootless write is served");
    assert!(
        has_entry(&f.launched, "proxy-probe"),
        "the entry belongs in the launch store"
    );
    assert!(
        !has_entry(&f.other, "proxy-probe"),
        "another session's store is not in scope"
    );
}

/// A client that declares a workspace: its roots win over the launch directory.
struct DeclaresRoot(PathBuf);

#[allow(deprecated)] // roots are deprecated by SEP-2577; Grok and mdkb still use them
impl rmcp::ClientHandler for DeclaresRoot {
    async fn list_roots(
        &self,
        _context: rmcp::service::RequestContext<rmcp::RoleClient>,
    ) -> Result<rmcp::model::ListRootsResult, rmcp::ErrorData> {
        let uri = format!("file://{}", self.0.display());
        Ok(rmcp::model::ListRootsResult::new(vec![
            rmcp::model::Root::new(uri),
        ]))
    }
}

#[tokio::test]
async fn declared_roots_replace_launch_directory() {
    let f = fixture();
    let server = McpServer::global(Arc::clone(&f.registry)).with_launch_dir(f.launched.clone());

    let (client, handle) = connect(server, DeclaresRoot(f.other.clone())).await;

    // The `roots/list` reply lands in a detached task after `initialized`;
    // write on the same connection until the declared root has taken over.
    let mut moved = false;
    for attempt in 0..100 {
        let id = format!("declared-probe-{attempt}");
        rootless_write(&client, &id)
            .await
            .expect("a rootless write is served");
        if has_entry(&f.other, &id) {
            moved = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    handle.abort();

    assert!(
        moved,
        "the declared root must replace the launch directory as the scope"
    );
}

/// Launched in a subdirectory of a store, as `~/repo/crates/foo` under `~/repo`.
#[tokio::test]
async fn launch_in_a_subdirectory_scopes_to_the_enclosing_store() {
    let f = fixture();
    let sub = f.launched.join("crates/foo");
    std::fs::create_dir_all(&sub).unwrap();
    let server = McpServer::global(Arc::clone(&f.registry)).with_launch_dir(sub);

    let (client, handle) = connect(server, ()).await;
    let written = rootless_write(&client, "sub-probe").await;
    handle.abort();

    written.expect("a rootless write from a subdirectory is served");
    assert!(
        has_entry(&f.launched, "sub-probe"),
        "the enclosing store is the scope"
    );
    assert!(
        !has_entry(&f.other, "sub-probe"),
        "another session's store is not in scope"
    );
}

/// Story 105-d3d4: rmcp runs `on_initialized` as its own task, so it is not
/// ordered before the first `tools/call`. Repeat the handshake to catch the
/// window on a multi-thread runtime.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn first_call_after_handshake_uses_launch_scope() {
    let f = fixture();
    for attempt in 0..100 {
        let server = McpServer::global(Arc::clone(&f.registry)).with_launch_dir(f.launched.clone());
        let (client, handle) = connect(server, ()).await;
        let got = call(&client, "status", serde_json::json!({})).await;
        handle.abort();
        if let Err(message) = got {
            panic!("connection {attempt}: the first call saw no scope: {message}");
        }
    }
}

//! Registration may occur while the daemon is stopped. A suspended Full
//! request must not disappear merely because the next watcher sees a nonempty
//! collections table during startup.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use mdkb::core::Context;
use mdkb::mcp::server::{DOC_REINDEX_COUNT, run_file_watcher_inner};
use mdkb::store::collections::get_collection_document_count;
use tokio::sync::{Mutex, Notify};

async fn start_watcher(
    root: &Path,
    ctx: &Arc<Mutex<Option<Context>>>,
) -> tokio::task::JoinHandle<mdkb::error::Result<()>> {
    let ready = Arc::new(Notify::new());
    let watcher = tokio::spawn(run_file_watcher_inner(
        root.to_path_buf(),
        ctx.clone(),
        Arc::new(Mutex::new(None)),
        false,
        vec![],
        true,
        50,
        300,
        Some(ready.clone()),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), ready.notified())
        .await
        .expect("watcher did not start");
    watcher
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_between_watchers_reconciles_edits_made_while_paused() {
    let tmp = tempfile::tempdir().unwrap();
    let root = mdkb::domain::canonicalize_plain(tmp.path()).unwrap();
    let ctx = Context::init(&root).unwrap();
    ctx.conn.execute("DELETE FROM collections", []).unwrap();
    std::fs::write(
        &ctx.config_path,
        "[conventions]\nenabled = false\n[code]\nenabled = false\n[search]\nauto_embed_docs = false\nauto_embed_memory = false\n",
    )
    .unwrap();
    let vault = root.join("vault");
    std::fs::create_dir(&vault).unwrap();
    let ctx = Arc::new(Mutex::new(Some(ctx)));
    let before = DOC_REINDEX_COUNT.load(Ordering::Relaxed);
    let watcher = start_watcher(&root, &ctx).await;
    tokio::time::timeout(Duration::from_secs(15), async {
        while DOC_REINDEX_COUNT.load(Ordering::Relaxed) == before {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("empty registration must be observed before simulating restart");

    std::fs::write(
        vault.join("pending.md"),
        "# Pending\n\nWritten during pause\n",
    )
    .unwrap();
    watcher.abort();
    assert!(watcher.await.unwrap_err().is_cancelled());
    drop(ctx);
    // Reopen the store and register the collection while no watcher is alive.
    let reopened = Context::open(&root).unwrap();
    mdkb::cli::handlers::handle_collection_add(&reopened, "vault", "vault", "**/*.md").unwrap();
    assert_eq!(
        get_collection_document_count(&reopened.conn, "vault").unwrap(),
        0
    );
    let restarted_ctx = Arc::new(Mutex::new(Some(reopened)));
    let restarted = start_watcher(&root, &restarted_ctx).await;

    // No new file event should be necessary to recover the previously pending
    // document. Allow a full retry interval if recovery is deadline-driven.
    let result = tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            let count = {
                let guard = restarted_ctx.lock().await;
                get_collection_document_count(&guard.as_ref().unwrap().conn, "vault").unwrap()
            };
            if count == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    restarted.abort();
    let _ = restarted.await;
    result.expect(
        "restart after registration must recover the suspended document work without a new edit",
    );
}

//! Empty registrations suspend document work without suspending the watcher.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mdkb::core::Context;
use mdkb::domain::Collection;
use mdkb::mcp::server::run_file_watcher_inner;
use mdkb::store::{collections, documents, memory, memory_file};
use tokio::sync::{Mutex, Notify};

struct Repo {
    _temp: tempfile::TempDir,
    root: PathBuf,
    snapshot: PathBuf,
    ctx: Arc<Mutex<Option<Context>>>,
}

impl Repo {
    fn new(conventions: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = mdkb::domain::canonicalize_plain(temp.path()).unwrap();
        let ctx = Context::init(&root).unwrap();
        std::fs::write(
            &ctx.config_path,
            format!("[conventions]\nenabled = {conventions}\n[code]\nenabled = false\n[search]\nauto_embed_docs = false\nauto_embed_memory = false\n"),
        )
        .unwrap();
        let snapshot = ctx
            .db_path
            .parent()
            .unwrap()
            .join("collections.snapshot.json");
        Self {
            _temp: temp,
            root,
            snapshot,
            ctx: Arc::new(Mutex::new(Some(ctx))),
        }
    }

    async fn start(&self) -> tokio::task::JoinHandle<()> {
        let root = self.root.clone();
        let ctx = self.ctx.clone();
        let ready = Arc::new(Notify::new());
        let signal = ready.clone();
        let watcher = tokio::spawn(async move {
            run_file_watcher_inner(
                root,
                ctx,
                Arc::new(Mutex::new(None)),
                false,
                vec![],
                true,
                20,
                100,
                Some(signal),
                None,
            )
            .await
            .unwrap();
        });
        ready.notified().await;
        watcher
    }

    async fn register(&self, name: &str, path: &str) {
        let guard = self.ctx.lock().await;
        collections::add_collection(
            &guard.as_ref().unwrap().conn,
            &Collection {
                name: name.into(),
                path: path.into(),
                pattern: "**/*.md".into(),
                source: "manual".into(),
                created_at: 0,
                updated_at: 0,
            },
        )
        .unwrap();
    }

    async fn has_doc(&self, collection: &str, path: &str) -> bool {
        let guard = self.ctx.lock().await;
        documents::get_document_by_path(&guard.as_ref().unwrap().conn, collection, path)
            .unwrap()
            .is_some()
    }
}

async fn wait_for(mut condition: impl AsyncFnMut() -> bool) {
    let watchdog = Instant::now() + Duration::from_secs(15);
    loop {
        if condition().await {
            return;
        }
        assert!(
            Instant::now() < watchdog,
            "watcher did not reach expected state"
        );
        // Advance the debounce/batch clock explicitly; native callbacks and
        // blocking SQLite work still need a small amount of real scheduler time.
        tokio::time::advance(Duration::from_millis(100)).await;
        std::thread::sleep(Duration::from_millis(10));
        tokio::task::yield_now().await;
    }
}

async fn settle() {
    for _ in 0..30 {
        tokio::task::yield_now().await;
        std::thread::sleep(Duration::from_millis(10));
    }
}

async fn initial_full(repo: &Repo) {
    wait_for(async || std::fs::read_to_string(&repo.snapshot).is_ok_and(|s| s == "{}")).await;
    settle().await;
}

fn write_doc(root: &Path, path: &str) {
    std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
    std::fs::write(
        root.join(path),
        format!("# {path}\nDistinct content for {path}\n"),
    )
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn empty_registration_waits_recovers_and_keeps_native_routes() {
    let repo = Repo::new(false);
    let convention_repo = Repo::new(true);
    let watcher = repo.start().await;
    let convention_watcher = convention_repo.start().await;
    initial_full(&repo).await;
    initial_full(&convention_repo).await;

    // Whitespace is a valid empty snapshot. A full update rewrites it, a
    // read-only probe leaves its bytes intact, even across several deadlines.
    std::fs::write(&repo.snapshot, "{}\n").unwrap();
    for _ in 0..2 {
        tokio::time::advance(Duration::from_secs(31)).await;
        settle().await;
        assert_eq!(std::fs::read_to_string(&repo.snapshot).unwrap(), "{}\n");
    }

    // An enabled convention can wake one root while the other root remains
    // suspended. No explicit registration or document watcher event needed.
    write_doc(&convention_repo.root, "docs/automatic.md");
    wait_for(async || convention_repo.has_doc("docs", "automatic.md").await).await;
    assert_eq!(std::fs::read_to_string(&repo.snapshot).unwrap(), "{}\n");

    // The memory projection still reconciles when document work is suspended.
    let now = chrono::Utc::now().timestamp();
    let entry = memory::MemoryEntry {
        id: "pause-canary".into(),
        title: "Pause canary".into(),
        content: "A memory entry imported while document indexing is suspended.".into(),
        entry_type: memory::EntryType::Topic,
        tags: vec![],
        status: memory::EntryStatus::Active,
        created_at: now,
        updated_at: now,
        superseded_by: None,
        access_count: 0,
        last_accessed: None,
        source_path: None,
        confirmations: 0,
        corrections: 0,
        last_confirmed_at: None,
        last_refuted_at: None,
        source_type: memory::SourceType::UserStatement,
        expires_at: None,
        due_at: None,
        triggers: vec![],
    };
    let entries = repo.root.join(".mdkb/memory/entries");
    std::fs::create_dir_all(&entries).unwrap();
    let path = entries.join("pause-canary.md");
    std::fs::write(&path, memory_file::to_markdown(&entry)).unwrap();
    wait_for(async || {
        let guard = repo.ctx.lock().await;
        memory::get_entry_without_tracking(&guard.as_ref().unwrap().conn, "pause-canary")
            .unwrap()
            .is_some()
    })
    .await;
    assert_eq!(std::fs::read_to_string(&repo.snapshot).unwrap(), "{}\n");

    write_doc(&repo.root, "manual/while-paused.md");
    repo.register("manual", "manual").await;
    wait_for(async || repo.has_doc("manual", "while-paused.md").await).await;
    // The callback filter was installed with no collections. After recovery,
    // a later file must be delivered and indexed without a full-pass trigger.
    write_doc(&repo.root, "manual/after-resume.md");
    wait_for(async || repo.has_doc("manual", "after-resume.md").await).await;

    watcher.abort();
    convention_watcher.abort();
    let _ = watcher.await;
    let _ = convention_watcher.await;
}

#[tokio::test(start_paused = true)]
async fn vanished_collection_alert_does_not_suspend_mixed_error_and_restart() {
    let repo = Repo::new(false);
    // A genuine previous full-update snapshot contains a positive count for a
    // now-unregistered collection. The first pass has two errors, the next
    // pass only the typed empty-registration error, then cheap probes.
    write_doc(&repo.root, "old/prior.md");
    repo.register("vanished", "old").await;
    {
        let guard = repo.ctx.lock().await;
        let ctx = guard.as_ref().unwrap();
        let result = mdkb::core::indexing::handle_update(ctx, &repo.root).unwrap();
        assert_eq!(result.added, 1);
        assert!(collections::remove_collection(&ctx.conn, "vanished").unwrap());
    }
    let watcher = repo.start().await;
    initial_full(&repo).await;
    std::fs::write(&repo.snapshot, "{}\n").unwrap();
    tokio::time::advance(Duration::from_secs(31)).await;
    initial_full(&repo).await;
    std::fs::write(&repo.snapshot, "{}\n").unwrap();
    tokio::time::advance(Duration::from_secs(31)).await;
    settle().await;
    assert_eq!(std::fs::read_to_string(&repo.snapshot).unwrap(), "{}\n");

    watcher.abort();
    let _ = watcher.await;
    // A new watcher must perform the first full pass again, not inherit pause.
    let restarted = repo.start().await;
    initial_full(&repo).await;
    write_doc(&repo.root, "manual/restart.md");
    repo.register("manual", "manual").await;
    wait_for(async || repo.has_doc("manual", "restart.md").await).await;
    restarted.abort();
    let _ = restarted.await;
}

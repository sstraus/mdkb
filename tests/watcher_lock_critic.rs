//! Story 021-bf43 adversarial critic: watcher document inference must not block
//! memory writes, and a vector computed for superseded content must not land.
//!
//! Needs the real embedding model on disk, so it is `#[ignore]`d like the other
//! vector tests (`cargo test --test watcher_lock_critic -- --ignored`).
//! Real APIs only: the daemon watcher loop, `run_mutation` as the memory-write
//! path, and the embedding service as the independent oracle.

use std::path::Path;
use std::sync::Arc;

use std::time::{Duration, Instant};

use mdkb::config::Config;
use mdkb::core::{Context, run_mutation};
use mdkb::domain::Collection;
use mdkb::mcp::server::run_file_watcher_inner;
use mdkb::store::memory::{self, MemoryEntry};
use mdkb::store::{collections::add_collection, documents, vectors};
use tokio::sync::Mutex;

const DOCS: usize = 80;

fn body(version: &str, i: usize) -> String {
    let topic = match version {
        "v1" => "volcanic eruptions and basalt lava flows",
        "v2" => "corporate tax law and VAT filing deadlines",
        _ => "marathon training plans and running shoes",
    };
    format!("# Doc {i}\n\n{}", format!("Note {i}: {topic}. ").repeat(12))
}

fn write_all(dir: &Path, version: &str) {
    for i in 0..DOCS {
        std::fs::write(dir.join(format!("d{i}.md")), body(version, i)).unwrap();
    }
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let n = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
    dot / (n(a) * n(b))
}

fn memory_entry(n: usize) -> MemoryEntry {
    serde_json::from_value(serde_json::json!({
        "id": format!("critic-{n}"), "title": format!("critic {n}"), "content": "probe",
        "entry_type": "topic", "tags": [], "status": "active",
        "created_at": 0, "updated_at": 0, "superseded_by": null,
        "access_count": 0, "last_accessed": null
    }))
    .unwrap()
}

/// Stored vector of every doc vs a fresh embedding of the file now on disk.
fn mismatches(slot: &Mutex<Option<Context>>, docs: &Path, config: &Config) -> Vec<String> {
    let service = mdkb::llm::service_for(config.embedding.model, false).expect("model");
    let guard = slot.blocking_lock();
    let ctx = guard.as_ref().unwrap();
    let mut bad = Vec::new();
    let indexed = documents::list_documents(&ctx.conn, "docs").unwrap();
    assert_eq!(indexed.len(), DOCS);
    for doc in indexed {
        let text = std::fs::read_to_string(docs.join(&doc.relative_path)).unwrap();
        let fresh = service.embed_documents(&[text.as_str()]).unwrap().remove(0);
        match vectors::get_embedding(&ctx.conn, doc.id).unwrap() {
            Some(v) if cosine(&v, &fresh) > 0.995 => {}
            Some(_) => bad.push(format!("{}: STALE vector", doc.relative_path)),
            None => bad.push(format!("{}: missing vector", doc.relative_path)),
        }
    }
    bad
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires the ONNX embedding model"]
async fn watcher_inference_neither_blocks_memory_writes_nor_lands_stale_vectors() {
    let tmp = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let root = tmp.path().to_path_buf();
    let docs = root.join("docs");
    std::fs::create_dir_all(&docs).unwrap();

    let ctx = Context::init(&root).unwrap();
    std::fs::write(
        &ctx.config_path,
        "[code]\nenabled=false\n[search]\nauto_embed_memory=false\n[embedding]\nmodel='minilm'\n",
    )
    .unwrap();
    let now = chrono::Utc::now().timestamp();
    add_collection(
        &ctx.conn,
        &Collection {
            name: "docs".into(),
            path: "docs".into(),
            pattern: "**/*.md".into(),
            source: "manual".into(),
            created_at: now,
            updated_at: now,
        },
    )
    .unwrap();
    write_all(&docs, "v1");
    mdkb::cli::handlers::handle_update(&ctx, &root).unwrap();
    let config = Config::load_for_repo(&ctx.config_path).unwrap();
    assert!(
        config.search.auto_embed_docs,
        "critic needs the default auto-embed"
    );

    let slot: Arc<Mutex<Option<Context>>> = Arc::new(Mutex::new(Some(ctx)));
    let code = Arc::new(Mutex::new(None));
    let ready = Arc::new(tokio::sync::Notify::new());
    let watcher = tokio::spawn({
        let (root, slot, code, ready) = (root.clone(), slot.clone(), code, ready.clone());
        async move {
            let _ = run_file_watcher_inner(
                root,
                slot,
                code,
                false,
                vec![],
                true,
                50,
                300,
                Some(ready),
                None,
            )
            .await;
        }
    });
    tokio::time::timeout(Duration::from_secs(10), ready.notified())
        .await
        .expect("watcher ready");

    // Before the fix a writer could only enter after the entire pass finished.
    // Observe the missing vectors from a separate connection, not via the slot
    // whose availability is under test.
    let reader = rusqlite::Connection::open_with_flags(
        root.join(".mdkb/index.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(vectors::count_embeddings(&reader).unwrap(), DOCS);
    write_all(&docs, "v2");
    let deadline = Instant::now() + Duration::from_secs(30);
    while vectors::count_embeddings(&reader).unwrap() == DOCS {
        assert!(Instant::now() < deadline, "no pending embeddings observed");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let writer = slot.clone();
    let started = Instant::now();
    tokio::task::spawn_blocking(move || {
        for n in 0..5 {
            run_mutation(&writer, "critic memory write", |c| {
                memory::add_entry(&c.conn, &memory_entry(n))
            })
            .expect("slot present")
            .expect("memory write must succeed");
        }
    })
    .await
    .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "writes blocked: {:?}",
        started.elapsed()
    );
    assert!(
        vectors::count_embeddings(&reader).unwrap() < DOCS,
        "writer waited for all vectors"
    );
    write_all(&docs, "v3");

    // Wait until every doc holds a vector matching the CURRENT file, twice in a
    // row 2s apart (a late stale publish would flip the second check).
    let deadline = Instant::now() + Duration::from_secs(120);
    let settled = loop {
        let (s, d, c) = (slot.clone(), docs.clone(), config.clone());
        let bad = tokio::task::spawn_blocking(move || mismatches(&s, &d, &c))
            .await
            .unwrap();
        if bad.is_empty() {
            break Ok(());
        }
        if Instant::now() > deadline {
            break Err(bad);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (s, d, c) = (slot.clone(), docs.clone(), config.clone());
    let late = tokio::task::spawn_blocking(move || mismatches(&s, &d, &c))
        .await
        .unwrap();
    watcher.abort();

    if let Err(bad) = settled {
        panic!("stale or missing vectors after 120s: {bad:?}");
    }
    assert!(
        late.is_empty(),
        "stale vector landed after settling: {late:?}"
    );
}

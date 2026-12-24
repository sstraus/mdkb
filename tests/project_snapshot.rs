//! Portable knowledge transfer through the real CLI (no daemon or model download).
use mdkb::core::Context;
use mdkb::domain::{Collection, Document, SearchQuery};
use mdkb::store::{collections, documents, memory, search};
use std::path::Path;

#[path = "common/cli.rs"]
mod cli;

fn run(root: &Path, args: &[&str]) {
    let output = cli::run(args, root);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn document(ctx: &Context, path: &str, body: &str, timestamp: i64) {
    documents::index_document(
        &ctx.conn,
        &Document {
            id: 0,
            collection: "knowledge".into(),
            relative_path: path.into(),
            hash: String::new(),
            title: Some("Snapshot fixture".into()),
            metadata: None,
            file_modified_at: timestamp,
            indexed_at: timestamp,
            status: None,
        },
        body,
    )
    .unwrap();
}

// Catches: unrelocated collection paths, destructive handback, last-writer-wins
// on equal timestamps, duplicate conflicts on replay, and unchecked path traversal.
#[test]
fn snapshot_round_trip_relocation_and_additive_handback() {
    let temp = tempfile::tempdir().unwrap();
    let base = mdkb::domain::canonicalize_plain(temp.path()).unwrap();
    let a = base.join("archive");
    let b = base.join("worker");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    run(&a, &["init"]);
    let ctx = Context::open(&a).unwrap();
    collections::add_collection(
        &ctx.conn,
        &Collection {
            name: "knowledge".into(),
            path: a.join("docs").to_string_lossy().into_owned(),
            pattern: "**/*.md".into(),
            source: "manual".into(),
            created_at: 10,
            updated_at: 10,
        },
    )
    .unwrap();
    document(&ctx, "guide.md", "portablequartz archive knowledge", 10);
    drop(ctx);
    run(
        &a,
        &[
            "memory",
            "add",
            "archive-memory",
            "--title",
            "Archive knowledge",
            "--content",
            "retainedquartz archive memory",
        ],
    );
    let ctx = Context::open(&a).unwrap();
    let mut entry = memory::get_entry_without_tracking(&ctx.conn, "archive-memory")
        .unwrap()
        .unwrap();
    entry.updated_at = 10;
    entry.created_at = 10;
    entry.source_path = Some(a.join("docs/guide.md").to_string_lossy().into_owned());
    for id in ["newer-memory", "equal-memory"] {
        entry.id = id.into();
        entry.title = id.into();
        entry.content = format!("initial {id} authored knowledge");
        memory::add_entry(&ctx.conn, &entry).unwrap();
    }
    drop(ctx);
    let export = cli::command()
        .args(["snapshot", "export", "outbound.json"])
        .current_dir(&a)
        .env("RUST_LOG", "mdkb::core::snapshot=debug")
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    let exported: serde_json::Value =
        serde_json::from_slice(&std::fs::read(a.join("outbound.json")).unwrap()).unwrap();
    assert_eq!(
        exported["documents"].as_array().unwrap().len(),
        1,
        "export must retain the root-local indexed document: {exported}; stderr={}",
        String::from_utf8_lossy(&export.stderr)
    );
    // The global root flag may follow the subcommand; the input remains relative
    // to the invocation directory, not the relocated repository.
    run(
        &a,
        &[
            "snapshot",
            "import",
            "outbound.json",
            "--root",
            b.to_str().unwrap(),
        ],
    );
    let imported_documents = {
        let worker = Context::open(&b).unwrap();
        documents::count_documents(&worker.conn).unwrap()
    };
    assert_eq!(
        imported_documents, 1,
        "import must persist the exported document"
    );
    let output = cli::run(
        &[
            "search",
            "portablequartz",
            "--docs",
            "--root",
            b.to_str().unwrap(),
            "--format",
            "json",
        ],
        &a,
    );
    assert!(
        output.status.success(),
        "relocated CLI search: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let documents = result["documents"].as_array().unwrap();
    assert_eq!(
        documents.len(),
        1,
        "relocated CLI search must read imported documents; exported={exported}; result={result}; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(documents[0]["path"], "guide.md");
    let worker = Context::open(&b).unwrap();
    let collection = collections::get_collection(&worker.conn, "knowledge")
        .unwrap()
        .unwrap();
    assert_eq!(Path::new(&collection.path), b.join("docs"));
    let hits = search::search(
        &worker.conn,
        &SearchQuery {
            text: "portablequartz".into(),
            limit: 10,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, "guide.md");
    assert_eq!(
        Path::new(&collection.path).join(&hits[0].path),
        b.join("docs/guide.md")
    );
    assert_eq!(
        memory::search_entries(&worker.conn, "retainedquartz", 10)
            .unwrap()
            .len(),
        1
    );
    document(&worker, "guide.md", "newerquartz worker edit", 20);
    document(&worker, "worker.md", "workerquartz new document", 20);
    for id in ["newer-memory", "equal-memory"] {
        let mut entry = memory::get_entry_without_tracking(&worker.conn, id)
            .unwrap()
            .unwrap();
        entry.content = format!("worker {id} revised knowledge");
        memory::update_entry_at(&worker.conn, &entry, 20).unwrap();
    }
    drop(worker);
    run(
        &b,
        &[
            "memory",
            "add",
            "worker-memory",
            "--title",
            "Worker knowledge",
            "--content",
            "workerquartz newly learned memory",
        ],
    );
    run(&b, &["snapshot", "export", "handback.json"]);
    let archive = Context::open(&a).unwrap();
    document(
        &archive,
        "archive-only.md",
        "archivequartz retained document",
        30,
    );
    // Both sides changed the same document at the same timestamp.
    document(&archive, "worker.md", "equalquartz archive edit", 20);
    let mut entry = memory::get_entry_without_tracking(&archive.conn, "equal-memory")
        .unwrap()
        .unwrap();
    entry.content = "archive equal-time authored knowledge".into();
    memory::update_entry_at(&archive.conn, &entry, 20).unwrap();
    drop(archive);
    let handback = b.join("handback.json");
    run(
        &a,
        &["snapshot", "import", handback.to_str().unwrap(), "--merge"],
    );
    // An identical handback is idempotent, including equal-time conflicts.
    run(
        &a,
        &["snapshot", "import", handback.to_str().unwrap(), "--merge"],
    );
    let archive = Context::open(&a).unwrap();
    assert_eq!(
        documents::list_documents(&archive.conn, "knowledge")
            .unwrap()
            .len(),
        4
    );
    for query in [
        "newerquartz",
        "workerquartz",
        "archivequartz",
        "equalquartz",
    ] {
        assert_eq!(
            search::search(
                &archive.conn,
                &SearchQuery {
                    text: query.into(),
                    limit: 10,
                    ..Default::default()
                }
            )
            .unwrap()
            .len(),
            1,
            "{query}"
        );
    }
    assert!(
        search::search(
            &archive.conn,
            &SearchQuery {
                text: "portablequartz".into(),
                limit: 10,
                ..Default::default()
            }
        )
        .unwrap()
        .is_empty()
    );
    for id in ["archive-memory", "worker-memory"] {
        assert!(
            memory::get_entry_without_tracking(&archive.conn, id)
                .unwrap()
                .is_some()
        );
    }
    let memories = memory::list_entries_all(&archive.conn).unwrap();
    assert_eq!(memories.len(), 5);
    assert_eq!(
        memory::get_entry_without_tracking(&archive.conn, "newer-memory")
            .unwrap()
            .unwrap()
            .content,
        "worker newer-memory revised knowledge"
    );
    assert_eq!(
        memory::get_entry_without_tracking(&archive.conn, "equal-memory")
            .unwrap()
            .unwrap()
            .content,
        "archive equal-time authored knowledge"
    );
    assert!(
        memories
            .iter()
            .any(|entry| entry.id.starts_with("equal-memory-snapshot-")
                && entry.content == "worker equal-memory revised knowledge")
    );
    assert_eq!(
        memory::get_entry_without_tracking(&archive.conn, "newer-memory")
            .unwrap()
            .unwrap()
            .source_path
            .as_deref(),
        Some("docs/guide.md")
    );
    drop(archive);
    // Import into a populated store needs explicit merge authority.
    let refused = cli::run(&["snapshot", "import", handback.to_str().unwrap()], &a);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--merge"));
    // Export never overwrites an existing archive.
    let refused = cli::run(&["snapshot", "export", "outbound.json"], &a);
    assert!(!refused.status.success());
    let mut invalid: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&handback).unwrap()).unwrap();
    invalid["collections"][0]["path"] = serde_json::json!("../outside");
    std::fs::write(
        b.join("invalid.json"),
        serde_json::to_vec(&invalid).unwrap(),
    )
    .unwrap();
    let refused = cli::run(
        &[
            "snapshot",
            "import",
            b.join("invalid.json").to_str().unwrap(),
            "--merge",
        ],
        &a,
    );
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("relative"));
}

// Catches a target conflict remapping an otherwise identical supersession
// reference and rejecting the entire additive handback as an occupied key.
#[test]
fn equal_time_target_conflict_keeps_unchanged_superseded_memory_mergeable() {
    use mdkb::core::snapshot;

    let archive_root = tempfile::tempdir().unwrap();
    let worker_root = tempfile::tempdir().unwrap();
    let archive = Context::init(archive_root.path()).unwrap();
    archive.conn.execute_batch(
        "INSERT INTO memory_entries
         (id,title,content,entry_type,tags,status,created_at,updated_at,superseded_by)
         VALUES ('earlier','Earlier decision','initial deployment policy','decision','[]','superseded',10,20,'current'),
                ('current','Current decision','archive deployment policy','decision','[]','active',10,20,NULL);",
    ).unwrap();
    let initial = archive_root.path().join("initial.json");
    snapshot::export(&archive, &initial).unwrap();
    let worker = Context::init(worker_root.path()).unwrap();
    snapshot::import(&worker, &initial, false).unwrap();
    let mut changed = memory::get_entry_without_tracking(&worker.conn, "current")
        .unwrap()
        .unwrap();
    changed.content = "worker deployment policy".into();
    // Two authored changes in one timestamp second are an explicit conflict case.
    memory::update_entry_at(&worker.conn, &changed, 20).unwrap();
    let handback = worker_root.path().join("handback.json");
    snapshot::export(&worker, &handback).unwrap();

    snapshot::import(&archive, &handback, true)
        .expect("an unchanged superseded entry must not make its target conflict abort handback");
    let entries = memory::list_entries_all(&archive.conn).unwrap();
    assert_eq!(entries.len(), 3);
    assert!(
        entries
            .iter()
            .any(|entry| entry.content == "archive deployment policy")
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.content == "worker deployment policy")
    );
    let earlier = memory::get_entry_without_tracking(&archive.conn, "earlier")
        .unwrap()
        .unwrap();
    assert_eq!(earlier.content, "initial deployment policy");
    assert_eq!(earlier.superseded_by.as_deref(), Some("current"));
    snapshot::import(&archive, &handback, true).expect("the same handback must remain idempotent");
    assert_eq!(memory::list_entries_all(&archive.conn).unwrap().len(), 3);
}

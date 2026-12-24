use std::fs;
use std::io::ErrorKind;

use mdkb::code::indexing::{IndexFacade, pipeline};
use mdkb::code::semantic::VectorStore;
use mdkb::llm::embeddings::Model;

// Catches: silently accepting a mismatched or missing vector archive, masking
// a missing archive as empty, or making symbol lookup depend on vector health.
#[test]
fn vector_failures_leave_symbols_searchable_and_restored_archive_readable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("config.toml"), "[embedding]\nmodel='minilm'\n").unwrap();
    let source = root.join("source.rs");
    fs::write(&source, "pub fn recovery_target() {}").unwrap();
    let facade = IndexFacade::create(root.join("code.sqlite")).unwrap();
    pipeline::index_files(&[source], root, facade.db(), &Default::default()).unwrap();

    let lookup = || {
        let hits = facade.find_symbols_by_name("recovery_target");
        assert_eq!(hits.len(), 1);
        hits[0].id.value()
    };
    let expected = vec![(lookup(), vec![0.25; 384])];
    let archive = root.join("vectors.bin");
    let store = VectorStore::open_for_model(&archive, Model::MiniLm).unwrap();
    store.write_all(&expected).unwrap();
    let good = fs::read(&archive).unwrap();

    // Simulate an interrupted model switch by publishing a different identity.
    let old_model = VectorStore::open_for_model(&archive, Model::Granite107M).unwrap();
    old_model.replace_model(&expected).unwrap();
    let error = facade
        .semantic_search("recovery target", 5, -1.0)
        .unwrap_err();
    assert!(
        error.to_string().contains("embedding identity mismatch"),
        "{error:#}"
    );
    let message = error.to_string();
    assert!(
        message.contains("use lexical search meanwhile")
            || message.contains("mdkb update --reembed"),
        "{error:#}"
    );
    assert_eq!(lookup(), expected[0].0);

    // Simulate an archive disappearing after the index opened it.
    fs::remove_file(&archive).unwrap();
    let error = store.clear().unwrap_err();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        ErrorKind::NotFound
    );
    let error = store.retain(|_| true).unwrap_err();
    assert!(
        error.to_string().contains("Failed to read vector store"),
        "{error:#}"
    );
    assert_eq!(lookup(), expected[0].0);

    // Restoring known-good fixture bytes proves archive readability, not model
    // inference. The cached-model automatic migration integration test covers
    // actual semantic search recovery.
    fs::write(&archive, good).unwrap();
    assert_eq!(store.load().unwrap(), expected);
    assert_eq!(lookup(), expected[0].0);
}

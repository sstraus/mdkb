use super::*;
use crate::domain::Collection;
use crate::store::{collections, documents};
use std::fs;

const CONFIG: &str = "[conventions]\nenabled=false\n[code]\nenabled=false\n[search]\nauto_embed_docs=true\nauto_embed_memory=false\n[embedding]\nmodel='minilm'\n";

fn fixture() -> (tempfile::TempDir, Context) {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = Context::init(tmp.path()).unwrap();
    fs::write(&ctx.config_path, CONFIG).unwrap();
    fs::create_dir(tmp.path().join("docs")).unwrap();
    for name in ["edit", "removed", "stable", "claimed"] {
        fs::write(
            tmp.path().join(format!("docs/{name}.md")),
            format!("# {name}\nOriginal {name} text"),
        )
        .unwrap();
    }
    collections::add_collection(
        &ctx.conn,
        &Collection {
            name: "docs".into(),
            path: "docs".into(),
            pattern: "**/*.md".into(),
            source: "manual".into(),
            created_at: 0,
            updated_at: 0,
        },
    )
    .unwrap();
    let result = crate::core::indexing::watcher_scan(&ctx, tmp.path()).unwrap();
    assert_eq!(result.added, 4);
    assert_eq!(vectors::count_embeddings(&ctx.conn).unwrap(), 0);
    (tmp, ctx)
}

// Stand-in values are opaque to the store. A stale write would be visible in
// both the pending list and the persisted vector, including a competing write.
fn ready(ctx: &Context) -> Vec<Encoded> {
    pending(ctx, 0, false)
        .unwrap()
        .into_iter()
        .map(|input| Encoded {
            id: input.id,
            hash: input.hash,
            chunks: vec![],
            values: vec![vec![0.25; 384]],
        })
        .collect()
}

#[test]
fn concurrent_edit_delete_and_competing_embedding_survive_publication() {
    let (_tmp, ctx) = fixture();
    let config = Config::load_for_repo(&ctx.config_path).unwrap();
    let batch = ready(&ctx);
    let doc = |name| {
        documents::get_document_by_path(&ctx.conn, "docs", name)
            .unwrap()
            .unwrap()
    };
    let edit = doc("edit.md");
    let removed = doc("removed.md");
    let claimed = doc("claimed.md");
    documents::index_document(&ctx.conn, &edit, "different body").unwrap();
    documents::delete_document(&ctx.conn, removed.id).unwrap();
    vectors::store_embedding(
        &ctx.conn,
        claimed.id,
        &[0.5; 384],
        config.embedding.model.identity(),
    )
    .unwrap();
    assert_eq!(
        publish(&ctx, ctx.generation, &config, &batch).unwrap(),
        Some(1)
    );
    assert_eq!(
        vectors::get_embedding(&ctx.conn, claimed.id)
            .unwrap()
            .unwrap(),
        vec![0.5; 384]
    );
    assert!(vectors::has_embedding(&ctx.conn, doc("stable.md").id).unwrap());
    assert!(!vectors::has_embedding(&ctx.conn, removed.id).unwrap());
    let todo = pending(&ctx, 0, false).unwrap();
    assert_eq!(todo.len(), 1);
    assert_eq!(todo[0].body, "different body");
}

#[test]
fn reopened_context_or_changed_encoder_rejects_an_in_flight_batch() {
    let (tmp, ctx) = fixture();
    let config = Config::load_for_repo(&ctx.config_path).unwrap();
    let batch = ready(&ctx);
    let generation = ctx.generation;
    drop(ctx);
    let ctx = Context::open(tmp.path()).unwrap();
    assert_eq!(publish(&ctx, generation, &config, &batch).unwrap(), None);
    for changed in [
        CONFIG.replace("minilm", "granite107m"),
        CONFIG.replace("docs=true", "docs=false"),
        format!("{CONFIG}[chunking]\nmax_tokens=256\n"),
    ] {
        fs::write(&ctx.config_path, changed).unwrap();
        Config::load(&ctx.config_path).unwrap();
        assert_eq!(
            publish(&ctx, ctx.generation, &config, &batch).unwrap(),
            None
        );
        assert_eq!(vectors::count_embeddings(&ctx.conn).unwrap(), 0);
    }
    fs::write(&ctx.config_path, CONFIG).unwrap();
    let retry = ready(&ctx);
    assert_eq!(
        publish(&ctx, ctx.generation, &config, &retry).unwrap(),
        Some(4)
    );
}

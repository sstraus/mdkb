//! Timestamp conflict resolution and atomic additive import.
use std::collections::HashMap;
use std::path::Path;

use rusqlite::params;

use super::{Snapshot, SnapshotSummary, portable_path, validate};
use crate::core::Context;
use crate::domain::Document;
use crate::error::{Error, Result};
use crate::store::{collections, documents, memory};

fn document_value(doc: &Document, body: &str) -> serde_json::Value {
    serde_json::json!({"title": doc.title, "metadata": doc.metadata, "status": doc.status, "body": body})
}

fn memory_value(entry: &memory::MemoryEntry, root: &Path) -> Result<serde_json::Value> {
    let mut value = serde_json::to_value(entry)?;
    if let Some(path) = &entry.source_path {
        value["source_path"] = serde_json::to_value(portable_path(path, root)?)?;
    }
    // Reads and local belief updates do not create an authored conflict.
    for field in [
        "id",
        "access_count",
        "last_accessed",
        "confirmations",
        "corrections",
        "last_confirmed_at",
        "last_refuted_at",
    ] {
        value
            .as_object_mut()
            .expect("memory serializes as an object")
            .remove(field);
    }
    Ok(value)
}

fn conflict_key(key: &str, value: &serde_json::Value) -> Result<String> {
    let hash = documents::compute_hash(&format!("{key}:{}", serde_json::to_string(value)?));
    Ok(format!("{key}-snapshot-{}", &hash[..16]))
}

/// Import at this context's root. Existing records require explicit merge mode.
/// No absent record is deleted; all record changes commit in one transaction.
pub fn import(ctx: &Context, file: &Path, merge: bool) -> Result<SnapshotSummary> {
    let snapshot: Snapshot = serde_json::from_reader(std::fs::File::open(file)?)?;
    validate(&snapshot)?;
    let root = crate::domain::without_extended_prefix(ctx.root());
    documents::with_savepoint(&ctx.conn, "snapshot_import", || {
        if !merge
            && (documents::count_documents(&ctx.conn)? != 0
                || !memory::list_entries_all(&ctx.conn)?.is_empty())
        {
            return Err(Error::other(
                "snapshot import needs an empty index; use --merge to retain and merge existing entries",
            ));
        }
        let mut result = SnapshotSummary::default();
        for mut collection in snapshot.collections {
            let target = root.join(&collection.path);
            if let Some(existing) = collections::get_collection(&ctx.conn, &collection.name)? {
                let existing_path = if Path::new(&existing.path).is_absolute() {
                    crate::domain::without_extended_prefix(Path::new(&existing.path)).into_owned()
                } else {
                    root.join(&existing.path)
                };
                if existing_path != target {
                    return Err(Error::other(format!(
                        "snapshot collection '{}' has a different base path; rename the collection before merging",
                        collection.name
                    )));
                }
                if existing.updated_at > collection.updated_at {
                    continue;
                }
            }
            collection.path = target.to_string_lossy().into_owned();
            collections::add_collection(&ctx.conn, &collection)?;
            result.collections += 1;
        }
        for record in snapshot.documents {
            let mut doc = record.document;
            let incoming = document_value(&doc, &record.body);
            if let Some(existing) =
                documents::get_document_by_path(&ctx.conn, &doc.collection, &doc.relative_path)?
            {
                if existing.file_modified_at > doc.file_modified_at {
                    continue;
                }
                if existing.file_modified_at == doc.file_modified_at {
                    let body = documents::get_content(&ctx.conn, &existing.hash)?
                        .ok_or_else(|| Error::other("existing document content is missing"))?;
                    if document_value(&existing, &body) == incoming {
                        continue;
                    }
                    doc.relative_path = conflict_key(&doc.relative_path, &incoming)?;
                    if let Some(conflict) = documents::get_document_by_path(
                        &ctx.conn,
                        &doc.collection,
                        &doc.relative_path,
                    )? {
                        let body =
                            documents::get_content(&ctx.conn, &conflict.hash)?.unwrap_or_default();
                        if document_value(&conflict, &body) == incoming {
                            continue;
                        }
                        return Err(Error::other("snapshot document conflict key is occupied"));
                    }
                    result.conflicts += 1;
                }
            }
            let id = documents::index_document_inner(&ctx.conn, &doc, &record.body)?;
            ctx.conn.execute(
                "UPDATE documents SET status = ?1 WHERE id = ?2",
                params![doc.status, id],
            )?;
            result.documents += 1;
        }
        // Resolve equal-time ids first so supersession references use relocated ids.
        let mut ids = HashMap::new();
        for entry in &snapshot.memory {
            if let Some(existing) = memory::get_entry_without_tracking(&ctx.conn, &entry.id)?
                && existing.updated_at == entry.updated_at
                && memory_value(&existing, ctx.root())? != memory_value(entry, ctx.root())?
            {
                let key = conflict_key(&entry.id, &memory_value(entry, ctx.root())?)?;
                let suffix = &key[entry.id.len()..];
                let prefix = &entry.id[..entry.id.len().min(memory::MAX_ID_LEN - suffix.len())];
                ids.insert(entry.id.clone(), format!("{prefix}{suffix}"));
            }
        }
        for mut entry in snapshot.memory {
            // An unchanged archive record keeps its original supersession target,
            // even when an incoming version of that target needs a conflict id.
            if let Some(existing) = memory::get_entry_without_tracking(&ctx.conn, &entry.id)?
                && existing.updated_at == entry.updated_at
                && memory_value(&existing, ctx.root())? == memory_value(&entry, ctx.root())?
            {
                continue;
            }
            if let Some(id) = ids.get(&entry.id) {
                entry.id.clone_from(id);
            }
            if let Some(id) = entry.superseded_by.as_ref().and_then(|id| ids.get(id)) {
                entry.superseded_by = Some(id.clone());
            }
            let existing = memory::get_entry_without_tracking(&ctx.conn, &entry.id)?;
            if let Some(existing) = existing {
                if existing.updated_at > entry.updated_at {
                    continue;
                }
                if existing.updated_at == entry.updated_at {
                    if memory_value(&existing, ctx.root())? == memory_value(&entry, ctx.root())? {
                        continue;
                    }
                    return Err(Error::other("snapshot memory conflict key is occupied"));
                }
                memory::update_entry_at(&ctx.conn, &entry, entry.updated_at)?;
                // An imported rewrite must never retain the previous text's vector.
                let rowid: i64 = ctx.conn.query_row(
                    "SELECT rowid FROM memory_entries WHERE id = ?1",
                    [&entry.id],
                    |row| row.get(0),
                )?;
                crate::store::vectors::delete_memory_embedding(&ctx.conn, rowid)?;
            } else {
                memory::add_entry(&ctx.conn, &entry)?;
                if ids.values().any(|id| id == &entry.id) {
                    result.conflicts += 1;
                }
            }
            ctx.conn.execute(
                "UPDATE memory_entries SET superseded_by = ?1, source_path = ?2 WHERE id = ?3",
                params![entry.superseded_by, entry.source_path, entry.id],
            )?;
            result.memory += 1;
        }
        Ok(result)
    })
}

//! Portable, additive transfer of the document index and authored memory.
//!
//! This uses the store's existing Serde models and write paths. Machine-local
//! caches (vectors, source-code parsing, telemetry) are not an interchange format.
use std::collections::HashSet;
use std::io::Write;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::core::Context;
use crate::domain::{Collection, Document};
use crate::error::{Error, Result};
use crate::store::{collections, documents, memory};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    version: u32,
    collections: Vec<Collection>,
    documents: Vec<SnapshotDocument>,
    memory: Vec<memory::MemoryEntry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotDocument {
    document: Document,
    body: String,
}

/// Counts of records transferred, updated, or preserved as equal-time conflicts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SnapshotSummary {
    pub collections: usize,
    pub documents: usize,
    pub memory: usize,
    pub conflicts: usize,
}

fn relative(path: &str) -> Result<()> {
    // Reject Windows absolute paths on Unix as well, so the file is portable.
    if path.contains('\\')
        || path.contains(':')
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(Error::other(format!(
            "snapshot path must be root-relative: {path}"
        )));
    }
    Ok(())
}

fn portable_path(path: &str, root: &Path) -> Result<Option<String>> {
    let path = crate::domain::without_extended_prefix(Path::new(path));
    let root = crate::domain::without_extended_prefix(root);
    let path = if path.is_absolute() {
        let Ok(relative) = path.strip_prefix(root.as_ref()) else {
            tracing::debug!(path = %path.display(), root = %root.display(), "snapshot path is outside the export root");
            return Ok(None);
        };
        relative
    } else {
        path.as_ref()
    };
    let path = crate::domain::rel_key(path);
    relative(&path)?;
    Ok(Some(path))
}

/// Export one root into a new file, without replacing an existing archive.
pub fn export(ctx: &Context, file: &Path) -> Result<SnapshotSummary> {
    let snapshot = documents::with_savepoint(&ctx.conn, "snapshot_export", || {
        let mut snapshot = Snapshot {
            version: 1,
            collections: Vec::new(),
            documents: Vec::new(),
            memory: memory::list_entries_all(&ctx.conn)?,
        };
        for mut collection in collections::list_collections(&ctx.conn)? {
            // Other owners' indexes and home-directory sessions are not this root.
            if crate::store::external::source(&collection.name).is_some() {
                continue;
            }
            let Some(path) = portable_path(&collection.path, ctx.root())? else {
                continue;
            };
            collection.path = path;
            for mut document in documents::list_documents(&ctx.conn, &collection.name)? {
                relative(&document.relative_path)?;
                let body = documents::get_content(&ctx.conn, &document.hash)?
                    .ok_or_else(|| Error::other("snapshot document content is missing"))?;
                // Database-local row identities must not escape into the archive.
                document.id = 0;
                snapshot.documents.push(SnapshotDocument { document, body });
            }
            snapshot.collections.push(collection);
        }
        for entry in &mut snapshot.memory {
            if let Some(path) = &entry.source_path {
                entry.source_path = portable_path(path, ctx.root())?;
            }
        }
        Ok(snapshot)
    })?;
    let parent = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(temporary.as_file_mut(), &snapshot)?;
    temporary.as_file_mut().flush()?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(file)
        .map_err(|e| Error::other(format!("write snapshot {}: {}", file.display(), e.error)))?;
    Ok(SnapshotSummary {
        collections: snapshot.collections.len(),
        documents: snapshot.documents.len(),
        memory: snapshot.memory.len(),
        conflicts: 0,
    })
}

fn validate(snapshot: &Snapshot) -> Result<()> {
    if snapshot.version != 1 {
        return Err(Error::other(format!(
            "unsupported snapshot version {}",
            snapshot.version
        )));
    }
    let mut names = HashSet::new();
    for collection in &snapshot.collections {
        relative(&collection.path)?;
        crate::store::external::refuse_collection(&collection.name)?;
        if !names.insert(&collection.name) {
            return Err(Error::other("duplicate snapshot collection"));
        }
    }
    let mut paths = HashSet::new();
    for record in &snapshot.documents {
        let doc = &record.document;
        relative(&doc.relative_path)?;
        if doc.relative_path.is_empty()
            || !names.contains(&doc.collection)
            || !paths.insert((&doc.collection, &doc.relative_path))
        {
            return Err(Error::other("invalid or duplicate snapshot document"));
        }
    }
    let mut ids = HashSet::new();
    for entry in &snapshot.memory {
        memory::validate_entry_input(&entry.id, &entry.title, &entry.tags, &entry.content)?;
        if !ids.insert(&entry.id) {
            return Err(Error::other("duplicate snapshot memory id"));
        }
        if let Some(path) = &entry.source_path {
            relative(path)?;
        }
    }
    Ok(())
}

mod merge;
pub use merge::import;

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn portable_paths_match_plain_and_extended_roots_without_source_files() {
        for (path, root, expected) in [
            (r"C:\snapshot\docs", r"\\?\C:\snapshot", Some("docs")),
            (r"\\?\C:\snapshot\docs", r"C:\snapshot", Some("docs")),
            (r"\\?\C:\snapshot\docs", r"\\?\C:\snapshot", Some("docs")),
            (r"C:\other\docs", r"\\?\C:\snapshot", None),
            (r"docs\guide.md", r"\\?\C:\snapshot", Some("docs/guide.md")),
            (
                r"\\server\share\docs",
                r"\\?\UNC\server\share",
                Some("docs"),
            ),
            (
                r"\\?\UNC\server\share\docs",
                r"\\server\share",
                Some("docs"),
            ),
            (r"\\other\share\docs", r"\\?\UNC\server\share", None),
        ] {
            assert_eq!(
                portable_path(path, Path::new(root)).unwrap().as_deref(),
                expected,
                "{path} under {root}"
            );
        }
    }
}

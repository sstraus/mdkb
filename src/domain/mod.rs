//! Domain layer - core business logic (hexagonal architecture).
//!
//! This layer contains pure business logic independent of storage or UI.
//! All domain types are storage-agnostic and can be tested with mocks.

pub mod conventions;
pub mod doctor;
pub mod frontmatter;
pub mod links;
pub mod prior_detect;
pub mod prior_distill;
pub mod prior_episode;
pub mod recall_outcome;
pub mod sessions;

use serde::{Deserialize, Serialize};

/// `Path::canonicalize`, minus the Windows extended-length prefix.
///
/// `std::fs::canonicalize` returns the verbatim form `\\?\C:\Users\…` on
/// Windows. It names the same file, but it does not compare, concatenate or
/// hand off like the path everybody else is holding, and the failures are
/// silent every time:
///
/// - `Path::strip_prefix` between a verbatim path and a plain one returns
///   `None`, so `memory_sync` read every committed deletion as unexplained loss
///   and never detected a `.gitignore` shadowing the store — it gave up before
///   running git at all.
/// - SQLite read the `?` as the end of a URI and `ATTACH` failed, so a heal
///   reported "salvaged 0 memory entries" over a file that still held them
///   (`store::heal::immutable_uri`).
/// - `git clone \\?\C:\…` answers "hostname contains invalid characters",
///   because git reads the leading `\\` as the start of a UNC share.
///
/// Canonicalizing is still right — it is what makes the store's identity a
/// property of the file rather than of the caller's spelling. Only the prefix
/// has to go, and dropping it loses nothing: it only ever precedes an
/// already-absolute path. On Unix this is `canonicalize` unchanged.
pub fn canonicalize_plain(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let canonical = path.canonicalize()?;
    Ok(without_extended_prefix(&canonical).into_owned())
}

/// Compare Windows path spellings without requiring the target to exist.
pub fn without_extended_prefix(path: &std::path::Path) -> std::borrow::Cow<'_, std::path::Path> {
    #[cfg(windows)]
    if let Some(stripped) = path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        if let Some(unc) = stripped.strip_prefix(r"UNC\") {
            return std::borrow::Cow::Owned(std::path::PathBuf::from(format!(r"\\{unc}")));
        }
        return std::borrow::Cow::Borrowed(std::path::Path::new(stripped));
    }
    std::borrow::Cow::Borrowed(path)
}

/// The canonical string form of a path relative to an index root: always
/// `/`-separated, on every platform.
///
/// The store keys documents and symbols by this string, and everything that
/// reads those keys speaks `/` — collection glob patterns, `mdkb graph` entity
/// references, the code index's module addresses, the `file:` arguments users
/// type. `Path::to_string_lossy` yields the *native* separator, so on Windows
/// the same file was written as `src\lib.rs` and looked up as `src/lib.rs`.
/// Ten tests in the `Test Windows` job said so the first time that job got far
/// enough to run them; before that it failed to compile and the defect was
/// invisible.
///
/// On Unix this is the identity, because `\` is a legal character in a file
/// name there and rewriting it would corrupt the key.
pub fn rel_key(relative: &std::path::Path) -> String {
    let key = relative.to_string_lossy();
    if cfg!(windows) {
        key.replace('\\', "/")
    } else {
        key.into_owned()
    }
}

/// How a collection was created.
pub const COLLECTION_SOURCE_MANUAL: &str = "manual";
/// Collection was auto-detected via directory conventions.
pub const COLLECTION_SOURCE_CONVENTION: &str = "convention";
/// Collection was created for Claude Code session indexing.
pub const COLLECTION_SOURCE_SESSIONS: &str = "sessions";
/// Collection name for Claude Code sessions (excluded from default search).
pub const COLLECTION_CLAUDE_SESSIONS: &str = "claude_sessions";

/// A collection of documents from a directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Collection {
    /// Unique name for this collection.
    pub name: String,

    /// Base path for the collection.
    pub path: String,

    /// Glob pattern for matching files.
    pub pattern: String,

    /// How this collection was created: "manual" or "convention".
    #[serde(default = "default_source")]
    pub source: String,

    /// Creation timestamp (Unix seconds).
    pub created_at: i64,

    /// Last update timestamp (Unix seconds).
    pub updated_at: i64,
}

fn default_source() -> String {
    COLLECTION_SOURCE_MANUAL.to_string()
}

/// A document in the knowledge base.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    /// Unique document ID.
    pub id: i64,

    /// Collection this document belongs to.
    pub collection: String,

    /// Relative path within the collection.
    pub relative_path: String,

    /// Content hash (SHA256).
    pub hash: String,

    /// Document title (from H1 or frontmatter).
    pub title: Option<String>,

    /// Parsed frontmatter metadata.
    pub metadata: Option<serde_json::Value>,

    /// File modification time (Unix seconds).
    pub file_modified_at: i64,

    /// Indexing time (Unix seconds).
    pub indexed_at: i64,

    /// Document status (current, superseded, retracted).
    pub status: Option<String>,
}

/// Search query parameters.
#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    /// The search text.
    pub text: String,

    /// Maximum results to return.
    pub limit: usize,

    /// Filter by collection name.
    pub collection: Option<String>,

    /// Filter by tags.
    pub tags: Vec<String>,

    /// Include superseded/retracted documents (default: false).
    pub include_superseded: bool,
}

/// A search result with score and snippets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    /// Document ID.
    pub id: i64,

    /// Collection name.
    pub collection: String,

    /// Relative path.
    pub path: String,

    /// Document title.
    pub title: Option<String>,

    /// BM25 relevance score.
    pub score: f64,

    /// Matching snippets with highlights.
    pub snippets: Vec<String>,

    /// Document status (current, superseded, retracted).
    #[serde(default)]
    pub status: Option<String>,

    /// Path of document that superseded this one, if any.
    #[serde(default)]
    pub superseded_by: Option<String>,

    /// External owner; absent for file-backed documents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,

    /// External documents can only be changed through owner ingest.
    #[serde(default, skip_serializing_if = "is_false")]
    pub read_only: bool,

    /// Repository root path (set in daemon mode for cross-repo search provenance).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde skip_serializing_if predicates receive the field by reference"
)]
fn is_false(value: &bool) -> bool {
    !value
}

/// Index status information.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexStatus {
    /// Total number of collections.
    pub collections: usize,

    /// Total number of indexed documents.
    pub documents: usize,

    /// Number of stale documents needing reindex.
    pub stale_documents: usize,

    /// Database size in bytes.
    pub db_size_bytes: u64,

    /// Last update timestamp.
    pub last_updated: Option<i64>,
}

/// Result of an update operation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateResult {
    /// Number of new documents indexed.
    pub added: usize,

    /// Number of documents updated (content changed).
    pub updated: usize,

    /// Number of documents removed (file deleted).
    pub removed: usize,

    /// Number of documents unchanged (skipped).
    pub unchanged: usize,

    /// Number of memory entries embedded by backfill during this update.
    #[serde(default)]
    pub memory_embeddings_backfilled: usize,

    /// Number of document embeddings generated by auto-embed during this update.
    #[serde(default)]
    pub doc_embeddings_generated: usize,

    /// Number of session documents archived because their source jsonl is gone.
    #[serde(default)]
    pub sessions_archived: usize,

    /// Memory entries backfilled to a markdown file (DB → file projection).
    #[serde(default)]
    pub memory_files_projected: usize,

    /// Memory entries inserted from a markdown file with no DB row — a
    /// colleague's entry arriving in a checkout.
    #[serde(default)]
    pub memory_files_imported: usize,

    /// Memory entries updated from their markdown file (file → DB).
    #[serde(default)]
    pub memory_files_adopted: usize,

    /// Entries where file and DB had both changed; the newer `updated_at` won
    /// and the loser was preserved in `memory_revisions`.
    #[serde(default)]
    pub memory_sync_conflicts: usize,

    /// Archived entries restored to active because their file reappeared.
    #[serde(default)]
    pub memory_entries_revived: usize,

    /// Markdown files skipped as unsafe to read (unresolved merge markers,
    /// unparseable frontmatter, id disagreeing with the filename).
    #[serde(default)]
    pub memory_files_quarantined: usize,

    /// Memory entries archived because their projected file was deleted.
    #[serde(default)]
    pub memory_entries_archived: usize,

    /// Archival candidates skipped because too many projected files vanished at
    /// once (suspected bulk loss, not deliberate deletion).
    #[serde(default)]
    pub memory_entries_archive_skipped: usize,

    /// Memory entries archived because they were past their `expires_at`.
    ///
    /// Separate from `memory_entries_archived`: that one reports a file the
    /// author deleted, this one reports a TTL the author set running out. The
    /// two answer different questions about where a store's entries went.
    #[serde(default)]
    pub memory_entries_expired: usize,

    /// Set when a `.gitignore` above the store excludes `.mdkb/` wholesale,
    /// making `.mdkb/.gitignore` inert and the entry projection untrackable.
    #[serde(default)]
    pub memory_gitignore_shadowed: Option<String>,

    /// Per-collection document counts after this run.
    ///
    /// A single total cannot distinguish "everything was re-indexed" from "one
    /// collection went to zero while another grew" — which is exactly the
    /// ambiguity that let 2307 documents vanish behind the word "indexed".
    #[serde(default)]
    pub collections: Vec<CollectionDelta>,

    /// Collections that held documents at the start of this run and are no
    /// longer registered. Named, never silently omitted.
    #[serde(default)]
    pub collections_vanished: Vec<String>,

    /// Auto-detected collections unregistered this run because their directory
    /// no longer exists. A deliberate removal, so never reported as vanished.
    #[serde(default)]
    pub collections_pruned: Vec<String>,

    /// True when the store has no document collection registered at all. A run
    /// like that indexes nothing, and "Docs: 0 indexed" reads identically to a
    /// healthy no-op.
    #[serde(default)]
    pub no_collections_registered: bool,

    /// Errors encountered during indexing.
    pub errors: Vec<String>,
    /// Convention patterns this run corrected, as `name: 'old' -> 'new'`.
    ///
    /// Reported rather than silently applied: widening `_root` took one
    /// measured store from 49 documents to 690, so a user has to be able to
    /// see it happened and revert it.
    #[serde(default)]
    pub pattern_upgrades: Vec<String>,
    /// Identities more than one document claims, as `alias: n documents`.
    ///
    /// A repository defect, not an index failure. Resolution stays
    /// deterministic — the lowest doc id wins — but exactly one of the
    /// claimants is reachable by that name and every reference to it silently
    /// means that one. `alias_collisions` has existed since v29 to find these
    /// and nothing called it, so the store knew and told nobody.
    #[serde(default)]
    pub contested_identities: Vec<String>,
}

/// One collection's document count after an update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionDelta {
    pub name: String,
    /// Documents currently indexed under this collection.
    pub documents: usize,
    /// Documents it held before this run, when that is known. `None` means the
    /// collection is new to this store.
    #[serde(default)]
    pub previous: Option<usize>,
}

impl UpdateResult {
    /// Total documents currently indexed in the scanned collections after this
    /// update: new + changed + unchanged (removed files are gone). Lets `update`
    /// report an honest doc-collection total, not just the per-run delta.
    pub fn docs_indexed(&self) -> usize {
        self.added + self.updated + self.unchanged
    }
}

#[cfg(test)]
mod tests {
    use super::rel_key;
    use std::path::{Path, PathBuf};

    /// The whole point: one key spelling for a nested file, everywhere.
    #[test]
    fn a_nested_path_is_always_slash_separated() {
        let nested: PathBuf = ["src", "code", "indexing", "mod.rs"].iter().collect();
        assert_eq!(rel_key(&nested), "src/code/indexing/mod.rs");
    }

    #[test]
    fn a_top_level_file_is_unchanged() {
        assert_eq!(rel_key(Path::new("README.md")), "README.md");
    }

    /// On Unix a backslash is an ordinary character in a file name, so
    /// rewriting it would invent a key no file answers to. The platform check
    /// in `rel_key` exists for this case and nothing else.
    #[cfg(unix)]
    #[test]
    fn a_backslash_in_a_unix_file_name_survives() {
        assert_eq!(rel_key(Path::new(r"weird\name.md")), r"weird\name.md");
    }
}

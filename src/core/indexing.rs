//! Turning files on disk into indexed documents.
//!
//! The indexing pipeline, and the reporting that says what a run actually did.
//! Both the MCP layer and the daemon watcher drive this — a file change on disk
//! is not a command-line event — so it cannot live behind a CLI entry point.
//!
//! Split by responsibility rather than relocated wholesale:
//! * `handle_update` / `handle_update_force` — the run, start to finish;
//! * `update_all_collections` / `update_collection` — per-collection walking
//!   and document diffing;
//! * `report_collection_deltas` and the snapshot sidecar — what changed, and
//!   the one signal that survives a cascading unregister or a quarantine;
//! * `housekeeping`, `apply_conventions`, `bootstrap_code_index` — the setup a
//!   run does before it indexes anything.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::core::ops::handle_embed;
use crate::metrics::dispatch_timing::{self as timing, Phase};

use rusqlite::Connection;

use crate::code::indexing::walker::{WalkOptions, walk_files};
use crate::config::Config;
use crate::core::Context;
use crate::core::memory_sync::sync_memory_files;
use crate::domain::frontmatter::{ParsedDocument, parse_frontmatter};
use crate::domain::{Collection, Document, UpdateResult};
use crate::error::{Error, Result};
use crate::store::evolution::RelationshipType;
use crate::store::{collections, documents, evolution, memory};
use std::collections::{HashMap, HashSet};

/// Run `body` inside a BEGIN IMMEDIATE / COMMIT transaction.
/// On error, ROLLBACK is attempted and logged if it also fails.
pub(crate) fn with_transaction<T>(
    conn: &Connection,
    body: impl FnOnce() -> Result<T>,
) -> Result<T> {
    documents::begin_transaction(conn)?;
    match body() {
        Ok(val) => {
            documents::commit_transaction(conn)?;
            Ok(val)
        }
        Err(e) => {
            if let Err(rb_err) = documents::rollback_transaction(conn) {
                tracing::error!(
                    rollback_error = %rb_err,
                    original_error = %e,
                    "ROLLBACK failed after transaction error"
                );
            }
            Err(e)
        }
    }
}
/// Create and populate the code index. Non-fatal: logs warnings on failure.
pub(crate) fn bootstrap_code_index(root: &Path) {
    let index_path = root.join(".mdkb/code.sqlite");
    match crate::code::indexing::IndexFacade::open_or_create(&index_path) {
        Ok(mut facade) => match facade.index_directory(root) {
            Ok(stats) => {
                eprintln!(
                    "Code index: {} files, {} symbols",
                    stats.files_indexed, stats.symbols_indexed,
                );
            }
            Err(e) => eprintln!("Warning: code indexing failed: {e}"),
        },
        Err(e) => eprintln!("Warning: could not create code index: {e}"),
    }
    crate::llm::release_cached_service();
}
/// What one `mdkb update` was asked to do.
///
/// A routed update is parsed in one process and executed in another, so the
/// arguments have to survive a socket. They did not: the daemon took the method
/// name and dropped the params, so `--force` was accepted and ignored and
/// `mdkb update one.md` reindexed the whole tree — both reporting success.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct UpdateRequest {
    /// Reindex only these paths, relative to the store root. Empty means the
    /// whole tree, which is also the only run that indexes sessions — a
    /// targeted update is about named files, and sessions have no path the
    /// caller could have named.
    #[serde(default)]
    pub files: Vec<String>,
    /// Reindex documents whose mtime has not moved. Needed when what changed is
    /// the configuration rather than the files.
    #[serde(default)]
    pub force: bool,
}

/// What one `mdkb update` did, phase by phase.
///
/// The daemon returns this rather than pre-rendered text so the CLI can honour
/// `--format`: text formatted inside the daemon is text the caller cannot ask
/// for as JSON.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct UpdateOutcome {
    /// The document phase, which is the only one that must succeed.
    pub docs: UpdateResult,
    /// The code phase. `None` when the code index was unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<crate::code::indexing::types::IndexStats>,
    /// Why the code phase failed, when it did.
    ///
    /// Carried rather than logged: the process that has to report it is not the
    /// one that ran it, and a warning printed into the daemon's log is a
    /// warning the user never sees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_error: Option<String>,
    /// The session phase, when it ran and did something.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<UpdateResult>,
}

impl UpdateRequest {
    /// Is this run scoped to named files?
    ///
    /// One question, one answer: the same predicate picks the document handler
    /// and decides that sessions are skipped, and the CLI and the daemon both
    /// ask it rather than each re-deriving "targeted" from `files`.
    pub fn is_targeted(&self) -> bool {
        !self.files.is_empty()
    }
}

/// Should this code-index result be reported at all?
///
/// A whole-tree update always reports its numbers — "0 files indexed" is real
/// information when you asked for everything. A targeted run that touched no
/// source file has nothing to say, and an empty code block after
/// `mdkb update notes.md` is noise. Shared so the routed and in-process runs
/// cannot disagree about when the block appears.
pub fn report_code_stats(
    targeted: bool,
    stats: crate::code::indexing::types::IndexStats,
) -> Option<crate::code::indexing::types::IndexStats> {
    if targeted && stats.files_indexed == 0 {
        None
    } else {
        Some(stats)
    }
}

/// The document phase of an update: the whole tree, or just the named files.
///
/// Both the in-process CLI and the daemon go through here, so a routed update
/// and a direct one cannot disagree about what `--force` and a file list mean.
pub fn update_documents(
    ctx: &Context,
    root: impl AsRef<Path>,
    request: &UpdateRequest,
) -> Result<UpdateResult> {
    if request.is_targeted() {
        handle_update_files_force(ctx, root, &request.files, request.force)
    } else {
        handle_update_force(ctx, root, request.force)
    }
}

/// [`update_documents`] without the closing integrity probe, for a caller that
/// probes after releasing the store ([`crate::core::run_mutation`]).
pub fn update_documents_unverified(
    ctx: &Context,
    root: impl AsRef<Path>,
    request: &UpdateRequest,
) -> Result<UpdateResult> {
    if request.is_targeted() {
        run_files_update(ctx, root.as_ref(), &request.files, request.force)
    } else {
        run_document_update(ctx, root.as_ref(), request.force)
    }
}

/// Handle `mdkb update` command - differential reindex.
///
/// Wraps all collection updates in a single transaction to ensure atomicity.
/// If any operation fails, the entire update is rolled back.
pub fn handle_update(ctx: &Context, root: impl AsRef<Path>) -> Result<UpdateResult> {
    handle_update_force(ctx, root, false)
}
/// Remove vestigial artifacts from earlier mdkb versions and warn on dead config
/// keys. Best-effort: a failed delete is logged, never fatal to `update`.
///
/// - `.mdkb/mdkb.sqlite` — a 0-byte orphan (never opened; deleted only when empty
///   so a future real DB at that path is never clobbered).
/// - `.mdkb/code-index/` — legacy tantivy index dir, superseded by `code.sqlite`.
/// - `.mdkb/reindex-queue.jsonl` — the file-based reindex queue; the daemon now
///   uses an in-process channel, so it has no writer.
/// - keys in `config.toml` that no field of `Config` reads — a typo, or a knob
///   a release removed, is ignored on load, so it is named here instead.
///
/// Runs against `.mdkb/` itself, not the namespaced store: every artifact listed
/// here is a legacy of the project-level store, and a namespace never had them
/// (see the module docs of `core::code` for why the code index is shared too).
fn housekeeping(root: &Path) {
    let mdkb_dir = root.join(".mdkb");

    // 0-byte orphan mdkb.sqlite (never delete a non-empty file at that path).
    let orphan = mdkb_dir.join("mdkb.sqlite");
    if orphan.metadata().map(|m| m.len() == 0).unwrap_or(false) {
        if let Err(e) = std::fs::remove_file(&orphan) {
            tracing::warn!("housekeeping: failed to remove orphan mdkb.sqlite: {e}");
        }
    }

    // Legacy tantivy code-index directory.
    let legacy_index = mdkb_dir.join("code-index");
    if legacy_index.is_dir() {
        if let Err(e) = std::fs::remove_dir_all(&legacy_index) {
            tracing::warn!("housekeeping: failed to remove legacy code-index dir: {e}");
        }
    }

    // Writer-less reindex queue.
    let queue = mdkb_dir.join("reindex-queue.jsonl");
    if queue.exists() {
        if let Err(e) = std::fs::remove_file(&queue) {
            tracing::warn!("housekeeping: failed to remove stale reindex-queue.jsonl: {e}");
        }
    }

    // Warn (do not silently accept) keys nothing reads, one line per key so
    // each names the setting the user has to look at.
    let config_path = mdkb_dir.join("config.toml");
    if let Ok(raw) = std::fs::read_to_string(&config_path) {
        for key in unwarned_keys(&config_path, crate::config::unknown_keys(&raw)) {
            tracing::warn!("config.toml: unknown key `{key}` ignored");
        }
    }
}

/// Keep only the keys not yet warned about for this `config.toml` in this
/// process. `housekeeping` runs on every update pass of a long-lived daemon,
/// so without this the same line is logged once per pass, forever.
fn unwarned_keys(config_path: &Path, keys: Vec<String>) -> Vec<String> {
    static WARNED: std::sync::LazyLock<std::sync::Mutex<HashSet<(PathBuf, String)>>> =
        std::sync::LazyLock::new(Default::default);
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    keys.into_iter()
        .filter(|key| warned.insert((config_path.to_path_buf(), key.clone())))
        .collect()
}

/// Like [`handle_update`], but `force` reindexes every file regardless of mtime.
pub fn handle_update_force(
    ctx: &Context,
    root: impl AsRef<Path>,
    force: bool,
) -> Result<UpdateResult> {
    let result = run_document_update(ctx, root.as_ref(), force)?;
    crate::store::heal::verify_and_mark_throttled(&ctx.db_path)?;
    Ok(result)
}

/// [`handle_update`] without the closing integrity probe, for a caller that
/// runs the probe itself once it has released the store (the daemon watcher:
/// see [`crate::core::run_mutation_verify_after_release`]).
pub fn handle_update_unverified(ctx: &Context, root: impl AsRef<Path>) -> Result<UpdateResult> {
    run_document_update_mode(ctx, root.as_ref(), false, true, true)
}

fn run_document_update(ctx: &Context, root: &Path, force: bool) -> Result<UpdateResult> {
    run_document_update_mode(ctx, root, force, false, true)
}

fn run_document_update_mode(
    ctx: &Context,
    root: &Path,
    force: bool,
    watcher: bool,
    embed_inline: bool,
) -> Result<UpdateResult> {
    timing::begin(Phase::LockWait);
    let _mutation_guard = crate::store::mutation_lock::acquire(&ctx.db_path, "update")?;
    timing::begin(Phase::Work);
    crate::store::heal::invalidate_marker(&ctx.db_path);

    // Remove vestigial artifacts / warn on dead config before indexing.
    housekeeping(root);

    // Detect and register convention-based collections before processing
    let pattern_upgrades = apply_conventions(ctx, root)?;

    let config = Config::load_for_repo(&ctx.config_path)?;

    if config.code.enabled {
        let index_path = root.join(".mdkb/code.sqlite");
        if !index_path.exists() {
            bootstrap_code_index(root);
        }
    }

    // Read the per-collection document counts BEFORE indexing, so a collection
    // that has since been unregistered can still be named. `documents` keeps its
    // rows when a registration disappears, which is the only trace left of a
    // collection that autoheal (or anything else) dropped.
    let before = documents_per_collection(&ctx.conn).unwrap_or_default();

    let mut result = UpdateResult {
        pattern_upgrades,
        ..UpdateResult::default()
    };

    // Read BEFORE indexing: a commit landing mid-run leaves the index older
    // than the commit recorded for it, which reads as stale, never as fresh.
    let head = crate::git::head_commit(root);

    let mut skipped_missing = false;
    with_transaction(&ctx.conn, || {
        // Inside the transaction: the sidecar snapshot is written only after a
        // successful run, so a prune that outlived a failed update would be
        // reported as a vanished collection by the next one.
        prune_vanished_convention_collections(ctx, root, &mut result)?;
        let collections = collections::list_collections(&ctx.conn)?;
        skipped_missing = update_all_collections(
            ctx,
            root,
            &config,
            &collections,
            force,
            &mut result,
            watcher,
        )?;
        // Frontmatter edges are rebuilt here, after every collection, rather
        // than per document: the allowlist lives in config and can change with
        // no file changing, and the per-document path skips a file whose mtime
        // has not moved. Same transaction, so a failed update leaves neither
        // the documents nor the graph half-written.
        if config.graph.enabled {
            // Identities first: `detect_relation_keys` and every reference
            // resolution below score against what documents declare, so a key
            // added to `identity_keys` has to be on the table before either
            // reads it.
            extract_identities_pass(&ctx.conn, &config.graph)?;
            // Detected AFTER indexing, so the identities written this run are
            // available to resolve against.
            let relations = detect_persist_and_resolve_relations(&ctx.conn, &config.graph);
            extract_edges_pass(&ctx.conn, &relations, None)?;
            // The store has been able to find these since v29 and nothing
            // asked. Resolution stays deterministic, so this is a repository
            // defect rather than an index failure — and the author is the only
            // one who can say which claimant was meant.
            result.contested_identities = crate::store::graph::alias_collisions(&ctx.conn)
                .unwrap_or_default()
                .into_iter()
                .map(|c| format!("{}: {} documents claim it", c.alias, c.doc_ids.len()))
                .collect();
        }
        // Reclaim content rows stranded by prior updates/removes (and the
        // pre-fix backlog). No-op once the table is clean.
        documents::gc_orphaned_content(&ctx.conn)?;
        Ok(())
    })?;

    // Whole-tree runs only: a targeted `--files` run does not make the tree
    // match HEAD. A run that reported errors leaves the previous record, which
    // is older and so can only understate freshness.
    if result.errors.is_empty() && !skipped_missing {
        if let Err(e) = crate::store::index_head::record(
            &ctx.conn,
            head.as_deref(),
            chrono::Utc::now().timestamp(),
        ) {
            tracing::warn!("could not record the indexed commit: {e}");
        }
    }

    // Reconcile the markdown projection with the DB (source of truth): backfill
    // files for DB-only entries, archive entries whose file was deleted.
    match sync_memory_files(ctx) {
        Ok(s) => {
            result.memory_embeddings_backfilled = s.embeddings_backfilled;
            result.memory_files_projected = s.projected;
            result.memory_files_imported = s.imported;
            result.memory_files_adopted = s.adopted;
            result.memory_sync_conflicts = s.conflicts;
            result.memory_entries_revived = s.revived;
            result.memory_files_quarantined = s.quarantined;
            result.memory_entries_archived = s.archived;
            result.memory_entries_archive_skipped = s.archive_skipped;
            result.memory_gitignore_shadowed = s.gitignore_shadowed;
        }
        Err(e) => tracing::warn!("memory file sync failed: {e}"),
    }

    // Reclaim what expiry only ever hid. An entry past its `expires_at` has
    // been filtered out of every read since it lapsed, but stayed `active` and
    // kept its file, so the store grew with rows nothing would serve. Runs
    // after the sync so a projection this moves is not one the sync just
    // reconciled. Failure is logged, never fatal — the rows keep being
    // filtered either way.
    match memory::archive_expired(&ctx.conn, chrono::Utc::now().timestamp()) {
        Ok(ids) => {
            crate::store::memory_file::dispose_projections(&ctx.conn, &ids);
            result.memory_entries_expired = ids.len();
        }
        Err(e) => tracing::warn!("expired-entry sweep failed: {e}"),
    }

    // Auto-embed changed documents (scoped: docs yes, claude_sessions no) so
    // hybrid search never silently degrades to BM25. Off via
    // `[search] auto_embed_docs = false`. Runs after commit; failure (e.g. cold
    // model) is logged, never fatal.
    if embed_inline && config.search.auto_embed_docs {
        match handle_embed(ctx, None) {
            Ok(r) => result.doc_embeddings_generated = r.generated,
            Err(e) => tracing::warn!("auto-embed on update failed: {e}"),
        }
    }

    report_collection_deltas(ctx, &before, &mut result);

    Ok(result)
}
/// Sidecar listing the collections registered at the end of the last successful
/// update, keyed to document counts.
///
/// It lives OUTSIDE `index.sqlite` on purpose, and that is the whole point.
/// Neither surviving trace inside the database works:
/// * `documents.collection` has `ON DELETE CASCADE` onto `collections(name)`,
///   so unregistering a collection erases its documents in the same statement;
/// * an autoheal quarantine rebuilds the file empty, so both tables are gone
///   together.
///
/// A file the database cannot cascade over is therefore the only thing that can
/// answer "was this collection here last time?". It is advisory: a missing or
/// unreadable snapshot degrades to "no previous run known", never to an error.
fn collections_snapshot_path(ctx: &Context) -> PathBuf {
    ctx.db_path
        .parent()
        .unwrap_or(Path::new("."))
        .join("collections.snapshot.json")
}
pub(crate) fn read_collections_snapshot(ctx: &Context) -> Option<BTreeMap<String, usize>> {
    std::fs::read_to_string(collections_snapshot_path(ctx))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}
fn write_collections_snapshot(ctx: &Context, counts: &BTreeMap<String, usize>) {
    if let Ok(json) = serde_json::to_string_pretty(counts) {
        let _ = std::fs::write(collections_snapshot_path(ctx), json);
    }
}
/// Documents currently indexed, keyed by collection name.
fn documents_per_collection(conn: &Connection) -> Result<BTreeMap<String, usize>> {
    let mut stmt = conn.prepare(
        "SELECT collection, COUNT(*) FROM documents WHERE status != 'archived' GROUP BY collection",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}
/// Fill in the per-collection counts and the two loss signals.
///
/// Story 011-9a41: a collection of 2307 documents disappeared and `mdkb update`
/// printed "Docs: 3 indexed (3 new, 0 changed)" and exited 0 — output a healthy
/// store produces too. Recovery was `mdkb collection add map map && mdkb update`,
/// found by accident several runs later when a spot-check query failed.
///
/// A vanished collection is put in `errors` as well as its own field: a caller
/// that only checks `errors` (every hook and the MCP layer) would otherwise keep
/// treating the run as clean, which is the failure being fixed rather than a
/// second copy of it.
fn report_collection_deltas(
    ctx: &Context,
    before: &BTreeMap<String, usize>,
    result: &mut UpdateResult,
) {
    let registered = collections::list_collections(&ctx.conn).unwrap_or_default();
    let after = documents_per_collection(&ctx.conn).unwrap_or_default();

    result.collections = registered
        .iter()
        .map(|c| crate::domain::CollectionDelta {
            name: c.name.clone(),
            documents: after.get(&c.name).copied().unwrap_or(0),
            previous: before.get(&c.name).copied(),
        })
        .collect();

    // Held documents at the end of some previous run and is not registered now.
    // The in-DB counts from the start of THIS run are unioned with the sidecar
    // because each covers what the other cannot: the sidecar survives a cascade
    // and a quarantine, while the live counts cover a store whose snapshot was
    // never written (an upgrade, a hand-deleted sidecar).
    let mut previous = read_collections_snapshot(ctx).unwrap_or_default();
    for (name, count) in before {
        let slot = previous.entry(name.clone()).or_insert(0);
        *slot = (*slot).max(*count);
    }

    let names: std::collections::HashSet<&str> =
        registered.iter().map(|c| c.name.as_str()).collect();
    for (name, count) in &previous {
        let pruned = result.collections_pruned.contains(name);
        if *count > 0 && !names.contains(name.as_str()) && !pruned {
            result.collections_vanished.push(name.clone());
            result.errors.push(format!(
                "collection `{name}` held {count} document(s) before this run and is no longer \
                 registered — nothing re-registers it; restore with `mdkb collection add {name} \
                 <path> && mdkb update`, and check `mdkb status` for a quarantine that wiped it"
            ));
        }
    }

    result.no_collections_registered = registered.is_empty();
    if result.no_collections_registered {
        result.errors.push(
            "no document collection is registered — this run indexed nothing. Register one with \
             `mdkb collection add <name> <path>`."
                .to_string(),
        );
    }

    // Record what this run ended with, for the next run to compare against.
    // Vanished collections are deliberately NOT carried forward: once reported,
    // a deliberate `mdkb collection rm` must stop warning, or the message
    // becomes permanent and gets ignored — which is how the original loss went
    // unnoticed in the first place.
    // A registered but empty collection is not a suspended watcher. Keep its
    // zero count so restart recovery can distinguish these two cases.
    let counts = result
        .collections
        .iter()
        .map(|collection| (collection.name.clone(), collection.documents))
        .collect();
    write_collections_snapshot(ctx, &counts);
}
/// Detect and register convention-based collections.
pub(crate) fn apply_conventions(ctx: &Context, root: &Path) -> Result<Vec<String>> {
    let config = crate::config::Config::load_for_repo(&ctx.config_path)?;
    if !config.conventions.enabled {
        return Ok(Vec::new());
    }

    let existing = collections::list_collections(&ctx.conn)?;

    // Correct a pattern mdkb itself wrote and has since improved, before
    // proposing anything new. Skip-by-name means a store that already holds
    // the collection would otherwise never receive the fix — that is the
    // whole defect, and `source = convention` is what makes the correction
    // mdkb's own output rather than an override of somebody's choice.
    let mut upgraded = Vec::new();
    for upgrade in crate::domain::conventions::detect_pattern_upgrades(&existing) {
        let Some(current) = existing.iter().find(|c| c.name == upgrade.name) else {
            continue;
        };
        let corrected = Collection {
            pattern: upgrade.to.clone(),
            ..current.clone()
        };
        collections::add_collection(&ctx.conn, &corrected)?;
        tracing::info!(
            "Upgraded collection '{}' pattern {} -> {}",
            upgrade.name,
            upgrade.from,
            upgrade.to
        );
        upgraded.push(format!(
            "{}: '{}' -> '{}'",
            upgrade.name, upgrade.from, upgrade.to
        ));
    }

    let existing = if upgraded.is_empty() {
        existing
    } else {
        collections::list_collections(&ctx.conn)?
    };
    let proposals = crate::domain::conventions::detect_conventions(root, &existing);

    for proposal in &proposals {
        let coll = crate::domain::conventions::proposal_to_collection(proposal);
        collections::add_collection(&ctx.conn, &coll)?;
        tracing::info!("Auto-detected collection: {} ({})", coll.name, coll.path);
    }

    Ok(upgraded)
}
/// Unregister auto-detected collections whose directory no longer exists, which
/// cascades to their documents.
///
/// Without this, `update_collection` reports the missing path and moves on, so
/// the documents of a deleted directory stay searchable and recall keeps
/// injecting them (story 214-1b93). A collection qualifies only when mdkb
/// registered it (`source = convention`) AND it still sits on its built-in
/// convention path: a hand-repointed one, or one on an unmounted volume, is
/// the user's. An unreadable path (`try_exists` error) is unknown, never
/// absent. When every convention collection of a store with several would go
/// at once, nothing is pruned: that looks like a missing mount, not deletions.
fn prune_vanished_convention_collections(
    ctx: &Context,
    root: &Path,
    result: &mut UpdateResult,
) -> Result<()> {
    let convention: Vec<Collection> = collections::list_collections(&ctx.conn)?
        .into_iter()
        .filter(|c| {
            // `_root` is the repo root itself: it never vanishes, so counting it
            // would keep the guard below from ever firing in a repo with a README.
            c.name != "_root"
                && c.source == crate::domain::COLLECTION_SOURCE_CONVENTION
                && crate::domain::conventions::is_builtin_convention_path(&c.name, &c.path)
        })
        .collect();
    let vanished: Vec<Collection> = convention
        .iter()
        .filter(|c| matches!(root.join(&c.path).try_exists(), Ok(false)))
        .cloned()
        .collect();
    if vanished.len() > 1 && vanished.len() == convention.len() {
        result.errors.push(format!(
            "every convention collection ({}) has a missing directory; none pruned — \
             check for an unmounted volume, or run `mdkb collection rm <name>` for a \
             directory deleted on purpose",
            vanished
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        return Ok(());
    }
    for coll in vanished {
        if collections::remove_collection(&ctx.conn, &coll.name)? {
            tracing::info!(
                "Pruned collection '{}': {} no longer exists",
                coll.name,
                coll.path
            );
            result.collections_pruned.push(coll.name);
        }
    }
    Ok(())
}
/// Update all collections within a transaction.
fn update_all_collections(
    ctx: &Context,
    root: &Path,
    config: &Config,
    collections: &[Collection],
    force: bool,
    result: &mut UpdateResult,
    watcher: bool,
) -> Result<bool> {
    let mut skipped_missing = false;
    for coll in collections {
        let base = root.join(&coll.path);
        if watcher
            && matches!(std::fs::metadata(&base), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            // A missing mount is not proof that stored documents were deleted.
            // Keep registration and rows; delivered files resume indexing if it
            // returns. Only this consumed recovery reports the absence: it must
            // not retain the entire repository for another cooldown retry.
            tracing::warn!(collection = %coll.name, path = %base.display(),
                "Watcher collection path missing; dropped from retry work; delivered documents resume indexing when it returns");
            skipped_missing = true;
            continue;
        }
        update_collection(ctx, root, config, coll, collections, force, result)?;
    }
    Ok(skipped_missing)
}

/// A collection registered on a directory strictly inside `outer`'s, paired
/// with its compiled pattern.
///
/// One file belongs to one collection: the most specific path wins. Without
/// this the `_root` convention — `**/*.md` from the project root — would index
/// every document `docs/` already holds a second time, and each would appear
/// twice in every search result. That is the regression that made `_root`
/// non-recursive in the first place; the rule replaces the workaround, so a
/// fresh project indexes its whole tree (issue #8) and a hand-registered
/// `mdkb collection add notes notes/` no longer duplicates into `_root`
/// either.
///
/// Equal paths do not qualify. Two collections deliberately registered on the
/// same directory with different patterns are the user's own arrangement, and
/// neither of them is the more specific one.
struct NarrowerCollection {
    base: PathBuf,
    matcher: globset::GlobMatcher,
}

fn narrower_collections(
    root: &Path,
    outer: &Collection,
    all: &[Collection],
) -> Vec<NarrowerCollection> {
    let outer_base = root.join(&outer.path);
    all.iter()
        .filter(|other| other.name != outer.name)
        .filter_map(|other| {
            let base = root.join(&other.path);
            // Strictly inside: a path equal to the outer one is not narrower.
            if base == outer_base || !base.starts_with(&outer_base) {
                return None;
            }
            let matcher = compile_collection_matcher(&other.pattern).ok()?;
            Some(NarrowerCollection { base, matcher })
        })
        .collect()
}

/// Whether `path` is already claimed by a collection rooted deeper than the one
/// currently walking.
fn claimed_by_a_narrower_collection(path: &Path, narrower: &[NarrowerCollection]) -> bool {
    narrower.iter().any(|other| {
        path.strip_prefix(&other.base)
            .is_ok_and(|rel| other.matcher.is_match(crate::domain::rel_key(rel)))
    })
}
/// Update a single collection by scanning for file changes.
fn update_collection(
    ctx: &Context,
    root: &Path,
    config: &Config,
    collection: &Collection,
    all_collections: &[Collection],
    force: bool,
    result: &mut UpdateResult,
) -> Result<()> {
    if crate::store::external::source(&collection.name).is_some() {
        return Ok(());
    }
    let base_path = root.join(&collection.path);

    if !base_path.exists() {
        result.errors.push(format!(
            "Collection '{}' path does not exist: {}",
            collection.name,
            base_path.display()
        ));
        return Ok(());
    }

    // Validate path stays within root to prevent path traversal (fixes P2-SEC-001).
    // System-managed collections (e.g. claude_sessions) are allowed outside root.
    if collection.source != crate::domain::COLLECTION_SOURCE_SESSIONS {
        let canonical_root = root
            .canonicalize()
            .map_err(|e| Error::other(format!("Failed to canonicalize root path: {}", e)))?;
        let canonical_base = base_path.canonicalize().map_err(|e| {
            Error::other(format!(
                "Failed to canonicalize collection path '{}': {}",
                base_path.display(),
                e
            ))
        })?;

        if !canonical_base.starts_with(&canonical_root) {
            return Err(Error::other(format!(
                "Collection path '{}' escapes root directory (path traversal blocked)",
                collection.path
            )));
        }
    }

    // Build glob matcher (POSIX separator semantics — see compile_collection_matcher)
    let glob = compile_collection_matcher(&collection.pattern).map_err(|e| {
        Error::other(format!(
            "Invalid glob pattern '{}': {}",
            collection.pattern, e
        ))
    })?;

    // Get existing documents for this collection — prefetch to avoid N+1 queries
    // Resolved once per collection rather than per file. Under `manual` and
    // `semi` this is just the allowlist and costs nothing.
    let relations = effective_relations_for(&ctx.conn, &config.graph);
    let existing_docs = documents::list_documents(&ctx.conn, &collection.name)?;
    let mut existing_by_path: HashMap<String, Document> = existing_docs
        .into_iter()
        .map(|d| (d.relative_path.clone(), d))
        .collect();
    let mut existing_paths: HashSet<String> = existing_by_path.keys().cloned().collect();

    // Walk directory through the unified walker. When
    // `indexing.respect_gitignore` is false (the historical default), stories/,
    // plans/ and other gitignored collections keep being indexed and
    // `.mdkbignore` acts as the opt-in exclusion file.
    let ignore_patterns: Vec<String> = DOC_WALKER_DEFAULT_EXCLUDES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let narrower = narrower_collections(root, collection, all_collections);
    let discovered = walk_files(
        WalkOptions {
            root: &base_path,
            ignore_patterns: &ignore_patterns,
            respect_gitignore: config.indexing.respect_gitignore,
        },
        |path| {
            // Accept any file whose path relative to base_path matches the
            // collection's glob pattern and that no collection rooted deeper
            // already owns.
            match path.strip_prefix(&base_path) {
                Ok(rel) => {
                    glob.is_match(crate::domain::rel_key(rel))
                        && !claimed_by_a_narrower_collection(path, &narrower)
                }
                Err(_) => false,
            }
        },
    );

    for path in discovered {
        let relative = match path.strip_prefix(&base_path) {
            Ok(rel) => crate::domain::rel_key(rel),
            Err(_) => continue,
        };

        // Remove from existing set (to track deletions)
        existing_paths.remove(&relative);

        // Check if document exists (from prefetched map)
        let existing_doc = existing_by_path.remove(&relative);

        index_single_file(
            SingleFileInput {
                ctx,
                collection_name: &collection.name,
                abs_path: &path,
                relative,
                existing_doc: existing_doc.as_ref(),
                display_name: &path.display().to_string(),
                graph_cfg: &config.graph,
                relations: &relations,
                force,
            },
            result,
        );
    }

    // Remove documents for deleted files (remaining in prefetched map)
    for deleted_path in existing_paths {
        if let Some(doc) = existing_by_path.get(&deleted_path) {
            match documents::delete_document(&ctx.conn, doc.id) {
                Ok(true) => result.removed += 1,
                Ok(false) => {}
                Err(e) => {
                    result
                        .errors
                        .push(format!("Failed to remove {}: {}", deleted_path, e));
                }
            }
        }
    }

    Ok(())
}
/// Handle `mdkb update --files <paths>` — reindex only the specified files.
///
/// Resolves each path (absolute or relative to root) against registered collections.
/// Files that don't belong to any collection are silently skipped.
pub fn handle_update_files(
    ctx: &Context,
    root: impl AsRef<Path>,
    files: &[String],
) -> Result<UpdateResult> {
    handle_update_files_force(ctx, root, files, false)
}
/// Like [`handle_update_files`], but `force` reindexes the files regardless of mtime.
pub fn handle_update_files_force(
    ctx: &Context,
    root: impl AsRef<Path>,
    files: &[String],
    force: bool,
) -> Result<UpdateResult> {
    let result = run_files_update(ctx, root.as_ref(), files, force)?;
    crate::store::heal::verify_and_mark_throttled(&ctx.db_path)?;
    Ok(result)
}

fn run_files_update(
    ctx: &Context,
    root: &Path,
    files: &[String],
    force: bool,
) -> Result<UpdateResult> {
    run_files_update_mode(ctx, root, files, force, false)
}

/// Known watcher paths only: force fresh bytes even for same-second saves,
/// remove vanished documents, and leave integrity verification to the caller
/// after it releases the context slot. No directory or memory-projection walk.
pub(crate) fn handle_watcher_files_unverified(
    ctx: &Context,
    root: &Path,
    files: &[String],
) -> Result<UpdateResult> {
    run_files_update_mode(ctx, root, files, true, true)
}

/// The daemon computes document vectors after releasing the repository slot.
pub(crate) fn watcher_scan(ctx: &Context, root: &Path) -> Result<UpdateResult> {
    run_document_update_mode(ctx, root, false, true, false)
}

fn run_files_update_mode(
    ctx: &Context,
    root: &Path,
    files: &[String],
    force: bool,
    delete_missing: bool,
) -> Result<UpdateResult> {
    let collections = collections::list_collections(&ctx.conn)?;
    let mut result = UpdateResult::default();

    if collections.is_empty() || files.is_empty() {
        return Ok(result);
    }

    timing::begin(Phase::LockWait);
    let _mutation_guard = crate::store::mutation_lock::acquire(&ctx.db_path, "update-files")?;
    timing::begin(Phase::Work);
    crate::store::heal::invalidate_marker(&ctx.db_path);

    let canonical_root = root
        .canonicalize()
        .map_err(|e| Error::other(format!("Failed to canonicalize root: {}", e)))?;

    // Build glob matchers with pre-computed canonical bases.
    // Filter out sessions collections (they live outside root and should not
    // be reachable via user-supplied file paths).
    let matchers: Vec<(&Collection, globset::GlobMatcher, PathBuf)> = collections
        .iter()
        .filter(|c| c.source != crate::domain::COLLECTION_SOURCE_SESSIONS)
        .filter(|c| crate::store::external::source(&c.name).is_none())
        .filter_map(|coll| match compile_collection_matcher(&coll.pattern) {
            Ok(matcher) => match root.join(&coll.path).canonicalize() {
                Ok(canonical_base) => Some((coll, matcher, canonical_base)),
                Err(e) if delete_missing && e.kind() == std::io::ErrorKind::NotFound => {
                    Some((coll, matcher, canonical_root.join(&coll.path)))
                }
                Err(e) => {
                    tracing::warn!(
                        collection = %coll.name,
                        path = %coll.path,
                        error = %e,
                        "Skipping collection: base path cannot be resolved"
                    );
                    result.errors.push(format!(
                        "Cannot resolve base path for collection '{}': {}",
                        coll.name, e
                    ));
                    None
                }
            },
            Err(e) => {
                tracing::warn!(
                    collection = %coll.name,
                    pattern = %coll.pattern,
                    error = %e,
                    "Skipping collection: invalid glob pattern"
                );
                result.errors.push(format!(
                    "Invalid glob pattern '{}' for collection '{}': {}",
                    coll.pattern, coll.name, e
                ));
                None
            }
        })
        .collect();

    let config = Config::load_for_repo(&ctx.config_path)?;
    let started_at = chrono::Utc::now().timestamp();
    with_transaction(&ctx.conn, || {
        // Under `auto` the key set is derived from the corpus, so it has to be
        // known before the first file is written. Derived ONCE per call, not
        // per file: this is the route the daemon watcher takes on every save.
        // DEFERRED (2026-09-21) — story 136 stores this aggregate at index
        // time; reading it will replace this scan on the watcher path.
        let relations = effective_relations_for(&ctx.conn, &config.graph);
        index_specified_files(
            SpecifiedFilesInput {
                ctx,
                canonical_root: &canonical_root,
                matchers: &matchers,
                files,
                graph_cfg: &config.graph,
                relations: &relations,
                force,
                delete_missing,
            },
            &mut result,
        )?;
        // Second pass, scoped to what this call just wrote. A new file can
        // carry a relation key no indexed document had, and the detection
        // above ran before that file existed in the store — so under `auto`
        // the first save would build a graph a full `update` disagrees with.
        if config.graph.enabled && config.graph.relations == crate::config::RelationMode::Auto {
            let relations = effective_relations_for(&ctx.conn, &config.graph);
            extract_edges_pass(&ctx.conn, &relations, Some(started_at))?;
        }
        Ok(())
    })?;
    Ok(result)
}
/// Build/dependency directories pruned by the document walker by default.
/// Applied as glob excludes through the unified walker; callers can extend
/// this via a `.mdkbignore` (when `respect_gitignore=false`) or `.gitignore`.
pub(crate) const DOC_WALKER_DEFAULT_EXCLUDES: &[&str] = &[
    "**/target/**",
    "**/node_modules/**",
    "**/.git/**",
    "**/vendor/**",
    "**/dist/**",
    "**/build/**",
    "**/__pycache__/**",
    "**/.tox/**",
    "**/.venv/**",
];
/// Compile a collection's glob pattern with POSIX-correct separator handling.
///
/// globset defaults to letting `*` cross `/`, so a non-recursive pattern like
/// `*.md` (the `_root` convention) would recursively swallow the whole tree and
/// duplicate every other collection's documents. `literal_separator(true)` stops
/// `*`/`?` from crossing `/` while `**` stays recursive — so `docs/**/*.md` is
/// unaffected and `*.md` matches only top-level files.
pub(crate) fn compile_collection_matcher(
    pattern: &str,
) -> std::result::Result<globset::GlobMatcher, globset::Error> {
    Ok(globset::GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()?
        .compile_matcher())
}
/// Index a single file within a transaction. Shared by `update_collection` and
/// `handle_update_files` to avoid duplicating the mtime/read/index/evolution pipeline.
///
/// `existing_doc` is the previously indexed version (if any). Pass `None` for new files.
/// All errors are soft — pushed to `result.errors` and the caller continues.
pub(crate) struct SingleFileInput<'a> {
    pub(crate) ctx: &'a Context,
    pub(crate) collection_name: &'a str,
    pub(crate) abs_path: &'a Path,
    pub(crate) relative: String,
    pub(crate) existing_doc: Option<&'a Document>,
    pub(crate) display_name: &'a str,
    pub(crate) graph_cfg: &'a crate::config::GraphConfig,
    /// The keys extraction uses this run — `graph_cfg.effective_relations`,
    /// already resolved. Passed in rather than computed here because under
    /// `relations = "auto"` it costs a corpus scan, and this runs per file.
    pub(crate) relations: &'a [String],
    pub(crate) force: bool,
}
pub(crate) fn index_single_file(input: SingleFileInput<'_>, result: &mut UpdateResult) {
    let SingleFileInput {
        ctx,
        collection_name,
        abs_path,
        relative,
        existing_doc,
        display_name,
        graph_cfg,
        relations,
        force,
    } = input;
    // Read file metadata for mtime
    let metadata = match std::fs::metadata(abs_path) {
        Ok(m) => m,
        Err(e) => {
            result.errors.push(format!(
                "Failed to read metadata for {}: {}",
                display_name, e
            ));
            return;
        }
    };

    let file_mtime = match metadata.modified() {
        Ok(t) => t
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or_else(|_| {
                tracing::warn!(file = %display_name, "mtime before epoch; forcing reindex");
                i64::MAX
            }),
        Err(e) => {
            tracing::warn!(
                file = %display_name,
                error = %e,
                "Cannot read mtime; forcing reindex"
            );
            i64::MAX
        }
    };

    // Check if document needs reindexing based on mtime (--force reprocesses all,
    // so config changes like graph relations reach already-indexed documents).
    let needs_index = match existing_doc {
        Some(_) if force => true,
        Some(doc) => file_mtime > doc.indexed_at,
        None => true,
    };

    if !needs_index {
        result.unchanged += 1;
        return;
    }

    // Read and index the file
    let content = match std::fs::read_to_string(abs_path) {
        Ok(c) => c,
        Err(e) => {
            result
                .errors
                .push(format!("Failed to read {}: {}", display_name, e));
            return;
        }
    };

    let parsed = parse_frontmatter(&content);

    // A block the parser refused is reported, never swallowed. The document
    // is still indexed — losing it entirely is worse than losing its
    // metadata — but the reader is told which file and which block, because
    // the alternative is what happened to 34 documents across the fleet:
    // their whole frontmatter gone and `update` printing no error at all.
    if let Some(why) = &parsed.frontmatter_error {
        result.errors.push(format!("{display_name}: {why}"));
    }

    let now = chrono::Utc::now().timestamp();

    let doc = Document {
        id: existing_doc.map(|d| d.id).unwrap_or(0),
        collection: collection_name.to_string(),
        relative_path: relative,
        hash: String::new(), // Will be computed by index_document
        title: parsed.title.clone(),
        metadata: parsed.frontmatter.clone(),
        file_modified_at: file_mtime,
        indexed_at: now,
        status: None,
    };

    match documents::index_document_in_tx(&ctx.conn, &doc, &content) {
        Ok(doc_id) => {
            if existing_doc.is_some() {
                result.updated += 1;
            } else {
                result.added += 1;
            }

            if has_evolution_refs(&parsed) {
                process_frontmatter_evolution(&ctx.conn, doc_id, collection_name, &parsed);
            }

            if graph_cfg.enabled {
                process_identities(&ctx.conn, doc_id, &parsed, graph_cfg);
                // Both kinds, because this is also the single-file path the
                // daemon watcher takes on every save, and that path runs in
                // its own transaction with no whole-corpus pass after it.
                // `extract_edges_pass` is a superset, not a rival pass: it
                // reaches the documents this loop SKIPPED, which is what makes
                // an allowlist change apply without `--force`. Both write the
                // same rows from the same data, so the overlap is idempotent.
                replace_frontmatter_edges(
                    &ctx.conn,
                    doc_id,
                    parsed.frontmatter.as_ref(),
                    relations,
                );
                process_wikilink_edges(&ctx.conn, doc_id, &parsed, graph_cfg);
            }
        }
        Err(e) => {
            result
                .errors
                .push(format!("Failed to index {}: {}", display_name, e));
        }
    }
}
/// What a targeted reindex is working on, bundled the way
/// [`SingleFileInput`] already bundles the per-file arguments.
pub(crate) struct SpecifiedFilesInput<'a> {
    pub(crate) ctx: &'a Context,
    pub(crate) canonical_root: &'a Path,
    pub(crate) matchers: &'a [(&'a Collection, globset::GlobMatcher, PathBuf)],
    pub(crate) files: &'a [String],
    pub(crate) graph_cfg: &'a crate::config::GraphConfig,
    /// The keys extraction uses this run, already resolved — see
    /// [`SingleFileInput::relations`].
    pub(crate) relations: &'a [String],
    pub(crate) force: bool,
    /// Watcher-only deletion semantics; CLI missing paths remain errors.
    pub(crate) delete_missing: bool,
}

/// Process each user-supplied file path within a transaction.
pub(crate) fn index_specified_files(
    input: SpecifiedFilesInput<'_>,
    result: &mut UpdateResult,
) -> Result<()> {
    let SpecifiedFilesInput {
        ctx,
        canonical_root,
        matchers,
        files,
        graph_cfg,
        relations,
        force,
        delete_missing,
    } = input;
    for file_arg in files {
        let file_path = PathBuf::from(file_arg);

        // Resolve to absolute path
        let abs_path = if file_path.is_absolute() {
            file_path
        } else {
            canonical_root.join(&file_path)
        };

        // Canonicalize once per file for security check + collection matching
        let mut missing = false;
        let canonical_file = match abs_path.canonicalize() {
            Ok(p) => p,
            Err(e) if delete_missing && e.kind() == std::io::ErrorKind::NotFound => {
                // Native watcher paths are absolute and have no traversal
                // components. Reject anything else rather than interpreting a
                // missing path through a symlink or a parent traversal.
                if abs_path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
                {
                    result
                        .errors
                        .push(format!("Invalid deleted watcher path: {file_arg}"));
                    continue;
                }
                missing = true;
                // Match the canonical root's representation on Windows too.
                canonical_root.join(
                    abs_path
                        .strip_prefix(crate::domain::canonicalize_plain(canonical_root)?)
                        .unwrap_or(&abs_path),
                )
            }
            Err(e) => {
                result
                    .errors
                    .push(format!("Cannot resolve '{}': {}", file_arg, e));
                continue;
            }
        };

        // Guard: file must resolve within root (path traversal protection, P2-SEC-001)
        if !canonical_file.starts_with(canonical_root) {
            result.errors.push(format!(
                "File '{}' escapes root directory (path traversal blocked)",
                file_arg
            ));
            continue;
        }

        if missing {
            // A vanished notification may name a directory. Delete only stored
            // paths below it, including collections rooted inside that subtree.
            for (collection, _, base) in matchers {
                let relative = if base.starts_with(&canonical_file) {
                    String::new()
                } else if let Ok(relative) = canonical_file.strip_prefix(base) {
                    crate::domain::rel_key(relative)
                } else {
                    continue;
                };
                result.removed += documents::delete_documents_by_path_prefix(
                    &ctx.conn,
                    &collection.name,
                    &relative,
                )?;
            }
            continue;
        }

        // Find which collection this file belongs to.
        //
        // The most specific base path wins, matching the rule the full walk
        // applies (`claimed_by_a_narrower_collection`). Taking the first match
        // instead would hand `docs/guide.md` to whichever of `docs` and the
        // repo-wide `_root` happened to be listed first, so `mdkb update
        // --files` and a full `mdkb update` could disagree about the same file
        // and index it under two collections over time.
        //
        // Two collections rooted at the same path are a misconfiguration that
        // depth cannot settle; the lower name wins so the answer is at least the
        // same on every run rather than following the listing order.
        let matched = matchers
            .iter()
            .filter_map(|(coll, matcher, canonical_base)| {
                let relative =
                    crate::domain::rel_key(canonical_file.strip_prefix(canonical_base).ok()?);

                matcher
                    .is_match(&relative)
                    .then(|| (canonical_base.as_os_str().len(), *coll, relative))
            })
            .max_by(|(a_len, a_coll, _), (b_len, b_coll, _)| {
                a_len.cmp(b_len).then_with(|| b_coll.name.cmp(&a_coll.name))
            })
            .map(|(_, coll, relative)| (coll, relative));

        let Some((collection, relative)) = matched else {
            continue;
        };

        // Look up existing document for mtime comparison
        let existing_doc = documents::get_document_by_path(&ctx.conn, &collection.name, &relative)?;

        index_single_file(
            SingleFileInput {
                ctx,
                collection_name: &collection.name,
                abs_path: &canonical_file,
                relative,
                existing_doc: existing_doc.as_ref(),
                display_name: file_arg,
                graph_cfg,
                relations,
                force,
            },
            result,
        );
    }
    Ok(())
}
/// Process evolution references from frontmatter after document indexing.
///
/// This is called during the indexing phase to automatically create evolution
/// relationships based on frontmatter fields like `supersedes`, `updates`, etc.
/// Invalid references (pointing to non-existent documents) are logged as warnings
/// but don't fail the indexing operation.
fn process_frontmatter_evolution(
    conn: &Connection,
    source_doc_id: i64,
    collection: &str,
    parsed: &ParsedDocument,
) {
    // Helper to resolve path to doc ID
    let resolve_path = |path: &str| -> Option<i64> {
        // First try the path as-is in the same collection
        if let Ok(Some(doc)) = documents::get_document_by_path(conn, collection, path) {
            return Some(doc.id);
        }
        // Try without leading "./" or "/"
        let clean_path = path.trim_start_matches("./").trim_start_matches('/');
        if clean_path != path {
            if let Ok(Some(doc)) = documents::get_document_by_path(conn, collection, clean_path) {
                return Some(doc.id);
            }
        }
        None
    };

    // Process supersedes
    for evo_ref in &parsed.supersedes {
        if let Some(target_id) = resolve_path(&evo_ref.path) {
            if let Err(e) = evolution::add_evolution(
                conn,
                source_doc_id,
                target_id,
                RelationshipType::Supersedes,
                None,
                evo_ref.reason.as_deref(),
            ) {
                tracing::warn!("Failed to add supersedes evolution: {e}");
            }
        } else {
            tracing::warn!(
                "Evolution: supersedes reference '{}' not found, skipping",
                evo_ref.path
            );
        }
    }

    // Process updates
    for evo_ref in &parsed.updates {
        if let Some(target_id) = resolve_path(&evo_ref.path) {
            if let Err(e) = evolution::add_evolution(
                conn,
                source_doc_id,
                target_id,
                RelationshipType::Updates,
                evo_ref.scope.as_deref(),
                evo_ref.reason.as_deref(),
            ) {
                tracing::warn!("Failed to add updates evolution: {e}");
            }
        } else {
            tracing::warn!(
                "Evolution: updates reference '{}' not found, skipping",
                evo_ref.path
            );
        }
    }

    // Process corrects
    for evo_ref in &parsed.corrects {
        if let Some(target_id) = resolve_path(&evo_ref.path) {
            if let Err(e) = evolution::add_evolution(
                conn,
                source_doc_id,
                target_id,
                RelationshipType::Corrects,
                None,
                evo_ref.reason.as_deref(),
            ) {
                tracing::warn!("Failed to add corrects evolution: {e}");
            }
        } else {
            tracing::warn!(
                "Evolution: corrects reference '{}' not found, skipping",
                evo_ref.path
            );
        }
    }

    // Process extends
    for evo_ref in &parsed.extends {
        if let Some(target_id) = resolve_path(&evo_ref.path) {
            if let Err(e) = evolution::add_evolution(
                conn,
                source_doc_id,
                target_id,
                RelationshipType::Extends,
                None,
                evo_ref.reason.as_deref(),
            ) {
                tracing::warn!("Failed to add extends evolution: {e}");
            }
        } else {
            tracing::warn!(
                "Evolution: extends reference '{}' not found, skipping",
                evo_ref.path
            );
        }
    }
}
/// Check if a parsed document has any evolution references.
fn has_evolution_refs(parsed: &ParsedDocument) -> bool {
    !parsed.supersedes.is_empty()
        || !parsed.updates.is_empty()
        || !parsed.corrects.is_empty()
        || !parsed.extends.is_empty()
}
/// Record the identities a freshly indexed document declares for itself.
///
/// Replace-wholesale, exactly like [`process_graph_edges`] and for a sharper
/// reason: these rows are what makes `person:alice` resolve, so a name the
/// author deleted would keep resolving forever if the old rows were left behind.
///
/// Best-effort per alias. A single bad row must not fail the document's index —
/// the same policy the edge pass uses.
pub(crate) fn process_identities(
    conn: &Connection,
    doc_id: i64,
    parsed: &ParsedDocument,
    cfg: &crate::config::GraphConfig,
) {
    use crate::store::graph;

    if let Err(e) = graph::delete_aliases_for_doc(conn, doc_id) {
        tracing::warn!("Graph: failed to clear identities for doc {doc_id}: {e}");
        return;
    }

    for key in &cfg.identity_keys {
        for alias in
            crate::domain::frontmatter::extract_relation_refs(parsed.frontmatter.as_ref(), key)
        {
            if let Err(e) = graph::add_alias(conn, doc_id, &alias, key) {
                tracing::warn!("Graph: failed to record identity '{alias}' ({key}): {e}");
            }
        }
    }
}

/// The keys extraction uses this run.
///
/// Under `relations = "auto"` this runs the detector over the corpus and
/// unions its output with the declared allowlist. Under `semi` and `manual`
/// the detector is not run here at all — those modes report it elsewhere, and
/// paying for a corpus scan on a path that will ignore the answer is waste.
///
/// A detector failure degrades to the declared allowlist rather than failing
/// the update: a graph missing the derived keys is recoverable, an update that
/// refuses to run is not.
/// Run detection, store what it measured, and return the keys to extract.
///
/// Only the full-update path calls this. Detection runs under `auto` AND
/// `semi` — `semi` does not extract the derived keys but it is the mode whose
/// whole purpose is to report them, and a report nobody measured is a guess.
/// `manual` measures nothing and clears the table: a stale row left behind by
/// an earlier `semi` run would keep being announced by a hook long after the
/// user said stop.
///
/// Best-effort on the write. A store that cannot record the measurement still
/// gets its edges.
pub(crate) fn detect_persist_and_resolve_relations(
    conn: &Connection,
    cfg: &crate::config::GraphConfig,
) -> Vec<String> {
    use crate::config::RelationMode;
    use crate::store::graph::{RelationCandidateRow, replace_relation_candidates};

    if cfg.relations == RelationMode::Manual {
        if let Err(e) = replace_relation_candidates(conn, &[]) {
            tracing::warn!("Graph: failed to clear relation candidates: {e}");
        }
        return cfg.frontmatter_relations.clone();
    }

    let found = match crate::core::graph::detect_relation_keys(conn, cfg) {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!("Graph: relation detection failed, using the declared allowlist: {e}");
            return cfg.frontmatter_relations.clone();
        }
    };
    let detected: Vec<String> = found.candidates.iter().map(|c| c.key.clone()).collect();
    let effective = cfg.effective_relations(&detected);

    let rows: Vec<RelationCandidateRow> = found
        .candidates
        .iter()
        .map(|c| RelationCandidateRow {
            key: c.key.clone(),
            hits: c.hits,
            total: c.total,
            extracted: effective.contains(&c.key),
        })
        .collect();
    if let Err(e) = replace_relation_candidates(conn, &rows) {
        tracing::warn!("Graph: failed to record relation candidates: {e}");
    }

    effective
}

pub(crate) fn effective_relations_for(
    conn: &Connection,
    cfg: &crate::config::GraphConfig,
) -> Vec<String> {
    if cfg.relations != crate::config::RelationMode::Auto {
        return cfg.frontmatter_relations.clone();
    }
    match crate::core::graph::detect_relation_keys(conn, cfg) {
        Ok(found) => {
            let detected: Vec<String> = found.candidates.into_iter().map(|c| c.key).collect();
            cfg.effective_relations(&detected)
        }
        Err(e) => {
            tracing::warn!("Graph: relation detection failed, using the declared allowlist: {e}");
            cfg.frontmatter_relations.clone()
        }
    }
}

/// Replace a document's frontmatter-derived edges from its parsed frontmatter.
///
/// Target refs are stored verbatim — a dangling target survives and starts
/// resolving once its document is indexed. Only `KIND_FRONTMATTER` rows are
/// touched; the document's wikilinks belong to
/// [`process_wikilink_edges`].
pub(crate) fn replace_frontmatter_edges(
    conn: &Connection,
    doc_id: i64,
    frontmatter: Option<&serde_json::Value>,
    relations: &[String],
) {
    use crate::store::graph;

    if let Err(e) = graph::delete_edges_for_source_kind(conn, doc_id, graph::KIND_FRONTMATTER) {
        tracing::warn!("Graph: failed to clear frontmatter edges for doc {doc_id}: {e}");
        return;
    }

    for key in relations {
        for target in crate::domain::frontmatter::extract_relation_refs(frontmatter, key) {
            if let Err(e) =
                graph::add_edge(conn, doc_id, &target, key, graph::KIND_FRONTMATTER, None)
            {
                tracing::warn!("Graph: failed to add frontmatter edge '{key}->{target}': {e}");
            }
        }
    }
}

/// Re-extract frontmatter edges for every current document, from the
/// frontmatter already in the store.
///
/// Decoupled from document indexing on purpose. The allowlist that decides
/// which keys become edges lives in config, so it can change with no file
/// changing — and `update` skips a file whose mtime has not moved. Before this
/// pass, widening `frontmatter_relations` silently did nothing until someone
/// thought to pass `--force`.
///
/// Reads `documents.metadata`, never the filesystem: one query over the table
/// rather than a re-read of every file. Body wikilinks are NOT here, because
/// they depend on content rather than on config — see
/// [`process_wikilink_edges`].
///
/// `since` scopes the pass to documents indexed at or after that timestamp.
/// The single-file route uses it: a brand-new file can introduce a relation
/// key that no indexed document carried yet, so detection has to run again
/// once the file is in the store — but re-extracting the whole corpus on every
/// save is not worth it.
pub(crate) fn extract_edges_pass(
    conn: &Connection,
    relations: &[String],
    since: Option<i64>,
) -> crate::error::Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id, metadata FROM documents
         WHERE (status = 'current' OR status IS NULL)
           AND (?1 IS NULL OR indexed_at >= ?1)",
    )?;
    let rows = stmt.query_map(rusqlite::params![since], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    for row in rows {
        let (doc_id, metadata) = row?;
        let frontmatter = metadata
            .as_deref()
            .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
            .filter(|v| !v.is_null());
        replace_frontmatter_edges(conn, doc_id, frontmatter.as_ref(), relations);
    }
    Ok(())
}

/// Rewrite every current document's declared identities from the CURRENT
/// `identity_keys`.
///
/// The same reason `extract_edges_pass` exists, for the other config-owned
/// allowlist. `identity_keys` lives in config and can change with no file
/// changing, and `update` skips a file whose mtime has not moved — so
/// `process_identities`, which only runs inside `index_single_file`, could
/// never see the change. Adding `uid` to `identity_keys` and running
/// `mdkb update` on an already-indexed store wrote no `uid` row at all: every
/// `uid:` reference stayed dangling, and under `relations = "auto"` the
/// detector scored the key at zero and declined to extract it — a setting that
/// silently did nothing until somebody happened to edit every file.
///
/// Reads `metadata` rather than re-parsing the file, exactly as the edge pass
/// does: the frontmatter is already in the index, and a pass that re-read the
/// tree would cost a full walk to answer a question the store can answer.
pub(crate) fn extract_identities_pass(
    conn: &Connection,
    cfg: &crate::config::GraphConfig,
) -> crate::error::Result<()> {
    use crate::store::graph;

    let mut stmt = conn.prepare(
        "SELECT id, metadata FROM documents WHERE (status = 'current' OR status IS NULL)",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    for row in rows {
        let (doc_id, metadata) = row?;
        let frontmatter = metadata
            .as_deref()
            .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok())
            .filter(|v| !v.is_null());
        // Clearing first is what makes a REMOVED key take effect: an identity
        // the author stopped declaring must stop resolving.
        if let Err(e) = graph::delete_aliases_for_doc(conn, doc_id) {
            tracing::warn!("Graph: failed to clear identities for doc {doc_id}: {e}");
            continue;
        }
        for key in &cfg.identity_keys {
            for alias in
                crate::domain::frontmatter::extract_relation_refs(frontmatter.as_ref(), key)
            {
                if let Err(e) = graph::add_alias(conn, doc_id, &alias, key) {
                    tracing::warn!("Graph: failed to record identity '{alias}' ({key}): {e}");
                }
            }
        }
    }
    Ok(())
}

/// Replace a freshly indexed document's body-derived wikilink edges.
///
/// Stays on the per-document path: a wikilink is in the body, so it can only
/// change when the file does. Only `KIND_WIKILINK` rows are touched.
pub(crate) fn process_wikilink_edges(
    conn: &Connection,
    doc_id: i64,
    parsed: &ParsedDocument,
    cfg: &crate::config::GraphConfig,
) {
    use crate::store::graph;

    if let Err(e) = graph::delete_edges_for_source_kind(conn, doc_id, graph::KIND_WIKILINK) {
        tracing::warn!("Graph: failed to clear wikilink edges for doc {doc_id}: {e}");
        return;
    }

    if cfg.include_wikilinks {
        for link in crate::domain::links::extract_wiki_links(&parsed.body) {
            if let Err(e) = graph::add_edge(
                conn,
                doc_id,
                &link.target,
                graph::RELATION_WIKILINK,
                graph::KIND_WIKILINK,
                None,
            ) {
                tracing::warn!(
                    "Graph: failed to add wikilink edge -> '{}': {e}",
                    link.target
                );
            }
        }
    }
}

#[cfg(test)]
mod housekeeping_tests {
    use super::*;

    #[test]
    fn housekeeping_warns_once_per_key_per_process() {
        // Catches: the unknown-key warning repeated on every update pass.
        let path = Path::new("/nonexistent/housekeeping_warns_once/config.toml");
        let keys = || vec!["a.b".to_string(), "c".to_string()];
        assert_eq!(unwarned_keys(path, keys()), keys());
        assert_eq!(unwarned_keys(path, keys()), [] as [String; 0]);
        // A new key on the same config still warns; the same key on another repo does too.
        assert_eq!(unwarned_keys(path, vec!["d".into()]), vec!["d".to_string()]);
        let other = Path::new("/nonexistent/housekeeping_warns_once_other/config.toml");
        assert_eq!(unwarned_keys(other, keys()), keys());
    }
}

#[cfg(test)]
mod critic_196_housekeeping_tests {
    use super::*;

    fn captured_logs(f: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
            type Writer = Buf;
            fn make_writer(&'a self) -> Buf {
                self.clone()
            }
        }
        let buf = Buf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(buf.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, f);
        let bytes = buf.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn housekeeping_logs_an_unknown_key_once_across_passes_on_a_real_config() {
        // Catches: housekeeping logging the unknown key on every pass because the
        // dedup is bypassed or keyed on something that changes per call.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".mdkb")).unwrap();
        std::fs::write(
            dir.path().join(".mdkb/config.toml"),
            "critic196_unknown_key = 1\n",
        )
        .unwrap();
        let logs = captured_logs(|| {
            housekeeping(dir.path());
            housekeeping(dir.path());
            housekeeping(dir.path());
        });
        assert_eq!(
            logs.matches("critic196_unknown_key").count(),
            1,
            "three passes must warn once; logs:\n{logs}"
        );
    }

    #[test]
    fn housekeeping_warns_again_for_the_same_key_in_another_repo() {
        // Catches: a process-wide dedup keyed on the key name alone, silencing the
        // warning for every repo after the first one the daemon sees.
        let write = |d: &std::path::Path| {
            std::fs::create_dir_all(d.join(".mdkb")).unwrap();
            std::fs::write(d.join(".mdkb/config.toml"), "critic196_other_key = 1\n").unwrap();
        };
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        write(a.path());
        write(b.path());
        let logs = captured_logs(|| {
            housekeeping(a.path());
            housekeeping(b.path());
        });
        assert_eq!(logs.matches("critic196_other_key").count(), 2, "{logs}");
    }
}

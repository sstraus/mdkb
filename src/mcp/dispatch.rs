//! Transport-agnostic MCP tool dispatch.
//!
//! Each tool body lives here as a free function taking a `&RepoHandle` plus
//! a `DispatchContext`. `dispatch_call` routes a JSON-RPC-style call by
//! method name and returns a JSON `Value`. The rmcp `#[tool]` wrappers in
//! `server.rs` call these impls and wrap the result into a `CallToolResult`;
//! the hook socket in `daemon::ipc_server` calls `dispatch_call` directly.
//!
//! Story 3 of `plans/daemon-ipc-socket.md` — initial slice wires `status`
//! only. Remaining 10 tools land in follow-up commits under #007-16f7.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use rmcp::ErrorData as McpError;
use rmcp::model::ErrorCode;
use serde_json::{Value, json};

use crate::cli::hook_logic::{
    REINDEX_TOOLS, canonicalize_under_cwd, classify_bash_search, classify_definition_search,
    classify_grep_pattern, is_mdkb_invocation, prompt_is_system_notification, prompt_is_wrapup,
    tool_input_path,
};
use crate::code::indexing::IndexFacade;
use crate::core::Context;
use crate::core::cli_mutation::{CliMutation, CliMutationResult};
use crate::core::indexing::{UpdateOutcome, UpdateRequest, update_documents_unverified};
use crate::core::search::{handle_hybrid_search, handle_mget, hybrid_search_fts_labelled};
use crate::daemon::registry::{RepoHandle, RepoRegistry};
use crate::domain::{SearchResult, UpdateResult};
use crate::error::ErrorKind;
use crate::metrics::dispatch_timing::{self as timing, Phase};
use crate::metrics::{
    UsageMetrics, count_tokens, truncate_with_continuation, truncate_with_ellipsis,
};
use crate::store::memory::get_warmup_entries;
use crate::store::memory_graph::{self, MemoryRelation, TargetKind};
use crate::store::{collections, documents, evolution, memory, search, stats};

use super::{mcp_error, mcp_invalid};
/// Pick the JSON-RPC code a store error must travel under.
///
/// `INTERNAL_ERROR` is the daemon's post-dispatch code: it tells the CLI that a
/// method got as far as running, so the outcome is unknown and the CLI must NOT
/// retry the write itself. A validation refusal never ran anything — see
/// [`crate::error::ErrorKind::is_validation_refusal`] — so wearing that code
/// made a rejected entry id report "the daemon may still be writing" and blocked
/// the fallback that would have printed the real cause.
fn store_error_code(error: &crate::Error) -> ErrorCode {
    if error.is_validation_refusal() {
        ErrorCode(crate::daemon::hook_runtime::REJECTED_ERROR_CODE)
    } else {
        ErrorCode::INTERNAL_ERROR
    }
}

fn mcp_store_error(context: &str, error: impl Into<crate::Error>) -> McpError {
    let error = error.into();
    // A refusal is the whole story ("memory entry not found: x"); a context
    // prefix only pushes the fact the caller acts on to the end of the line.
    let message = if error.is_validation_refusal() {
        error.to_string()
    } else {
        format!("{context}: {error}")
    };
    McpError {
        code: store_error_code(&error),
        message: message.into(),
        data: error
            .is_index_corrupt()
            .then(|| json!({ "index_corrupt": true })),
    }
}

/// A refusal that speaks for itself: the error text is already the whole story,
/// so it travels unwrapped, under the code its kind earns.
fn mcp_refusal(error: crate::Error) -> McpError {
    McpError {
        code: store_error_code(&error),
        message: error.to_string().into(),
        data: None,
    }
}

fn mcp_error_reports_corruption(error: &McpError) -> bool {
    error
        .data
        .as_ref()
        .and_then(|data| data.get("index_corrupt"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn close_context_on_reported_corruption<T>(
    slot: &mut Option<Context>,
    operation: &str,
    result: Result<T, McpError>,
) -> Result<T, McpError> {
    if result.as_ref().is_err_and(mcp_error_reports_corruption) {
        tracing::error!(
            operation,
            "database statement reported index corruption — closing the connection for automatic recovery"
        );
        crate::core::close_over_corruption(slot);
    }
    result
}
#[cfg(test)]
use super::tools::RelatesInput;
use super::tools::{
    CodeFindParams, CodeGraphParams, GetParams, GraphParams, MemoryConfirmParams,
    MemoryDeleteParams, MemoryListParams, MemoryWriteBatchEntry, RootSelector, RootTerm,
    ScopedRoots, SearchParams, SymbolAtPositionParams, SymbolsInFileParams, UsageParams,
};

const MAX_HOOK_PROMPT_FINGERPRINTS: usize = 32;

fn format_symbol(sym: &crate::code::symbol::Symbol) -> String {
    format_symbol_with_file_tokens(sym, None)
}

fn format_symbol_with_file_tokens(
    sym: &crate::code::symbol::Symbol,
    file_tokens: Option<u32>,
) -> String {
    let suffix = file_tokens
        .map(|count| format!(" (file: ~{count}tok)"))
        .unwrap_or_default();
    let mut output = format!(
        "  sym#{} {:?} {} in {}:{}{}\n",
        sym.id.value(),
        sym.kind,
        sym.name,
        sym.file_path,
        sym.range.start_line + 1,
        suffix,
    );
    if let Some(signature) = &sym.signature {
        output.push_str(&format!("    Signature: {signature}\n"));
    }
    if let Some(doc) = &sym.doc_comment {
        output.push_str(&format!("    Doc: {}\n", truncate_text(doc, 120)));
    }
    output
}

fn resolve_document(
    conn: &rusqlite::Connection,
    path_or_id: &str,
) -> crate::error::Result<crate::domain::Document> {
    crate::core::ops::resolve_document_ref(conn, path_or_id)?.ok_or_else(|| {
        ErrorKind::DocumentNotFound {
            id: path_or_id.to_string(),
        }
        .into()
    })
}

/// The canonical form of a `get` id that is one absolute path, else `None`.
///
/// Batch (`,`) and glob (`*`, `?`) ids are not one path. Canonicalized when the
/// file exists, so `/var/…` and `/private/var/…` meet the store root the
/// registry keyed.
pub fn absolute_document_path(id: &str) -> Option<std::path::PathBuf> {
    if id.contains([',', '*', '?']) {
        return None;
    }
    let path = std::path::Path::new(id);
    if !path.is_absolute() {
        return None;
    }
    Some(crate::domain::canonicalize_plain(path).unwrap_or_else(|_| path.to_path_buf()))
}

pub(super) fn relative_time_ago(unix_ts: i64) -> String {
    let secs = (chrono::Utc::now().timestamp() - unix_ts).max(0);
    if secs < 60 {
        "just now".into()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86400 {
        format!("{}h ago", secs / 3600)
    } else if secs < 7 * 86400 {
        format!("{}d ago", secs / 86400)
    } else if secs < 30 * 86400 {
        format!("{}w ago", secs / (7 * 86400))
    } else if secs < 365 * 86400 {
        format!("{}mo ago", secs / (30 * 86400))
    } else {
        format!("{}y ago", secs / (365 * 86400))
    }
}

pub(super) fn truncate_text(text: &str, max_len: usize) -> String {
    let text = text.replace('\n', " ");
    if text.len() <= max_len {
        return text;
    }
    let mut cut = max_len.saturating_sub(3);
    while !text.is_char_boundary(cut) && cut > 0 {
        cut -= 1;
    }
    format!("{}...", &text[..cut])
}

const OOD_SCORE_THRESHOLD: f64 = 0.3;

pub(super) fn ood_hint(
    query: &str,
    result_count: usize,
    top_score: Option<f64>,
) -> Option<&'static str> {
    if query.trim().is_empty() {
        return Some("\n> The query is empty. Pass search terms — an empty query matches nothing.");
    }
    if result_count == 0 {
        return Some(
            "\n> No results. mdkb is semantic search — it won't match literal strings. \
             Use Grep for exact string/regex matching in source files.",
        );
    }
    if top_score.is_some_and(|score| score < OOD_SCORE_THRESHOLD) {
        return Some(
            "\n> Low-confidence results. If searching for a literal string or pattern, \
             use Grep instead — mdkb only does semantic/fuzzy matching.",
        );
    }
    None
}

pub(super) fn format_search_results(results: &[SearchResult], limit: usize) -> String {
    use crate::store::hybrid::lost_in_middle_reorder;

    let mut ordered: Vec<_> = results
        .iter()
        .filter(|result| result.score != 0.0)
        .collect();
    if ordered.is_empty() {
        return "No matching documents found.".to_string();
    }
    lost_in_middle_reorder(&mut ordered);

    let mut output = if ordered.len() >= limit {
        format!(
            "Showing {} results (limit reached, refine query for more precise results):\n",
            ordered.len()
        )
    } else {
        String::new()
    };
    for result in &ordered {
        let title = result.title.as_deref().unwrap_or("(untitled)");
        if let Some(root) = &result.repo_root {
            output.push_str(&format!(
                "[{}] {} - {} (score: {:.2}, repo: {})\n",
                result.id, result.path, title, result.score, root
            ));
        } else {
            output.push_str(&format!(
                "[{}] {} - {} (score: {:.2})\n",
                result.id, result.path, title, result.score
            ));
        }
        if result.read_only {
            output.push_str(&format!(
                "  read-only, source: {}\n",
                result.source.as_deref().unwrap_or("external")
            ));
        }
        for snippet in &result.snippets {
            output.push_str(&format!("  {snippet}\n"));
        }
    }

    let retrieval_ids: Vec<_> = ordered
        .iter()
        .map(|result| {
            if result.collection == "memory" && !result.path.is_empty() {
                result.path.clone()
            } else {
                result.id.to_string()
            }
        })
        .collect();
    let repo_roots: Vec<_> = ordered
        .iter()
        .filter_map(|result| result.repo_root.as_deref())
        .collect();
    if let Some(root) = repo_roots.first() {
        let id = serde_json::to_string(&retrieval_ids[0]).expect("string serialization");
        let root = serde_json::to_string(root).expect("string serialization");
        output.push_str(&format!("\nUse get({id}, root={root}) to read one."));
        if retrieval_ids.len() > 1 {
            output.push_str(" For another result, pass its listed repo as root.");
        }
        output.push_str(" root=\"*\" is search-only.");
    } else if retrieval_ids.len() == 1 {
        output.push_str(&format!("\nUse get(\"{}\") to read.", retrieval_ids[0]));
    } else {
        output.push_str(&format!(
            "\nUse get(\"{}\") to read one, or get(\"{}\") for all.",
            retrieval_ids[0],
            retrieval_ids.join(",")
        ));
    }
    output
}

fn format_memory_search_results(entries: &[memory::MemoryEntry]) -> String {
    use crate::store::hybrid::lost_in_middle_reorder;

    if entries.is_empty() {
        return "No matching memory entries found.".to_string();
    }
    let mut ordered: Vec<_> = entries.iter().collect();
    lost_in_middle_reorder(&mut ordered);
    let mut output = format!("Found {} memory entries:\n\n", entries.len());
    for entry in ordered {
        let confirmed = entry
            .last_confirmed_at
            .map(|timestamp| format!(", confirmed:{}", relative_time_ago(timestamp)))
            .unwrap_or_default();
        output.push_str(&format!(
            "- [{}] {} ({}, conf:{:.2}, confirms:{}, access:{}{}, {}{}): {}\n",
            entry.id,
            entry.title,
            entry.entry_type,
            entry.confidence(),
            entry.confirmations,
            entry.access_count,
            confirmed,
            relative_time_ago(entry.updated_at),
            format_ttl_info(entry.expires_at),
            truncate_text(&entry.content, 100)
        ));
    }
    output
}

fn apply_min_confidence(
    entries: Vec<memory::MemoryEntry>,
    min: Option<f64>,
) -> Vec<memory::MemoryEntry> {
    match min {
        Some(threshold) if threshold > 0.0 => entries
            .into_iter()
            .filter(|entry| entry.confidence() >= threshold)
            .collect(),
        _ => entries,
    }
}

fn format_ttl_info(expires_at: Option<i64>) -> String {
    match expires_at {
        Some(timestamp) if timestamp <= chrono::Utc::now().timestamp() => ", EXPIRED".to_string(),
        Some(timestamp) => {
            let date = chrono::DateTime::from_timestamp(timestamp, 0)
                .map(|value| value.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| timestamp.to_string());
            format!(", expires:{date}")
        }
        None => String::new(),
    }
}

/// Drop a session's dedup state after this long untouched. Sessions are only
/// explicitly reset on a same-session Stop/wrapup; one that ends abnormally
/// (client crash, kill, no Stop hook) would otherwise leak forever. An hour is
/// far longer than any real session's inter-hook gap.
const HOOK_SESSION_TTL: std::time::Duration = std::time::Duration::from_hours(1);

/// Hard cap on live sessions as a safety net against a burst of distinct keys
/// within the TTL window. When exceeded, the least-recently-touched session is
/// evicted (its only cost is re-showing already-injected context once).
const MAX_HOOK_SESSIONS: usize = 256;

#[derive(Debug, Default)]
pub struct HookDedupState {
    sessions: HashMap<String, HookSessionState>,
}

#[derive(Debug)]
struct HookSessionState {
    memory_ids: HashSet<String>,
    prior_ids: HashSet<String>,
    related_lines: HashSet<String>,
    prompt_fingerprints: VecDeque<String>,
    /// Last time this session's dedup state was accessed; drives TTL/LRU eviction.
    last_touched: std::time::Instant,
}

impl HookSessionState {
    fn new(now: std::time::Instant) -> Self {
        Self {
            memory_ids: HashSet::new(),
            prior_ids: HashSet::new(),
            related_lines: HashSet::new(),
            prompt_fingerprints: VecDeque::new(),
            last_touched: now,
        }
    }
}

/// What a UserPromptSubmit run marks as seen, applied only when it delivers.
#[derive(Debug, Default)]
struct HookDelivery {
    fingerprint: String,
    memory_ids: Vec<String>,
    related_lines: Vec<String>,
}

/// Daemon-global state shared across all dispatched tool calls.
#[derive(Clone)]
pub struct DispatchContext {
    pub metrics: Arc<UsageMetrics>,
    pub session_id: Arc<AtomicI64>,
    pub persistent_call_count: Arc<AtomicU64>,
    pub optimize_interval_calls: u64,
    pub hook_dedup: Arc<StdMutex<HookDedupState>>,
    /// Where a hook parks background work so the caller can wait for it.
    ///
    /// `None` is the daemon: it outlives every hook by hours, so detaching is
    /// correct and collecting handles would only leak them. `Some` is the
    /// `MDKB_NO_DAEMON` in-process route, where the process exits the moment the
    /// hook returns — there, a detached task is dropped before it runs, which is
    /// why Stop-hook mining produced nothing at all on that route.
    pub background: Option<Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>>,
}

impl DispatchContext {
    /// Run `fut` in the background, keeping it awaitable when the caller asked
    /// for that (see [`DispatchContext::background`]).
    fn spawn_background(&self, fut: impl std::future::Future<Output = ()> + Send + 'static) {
        self.adopt(tokio::spawn(fut));
    }

    /// Track a task somebody else already spawned.
    ///
    /// [`DispatchContext::spawn_background`] owns the future; this takes the
    /// handle of one that is already running, so a helper that spawns
    /// internally does not have to be turned inside out to be waited on.
    fn adopt<T: Send + 'static>(&self, handle: tokio::task::JoinHandle<T>) {
        if let Some(slot) = &self.background
            && let Ok(mut pending) = slot.lock()
        {
            pending.push(tokio::spawn(async move {
                let _ = handle.await;
            }));
        }
    }

    /// Wait for everything [`DispatchContext::spawn_background`] collected.
    /// A no-op on the daemon, which never collects.
    pub async fn join_background(&self) {
        let Some(slot) = &self.background else {
            return;
        };
        loop {
            let Some(handle) = slot.lock().ok().and_then(|mut p| p.pop()) else {
                return;
            };
            let _ = handle.await;
        }
    }
}

impl std::fmt::Debug for DispatchContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchContext")
            .field("session_id", &self.session_id.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// The session a hook event belongs to. Every injection is filed under this
/// string and the Stop hook settles by it, so the two MUST read the same field:
/// a prior injected under one key and looked for under another is never settled
/// at all, and its belief stays frozen — the failure this loop exists to end.
fn event_session(event: &Value) -> String {
    event
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(UNKNOWN_SESSION)
        .to_string()
}

/// Filed against events that carry no `session_id`. Such events still settle
/// against each other, which is the best available answer and no worse than
/// dropping them.
const UNKNOWN_SESSION: &str = "unknown";

fn hook_session_key(handle: &RepoHandle, params: &Value) -> String {
    if let Some(session_id) = params
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("{}|session:{session_id}", handle.root.display());
    }

    if let Some(transcript_path) = params
        .get("transcript_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("{}|transcript:{transcript_path}", handle.root.display());
    }

    format!("{}|repo", handle.root.display())
}

/// The session's real working directory, as reported by the hook host, trusted
/// only when it sits inside the store.
///
/// `params.root` has already been collapsed to the store anchor by
/// `resolve_hook_root`, so it says nothing about WHICH project a session is in
/// when one store anchors many sibling projects. `params.cwd` is the raw host
/// event field that does — but it is client-supplied over the hook socket, so
/// it is accepted only when absolute and, after canonicalization, under `root`.
/// Anything else (missing, relative, unreadable, escaping via `..`, or another
/// repo entirely) yields `None`, which every caller must read as "unscoped" and
/// handle exactly as before this existed.
fn hook_session_cwd(params: &Value, root: &std::path::Path) -> Option<std::path::PathBuf> {
    let cwd = std::path::PathBuf::from(
        params
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?,
    );
    if !cwd.is_absolute() {
        return None;
    }
    let cwd = cwd.canonicalize().ok()?;
    let root = root.canonicalize().ok()?;
    cwd.starts_with(&root).then_some(cwd)
}

fn prompt_fingerprint(prompt: &str) -> String {
    prompt
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The current session id as a provenance string, or `None` before a session is
/// established (session_id == 0).
fn session_provenance(dctx: &DispatchContext) -> Option<String> {
    let id = dctx.session_id.load(Ordering::Relaxed);
    (id > 0).then(|| id.to_string())
}

impl DispatchContext {
    pub(crate) fn new(
        metrics: Arc<UsageMetrics>,
        session_id: Arc<AtomicI64>,
        persistent_call_count: Arc<AtomicU64>,
        optimize_interval_calls: u64,
    ) -> Self {
        Self {
            metrics,
            session_id,
            persistent_call_count,
            optimize_interval_calls,
            hook_dedup: Arc::new(StdMutex::new(HookDedupState::default())),
            // Long-lived servers have no caller to hand background work back to:
            // it outlives every request, so a task parked here would never be
            // awaited. Spawning detached is the correct behaviour there.
            background: None,
        }
    }

    fn with_hook_session<R>(&self, key: &str, f: impl FnOnce(&mut HookSessionState) -> R) -> R {
        let mut state = self
            .hook_dedup
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = std::time::Instant::now();

        // TTL sweep: drop sessions untouched past the TTL so abnormally-ended
        // sessions can't leak. Cheap — the map is bounded by MAX_HOOK_SESSIONS.
        state
            .sessions
            .retain(|_, s| now.duration_since(s.last_touched) < HOOK_SESSION_TTL);

        state
            .sessions
            .entry(key.to_string())
            .or_insert_with(|| HookSessionState::new(now))
            .last_touched = now;

        // LRU safety net: if a burst of distinct keys exceeds the cap within the
        // TTL, evict the oldest session other than the one we just touched.
        if state.sessions.len() > MAX_HOOK_SESSIONS {
            if let Some(oldest) = state
                .sessions
                .iter()
                .filter(|(k, _)| k.as_str() != key)
                .min_by_key(|(_, s)| s.last_touched)
                .map(|(k, _)| k.clone())
            {
                state.sessions.remove(&oldest);
            }
        }

        let session = state
            .sessions
            .get_mut(key)
            .expect("session was just inserted");
        f(session)
    }

    fn reset_hook_session(&self, key: &str) {
        let mut state = self
            .hook_dedup
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.sessions.remove(key);
    }

    /// Whether this prompt was already seen in the session. Read-only: the
    /// fingerprint is recorded by [`Self::commit_hook_delivery`] once the run
    /// delivers.
    fn hook_prompt_repeated(&self, key: &str, fingerprint: &str) -> bool {
        !fingerprint.is_empty()
            && self.with_hook_session(key, |session| {
                session
                    .prompt_fingerprints
                    .iter()
                    .any(|seen| seen == fingerprint)
            })
    }

    /// Drop what the session already saw. Marks nothing: a run the deadline cuts
    /// never delivers, so its entries must stay eligible for the next prompt.
    fn retain_new_hook_memories(&self, key: &str, results: &mut Vec<memory::MemoryEntry>) {
        self.with_hook_session(key, |session| {
            results.retain(|entry| !session.memory_ids.contains(&entry.id));
        });
    }

    fn hook_prior_seen(&self, key: &str, prior_id: &str) -> bool {
        self.with_hook_session(key, |session| session.prior_ids.contains(prior_id))
    }

    fn record_hook_prior(&self, key: &str, prior_id: &str) {
        self.with_hook_session(key, |session| {
            session.prior_ids.insert(prior_id.to_string());
        });
    }

    fn retain_new_hook_related_lines(&self, key: &str, related: &mut Vec<String>) {
        self.with_hook_session(key, |session| {
            related.retain(|line| !session.related_lines.contains(line));
        });
    }

    /// Mark a finished run's prompt, entries and related lines as delivered.
    fn commit_hook_delivery(&self, key: &str, delivered: HookDelivery) {
        self.with_hook_session(key, |session| {
            session.memory_ids.extend(delivered.memory_ids);
            session.related_lines.extend(delivered.related_lines);
            if delivered.fingerprint.is_empty()
                || session.prompt_fingerprints.contains(&delivered.fingerprint)
            {
                return;
            }
            session.prompt_fingerprints.push_back(delivered.fingerprint);
            while session.prompt_fingerprints.len() > MAX_HOOK_PROMPT_FINGERPRINTS {
                session.prompt_fingerprints.pop_front();
            }
        });
    }

    /// Record a tool call against per-repo stats. No-op when session not yet
    /// established (session_id == 0). Uses `handle.ctx` so it works in both
    /// standalone and global daemon mode.
    pub async fn record_persistent_call(
        &self,
        handle: &RepoHandle,
        tool_name: &str,
        tokens: usize,
        results: usize,
        truncated: bool,
    ) {
        let session_id = self.session_id.load(Ordering::Relaxed);
        if session_id == 0 {
            return;
        }

        let call_count = self.persistent_call_count.fetch_add(1, Ordering::Relaxed) + 1;
        let interval = self.optimize_interval_calls;
        let tool_name = tool_name.to_string();
        let mut slot = handle.ctx.lock().await;
        slot_write_or_defer(
            &mut slot,
            SlotOpener::of(handle),
            "persistent call telemetry",
            move |ctx| {
                stats::record_call(
                    &ctx.conn, session_id, &tool_name, tokens, results, truncated,
                )?;
                if crate::store::maintenance::should_optimize(call_count, interval) {
                    crate::store::maintenance::run_optimize(&ctx.conn)?;
                }
                Ok(())
            },
        );
    }
}

/// Ensure the repo's database context is initialized.
pub async fn ensure_handle_context(handle: &RepoHandle) -> Result<(), McpError> {
    // A reindex can hold even an already initialized slot for the entire scan.
    timing::begin(Phase::LockWait);
    if handle.ctx.lock().await.is_some() {
        timing::begin(Phase::Context);
        return Ok(());
    }
    if handle.doc_reindex_active.load(Ordering::Acquire) {
        return Err(mcp_error("Repo initializing, retry shortly"));
    }
    let opener = SlotOpener::of(handle);
    let admission = admit_slot_writer(&opener)
        .await
        .map_err(|e| mcp_error(e.to_string()))?;
    let mut slot = Arc::clone(&handle.ctx).lock_owned().await;
    timing::begin(Phase::Context);
    if slot.is_none() {
        tokio::task::spawn_blocking(move || {
            let _admission = admission;
            opener.open(&mut slot)
        })
        .await
        .map_err(|e| mcp_error(e.to_string()))??;
    }
    Ok(())
}

/// What opening a repo's slot reads from its handle, owned, so a task that
/// outlives the hook can open the slot too ([`warm_slot_in_background`],
/// [`write_behind_slot`]).
#[derive(Clone)]
struct SlotOpener {
    ctx: Arc<tokio::sync::Mutex<Option<Context>>>,
    root: std::path::PathBuf,
    doc_reindex_active: Arc<AtomicBool>,
    reindex_tx: tokio::sync::mpsc::Sender<std::path::PathBuf>,
}

impl SlotOpener {
    fn of(handle: &RepoHandle) -> Self {
        Self {
            ctx: Arc::clone(&handle.ctx),
            root: handle.root.clone(),
            doc_reindex_active: Arc::clone(&handle.doc_reindex_active),
            reindex_tx: handle.reindex_tx.clone(),
        }
    }

    /// Open the context into the locked, empty slot: initializes a store that is
    /// not there, and heals one that is damaged.
    fn open(&self, ctx_guard: &mut Option<Context>) -> Result<(), McpError> {
        self.open_impl(ctx_guard)
    }

    fn open_impl(&self, ctx_guard: &mut Option<Context>) -> Result<(), McpError> {
        if self.doc_reindex_active.load(Ordering::Relaxed) {
            return Err(mcp_error("Repo initializing, retry shortly"));
        }
        let opened = Context::open_writer_admitted_reusing_process_probe(&self.root);
        let ctx = match opened {
            Ok(ctx) => ctx,
            Err(e) if e.is_not_found() => {
                tracing::info!("Auto-initializing mdkb at {}", self.root.display());
                Context::init_writer_admitted(&self.root)
                    .map_err(|e| mcp_error(format!("Failed to auto-initialize mdkb: {e}")))?
            }
            Err(e) => return Err(mcp_error(format!("Failed to open database: {e}"))),
        };
        // Autoheal rebuilt an empty index — schedule a full rebuild (docs +
        // sessions + code) to repopulate it from source. Sending the repo root
        // (a directory) is the watcher's full-rebuild signal, distinct from the
        // file paths post_tool_use injects. Best-effort: a full channel means a
        // rebuild is already queued, which is exactly what we want.
        if ctx.rebuilt_from_corruption {
            if let Err(e) = self.reindex_tx.try_send(self.root.clone()) {
                tracing::warn!("failed to schedule post-heal reindex: {e}");
            }
        }
        *ctx_guard = Some(ctx);
        Ok(())
    }
}

const SHORT_ADMISSION_BUDGET: std::time::Duration = std::time::Duration::from_millis(50);

/// Wait cooperatively for writer admission, including a cold slot's open.
/// A cancelled hook must not leave an OS lock waiter on a blocking thread.
async fn admit_slot_writer(
    opener: &SlotOpener,
) -> crate::error::Result<crate::store::mutation_lock::MutationGuard> {
    if opener.doc_reindex_active.load(Ordering::Acquire) {
        return Err(crate::Error::other("Repo initializing, retry shortly"));
    }
    admit_root_writer(&opener.root).await
}

pub(crate) async fn admit_root_writer(
    root: &std::path::Path,
) -> crate::error::Result<crate::store::mutation_lock::MutationGuard> {
    let dir = crate::store::namespace::store_dir(root)?;
    std::fs::create_dir_all(&dir)?;
    let db = crate::domain::canonicalize_plain(&dir)?.join("index.sqlite");
    admit_writer_path(&db, "background slot writer").await
}

async fn admit_writer_path(
    db: &std::path::Path,
    what: &str,
) -> crate::error::Result<crate::store::mutation_lock::MutationGuard> {
    loop {
        if let Some(admission) = crate::store::mutation_lock::try_acquire_writer(db, what)? {
            return Ok(admission);
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Open an empty slot off the hook's path. The first open of a store in this
/// process runs a full-file `quick_check` (1.2 s on a 418 MB store, measured on
/// a copy of cerebro, 2026-10-03), and a hook that opened inline paid it as its
/// context phase (#209-bc4b). The task holds the slot while it opens, so a hook
/// arriving meanwhile finds it busy and reads through its own read-only context.
///
/// Nothing is spawned while the startup document reindex owns the store: the
/// slot is empty then by design, and comes back when the reindex finishes.
fn warm_slot_in_background(handle: &RepoHandle) {
    if handle.doc_reindex_active.load(Ordering::Relaxed) {
        return;
    }
    let opener = SlotOpener::of(handle);
    tokio::spawn(async move {
        if opener.ctx.lock().await.is_some() {
            return;
        }
        let admission =
            match tokio::time::timeout(SHORT_ADMISSION_BUDGET, admit_slot_writer(&opener)).await {
                Ok(Ok(admission)) => admission,
                Ok(Err(error)) => {
                    tracing::warn!("warm open admission failed: {error}");
                    return;
                }
                Err(_) => return, // Next encounter can warm; do not retain pollers.
            };
        let mut guard = Arc::clone(&opener.ctx).lock_owned().await;
        if guard.is_some() {
            return;
        }
        let opened = tokio::task::spawn_blocking(move || {
            let _admission = admission;
            let _hold = crate::core::SlotHold::start("warm open");
            opener.open_impl(&mut guard)
        })
        .await;
        match opened {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!("warm open failed: {}", error.message),
            Err(error) => tracing::warn!("warm open task failed: {error}"),
        }
    });
}

/// Test seam: stalls a hook's acquisitions of its store, for the tests that
/// need a hook cut by its deadline. Holding the slot no longer does that, since
/// a hook bypasses a busy slot (#209-bc4b).
#[cfg(test)]
mod store_stall {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, LazyLock, Mutex};
    use std::time::Duration;
    use tokio::sync::Notify;

    struct Stall {
        pass: usize,
        hold: Duration,
        every: bool,
        cut: Option<Arc<Notify>>,
    }

    static STALLS: LazyLock<Mutex<HashMap<PathBuf, Stall>>> = LazyLock::new(Default::default);

    /// Let `pass` acquisitions of `root` through, then cut the run: the next
    /// acquisition never returns and the hook's deadline fires at once (see
    /// [`cut_signal`]), whatever the configured deadline is.
    pub fn arm_cut(root: &Path, pass: usize) {
        let stall = Stall {
            pass,
            hold: Duration::ZERO,
            every: false,
            cut: Some(Arc::new(Notify::new())),
        };
        STALLS.lock().unwrap().insert(root.to_path_buf(), stall);
    }

    /// The signal a cut stall of `root` raises, taken before the run starts
    /// because the stall removes itself once reached.
    pub fn cut_signal(root: &Path) -> Option<Arc<Notify>> {
        STALLS.lock().unwrap().get(root)?.cut.clone()
    }

    /// Resolves when the cut stall behind `signal` is reached; never without one.
    pub async fn cut(signal: Option<Arc<Notify>>) {
        match signal {
            Some(signal) => signal.notified().await,
            None => std::future::pending().await,
        }
    }

    /// Stall every acquisition of `root` for `hold`.
    pub fn arm_all(root: &Path, hold: Duration) {
        let stall = Stall {
            pass: 0,
            hold,
            every: true,
            cut: None,
        };
        STALLS.lock().unwrap().insert(root.to_path_buf(), stall);
    }

    pub async fn maybe_stall(root: &Path) {
        let (hold, cut) = {
            let mut stalls = STALLS.lock().unwrap();
            let Some(stall) = stalls.get_mut(root) else {
                return;
            };
            if stall.pass > 0 {
                stall.pass -= 1;
                return;
            }
            let hold = stall.hold;
            let cut = stall.cut.clone();
            if !stall.every {
                stalls.remove(root);
            }
            (hold, cut)
        };
        if let Some(cut) = cut {
            cut.notify_one();
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(hold).await;
    }
}

/// Run `run` for at most `deadline_ms`; `None` when the deadline cut it.
///
/// Under test, a cut stall (`store_stall::arm_cut`) is a second way for the
/// deadline to fire, so a test can place the cut exactly instead of racing
/// the configured deadline against box load.
async fn run_until_deadline<T>(
    root: &std::path::Path,
    deadline_ms: u64,
    run: impl std::future::Future<Output = T>,
) -> Option<T> {
    let deadline = tokio::time::sleep(std::time::Duration::from_millis(deadline_ms));
    #[cfg(test)]
    let deadline = {
        let cut = store_stall::cut_signal(root);
        async move {
            if cut.is_some() {
                // An explicitly placed cut must not race setup/embedding against
                // wall time on a loaded test runner.
                store_stall::cut(cut).await;
            } else {
                deadline.await;
            }
        }
    };
    #[cfg(not(test))]
    let _ = root;
    tokio::select! {
        biased;
        result = run => Some(result),
        () = deadline => None,
    }
}

/// How a hook reaches the store for its read legs.
///
/// A mutation (watcher reindex, update, session index, embedding backfill) holds
/// the store slot for its whole closure, and a hook that locked the slot waited
/// out all of it (#209-bc4b). The store is WAL, so a read-only connection reads
/// the last committed state beside the writer without waiting for it: a hook
/// that finds the slot busy reads through its own, and never queues.
enum HookStore {
    /// The long-lived context, locked. The slot was free.
    Slot(
        tokio::sync::OwnedMutexGuard<Option<Context>>,
        crate::core::SlotHold,
    ),
    /// A private read-only context; the slot is busy and left alone.
    ///
    /// A corrupt read empties it, like [`crate::core::run_guarded_read`] does the
    /// slot, but the slot is not closed from here: the mutation holding it probes
    /// the file as soon as it finishes, and the next free-slot read closes it.
    Bypass(Box<Option<Context>>),
}

impl HookStore {
    fn is_bypass(&self) -> bool {
        matches!(self, Self::Bypass(_))
    }

    /// The slot-shaped view the guarded readers take.
    fn slot(&mut self) -> &mut Option<Context> {
        match self {
            Self::Slot(guard, _hold) => guard,
            Self::Bypass(ctx) => ctx,
        }
    }

    /// Give ordinary accounting a short chance to finish, without owning the
    /// serving slot while waiting for admission. The enclosing hook deadline
    /// can cancel this wait; expiry omits the unrecorded line.
    async fn for_write(
        &mut self,
        handle: &RepoHandle,
    ) -> Result<
        (
            &mut Option<Context>,
            crate::store::mutation_lock::MutationGuard,
        ),
        McpError,
    > {
        *self = Self::Bypass(Box::new(None));
        let opener = SlotOpener::of(handle);
        let (guard, admission) = tokio::time::timeout(SHORT_ADMISSION_BUDGET, async {
            let admission = admit_slot_writer(&opener)
                .await
                .map_err(|e| mcp_error(e.to_string()))?;
            let guard = Arc::clone(&handle.ctx).lock_owned().await;
            if opener.doc_reindex_active.load(Ordering::Acquire) {
                return Err(mcp_error("Repo initializing, retry shortly"));
            }
            // A cold slot warms separately; do not turn the short injection
            // budget into an inline integrity scan.
            if guard.is_none() {
                return Err(mcp_error("Hook injection store warming"));
            }
            Ok((guard, admission))
        })
        .await
        .map_err(|_| mcp_error("Hook injection admission timed out"))??;
        *self = Self::Slot(guard, crate::core::SlotHold::start("hook write"));
        Ok((self.slot(), admission))
    }

    /// A telemetry write nothing waits on: under the slot it runs now, on a
    /// bypass it is queued behind whatever holds the slot, off the hook's path.
    /// Callable from a blocking thread.
    fn write_or_defer(
        &mut self,
        opener: SlotOpener,
        what: &'static str,
        f: impl FnOnce(&Context) -> crate::error::Result<()> + Send + 'static,
    ) {
        match self {
            Self::Slot(guard, _hold) => {
                slot_write_or_defer(guard, opener, what, f);
            }
            Self::Bypass(_) => write_behind_slot(opener, what, f),
        }
    }
}

/// A slot holder only probes admission; contention uses the existing drain.
fn slot_write_or_defer(
    slot: &mut Option<Context>,
    opener: SlotOpener,
    what: &'static str,
    f: impl FnOnce(&Context) -> crate::error::Result<()> + Send + 'static,
) {
    let admission = slot
        .as_ref()
        .filter(|ctx| !ctx.conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(true))
        .map(|ctx| crate::store::mutation_lock::try_acquire_writer(&ctx.db_path, what));
    match admission {
        Some(Ok(Some(admission))) => log_slot_write(
            what,
            crate::core::run_admitted_write(slot, what, &admission, f),
        ),
        Some(Err(error)) => tracing::warn!("{what} admission failed: {error}"),
        _ => write_behind_slot(opener, what, f),
    }
}

/// Log the outcome of a best-effort write to the slot. `None` means the slot
/// was empty (closed by a holder's probe), so the write was lost.
fn log_slot_write(what: &str, outcome: Option<crate::error::Result<()>>) {
    match outcome {
        Some(Ok(())) => {}
        Some(Err(error)) => tracing::warn!("{what} failed: {error}"),
        None => tracing::warn!("{what} dropped: the store was closed before it could be written"),
    }
}

/// Admit at most 64 telemetry rows together: a 50-hook burst needs one sync,
/// while larger backlogs release the writer lock between bounded batches so
/// a foreign CLI writer need not wait for the entire backlog.
const WRITE_BEHIND_BATCH_ROWS: usize = 64;

type DeferredWrite = (
    &'static str,
    Box<dyn FnOnce(&Context) -> crate::error::Result<()> + Send>,
);

/// The queue owns both its slot identity and the task draining it. A cancelled
/// or panicked task is detected on enqueue even if its future was never polled.
/// Keeping the opener prevents an abandoned queue's address from being reused.
struct DeferredQueue {
    opener: SlotOpener,
    writes: VecDeque<DeferredWrite>,
    waiting: Option<tokio::task::JoinHandle<()>>,
    // Some reserves a drain, including the interval before its handle is
    // published. None means cancellation released the pending queue.
    generation: Option<Arc<()>>,
}

/// Queues by slot address; each entry retains the slot's Arc until removed.
static DEFERRED_WRITES: std::sync::LazyLock<StdMutex<HashMap<usize, DeferredQueue>>> =
    std::sync::LazyLock::new(|| StdMutex::new(HashMap::new()));

fn deferred_writes() -> std::sync::MutexGuard<'static, HashMap<usize, DeferredQueue>> {
    DEFERRED_WRITES.lock().unwrap_or_else(|e| e.into_inner())
}

/// A receipt for one queue generation, constructed before its future exists.
/// Dropping even an unpolled future retires empty queues and releases pending
/// queues for another drain, without touching a successor generation.
struct DeferredDrain {
    key: usize,
    generation: Arc<()>,
}

impl Drop for DeferredDrain {
    fn drop(&mut self) {
        let mut queues = deferred_writes();
        if let Some(queue) = queues.get_mut(&self.key) {
            if !queue
                .generation
                .as_ref()
                .is_some_and(|generation| Arc::ptr_eq(generation, &self.generation))
            {
                return;
            }
            if queue.writes.is_empty() {
                queues.remove(&self.key);
            } else {
                queue.waiting = None;
                queue.generation = None;
            }
        }
    }
}

/// Queue a small write behind whatever holds the slot, off the caller's path.
///
/// The write is never lost to an empty slot: at most one task per slot waits out
/// the startup document reindex (which owns the store, flag set, and gives it
/// back), then drains the queue in order, opening the slot itself when it holds
/// it empty, so nothing depends on the order against a background open.
fn write_behind_slot(
    opener: SlotOpener,
    what: &'static str,
    f: impl FnOnce(&Context) -> crate::error::Result<()> + Send + 'static,
) {
    // Fail before enqueue if called without a runtime, rather than poisoning
    // the map or dropping a cancellation receipt while its mutex is held.
    let runtime = tokio::runtime::Handle::current();
    let key = Arc::as_ptr(&opener.ctx) as usize;
    let (opener, generation) = {
        let mut queues = deferred_writes();
        let queue = queues.entry(key).or_insert_with(|| DeferredQueue {
            opener,
            writes: VecDeque::new(),
            waiting: None,
            generation: None,
        });
        queue.writes.push_back((what, Box::new(f)));
        if queue.generation.is_some()
            && queue
                .waiting
                .as_ref()
                .is_none_or(|task| !task.is_finished())
        {
            return;
        }
        let generation = Arc::new(());
        queue.generation = Some(Arc::clone(&generation));
        (queue.opener.clone(), generation)
    };
    let drain = DeferredDrain {
        key,
        generation: Arc::clone(&generation),
    };
    // A shut-down runtime drops the future inside spawn, invoking the receipt.
    // Spawn outside the map lock so that cleanup can acquire it safely.
    let task = runtime.spawn(async move {
        let _drain = drain;
        loop {
            while opener.doc_reindex_active.load(Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            {
                let mut queues = deferred_writes();
                if queues.get(&key).is_none_or(|queue| queue.writes.is_empty()) {
                    queues.remove(&key);
                    return;
                }
            }
            let admission = match admit_root_writer(&opener.root).await {
                Ok(admission) => admission,
                Err(error) => {
                    tracing::warn!("deferred writer admission failed: {error}");
                    deferred_writes().remove(&key);
                    return;
                }
            };
            let mut guard = Arc::clone(&opener.ctx).lock_owned().await;
            if opener.doc_reindex_active.load(Ordering::Acquire) {
                drop(guard);
                drop(admission);
                continue;
            }
            let batch = {
                let mut queues = deferred_writes();
                let writes = queues
                    .get_mut(&key)
                    .map(|queue| {
                        let count = queue.writes.len().min(WRITE_BEHIND_BATCH_ROWS);
                        queue.writes.drain(..count).collect::<VecDeque<_>>()
                    })
                    .unwrap_or_default();
                if writes.is_empty() {
                    queues.remove(&key);
                    return;
                }
                writes
            };
            let opener = SlotOpener::clone(&opener);
            let written = tokio::task::spawn_blocking(move || {
                if guard.is_none() {
                    if let Err(error) = opener.open_impl(&mut guard) {
                        for (what, _) in &batch {
                            tracing::warn!("{what} dropped: {}", error.message);
                        }
                        return;
                    }
                }
                for (what, f) in batch {
                    let outcome =
                        crate::core::run_admitted_write(&mut guard, what, &admission, |ctx| {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(ctx)))
                                .unwrap_or_else(|_| {
                                    Err(crate::error::Error::other(format!("{what} panicked")))
                                })
                        });
                    log_slot_write(what, outcome);
                }
            })
            .await;
            if let Err(error) = written {
                tracing::warn!("deferred write task failed: {error}");
            }
        }
    });
    let mut queues = deferred_writes();
    if let Some(queue) = queues.get_mut(&key) {
        // The task can finish or be cancelled before spawn returns. Publish
        // only while its reservation still owns this entry, never a successor.
        if queue
            .generation
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &generation))
        {
            queue.waiting = Some(task);
        }
    }
}

/// Wait for the drain `write_behind_slot` started for this slot, if one runs.
///
/// The drain is a detached task. On the `MDKB_NO_DAEMON` route the process
/// exits when the hook returns, so a hook hands this to
/// [`DispatchContext::spawn_background`] and the caller's join keeps the process
/// alive until the queued rows are written.
async fn settle_deferred_writes(key: usize) {
    loop {
        let task = deferred_writes()
            .get_mut(&key)
            .and_then(|queue| queue.waiting.take());
        let Some(task) = task else {
            return;
        };
        let _ = task.await;
    }
}

/// Settle one-shot telemetry using the prompt's remaining deadline budget.
async fn settle_prompt_writes(key: usize, deadline: Option<tokio::time::Instant>) {
    let Some(deadline) = deadline else {
        settle_deferred_writes(key).await;
        return;
    };
    loop {
        let task = deferred_writes()
            .get_mut(&key)
            .and_then(|queue| queue.waiting.take());
        let Some(mut task) = task else {
            return;
        };
        if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
            task.abort();
            let _ = task.await;
            tracing::warn!("prompt telemetry settlement exceeded the hook deadline");
            return;
        }
    }
}

/// [`ensure_handle_context`] for a hook's context phase: a busy slot is left to
/// the read leg, which bypasses it, instead of being waited on, and an empty one
/// is opened in the background instead of inline (#209-bc4b).
fn ensure_handle_context_unless_busy(handle: &RepoHandle) {
    if let Ok(guard) = Arc::clone(&handle.ctx).try_lock_owned() {
        if guard.is_none() {
            drop(guard);
            warm_slot_in_background(handle);
        }
    }
}

/// [`hook_store`] for the tool hot path, which must never force an open: the
/// slot as it is (empty reads as nothing), or a read-only context when it is
/// busy. `None` when the slot is busy and no read-only context opens.
fn hook_store_if_open(handle: &RepoHandle) -> Option<HookStore> {
    match Arc::clone(&handle.ctx).try_lock_owned() {
        Ok(guard) => Some(HookStore::Slot(
            guard,
            crate::core::SlotHold::start("hook read"),
        )),
        Err(_) => Context::open_read_only(&handle.root)
            .ok()
            .map(|ctx| HookStore::Bypass(Box::new(Some(ctx)))),
    }
}

/// The store for a hook's read legs: the slot when it is free (opening the
/// context if needed), otherwise a private read-only context. Falls back to
/// waiting for the slot when no read-only context can be opened (stale schema).
async fn hook_store(handle: &RepoHandle) -> Result<HookStore, McpError> {
    #[cfg(test)]
    store_stall::maybe_stall(&handle.root).await;
    if let Ok(guard) = Arc::clone(&handle.ctx).try_lock_owned() {
        if guard.is_some() || handle.doc_reindex_active.load(Ordering::Relaxed) {
            if guard.is_none() {
                return Err(mcp_error("Repo initializing, retry shortly"));
            }
            return Ok(HookStore::Slot(
                guard,
                crate::core::SlotHold::start("hook read"),
            ));
        }
        // Empty slot: read the store through a read-only context now and open
        // the slot behind the hook. A store that cannot be read that way (not
        // initialized, stale schema) still opens inline, where it is
        // initialized or migrated.
        match Context::open_read_only(&handle.root) {
            Ok(ctx) => {
                drop(guard);
                warm_slot_in_background(handle);
                return Ok(HookStore::Bypass(Box::new(Some(ctx))));
            }
            Err(error) => {
                tracing::debug!("hook cold read bypass unavailable, opening the store: {error}");
                drop(guard);
                ensure_handle_context(handle).await?;
                let guard = Arc::clone(&handle.ctx).lock_owned().await;
                return Ok(HookStore::Slot(
                    guard,
                    crate::core::SlotHold::start("hook read"),
                ));
            }
        }
    }
    match Context::open_read_only(&handle.root) {
        Ok(ctx) => Ok(HookStore::Bypass(Box::new(Some(ctx)))),
        Err(error) => {
            tracing::debug!("hook read bypass unavailable, waiting for the store: {error}");
            ensure_handle_context(handle).await?;
            let guard = Arc::clone(&handle.ctx).lock_owned().await;
            Ok(HookStore::Slot(
                guard,
                crate::core::SlotHold::start("hook read"),
            ))
        }
    }
}

/// Run one daemon-backed memory mutation under the cross-process writer and
/// mutation locks, verify the resulting database through a fresh connection, and
/// release the long-lived context if the index is corrupt.
///
/// Memory tools used to write directly through `RepoHandle::ctx`. That bypassed
/// both the project lock and [`crate::core::run_mutation`], so a daemon
/// could retain the live lock after detecting corruption and block its own
/// quarantine indefinitely. The fresh-connection probe is intentional: the
/// working connection's pager can report a file torn underneath it as healthy.
///
/// Same contract as [`crate::core::run_mutation`] (the probe runs after the slot
/// and the locks are released and records its verdict; a corrupt verdict closes
/// only the context it probed), for closures that borrow from the caller and so
/// cannot move to a blocking thread: the slot is the async mutex, the probe goes
/// to `spawn_blocking`.
async fn run_handle_memory_mutation<T>(
    slot: &tokio::sync::Mutex<Option<Context>>,
    what: &str,
    f: impl FnOnce(&Context) -> Result<T, McpError>,
) -> Result<T, McpError> {
    let (db_path, generation, result) = loop {
        let (db_path, generation) = {
            timing::begin(Phase::LockWait);
            let guard = slot.lock().await;
            let ctx = guard
                .as_ref()
                .ok_or_else(|| mcp_error("Database not initialized"))?;
            (ctx.db_path.clone(), ctx.generation)
        };
        timing::begin(Phase::LockWait);
        let writer = admit_writer_path(&db_path, what)
            .await
            .map_err(|e| mcp_error(e.to_string()))?;
        let mutation_path = db_path.clone();
        let operation = what.to_string();
        let shared = timing::current();
        timing::begin(Phase::Queue);
        let mutation = tokio::task::spawn_blocking(move || {
            timing::blocking(shared, || {
                timing::begin(Phase::LockWait);
                let result = crate::store::mutation_lock::acquire(&mutation_path, &operation);
                timing::begin(Phase::Remainder);
                result
            })
        })
        .await
        .map_err(|e| mcp_error(e.to_string()))?
        .map_err(|e| mcp_error(e.to_string()))?;
        timing::begin(Phase::LockWait);
        let guard = slot.lock().await;
        let ctx = guard
            .as_ref()
            .ok_or_else(|| mcp_error("Database not initialized"))?;
        if ctx.db_path != db_path || ctx.generation != generation {
            drop(guard);
            drop(mutation);
            drop(writer);
            continue;
        }
        timing::begin(Phase::Work);
        let mut hold = crate::core::SlotHold::start(what);
        hold.in_repo(ctx.root());
        crate::store::heal::invalidate_marker(&db_path);
        break (db_path, generation, f(ctx));
    };

    let probe_path = db_path.clone();
    timing::begin(Phase::Queue);
    let shared = timing::current();
    let verification = tokio::task::spawn_blocking(move || {
        timing::blocking(shared, || {
            timing::begin(Phase::Verify);
            let result = crate::store::heal::verify_and_mark_unadmitted(&probe_path);
            timing::begin(Phase::Remainder);
            result
        })
    })
    .await
    .map_err(|e| mcp_error(format!("integrity probe task failed after {what}: {e}")))?;

    if result.as_ref().is_err_and(mcp_error_reports_corruption)
        || verification.as_ref().is_err_and(|e| e.is_index_corrupt())
    {
        tracing::error!(
            operation = what,
            "index is corrupt after memory mutation — closing this connection so the next open can quarantine, salvage memory and rebuild"
        );
        timing::begin(Phase::LockWait);
        crate::core::close_over_corruption_of(&mut *slot.lock().await, generation);
        timing::begin(Phase::Remainder);
    }
    if let Err(error) = verification {
        return Err(mcp_error(if error.is_index_corrupt() {
            format!(
                "Index is corrupt after {what}; the connection was closed for automatic recovery: {error}"
            )
        } else {
            format!("Integrity probe after {what} reached no verdict: {error}")
        }));
    }
    result
}

/// Drain memory embeddings or migrate an incompatible store off the serving path.
/// Repeated encounters share one flight, including across config reloads.
pub fn spawn_embedding_backfill(handle: Arc<RepoHandle>) -> Option<tokio::task::JoinHandle<usize>> {
    schedule_embedding_backfill_mode(&handle, true)
}

/// Only explicitly long-lived callers schedule full conversion. The public
/// spawn entry point transfers job ownership to its caller; encounters use the
/// daemon DispatchContext below, never runtime presence as a lifetime signal.
pub(crate) fn schedule_embedding_backfill(
    handle: &RepoHandle,
) -> Option<tokio::task::JoinHandle<usize>> {
    schedule_embedding_backfill_mode(handle, true)
}

fn schedule_embedding_backfill_mode(
    handle: &RepoHandle,
    full: bool,
) -> Option<tokio::task::JoinHandle<usize>> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    // Reject repeats before config/identity/archive probes.
    if handle.backfill_in_flight.load(Ordering::Acquire) {
        return None;
    }
    if handle.doc_reindex_active.load(Ordering::Acquire) {
        return None;
    }
    let opener = SlotOpener::of(handle);
    let slot = opener.ctx.try_lock().ok()?;
    // Reject a read-only serving context using metadata, never SQL. The worker
    // probes its own snapshot so it cannot retain the serving slot after reply.
    if slot
        .as_ref()
        .is_some_and(|ctx| ctx.conn.is_readonly(rusqlite::MAIN_DB).unwrap_or(true))
    {
        return None;
    }
    drop(slot);
    let dir = crate::store::namespace::store_dir(&opener.root).ok()?;
    let signature = std::fs::read(dir.join("config.toml")).ok();
    let retry = Arc::clone(&handle.embedding_retry);
    {
        let memo = retry.lock().unwrap_or_else(|e| e.into_inner());
        if memo.as_ref().is_some_and(|(config, until)| {
            *config == signature && std::time::Instant::now() < *until
        }) {
            return None;
        }
    }
    if handle.backfill_in_flight.swap(true, Ordering::AcqRel) {
        return None;
    }
    let flight = EmbeddingFlight(Arc::clone(&handle.backfill_in_flight));
    // Seed before spawning: cancellation or panic must not permit an immediate
    // same-config attempt. Only a verified, fully drained result clears it.
    *retry.lock().unwrap_or_else(|e| e.into_inner()) = Some((
        signature.clone(),
        std::time::Instant::now() + std::time::Duration::from_secs(30),
    ));
    let code_index = Arc::clone(&handle.code_index);
    Some(runtime.spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            let _flight = flight;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // The flight is published before returning to the caller, but
                // identity inspection is SQLite work and must not delay it.
                if embedding_encounter_needs_work(&opener.root, &dir, full) != Some(true) {
                    return Ok((0, true));
                }
                static SERIAL: StdMutex<()> = StdMutex::new(());
                let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
                run_embedding_generation(&opener, &dir, &signature, full, &code_index)
            })).unwrap_or_else(|_| Err(crate::Error::other("background embedding generation panicked")));
            let mut memo = retry.lock().unwrap_or_else(|e| e.into_inner());
            *memo = if result.as_ref().is_ok_and(|(_, complete)| *complete) {
                None
            } else {
                Some((signature, std::time::Instant::now() + std::time::Duration::from_secs(30)))
            };
            result
        }).await;
        match result {
            Ok(Ok((count, _))) => count,
            Ok(Err(error)) => { tracing::warn!("background embedding generation failed; retry eligible in 30s or after configuration change: {error}"); 0 }
            Err(error) => { tracing::warn!("background embedding worker failed: {error}"); 0 }
        }
    }))
}

/// Inspect a current snapshot before scheduling any writable open or encoder.
fn embedding_encounter_needs_work(
    root: &std::path::Path,
    dir: &std::path::Path,
    full: bool,
) -> Option<bool> {
    if !dir.join("index.sqlite").is_file() {
        return Some(false);
    }
    // Probe the serving store without opening a writable context or waiting
    // on an unrelated writer just to find an already-current generation.
    {
        let ctx = Context::open_read_only(root).ok()?;
        let state = crate::store::vectors::identity_status(&ctx.conn).ok()?;
        let code_stale = crate::code::semantic::identity_status(
            &dir.join("vectors.bin"),
            crate::store::vectors::selected_model(&ctx.conn).ok()?,
        )
        .stale;
        if !full && (state.stale || code_stale) {
            return None;
        }
        if !state.stale
            && !code_stale
            && crate::store::memory::count_pending_embeddings(&ctx.conn).ok()? == 0
        {
            return Some(false);
        }
    }
    Some(true)
}

/// Establish no-write preconditions and acquire weights before writer admission.
fn run_embedding_generation(
    opener: &SlotOpener,
    dir: &std::path::Path,
    signature: &Option<Vec<u8>>,
    full: bool,
    code_index: &tokio::sync::Mutex<Option<IndexFacade>>,
) -> crate::error::Result<(usize, bool)> {
    let config_path = dir.join("config.toml");
    let config = crate::config::Config::load_for_reembed(&config_path)?;
    if !dir.join("index.sqlite").is_file() {
        return Ok((0, true));
    }
    if !dir.join("code.sqlite").exists() && dir.join("vectors.bin").exists() {
        return Err(crate::Error::other(
            "code vectors have no source code index; rebuild the code index before migration",
        ));
    }
    let _service = crate::llm::service_for(config.embedding.model, full)?;
    #[cfg(test)]
    migration_test_hook(&MIGRATION_STARTED, &opener.root);
    let ctx = Context::open_reusing_process_probe(&opener.root)?;
    apply_embedding_generation(&ctx, dir, signature, config.embedding.model, code_index)
}

/// Revalidate under admission, then release it before cache refresh and probing.
fn apply_embedding_generation(
    ctx: &Context,
    dir: &std::path::Path,
    signature: &Option<Vec<u8>>,
    configured_model: crate::llm::embeddings::Model,
    code_index: &tokio::sync::Mutex<Option<IndexFacade>>,
) -> crate::error::Result<(usize, bool)> {
    let config_path = dir.join("config.toml");
    let _writer = crate::store::mutation_lock::acquire_writer(&ctx.db_path, "embedding backfill")?;
    let _mutation = crate::store::mutation_lock::acquire(&ctx.db_path, "embedding backfill")?;
    let state = crate::store::vectors::identity_status(&ctx.conn)?;
    let model = crate::store::vectors::selected_model(&ctx.conn)?;
    if model != configured_model || std::fs::read(&config_path).ok().as_ref() != signature.as_ref()
    {
        return Err(crate::Error::other(
            "embedding configuration changed before background generation",
        ));
    }
    let stale = state.stale
        || crate::code::semantic::identity_status(&dir.join("vectors.bin"), model).stale;
    if !stale && crate::store::memory::count_pending_embeddings(&ctx.conn)? == 0 {
        return Ok((0, true));
    }
    if stale {
        // The child takes writer admission itself; `flock` is not shared with it.
        drop(_mutation);
        drop(_writer);
        let result = regenerate_in_child(ctx.root(), &ctx.db_path);
        *code_index.blocking_lock() = None;
        #[cfg(test)]
        migration_test_hook(&MIGRATION_BEFORE_VERIFY, ctx.root());
        crate::store::heal::verify_and_mark_unadmitted(&ctx.db_path)?;
        let remaining = crate::store::memory::count_pending_embeddings(&ctx.conn)?;
        return result.map(|report| (report.generated, remaining == 0));
    }
    let before = ctx.conn.total_changes();
    let result = write_embedding_generation(ctx);
    let wrote = ctx.conn.total_changes() != before;
    let remaining = crate::store::memory::count_pending_embeddings(&ctx.conn);
    drop(_mutation);
    drop(_writer);
    let remaining = remaining?;
    if wrote {
        #[cfg(test)]
        migration_test_hook(&MIGRATION_BEFORE_VERIFY, ctx.root());
        crate::store::heal::verify_and_mark_unadmitted(&ctx.db_path)?;
    }
    result.map(|count| (count, remaining == 0))
}

/// Drain pending memory embeddings and keep the health marker honest.
fn write_embedding_generation(ctx: &Context) -> crate::error::Result<usize> {
    let before = ctx.conn.total_changes();
    // Keep successful no-write passes from invalidating health.
    // The savepoint holds real writes unpublished until their
    // marker is invalidated, before RELEASE commits them.
    documents::with_savepoint(&ctx.conn, "background_memory_backfill", || {
        let result = crate::store::memory::backfill_memory_embeddings(&ctx.conn);
        if ctx.conn.total_changes() != before {
            crate::store::heal::invalidate_marker(&ctx.db_path);
        }
        result
    })
}

/// What a regeneration child reported (`mdkb --format json embed --reembed`).
#[derive(serde::Deserialize)]
struct RegenerationReport {
    generated: usize,
    skipped: usize,
    errors: Vec<String>,
}

/// Overrides the executable a regeneration child runs; tests point it at the
/// built `mdkb` binary, because their own executable is the test harness.
const EMBED_WORKER_ENV: &str = "MDKB_EMBED_WORKER";

/// Run a full regeneration in a child `mdkb update --reembed` (story 068-6648).
///
/// Lowering a process's priority cannot be undone, so the daemon may not lower
/// its own (tests/layering.rs), and its ONNX pool is bounded to two threads.
/// Measured 2026-11-20: run inside the daemon, a Granite regeneration of
/// tuicommander held two cores at nice 0 for its whole run and competed with
/// interactive work. The child lowers itself to `search.embed_nice` and keeps
/// the default ONNX pool of [`crate::llm::DEFAULT_ORT_THREADS`] threads, or
/// `MDKB_ORT_THREADS` when the daemon has it. Half the cores (7 of 14) was
/// faster per store, but a migration of every store held about seven cores for
/// hours with nobody waiting for it (2026-11-23); a low nice value lowers the
/// child's priority, not its heat or its share of an idle machine.
///
/// The caller must hold no store lock: the child takes writer admission itself.
/// The health marker is invalidated before the child writes; the caller verifies
/// and republishes it afterwards.
fn regenerate_in_child(
    root: &std::path::Path,
    db_path: &std::path::Path,
) -> crate::error::Result<RegenerationReport> {
    let worker = match std::env::var_os(EMBED_WORKER_ENV) {
        Some(path) => std::path::PathBuf::from(path),
        None => std::env::current_exe()?,
    };
    crate::store::heal::invalidate_marker(db_path);
    let output = std::process::Command::new(&worker)
        .args(["--format", "json", "update", "--reembed"])
        .current_dir(root)
        .env("MDKB_NO_DAEMON", "1")
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(crate::Error::other(format!(
            "embedding regeneration process failed ({}): {}",
            output.status,
            stderr.trim()
        )));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|e| crate::Error::other(format!("embedding regeneration process output: {e}")))
}

fn schedule_daemon_embedding_encounter(handle: &RepoHandle) {
    schedule_embedding_backfill(handle);
}

#[cfg(test)]
type MigrationTestHooks = StdMutex<HashMap<std::path::PathBuf, Box<dyn FnOnce() + Send>>>;
#[cfg(test)]
static MIGRATION_STARTED: std::sync::LazyLock<MigrationTestHooks> =
    std::sync::LazyLock::new(Default::default);
#[cfg(test)]
static MIGRATION_BEFORE_VERIFY: std::sync::LazyLock<MigrationTestHooks> =
    std::sync::LazyLock::new(Default::default);

#[cfg(test)]
fn migration_test_hook(hooks: &MigrationTestHooks, root: &std::path::Path) {
    let hook = hooks.lock().unwrap().remove(root);
    if let Some(hook) = hook {
        hook();
    }
}

struct EmbeddingFlight(Arc<AtomicBool>);
impl Drop for EmbeddingFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Acquire (and lazily initialize) the code index on a repo handle.
pub async fn acquire_handle_code_index(
    handle: &RepoHandle,
) -> Result<tokio::sync::MutexGuard<'_, Option<IndexFacade>>, McpError> {
    if handle.code_reindex_active.load(Ordering::Relaxed) {
        return Ok(handle.code_index.lock().await);
    }
    let mut idx_guard = handle.code_index.lock().await;
    if idx_guard.is_none() {
        let index_path = handle.root.join(".mdkb/code.sqlite");
        let mut facade = IndexFacade::open_or_create(&index_path)
            .map_err(|e| mcp_error(format!("Failed to open code index: {e}")))?;
        let pipeline_config = crate::code::indexing::pipeline::PipelineConfig {
            ignore_patterns: handle.code_ignore_patterns.clone(),
            respect_gitignore: handle.config.code.indexing.respect_gitignore,
            ..Default::default()
        };
        facade = facade.with_config(pipeline_config);
        *idx_guard = Some(facade);
    }
    Ok(idx_guard)
}

// ── Tool impls ──────────────────────────────────────────────────────────────

/// `status` — returns the human-readable index status string. Callers wrap
/// this in the transport-appropriate envelope (CallToolResult or JSON-RPC).
pub async fn status_impl(handle: &RepoHandle) -> Result<String, McpError> {
    let mut store = hook_store(handle).await?;
    let mut ctx_guard = store.slot();
    let _hold = crate::core::SlotHold::start("status_impl");
    let mut output = crate::core::run_guarded_read(&mut ctx_guard, "status", |ctx| {
        let index_status = search::get_status(&ctx.conn)?;

        let mut output = format!(
            "## Index Status\n\nDocuments: {}\nStale: {}\nDB Size: {} bytes\n",
            index_status.documents, index_status.stale_documents, index_status.db_size_bytes
        );

        let coll_list = collections::list_collections(&ctx.conn)?;

        output.push_str(&format!("\n## Collections ({})\n\n", coll_list.len()));
        if coll_list.is_empty() {
            output.push_str("No collections configured. Markdown files are indexed via collections (use CLI: `mdkb collection add <name> <path>`).\n");
        } else {
            for coll in &coll_list {
                let doc_count =
                    collections::get_collection_document_count(&ctx.conn, &coll.name)?;
                let source_tag = if coll.source == "convention" {
                    "[convention]"
                } else {
                    "[manual]"
                };
                output.push_str(&format!(
                    "- {} {} ({}): {} docs, pattern: {}\n",
                    coll.name, source_tag, coll.path, doc_count, coll.pattern
                ));
            }
        }

        Ok(output)
    })
    .ok_or_else(|| mcp_error("Database not initialized"))?
    .map_err(|e| mcp_error(format!("Failed to get status: {e}")))?;
    drop(store);

    if let Ok(idx_guard) = acquire_handle_code_index(handle).await {
        if let Some(facade) = idx_guard.as_ref() {
            let symbols = facade.symbol_count();
            let files = facade.file_count();
            let relationships = facade.relationship_count();
            output.push_str(&format!(
                "\n## Code Index\n\nSymbols: {}\nFiles: {}\nRelationships: {}\n",
                symbols, files, relationships
            ));
            if symbols == 0 {
                output.push_str("\nNo symbols indexed yet. Run `update` to index source code.\n");
            }
        }
    }

    Ok(output)
}

/// `memory_delete` — delete a memory entry by id. Returns the human-readable
/// result string; callers wrap it for the transport.
pub async fn memory_delete_impl(
    handle: &RepoHandle,
    id: &str,
    dry_run: bool,
) -> Result<String, McpError> {
    memory::validate_entry_id(id).map_err(mcp_refusal)?;

    if dry_run {
        let mut store = hook_store(handle).await?;
        let mut ctx_guard = store.slot();
        let _hold = crate::core::SlotHold::start("memory_delete_impl");
        let exists =
            crate::core::run_guarded_read(&mut ctx_guard, "memory delete dry run", |ctx| {
                memory::get_entry_without_tracking(&ctx.conn, id)
            })
            .ok_or_else(|| mcp_error("Database not initialized"))?
            .map_err(|e| mcp_store_error("Failed to check existing entry", e))?
            .is_some();
        return Ok(if exists {
            format!("dry-run: would delete memory entry '{id}'")
        } else {
            format!("dry-run: memory entry '{id}' not found")
        });
    }

    ensure_handle_context(handle).await?;
    let deleted = run_handle_memory_mutation(&handle.ctx, "memory delete", |ctx| {
        // Literally the same door as `mdkb memory rm`, not a copy of it: the
        // archive-then-delete order that keeps a retired entry from being
        // re-imported must not exist twice.
        crate::core::memory::handle_memory_rm(ctx, id)
            .map_err(|e| mcp_store_error("Failed to delete memory entry", e))
    })
    .await?;

    Ok(if deleted {
        format!("Deleted memory entry '{id}'.")
    } else {
        format!("Memory entry '{id}' not found.")
    })
}

/// `memory_confirm` — judge an injected prior or verify an ordinary entry.
/// A prior also accepts `misfired` when its lesson is true but its trigger was
/// out of context; ordinary entries accept `confirmed` or `refuted`.
pub async fn memory_confirm_impl(
    handle: &RepoHandle,
    id: &str,
    outcome: &str,
) -> Result<String, McpError> {
    memory_confirm_impl_for_session(handle, id, outcome, None).await
}

pub async fn memory_confirm_impl_for_session(
    handle: &RepoHandle,
    id: &str,
    outcome: &str,
    session: Option<&str>,
) -> Result<String, McpError> {
    ensure_handle_context(handle).await?;

    run_handle_memory_mutation(&handle.ctx, "memory confirm", |ctx| {
        if let Some(message) = crate::store::priors::record_model_verdict(
            &ctx.conn,
            id,
            outcome,
            session,
            chrono::Utc::now().timestamp(),
        )
        .map_err(|e| mcp_store_error("Failed to judge prior", e))?
        {
            return Ok(message);
        }
        let delta = memory::outcome_to_delta(outcome).map_err(|e| mcp_error(e.to_string()))?;
        let tx = ctx
            .conn
            .unchecked_transaction()
            .map_err(|e| mcp_store_error("Failed to confirm memory entry", e))?;
        let message = memory::confirm_entry(&tx, id, delta)
            .map_err(|e| mcp_store_error("Failed to confirm memory entry", e))?;
        crate::store::priors::apply_belief_from_memory(&tx, id, delta)
            .map_err(|e| mcp_store_error("Failed to confirm prior belief", e))?;
        tx.commit()
            .map_err(|e| mcp_store_error("Failed to confirm memory entry", e))?;
        Ok(message)
    })
    .await
}

/// Generic error returned for any `source_file` rejection (missing,
/// out-of-root, oversized, or permission-denied). Kept identical across all
/// causes so the response never leaks OS file-existence/permission info.
const SOURCE_FILE_ERROR: &str = "source_file is invalid or inaccessible";

/// Maximum size (in bytes) of a `source_file` that `memory_write` will read.
/// Enforced against file metadata length before any content is read, so an
/// oversized file is rejected without ever being loaded into memory.
const MAX_SOURCE_FILE_BYTES: u64 = 1024 * 1024;

/// Core logic for writing a single memory entry. Used by both
/// Resolve `source_file` → content. Returns `(content, source_path)`.
/// Errors if both content and source_file are provided.
///
/// `root` is the repo root the caller is scoped to; `source_file` must
/// canonicalize to a path under it (symlink escapes included) or the read is
/// rejected with a generic error.
fn resolve_source_file(
    root: &std::path::Path,
    content: &str,
    source_file: Option<&str>,
) -> Result<(String, Option<String>), McpError> {
    match source_file {
        Some(_) if !content.is_empty() => Err(mcp_error(
            "Cannot specify both content and source_file — use one or the other",
        )),
        Some(path) => {
            let canonical_root = root
                .canonicalize()
                .map_err(|_| mcp_error(SOURCE_FILE_ERROR))?;
            let abs = std::path::Path::new(path)
                .canonicalize()
                .map_err(|_| mcp_error(SOURCE_FILE_ERROR))?;
            if !abs.starts_with(&canonical_root) {
                return Err(mcp_error(SOURCE_FILE_ERROR));
            }
            let metadata = std::fs::metadata(&abs).map_err(|_| mcp_error(SOURCE_FILE_ERROR))?;
            if metadata.len() > MAX_SOURCE_FILE_BYTES {
                return Err(mcp_error(SOURCE_FILE_ERROR));
            }
            let text = std::fs::read_to_string(&abs).map_err(|_| mcp_error(SOURCE_FILE_ERROR))?;
            Ok((text, Some(abs.to_string_lossy().to_string())))
        }
        None if content.is_empty() => {
            Err(mcp_error("Either content or source_file must be provided"))
        }
        None => Ok((content.to_string(), None)),
    }
}

/// Compute a query embedding off the async runtime. ONNX inference is
/// CPU-bound (10-100ms); running it while the per-repo `ctx` mutex is held
/// stalls a tokio worker and serializes every call on that repo. This mirrors
/// the `spawn_blocking`-before-lock pattern in `memory_write_impl`. On failure
/// returns `None` (with a warn) so callers transparently fall back to BM25.
async fn embed_query_off_lock(
    query: &str,
    model: crate::llm::embeddings::Model,
) -> Option<crate::llm::embeddings::Vector> {
    let query = query.to_string();
    let result = tokio::task::spawn_blocking(move || {
        crate::llm::service_for(model, false).and_then(|s| s.query(&query))
    })
    .await;
    match result {
        Ok(Ok(emb)) => Some(emb),
        Ok(Err(e)) => {
            tracing::warn!("query embedding failed, falling back to BM25-only: {e}");
            None
        }
        Err(e) => {
            tracing::warn!("query embedding task panicked, falling back to BM25-only: {e}");
            None
        }
    }
}

/// `memory_write` — create or update a single memory entry. Wraps
/// [`crate::core::memory::write_memory`] with `RepoHandle` ctx acquisition.
///
/// Embedding is generated **before** the ctx lock is acquired so that
/// CPU-bound ONNX inference (10–100 ms) never blocks the tokio executor
/// while holding the Mutex guard.
pub async fn memory_write_impl(
    handle: &RepoHandle,
    entry: &MemoryWriteBatchEntry,
    session: Option<&str>,
    dry_run: bool,
) -> Result<String, McpError> {
    ensure_handle_context(handle).await?;

    // Resolve source_file off the runtime — it does blocking fs canonicalize +
    // read (up to MAX_SOURCE_FILE_BYTES), which shouldn't stall a tokio worker.
    let (content, source_path) = {
        let root = handle.root.clone();
        let content_in = entry.content.clone();
        let source_file_in = entry.source_file.clone();
        tokio::task::spawn_blocking(move || {
            resolve_source_file(&root, &content_in, source_file_in.as_deref())
        })
        .await
        .map_err(|e| mcp_error(format!("source_file resolution task panicked: {e}")))??
    };

    // Pre-compute embedding outside the lock — ONNX is CPU-bound. Skipped for
    // dry-run, which returns before any embedding or write happens.
    let embedding = if dry_run {
        None
    } else {
        let embed_text = format!("{} {}", entry.title, content);
        let model = handle.config.embedding.model;
        tokio::task::spawn_blocking(move || {
            crate::llm::service_for(model, false)
                .ok()
                .and_then(|svc| svc.query(&embed_text).ok())
        })
        .await
        .unwrap_or(None)
    };

    let relations = entry
        .relates
        .iter()
        .map(|edge| crate::core::memory::WriteRelation {
            relation: edge.relation.clone(),
            target: edge.target.clone(),
            target_kind: edge.target_kind.clone(),
        })
        .collect::<Vec<_>>();
    let input = crate::core::memory::WriteMemoryInput {
        id: &entry.id,
        title: &entry.title,
        content: &content,
        entry_type: &entry.entry_type,
        source_type: entry.source_type.as_deref(),
        tags: &entry.tags,
        triggers: entry.triggers.as_deref(),
        ttl: entry.ttl,
        due_in: entry.due_in,
        embedding: embedding.as_ref(),
        // Already embedded off the lock above: letting `write_memory` do it
        // would run ONNX on the runtime thread holding the context.
        embed_when_missing: false,
        source_path: source_path.as_deref(),
        relates: &relations,
        session,
        agent: entry.agent.as_deref(),
        on_conflict: entry.on_conflict.as_deref(),
        dry_run,
    };

    if dry_run {
        let mut ctx_guard = handle.ctx.lock().await;
        let _hold = crate::core::SlotHold::start("memory_write_impl");
        let ctx = ctx_guard
            .as_ref()
            .ok_or_else(|| mcp_error("Database not initialized"))?;
        let result = crate::core::memory::write_memory(&ctx.conn, input)
            .map_err(|error| mcp_store_error("Memory write failed", error));
        close_context_on_reported_corruption(&mut ctx_guard, "memory write dry run", result)
    } else {
        let id = input.id;
        run_handle_memory_mutation(&handle.ctx, "memory write", |ctx| {
            let mut output = crate::core::memory::write_memory(&ctx.conn, input)
                .map_err(|error| mcp_store_error("Memory write failed", error))?;
            if let Some(warning) = crate::core::memory::deferred_embedding_warning(ctx, id)
                .map_err(|error| mcp_store_error("Memory embedding status failed", error))?
            {
                output.push('\n');
                output.push_str(&warning);
            }
            // Same door as `mdkb memory add`: the file exists the moment the
            // row does, instead of at the next sync.
            crate::core::memory_sync::project_after_write(ctx, id, chrono::Utc::now().timestamp());
            Ok(output)
        })
        .await
    }
}

/// `memory_write_batch` — create or update up to 20 entries in one call.
/// Returns `(joined_output, count)`. Enforces empty/limit guards before
/// touching the DB.
///
/// All embeddings are generated **before** the ctx lock is acquired so that
/// CPU-bound ONNX inference never blocks the tokio executor while holding
/// the Mutex guard.
pub async fn memory_write_batch_impl(
    handle: &RepoHandle,
    entries: &[MemoryWriteBatchEntry],
    session: Option<&str>,
    dry_run: bool,
) -> Result<(String, usize), McpError> {
    if entries.is_empty() {
        return Err(mcp_error("entries array must not be empty"));
    }
    if entries.len() > 20 {
        return Err(mcp_error("max 20 entries per batch"));
    }

    ensure_handle_context(handle).await?;

    // Resolve source_file → content for all entries before computing embeddings,
    // off the runtime (blocking fs canonicalize + read per entry).
    let resolved: Vec<(String, Option<String>)> = {
        let root = handle.root.clone();
        let inputs: Vec<(String, Option<String>)> = entries
            .iter()
            .map(|e| (e.content.clone(), e.source_file.clone()))
            .collect();
        tokio::task::spawn_blocking(move || {
            inputs
                .iter()
                .map(|(content, sf)| resolve_source_file(&root, content, sf.as_deref()))
                .collect::<Result<_, _>>()
        })
        .await
        .map_err(|e| mcp_error(format!("source_file resolution task panicked: {e}")))??
    };

    // Pre-compute embeddings for all entries outside the lock — ONNX is CPU-bound.
    // Skipped for dry-run, which returns before any embedding or write happens.
    let embeddings: Vec<Option<crate::llm::embeddings::Vector>> = if dry_run {
        vec![None; entries.len()]
    } else {
        let embed_texts: Vec<String> = entries
            .iter()
            .zip(resolved.iter())
            .map(|(e, (content, _))| format!("{} {}", e.title, content))
            .collect();
        let model = handle.config.embedding.model;
        tokio::task::spawn_blocking(move || match crate::llm::service_for(model, false) {
            Ok(svc) => embed_texts
                .iter()
                .map(|text| svc.query(text).ok())
                .collect(),
            Err(_) => vec![None; embed_texts.len()],
        })
        .await
        .unwrap_or_else(|_| vec![None; entries.len()])
    };

    let run = |ctx: &Context| {
        let mut results = Vec::with_capacity(entries.len());
        for ((entry, (content, source_path)), embedding) in
            entries.iter().zip(resolved.iter()).zip(embeddings)
        {
            let relations = entry
                .relates
                .iter()
                .map(|edge| crate::core::memory::WriteRelation {
                    relation: edge.relation.clone(),
                    target: edge.target.clone(),
                    target_kind: edge.target_kind.clone(),
                })
                .collect::<Vec<_>>();
            let mut result = crate::core::memory::write_memory(
                &ctx.conn,
                crate::core::memory::WriteMemoryInput {
                    id: &entry.id,
                    title: &entry.title,
                    content,
                    entry_type: &entry.entry_type,
                    source_type: entry.source_type.as_deref(),
                    tags: &entry.tags,
                    triggers: entry.triggers.as_deref(),
                    ttl: entry.ttl,
                    due_in: entry.due_in,
                    embedding: embedding.as_ref(),
                    // Batch-embedded off the lock above, for the same reason.
                    embed_when_missing: false,
                    source_path: source_path.as_deref(),
                    relates: &relations,
                    session,
                    agent: entry.agent.as_deref(),
                    on_conflict: entry.on_conflict.as_deref(),
                    dry_run,
                },
            )
            .map_err(|error| mcp_store_error("Memory write failed", error))?;
            if !dry_run {
                if let Some(warning) =
                    crate::core::memory::deferred_embedding_warning(ctx, &entry.id)
                        .map_err(|error| mcp_store_error("Memory embedding status failed", error))?
                {
                    result.push('\n');
                    result.push_str(&warning);
                }
                crate::core::memory_sync::project_after_write(
                    ctx,
                    &entry.id,
                    chrono::Utc::now().timestamp(),
                );
            }
            results.push(result);
        }

        let count = results.len();
        Ok((results.join("\n"), count))
    };

    if dry_run {
        let mut ctx_guard = handle.ctx.lock().await;
        let _hold = crate::core::SlotHold::start("memory_write_batch_impl");
        let ctx = ctx_guard
            .as_ref()
            .ok_or_else(|| mcp_error("Database not initialized"))?;
        let result = run(ctx);
        close_context_on_reported_corruption(&mut ctx_guard, "memory write batch dry run", result)
    } else {
        run_handle_memory_mutation(&handle.ctx, "memory write batch", run).await
    }
}

/// The most entries one `memory_list` call returns, whatever `limit` asks.
pub const MEMORY_LIST_MAX_LIMIT: usize = 200;

/// `memory_list` — list active memory entries sorted by `sort` ("recent" |
/// "popular" | "newest"). Returns `(rendered_text, entry_count)` so callers
/// can record search metrics.
pub async fn memory_list_impl(
    handle: &RepoHandle,
    limit: usize,
    sort: &str,
) -> Result<(String, usize), McpError> {
    let sort_order: memory::MemorySortOrder = sort.parse().map_err(mcp_error)?;
    let limit = limit.min(MEMORY_LIST_MAX_LIMIT);

    let mut store = hook_store(handle).await?;
    let mut ctx_guard = store.slot();
    let _hold = crate::core::SlotHold::start("memory_list_impl");
    let entries = crate::core::run_guarded_read(&mut ctx_guard, "memory list", |ctx| {
        memory::list_entries_sorted(
            &ctx.conn,
            limit,
            sort_order,
            Some(memory::EntryStatus::Active),
        )
    })
    .ok_or_else(|| mcp_error("Database not initialized"))?
    .map_err(|e| mcp_error(format!("Failed to list memory entries: {e}")))?;

    if entries.is_empty() {
        return Ok(("No memory entries.".to_string(), 0));
    }

    let mut out = format!("Found {} memory entries:\n\n", entries.len());
    for e in &entries {
        let tags = e
            .tags
            .iter()
            .map(|t| format!("#{t}"))
            .collect::<Vec<_>>()
            .join(" ");
        let ttl_info = format_ttl_info(e.expires_at);
        out.push_str(&format!(
            "- [{}] {} ({}, {}{}): {} {}\n",
            e.entry_type,
            e.id,
            e.title,
            relative_time_ago(e.updated_at),
            ttl_info,
            truncate_text(&e.content, 80),
            tags,
        ));
    }
    let count = entries.len();
    Ok((out, count))
}

/// `search` — single-repo hybrid search. Routes by `params.scope`:
/// "docs", "memory", "code", "symbols", or `None` (docs+memory). Returns
/// `(rendered_text, result_count)`. Cross-repo (`root="*"`) lives in
/// `cross_repo_search_impl`.
/// Append the index-empty hint when a search returned nothing AND the store
/// really is empty (0 docs, 0 memory) — so an empty result after autoheal
/// quarantine reads as "run `mdkb update`", not "nothing matched".
fn append_empty_index_hint(
    output: &mut String,
    count: usize,
    conn: &rusqlite::Connection,
) -> crate::Result<()> {
    if count == 0 && crate::store::search::index_is_empty(conn)? {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(crate::store::search::INDEX_EMPTY_HINT);
    }
    Ok(())
}

pub async fn search_impl(
    handle: &RepoHandle,
    params: &SearchParams,
) -> Result<(String, usize), McpError> {
    let scope = params
        .scope
        .as_deref()
        .map(crate::mcp::tools::SearchScope::try_from)
        .transpose()
        .map_err(|()| {
            let invalid = params.scope.as_deref().unwrap_or_default();
            let valid = crate::mcp::tools::SearchScope::ALL
                .map(crate::mcp::tools::SearchScope::as_str)
                .join(", ");
            mcp_error(format!("Invalid scope: '{invalid}'. Valid: {valid}."))
        })?;
    let limit = params.limit.min(100);
    let alternatives = params.patterns.as_deref().unwrap_or(&[]);
    if !alternatives.is_empty() && !params.query.is_empty() {
        return Err(mcp_error("Choose query or patterns, not both"));
    }
    if !alternatives.is_empty()
        && !matches!(
            scope,
            Some(crate::mcp::tools::SearchScope::Source | crate::mcp::tools::SearchScope::Literals)
        )
    {
        return Err(mcp_error("patterns are for source/literals only"));
    }
    if params.regex && scope != Some(crate::mcp::tools::SearchScope::Source) {
        return Err(mcp_error("regex is for source only"));
    }
    if params.path.is_some()
        && !matches!(
            scope,
            Some(
                crate::mcp::tools::SearchScope::Source
                    | crate::mcp::tools::SearchScope::Literals
                    | crate::mcp::tools::SearchScope::Symbols
                    | crate::mcp::tools::SearchScope::Duplicates
            )
        )
    {
        return Err(mcp_invalid("path is not supported for this corpus"));
    }
    if params.file.is_some() {
        return Err(mcp_invalid(
            crate::core::search_contract::REMOVED_FILE_FILTER,
        ));
    }
    if params
        .contract
        .as_deref()
        .is_some_and(|version| version != "v2")
    {
        return Err(mcp_error("contract accepts only v2"));
    }
    if params.query.trim().is_empty()
        && alternatives.is_empty()
        && !matches!(
            scope,
            Some(crate::mcp::tools::SearchScope::Duplicates) | None
        )
    {
        return Err(mcp_error("This scope needs query or patterns"));
    }
    match scope {
        Some(crate::mcp::tools::SearchScope::Source) => {
            let patterns = if alternatives.is_empty() {
                vec![params.query.clone()]
            } else {
                alternatives.to_vec()
            };
            let result = crate::core::source_search::search(
                &handle.root,
                crate::core::source_search::SourceRequest {
                    patterns: &patterns,
                    path: params.path.as_deref(),
                    regex: params.regex,
                    ignore_case: params.ignore_case,
                    limit,
                },
            )
            .map_err(|error| {
                if error.is_validation_refusal() {
                    mcp_invalid(error.to_string())
                } else {
                    mcp_error(format!("Source search failed: {error}"))
                }
            })?;
            let count = result.hits.len();
            let output = serde_json::to_string_pretty(&result)
                .map_err(|error| mcp_error(error.to_string()))?;
            Ok((output, count))
        }
        Some(crate::mcp::tools::SearchScope::Literals) => {
            let patterns = if alternatives.is_empty() {
                vec![params.query.clone()]
            } else {
                alternatives.to_vec()
            };
            let result = crate::core::text_search::search_canonical(
                &handle.root,
                &patterns,
                params.ignore_case,
                params.path.as_deref(),
                limit,
            )
            .map_err(|error| mcp_error(format!("Literal search failed: {error}")))?;
            let count = result.hits.len();
            let output = serde_json::to_string_pretty(&result)
                .map_err(|error| mcp_error(error.to_string()))?;
            Ok((output, count))
        }
        Some(crate::mcp::tools::SearchScope::Knowledge) => {
            let query_embedding =
                embed_query_off_lock(&params.query, handle.config.embedding.model).await;
            let mut store = hook_store(handle).await?;
            let mut ctx_guard = store.slot();
            let (docs, memories) =
                crate::core::run_guarded_read(&mut ctx_guard, "knowledge search", |ctx| {
                    let docs = handle_hybrid_search(
                        ctx,
                        &params.query,
                        limit.saturating_add(1),
                        params.collection.as_deref(),
                        params.include_superseded,
                    )?;
                    let memories = memory::search_entries_recall_labelled(
                        &ctx.conn,
                        &params.query,
                        query_embedding.as_ref(),
                        limit.saturating_add(1),
                        None,
                        &handle.config.search.memory,
                    )?;
                    Ok((docs, memories))
                })
                .ok_or_else(|| mcp_error("Database not initialized"))?
                .map_err(|error| mcp_error(format!("Knowledge search failed: {error}")))?;
            let doc_count = docs.len().min(limit);
            let memory_count = memories.len().min(limit.saturating_sub(doc_count));
            let truncated = docs.len().saturating_add(memories.len()) > limit;
            let hits: Vec<_> =
                docs.iter()
                    .take(doc_count)
                    .map(|doc| serde_json::json!({"corpus": "docs", "value": doc}))
                    .chain(memories.iter().take(memory_count).map(
                        |entry| serde_json::json!({"corpus": "memory", "value": &entry.entry}),
                    ))
                    .collect();
            let output = serde_json::json!({
                "scope": "knowledge", "unit": "knowledge_result", "status": "partial",
                "coverage": {"reason": "indexed corpus freshness not verified"},
                "freshness": {"state": "unknown"}, "hits": hits, "truncated": truncated
            });
            Ok((output.to_string(), doc_count + memory_count))
        }
        Some(crate::mcp::tools::SearchScope::Docs) => {
            let mut store = hook_store(handle).await?;
            let mut ctx_guard = store.slot();
            let _hold = crate::core::SlotHold::start("search_impl");
            let results = crate::core::run_guarded_read(&mut ctx_guard, "document search", |ctx| {
                handle_hybrid_search(
                    ctx,
                    &params.query,
                    if params.contract.is_some() {
                        limit.saturating_add(1)
                    } else {
                        limit
                    },
                    params.collection.as_deref(),
                    params.include_superseded,
                )
            })
            .ok_or_else(|| mcp_error("Database not initialized"))?
            .map_err(|e| mcp_error(format!("Search failed: {e}")))?;

            if params.contract.as_deref() == Some("v2") {
                let output = crate::core::search_contract::indexed_envelope(
                    "docs",
                    "document",
                    &results,
                    limit,
                    results.len(),
                );
                return Ok((output.to_string(), results.len().min(limit)));
            }
            let top_score = results.first().map(|r| r.score);
            let mut output = format_search_results(&results, limit);
            if let Some(hint) = ood_hint(&params.query, results.len(), top_score) {
                output.push_str(hint);
            }
            crate::core::run_guarded_read(&mut ctx_guard, "empty-index hint", |ctx| {
                append_empty_index_hint(&mut output, results.len(), &ctx.conn)
            })
            .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?
            .map_err(|e| mcp_store_error("Failed to inspect index state", e))?;
            Ok((output, results.len()))
        }
        Some(crate::mcp::tools::SearchScope::Memory) => {
            let query_embedding =
                embed_query_off_lock(&params.query, handle.config.embedding.model).await;
            let mut store = hook_store(handle).await?;
            let mut ctx_guard = store.slot();
            let _hold = crate::core::SlotHold::start("search_impl");
            let entries = crate::core::run_guarded_read(&mut ctx_guard, "memory search", |ctx| {
                memory::search_entries_recall_labelled(
                    &ctx.conn,
                    &params.query,
                    query_embedding.as_ref(),
                    if params.contract.is_some() {
                        limit.saturating_add(1)
                    } else {
                        limit
                    },
                    None,
                    &handle.config.search.memory,
                )
            })
            .ok_or_else(|| mcp_error("Database not initialized"))?
            .map_err(|e| mcp_error(format!("Memory search failed: {e}")))?;
            let entries: Vec<memory::MemoryEntry> =
                entries.into_iter().map(|result| result.entry).collect();
            let entries = apply_min_confidence(entries, params.min_confidence);

            if params.contract.as_deref() == Some("v2") {
                let output = crate::core::search_contract::indexed_envelope(
                    "memory",
                    "memory_entry",
                    &entries,
                    limit,
                    entries.len(),
                );
                return Ok((output.to_string(), entries.len().min(limit)));
            }
            let mut output = format_memory_search_results(&entries);
            if let Some(hint) = ood_hint(&params.query, entries.len(), None) {
                output.push_str(hint);
            }
            crate::core::run_guarded_read(&mut ctx_guard, "empty-index hint", |ctx| {
                append_empty_index_hint(&mut output, entries.len(), &ctx.conn)
            })
            .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?
            .map_err(|e| mcp_store_error("Failed to inspect index state", e))?;
            Ok((output, entries.len()))
        }
        None => {
            let query_embedding =
                embed_query_off_lock(&params.query, handle.config.embedding.model).await;
            let mut store = hook_store(handle).await?;
            let mut ctx_guard = store.slot();
            let _hold = crate::core::SlotHold::start("search_impl");
            let (doc_results, mem_entries) =
                crate::core::run_guarded_read(&mut ctx_guard, "combined search", |ctx| {
                    let docs = handle_hybrid_search(
                        ctx,
                        &params.query,
                        limit,
                        params.collection.as_deref(),
                        params.include_superseded,
                    )?;
                    let memories = memory::search_entries_recall_labelled(
                        &ctx.conn,
                        &params.query,
                        query_embedding.as_ref(),
                        limit,
                        None,
                        &handle.config.search.memory,
                    )?;
                    Ok((docs, memories))
                })
                .ok_or_else(|| mcp_error("Database not initialized"))?
                .map_err(|e| mcp_error(format!("Search failed: {e}")))?;
            let mem_entries: Vec<memory::MemoryEntry> =
                mem_entries.into_iter().map(|result| result.entry).collect();
            let mem_entries = apply_min_confidence(mem_entries, params.min_confidence);

            let total = doc_results.len() + mem_entries.len();
            let top_score = doc_results.first().map(|r| r.score);

            let mut output = if total == 0 {
                String::new()
            } else {
                let mut s = String::new();
                if !doc_results.is_empty() {
                    s.push_str(&format_search_results(&doc_results, limit));
                }
                if !mem_entries.is_empty() {
                    if !doc_results.is_empty() {
                        s.push_str("\n## Memory\n\n");
                    }
                    s.push_str(&format_memory_search_results(&mem_entries));
                }
                s
            };
            if let Some(hint) = ood_hint(&params.query, total, top_score) {
                output.push_str(hint);
            }
            crate::core::run_guarded_read(&mut ctx_guard, "empty-index hint", |ctx| {
                append_empty_index_hint(&mut output, total, &ctx.conn)
            })
            .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?
            .map_err(|e| mcp_store_error("Failed to inspect index state", e))?;
            Ok((output, total))
        }
        Some(
            crate::mcp::tools::SearchScope::Code
            | crate::mcp::tools::SearchScope::SemanticCode
            | crate::mcp::tools::SearchScope::Symbols,
        ) => {
            let mut idx_guard = acquire_handle_code_index(handle).await?;
            let Some(facade) = idx_guard.as_mut() else {
                return Ok(("Code index is being rebuilt, retry shortly.".to_string(), 0));
            };

            if matches!(
                scope,
                Some(
                    crate::mcp::tools::SearchScope::Code
                        | crate::mcp::tools::SearchScope::SemanticCode
                )
            ) {
                let code_limit = if scope == Some(crate::mcp::tools::SearchScope::Code) {
                    params.limit.min(5)
                } else {
                    limit
                };
                let results = crate::core::code::semantic_search_scoped(
                    facade,
                    &handle.config,
                    &params.query,
                    params.kind.as_deref(),
                    code_limit,
                    params.threshold,
                )
                .map_err(|e| mcp_error(e.to_string()))?;

                if scope == Some(crate::mcp::tools::SearchScope::SemanticCode) {
                    let count = results.len();
                    let response = serde_json::json!({
                        "scope": "semantic-code", "unit": "symbol", "status": "partial",
                        "coverage": {"reason": "semantic ranking is not exhaustive"},
                        "freshness": {"state": "unknown"}, "truncated": count == code_limit,
                        "hits": results.iter().map(|(symbol, score)| serde_json::json!({"symbol": symbol, "score": score})).collect::<Vec<_>>()
                    });
                    return Ok((response.to_string(), count));
                }
                if results.is_empty() {
                    return Ok(("No semantic matches found.".to_string(), 0));
                }
                let mut out = format!("Found {} semantic match(es):\n\n", results.len());
                for (sym, score) in &results {
                    out.push_str(&format_symbol(sym));
                    out.push_str(&format!("    Similarity: {score:.3}\n"));
                    out.push('\n');
                }
                let count = results.len();
                Ok((out, count))
            } else {
                let found = crate::core::code::search_symbols_scoped(
                    facade,
                    &params.query,
                    params.kind.as_deref(),
                    params.path.as_deref(),
                    limit,
                )
                .map_err(|e| mcp_error(e.to_string()))?;
                let symbols = found.symbols;

                if params.contract.as_deref() == Some("v2") {
                    let output = crate::core::search_contract::indexed_envelope(
                        "symbols",
                        "symbol",
                        &symbols,
                        limit,
                        found.total,
                    );
                    return Ok((output.to_string(), symbols.len()));
                }
                if symbols.is_empty() {
                    let total = facade.symbol_count();
                    return Ok((
                        format!(
                            "0 matches ({total} symbols indexed). {}",
                            symbol_miss_hint(&params.query)
                        ),
                        0,
                    ));
                }
                let rel_paths: Vec<String> = symbols
                    .iter()
                    .map(|s| s.file_path.to_string())
                    .collect::<std::collections::HashSet<_>>()
                    .into_iter()
                    .collect();
                let token_map = facade.get_file_token_estimates(&rel_paths);
                let mut out = if found.total > symbols.len() {
                    format!(
                        "Showing {} of {} symbol(s) — narrow with kind/file, or raise limit:\n\n",
                        symbols.len(),
                        found.total,
                    )
                } else {
                    format!("Found {} symbol(s):\n\n", symbols.len())
                };
                for sym in &symbols {
                    out.push_str(&format_symbol_with_file_tokens(
                        sym,
                        token_map.get(sym.file_path.as_ref()).copied(),
                    ));
                    out.push('\n');
                }
                let count = symbols.len();
                Ok((out, count))
            }
        }
        Some(crate::mcp::tools::SearchScope::Duplicates) => {
            // The audit reads the code index off its own read-only connection,
            // so it does not take the code-index guard the other code scopes
            // need. It does take the memory connection, for the ignore-list.
            let mut store = hook_store(handle).await?;
            let mut ctx_guard = store.slot();
            let _hold = crate::core::SlotHold::start("search_impl");
            let report =
                crate::core::run_guarded_read(&mut ctx_guard, "duplication audit", |ctx| {
                    crate::core::dup::handle_dup(
                        &handle.root,
                        Some(&ctx.conn),
                        &handle.config,
                        &crate::core::dup::DupOverrides {
                            // No `semantic` field on the MCP schema: it would be
                            // charged on every turn for an audit run rarely.
                            // `threshold` is the opt-in, and it is the only
                            // knob the pass has.
                            semantic: false,
                            threshold: params.threshold,
                            min_nodes: None,
                            // An empty query sweeps the repository; `path` is what
                            // narrows it, matching `mdkb code dup --file`.
                            file: params.path.clone(),
                            since: params.since.clone(),
                        },
                    )
                })
                .ok_or_else(|| mcp_error("Database not initialized"))?
                .map_err(|e| mcp_error(format!("Duplication audit failed: {e}")))?;

            Ok((report.markdown.clone(), report.clusters()))
        }
    }
}

/// Turn a raw `root` value into the roots it names, for every caller that has a
/// registry behind it.
///
/// The single bridge between [`RootSelector`], which knows the grammar and no
/// daemon, and [`RepoRegistry`], which knows the repos and no grammar. Both the
/// per-repo path (`resolve_handle`) and the fan-out come through here, so the
/// string is interpreted in exactly one place.
///
/// `known` is the map unioned with whatever is open. `get_or_open` records
/// every handle it opens, so the two agree in practice; the union is kept so a
/// handle inserted by any other path is reachable by `root="*"` rather than
/// invisible. Reading the handle table does not `touch()` it, so LRU recency is
/// unchanged.
/// What a `root` selector resolved to, and what it resolved against.
///
/// `known + discovered` is the denominator: `roots` is only what the selector
/// picked, and reporting "2 of 2" for a two-item list is the same false
/// confidence the coverage footer exists to destroy. The two are kept apart
/// because they are not the same claim: a known repo is one the daemon has
/// opened or been told about, a discovered one is a store found on disk under
/// a known root.
#[derive(Debug)]
pub struct ResolvedRoots {
    pub selector: RootSelector,
    pub roots: Vec<std::path::PathBuf>,
    pub known: usize,
    pub discovered: usize,
    /// Roots `*` left out because their scope differs from the caller's.
    pub excluded_by_scope: usize,
    /// `*:all` also searches the `claude_sessions` collections.
    pub include_sessions: bool,
}

pub fn resolve_root_selector(
    registry: &RepoRegistry,
    root: Option<&str>,
    scope: &[std::path::PathBuf],
) -> Result<ResolvedRoots, McpError> {
    let selector = RootSelector::parse_at(
        root,
        scope
            .first()
            .map_or(std::path::Path::new("."), |p| p.as_path()),
    )
    .map_err(mcp_invalid)?;
    let open: Vec<std::path::PathBuf> = registry
        .all_handles()
        .iter()
        .map(|handle| handle.root.clone())
        .collect();
    // An ignored root is ignored everywhere, including as the open fallback.
    let open = {
        let mut set: std::collections::BTreeSet<_> = open.into_iter().collect();
        registry.retain_unignored(&mut set);
        set.into_iter().collect::<Vec<_>>()
    };
    // Discovery is a recursive walk of every known root. Pay it only for the
    // selectors whose answer it can change: paths probe only their ancestors.
    // Walking 9355 directories to confirm that is latency charged to every
    // interactive call for nothing.
    let known: Vec<std::path::PathBuf> = {
        let mut set: std::collections::BTreeSet<std::path::PathBuf> = if selector.needs_discovery()
        {
            registry
                .discoverable_roots_under(scope)
                .into_iter()
                .collect()
        } else {
            registry.known_roots().into_iter().collect()
        };
        set.extend(open.iter().cloned());
        registry.retain_unignored(&mut set);
        set.into_iter().collect()
    };
    // A `root`-less call means the workspace the client declared and every
    // store nested beneath it, not whatever happens to hold a live handle.
    let open = if selector == RootSelector::Default {
        crate::mcp::tools::default_roots(scope, &known, &open)
    } else {
        open
    };
    // Only the selectors that filter by scope pay for reading it.
    let policy = if selector.is_wildcard() {
        registry.scope_policy()
    } else {
        crate::daemon::scope::ScopePolicy::default()
    };
    let ScopedRoots {
        roots,
        excluded,
        include_sessions,
    } = selector
        .resolve_scoped(&known, &open, &policy, scope)
        .map_err(mcp_invalid)?;
    let mapped: std::collections::BTreeSet<std::path::PathBuf> = registry
        .known_roots()
        .into_iter()
        .chain(registry.all_handles().iter().map(|h| h.root.clone()))
        .collect();
    let discovered = known.iter().filter(|r| !mapped.contains(*r)).count();
    Ok(ResolvedRoots {
        selector,
        roots,
        known: known.len() - discovered,
        discovered,
        excluded_by_scope: excluded,
        include_sessions,
    })
}

/// The one repo a tool that cannot fan out means, or the reason it has none.
///
/// Every selector policy lives here rather than at the call site, so `get`,
/// `graph` and `memory_write` cannot disagree about what `root` means.
///
/// - `*` is refused for what it means, not for how many repos it happens to
///   resolve to: on a daemon with one repo open it would silently answer as if
///   the caller had named that repo.
/// - A `root`-less call resolves to the declared workspace when that path is
///   itself a store ([`workspace_anchor`]). The stores nested under it are the
///   fan-out's business, not this one's.
/// - Anything else that names several repos is the caller's choice to make,
///   and the error makes it makeable: the count, and a capped sample of paths.
pub fn resolve_single_root(
    registry: &RepoRegistry,
    root: Option<&str>,
    scope: &[std::path::PathBuf],
) -> Result<std::path::PathBuf, McpError> {
    single_root(resolve_root_selector(registry, root, scope)?, scope)
}

/// The same choice, made from a resolution the caller already has.
///
/// `search` resolves the selector itself to decide whether to fan out. Calling
/// [`resolve_single_root`] afterwards resolved it a second time, and the two
/// resolutions read the registry at different instants: a repo registered
/// between them changed the answer under a caller who had asked once.
pub fn single_root(
    resolution: ResolvedRoots,
    scope: &[std::path::PathBuf],
) -> Result<std::path::PathBuf, McpError> {
    let ResolvedRoots {
        selector, roots, ..
    } = resolution;
    if selector.is_wildcard() {
        return Err(mcp_invalid(RootSelector::wildcard_rejection()));
    }
    match roots.len() {
        0 => Err(mcp_invalid(
            "No repos registered. Register a repo or provide MCP roots/list.",
        )),
        1 => Ok(roots[0].clone()),
        // No `root` and several repos in scope is a different fact from a
        // selector that named several: the caller has not chosen yet, and the
        // workspace it declared may already be the choice.
        _ if selector == RootSelector::Default => {
            crate::mcp::tools::workspace_anchor(scope, &roots).ok_or_else(|| {
                // A workspace holding a hierarchy of stores can reach dozens,
                // so the list is capped — every path here is charged on a turn
                // that produced no answer, and the count plus a sample is what
                // the caller needs to pick one.
                const SHOWN: usize = 5;
                let names: Vec<_> = roots
                    .iter()
                    .take(SHOWN)
                    .map(|p| p.display().to_string())
                    .collect();
                let more = roots.len().saturating_sub(names.len());
                // Only `search` accepts `*`. Every caller of this function reads or
                // writes one repository and refuses `*`, so naming it here sent
                // the caller to an argument the same tool rejects (story 101-645e).
                let tail = if more > 0 {
                    format!(", and {more} more. The repos tool lists every known root")
                } else {
                    String::new()
                };
                mcp_invalid(format!(
                    "{} repos are in scope. Specify root: {}{tail}.",
                    roots.len(),
                    names.join(", ")
                ))
            })
        }
        n => Err(mcp_invalid(RootSelector::multi_root_rejection(n))),
    }
}

/// Why a repo was not searched.
///
/// A store older than this binary is not a fault, and every one of them has the
/// same remedy, so the footer reports them in one line instead of a paragraph
/// each. Everything else carries the store's own words.
enum Skip {
    SchemaOutdated,
    Other(String),
}

impl From<String> for Skip {
    fn from(why: String) -> Self {
        Self::Other(why)
    }
}

/// What the fan-out learned about one repo.
///
/// `Err` is "not searched, and here is why". A repo that could not be read is
/// NOT an empty repo, and collapsing the two is the defect this type exists to
/// prevent: "No results across repos" used to be the answer both for a search
/// that found nothing and for a store this binary refused to open.
struct RepoOutcome {
    root: std::path::PathBuf,
    results: std::result::Result<Vec<SearchResult>, Skip>,
    no_collections: bool,
}

/// How many paths a footer list may name before it says "and N more".
///
/// Every path here is charged on the turn, and on a "no results" answer it is
/// charged for nothing. `resolve_handle` caps its list at the same number for
/// the same reason.
const COVERAGE_SHOWN: usize = 5;

/// One footer list: the caller's header, then at most [`COVERAGE_SHOWN`] lines.
fn format_coverage_list(header: &str, lines: &[String]) -> String {
    let mut out = format!("**{header}:**\n");
    for line in lines.iter().take(COVERAGE_SHOWN) {
        out.push_str(&format!("- {line}\n"));
    }
    let more = lines.len().saturating_sub(COVERAGE_SHOWN);
    if more > 0 {
        out.push_str(&format!("- …and {more} more\n"));
    }
    out
}

/// The one line that names every store skipped for being older than this
/// binary, and the command that fixes all of them. Names, not paths: the path
/// is one `mdkb status` away, and this line is charged on every
/// fan-out until the stores are migrated.
fn format_outdated_line(outdated: &[std::path::PathBuf]) -> String {
    let names: Vec<String> = outdated
        .iter()
        .take(COVERAGE_SHOWN)
        .map(|root| {
            root.file_name().map_or_else(
                || root.display().to_string(),
                |n| n.to_string_lossy().into(),
            )
        })
        .collect();
    let more = outdated.len().saturating_sub(names.len());
    let tail = if more > 0 {
        format!(", …and {more} more")
    } else {
        String::new()
    };
    format!(
        "**Schema outdated, not searched ({}):** {}{tail}. Run `mdkb repos refresh --only outdated`.\n",
        outdated.len(),
        names.join(", ")
    )
}

/// The coverage footer: what was read, out of what, and what was not.
///
/// Always emitted, including when every repo was searched. The denominator is
/// what makes an empty result readable — without it, a reader cannot tell a
/// query that matched nothing from a fan-out that only looked at one repo.
///
/// The sentence is worded from the selector, because the selector decides what
/// "all" means. `*` is every repo the daemon knows, so its denominator IS the
/// total. A list, or a rootless call narrowed to one workspace, is a
/// deliberately partial selection: reporting it as "2 of 2" reads as complete
/// coverage, which is the false confidence this footer was added to destroy.
fn format_cross_repo_coverage(
    searched: usize,
    resolution: &ResolvedRoots,
    skipped: &[(std::path::PathBuf, String)],
    outdated: &[std::path::PathBuf],
    no_collections: &[std::path::PathBuf],
) -> String {
    let selected = resolution.roots.len();
    let (known, discovered) = (resolution.known, resolution.discovered);
    let counted = if discovered == 0 {
        format!("{known} known")
    } else {
        format!("{known} known, {discovered} discovered")
    };
    let headline = match resolution.selector {
        RootSelector::All | RootSelector::AllScopes | RootSelector::Scope(_) if discovered == 0 => {
            format!("_Searched {searched} of {known} known repos._")
        }
        RootSelector::All | RootSelector::AllScopes | RootSelector::Scope(_) => {
            format!(
                "_Searched {searched} of {} repos ({counted})._",
                known + discovered
            )
        }
        RootSelector::Default => {
            format!("_Searched {searched} of {selected} repos in this workspace ({counted})._")
        }
        RootSelector::List(_) => {
            format!("_Searched {searched} of {selected} repos named ({counted})._")
        }
    };
    let mut out = format!("\n{headline}\n");
    if resolution.excluded_by_scope > 0 {
        out.push_str(&format!(
            "Excluded by scope: {} (root=\"*:all\" mixes scopes)\n",
            resolution.excluded_by_scope
        ));
    }
    if !outdated.is_empty() {
        out.push_str(&format_outdated_line(outdated));
    }
    if !skipped.is_empty() {
        let lines: Vec<String> = skipped
            .iter()
            .map(|(root, why)| format!("{} — {why}", root.display()))
            .collect();
        out.push_str(&format_coverage_list(
            &format!("Not searched ({})", lines.len()),
            &lines,
        ));
    }
    if !no_collections.is_empty() {
        let lines: Vec<String> = no_collections
            .iter()
            .map(|r| r.display().to_string())
            .collect();
        out.push_str(&format_coverage_list(
            &format!(
                "No registered collections ({}); run `mdkb update`",
                lines.len()
            ),
            &lines,
        ));
    }
    out
}

/// Compare candidates from different stores using the same query evidence.
/// A store's normalized score only breaks ties after lexical coverage and
/// contiguous phrase matches; its own best hit cannot win just by being best.
fn cross_repo_score(query: &str, title: Option<&str>, body: &str, local_score: f64) -> f64 {
    let terms = search::content_tokens(query);
    if terms.is_empty() {
        return local_score.clamp(0.0, 1.0);
    }
    let unique: HashSet<&str> = terms.iter().map(String::as_str).collect();
    let title_terms = search::content_tokens(title.unwrap_or_default());
    let body_terms = search::content_tokens(body);
    let present: HashSet<&str> = title_terms
        .iter()
        .chain(body_terms.iter())
        .map(String::as_str)
        .collect();
    let coverage = unique.intersection(&present).count() as f64 / unique.len() as f64;
    let in_body = body_terms
        .windows(terms.len())
        .any(|window| window == terms);
    let in_title = title_terms
        .windows(terms.len())
        .any(|window| window == terms);
    0.60 * coverage
        + 0.25 * f64::from(in_body)
        + 0.10 * f64::from(in_title)
        + 0.05 * local_score.clamp(0.0, 1.0)
}

fn rank_cross_repo_documents(
    conn: &rusqlite::Connection,
    query: &str,
    results: &mut [SearchResult],
) -> crate::error::Result<()> {
    let ids: Vec<i64> = results.iter().map(|result| result.id).collect();
    let docs = documents::get_documents_batch(conn, &ids)?;
    let hashes: Vec<&str> = docs.iter().map(|doc| doc.hash.as_str()).collect();
    let bodies = documents::get_content_batch(conn, &hashes)?;
    let docs_by_id: HashMap<i64, &crate::domain::Document> =
        docs.iter().map(|doc| (doc.id, doc)).collect();
    for result in results {
        let body = docs_by_id
            .get(&result.id)
            .and_then(|doc| bodies.get(&doc.hash))
            .map(String::as_str)
            .unwrap_or_default();
        result.score = cross_repo_score(query, result.title.as_deref(), body, result.score);
    }
    Ok(())
}

/// Search one repo and say what happened, opening its store and closing it
/// again. Synchronous on purpose: every call below is blocking SQLite work,
/// and wrapping it in an `async` block bought nothing but a false name.
#[allow(clippy::too_many_arguments)]
fn search_one_repo(
    registry: &RepoRegistry,
    root: std::path::PathBuf,
    params: &SearchParams,
    scope: Option<crate::mcp::tools::SearchScope>,
    include_sessions: bool,
    limit: usize,
    fts_query: &str,
    query_embedding: Option<&crate::llm::embeddings::Vector>,
) -> RepoOutcome {
    // Opened HERE, one root at a time, and dropped when this function
    // returns. The batch open this replaces held a live rusqlite connection
    // for every selected root before the first search ran — 104 of them for
    // one declared workspace on the maintainer's machine.
    let ctx = match registry.read_only_context(&root) {
        Ok(ctx) => ctx,
        Err(refusal) => {
            tracing::warn!(root = %root.display(), "cross_repo_search: not searched ({refusal})");
            let skip = match refusal {
                crate::daemon::registry::ReadRefusal::SchemaOutdated { .. } => Skip::SchemaOutdated,
                crate::daemon::registry::ReadRefusal::Other(why) => Skip::Other(why),
            };
            return RepoOutcome {
                root,
                results: Err(skip),
                no_collections: false,
            };
        }
    };
    let local_embedding = crate::store::vectors::selected_model(&ctx.conn)
        .ok()
        .and_then(|model| {
            if let Some(vector) = query_embedding.filter(|v| v.model == model) {
                return Some(vector.clone());
            }
            crate::llm::service_for(model, false)
                .ok()
                .and_then(|s| s.query(&params.query).ok())
        });
    let query_embedding = local_embedding.as_ref();
    // The probe answers "are there documents to search here", which
    // is a question about a document query. For `scope="memory"` an
    // empty document registry says nothing about the answer, so
    // probing it can only produce a footer line advising `mdkb
    // update` for a corpus the caller did not ask about — and an
    // unreadable registry would report the repo as UNSEARCHED for a
    // memory query that would have succeeded.
    let no_collections = if matches!(scope, Some(crate::mcp::tools::SearchScope::Memory)) {
        false
    } else {
        match crate::store::collections::list_collections(&ctx.conn) {
            Ok(collections) => collections.is_empty(),
            Err(e) => {
                let why = format!("collection registry could not be read: {e}");
                return RepoOutcome {
                    root,
                    results: Err(why.into()),
                    no_collections: false,
                };
            }
        }
    };
    // The repo's own config, not the caller's: recall thresholds are a
    // per-repo setting and a read-only target has no handle to carry one.
    let memory_cfg = crate::Config::load_or_default(&ctx.config_path)
        .search
        .memory;
    let repo_tag = root.display().to_string();
    let mut repo_results: Vec<SearchResult> = Vec::new();

    // Two independent gates, not a match: an omitted scope means BOTH, the way
    // `SearchParams` documents it and the way single-repo `search_impl` has
    // always behaved. Collapsing `None` into the document arm made a
    // cross-repo call with no scope return documents only, silently, while the
    // same call against one repo returned documents and memory.
    let wants_docs = matches!(scope, Some(crate::mcp::tools::SearchScope::Docs) | None);
    let wants_memory = matches!(scope, Some(crate::mcp::tools::SearchScope::Memory) | None);

    if wants_docs {
        {
            match hybrid_search_fts_labelled(
                &ctx,
                fts_query,
                query_embedding,
                limit,
                params.collection.as_deref(),
                params.include_superseded,
            ) {
                Ok(mut results) => {
                    if let Err(e) =
                        rank_cross_repo_documents(&ctx.conn, &params.query, &mut results)
                    {
                        return RepoOutcome {
                            root,
                            results: Err(format!("document ranking failed: {e}").into()),
                            no_collections,
                        };
                    }
                    // `hybrid_search_fts` leaves `claude_sessions` out unless that
                    // collection is named, so `*:all` names it in a second pass.
                    if include_sessions && params.collection.is_none() {
                        match hybrid_search_fts_labelled(
                            &ctx,
                            fts_query,
                            query_embedding,
                            limit,
                            Some(crate::domain::COLLECTION_CLAUDE_SESSIONS),
                            params.include_superseded,
                        ) {
                            Ok(mut sessions) => {
                                if let Err(e) = rank_cross_repo_documents(
                                    &ctx.conn,
                                    &params.query,
                                    &mut sessions,
                                ) {
                                    return RepoOutcome {
                                        root,
                                        results: Err(format!("session ranking failed: {e}").into()),
                                        no_collections,
                                    };
                                }
                                results.extend(sessions);
                            }
                            Err(e) => {
                                return RepoOutcome {
                                    root,
                                    results: Err(format!("session search failed: {e}").into()),
                                    no_collections,
                                };
                            }
                        }
                    }
                    for r in &mut results {
                        r.repo_root = Some(repo_tag.clone());
                    }
                    repo_results.extend(results);
                }
                Err(e) => {
                    let why = format!("document search failed: {e}");
                    tracing::warn!(root = %repo_tag, "cross_repo_search: not searched ({why})");
                    return RepoOutcome {
                        root,
                        results: Err(why.into()),
                        no_collections,
                    };
                }
            }
        }
    }
    if wants_memory {
        {
            match memory::search_entries_recall_labelled(
                &ctx.conn,
                &params.query,
                query_embedding,
                limit,
                None,
                &memory_cfg,
            ) {
                Ok(entries) => {
                    let entries: Vec<memory::MemoryEntry> =
                        entries.into_iter().map(|result| result.entry).collect();
                    let entries = apply_min_confidence(entries, params.min_confidence);
                    if !entries.is_empty() {
                        let best = &entries[0];
                        let score =
                            cross_repo_score(&params.query, Some(&best.title), &best.content, 1.0);
                        let text = format_memory_search_results(&entries);
                        let mut pseudo = SearchResult {
                            id: 0,
                            collection: "memory".to_string(),
                            path: String::new(),
                            title: None,
                            score,
                            snippets: vec![text],
                            status: None,
                            superseded_by: None,
                            source: None,
                            read_only: false,
                            repo_root: Some(repo_tag.clone()),
                        };
                        if let Some(e) = entries.first() {
                            pseudo.path.clone_from(&e.id);
                            pseudo.title = Some(e.title.clone());
                        }
                        repo_results.push(pseudo);
                    }
                }
                Err(e) => {
                    let why = format!("memory search failed: {e}");
                    tracing::warn!(root = %repo_tag, "cross_repo_search: not searched ({why})");
                    return RepoOutcome {
                        root,
                        results: Err(why.into()),
                        no_collections,
                    };
                }
            }
        }
    }

    RepoOutcome {
        root,
        results: Ok(repo_results),
        no_collections,
    }
}

/// Every selected repo, in order, one store open at a time.
///
/// This runs inside a single `spawn_blocking`. Everything it does is blocking
/// SQLite work, and the runtime it would otherwise occupy also serves the hook
/// socket with its 200 ms budget.
///
/// It is serial, and says so. The `join_all` this replaces was introduced to
/// make the fan-out concurrent, over futures containing no `.await` — so it
/// polled each one to completion in order and was serial the whole time, under
/// a comment claiming otherwise. Concurrency here is an optimisation that has
/// to be measured (width 2/4/8, warm and cold) before it ships, not inferred
/// from the fact that the disk is an SSD.
#[allow(clippy::too_many_arguments)]
fn search_roots_blocking(
    registry: &RepoRegistry,
    roots: &[std::path::PathBuf],
    params: &SearchParams,
    scope: Option<crate::mcp::tools::SearchScope>,
    include_sessions: bool,
    limit: usize,
    fts_query: &str,
    query_embedding: Option<&crate::llm::embeddings::Vector>,
) -> Vec<RepoOutcome> {
    roots
        .iter()
        .map(|root| {
            search_one_repo(
                registry,
                root.clone(),
                params,
                scope,
                include_sessions,
                limit,
                fts_query,
                query_embedding,
            )
        })
        .collect()
}

/// Canonical AST-literal fan-out: keep each root's freshness evidence and use
/// one limit for the combined hit list, unlike the legacy text alias.
async fn cross_repo_literals_impl(
    registry: &Arc<RepoRegistry>,
    params: &SearchParams,
    client_scope: &[std::path::PathBuf],
    limit: usize,
) -> Result<(String, usize), McpError> {
    if limit == 0 {
        return Err(mcp_error("literal limit must be 1..=1000"));
    }
    let resolution = resolve_root_selector(registry, params.root.as_deref(), client_scope)?;
    if resolution.roots.is_empty() {
        return Err(mcp_invalid(
            "No repos registered. Register a repo or provide MCP roots/list.",
        ));
    }
    let roots = resolution.roots.clone();
    let registry = Arc::clone(registry);
    let params = params.clone();
    let outcomes = tokio::task::spawn_blocking(move || {
        let patterns = params.patterns.unwrap_or_else(|| vec![params.query]);
        roots
            .into_iter()
            .map(|root| {
                let result = registry
                    .read_only_context(&root)
                    .map_err(|error| error.to_string())
                    .and_then(|_| {
                        crate::core::text_search::search_canonical(
                            &root,
                            &patterns,
                            params.ignore_case,
                            params.path.as_deref(),
                            limit,
                        )
                        .map_err(|error| error.to_string())
                    });
                (root, result)
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|error| mcp_error(format!("cross-repo literal search task failed: {error}")))?;

    let output = crate::core::text_search::aggregate_canonical_roots(
        outcomes,
        resolution.excluded_by_scope,
        limit,
    );
    let count = output["hits"].as_array().map_or(0, Vec::len);
    Ok((output.to_string(), count))
}

/// `search` (cross-repo) — fan out across every repo the daemon knows, merge
/// with score-descending sort, and truncate to `params.limit`. Memory results
/// from each repo are formatted as a single pseudo-result for compatibility
/// with `SearchResult`-based aggregation.
///
/// The roots come from [`resolve_root_selector`] — every known root for `*`, or
/// the ones a comma-separated list named. They are not the open handles: those
/// are at most `max_active_repos`, LRU-evicted, and empty after a daemon
/// restart, so fanning out over them silently omits every repo that is known
/// but closed. Each store is opened READ-ONLY for the duration of the search —
/// no handle, no watcher, no LRU slot taken from the repo the caller is working
/// in — and the ones that could not be opened are reported, never counted as
/// empty.
///
/// `symbols` is answered by [`cross_repo_symbols_impl`]; code (semantic) and
/// duplicates stay per-repo and are rejected.
pub async fn cross_repo_search_impl(
    registry: &Arc<RepoRegistry>,
    params: &SearchParams,
    client_scope: &[std::path::PathBuf],
) -> Result<(String, usize), McpError> {
    let scope = params
        .scope
        .as_deref()
        .map(crate::mcp::tools::SearchScope::try_from)
        .transpose()
        .map_err(|()| mcp_error("Invalid search scope"))?;
    let limit = params.limit.min(100);

    let canonical_indexed = match scope {
        Some(crate::mcp::tools::SearchScope::Knowledge) => Some("knowledge"),
        Some(crate::mcp::tools::SearchScope::Docs) if params.contract.as_deref() == Some("v2") => {
            Some("docs")
        }
        Some(crate::mcp::tools::SearchScope::Memory)
            if params.contract.as_deref() == Some("v2") =>
        {
            Some("memory")
        }
        _ => None,
    };
    if let Some(scope_name) = canonical_indexed {
        let resolution = resolve_root_selector(registry, params.root.as_deref(), client_scope)?;
        if resolution.roots.is_empty() {
            return Err(mcp_error(
                "No repos registered. Register a repo or provide MCP roots/list.",
            ));
        }
        let roots = resolution.roots;
        let excluded = resolution.excluded_by_scope;
        let registry = Arc::clone(registry);
        let params = params.clone();
        let output = tokio::task::spawn_blocking(move || {
            crate::core::search_contract::search_indexed_roots(
                &roots,
                excluded,
                scope_name,
                &params.query,
                limit,
                params.collection.as_deref(),
                params.include_superseded,
                (scope_name == "memory")
                    .then_some(params.kind.as_deref())
                    .flatten(),
                params.min_confidence,
                |root| {
                    registry
                        .read_only_context(root)
                        .map_err(|error| error.to_string())
                },
            )
        })
        .await
        .map_err(|error| mcp_error(format!("cross-repo indexed search task failed: {error}")))?;
        let count = output["hits"].as_array().map_or(0, Vec::len);
        return Ok((output.to_string(), count));
    }

    if scope == Some(crate::mcp::tools::SearchScope::Symbols) {
        return cross_repo_symbols_impl(registry, params, client_scope, limit).await;
    }
    if scope == Some(crate::mcp::tools::SearchScope::Literals) {
        return cross_repo_literals_impl(registry, params, client_scope, limit).await;
    }
    if matches!(
        scope,
        Some(crate::mcp::tools::SearchScope::Code | crate::mcp::tools::SearchScope::Duplicates)
    ) {
        return Err(mcp_invalid(
            "Cross-repo search is not supported for code/duplicates scope. Specify a root.",
        ));
    }
    if matches!(
        scope,
        Some(crate::mcp::tools::SearchScope::Source | crate::mcp::tools::SearchScope::SemanticCode)
    ) {
        return Err(mcp_invalid(
            "This scope has no cross-repo result adapter yet; name one root. Do not treat this as a no-match.",
        ));
    }

    // Which repos, through the one parser. The stores themselves are opened
    // one at a time inside the blocking task below, so a selector naming a
    // hundred repos costs one live connection, not a hundred.
    let resolution = resolve_root_selector(registry, params.root.as_deref(), client_scope)?;
    if resolution.roots.is_empty() {
        return Err(mcp_invalid(
            "No repos registered. Register a repo or provide MCP roots/list.",
        ));
    }

    // Embed ONCE, before the fan-out. The query is the same text for every
    // repo, so embedding inside the per-repo body bought N identical vectors
    // at one ONNX inference each. `hybrid_search_fts` and
    // `search_entries_recall` both take a pre-computed vector for exactly this
    // reason; `None` degrades both to BM25-only, as it always did.
    let fts_query = search::escape_fts5_query(&params.query);
    let query_embedding =
        embed_query_off_lock(&params.query, crate::llm::embeddings::Model::MiniLm).await;

    // Off the runtime. Every repo's search is blocking SQLite work, and the
    // runtime this used to occupy also serves the hook socket against a 200 ms
    // budget: N repos searched on a worker meant the socket waited for the sum
    // of all N. Owned data only, so nothing borrowed has to outlive the call.
    let outcomes = {
        let registry = Arc::clone(registry);
        let roots = resolution.roots.clone();
        let include_sessions = resolution.include_sessions;
        let params = params.clone();
        tokio::task::spawn_blocking(move || {
            search_roots_blocking(
                &registry,
                &roots,
                &params,
                scope,
                include_sessions,
                limit,
                &fts_query,
                query_embedding.as_ref(),
            )
        })
        .await
        .map_err(|e| mcp_error(format!("cross-repo search task failed: {e}")))?
    };

    let mut searched = 0_usize;
    let mut skipped: Vec<(std::path::PathBuf, String)> = Vec::new();
    let mut outdated: Vec<std::path::PathBuf> = Vec::new();
    let mut all_results: Vec<SearchResult> = Vec::new();
    let mut no_collections = Vec::new();
    for outcome in outcomes {
        if outcome.no_collections {
            no_collections.push(outcome.root.clone());
        }
        match outcome.results {
            Ok(results) => {
                searched += 1;
                all_results.extend(results);
            }
            Err(Skip::SchemaOutdated) => outdated.push(outcome.root),
            Err(Skip::Other(why)) => skipped.push((outcome.root, why)),
        }
    }

    all_results.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    all_results.truncate(limit);

    let mut output = if all_results.is_empty() {
        format!("No results across the {searched} repos searched. Try broader terms.")
    } else {
        format_search_results(&all_results, limit)
    };
    output.push_str(&format_cross_repo_coverage(
        searched,
        &resolution,
        &skipped,
        &outdated,
        &no_collections,
    ));

    let count = all_results.len();
    Ok((output, count))
}

/// Symbols a cross-repo symbol search takes from each repo.
const CROSS_REPO_SYMBOLS_PER_REPO: usize = 3;

/// Merge per-repo symbol lists without comparing their ranks.
///
/// FTS ranks of different stores are not comparable, so there is no score to
/// merge on. Exact name matches of every repo come first, then the fuzzy hits
/// interleaved one repo at a time, so one large repo cannot crowd the rest out
/// of `limit`.
fn merge_symbol_hits(
    per_repo: Vec<(std::path::PathBuf, Vec<(crate::code::symbol::Symbol, bool)>)>,
    limit: usize,
) -> Vec<(std::path::PathBuf, crate::code::symbol::Symbol)> {
    let mut merged = Vec::new();
    let mut fuzzy: Vec<(std::path::PathBuf, std::collections::VecDeque<_>)> = Vec::new();
    for (root, hits) in per_repo {
        let (exact, rest): (Vec<_>, Vec<_>) = hits.into_iter().partition(|(_, exact)| *exact);
        merged.extend(exact.into_iter().map(|(sym, _)| (root.clone(), sym)));
        fuzzy.push((root, rest.into_iter().map(|(sym, _)| sym).collect()));
    }
    while fuzzy.iter().any(|(_, queue)| !queue.is_empty()) {
        for (root, queue) in &mut fuzzy {
            if let Some(sym) = queue.pop_front() {
                merged.push((root.clone(), sym));
            }
        }
    }
    merged.truncate(limit);
    merged
}

/// `search scope=symbols` over the selected repos: up to
/// [`CROSS_REPO_SYMBOLS_PER_REPO`] hits per repo, each tagged with its root.
/// A repo without a code index is listed as not searched, never as zero hits.
async fn cross_repo_symbols_impl(
    registry: &Arc<RepoRegistry>,
    params: &SearchParams,
    client_scope: &[std::path::PathBuf],
    limit: usize,
) -> Result<(String, usize), McpError> {
    let resolution = resolve_root_selector(registry, params.root.as_deref(), client_scope)?;
    if resolution.roots.is_empty() {
        return Err(mcp_invalid(
            "No repos registered. Register a repo or provide MCP roots/list.",
        ));
    }

    // Off the runtime, one read-only code index open at a time, like the
    // document fan-out.
    let outcomes = {
        let registry = Arc::clone(registry);
        let roots = resolution.roots.clone();
        let params = params.clone();
        tokio::task::spawn_blocking(move || {
            roots
                .into_iter()
                .map(|root| {
                    let hits = registry
                        .read_only_code_index(&root)
                        .map_err(|refusal| refusal.to_string())
                        .and_then(|index| {
                            crate::core::code::search_symbols_exact_first(
                                &index,
                                &params.query,
                                params.kind.as_deref(),
                                params.path.as_deref(),
                                CROSS_REPO_SYMBOLS_PER_REPO,
                            )
                            .map_err(|e| e.to_string())
                        });
                    (root, hits)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| mcp_error(format!("cross-repo symbol search task failed: {e}")))?
    };

    let mut searched = 0_usize;
    let mut skipped: Vec<(std::path::PathBuf, String)> = Vec::new();
    let mut per_repo = Vec::new();
    for (root, hits) in outcomes {
        match hits {
            Ok(hits) => {
                searched += 1;
                per_repo.push((root, hits));
            }
            Err(why) => skipped.push((root, why)),
        }
    }

    let merged = merge_symbol_hits(per_repo, limit);
    let mut output = if merged.is_empty() {
        format!(
            "No symbols across the {searched} repos searched. {}",
            symbol_miss_hint(&params.query)
        )
    } else {
        let mut out = format!("Found {} symbol(s):\n\n", merged.len());
        for (root, sym) in &merged {
            out.push_str(&format!("{}\n{}\n", root.display(), format_symbol(sym)));
        }
        out
    };
    output.push_str(&format_cross_repo_coverage(
        searched,
        &resolution,
        &skipped,
        &[],
        &[],
    ));
    let count = merged.len();
    Ok((output, count))
}

/// Render a single document's content with optional line range and evolution
/// metadata. Fetches through [`crate::core::ops::get_document_content`], the
/// one place CLI and MCP both go for a document's blob and line range.
/// Truncation uses `handle.config.mcp.max_response_tokens` for parity.
fn render_document_content(
    handle: &RepoHandle,
    ctx: &Context,
    doc: &crate::domain::Document,
    lines: Option<&str>,
) -> Result<String, McpError> {
    let mut output =
        crate::core::ops::get_document_content(ctx, doc, lines).map_err(|e| match e.kind() {
            ErrorKind::DocumentNotFound { .. } => {
                mcp_error("Content missing for document. Try `update` to reindex.")
            }
            _ => mcp_store_error("Failed to get document content", e),
        })?;

    if crate::store::external::source(&doc.collection).is_some() {
        output = format!(
            "{}\n\n{}",
            crate::store::external::label(&doc.collection).trim(),
            output
        );
    }

    let document_status = match evolution::get_document_status(&ctx.conn, doc.id) {
        Ok(status) => status,
        Err(error) if error.is_index_corrupt() => {
            return Err(mcp_store_error("Failed to read document status", error));
        }
        Err(_) => None,
    };
    if let Some((status, reason)) = document_status {
        let status_str = format!("{status:?}");
        if status_str != "Current" {
            output.push_str(&format!("\n\n---\n**Status:** {status_str}"));
            if let Some(r) = reason {
                output.push_str(&format!(" ({r})"));
            }
            match evolution::get_superseded_by(&ctx.conn, doc.id) {
                Ok(descendants) => {
                    for evo in &descendants {
                        let source = documents::get_document(&ctx.conn, evo.source_doc_id)
                            .map_err(|e| {
                                mcp_store_error("Failed to read superseding document", e)
                            })?;
                        if let Some(source) = source {
                            output.push_str(&format!(
                                "\n**Superseded by:** {} ({})",
                                source.relative_path, evo.relationship
                            ));
                        }
                    }
                }
                Err(error) if error.is_index_corrupt() => {
                    return Err(mcp_store_error("Failed to read document evolution", error));
                }
                Err(_) => {}
            }
        }
    }

    let max_tokens = handle.config.mcp.max_response_tokens;
    let output = if max_tokens > 0 {
        truncate_with_continuation(&output, max_tokens, doc.id).content
    } else {
        output
    };
    Ok(output)
}

fn defer_memory_access(slot: &mut Option<Context>, handle: &RepoHandle, id: &str) {
    let id = id.to_string();
    let now = chrono::Utc::now().timestamp();
    slot_write_or_defer(slot, SlotOpener::of(handle), "memory access", move |ctx| {
        ctx.conn.execute(
            "UPDATE memory_entries SET access_count=access_count+1,last_accessed=?1 WHERE id=?2",
            rusqlite::params![now, id],
        )?;
        Ok(())
    });
}

/// `get` — comma-separated batch retrieval. Returns aggregated text and the
/// number of items found. Errors when no items resolved.
const GET_BATCH_MAX_IDS: usize = 50;

async fn get_batch_impl(
    handle: &RepoHandle,
    ids: &str,
    lines: Option<&str>,
    format: Option<&str>,
) -> Result<(String, usize), McpError> {
    let id_count = ids.split(',').filter(|s| !s.trim().is_empty()).count();
    if id_count > GET_BATCH_MAX_IDS {
        return Err(mcp_error(format!(
            "get_batch: too many IDs ({id_count}); limit is {GET_BATCH_MAX_IDS}"
        )));
    }

    let mut store = hook_store(handle).await?;
    let mut ctx_guard = store.slot();
    let _hold = crate::core::SlotHold::start("get_batch_impl");

    let mut output = String::new();
    let mut found = 0usize;

    for raw_id in ids.split(',') {
        let id = raw_id.trim();
        if id.is_empty() {
            continue;
        }

        if let Ok(numeric_id) = id.parse::<i64>() {
            let doc = crate::core::run_guarded_read(&mut ctx_guard, "batch document get", |ctx| {
                documents::get_document(&ctx.conn, numeric_id)
            })
            .ok_or_else(|| mcp_error("Database not initialized"))?
            .map_err(|e| mcp_error(format!("Failed to get document: {e}")))?;
            if let Some(doc) = doc {
                let ctx = ctx_guard
                    .as_ref()
                    .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?;
                let rendered = render_document_content(handle, ctx, &doc, lines);
                let rendered = close_context_on_reported_corruption(
                    &mut ctx_guard,
                    "batch document render",
                    rendered,
                );
                match rendered {
                    Ok(content) => {
                        let content = shape_document(&doc, content, format)?;
                        let title = doc.title.as_deref().unwrap_or("(untitled)");
                        output.push_str(&format!(
                            "=== [{}] {} - {} ===\n{}\n\n",
                            doc.id, doc.relative_path, title, content
                        ));
                        found += 1;
                        continue;
                    }
                    Err(e) => {
                        output.push_str(&format!(
                            "=== [{}] {} ===\nContent error: {}\n\n",
                            doc.id, doc.relative_path, e
                        ));
                        found += 1;
                        continue;
                    }
                }
            }
        }

        let resolved =
            crate::core::run_guarded_read(&mut ctx_guard, "batch document resolve", |ctx| {
                resolve_document(&ctx.conn, id)
            })
            .ok_or_else(|| mcp_error("Database not initialized"))?;
        if let Err(error) = &resolved {
            if error.is_index_corrupt() {
                return Err(mcp_error(format!("Document resolution failed: {error}")));
            }
        }
        if let Ok(doc) = resolved {
            let ctx = ctx_guard
                .as_ref()
                .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?;
            let rendered = render_document_content(handle, ctx, &doc, lines);
            let rendered = close_context_on_reported_corruption(
                &mut ctx_guard,
                "batch document render",
                rendered,
            );
            match rendered {
                Ok(content) => {
                    let content = shape_document(&doc, content, format)?;
                    let title = doc.title.as_deref().unwrap_or("(untitled)");
                    output.push_str(&format!(
                        "=== [{}] {} - {} ===\n{}\n\n",
                        doc.id, doc.relative_path, title, content
                    ));
                    found += 1;
                    continue;
                }
                Err(e) => {
                    output.push_str(&format!(
                        "=== [{}] {} ===\nContent error: {}\n\n",
                        doc.id, doc.relative_path, e
                    ));
                    found += 1;
                    continue;
                }
            }
        }

        let entry = crate::core::run_guarded_read(&mut ctx_guard, "batch memory get", |ctx| {
            memory::get_entry_without_tracking(&ctx.conn, id)
        })
        .ok_or_else(|| mcp_error("Database not initialized"))?
        .map_err(|e| mcp_store_error("Failed to get memory", e))?;
        if let Some(entry) = entry {
            defer_memory_access(&mut ctx_guard, handle, &entry.id);
            let ttl = format_ttl_info(entry.expires_at);
            output.push_str(&format!(
                "=== [MEM] {} - {}{} ===\n{}\n\n",
                entry.id, entry.title, ttl, entry.content
            ));
            found += 1;
            continue;
        }

        output.push_str(&format!("=== {id} ===\nNot found\n\n"));
    }

    if found == 0 {
        return Err(mcp_error("None of the requested items were found."));
    }
    Ok((output, found))
}

/// `get` — glob retrieval. Returns aggregated text, number of docs matched,
/// and a `truncated` flag indicating whether `max_response_tokens` clipped
/// the output.
async fn get_glob_impl(
    handle: &RepoHandle,
    pattern: &str,
    format: Option<&str>,
) -> Result<(String, usize, bool), McpError> {
    let doc_limit = handle.config.mcp.max_document_tokens;
    let truncate_ellipsis = handle.config.mcp.truncate_with_ellipsis;
    let max_response_tokens = handle.config.mcp.max_response_tokens;

    let (output, result_count) = {
        let mut store = hook_store(handle).await?;
        let mut ctx_guard = store.slot();
        let _hold = crate::core::SlotHold::start("get_glob_impl");
        let results = crate::core::run_guarded_read(&mut ctx_guard, "glob retrieval", |ctx| {
            handle_mget(ctx, pattern, None)
        })
        .ok_or_else(|| mcp_error("Database not initialized"))?
        .map_err(|e| mcp_error(format!("Glob retrieval failed: {e}")))?;

        if results.is_empty() {
            let mut msg = "No documents matched pattern.".to_string();
            crate::core::run_guarded_read(&mut ctx_guard, "empty-index hint", |ctx| {
                append_empty_index_hint(&mut msg, 0, &ctx.conn)
            })
            .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?
            .map_err(|e| mcp_store_error("Failed to inspect index state", e))?;
            return Ok((msg, 0, false));
        }

        let mut output = format!("Found {} documents:\n\n", results.len());
        for (doc, content) in &results {
            let title = doc.title.as_deref().unwrap_or("(untitled)");
            let shaped = shape_document(doc, content.clone(), format)?;
            let content = &shaped;

            let truncated_content = if doc_limit > 0 {
                let content_tokens = count_tokens(content);
                if content_tokens > doc_limit {
                    if truncate_ellipsis {
                        truncate_with_ellipsis(content, doc_limit)
                    } else {
                        crate::metrics::tokens::truncate_to_tokens(content, doc_limit).0
                    }
                } else {
                    content.clone()
                }
            } else {
                content.clone()
            };

            output.push_str(&format!(
                "=== [{}] {} - {} ===\n{}\n\n",
                doc.id, doc.relative_path, title, truncated_content
            ));
        }
        let result_count = results.len();
        (output, result_count)
    };

    let original_len = output.len();
    let output = if max_response_tokens > 0 {
        crate::metrics::tokens::truncate_to_tokens(&output, max_response_tokens).0
    } else {
        output
    };
    let truncated = output.len() < original_len;
    Ok((output, result_count, truncated))
}

/// `get` — full implementation. Returns `(text, count, truncated)` so callers
/// can record metrics. Single-doc and memory-slug paths report `count=1` and
/// `truncated=false`. Batch and glob paths report their own counts and (for
/// glob) actual truncation status.
pub async fn get_impl(
    handle: &RepoHandle,
    params: &GetParams,
) -> Result<(String, usize, bool), McpError> {
    let id = &params.id;
    if let Some(format) = params.format.as_deref() {
        if !matches!(format, "full" | "summary" | "history") {
            return Err(mcp_invalid(format!(
                "Unknown format '{format}'. get accepts full, summary or history (memory only)."
            )));
        }
    }

    let several = id.contains([',', '*', '?']);
    if several && params.format.as_deref() == Some("history") {
        return Err(mcp_invalid(
            "format history reads one memory entry; pass a single id, not a list or a glob.",
        ));
    }
    let format = params.format.as_deref();

    if id.contains(',') {
        let (text, count) = get_batch_impl(handle, id, params.lines.as_deref(), format).await?;
        return Ok((text, count, false));
    }

    if id.contains('*') || id.contains('?') {
        return get_glob_impl(handle, id, format).await;
    }

    let mut store = hook_store(handle).await?;
    let mut ctx_guard = store.slot();
    let _hold = crate::core::SlotHold::start("get_impl");

    if let Ok(numeric_id) = id.parse::<i64>() {
        let doc = crate::core::run_guarded_read(&mut ctx_guard, "document get", |ctx| {
            documents::get_document(&ctx.conn, numeric_id)
        })
        .ok_or_else(|| mcp_error("Database not initialized"))?
        .map_err(|e| mcp_error(format!("Failed to get document: {e}")))?;
        if let Some(doc) = doc {
            let ctx = ctx_guard
                .as_ref()
                .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?;
            let rendered = render_document_content(handle, ctx, &doc, params.lines.as_deref());
            let output =
                close_context_on_reported_corruption(&mut ctx_guard, "document render", rendered)?;
            return Ok((
                shape_document(&doc, output, params.format.as_deref())?,
                1,
                false,
            ));
        }
    }

    if id.contains('/') || id.contains('.') {
        let resolved = crate::core::run_guarded_read(&mut ctx_guard, "document resolve", |ctx| {
            resolve_document(&ctx.conn, id)
        })
        .ok_or_else(|| mcp_error("Database not initialized"))?;
        if let Ok(doc) = resolved {
            let ctx = ctx_guard
                .as_ref()
                .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?;
            let rendered = render_document_content(handle, ctx, &doc, params.lines.as_deref());
            let output =
                close_context_on_reported_corruption(&mut ctx_guard, "document render", rendered)?;
            return Ok((
                shape_document(&doc, output, params.format.as_deref())?,
                1,
                false,
            ));
        }
    }

    let memory_entry = crate::core::run_guarded_read(&mut ctx_guard, "memory get", |ctx| {
        memory::get_entry_without_tracking(&ctx.conn, id)
    })
    .ok_or_else(|| mcp_error("Database not initialized"))?
    .map_err(|e| mcp_store_error("Failed to get memory", e))?;
    if let Some(entry) = memory_entry {
        defer_memory_access(&mut ctx_guard, handle, &entry.id);
        if params.format.as_deref() == Some("history") {
            let revisions =
                crate::core::run_guarded_read(&mut ctx_guard, "memory revision history", |ctx| {
                    memory::get_revisions(&ctx.conn, &entry.id)
                })
                .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?
                .map_err(|e| mcp_store_error("Failed to read memory revisions", e))?;
            let output = if revisions.is_empty() {
                format!("No revision history for '{}'", entry.id)
            } else {
                let mut parts = vec![format!(
                    "# Revision history for '{}' ({} revision{})\n",
                    entry.id,
                    revisions.len(),
                    if revisions.len() == 1 { "" } else { "s" }
                )];
                for (i, rev) in revisions.iter().enumerate() {
                    let date = chrono::DateTime::from_timestamp(rev.created_at, 0)
                        .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
                        .unwrap_or_else(|| "?".to_string());
                    parts.push(format!(
                        "## Revision {} ({})\n```diff\n{}\n```",
                        i + 1,
                        date,
                        rev.diff
                    ));
                }
                parts.join("\n\n")
            };
            return Ok((output, 1, false));
        }

        let is_summary = params.format.as_deref() == Some("summary");
        let body = if is_summary {
            entry
                .content
                .split("\n\n")
                .next()
                .unwrap_or(&entry.content)
                .to_string()
        } else {
            entry.content.clone()
        };
        let conf = entry.confidence();
        let last_conf = entry
            .last_confirmed_at
            .map(|ts| {
                let days = (chrono::Utc::now().timestamp() - ts) as f64 / 86400.0;
                if days < 1.0 {
                    "today".to_string()
                } else {
                    format!("{}d ago", days as u64)
                }
            })
            .unwrap_or_else(|| "never".to_string());
        let conf_line = format!(
            "Confidence: {:.2} ({}↑, confirmed {}, source: {})",
            conf, entry.confirmations, last_conf, entry.source_type
        );

        let (revision_summary, provenance, edges) =
            crate::core::run_guarded_read(&mut ctx_guard, "memory metadata", |ctx| {
                Ok((
                    memory::get_revision_summary(&ctx.conn, &entry.id)?,
                    memory::get_provenance(&ctx.conn, &entry.id)?,
                    memory_graph::outgoing(&ctx.conn, &entry.id, None)?,
                ))
            })
            .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?
            .map_err(|e| mcp_store_error("Failed to read memory metadata", e))?;
        let rev_line = if revision_summary.count == 0 {
            String::new()
        } else {
            let dates: Vec<String> = revision_summary
                .dates
                .iter()
                .map(|&ts| {
                    chrono::DateTime::from_timestamp(ts, 0)
                        .map(|dt| dt.format("%Y-%m-%d").to_string())
                        .unwrap_or_else(|| "?".to_string())
                })
                .collect();
            format!(
                "\nHistory: {} revision{} ({})",
                revision_summary.count,
                if revision_summary.count == 1 { "" } else { "s" },
                dates.join(", ")
            )
        };

        let now = chrono::Utc::now().timestamp();
        let expired_marker = match entry.expires_at {
            Some(ts) if ts <= now => " [EXPIRED]",
            _ => "",
        };
        let ttl_line = match entry.expires_at {
            Some(ts) => {
                let dt = chrono::DateTime::from_timestamp(ts, 0)
                    .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
                    .unwrap_or_else(|| ts.to_string());
                format!("\nExpires: {dt}")
            }
            None => String::new(),
        };
        let prov_line = match provenance {
            (session, agent) if session.is_some() || agent.is_some() => {
                let mut parts = Vec::new();
                if let Some(s) = session {
                    parts.push(format!("session {s}"));
                }
                if let Some(a) = agent {
                    parts.push(format!("agent {a}"));
                }
                format!("\nProvenance: {}", parts.join(", "))
            }
            _ => String::new(),
        };
        let edges_line = if edges.is_empty() {
            String::new()
        } else {
            let rels: Vec<String> = edges
                .iter()
                .map(|e| format!("{} {}", e.relation, e.target_ref))
                .collect();
            format!("\nEdges: {}", rels.join(", "))
        };
        let output = format!(
            "# {}{} ({})\n\nType: {} | Status: {} | Tags: {}\nAccessed: {} times | {}{}{}{}{}\n\n{}",
            entry.title,
            expired_marker,
            entry.id,
            entry.entry_type,
            entry.status,
            if entry.tags.is_empty() {
                "none".to_string()
            } else {
                entry.tags.join(", ")
            },
            entry.access_count.saturating_add(1),
            conf_line,
            rev_line,
            ttl_line,
            prov_line,
            edges_line,
            body
        );
        return Ok((output, 1, false));
    }

    let resolved = crate::core::run_guarded_read(&mut ctx_guard, "document resolve", |ctx| {
        resolve_document(&ctx.conn, id)
    })
    .ok_or_else(|| mcp_error("Database not initialized"))?;
    if let Ok(doc) = resolved {
        let ctx = ctx_guard
            .as_ref()
            .ok_or_else(|| mcp_error("Database closed for automatic recovery"))?;
        let rendered = render_document_content(handle, ctx, &doc, params.lines.as_deref());
        let output =
            close_context_on_reported_corruption(&mut ctx_guard, "document render", rendered)?;
        return Ok((
            shape_document(&doc, output, params.format.as_deref())?,
            1,
            false,
        ));
    }

    let forms = crate::core::run_guarded_read(&mut ctx_guard, "document forms", |ctx| {
        Ok(crate::store::graph::resolvable_forms(&ctx.conn, id))
    })
    .and_then(Result::ok)
    .unwrap_or_default();
    Err(mcp_invalid(get_not_found_message(&handle.root, id, &forms)))
}

/// Apply `format` to a rendered document.
///
/// `summary` was honoured only for memory entries; on a document it returned
/// the whole body, and the MCP transport then cut a 29.8 KB file at 19.5 KB
/// (story 102-fab0).
fn shape_document(
    doc: &crate::domain::Document,
    text: String,
    format: Option<&str>,
) -> Result<String, McpError> {
    match format {
        Some("summary") => {
            // Front matter is metadata, not the first paragraph, and a CRLF
            // file has no "\n\n" to split on. Capped, so a file with no blank
            // line does not come back whole.
            const MAX_SUMMARY: usize = 1200;
            let text = text.replace("\r\n", "\n");
            let body = text
                .strip_prefix("---\n")
                .and_then(|rest| rest.split_once("\n---\n").map(|(_, body)| body))
                .unwrap_or(&text);
            let paragraph = body
                .split("\n\n")
                .map(str::trim)
                .find(|p| !p.is_empty() && !p.starts_with('#'))
                .unwrap_or("");
            let paragraph = truncate_text(paragraph, MAX_SUMMARY);
            let title = doc.title.as_deref().unwrap_or(&doc.relative_path);
            Ok(format!("# {title}\n\n{paragraph}"))
        }
        Some("history") => Err(mcp_invalid(
            "format history applies to memory entries only; this id is a document.",
        )),
        _ => Ok(text),
    }
}

/// What to try after a symbol search found nothing.
///
/// Scope `symbols` matches symbol names. For a phrase such as
/// `claude code filter`, "try a shorter name" pointed at a name that does not
/// exist; the phrase belongs to a text scope (story 102-fab0).
fn symbol_miss_hint(query: &str) -> &'static str {
    if query.trim().contains(char::is_whitespace) {
        "Scope symbols matches symbol names, and this query is a phrase. \
         For a phrase, use scope=\"source\" or scope=\"docs\"."
    } else {
        "Try a shorter name."
    }
}

/// Why `get` found nothing, and the call that can succeed.
///
/// A bare "Not found" covered three facts: an unknown id, a path form the
/// resolver did not try, and a source file that was never a document. The
/// caller could not tell which, so it retried the same id (story 099-76f3).
fn get_not_found_message(root: &std::path::Path, id: &str, forms: &[String]) -> String {
    let path = std::path::Path::new(id);
    let file = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let inside = crate::domain::canonicalize_plain(&file)
        .ok()
        .zip(crate::domain::canonicalize_plain(root).ok())
        .is_some_and(|(file, root)| file.starts_with(root));
    if inside && file.is_file() {
        return format!(
            "'{id}' is a file in this repository, but not an indexed document or memory entry. \
             get reads documents and memory. To read source, call search with scope=\"source\" \
             path=\"{id}\" and a query."
        );
    }
    format!(
        "Not found: '{id}'. Tried a numeric id, a memory slug and the document paths: {}. \
         The same id will not succeed again. To find the id, call search with scope=\"docs\".",
        forms.join(", ")
    )
}

/// `update` — incremental refresh of documents, code, and sessions.
///
/// Each phase diffs against what is already indexed (documents by hash, code by
/// content-hash via `IndexFacade::update`, sessions by hash) and only re-processes
/// what changed.
///
/// Returns the numbers, not a rendering of them: a routed `mdkb update` is
/// executed here and printed by the CLI, which cannot honour `--format json` on
/// prose. [`render_update_outcome`] does the rendering for the callers that want
/// text.
pub async fn update_impl(
    handle: &RepoHandle,
    request: &UpdateRequest,
) -> Result<UpdateOutcome, McpError> {
    timing::begin(Phase::Context);
    ensure_handle_context(handle).await?;

    // A targeted run reindexes the named files only. Sessions are deliberately
    // absent from it: they live outside the root and have no path the caller
    // could have named, so including them would make "update this one file"
    // walk every transcript on the machine.
    let targeted = request.is_targeted();

    // Run the synchronous update (SQLite + filesystem + ONNX) on a blocking thread,
    // taking the lock there rather than holding an async guard across it (PERF-1).
    let docs = {
        let ctx = Arc::clone(&handle.ctx);
        let root = handle.root.clone();
        let request = request.clone();
        let shared = timing::current();
        timing::begin(Phase::Queue);
        tokio::task::spawn_blocking(move || {
            timing::blocking(shared, || {
                crate::core::run_mutation(&ctx, "document update", |ctx| {
                    update_documents_unverified(ctx, &root, &request)
                })
                .ok_or_else(|| "Database not initialized".to_string())?
                .map_err(|e| format!("Document update failed: {e}"))
            })
        })
        .await
        .map_err(|e| mcp_error(format!("Document update task panicked: {e}")))?
        .map_err(mcp_error)?
    };

    let (code, code_error) = {
        timing::begin(Phase::Context);
        let mut idx_guard = acquire_handle_code_index(handle).await?;
        timing::begin(Phase::Work);
        let outcome =
            crate::code::indexing::run_code_mutation(&mut idx_guard, "code update", |facade| {
                if targeted {
                    crate::core::code::index_paths(facade, &handle.root, &request.files)
                } else {
                    facade.update(&handle.root)
                }
            });
        match outcome {
            Some(Ok(stats)) => (
                crate::core::indexing::report_code_stats(targeted, stats),
                None,
            ),
            Some(Err(e)) => {
                tracing::error!("Code reindex failed: {e:#}");
                (None, Some(format!("{e:#}")))
            }
            None => (None, None),
        }
    };

    timing::begin(Phase::Remainder);
    let sessions = if targeted {
        None
    } else {
        index_sessions(handle).await
    };

    Ok(UpdateOutcome {
        docs,
        code,
        code_error,
        sessions,
    })
}

/// The session leg of `update`, or `None` when it did nothing worth reporting.
///
/// Every failure here is a warning, not an error: sessions are a convenience
/// index over transcripts the user never asked mdkb to own, and losing them
/// must not fail an update of the documents they asked it to index.
async fn index_sessions(handle: &RepoHandle) -> Option<UpdateResult> {
    let home = match crate::daemon::config::home_dir() {
        Ok(home) => home,
        Err(e) => {
            tracing::warn!("Session indexing skipped: cannot resolve home dir: {e}");
            return None;
        }
    };
    let sessions_base = home.join(".claude/projects");
    let project_root = handle.root.to_string_lossy().to_string();

    // Session indexing is likewise synchronous — run it off the async worker
    // with the lock taken on the blocking thread (PERF-1).
    let ctx = Arc::clone(&handle.ctx);
    let indexed = tokio::task::spawn_blocking(move || {
        crate::core::run_mutation(&ctx, "session index", |ctx| {
            crate::core::sessions::handle_session_index(ctx, &sessions_base, &project_root)
        })
    })
    .await;

    match indexed {
        Ok(Some(Ok(sr))) if sr.added > 0 || sr.updated > 0 || sr.sessions_archived > 0 => Some(sr),
        Ok(Some(Ok(_)) | None) => None,
        Ok(Some(Err(e))) => {
            tracing::warn!("Session indexing failed: {e}");
            None
        }
        Err(e) => {
            tracing::warn!("Session indexing task panicked: {e}");
            None
        }
    }
}

/// Render an [`UpdateOutcome`] as the markdown summary the MCP `update` tool
/// returns.
///
/// The CLI does not use this — it has `--format` and its own renderers. This is
/// the shape Claude reads.
pub fn render_update_outcome(outcome: &UpdateOutcome) -> String {
    let d = &outcome.docs;
    let mut out = format!(
        "## Documents\n\nAdded: {}\nUpdated: {}\nRemoved: {}\nUnchanged: {}",
        d.added, d.updated, d.removed, d.unchanged
    );
    if d.memory_embeddings_backfilled > 0 {
        out.push_str(&format!(
            "\nMemory embeddings backfilled: {}",
            d.memory_embeddings_backfilled
        ));
    }
    if d.doc_embeddings_generated > 0 {
        out.push_str(&format!(
            "\nDoc embeddings generated: {}",
            d.doc_embeddings_generated
        ));
    }

    if let Some(stats) = &outcome.code {
        out.push_str(&format!(
            "\n\n## Code\n\nFiles: {}\nSymbols: {}\nRelationships: {}",
            stats.files_indexed, stats.symbols_indexed, stats.relationships_collected
        ));
    }
    if let Some(e) = &outcome.code_error {
        out.push_str(&format!("\n\n## Code\n\nReindex failed: {e}"));
    }
    if let Some(sr) = &outcome.sessions {
        out.push_str(&format!(
            "\n\n## Sessions\n\nAdded: {}\nUpdated: {}\nUnchanged: {}\nArchived: {}",
            sr.added, sr.updated, sr.unchanged, sr.sessions_archived
        ));
    }
    out
}

fn symbol_to_json(s: &crate::code::symbol::Symbol) -> serde_json::Value {
    serde_json::json!({
        "name": s.name.as_ref(),
        "kind": s.kind.to_string(),
        "file_path": s.file_path.as_ref(),
        "line_start": s.range.start_line,
        "line_end": s.range.end_line,
        "col_start": s.range.start_column,
        "col_end": s.range.end_column,
        "signature": s.signature.as_deref(),
        "scope_context": s.scope_context.as_ref().map(|sc| format!("{sc:?}")),
    })
}

fn symbols_to_json_string(symbols: &[crate::code::symbol::Symbol]) -> Result<String, McpError> {
    let json_symbols: Vec<serde_json::Value> = symbols.iter().map(symbol_to_json).collect();
    serde_json::to_string(&json_symbols)
        .map_err(|e| mcp_error(format!("failed to serialize symbols: {e}")))
}

/// `symbols_in_file` — list all symbols in a file, ordered by position.
pub async fn symbols_in_file_impl(
    handle: &RepoHandle,
    params: &SymbolsInFileParams,
) -> Result<String, McpError> {
    let idx_guard = acquire_handle_code_index(handle).await?;
    let Some(facade) = idx_guard.as_ref() else {
        return Err(mcp_error("code index not available — run `update` first"));
    };
    let symbols = facade
        .db()
        .symbols_in_file_ordered(&params.file)
        .map_err(|e| mcp_error(format!("symbols_in_file: {e}")))?;

    symbols_to_json_string(&symbols)
}

/// `code_find` — exact symbol lookup by name with optional filters.
pub async fn code_find_impl(
    handle: &RepoHandle,
    params: &CodeFindParams,
) -> Result<String, McpError> {
    let idx_guard = acquire_handle_code_index(handle).await?;
    let Some(facade) = idx_guard.as_ref() else {
        return Err(mcp_error("code index not available — run `update` first"));
    };

    let kind = crate::core::code::parse_kind_filter(params.kind.as_deref())
        .map_err(|e| mcp_error(e.to_string()))?;
    let limit = params.limit.unwrap_or(50) as usize;

    let (results, total) = facade.query_symbols(
        crate::code::storage::NameMatch::Exact(&params.name),
        kind.as_deref(),
        params
            .file
            .as_deref()
            .map(crate::code::storage::FileMatch::Contains),
        limit,
    );

    // `total` travels with the rows: a boilerplate name like `tests` matches
    // hundreds of definitions, and a capped array alone reads as the whole set.
    let json_symbols: Vec<serde_json::Value> = results.iter().map(symbol_to_json).collect();
    serde_json::to_string(&serde_json::json!({
        "total": total,
        "showing": json_symbols.len(),
        "symbols": json_symbols,
    }))
    .map_err(|e| mcp_error(format!("failed to serialize symbols: {e}")))
}

/// `symbol_at_position` — find the innermost symbol at a given file position.
///
/// `params.line` is 1-based, which is what every line number Claude has already
/// seen is: search results render `start_line + 1`, and so does every editor.
/// The stored column is a 0-based tree-sitter row, so the conversion happens
/// here — passing the parameter straight through named the symbol one line down.
pub async fn symbol_at_position_impl(
    handle: &RepoHandle,
    params: &SymbolAtPositionParams,
) -> Result<String, McpError> {
    let idx_guard = acquire_handle_code_index(handle).await?;
    let Some(facade) = idx_guard.as_ref() else {
        return Err(mcp_error("code index not available — run `update` first"));
    };
    let row = params.line.saturating_sub(1);
    let symbol = facade
        .db()
        .symbol_at_position(&params.file, row, params.col)
        .map_err(|e| mcp_error(format!("symbol_at_position: {e}")))?;

    match symbol {
        Some(s) => Ok(serde_json::json!({
            "name": s.name.as_ref(),
            "kind": format!("{:?}", s.kind),
            "file_path": s.file_path.as_ref(),
            "line_start": s.range.start_line,
            "line_end": s.range.end_line,
            "col_start": s.range.start_column,
            "col_end": s.range.end_column,
            "signature": s.signature.as_deref(),
            "module_path": s.module_path.as_deref(),
        })
        .to_string()),
        None => Ok("null".to_string()),
    }
}

/// Hop limit for `graph` path queries over MCP (the CLI exposes `--max-hops`).
const GRAPH_MCP_MAX_HOPS: u32 = 6;

/// `graph` — knowledge-graph queries. Dispatches by direction (links/backlinks/
/// neighbors/path) into the graph store and returns formatted text.
pub async fn graph_impl(handle: &RepoHandle, params: &GraphParams) -> Result<String, McpError> {
    use crate::store::graph;

    let mut store = hook_store(handle).await?;
    let mut ctx_guard = store.slot();
    let _hold = crate::core::SlotHold::start("graph_impl");

    let relation = params.relation.as_deref();
    let entity = &params.entity;

    // Memory scope: traverse the memory-entry graph (memory_edges) instead of the
    // document graph. Only links/backlinks are meaningful here.
    if params.scope.as_deref() == Some("memory") {
        let rel = params
            .relation
            .as_deref()
            .map(|r| r.parse::<MemoryRelation>())
            .transpose()
            .map_err(mcp_error)?;
        let direction = params.direction.as_str();
        if !matches!(direction, "links" | "backlinks") {
            return Err(mcp_error(format!(
                "scope=memory supports links and backlinks, not '{direction}'."
            )));
        }
        let output = crate::core::run_guarded_read(&mut ctx_guard, "memory graph query", |ctx| {
            let edges = if direction == "links" {
                memory_graph::outgoing(&ctx.conn, entity, rel)
            } else {
                memory_graph::incoming(&ctx.conn, entity, rel)
            }?;
            Ok(format_memory_graph_edges(entity, direction, &edges))
        })
        .ok_or_else(|| mcp_error("Database not initialized"))?
        .map_err(|e| mcp_store_error("Memory graph query failed", e))?;
        return Ok(output);
    }

    let direction = params.direction.as_str();
    if !matches!(direction, "links" | "backlinks" | "neighbors" | "path") {
        return Err(mcp_invalid(format!(
            "Unknown direction '{direction}'. Use links, backlinks, neighbors, or path."
        )));
    }
    let to = if direction == "path" {
        Some(
            params
                .to
                .as_deref()
                .ok_or_else(|| mcp_invalid("direction=path requires 'to'"))?,
        )
    } else {
        None
    };
    let output = crate::core::run_guarded_read(&mut ctx_guard, "document graph query", |ctx| {
        Ok(match direction {
            "links" => {
                let doc = resolve_document(&ctx.conn, entity)?;
                let edges = graph::get_outgoing(&ctx.conn, doc.id, relation)?;
                let views = graph::edge_views(&ctx.conn, &edges)?;
                format_graph_edges(entity, "links", &views)
            }
            "backlinks" => {
                let edges = graph::get_incoming(&ctx.conn, entity, relation)?;
                let views = graph::edge_views(&ctx.conn, &edges)?;
                format_graph_edges(entity, "backlinks", &views)
            }
            "neighbors" => {
                let doc = resolve_document(&ctx.conn, entity)?;
                let nbrs = graph::neighbors(&ctx.conn, doc.id, relation, params.depth)?;
                format_graph_neighbors(entity, &nbrs)
            }
            "path" => {
                let to = to.expect("path destination was validated");
                let doc = resolve_document(&ctx.conn, entity)?;
                match graph::shortest_path(&ctx.conn, doc.id, to, GRAPH_MCP_MAX_HOPS)? {
                    Some(nodes) => format!("{}: {}", entity, nodes.join(" -> ")),
                    None => format!("No path from {entity} to {to}."),
                }
            }
            _ => unreachable!("direction was validated"),
        })
    })
    .ok_or_else(|| mcp_error("Database not initialized"))?
    .map_err(|e| mcp_store_error("Document graph query failed", e))?;
    Ok(output)
}

fn format_memory_graph_edges(
    entity: &str,
    label: &str,
    edges: &[crate::store::memory_graph::MemoryEdge],
) -> String {
    if edges.is_empty() {
        return format!("No {label} for {entity}.");
    }
    let mut out = format!("{label} for {entity}:");
    for e in edges {
        // links: show where this entry points; backlinks: show who points here.
        let other = if label == "links" {
            &e.target_ref
        } else {
            &e.source_id
        };
        out.push_str(&format!(
            "\n- {} (via {}, {})",
            other, e.relation, e.target_kind
        ));
    }
    out
}

fn format_graph_edges(
    entity: &str,
    label: &str,
    edges: &[crate::store::graph::EdgeView],
) -> String {
    if edges.is_empty() {
        return format!("No {label} for {entity}.");
    }
    let mut out = format!("{} {label} for {entity}:\n", edges.len());
    for e in edges {
        out.push_str(&format!(
            "  {} --{}--> {} ({})\n",
            e.source, e.relation, e.target_ref, e.source_kind
        ));
    }
    out
}

fn format_graph_neighbors(entity: &str, neighbors: &[crate::store::graph::Neighbor]) -> String {
    if neighbors.is_empty() {
        return format!("No neighbors for {entity}.");
    }
    let mut out = format!("{} neighbors of {entity}:\n", neighbors.len());
    for n in neighbors {
        out.push_str(&format!(
            "  {} (depth {}, via {})\n",
            n.entity,
            n.depth,
            n.via.join(", ")
        ));
    }
    out
}

/// `code_graph` output: prose for agents, resolved symbols for programmatic
/// callers.
///
/// Both come out of the same traversal. The prose is the agent-facing product
/// and stays exactly as it reads today; `symbols` exists so a client that wants
/// locations (an editor's "find references", say) never has to scrape the
/// prose back apart. Only the hook socket ships both — the MCP tool keeps
/// returning `text` alone.
#[derive(Debug)]
pub struct CodeGraphOutput {
    pub text: String,
    pub symbols: Vec<crate::code::symbol::Symbol>,
}

fn resolve_symbol(
    facade: &IndexFacade,
    name: &str,
    symbol_id: Option<u32>,
) -> Result<crate::code::symbol::Symbol, McpError> {
    if let Some(id) = symbol_id {
        let symbol_id = crate::code::types::SymbolId::new(id)
            .ok_or_else(|| mcp_error("Invalid symbol_id: 0 is reserved."))?;
        return facade
            .get_symbol(symbol_id)
            .ok_or_else(|| mcp_error(format!("Symbol not found: sym#{id}.")));
    }

    let matches = facade.find_symbols_by_name(name);
    match matches.len() {
        0 if name.len() >= 3 => {
            let fuzzy = facade.search_symbols(name, 10);
            match fuzzy.len() {
                0 => Err(mcp_error(format!("No symbol found: '{name}'."))),
                1 => Ok(fuzzy.into_iter().next().expect("one fuzzy symbol")),
                _ => Err(disambiguation_error(name, &fuzzy)),
            }
        }
        0 => Err(mcp_error(format!("No symbol found: '{name}'."))),
        1 => Ok(matches.into_iter().next().expect("one exact symbol")),
        _ => Err(disambiguation_error(name, &matches)),
    }
}

pub(super) fn disambiguation_error(
    name: &str,
    candidates: &[crate::code::symbol::Symbol],
) -> McpError {
    let mut message = format!("Multiple symbols match '{name}'. Pass symbol_id:\n");
    for symbol in candidates {
        let scope = match &symbol.scope_context {
            Some(crate::code::symbol::ScopeContext::ClassMember {
                class_name: Some(class_name),
            }) => format!(" [in {class_name}]"),
            Some(crate::code::symbol::ScopeContext::Local {
                parent_name: Some(parent_name),
                ..
            }) => format!(" [in {parent_name}]"),
            _ => String::new(),
        };
        let signature = symbol
            .signature
            .as_ref()
            .map(|value| format!(" `{}`", truncate_text(value.trim(), 60)))
            .unwrap_or_default();
        message.push_str(&format!(
            "  sym#{} - {:?} {} in {} ({}){}{}\n",
            symbol.id.value(),
            symbol.kind,
            symbol.name,
            symbol.file_path,
            symbol.range,
            scope,
            signature,
        ));
    }
    mcp_error(message)
}

/// `code_graph` — call graph queries. Resolves the symbol then dispatches by
/// direction (calls/callers/impact).
pub async fn code_graph_impl(
    handle: &RepoHandle,
    params: &CodeGraphParams,
) -> Result<CodeGraphOutput, McpError> {
    let idx_guard = acquire_handle_code_index(handle).await?;
    let Some(facade) = idx_guard.as_ref() else {
        return Ok(CodeGraphOutput {
            text: "Code index is being rebuilt, retry shortly.".to_string(),
            symbols: Vec::new(),
        });
    };

    let symbol = resolve_symbol(facade, &params.name, params.symbol_id)?;

    // How many entries got here on the strength of a bare name alone, and — for
    // `impact` — how many of those the walk refused to continue through.
    // Counted here because the tier is what the walk returns; reporting it is
    // the useful statement on this side, where every edge is resolved by
    // construction and a `CallTarget` would say `Resolved` every time.
    let mut unplaced_arrivals = 0usize;
    let mut stopped_arrivals = 0usize;
    let mut call_evidence = Vec::new();
    let hits: Vec<crate::code::symbol::Symbol> = match params.direction.as_str() {
        "calls" => {
            let (calls, _) = crate::core::code::classify_calls(facade, symbol.id);
            calls
                .into_iter()
                .map(|call| {
                    call_evidence.push((call.tier, call.is_unique));
                    call.symbol
                })
                .collect()
        }
        "callers" => facade
            .get_callers_by_tier(symbol.id)
            .into_iter()
            .map(|(s, tier)| {
                unplaced_arrivals += usize::from(tier == crate::code::storage::TIER_UNPLACED);
                s
            })
            .collect(),
        "impact" => {
            let radius = facade.get_impact_by_tier(symbol.id, params.max_depth);
            stopped_arrivals = radius.stopped_arrivals;
            // The ambiguous arrivals go last, under their own heading: the two
            // groups answer different questions and a single list merges them.
            let mut reached = radius.reached;
            reached.sort_by_key(|(_, tier)| *tier == crate::code::storage::TIER_UNPLACED);
            reached
                .into_iter()
                .map(|(s, tier)| {
                    unplaced_arrivals += usize::from(tier == crate::code::storage::TIER_UNPLACED);
                    s
                })
                .collect()
        }
        _ => {
            return Err(mcp_error(format!(
                "Invalid direction: '{}'. Valid: calls, callers, impact.",
                params.direction
            )));
        }
    };

    let symbols = hits.clone();

    // What the call graph could not place, for the `calls` direction only —
    // it is the direction that has targets at all. Without this an answer of
    // "does not call any indexed functions" reads as "calls nothing", which is
    // wrong for the majority of symbols: most of what code calls lives in
    // another crate or on a receiver whose type is not indexed.
    let unplaced = if params.direction == "calls" {
        unplaced_calls(facade, symbol.id)
    } else {
        crate::core::code::UnplacedCalls::default()
    };

    if hits.is_empty() {
        let text = match params.direction.as_str() {
            "calls" => format!(
                "{} ({:?}) calls no indexed function.{}{}",
                symbol.name,
                symbol.kind,
                unplaced_suffix(&unplaced),
                receiver_inference_note(&symbol.file_path, &unplaced, &call_evidence)
            ),
            "callers" => format!(
                "{} ({:?}) has no indexed callers.",
                symbol.name, symbol.kind
            ),
            _ => format!(
                "{} ({:?}) has no reachable symbols within {} hop(s).",
                symbol.name, symbol.kind, params.max_depth
            ),
        };
        return Ok(CodeGraphOutput { text, symbols });
    }

    let mut text = match params.direction.as_str() {
        "calls" => format!(
            "{} ({:?}) calls {} indexed function(s).{}{}\n\n",
            symbol.name,
            symbol.kind,
            hits.len(),
            unplaced_suffix(&unplaced),
            receiver_inference_note(&symbol.file_path, &unplaced, &call_evidence)
        ),
        "callers" => format!(
            "{} ({:?}) is called by {} function(s).{}\n\n",
            symbol.name,
            symbol.kind,
            hits.len(),
            unplaced_suffix_arrivals(unplaced_arrivals, &symbol.name)
        ),
        _ => format!(
            "Impact radius for {} ({:?}): {} symbol(s) within {} hop(s).{}\n\n",
            symbol.name,
            symbol.kind,
            hits.len() - unplaced_arrivals,
            params.max_depth,
            impact_coverage_note(unplaced_arrivals, stopped_arrivals, &symbol.name)
        ),
    };
    // Where the placed arrivals end and the ambiguous frontier begins. Only
    // `impact` sorts its hits this way; the other directions never split.
    let frontier_starts_at = hits.len() - unplaced_arrivals;
    for (index, sym) in hits.iter().enumerate() {
        if params.direction == "impact" && index == frontier_starts_at {
            text.push_str(
                "Ambiguous frontier — reached by an unqualified call, so the walk stopped \
                 here rather than report what they call:\n\n",
            );
        }
        text.push_str(&format_symbol(sym));
        if let Some((tier, is_unique)) = call_evidence.get(index) {
            text.push_str(&format!(
                "    Resolution: tier {tier}, {}\n",
                if *is_unique {
                    "unique"
                } else {
                    "candidate list"
                }
            ));
        }
        text.push('\n');
    }

    Ok(CodeGraphOutput { text, symbols })
}

/// How far to trust a callers or impact list: the entries that arrived through
/// a call no rule could place name this symbol only because they name *a*
/// symbol of this name.
fn unplaced_suffix_arrivals(unplaced: usize, name: &str) -> String {
    if unplaced == 0 {
        return String::new();
    }
    format!(" {unplaced} arrived through an unqualified call and may belong to another `{name}`.")
}

/// How far an impact radius goes, and where it stopped.
///
/// Two separate facts, and the second is the one a list cannot show. How many
/// entries are here on a name alone says how much of the list to distrust; how
/// many of those the walk refused to continue through says the list is short by
/// their subtrees. Without the second, a truncated radius reads as exhaustive
/// and a real caller two hops out is never mentioned at all.
fn impact_coverage_note(ambiguous: usize, stopped: usize, name: &str) -> String {
    if ambiguous == 0 {
        return String::new();
    }
    let mut note = format!(
        " {ambiguous} more arrived through an unqualified call and may belong to another \
         `{name}`; they are listed apart."
    );
    if stopped > 0 {
        note.push_str(&format!(
            " The walk stopped at {stopped} of them, so the radius is short by whatever \
             those call."
        ));
    }
    note
}

/// The calls of `symbol_id` that no rule placed on an indexed symbol.
fn unplaced_calls(
    facade: &crate::code::indexing::IndexFacade,
    symbol_id: crate::code::types::SymbolId,
) -> crate::core::code::UnplacedCalls {
    let (_, unplaced) = crate::core::code::classify_calls(facade, symbol_id);
    unplaced
}

/// One sentence naming what fell outside the index, empty when nothing did.
///
/// Names the external targets rather than only counting them: knowing a symbol
/// calls `std::fs::write` is what tells Claude to stop looking for it here.
fn unplaced_suffix(unplaced: &crate::core::code::UnplacedCalls) -> String {
    let mut parts = Vec::new();
    if !unplaced.external.is_empty() {
        parts.push(format!(
            "{} outside this index ({})",
            unplaced.external.len(),
            unplaced.external.join(", ")
        ));
    }
    if !unplaced.unknown.is_empty() {
        parts.push(format!(
            "{} on receivers of unindexed type",
            unplaced.unknown.len()
        ));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" Also calls {}.", parts.join(", "))
    }
}

/// Why a non-Rust `calls` answer is weaker than a Rust one, empty when the
/// distinction cannot bite.
///
/// Call-site receiver-type inference exists for Rust only:
/// `src/code/parsing/rust/parser.rs` is the sole producer of
/// `Call::receiver_type`, and every other parser leaves it `None`. So for the
/// other 13 indexed languages a method call carries no receiver type, and the
/// cascade has nothing to place it with beyond the written name — which is the
/// unplaced tier, or no candidate at all. Without this sentence a TypeScript
/// answer reads as authoritative as a Rust one.
///
/// Emitted only when the weakness is actually present: a non-Rust symbol whose
/// calls all resolved at a near tier through a written qualifier is as
/// trustworthy as a Rust one, and the note would be noise.
fn receiver_inference_note(
    file_path: &str,
    unplaced: &crate::core::code::UnplacedCalls,
    tiers: &[(i64, bool)],
) -> String {
    use crate::code::parsing::language::Language;

    // Extension only, never `Language::from_path`: that one falls back to
    // reading the file for a shebang, and this runs on an MCP hot path.
    let language = std::path::Path::new(file_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .and_then(Language::from_extension);
    if language == Some(Language::Rust) {
        return String::new();
    }

    let by_name_only = !unplaced.unknown.is_empty()
        || tiers
            .iter()
            .any(|(tier, _)| *tier == crate::code::storage::TIER_UNPLACED);
    if !by_name_only {
        return String::new();
    }

    " Receiver-type inference runs for Rust only, so a method call in this file \
     resolves on its written name alone: confirm the receiver's type in the \
     source before trusting a match."
        .to_string()
}

/// `usage` — token economy audit. Reads session + lifetime stats and returns
/// a JSON-formatted string. `session_id` is the daemon-global current session.
pub async fn usage_impl(
    handle: &RepoHandle,
    params: &UsageParams,
    session_id: i64,
) -> Result<String, McpError> {
    let mut store = hook_store(handle).await?;
    let mut ctx_guard = store.slot();
    let _hold = crate::core::SlotHold::start("usage_impl");
    let (session, session_tool_usage, lifetime, lifetime_tool_usage) =
        crate::core::run_guarded_read(&mut ctx_guard, "usage report", |ctx| {
            let session = if session_id > 0 {
                stats::get_session(&ctx.conn, session_id)?
            } else {
                None
            };
            let session_tool_usage = if session_id > 0 {
                stats::get_tool_usage(&ctx.conn, session_id)?
            } else {
                Vec::new()
            };
            let lifetime = if params.session_only {
                None
            } else {
                Some(stats::get_aggregate_stats(&ctx.conn)?)
            };
            let lifetime_tool_usage = if params.session_only {
                Vec::new()
            } else {
                stats::get_aggregate_tool_usage(&ctx.conn)?
            };
            Ok((session, session_tool_usage, lifetime, lifetime_tool_usage))
        })
        .ok_or_else(|| mcp_error("Database not initialized"))?
        .map_err(|e| mcp_error(format!("Failed to read usage: {e}")))?;

    let primary_tools = if params.session_only {
        &session_tool_usage
    } else {
        &lifetime_tool_usage
    };
    let mut top_sorted: Vec<&stats::ToolUsageRecord> = primary_tools.iter().collect();
    top_sorted.sort_by_key(|r| std::cmp::Reverse(r.call_count));
    let top_5_most_called: Vec<Value> = top_sorted
        .iter()
        .take(5)
        .map(|r| {
            json!({
                "tool_name": r.tool_name,
                "call_count": r.call_count,
            })
        })
        .collect();

    let per_tool: Vec<Value> = session_tool_usage
        .iter()
        .map(|r| {
            json!({
                "tool_name": r.tool_name,
                "call_count": r.call_count,
                "total_tokens": r.total_tokens,
                "total_results": r.total_results,
            })
        })
        .collect();

    let session_json = session.as_ref().map(|s| {
        json!({
            "id": s.id,
            "total_calls": s.total_calls,
            "total_tokens": s.total_tokens,
            "truncations": s.truncation_count,
        })
    });

    let mut out = json!({
        "session": session_json,
        "per_tool": per_tool,
        "top_5_most_called": top_5_most_called,
    });

    if let Some(l) = lifetime {
        out["lifetime"] = json!({
            "total_sessions": l.total_sessions,
            "total_calls": l.total_calls,
            "total_tokens": l.total_tokens,
            "truncations": l.total_truncations,
            "avg_tokens_per_call": l.avg_tokens_per_call,
        });
        let lifetime_per_tool: Vec<Value> = lifetime_tool_usage
            .iter()
            .map(|r| {
                json!({
                    "tool_name": r.tool_name,
                    "call_count": r.call_count,
                    "total_tokens": r.total_tokens,
                    "total_results": r.total_results,
                })
            })
            .collect();
        out["lifetime_per_tool"] = Value::Array(lifetime_per_tool);
    }

    serde_json::to_string_pretty(&out)
        .map_err(|e| mcp_error(format!("Failed to serialize usage: {e}")))
}

/// `repos` — one row per known repo, rendered by the code `mdkb repos list`
/// prints with. `registry` is the daemon's own list (global mode); without one,
/// the persisted map, which is what the CLI reads when no daemon runs.
pub async fn repos_impl(registry: Option<&RepoRegistry>) -> Result<String, McpError> {
    let rows = if let Some(registry) = registry {
        let roots = registry.listed_roots();
        let opened = registry.last_opened();
        tokio::task::spawn_blocking(move || {
            crate::daemon::repo_listing::list_repos_with_opened(&roots, &opened)
        })
        .await
        .map_err(|e| mcp_error(format!("repos: listing task failed: {e}")))?
    } else {
        let roots = crate::daemon::repo_map::read_known_roots(
            &crate::daemon::config::DaemonConfig::daemon_home().join("repos.json"),
        );
        tokio::task::spawn_blocking(move || crate::daemon::repo_listing::list_repos(&roots))
            .await
            .map_err(|e| mcp_error(format!("repos: listing task failed: {e}")))?
    };
    if rows.is_empty() {
        return Ok("No repos known.\n".to_string());
    }
    Ok(crate::daemon::repo_listing::render_text(&rows))
}

// ── Hook dispatch impls ───────────────────────────────────────────────────────
// These return raw hook envelopes (hookSpecificOutput) rather than {text:...}.
// Called from dispatch_call "hook.*" arms and from hook_client's no-daemon path.

/// Hook log files (`hook-events.jsonl`, `hook-slow.jsonl`) are rotated once they
/// exceed this size: the oldest half of the lines is dropped on the next append,
/// keeping the log bounded without an external logrotate.
pub const HOOK_LOG_CAP_BYTES: u64 = 1024 * 1024; // 1 MiB

/// Byte budget of one UserPromptSubmit recall injection: it is added to the
/// context of every prompt, so the recall lines are dropped to fit it.
const RECALL_PAYLOAD_BUDGET_BYTES: usize = 2048;

const CALL_GRAPH_HINT: &str = "\n💡 This looks like a call-graph query. Use `code_graph(name)` or `code_graph(name, direction=\"callers\"|\"callees\"|\"impact\")` — one MCP call replaces multi-file Grep.\n";

/// What the priors block may take so that, with its header (`## mdkb: priors`,
/// blank line, two newlines around it) and the call-graph hint, the body still
/// fits [`RECALL_PAYLOAD_BUDGET_BYTES`] even when nothing else is injected.
const PRIOR_BLOCK_BUDGET_BYTES: usize =
    RECALL_PAYLOAD_BUDGET_BYTES - CALL_GRAPH_HINT.len() - "\n## mdkb: priors\n\n\n".len();

/// Byte room for the trigger-matched lines of one injection. A line that does
/// not fit is refused before anything records it as injected, so it stays
/// eligible on a later call. Shared by every hook that injects trigger lines.
struct LineBudget {
    room: usize,
}

impl LineBudget {
    /// `room` is what the block may take; the trailing session line is
    /// reserved up front because it is added after the lines it follows.
    fn new(room: usize, session_line: &str) -> Self {
        Self {
            room: room.saturating_sub(session_line.len() + 1),
        }
    }

    fn admit(&mut self, line: &str) -> bool {
        match self.room.checked_sub(line.len() + 1) {
            Some(left) => {
                self.room = left;
                true
            }
            None => false,
        }
    }
}

#[derive(Debug)]
struct HookPayload {
    bytes: usize,
    blocks: std::collections::BTreeMap<&'static str, usize>,
}

impl HookPayload {
    fn single(result: &Value, block: &'static str) -> Option<Self> {
        let context = result
            .pointer("/hookSpecificOutput/additionalContext")?
            .as_str()?;
        if context.is_empty() {
            return None;
        }
        let mut blocks = std::collections::BTreeMap::new();
        blocks.insert(block, context.len());
        Some(Self {
            bytes: context.len(),
            blocks,
        })
    }

    fn from_parts(result: &Value, parts: Vec<(&'static str, usize)>) -> Option<Self> {
        let context = result
            .pointer("/hookSpecificOutput/additionalContext")?
            .as_str()?;
        if context.is_empty() {
            return None;
        }
        let mut blocks = std::collections::BTreeMap::new();
        for (name, bytes) in parts {
            *blocks.entry(name).or_insert(0) += bytes;
        }
        debug_assert_eq!(blocks.values().sum::<usize>(), context.len());
        Some(Self {
            bytes: context.len(),
            blocks,
        })
    }
}

/// Append `line` (which must already end in `\n`) to `path`. If the file exceeds
/// [`HOOK_LOG_CAP_BYTES`], the oldest half of its lines is dropped first so the
/// newest history is retained. Best-effort — I/O errors are swallowed.
pub fn append_hook_log(path: &std::path::Path, line: &str) {
    use std::io::Write as _;

    if std::fs::metadata(path)
        .map(|m| m.len() > HOOK_LOG_CAP_BYTES)
        .unwrap_or(false)
    {
        if let Ok(content) = std::fs::read_to_string(path) {
            let lines: Vec<&str> = content.lines().collect();
            // Keep the newest half (drop the older half).
            let kept = lines[lines.len() / 2..].join("\n");
            let rewritten = if kept.is_empty() {
                String::new()
            } else {
                format!("{kept}\n")
            };
            let _ = std::fs::write(path, rewritten);
        }
    }

    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// A tool hook that did nothing. Measured 2026-10-27 over 77 stores: 165,000 of
/// 210,000 rows were these, at a median of 0 ms, and no consumer reads anything
/// from them that `fired` rows do not already say.
fn is_tool_hook_noop(event: &str, outcome: &str) -> bool {
    matches!(event, "pre_tool_use" | "post_tool_use") && outcome == "skipped"
}

/// Append one line to `hook-events.jsonl` in the store the hook ran against;
/// also `hook-slow.jsonl` when elapsed exceeds the configured budget. The store,
/// not `.mdkb/` — a namespaced process writes nothing outside its namespace,
/// telemetry included. Best-effort — silently drops on I/O failure. Designed to
/// run inside `spawn_blocking`.
fn log_hook_event(
    root: std::path::PathBuf,
    event: &str,
    outcome: &str,
    elapsed_ms: u64,
    slow_threshold_ms: u64,
) {
    log_hook_event_full(
        root,
        event,
        outcome,
        None,
        None,
        None,
        elapsed_ms,
        slow_threshold_ms,
    );
}

/// [`log_hook_event`] plus the `reason` an outcome carries, omitted when there
/// is none. An outcome without its reason is what made the mining outage
/// unreadable: `failed` alone cannot be told from a distiller that is missing,
/// one that refuses the request, and one that answers with prose.
fn log_hook_event_with_reason(
    root: std::path::PathBuf,
    event: &str,
    outcome: &str,
    reason: Option<&str>,
    elapsed_ms: u64,
    slow_threshold_ms: u64,
) {
    log_hook_event_full(
        root,
        event,
        outcome,
        reason,
        None,
        None,
        elapsed_ms,
        slow_threshold_ms,
    );
}

/// [`log_hook_event`] plus the per-phase split of `elapsed_ms`, and the reason
/// the outcome carries.
///
/// `elapsed_ms` alone says a hook was slow and nothing about where the time
/// went: SessionStart averaged 476 ms against a 200 ms budget for as long as
/// the telemetry existed, and no row ever said which of its five phases was
/// responsible. Answering that from the outside means re-running the hook under
/// a profiler on a store that reproduces the problem — the store is the input,
/// so it usually does not.
#[allow(clippy::too_many_arguments)] // thin pass-through to log_hook_event_full's row shape
fn log_hook_event_with_phases(
    root: std::path::PathBuf,
    event: &str,
    outcome: &str,
    reason: Option<&str>,
    phases: &PhaseTimings,
    payload: Option<&HookPayload>,
    elapsed_ms: u64,
    slow_threshold_ms: u64,
) {
    log_hook_event_full(
        root,
        event,
        outcome,
        reason,
        (if event == "user_prompt_submit" {
            Some(phases.accounted_json(elapsed_ms, outcome == "deadline"))
        } else {
            phases.as_json()
        })
        .map(|value| serde_json::Map::from_iter([("phases".to_string(), value)])),
        payload,
        elapsed_ms,
        slow_threshold_ms,
    );
}

/// [`log_hook_event`] plus the shadow-recall row: what the automatic floor
/// would have injected into a prompt the sigil gate left alone.
///
/// The counters the sigil default has to be decided on — injection rate,
/// precision, repetition, P95 latency — cannot be read off the existing rows,
/// which only say `skipped` 1708 times in a row. This is the row that can
/// answer them, and it exists so the flip is decided on a week of measurement
/// rather than on the fixture, which scores precision 1.000 at every floor
/// from 0.40 up and so cannot rank them.
#[allow(clippy::too_many_arguments)] // thin pass-through to the hook log row
fn log_hook_event_with_shadow(
    root: std::path::PathBuf,
    event: &str,
    outcome: &str,
    shadow: &ShadowRecall,
    phases: Option<&PhaseTimings>,
    payload: Option<&HookPayload>,
    elapsed_ms: u64,
    slow_threshold_ms: u64,
) {
    log_hook_event_full(
        root,
        event,
        outcome,
        None,
        Some({
            let mut extra = serde_json::Map::from_iter([("shadow".to_string(), shadow.as_json())]);
            if let Some(phases) = phases {
                extra.insert(
                    "phases".to_string(),
                    phases.accounted_json(elapsed_ms, outcome == "deadline"),
                );
            }
            extra
        }),
        payload,
        elapsed_ms,
        slow_threshold_ms,
    );
}

/// `extra` carries event-specific fields: phase timings and shadow observations.
#[allow(clippy::too_many_arguments)] // one field per element of the common hook-log row
fn log_hook_event_full(
    root: std::path::PathBuf,
    event: &str,
    outcome: &str,
    reason: Option<&str>,
    extra: Option<serde_json::Map<String, Value>>,
    hook_payload: Option<&HookPayload>,
    elapsed_ms: u64,
    slow_threshold_ms: u64,
) {
    if !crate::daemon::config::hook_telemetry_enabled() || is_tool_hook_noop(event, outcome) {
        return;
    }
    let ts = chrono::Utc::now().timestamp();
    let mut payload = serde_json::json!({
        "ts": ts,
        "event": event,
        "outcome": outcome,
        "elapsed_ms": elapsed_ms,
    });
    if let Some(reason) = reason {
        payload["reason"] = serde_json::json!(reason);
    }
    if let Some(extra) = extra {
        for (field, value) in extra {
            payload[&field] = value;
        }
    }
    if let Some(hook_payload) = hook_payload {
        payload["payload_bytes"] = serde_json::json!(hook_payload.bytes);
        payload["payload_blocks"] = serde_json::json!(hook_payload.blocks);
    }
    let mut line = payload.to_string();
    line.push('\n');
    let mdkb_dir = crate::store::namespace::store_dir(&root).unwrap_or_else(|_| root.join(".mdkb"));
    append_hook_log(&mdkb_dir.join("hook-events.jsonl"), &line);
    if elapsed_ms > slow_threshold_ms {
        append_hook_log(&mdkb_dir.join("hook-slow.jsonl"), &line);
    }
}

/// The project a session is working in, as a token the warmup selectors match
/// against entry tags. `None` = unscoped, and every caller must then behave
/// exactly as it did before scoping existed.
///
/// One `.mdkb` store routinely anchors a whole family of sibling projects, so
/// the store root cannot identify the project — but the first path segment
/// below it can. That segment is only trusted when a collection of that name is
/// registered: collections are created one per subproject, which makes them the
/// store's own statement of "these folders are projects" and keeps a stray
/// `scratch/` or `tmp/` from inventing a scope nobody tagged entries with.
///
/// Deliberately NOT derived from `source_path`: it is populated on a small
/// minority of entries and points at the writing tool's directory, not at the
/// project. Tags are populated and do discriminate — see [`entry_in_scope`].
///
/// The returned token is lowercased so tag matching has a single form.
fn project_scope_token(
    root: &std::path::Path,
    cwd: Option<&std::path::Path>,
    collection_names: &[String],
) -> Option<String> {
    let relative = cwd?.strip_prefix(root).ok()?;
    let segment = match relative.components().next()? {
        std::path::Component::Normal(s) => s.to_str()?,
        _ => return None,
    };
    collection_names
        .iter()
        .any(|name| name.eq_ignore_ascii_case(segment))
        .then(|| segment.to_lowercase())
}

/// True when `entry` belongs to the project named by `token` (lowercased by
/// [`project_scope_token`]). An entry with no matching tag is out of scope, not
/// unwanted: cross-cutting knowledge is demoted in ranking, never filtered.
fn entry_in_scope(entry: &crate::store::memory::MemoryEntry, token: &str) -> bool {
    entry.tags.iter().any(|tag| tag.to_lowercase() == token)
}

/// Minimum confidence for a prior to be treated as "curated" — the threshold
/// the recall gate and the warmup reserved-prior slot both key off.
const PRIOR_CONFIDENCE_GATE: f64 = 0.7;

/// Drop the scores now that nothing else decides admission.
///
/// There used to be a `min_recall_score` floor here, over
/// `rrf_norm * 0.7 + confidence * 0.3`. It could not do the job it was named
/// for: `rrf_norm` is max-normalized, so the best candidate for any prompt
/// scores 1.0 and the sum clears any sane floor — and the confidence term let
/// a well-confirmed entry about something else buy its way in. The gate is now
/// absolute and lives in `search_entries_hybrid_fts`
/// (`search.memory.min_recall_cosine`), before normalization. Confidence is
/// back to what it is good for: ordering what was admitted.
///
/// One thing is still decided here: a disputed entry — one whose last signal was
/// a refutation — is never injected, whatever it scored. Confidence alone cannot
/// do that job, because an entry confirmed twenty times and refuted once still
/// scores 0.84. The score measures how well an entry is believed; being told it
/// is wrong is a different fact, and unasked injection is the one surface where
/// it has to win. The entry stays searchable: an explicit `memory search` still
/// returns it, so a refutation hides nothing from someone who asks.
/// Identifiers and paths in a prompt: tokens a memory can share with it
/// that are specific enough to mean the same thing.
fn recall_identifier_tokens(prompt: &str) -> Vec<String> {
    let mut out = crate::cli::hook_logic::path_like_tokens(prompt);
    for raw in prompt.split_whitespace() {
        let token = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        let camel =
            token.chars().skip(1).any(char::is_uppercase) && token.chars().any(char::is_lowercase);
        let specific =
            token.len() >= 3 && (token.contains(['_', '/']) || token.contains("::") || camel);
        if specific && !out.iter().any(|seen| seen == token) {
            out.push(token.to_string());
        }
    }
    out
}

/// One ledger row per entry the observation query returned, plus any
/// injected entry it did not return, in rank order.
fn ledger_candidates(
    observed: &[memory::ScoredMemoryEntry],
    injected: &[memory::MemoryEntry],
    tokens: &[String],
    now: i64,
) -> Vec<crate::store::recall_ledger::RecallCandidate> {
    use crate::store::recall_ledger::RecallCandidate;
    let injected_ids: HashSet<&str> = injected.iter().map(|e| e.id.as_str()).collect();
    let overlap = |entry: &memory::MemoryEntry| {
        let found = tokens
            .iter()
            .filter(|t| {
                entry.title.contains(t.as_str())
                    || entry.content.contains(t.as_str())
                    || entry.tags.iter().any(|tag| tag.contains(t.as_str()))
            })
            .count();
        u8::try_from(found).unwrap_or(u8::MAX)
    };
    let mut seen: HashSet<&str> = HashSet::new();
    let offered = observed
        .iter()
        .map(|e| (&e.entry, e.distance))
        .chain(injected.iter().map(|e| (e, None)));
    let mut rows = Vec::new();
    for (entry, distance) in offered {
        if !seen.insert(entry.id.as_str()) {
            continue;
        }
        rows.push(RecallCandidate {
            entry_id: entry.id.clone(),
            rank: u16::try_from(rows.len()).unwrap_or(u16::MAX),
            cosine: distance.map(|d| crate::store::hybrid::cosine_from_distance(d) as f32),
            entry_type: entry.entry_type.to_string(),
            age_days: u32::try_from((now - entry.created_at).max(0) / 86_400).unwrap_or(u32::MAX),
            overlap: overlap(entry),
            injected: injected_ids.contains(entry.id.as_str()),
            holdout: false,
        });
    }
    rows
}

/// Which eligible candidate, if any, a prompt injects as a holdout.
///
/// `seed` comes from the session and the prompt, so a replayed prompt makes
/// the same choice and a test can pin it.
fn holdout_pick(rate: f32, seed: u64, eligible: usize) -> Option<usize> {
    if eligible == 0 || rate <= 0.0 {
        return None;
    }
    let roll = (seed % 1_000_000) as f32 / 1_000_000.0;
    (roll < rate).then(|| (seed / 1_000_000) as usize % eligible)
}

/// Recall records every candidate at or above this cosine, injected or not.
/// It is the sigil floor's default, and so the lowest floor any recall mode
/// ships with: below it there is nothing a floor change could turn into an
/// injection.
const RECALL_CANDIDATE_FLOOR: f32 = crate::config::MIN_RECALL_COSINE_DEFAULT;

/// The search config the ledger's observation query runs with: the recall
/// config at the candidate floor. A disabled floor (`0.0`) stays disabled.
fn candidate_search_cfg(
    recall: &crate::config::SearchMemoryConfig,
) -> crate::config::SearchMemoryConfig {
    crate::config::SearchMemoryConfig {
        min_recall_cosine: RECALL_CANDIDATE_FLOOR.min(recall.min_recall_cosine),
        ..recall.clone()
    }
}

/// Append one prompt and its candidates to the recall ledger. Best effort:
/// a hook must not fail because its telemetry did.
fn record_recall(
    handle: &RepoHandle,
    session: &str,
    mode: RecallMode,
    floor: f32,
    candidates: Vec<crate::store::recall_ledger::RecallCandidate>,
) {
    ensure_handle_context_unless_busy(handle);
    let prompt = crate::store::recall_ledger::RecallPrompt {
        session: session.to_string(),
        mode: mode.as_str(),
        floor,
        candidate_floor: RECALL_CANDIDATE_FLOOR.min(floor),
    };
    let retention_days = handle.config.telemetry.retention_days;
    let now = chrono::Utc::now().timestamp();
    let record = move |ctx: &Context| {
        crate::store::recall_ledger::record_prompt(
            &ctx.conn,
            &prompt,
            &candidates,
            retention_days,
            now,
        )
        .map(|_| ())
    };
    // A free slot does not mean writer admission is free: a CLI process can
    // hold it. Always queue telemetry so neither admission nor SQLite blocks
    // the runtime past the hook deadline (#215-ef2e).
    write_behind_slot(SlotOpener::of(handle), "recall ledger", record);
}

/// How many times `recall_docs_limit` documents the docs leg retrieves before
/// the absolute floor drops some.
const DOC_RECALL_POOL_FACTOR: usize = 4;

/// File-stem corroboration measured on the orchestrator store (2026-10-02):
/// unrelated follow-up prompts scored at most 0.437, the relevant one 0.514.
/// Independent of the automatic memory floor, which uses memory labels.
const DOC_STEM_MIN_COSINE: f32 = 0.50;

/// The documents recall may inject: those with absolute evidence of relevance,
/// in rank order.
///
/// A hit is admitted when the cosine of its closest chunk reaches `min_cosine`,
/// or when the prompt quotes its title or path
/// ([`crate::store::hybrid::strong_lexical_match`]) — the arm that keeps a
/// store without embeddings, or an identifier-shaped query, from losing the
/// leg. A prompt word that is the document's file stem
/// ([`crate::store::hybrid::names_file_stem`]) also counts, but only with the
/// file-stem cosine floor behind it (`DOC_STEM_MIN_COSINE`:
/// measured 2026-10-02 on the orchestrator store, `followups.md` scored 0.245 –
/// 0.437 on test-method prompts that say "follow-up" and 0.514 on the Italian
/// question that really names follow-ups). Being in the BM25 result set is not
/// evidence: recall OR-expands the prompt, so one common word puts a document
/// there.
///
/// When the prompt names a directory of the pool (`tuicommander` against
/// `reports/tuicommander/`), the cosine alone no longer admits a document from
/// a sibling directory (`reports/cerebro/`); the quoting arms still do.
fn admit_doc_hits(
    hits: Vec<(crate::domain::SearchResult, Option<f64>)>,
    prompt: &str,
    min_cosine: f32,
) -> Vec<crate::domain::SearchResult> {
    let named_dirs: Vec<(String, String)> = hits
        .iter()
        .filter_map(|(hit, _)| crate::store::hybrid::project_dir(&hit.path))
        .filter(|(_, dir)| crate::store::hybrid::names_dir(prompt, dir))
        .map(|(parent, dir)| (parent.to_string(), dir.to_string()))
        .collect();
    // A sibling of the directory the prompt names is another project's
    // document: it shares the generic vocabulary of the kind (report, status,
    // analysis) and so scores a cosine above the floor, which says nothing
    // about the prompt's project.
    let is_foreign = |path: &str| {
        crate::store::hybrid::project_dir(path).is_some_and(|(parent, dir)| {
            named_dirs
                .iter()
                .any(|(named_parent, named)| named_parent == parent && named != dir)
        })
    };
    hits.into_iter()
        .filter(|(hit, cosine)| {
            tracing::debug!(
                path = %hit.path,
                ?cosine,
                foreign = is_foreign(&hit.path),
                "recall doc candidate"
            );
            cosine.is_some_and(|c| c >= f64::from(min_cosine)) && !is_foreign(&hit.path)
                || cosine.is_some_and(|c| c >= f64::from(DOC_STEM_MIN_COSINE))
                    && crate::store::hybrid::names_file_stem(prompt, &hit.path)
                || crate::store::hybrid::strong_lexical_match(
                    prompt,
                    &format!("{} {}", hit.path, hit.title.as_deref().unwrap_or_default()),
                )
        })
        .map(|(hit, _)| hit)
        .collect()
}

/// Pair each candidate with the file behind it, for [`take_present`]. The
/// directory of a collection is resolved once; a collection the index does not
/// know, or one without files on disk (sessions use virtual `{sid}-chunk-NNN`
/// keys; external collections use owner IDs), pairs with `None`. This touches the index only, so
/// it runs under the store guard; the filesystem is asked afterwards, outside
/// it — a stat on a hung mount must not hold the store lock past the hook
/// deadline.
fn with_files<T>(
    conn: &rusqlite::Connection,
    root: &std::path::Path,
    items: Vec<T>,
    key: impl Fn(&T) -> (&str, &str),
) -> Vec<(T, Option<std::path::PathBuf>)> {
    let mut dirs: std::collections::HashMap<String, Option<std::path::PathBuf>> =
        std::collections::HashMap::new();
    items
        .into_iter()
        .map(|item| {
            let (collection, path) = key(&item);
            let file = dirs
                .entry(collection.to_string())
                .or_insert_with(|| {
                    crate::store::collections::get_collection(conn, collection)
                        .ok()
                        .flatten()
                        .filter(|c| c.source != crate::domain::COLLECTION_SOURCE_SESSIONS)
                        .filter(|c| crate::store::external::source(&c.name).is_none())
                        .map(|c| root.join(c.path))
                })
                .as_ref()
                .map(|dir| dir.join(path));
            (item, file)
        })
        .collect()
}

/// The first `cap` candidates whose file is still there, in rank order, one stat
/// per candidate visited — not one per search hit or edge. Between a deletion
/// and the next `update` the index still lists the document, and recall must not
/// point at it; the row stays, `update` prunes it. A missing file, a dangling
/// symlink, a directory in the file's place (`update` indexes files only) and a
/// parent that is no longer a directory all count as gone; a stat that fails for
/// any other reason keeps the document, as does `None`, as `update` does.
fn take_present<T>(candidates: Vec<(T, Option<std::path::PathBuf>)>, cap: usize) -> Vec<T> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    candidates
        .into_iter()
        .filter(|(_, file)| {
            file.as_ref()
                .is_none_or(|file| match std::fs::metadata(file) {
                    Ok(meta) => meta.is_file(),
                    Err(error) => !matches!(error.kind(), NotFound | NotADirectory),
                })
        })
        .take(cap)
        .map(|(item, _)| item)
        .collect()
}

/// Entries recall may inject: not disputed, and not superseded. A superseded
/// entry is rendered like a current one, so injecting it next to its
/// replacement states both decisions as true; the one-hop expansion already
/// excludes superseded neighbors for the same reason.
fn injectable(entries: Vec<memory::ScoredMemoryEntry>) -> Vec<memory::MemoryEntry> {
    entries
        .into_iter()
        .map(|result| result.entry)
        .filter(|entry| {
            !entry.is_disputed() && entry.status != crate::store::memory::EntryStatus::Superseded
        })
        .collect()
}

/// True when `entry` is a `Prior` whose confidence at `now` clears the gate.
fn is_high_confidence_prior(entry: &crate::store::memory::MemoryEntry, now: i64) -> bool {
    entry.entry_type == crate::store::memory::EntryType::Prior
        && entry.confidence_at(now) >= PRIOR_CONFIDENCE_GATE
}

/// Rank merged warmup entries: drop sub-floor entries (when `min_confidence`
/// > 0.0), order by `access_count DESC` with `confidence_at` as tie-breaker,
/// > reserve at most one slot for the single highest-confidence curated prior
/// > (confidence >= gate) so it can appear without crowding out hot entries, then
/// > truncate to `limit`.
/// > A handoff whose stripped body is shorter than this is treated as "empty" (an
/// > auto-handoff that captured no real state): its body is not injected as the
/// > session-start handoff block.
const HANDOFF_MIN_BODY_CHARS: usize = 80;

fn rank_warmup_entries(
    mut entries: Vec<crate::store::memory::MemoryEntry>,
    limit: usize,
    min_confidence: f64,
    now: i64,
    scope: Option<&str>,
) -> Vec<crate::store::memory::MemoryEntry> {
    // Handoffs never appear here: the pool query admits only durable types and
    // priors, the newest handoff is injected in full as a body block by
    // hook_session_start_impl, and the caller strips all handoffs before
    // ranking. This operates purely on topic/problem/decision/prior entries,
    // so a truncated handoff title-line can never crowd the list.
    if min_confidence > 0.0 {
        entries.retain(|e| e.confidence_at(now) >= min_confidence);
    }

    // Same rule as the recall path (see `injectable`): an entry whose last
    // signal was a refutation is not warmed up. The pool query already drops
    // net-refuted entries in SQL; this catches the ones a high confirmation
    // count still carries, where the score would happily inject them.
    entries.retain(|e| !e.is_disputed());

    // Project affinity is a BIAS, never a filter: an out-of-scope entry is
    // demoted below every in-scope one but still emitted while budget remains,
    // so cross-cutting knowledge (tagged for no project at all) keeps reaching
    // every session. With no scope every entry scores 0 and the comparator
    // collapses to the pre-scoping one: access_count DESC, confidence tie-break.
    let affinity = |e: &crate::store::memory::MemoryEntry| {
        u8::from(scope.is_some_and(|token| entry_in_scope(e, token)))
    };
    entries.sort_by(|a, b| {
        affinity(b)
            .cmp(&affinity(a))
            .then_with(|| b.access_count.cmp(&a.access_count))
            .then_with(|| {
                b.confidence_at(now)
                    .partial_cmp(&a.confidence_at(now))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    if entries.len() <= limit {
        return entries;
    }

    // Reserve one tail slot for the single highest-confidence curated prior: if
    // it would be truncated away, swap it into the last kept slot so a curated
    // prior surfaces without displacing more than one hot entry.
    let best_prior = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| is_high_confidence_prior(e, now))
        .max_by(|(_, a), (_, b)| {
            a.confidence_at(now)
                .partial_cmp(&b.confidence_at(now))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(idx, _)| idx);
    if let Some(idx) = best_prior {
        if idx >= limit {
            entries.swap(limit - 1, idx);
        }
    }

    entries.truncate(limit);
    entries
}

/// RAII guard that clears an in-flight `AtomicBool` on drop — including on a
/// panic unwind. A reindex task takes its resource out of a mutex and only
/// restores it (and clears the flag) after the blocking work returns; if that
/// work panics, the naive code leaves the flag stuck `true` and the resource
/// `None` forever, wedging the handle until a daemon restart (ARCH-A1). This
/// generalizes the local `FlightGuard`.
pub(crate) struct ActiveFlagGuard(Arc<AtomicBool>);

impl ActiveFlagGuard {
    /// Mark the flag active, returning the guard. `None` if another holder is
    /// already active (the flag was already `true`).
    pub(crate) fn arm(flag: Arc<AtomicBool>) -> Option<Self> {
        if flag
            .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        Some(Self(flag))
    }

    /// Wrap a flag the caller already set to `true`, guaranteeing it is cleared
    /// on drop (including panic).
    pub(crate) fn from_armed(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }
}

impl Drop for ActiveFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

fn schedule_code_index_refresh(handle: &RepoHandle) -> bool {
    if !handle.config.code.enabled {
        return false;
    }
    let Some(active_guard) = ActiveFlagGuard::arm(Arc::clone(&handle.code_reindex_active)) else {
        return true;
    };

    let refresh_guard = match crate::code::indexing::refresh::try_start(&handle.root) {
        Ok(Some(guard)) => guard,
        Ok(None) => return true,
        Err(error) => {
            tracing::error!("SessionStart code refresh could not start: {error}");
            return false;
        }
    };
    let root = handle.root.clone();
    let code_index = Arc::clone(&handle.code_index);
    let ignore_patterns = handle.code_ignore_patterns.clone();
    let respect_gitignore = handle.config.code.indexing.respect_gitignore;

    tokio::spawn(async move {
        // Clears code_reindex_active on ANY exit, including a panic below.
        let _active_guard = active_guard;
        let _refresh_guard = refresh_guard;

        let mut idx_guard = code_index.lock().await;
        if idx_guard.is_none() {
            let index_path = root.join(".mdkb/code.sqlite");
            match IndexFacade::open_or_create(&index_path) {
                Ok(facade) => {
                    let pipeline_config = crate::code::indexing::pipeline::PipelineConfig {
                        ignore_patterns: ignore_patterns.clone(),
                        respect_gitignore,
                        ..Default::default()
                    };
                    *idx_guard = Some(facade.with_config(pipeline_config));
                }
                Err(e) => {
                    tracing::error!("SessionStart code refresh: failed to open code index: {e}");
                    return;
                }
            }
        }

        let Some(mut facade) = idx_guard.take() else {
            return;
        };
        drop(idx_guard);

        // Content-hash incremental refresh (full build only on empty index).
        // Catch a panic so the facade is always restored to the mutex — a lost
        // facade would leave code_index None (recoverable, but the flag+resource
        // guard keeps the handle usable regardless).
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| facade.update(&root)));
        crate::llm::release_cached_service();
        match outcome {
            Ok(Ok(stats)) => {
                tracing::info!(
                    "SessionStart code refresh: {} files, {} symbols",
                    stats.files_indexed,
                    stats.symbols_indexed
                );
            }
            Ok(Err(e)) => tracing::error!("SessionStart code refresh failed: {e}"),
            Err(_) => {
                tracing::error!("SessionStart code refresh panicked; restoring index handle");
            }
        }

        let mut idx_guard = code_index.lock().await;
        *idx_guard = Some(facade);
        // _active_guard drops here (or on the early returns / panic) → flag cleared.
    });

    true
}

/// Split the newest handoff's body out of the warmup entry set.
///
/// Returns the frontmatter-stripped body of the single most-recent handoff (the
/// session-start "where did I leave off" anchor, injected in full) and the
/// remaining non-handoff entries for the compact list. ALL handoffs are dropped
/// from the returned entries so a truncated handoff title-line never surfaces.
/// The body is `None` when there is no handoff, or the newest one is effectively
/// empty (an auto-handoff whose stripped body is shorter than
/// [`HANDOFF_MIN_BODY_CHARS`]).
///
/// With a `scope` token the candidate set narrows to handoffs tagged for that
/// project, and an empty candidate set injects NOTHING: a handoff is verbatim
/// session state, so another project's is actively misleading — worse than
/// starting with no anchor at all. Unscoped, the rule is unchanged: newest wins.
/// Extract `anchor`'s body and drop EVERY handoff from the compact list.
///
/// The anchor is passed in rather than chosen here, because it is now selected
/// by its own query (`memory::newest_handoff_for_scope`) instead of from the
/// `access_count`-ranked pool — a handoff's access_count is 0 or 1 by
/// construction, so it could never win that race (story 009-686d).
///
/// Handoffs are dropped from the list whether or not one was chosen: a 50-char
/// truncated handoff title-line is useless for context restoration and would
/// only crowd out an entry that is not.
fn strip_handoffs(
    entries: Vec<crate::store::memory::MemoryEntry>,
    anchor: Option<&crate::store::memory::MemoryEntry>,
) -> (Option<String>, Vec<crate::store::memory::MemoryEntry>) {
    use crate::store::memory::{EntryType, strip_frontmatter};
    let body = anchor.and_then(|e| {
        let stripped = strip_frontmatter(&e.content).trim().to_string();
        (stripped.chars().count() >= HANDOFF_MIN_BODY_CHARS).then_some(stripped)
    });
    let rest = entries
        .into_iter()
        .filter(|e| e.entry_type != EntryType::Handoff)
        .collect();
    (body, rest)
}

/// Test seam for the stripping stage, so the handoff-injection scenarios can be
/// asserted against the same function production calls.
#[doc(hidden)]
pub fn strip_handoffs_for_test(
    entries: Vec<crate::store::memory::MemoryEntry>,
    anchor: Option<&crate::store::memory::MemoryEntry>,
) -> (Option<String>, Vec<crate::store::memory::MemoryEntry>) {
    strip_handoffs(entries, anchor)
}

/// Test seam for the ranking stage, so a test can assert that widening the
/// candidate pool does not widen the emitted list.
#[doc(hidden)]
pub fn rank_warmup_entries_for_test(
    entries: Vec<crate::store::memory::MemoryEntry>,
    limit: usize,
    min_confidence: f64,
    now: i64,
    scope: Option<&str>,
) -> Vec<crate::store::memory::MemoryEntry> {
    rank_warmup_entries(entries, limit, min_confidence, now, scope)
}

/// Select warmup lines that fit within `budget` tokens (real tiktoken count,
/// not a chars/4 estimate). The first line always emits — a single over-budget
/// line still beats an empty warmup list; thereafter stop before the first line
/// that would exceed the budget (never truncate mid-line).
fn fit_warmup_lines(lines: &[String], budget: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for line in lines {
        let cost = crate::metrics::tokens::count_tokens(line);
        if !out.is_empty() && used + cost > budget {
            break;
        }
        out.push(line.clone());
        used += cost;
    }
    out
}

/// The wall-clock split of one hook run, phase by phase, in the order they ran.
///
/// Sequential by construction: [`mark`](PhaseTimings::mark) closes the segment
/// that opened when the previous one did. That is the real shape of
/// SessionStart — nothing in it runs concurrently — and it is the reason the
/// phases add up to the total the dispatcher measures. Independent stopwatches
/// would not add up, and a split that does not account for the whole is exactly
/// how an unattributed 476 ms average survives.
///
/// SessionStart records completed segments. Recall also names each segment
/// before starting it, preserving interrupted work in the deadline snapshot.
#[derive(Debug)]
pub struct PhaseTimings {
    started: std::time::Instant,
    last: std::time::Instant,
    phases: Vec<(&'static str, u64)>,
    active: &'static str,
}

impl PhaseTimings {
    fn new() -> Self {
        let now = std::time::Instant::now();
        Self {
            started: now,
            last: now,
            phases: Vec::new(),
            active: "prepare",
        }
    }

    /// Close the running segment and name it.
    fn mark(&mut self, phase: &'static str) {
        let now = std::time::Instant::now();
        self.phases
            .push((phase, now.duration_since(self.last).as_millis() as u64));
        self.last = now;
        self.active = "between_phases";
        timing::begin(Phase::Remainder);
    }

    /// Name work before it starts, so cancellation retains its open interval.
    fn begin(&mut self, phase: &'static str) {
        self.mark(self.active);
        self.active = phase;
        timing::begin(match phase {
            "context" => Phase::Context,
            "lock_wait" => Phase::LockWait,
            "embed" => Phase::PromptEmbedAwait,
            "search" => Phase::PromptSearchAwait,
            "prior" => Phase::PromptPriorAwait,
            _ => Phase::Remainder,
        });
    }

    /// Snapshot at the dispatcher boundary, never at delayed log-write time.
    fn accounted_json(&self, elapsed_ms: u64, deadline: bool) -> Value {
        let mut fields = serde_json::Map::new();
        for &(name, duration) in &self.phases {
            let previous = fields.get(name).and_then(Value::as_u64).unwrap_or(0);
            fields.insert(name.to_string(), json!(previous + duration));
        }
        let last_ms = self.last.duration_since(self.started).as_millis() as u64;
        let open_ms = elapsed_ms.saturating_sub(last_ms);
        let previous = fields.get(self.active).and_then(Value::as_u64).unwrap_or(0);
        fields.insert(self.active.to_string(), json!(previous + open_ms));
        let accounted: u64 = fields.values().filter_map(Value::as_u64).sum();
        fields.insert(
            "unaccounted_ms".to_string(),
            json!(elapsed_ms.saturating_sub(accounted)),
        );
        if deadline {
            fields.insert("deadline_phase".to_string(), json!(self.active));
        }
        Value::Object(fields)
    }

    /// The split as a JSON object, or `None` when nothing was marked — a hook
    /// with no phases must not write an empty object into every row.
    fn as_json(&self) -> Option<Value> {
        if self.phases.is_empty() {
            return None;
        }
        Some(Value::Object(
            self.phases
                .iter()
                .map(|(name, ms)| ((*name).to_string(), json!(ms)))
                .collect(),
        ))
    }
}

/// What one SessionStart run did, as recorded in `hook-events.jsonl`.
///
/// Every early return used to answer `json!({})`, which the dispatcher turned
/// into one undifferentiated `skipped`: a store that refused to open — the
/// v27/v28 binary mismatch, 21 dead hook runs in one morning — was recorded
/// exactly like hooks being switched off on purpose. The payload is unchanged,
/// because stdout silence is the contract for every one of these; the row is
/// what now says which silence it was.
///
/// Same shape as [`MiningOutcome`], for the same reason: the outcome is written
/// once, at the boundary, so "one row per run, and it says what happened" is a
/// property of the shape rather than a rule each `return` has to remember.
#[derive(Debug)]
pub enum SessionStartOutcome {
    /// Context to inject.
    Fired(Value),
    /// `hooks.session_start_enabled = false` — off on purpose, nothing wrong.
    Disabled,
    /// No store under the root the hook ran against. Also nothing wrong, and
    /// distinct from `Disabled`: one is a decision, the other is a repo that
    /// was never initialized.
    NoStore,
    /// The store could not be reached, or a read against it failed. Nobody
    /// asked for this silence — it is a fault, and never a skip.
    Failed(String),
}

impl SessionStartOutcome {
    /// The `outcome` field of the row.
    fn label(&self) -> &'static str {
        match self {
            Self::Fired(_) => "fired",
            Self::Disabled => "disabled",
            Self::NoStore => "no_store",
            Self::Failed(_) => "failed",
        }
    }

    /// The `reason` field, which only a fault carries: it names which read
    /// failed and what SQLite or the store said about it.
    fn reason(&self) -> Option<&str> {
        match self {
            Self::Failed(reason) => Some(reason),
            Self::Fired(_) | Self::Disabled | Self::NoStore => None,
        }
    }

    /// The hook payload: the context when there is one, `{}` otherwise.
    fn into_value(self) -> Value {
        match self {
            Self::Fired(value) => value,
            Self::Disabled | Self::NoStore | Self::Failed(_) => json!({}),
        }
    }
}

/// `session_cwd` is the validated session working directory (see
/// [`hook_session_cwd`]) — the only signal that says which project inside a
/// multi-project store this session belongs to. `None` means unscoped: every
/// selection below then behaves exactly as it did before scoping existed.
pub async fn hook_session_start_impl(
    handle: &Arc<RepoHandle>,
    session_cwd: Option<&std::path::Path>,
) -> Value {
    hook_session_start_timed(handle, session_cwd, None)
        .await
        .0
        .into_value()
}

/// [`hook_session_start_impl`] and the per-phase split of the time it took.
///
/// Split off rather than folded into the one function because only the
/// dispatcher, which writes the telemetry row, has any use for the timings.
pub async fn hook_session_start_timed(
    handle: &Arc<RepoHandle>,
    session_cwd: Option<&std::path::Path>,
    dctx: Option<&DispatchContext>,
) -> (SessionStartOutcome, PhaseTimings) {
    let mut phases = PhaseTimings::new();
    let out = hook_session_start_inner(handle, session_cwd, &mut phases, dctx).await;
    (out, phases)
}

async fn hook_session_start_inner(
    handle: &Arc<RepoHandle>,
    session_cwd: Option<&std::path::Path>,
    phases: &mut PhaseTimings,
    dctx: Option<&DispatchContext>,
) -> SessionStartOutcome {
    let cfg = &handle.config.hooks;
    if !cfg.session_start_enabled {
        return SessionStartOutcome::Disabled;
    }
    if !handle.root.join(".mdkb").is_dir() {
        return SessionStartOutcome::NoStore;
    }
    // warn!, not debug!: this is the branch a broken store lands on — a schema
    // the binary cannot serve, a held lock, a corrupt index — and an operator
    // reading default-level logs must see it without turning anything on.
    let mut store = match hook_store(handle).await {
        Ok(store) => store,
        Err(error) => {
            tracing::warn!(
                root = %handle.root.display(),
                "hook.session_start: the store would not open, so this session starts with no context: {}",
                error.message
            );
            return SessionStartOutcome::Failed(format!("store unavailable: {}", error.message));
        }
    };
    // First open of the store in this process: it can carry a schema migration
    // and the sqlite-vec load, neither of which the warmup query should be
    // blamed for.
    phases.mark("context");
    let limit = cfg.warmup_limit.max(1);
    let bypassed = store.is_bypass();
    let startup_data = crate::core::run_guarded_read(store.slot(), "hook session warmup", |ctx| {
        let (due_lines, entries) = get_warmup_entries(&ctx.conn, limit)?;
        let collection_names: Vec<String> = collections::list_collections(&ctx.conn)?
            .into_iter()
            .map(|c| c.name)
            .collect();
        // The cheap doctor checks, read against the store this session
        // opened — in a namespace, not `.mdkb/` — so a quarantine or a
        // drift is reported for the store the model will actually use.
        let mut facts = crate::cli::doctor::collect(&handle.root, Some(ctx), false);
        if bypassed {
            // The check counts live projection files against the rows of this
            // snapshot, so a write in flight reads as drift.
            facts.projection = None;
        }
        let doctor = crate::cli::doctor::session_block(&crate::domain::doctor::findings(&facts));
        Ok((due_lines, entries, collection_names, doctor))
    });
    let (due_lines, entries, collection_names, doctor_block) = match startup_data {
        Some(Ok(data)) => data,
        Some(Err(error)) => {
            tracing::warn!("hook.session_start warmup failed: {error}");
            return SessionStartOutcome::Failed(format!("warmup read failed: {error}"));
        }
        None => {
            tracing::warn!("hook.session_start: the context was released before the warmup ran");
            return SessionStartOutcome::Failed("context closed before warmup".to_string());
        }
    };
    drop(store);
    // Ranked warmup pool, collection list and the cheap doctor checks under
    // one lock.
    phases.mark("warmup");

    let scope = project_scope_token(&handle.root, session_cwd, &collection_names);

    // mdkb owns handoff injection: pull the newest handoff's full body out for a
    // dedicated block and drop ALL handoffs from the ranked compact list — a
    // 50-char truncated handoff title-line is useless for context restoration.
    // Scoped, the newest handoff FOR THIS PROJECT is the anchor; with none, no
    // handoff block at all rather than another project's session state.
    // The anchor comes from its own query, not from the access_count-ranked pool
    // above: a handoff is written once and read once, so its access_count is 0
    // or 1 and it structurally loses that ordering to every warm topic. Selecting
    // it here is what stops a scoped session from correctly refusing a foreign
    // handoff and then silently getting none (story 009-686d).
    let anchor = {
        let mut store = match hook_store(handle).await {
            Ok(store) => store,
            Err(error) => {
                tracing::warn!(
                    "hook.session_start handoff lookup failed: {}",
                    error.message
                );
                return SessionStartOutcome::Failed(format!(
                    "handoff lookup failed: {}",
                    error.message
                ));
            }
        };
        match crate::core::run_guarded_read(store.slot(), "hook handoff lookup", |ctx| {
            crate::store::memory::newest_handoff_for_scope(&ctx.conn, scope.as_deref())
        }) {
            Some(Ok(anchor)) => anchor,
            Some(Err(error)) => {
                tracing::warn!("hook.session_start handoff lookup failed: {error}");
                return SessionStartOutcome::Failed(format!("handoff lookup failed: {error}"));
            }
            None => {
                tracing::warn!(
                    "hook.session_start: the context was released before the handoff lookup ran"
                );
                return SessionStartOutcome::Failed(
                    "context closed before handoff lookup".to_string(),
                );
            }
        }
    };
    phases.mark("handoff");
    let (handoff_body, entries) = strip_handoffs(entries, anchor.as_ref());

    // Rank: confidence floor (off at 0.0), project affinity first when a scope
    // resolved, then access_count DESC with confidence tie-break, one reserved
    // slot for the top curated prior.
    let now = chrono::Utc::now().timestamp();
    let ranked = rank_warmup_entries(
        entries,
        limit,
        cfg.warmup_min_confidence,
        now,
        scope.as_deref(),
    );

    // Due reminders lead (preserved verbatim); ranked entries follow.
    let mut lines = due_lines;

    // STALE-DEP marker (read-only): flag ranked entries whose derived_from/supports
    // dependency is superseded or net-refuted in the primary store. Never mutates
    // stored confidence.
    let mut stale_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    match hook_store(handle).await {
        Err(error) => {
            // Not fatal — the warmup lines are already in hand, so the hook still
            // fires, just without the markers. Said out loud all the same: a
            // discarded error is how the silence this story fixes got started.
            tracing::warn!(
                "hook.session_start: no context for the stale-dependency markers: {}",
                error.message
            );
        }
        Ok(mut store) => {
            let ids: Vec<&str> = ranked.iter().map(|e| e.id.as_str()).collect();
            match crate::core::run_guarded_read(store.slot(), "hook stale dependencies", |ctx| {
                memory_graph::stale_dependency_ids(&ctx.conn, &ids)
            }) {
                Some(Ok(ids)) => stale_ids = ids,
                Some(Err(error)) => tracing::warn!("hook stale dependency lookup failed: {error}"),
                None => {}
            }
        }
    }
    // Ranking plus the one graph query that marks a stale dependency.
    phases.mark("stale_deps");

    // One stored-aggregate read, no corpus scan: this hook has a 200 ms
    // budget. `relation_candidates` is written by `mdkb update`, and an empty
    // table simply produces nothing — which is the right answer until a
    // detection has actually run.
    //
    // Read HERE, not where the line is rendered. Rendering happens after
    // `spawn_embedding_backfill`, and that task takes this same mutex inside
    // `spawn_blocking` and holds it across the ONNX model load plus every
    // pending embed. Taking the lock after the spawn meant the hook could wait
    // out a model load against a 200 ms budget, with the time charged to
    // `code_check` because that was the next mark.
    let relation_notice = {
        let undetected = match hook_store(handle).await {
            Ok(mut store) => {
                crate::core::run_guarded_read(store.slot(), "hook relation candidates", |ctx| {
                    crate::store::graph::undetected_relation_keys(&ctx.conn)
                })
            }
            Err(error) => {
                tracing::warn!(
                    "hook.session_start relation candidates lookup failed: {}",
                    error.message
                );
                None
            }
        };
        match undetected {
            Some(Ok(rows)) => {
                crate::cli::hook_logic::relation_notice(handle.config.graph.relations, &rows)
            }
            Some(Err(error)) => {
                tracing::warn!("hook.session_start relation candidates lookup failed: {error}");
                None
            }
            None => None,
        }
    };
    phases.mark("relations");
    lines.extend(ranked.iter().map(|e| {
        let prefix = if stale_ids.contains(&e.id) {
            "[STALE-DEP] "
        } else {
            ""
        };
        format!("{}{}", prefix, crate::store::memory::format_warmup_line(e))
    }));

    // Drain any prior-session pending memory embeddings in the background. Placed
    // here — after the function's last await — so it fires independently of
    // whether warmup produced any output (a repo
    // with pending embeddings but an empty/filtered warmup still gets drained).
    // Single-flight + best-effort; the ctx lock is already released. Tracked
    // through `dctx` where there is one: the in-process route exits with the
    // hook, and an untracked task dies before it drains.
    if let Some(task) =
        schedule_embedding_backfill_mode(handle, dctx.is_some_and(|d| d.background.is_none()))
    {
        if let Some(dctx) = dctx {
            dctx.adopt(task);
        }
    }

    let bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(String::from))
        .unwrap_or_else(|| "mdkb".to_string());

    // The newest handoff body is injected in full — it IS the session-restoration
    // anchor — exempt from the compact-list token budget.
    let mut body = String::new();
    if let Some(block) = &doctor_block {
        body.push_str(block);
        body.push('\n');
    }
    if let Some(hb) = &handoff_body {
        body.push_str("## Last session handoff\n\n");
        body.push_str(hb);
        body.push_str("\n\n");
    }

    // Emit compact lines until the token budget (≈4 chars/token) would be
    // exceeded. Never truncate a line mid-way — stop before it — so every emitted
    // line keeps its id+type+title+tags. The first line always emits (a single
    // over-budget line still beats an empty list).
    if !lines.is_empty() {
        body.push_str("## mdkb memory warmup\n\n");
        for line in fit_warmup_lines(&lines, cfg.warmup_token_budget) {
            body.push_str("- ");
            body.push_str(&line);
            body.push('\n');
        }
    }
    body.push_str(
        "\n**mdkb:** `* query` = recall | `mdkb cheatsheet` = search/code/graph/audit/memory (partial; `mdkb --help` lists the rest)\n",
    );

    if let Some(line) = &relation_notice {
        body.push('\n');
        body.push_str(line);
        body.push('\n');
    }

    // Every session scans content hashes: a recent scan does not prove that
    // files have not changed, and an absent index needs its first build.
    // The in-process fallback exits with the hook, and the host bounds the hook
    // by a timeout: waiting for the refresh there could get the hook killed.
    if handle.config.code.enabled {
        if dctx.is_some_and(|d| d.background.is_some()) {
            body.push_str(&format!(
                "\n**Code index: not refreshed (no daemon).** Run `{bin} code index` to refresh.\n"
            ));
        } else if schedule_code_index_refresh(handle) {
            body.push_str(
                "\n**Code index: refreshing in background.** Retry code lookups shortly.\n",
            );
        } else {
            body.push_str(&format!(
                "\n**Code index: background refresh could not start.** Run `{bin} code index` to refresh.\n"
            ));
        }
    }

    phases.mark("code_check");

    SessionStartOutcome::Fired(json!({
        "hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": body,
        }
    }))
}

/// Post-recall 1-hop expansion: for the top recalled seeds, surface active memory
/// neighbors reachable by an outgoing edge, formatted `- [id] title (via relation)`.
/// Capped at `EXPAND_RECALL_SEEDS` seeds and `EXPAND_RECALL_NEIGHBORS` neighbors
/// total; already-recalled ids are skipped and superseded/expired/dangling targets
/// are excluded via `resolve_active`, which does not count as a read — bounded
/// work on the recall hot path.
/// `seeds` and `max_neighbors` are the configurable caps (`GraphConfig`); edges
/// arrive `created_at DESC` from [`memory_graph::outgoing`]. When the prompt has
/// an embedding, eligible candidates are sorted by cosine before the cap;
/// otherwise the stable sort preserves that recency order.
fn expand_recall_neighbors(
    conn: &rusqlite::Connection,
    results: &[memory::MemoryEntry],
    seeds: usize,
    max_neighbors: usize,
    query_embedding: Option<&crate::llm::embeddings::Vector>,
) -> crate::Result<Vec<String>> {
    documents::with_savepoint(conn, "memory_graph_identity", || {
        let query_embedding = query_embedding.filter(|v| {
            crate::store::vectors::require_model(conn, v.model.identity(), false).is_ok()
        });
        let seen: std::collections::HashSet<&str> = results.iter().map(|e| e.id.as_str()).collect();
        let mut emitted: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut candidates: Vec<(String, Option<f32>)> = Vec::new();
        for seed in results.iter().take(seeds) {
            let edges = memory_graph::outgoing(conn, &seed.id, None)?;
            for edge in edges {
                if edge.target_kind != TargetKind::Memory.as_str() {
                    continue;
                }
                if seen.contains(edge.target_ref.as_str())
                    || !emitted.insert(edge.target_ref.clone())
                {
                    continue;
                }
                if let Some(n) = memory_graph::resolve_active(conn, &edge.target_ref)? {
                    let score = query_embedding.and_then(|query| {
                        conn.query_row(
                            "SELECT me.embedding FROM memory_embeddings me
                         JOIN memory_entries m ON m.rowid=me.memory_rowid WHERE m.id=?1",
                            [&n.id],
                            |row| row.get::<_, Vec<u8>>(0),
                        )
                        .ok()
                        .and_then(|blob| graph_neighbor_cosine(&blob, query))
                    });
                    candidates.push((
                        format!("- [{}] {} (via {})", n.id, n.title, edge.relation),
                        score,
                    ));
                }
            }
        }
        rank_graph_candidates(&mut candidates);
        Ok(candidates
            .into_iter()
            .take(max_neighbors)
            .map(|(line, _)| line)
            .collect())
    })
}

/// Invalid or mismatched stored vectors have no relevance score. Ranking them
/// by insertion order is safer than treating malformed bytes as high cosine.
fn graph_neighbor_cosine(blob: &[u8], query: &[f32]) -> Option<f32> {
    if blob.len() != query.len() * 4 || query.is_empty() {
        return None;
    }
    let vector: Vec<f32> = blob
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect();
    if vector.iter().all(|value| *value == 0.0) || query.iter().all(|value| *value == 0.0) {
        return None;
    }
    let score = crate::llm::embeddings::cosine_similarity(&vector, query);
    score.is_finite().then_some(score)
}

fn rank_graph_candidates<T>(candidates: &mut [(T, Option<f32>)]) {
    // Stable sort: ties and missing vectors keep the graph's original
    // created_at-desc, target-ref order. None sorts after measured scores.
    candidates.sort_by(|a, b| {
        b.1.unwrap_or(f32::NEG_INFINITY)
            .total_cmp(&a.1.unwrap_or(f32::NEG_INFINITY))
    });
}

/// What a prompt gets from recall.
///
/// Recall is the same work in all three live arms — the same query, the same
/// two legs, the same store. Only the floor it runs at and what happens to the
/// result differ, which is the point: the sigil selects a threshold, it does not
/// switch a feature on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecallMode {
    /// The prompt carried the sigil. Somebody asked, so the lower floor
    /// (`search.memory.min_recall_cosine`) applies.
    Sigil,
    /// No sigil and none required. The stricter floor
    /// (`hooks.recall_auto_min_cosine`) applies: this turn was not asked to be
    /// enriched, so a wrong entry is charged on every turn after it while a
    /// missing one costs one search.
    Automatic,
    /// No sigil, the sigil is required, and `hooks.user_prompt_submit_shadow`
    /// is on: run exactly what [`RecallMode::Automatic`] would run, record what
    /// it found, inject nothing.
    Shadow,
    /// No sigil, the sigil is required, shadow off. Nothing runs.
    Off,
}

impl RecallMode {
    /// Automatic recall cannot buy semantic relevance with incidental words.
    /// Sigil recall and candidates without vector evidence keep lexical admission;
    fn admit_memories(
        self,
        mut entries: Vec<memory::ScoredMemoryEntry>,
        has_embedding: bool,
        floor: f32,
    ) -> Vec<memory::ScoredMemoryEntry> {
        if matches!(self, Self::Automatic | Self::Shadow)
            && has_embedding
            && entries.iter().any(|entry| entry.distance.is_some())
            && floor > 0.0
        {
            let bound = crate::store::hybrid::distance_bound(floor);
            // Hybrid recall resolves stored vectors outside the KNN pool too;
            // None retains lexical admission for pending embeddings.
            entries.retain(|entry| entry.distance.is_none_or(|distance| distance <= bound));
        }
        entries
    }

    /// The name the recall ledger stores. `Off` never reaches it.
    fn as_str(self) -> &'static str {
        match self {
            RecallMode::Sigil => "sigil",
            RecallMode::Automatic => "automatic",
            RecallMode::Shadow => "shadow",
            RecallMode::Off => "off",
        }
    }

    /// The cosine floor this mode retrieves at, given the sigil floor
    /// (`search.memory.min_recall_cosine`) the store is configured with.
    fn floor(self, cfg: &crate::config::HooksConfig, sigil_floor: f32) -> f32 {
        match self {
            RecallMode::Sigil => sigil_floor,
            _ => cfg.recall_auto_min_cosine,
        }
    }
}

/// The cosine at which two recalled memory entries, or two recalled documents,
/// count as one item in two languages, so only the higher-ranked one is injected.
///
/// Granite, measured 2026-11-21 on the 120 memory entries of the bilingual
/// benchmark fixture: an English/Italian pair scores 0.84 to 0.95 (median
/// 0.947), two distinct entries at most 0.904, an old and a new version of one
/// decision. At 0.91, 52 of 60 pairs merge and no distinct entry does: losing
/// a superseding decision costs more than one duplicate. MiniLM scores a pair
/// at 0.26 to 0.47, below many distinct entries, so no threshold exists.
/// Documents, the 100 of the same fixture: pairs from 0.81 (median 0.943),
/// distinct documents at most 0.826; at 0.91, 39 of 50 pairs merge.
fn translation_variant_min_cosine(model: crate::llm::embeddings::Model) -> Option<f32> {
    match model {
        crate::llm::embeddings::Model::MiniLm => None,
        crate::llm::embeddings::Model::Granite107M => Some(0.91),
    }
}

/// Drop each item whose stored vector is within `min_cosine` of an item kept
/// before it. `items` is in injection order; an item without a vector stays.
fn drop_translation_variants<T, K: std::hash::Hash + Eq>(
    items: &mut Vec<T>,
    key: impl Fn(&T) -> &K,
    vectors: &std::collections::HashMap<K, Vec<f32>>,
    min_cosine: f32,
) {
    let mut kept: Vec<&[f32]> = Vec::new();
    items.retain(|item| {
        let Some(vector) = vectors.get(key(item)) else {
            return true;
        };
        let variant = kept
            .iter()
            .any(|k| crate::llm::embeddings::cosine_similarity(k, vector) >= min_cosine);
        if !variant {
            kept.push(vector);
        }
        !variant
    });
}

/// Pick the mode for `prompt` and return it with the sigil stripped.
///
/// The `*` (and the whitespace after it) never reaches FTS, the embedder or the
/// model in any arm. That is what makes the two floors comparable: a sigil
/// prompt and the same prompt without it retrieve against the same text and
/// differ only in what they are required to score.
fn recall_mode<'p>(cfg: &crate::config::HooksConfig, prompt: &'p str) -> (RecallMode, &'p str) {
    match prompt.trim_start().strip_prefix('*') {
        Some(rest) => (RecallMode::Sigil, rest.trim_start()),
        None if !cfg.user_prompt_submit_require_sigil => (RecallMode::Automatic, prompt),
        None if cfg.user_prompt_submit_shadow => (RecallMode::Shadow, prompt),
        None => (RecallMode::Off, prompt),
    }
}

/// One shadow-mode observation: what the automatic floor would have injected
/// into a prompt that was in fact left alone.
///
/// Entry ids rather than a count, because the release criterion is precision
/// and a count cannot be judged after the fact — somebody has to read which
/// entries would have landed. No prompt text, in line with every other row in
/// `hook-events.jsonl`.
#[derive(Debug)]
pub struct ShadowRecall {
    session: String,
    entries: Vec<String>,
    docs: usize,
    related: usize,
    top_cosine: Option<f64>,
    floor: f32,
}

impl ShadowRecall {
    fn as_json(&self) -> Value {
        json!({
            "session": self.session,
            "entries": self.entries,
            "docs": self.docs,
            "related": self.related,
            "top_cosine": self.top_cosine,
            "floor": self.floor,
        })
    }
}

pub async fn hook_user_prompt_submit_impl(handle: &RepoHandle, prompt: &str) -> Value {
    let mut shadow = None;
    let mut payload_parts = Vec::new();
    hook_user_prompt_submit_impl_with_dedup(
        handle,
        prompt,
        UNKNOWN_SESSION,
        None,
        &mut shadow,
        &mut payload_parts,
    )
    .await
}

async fn hook_user_prompt_submit_impl_with_dedup(
    handle: &RepoHandle,
    prompt: &str,
    session: &str,
    dedup: Option<(&DispatchContext, String)>,
    shadow: &mut Option<ShadowRecall>,
    payload_parts: &mut Vec<(&'static str, usize)>,
) -> Value {
    hook_user_prompt_submit_impl_timed(
        handle,
        prompt,
        session,
        dedup,
        shadow,
        payload_parts,
        &mut PhaseTimings::new(),
    )
    .await
}

/// The recall run, marking `phases` as it goes. The caller owns `phases`, so a
/// deadline that drops this future still leaves the phases it reached readable.
async fn hook_user_prompt_submit_impl_timed(
    handle: &RepoHandle,
    prompt: &str,
    session: &str,
    dedup: Option<(&DispatchContext, String)>,
    shadow: &mut Option<ShadowRecall>,
    payload_parts: &mut Vec<(&'static str, usize)>,
    phases: &mut PhaseTimings,
) -> Value {
    use crate::cli::hook_logic::prompt_wants_call_graph;

    timing::begin(Phase::Work);
    let cfg = &handle.config.hooks;
    if !cfg.user_prompt_submit_enabled {
        return json!({});
    }
    if prompt.trim().is_empty() {
        return json!({});
    }
    if prompt_is_wrapup(prompt) {
        if let Some((dctx, key)) = &dedup {
            dctx.reset_hook_session(key);
        }
        return json!({});
    }

    if prompt_is_system_notification(prompt) {
        return json!({});
    }

    let (mode, prompt) = recall_mode(cfg, prompt);
    if mode == RecallMode::Off {
        phases.begin("prior");
        return prompt_prior_response(
            prompt_prior_block(handle, prompt, session, dedup.as_ref()).await,
            payload_parts,
        );
    }
    // Two floors, one knob each way round: the sigil lowers the bar because
    // somebody asked, the automatic path raises it because nobody did.
    let mut search_cfg = handle.config.search.memory.clone();
    search_cfg.min_recall_cosine = mode.floor(cfg, search_cfg.min_recall_cosine);
    // Shadow mode observes; it must not leave a trace that changes what a later
    // real injection does. The dedup map is per-session state — marking an
    // entry seen here would silence it on the sigil prompt that follows — so
    // shadow recall runs with it detached. Literal prompt priors use the normal
    // session dedup map because they are real injections even in shadow mode.
    let recall_dedup = if mode == RecallMode::Shadow {
        None
    } else {
        dedup.as_ref()
    };

    let fingerprint = prompt_fingerprint(prompt);
    let prompt_repeat = recall_dedup
        .map(|(dctx, key)| dctx.hook_prompt_repeated(key, &fingerprint))
        .unwrap_or(false);
    let wants_cg = prompt_wants_call_graph(prompt);
    let fts_query = crate::store::search::build_recall_query(prompt);
    // DEFERRED (2026-06-30) — memory→memory 1-hop expansion. Memories aren't in
    // the graph (edges.source_doc_id FKs documents.id; memory ids are TEXT slugs
    // with no documents row), so a memory_edges table + post-recall expansion is
    // needed. Low yield at ~12 entries; revisit as the corpus grows.
    let path_tokens = if cfg.doc_graph_in_recall {
        crate::cli::hook_logic::path_like_tokens(prompt)
    } else {
        Vec::new()
    };

    if fts_query.is_none() && !wants_cg && path_tokens.is_empty() {
        record_recall(
            handle,
            session,
            mode,
            search_cfg.min_recall_cosine,
            Vec::new(),
        );
        phases.begin("prior");
        return prompt_prior_response(
            prompt_prior_block(handle, prompt, session, dedup.as_ref()).await,
            payload_parts,
        );
    }

    let mut results: Vec<memory::MemoryEntry> = Vec::new();
    let mut observed: Vec<memory::ScoredMemoryEntry> = Vec::new();
    let mut doc_hits: Vec<(String, Option<String>)> = Vec::new();
    let mut top_cosine: Option<f64> = None;
    let mut query_embedding: Option<crate::llm::embeddings::Vector> = None;
    if let Some(ref q) = fts_query {
        phases.begin("context");
        ensure_handle_context_unless_busy(handle);
        phases.mark("context");
        // Embed the raw prompt off the runtime BEFORE locking — this is the
        // per-turn UserPromptSubmit path, so holding the ctx mutex across
        // CPU-bound ONNX inference would stall a worker every turn. `q`
        // (build_recall_query) is a pre-built OR-expression fed to the FTS leg
        // via `_fts`; embedding the FTS operators would be noise.
        phases.begin("embed");
        query_embedding = embed_query_off_lock(prompt, handle.config.embedding.model).await;
        phases.mark("embed");
        let limit = cfg.recall_limit.max(1);
        let docs_limit = cfg.recall_docs_limit;
        let docs_min_cosine = cfg.recall_docs_min_cosine;
        // The search leg is synchronous SQLite and vector work; run inline it
        // would hold this task past the deadline, which only preempts at an
        // await. It runs on the blocking pool instead, owning the store guard,
        // so the deadline can drop the wait. A cut search still finishes there
        // and releases the store; it has no side effect the deadline must undo.
        let opener = SlotOpener::of(handle);
        let (q, prompt_owned, embedding) = (q.clone(), prompt.to_string(), query_embedding.clone());
        let root = handle.root.clone();
        let telemetry = handle.config.telemetry.clone();
        let search_cfg_owned = search_cfg.clone();
        let model = handle.config.embedding.model;
        phases.begin("lock_wait");
        let Ok(mut store) = hook_store(handle).await else {
            return json!({});
        };
        phases.mark("lock_wait");
        phases.begin("search");
        let leg = tokio::task::spawn_blocking(move || {
            let (prompt, query_embedding, search_cfg) = (prompt_owned, embedding, search_cfg_owned);
            let mut doc_hits: Vec<(String, Option<String>)> = Vec::new();
            let search_t0 = std::time::Instant::now();
            // One read snapshot for all three reads, so they share one embedding
            // identity probe instead of one per semantic read (story 065-9a07).
            // A corrupt index fails the turn and closes the context; any other
            // error drops only its optional leg.
            let legs = crate::core::run_guarded_snapshot_read(store.slot(), "hook recall", |ctx| {
                fn optional_leg<T>(
                    what: &str,
                    result: crate::error::Result<Vec<T>>,
                ) -> crate::error::Result<Vec<T>> {
                    match result {
                        Err(error) if !error.is_index_corrupt() => {
                            // Degrade silently (hooks must not block) but stay observable.
                            tracing::debug!("{what} failed: {error}");
                            Ok(Vec::new())
                        }
                        other => other,
                    }
                }
                let scored_results = memory::search_entries_hybrid_fts_labelled(
                    &ctx.conn,
                    &q,
                    // The raw prompt, not `q`: `q` is the OR-expanded FTS
                    // expression, and the lexical admission arm needs the words
                    // as written. It is also what `query_embedding` embedded.
                    &prompt,
                    query_embedding.as_ref(),
                    limit,
                    None,
                    &search_cfg,
                )?;
                let variant_vectors = if translation_variant_min_cosine(model).is_some() {
                    let ids: Vec<&str> = scored_results.iter().map(|e| e.id.as_str()).collect();
                    match crate::store::vectors::memory_embeddings_by_id(&ctx.conn, &ids, model) {
                        Err(error) if !error.is_index_corrupt() => {
                            tracing::debug!("recall variant vectors failed: {error}");
                            std::collections::HashMap::new()
                        }
                        other => other?,
                    }
                } else {
                    std::collections::HashMap::new()
                };

                // The ledger's view of the same prompt: a second query at the
                // candidate floor with a wider limit, rather than the injection query
                // run lower. One query cannot serve both — `limit` sizes the BM25 and
                // vector pools and the access-recency bonus ranks within the admitted
                // set, so admitting more would reorder, and change, what is injected.
                let candidate_cfg = candidate_search_cfg(&search_cfg);
                let observed = optional_leg(
                    "recall observation",
                    memory::search_entries_hybrid_fts_labelled(
                        &ctx.conn,
                        &q,
                        &prompt,
                        query_embedding.as_ref(),
                        limit * 3,
                        None,
                        &candidate_cfg,
                    ),
                )?;
                let memory_elapsed = search_t0.elapsed();

                // Documents leg — same hybrid engine as `search --scope docs`, reusing
                // the OR-expanded recall query and the embedding already computed above
                // (a second embed would double the per-turn CPU cost). RRF
                // normalization pins the top hit at 1.0 for every prompt, so rank alone
                // admits nothing worth trusting: each hit must clear
                // `recall_docs_min_cosine` or be quoted by the prompt
                // ([`admit_doc_hits`]). `recall_docs_limit` caps what is left
                // (0 = memory only). The pool is wider than the cap because sub-floor
                // hits are dropped after ranking, and must not crowd out a later one.
                let doc_candidates = if docs_limit > 0 {
                    optional_leg(
                        "recall doc search",
                        crate::core::search::hybrid_search_fts_scored_labelled(
                            ctx,
                            &q,
                            query_embedding.as_ref(),
                            docs_limit * DOC_RECALL_POOL_FACTOR,
                            None,
                            false,
                        )
                        .map(|hits| {
                            // Admission and ranking happen here, under the guard;
                            // the files are only resolved, and checked below once
                            // the guard is gone.
                            let mut admitted = admit_doc_hits(hits, &prompt, docs_min_cosine);
                            if let Some(min_cosine) = translation_variant_min_cosine(model) {
                                let ids: Vec<i64> = admitted.iter().map(|hit| hit.id).collect();
                                match crate::store::vectors::document_embeddings_by_id(
                                    &ctx.conn, &ids, model,
                                ) {
                                    Ok(vectors) => drop_translation_variants(
                                        &mut admitted,
                                        |hit| &hit.id,
                                        &vectors,
                                        min_cosine,
                                    ),
                                    Err(error) => {
                                        tracing::debug!("recall document variants failed: {error}")
                                    }
                                }
                            }
                            with_files(&ctx.conn, &root, admitted, |hit| {
                                (hit.collection.as_str(), hit.path.as_str())
                            })
                        }),
                    )?
                } else {
                    Vec::new()
                };
                Ok((
                    scored_results,
                    variant_vectors,
                    observed,
                    memory_elapsed,
                    doc_candidates,
                ))
            });
            let (scored_results, variant_vectors, observed, memory_elapsed, doc_candidates) =
                match legs {
                    Some(Ok(legs)) => legs,
                    Some(Err(error)) => {
                        tracing::warn!("hook recall failed: {error}");
                        return None;
                    }
                    None => return None,
                };

            // Written after the read snapshot ends: a write inside it could fail
            // with SQLITE_BUSY_SNAPSHOT.
            // Opt-in, privacy-minimized telemetry: record the recall's shape (HMAC +
            // latency + count) but NEVER the prompt text. Off by default.
            if telemetry.query_events {
                let telemetry_now = chrono::Utc::now().timestamp();
                let mut eligible_scores = scored_results
                    .iter()
                    .filter(|entry| {
                        // Admission already happened in the store, so the only
                        // filter left is the prior-confidence gate applied below.
                        entry.entry_type != crate::store::memory::EntryType::Prior
                            || entry.confidence_at(telemetry_now) >= PRIOR_CONFIDENCE_GATE
                    })
                    .map(|entry| entry.score);
                let top_score = eligible_scores.next();
                let result_count = i64::try_from(1 + eligible_scores.count()).unwrap_or(i64::MAX);
                let result_count = if top_score.is_some() { result_count } else { 0 };
                let query_hash = match crate::metrics::privacy::hash_query(&root, &prompt) {
                    Ok(hash) => hash,
                    Err(error) => {
                        tracing::warn!("query telemetry key unavailable: {error}");
                        String::new()
                    }
                };
                let ev = stats::QueryEvent {
                    query_hash,
                    query_text: String::new(),
                    search_type: "recall".to_string(),
                    result_count,
                    latency_ms: memory_elapsed.as_millis() as i64,
                    top_score,
                    session_id: None,
                };
                if !ev.query_hash.is_empty() {
                    let retention_days = telemetry.retention_days;
                    store.write_or_defer(opener, "query event telemetry", move |ctx| {
                        stats::record_query_event(&ctx.conn, &ev, retention_days).map(|_| ())
                    });
                }
            }
            drop(store);
            doc_hits.extend(
                take_present(doc_candidates, docs_limit)
                    .into_iter()
                    .map(|hit| (hit.path, hit.title.filter(|t| !t.is_empty()))),
            );
            Some((scored_results, variant_vectors, observed, doc_hits))
        });
        let joined = leg.await;
        if let Err(error) = &joined {
            tracing::warn!("recall search task failed: {error}");
        }
        let Ok(Some((mut scored_results, variant_vectors, observed_hits, doc_hits_found))) = joined
        else {
            return json!({});
        };
        observed = observed_hits;
        doc_hits = doc_hits_found;
        phases.mark("search");

        // A handoff is session state for the next session start, not
        // knowledge, and it matches any prompt about the same work. Only an
        // explicit `*` recall reaches it. Dropped from the observation too, or
        // the holdout below could still inject one.
        if mode != RecallMode::Sigil {
            let not_handoff = |e: &memory::ScoredMemoryEntry| {
                e.entry.entry_type != crate::store::memory::EntryType::Handoff
            };
            scored_results.retain(not_handoff);
            observed.retain(not_handoff);
        }

        // prior-specific gate: only high-confidence priors surface
        let now = chrono::Utc::now().timestamp();
        let prior_gate = |e: &memory::ScoredMemoryEntry| {
            e.entry_type != crate::store::memory::EntryType::Prior
                || e.confidence_at(now) >= PRIOR_CONFIDENCE_GATE
        };
        scored_results.retain(prior_gate);
        // The best absolute score in the result, read before `injectable` drops
        // it. `score` cannot stand in: it is max-normalized, so the top hit is
        // 1.0 for every prompt including the ones nothing in the store answers.
        scored_results = mode.admit_memories(
            scored_results,
            query_embedding.is_some(),
            search_cfg.min_recall_cosine,
        );
        top_cosine = scored_results
            .iter()
            .filter_map(|e| e.distance)
            .map(crate::store::hybrid::cosine_from_distance)
            .max_by(f64::total_cmp);
        results = injectable(scored_results);

        // Global rank: float high-confidence priors to the top WITHOUT
        // scrambling the rest (stable sort on a boolean key preserves the
        // existing relevance order within each group). THEN truncate to limit.
        results.sort_by_key(|e| !is_high_confidence_prior(e, now));
        // Before the truncation, so a dropped variant frees its slot.
        if let Some(min_cosine) = translation_variant_min_cosine(model) {
            drop_translation_variants(&mut results, |e| &e.id, &variant_vectors, min_cosine);
        }
        results.truncate(limit);
        if let Some((dctx, key)) = recall_dedup {
            dctx.retain_new_hook_memories(key, &mut results);
        }
    }
    let mut candidates = ledger_candidates(
        &observed,
        &results,
        &recall_identifier_tokens(prompt),
        chrono::Utc::now().timestamp(),
    );
    if mode == RecallMode::Automatic && cfg.recall_holdout_rate > 0.0 {
        use std::hash::{Hash, Hasher};
        let eligible: Vec<usize> = (0..candidates.len())
            .filter(|&i| !candidates[i].injected)
            .collect();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (session, prompt).hash(&mut hasher);
        if let Some(pick) = holdout_pick(cfg.recall_holdout_rate, hasher.finish(), eligible.len()) {
            let held = &mut candidates[eligible[pick]];
            held.injected = true;
            held.holdout = true;
            if let Some(entry) = observed.iter().find(|e| e.id == held.entry_id) {
                results.push(entry.entry.clone());
            }
        }
    }
    // Post-recall enrichment in a single re-lock (both read-only, capped):
    //  · 1-hop memory-edge expansion — surface active neighbors of the top seeds.
    //  · stale-dependency flags — mark entries whose basis is superseded/refuted.
    phases.begin("enrich");
    let mut expanded: Vec<String> = Vec::new();
    let mut stale_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    if !results.is_empty()
        && let Ok(mut store) = hook_store(handle).await
    {
        let enrichment =
            crate::core::run_guarded_read(store.slot(), "hook recall enrichment", |ctx| {
                let expanded = expand_recall_neighbors(
                    &ctx.conn,
                    &results,
                    handle.config.graph.expand_seeds,
                    handle.config.graph.expand_neighbors,
                    query_embedding.as_ref(),
                )?;
                let ids: Vec<&str> = results.iter().map(|e| e.id.as_str()).collect();
                let stale_ids = memory_graph::stale_dependency_ids(&ctx.conn, &ids)?;
                Ok((expanded, stale_ids))
            });
        match enrichment {
            Some(Ok((found_expanded, found_stale_ids))) => {
                expanded = found_expanded;
                stale_ids = found_stale_ids;
            }
            Some(Err(error)) => tracing::debug!("hook recall enrichment failed: {error}"),
            None => {}
        }
    }

    // D — doc-graph neighbors: when the prompt names a document, surface its
    // 1-hop frontmatter neighbors. Independent of memory recall, deduped against
    // the (now finalized) memory ids about to be injected.
    let mut neighbors: Vec<(String, String)> = Vec::new();
    if !path_tokens.is_empty() {
        if let Ok(mut store) = hook_store(handle).await {
            let seen: std::collections::HashSet<String> =
                results.iter().map(|e| e.id.clone()).collect();
            let (tokens, embedding) = (path_tokens.clone(), query_embedding.clone());
            let (root, cap) = (handle.root.clone(), handle.config.graph.doc_neighbor_cap);
            // On the blocking pool, like the docs leg: the file checks run once
            // the store guard is dropped, and a stat that hangs must not hold a
            // runtime worker past the hook deadline.
            let found = tokio::task::spawn_blocking(move || {
                let candidates = crate::core::run_guarded_read(
                    store.slot(),
                    "hook document graph neighbors",
                    |ctx| {
                        let found =
                            doc_graph_neighbors(&ctx.conn, &tokens, &seen, embedding.as_ref())?;
                        Ok(with_files(
                            &ctx.conn,
                            &root,
                            found,
                            |(path, _, collection)| (collection.as_str(), path.as_str()),
                        ))
                    },
                );
                drop(store);
                match candidates {
                    Some(Ok(found)) => take_present(found, cap),
                    Some(Err(error)) => {
                        tracing::debug!("hook document neighbors failed: {error}");
                        Vec::new()
                    }
                    None => Vec::new(),
                }
            })
            .await;
            neighbors = found
                .map_err(|error| tracing::warn!("recall neighbor task failed: {error}"))
                .unwrap_or_default()
                .into_iter()
                .map(|(path, relation, _)| (path, relation))
                .collect();
        }
    }

    phases.mark("enrich");

    // A doc reachable both ways is emitted once, as a graph neighbor: that block
    // carries the relation label, which the search hit cannot reconstruct.
    let neighbor_paths: std::collections::HashSet<&str> =
        neighbors.iter().map(|(p, _)| p.as_str()).collect();
    let mut doc_lines: Vec<String> = doc_hits
        .iter()
        .filter(|(path, _)| !neighbor_paths.contains(path.as_str()))
        .map(|(path, title)| match title {
            Some(t) => format!("- {path} — {t}"),
            None => format!("- {path}"),
        })
        .collect();
    let mut related: Vec<String> = neighbors
        .iter()
        .map(|(path, relation)| format!("- {path} ({relation})"))
        .collect();
    if let Some((dctx, key)) = recall_dedup {
        dctx.retain_new_hook_related_lines(key, &mut doc_lines);
        dctx.retain_new_hook_related_lines(key, &mut related);
    }
    // Shadow mode records the full recall retrieval but does not emit it.
    // Literal prompt priors are independent of that retrieval and can still
    // inject, with their own telemetry and session deduplication.
    if mode == RecallMode::Shadow {
        record_recall(
            handle,
            session,
            mode,
            search_cfg.min_recall_cosine,
            candidates,
        );
        *shadow = Some(ShadowRecall {
            session: session.to_string(),
            entries: results.iter().map(|e| e.id.clone()).collect(),
            docs: doc_lines.len(),
            related: related.len(),
            top_cosine,
            floor: search_cfg.min_recall_cosine,
        });
        phases.begin("prior");
        return prompt_prior_response(
            prompt_prior_block(handle, prompt, session, dedup.as_ref()).await,
            payload_parts,
        );
    }

    // Trigger-matched behavioral priors whose prompt pattern fires here.
    phases.begin("prior");
    let prior_block = prompt_prior_block(handle, prompt, session, dedup.as_ref()).await;
    phases.mark("prior");

    // The injection is paid for on every prompt: drop the lowest-ranked lines
    // until it fits, related docs first, memories last. Trimmed before the
    // delivery is committed, so a dropped line is not recorded as seen and can
    // still surface on a later prompt.
    phases.begin("render");
    let (mut body, mut parts) = render_recall_body(
        &results,
        &expanded,
        &stale_ids,
        &doc_lines,
        &related,
        prior_block.as_deref(),
        wants_cg,
        session,
    );
    while body.len() > RECALL_PAYLOAD_BUDGET_BYTES {
        if related.pop().is_none()
            && doc_lines.pop().is_none()
            && expanded.pop().is_none()
            && results.pop().is_none()
        {
            break;
        }
        (body, parts) = render_recall_body(
            &results,
            &expanded,
            &stale_ids,
            &doc_lines,
            &related,
            prior_block.as_deref(),
            wants_cg,
            session,
        );
    }
    payload_parts.extend(parts);

    // The ledger records what the prompt received, so a memory the trim cut
    // is a candidate that was not injected.
    let delivered: HashSet<&str> = results.iter().map(|e| e.id.as_str()).collect();
    for candidate in &mut candidates {
        if !delivered.contains(candidate.entry_id.as_str()) {
            candidate.injected = false;
            candidate.holdout = false;
        }
    }
    record_recall(
        handle,
        session,
        mode,
        search_cfg.min_recall_cosine,
        candidates,
    );

    // Marked once the run has no await left to be cut at, not at retrieval.
    if let Some((dctx, key)) = recall_dedup {
        dctx.commit_hook_delivery(
            key,
            HookDelivery {
                fingerprint,
                memory_ids: results.iter().map(|e| e.id.clone()).collect(),
                related_lines: doc_lines.iter().chain(&related).cloned().collect(),
            },
        );
    }

    let nothing_found = results.is_empty() && doc_lines.is_empty() && related.is_empty();
    if nothing_found && prior_block.is_none() && !wants_cg {
        return json!({});
    }
    if prompt_repeat && nothing_found && prior_block.is_none() {
        return json!({});
    }
    if body.is_empty() {
        return json!({});
    }

    json!({
        "hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit",
            "additionalContext": body,
        }
    })
}

/// The UserPromptSubmit body and the byte size of each block in it.
#[expect(
    clippy::too_many_arguments,
    reason = "recall blocks share the hook session"
)]
fn render_recall_body(
    results: &[memory::MemoryEntry],
    expanded: &[String],
    stale_ids: &std::collections::HashSet<String>,
    doc_lines: &[String],
    related: &[String],
    prior: Option<&str>,
    wants_cg: bool,
    session: &str,
) -> (String, Vec<(&'static str, usize)>) {
    let mut body = String::new();
    let mut parts: Vec<(&'static str, usize)> = Vec::new();

    if !results.is_empty() {
        let start = body.len();
        body.push_str("## mdkb: relevant context\n\n");
        for entry in results {
            let snippet_raw =
                crate::store::memory::strip_frontmatter(&entry.content).replace('\n', " ");
            let snippet: String = snippet_raw.chars().take(160).collect();
            let stale = if stale_ids.contains(&entry.id) {
                "[STALE-DEP] "
            } else {
                ""
            };
            body.push_str(&format!(
                "- {}[{}] {} ({}) — {}\n",
                stale,
                entry.id,
                entry.title,
                relative_time_ago(entry.updated_at),
                snippet
            ));
        }
        // 1-hop edge-expanded neighbors, annotated `(via <relation>)`.
        for line in expanded {
            body.push_str(line);
            body.push('\n');
        }
        let session_arg = if session == UNKNOWN_SESSION {
            String::new()
        } else {
            format!(" --session '{}'", session.replace('\'', "'\\''"))
        };
        body.push_str(&format!("\nIf your work corroborates any entry above, run `mdkb memory confirm <id> --outcome confirmed{session_arg}` instead of writing a new one.\n"));
        parts.push(("recall_memory", body.len() - start));
    }

    if !doc_lines.is_empty() {
        let start = body.len();
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str("## mdkb: matching docs\n\n");
        for line in doc_lines {
            body.push_str(line);
            body.push('\n');
        }
        parts.push(("recall_docs", body.len() - start));
    }

    if !related.is_empty() {
        let start = body.len();
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str("## mdkb: related docs\n\n");
        for line in related {
            body.push_str(line);
            body.push('\n');
        }
        parts.push(("related_docs", body.len() - start));
    }

    if let Some(prior) = prior {
        let start = body.len();
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str("## mdkb: priors\n\n");
        body.push_str(prior);
        body.push('\n');
        parts.push(("prior", body.len() - start));
    }

    if wants_cg {
        let start = body.len();
        body.push_str(CALL_GRAPH_HINT);
        parts.push(("call_graph_hint", body.len() - start));
    }

    (body, parts)
}

/// A literal prompt trigger can answer independently of semantic recall.
fn prompt_prior_response(
    prior: Option<String>,
    payload_parts: &mut Vec<(&'static str, usize)>,
) -> Value {
    let Some(prior) = prior else {
        return json!({});
    };
    let context = format!("## mdkb: priors\n\n{prior}\n");
    payload_parts.push(("prior", context.len()));
    json!({
        "hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit",
            "additionalContext": context,
        }
    })
}

/// Promoted priors whose `prompt`-kind trigger matches the submitted prompt,
/// formatted as `mdkb prior [<id>]: <lesson>` lines (and recorded as injected). `None`
/// when injection is disabled, the store is unavailable, or nothing matches.
async fn prompt_prior_block(
    handle: &RepoHandle,
    prompt: &str,
    session: &str,
    dedup: Option<&(&DispatchContext, String)>,
) -> Option<String> {
    use crate::store::priors::{TriggerContext, match_injectable, record_injection};

    let now = chrono::Utc::now().timestamp();
    let max = handle.config.priors.max_injected_per_hook;

    let mut store = hook_store(handle).await.ok()?;

    let tctx = TriggerContext::Prompt { text: prompt };
    let memory_hits =
        crate::core::run_guarded_read(store.slot(), "prompt memory trigger lookup", |ctx| {
            crate::store::memory::matching_triggered_entries(&ctx.conn, &tctx, session, now)
        })?
        .ok()?;
    let hits = if handle.config.priors.injection_enabled {
        crate::core::run_guarded_read(store.slot(), "prompt prior lookup", |ctx| {
            match_injectable(&ctx.conn, &tctx, now, max)
        })?
        .ok()?
    } else {
        Vec::new()
    };
    if memory_hits.is_empty() && hits.is_empty() {
        return None;
    }
    // Acquire once before any delivery record: the enclosing deadline may
    // cancel admission, but cannot discard earlier lines at a later await.
    let (slot, admission) = store.for_write(handle).await.ok()?;
    let mut lines = Vec::with_capacity(hits.len() + memory_hits.len());
    let session_line = format!("mdkb prior session: {session}");
    let mut budget = LineBudget::new(PRIOR_BLOCK_BUDGET_BYTES, &session_line);
    let mut tried = 0;
    for entry in memory_hits {
        if tried == max {
            break;
        }
        let id = entry.id;
        let line = format!("mdkb memory [{id}]: {}", entry.content);
        if !budget.admit(&line) {
            continue;
        }
        tried += 1;
        // The write decides whether the line is delivered (once per session), so
        // it cannot be answered from a snapshot. Contention omits this line;
        // a later hook can retry the authoritative once-per-session write.
        let recorded = crate::core::run_admitted_write(
            slot,
            "prompt memory trigger telemetry",
            &admission,
            |ctx| crate::store::memory::record_trigger_injection_once(&ctx.conn, &id, session, now),
        );
        match recorded {
            Some(Ok(true)) => lines.push(line),
            Some(Ok(false)) | None => {}
            Some(Err(error)) => tracing::warn!("record prompt memory trigger injection: {error}"),
        }
    }
    for c in &hits {
        if let Some((dctx, key)) = dedup {
            if dctx.hook_prior_seen(key, &c.id) {
                continue;
            }
        }
        let line = format!("mdkb prior [{}]: {}", c.id, c.lesson);
        if !budget.admit(&line) {
            continue;
        }
        let prior_id = c.id.clone();
        let recorded =
            crate::core::run_admitted_write(slot, "prompt prior telemetry", &admission, |ctx| {
                record_injection(&ctx.conn, &prior_id, session, now)
            });
        if !matches!(recorded, Some(Ok(()))) {
            continue;
        }
        if let Some((dctx, key)) = dedup {
            dctx.record_hook_prior(key, &c.id);
        }
        lines.push(line);
    }
    if lines.is_empty() {
        return None;
    }
    if !hits.is_empty() {
        lines.push(session_line);
    }
    Some(lines.join("\n"))
}

/// Resolve doc-path `tokens` to their 1-hop *frontmatter* graph neighbors that
/// point at real documents, as `(path, relation, collection)` in rank order.
/// Soft wikilink edges are skipped (frontmatter relations are the
/// strong, curated signal) and so are non-document targets (entity tags like
/// `themes`/`owner`). Neighbors whose canonical path is in `seen`
/// (already-injected memory ids) or already emitted are de-duplicated.
fn doc_graph_neighbors(
    conn: &rusqlite::Connection,
    tokens: &[String],
    seen: &std::collections::HashSet<String>,
    query_embedding: Option<&crate::llm::embeddings::Vector>,
) -> crate::Result<Vec<(String, String, String)>> {
    documents::with_savepoint(conn, "doc_graph_identity", || {
        let query_embedding = query_embedding.filter(|v| {
            crate::store::vectors::require_model(conn, v.model.identity(), false).is_ok()
        });
        use crate::store::graph;
        let mut candidates: Vec<((String, String, String), Option<f32>)> = Vec::new();
        let mut emitted: std::collections::HashSet<String> = std::collections::HashSet::new();
        for tok in tokens {
            let Some(doc_id) = graph::resolve_ref_to_doc(conn, tok)? else {
                continue;
            };
            let edges = graph::get_outgoing(conn, doc_id, None)?;
            for edge in edges {
                if edge.source_kind != graph::KIND_FRONTMATTER {
                    continue;
                }
                // Only emit targets that resolve to an actual indexed document, with
                // their canonical path (so `[[b]]`, `b`, and `b.md` collapse to one
                // node). Frontmatter also carries entity relations (owner, themes, …)
                // whose targets are tags, not navigable docs. Keep the resolved id
                // for the vector lookup: two collections can share a relative path.
                let Some(target_id) = graph::resolve_ref_to_doc(conn, &edge.target_ref)? else {
                    continue;
                };
                let (path, collection): (String, String) = conn.query_row(
                    "SELECT relative_path, collection FROM documents WHERE id=?1",
                    [target_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                if seen.contains(&path) || !emitted.insert(path.clone()) {
                    continue;
                }
                let score = query_embedding.and_then(|query| {
                    conn.query_row(
                        "SELECT embedding FROM embeddings WHERE document_id=?1",
                        [target_id],
                        |row| row.get::<_, Vec<u8>>(0),
                    )
                    .ok()
                    .and_then(|blob| graph_neighbor_cosine(&blob, query))
                });
                candidates.push(((path, edge.relation, collection), score));
            }
        }
        rank_graph_candidates(&mut candidates);
        Ok(candidates.into_iter().map(|(item, _)| item).collect())
    })
}

/// Number of trailing transcript lines that form the mined episode window.
const STOP_EPISODE_WINDOW_LINES: usize = 800;

/// Maximum inline payload size, measured before parsing or cloning it.
const STOP_EPISODE_MAX_BYTES: usize = 256 * 1024;

/// Both inputs feed the same parser, settlement and mining pipeline.
#[derive(Clone)]
enum StopEpisodeSource {
    Transcript(String),
    Inline(Arc<str>),
}

impl From<String> for StopEpisodeSource {
    fn from(path: String) -> Self {
        Self::Transcript(path)
    }
}

impl StopEpisodeSource {
    async fn window(self) -> Result<String, String> {
        match self {
            Self::Inline(jsonl) => Ok(jsonl.to_string()),
            Self::Transcript(path) => {
                let jsonl = tokio::task::spawn_blocking(move || std::fs::read_to_string(path))
                    .await
                    .map_err(|e| format!("transcript read task failed: {e}"))?
                    .map_err(|e| format!("read transcript failed: {e}"))?;
                Ok(tail_lines(&jsonl, STOP_EPISODE_WINDOW_LINES))
            }
        }
    }
}

fn stop_episode_source(event: &Value) -> Result<Option<StopEpisodeSource>, String> {
    if let Some(inline) = event.get("episode_jsonl") {
        let jsonl = inline.as_str().ok_or("episode_jsonl must be a string")?;
        if jsonl.len() > STOP_EPISODE_MAX_BYTES {
            return Err("episode_jsonl exceeds 262144 bytes".into());
        }
        if jsonl.lines().count() > STOP_EPISODE_WINDOW_LINES {
            return Err("episode_jsonl exceeds 800 records".into());
        }
        crate::domain::prior_episode::validate_inline_episode(jsonl)?;
        return Ok(Some(StopEpisodeSource::Inline(Arc::from(jsonl))));
    }
    Ok(event
        .get("transcript_path")
        .and_then(Value::as_str)
        .map(|path| StopEpisodeSource::Transcript(path.to_owned())))
}

/// `hook.stop` — end-of-episode boundary that feeds behavioral-prior mining.
///
/// Returns `{}` immediately. Mining is kill-switched off by default and, when
/// on, spawns an external agent CLI to distill — far too slow for the hook
/// budget — so the actual work is detached into a background task. The hook
/// itself only gates and enqueues.
fn hook_stop_impl(handle: Arc<RepoHandle>, event: &Value, dctx: &DispatchContext) -> Value {
    // Drain mid-session cold-model `memory_write`s in the background. Independent
    // of prior mining — must run even when mining is kill-switched off — so it
    // goes before the mining gate. Single-flight + best-effort.
    //
    // Handed to `dctx` for the same reason mining is: on the in-process route
    // this process exits as soon as the hook returns, and a task nobody holds
    // dies with it — the entries written this session would keep their missing
    // embeddings forever.
    if let Some(task) = schedule_embedding_backfill_mode(&handle, dctx.background.is_none()) {
        dctx.adopt(task);
    }

    let source = match stop_episode_source(event) {
        Ok(source) => source,
        Err(reason) => {
            tracing::warn!("hook.stop: inline episode refused: {reason}");
            return json!({});
        }
    };
    let session = event_session(event);

    // Settling comes first and is NOT behind the mining gate: priors are
    // injected whenever `injection_enabled` is on, which is a different switch.
    // Gating settlement on mining would leave injected priors unsettled. Inline
    // input is shared; file input retains its independent reads so settlement
    // never waits for the distiller.
    if let Some(source) = source.clone() {
        dctx.spawn_background(settle_session(Arc::clone(&handle), source, session.clone()));
    }

    let cfg = &handle.config.priors;
    if !cfg.mining_enabled {
        return json!({});
    }
    // No built-in chat model: without a configured distiller there is nothing to
    // mine with, so stay off even when the master flag is on.
    let Some(program) = cfg.distiller_program.clone() else {
        return json!({});
    };
    let args = cfg.distiller_args.clone();
    let Some(source) = source else {
        return json!({});
    };

    dctx.spawn_background(mine_episode(handle, source, session, program, args));
    json!({})
}

/// Answer, for every prior injected into this session, whether it held.
///
/// The verdict is the whole point of injecting: `cluster_injection_score`
/// divides by a Beta belief over `confirmed_count`/`refuted_count`, and with
/// nothing ever incrementing either, a freshly promoted prior started at 0.33
/// against a 0.3 threshold and decayed under it in about 20 days. A prior could
/// only ever go dark, however well it worked.
///
/// Best-effort like all Stop-hook work: every failure is a log line.
async fn settle_session(
    handle: Arc<RepoHandle>,
    source: impl Into<StopEpisodeSource>,
    session: String,
) {
    use crate::domain::prior_episode::parse_episode;
    use crate::store::priors::{ObservedError, settle_injections};

    let window = match source.into().window().await {
        Ok(window) => window,
        Err(reason) => {
            tracing::debug!("prior settling: {reason}");
            return;
        }
    };
    let episode = parse_episode(&window);
    let recall_events = crate::domain::recall_outcome::parse_events(&window);
    let errors: Vec<ObservedError> = episode
        .errors
        .iter()
        .map(|e| ObservedError {
            signature: e.signature.clone(),
            at: e.at,
        })
        .collect();

    // Stop must observe the prompt rows queued before its settlement.
    settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
    if ensure_handle_context(&handle).await.is_err() {
        return;
    }
    let now = chrono::Utc::now().timestamp();
    let ctx = Arc::clone(&handle.ctx);
    let settle_session_id = session.clone();
    let prior_outcome = tokio::task::spawn_blocking(move || {
        crate::core::run_mutation(&ctx, "prior settling", |ctx| {
            settle_injections(&ctx.conn, &settle_session_id, now, &errors)
        })
    })
    .await;
    match prior_outcome.unwrap_or(None) {
        Some(Ok(report)) if !report.is_empty() => {
            // All three outcomes are logged, not just the one that moves a
            // counter: a run that settles nothing but `unobservable` is the
            // signal that the distiller is not writing error signatures, and
            // reporting only refutations would show it as silence.
            tracing::info!(
                "prior settling: {} refuted, {} unobservable, {} unrefuted \
                 in session {session}",
                report.refuted.len(),
                report.unobservable.len(),
                report.unrefuted.len()
            );
            // A demotion retires a lesson. Named, not counted: this is the one
            // line that explains why a prior stopped appearing.
            if !report.demoted.is_empty() {
                tracing::info!(
                    "prior settling: demoted {} out of injection",
                    report.demoted.join(", ")
                );
            }
        }
        Some(Err(error)) => tracing::debug!("prior settling failed: {error}"),
        _ => {}
    }

    // Recall candidates offered in this session, labelled from the same
    // window. Only strong signals label; the rest stay open, not negative.
    let ctx = Arc::clone(&handle.ctx);
    let ledger_session = session.clone();
    let recall_outcome = tokio::task::spawn_blocking(move || {
        crate::core::run_mutation(&ctx, "recall settling", |ctx| {
            let open = crate::store::recall_ledger::open_candidates(&ctx.conn, &ledger_session)?;
            let labels = crate::domain::recall_outcome::label(&open, &recall_events);
            crate::store::recall_ledger::set_outcomes(&ctx.conn, &labels, now)
        })
    })
    .await;
    match recall_outcome.unwrap_or(None) {
        Some(Ok(labelled)) if labelled > 0 => {
            tracing::info!(
                "recall settling: labelled {labelled} candidate(s) in session {session}"
            );
        }
        Some(Err(error)) => tracing::debug!("recall settling failed: {error}"),
        _ => {}
    }
}

/// What one prior-mining run did, as recorded in `hook-events.jsonl`.
///
/// The Stop hook returns before the distiller starts, so its own event can only
/// ever say "I detached something". These are the four answers an operator
/// actually needs, and the reason is part of the answer: `failed` alone cannot
/// distinguish a distiller that is missing, one that refuses the request and one
/// that replies with prose.
enum MiningOutcome {
    /// The cheap detector turned the episode down — no LLM call was made. The
    /// common case by far: most sessions teach nothing.
    Gated(Option<&'static str>),
    /// A validated prior was integrated, and its cluster has not yet recurred
    /// across enough distinct sessions to be promoted.
    Distilled,
    /// Integrated, and this observation tipped the cluster over the recurrence
    /// gate. Distinct from `Distilled` because promotion is the only point at
    /// which a mined prior starts being injected: a week of `distilled` with no
    /// `promoted` says the pipeline runs and still teaches the model nothing.
    Promoted,
    /// A well-formed answer the validator turned down. Ordinary, not a fault.
    Rejected(String),
    /// The distiller could not run, or its output could not be used at all.
    Failed(String),
}

impl MiningOutcome {
    fn label(&self) -> &'static str {
        match self {
            Self::Gated(_) => "gated",
            Self::Distilled => "distilled",
            Self::Promoted => "promoted",
            Self::Rejected(_) => "rejected",
            Self::Failed(_) => "failed",
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            Self::Gated(reason) => *reason,
            Self::Distilled | Self::Promoted => None,
            Self::Rejected(r) | Self::Failed(r) => Some(r),
        }
    }
}

/// Mine one episode and record what happened.
///
/// The outcome is written exactly once, here, rather than at each of the early
/// returns inside — "one event per run" is then a property of the shape, not a
/// rule every future `return` has to remember.
async fn mine_episode(
    handle: Arc<RepoHandle>,
    source: impl Into<StopEpisodeSource>,
    session: String,
    program: String,
    args: Vec<String>,
) {
    let root = handle.root.clone();
    let t0 = std::time::Instant::now();
    let outcome = mine_episode_inner(handle, source.into(), session, program, args).await;
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    let label = outcome.label();
    let reason = outcome.reason().map(str::to_string);

    // `u64::MAX`, not the hook latency budget: this runs detached, after the
    // hook has already answered, and a distiller legitimately takes tens of
    // seconds. Measuring it against the budget would file every successful run
    // in `hook-slow.jsonl` and bury the hooks that really are over budget.
    let _ = tokio::task::spawn_blocking(move || {
        log_hook_event_with_reason(
            root,
            crate::cli::stats_report::MINING_EVENT,
            label,
            reason.as_deref(),
            elapsed_ms,
            u64::MAX,
        );
    })
    .await;
}

/// The awaitable core of prior mining: read the transcript tail → parse the raw
/// episode → gate on the cheap candidate detector → distill via the external CLI
/// → validate → persist as a candidate and promote on recurrence. Best-effort:
/// every failure degrades to a log line and an early return (a background task
/// must never surface errors). Kept as a standalone async fn (not inlined into
/// the detached spawn) so it can be awaited directly in tests.
async fn mine_episode_inner(
    handle: Arc<RepoHandle>,
    source: impl Into<StopEpisodeSource>,
    session: String,
    program: String,
    args: Vec<String>,
) -> MiningOutcome {
    use crate::domain::prior_detect::detect_candidate;
    use crate::domain::prior_distill::{
        build_distill_prompt, distiller_failure, parse_distilled, run_distiller_cli,
        validate_against_signal,
    };
    use crate::domain::prior_episode::parse_episode;
    use crate::store::priors::integrate_distilled;

    let window = match source.into().window().await {
        Ok(window) => window,
        Err(reason) => {
            tracing::debug!("prior mining: {reason}");
            return MiningOutcome::Failed(reason);
        }
    };

    let episode = parse_episode(&window);
    let Some(sig) = detect_candidate(&episode) else {
        // The cheap gate: most episodes teach nothing, no LLM call.
        let reason = episode
            .user_messages
            .iter()
            .any(|message| crate::domain::prior_detect::is_hook_generated_prompt(message))
            .then_some("hook-generated prompt");
        return MiningOutcome::Gated(reason);
    };
    // The failure this lesson will exist to prevent. Recorded on the cluster so
    // a later session can tell "the prior was shown and the error stayed away"
    // from "the prior was shown and it happened anyway".
    let error_signature = sig.error_signature.clone();
    let prompt = build_distill_prompt(&episode, &sig);

    // Spawn the external distiller off the async runtime (blocking process).
    let logged_program = program.clone();
    let run = match tokio::task::spawn_blocking(move || run_distiller_cli(&program, &args, &prompt))
        .await
    {
        Ok(Ok(run)) => run,
        Ok(Err(e)) => {
            // warn, not debug: a distiller that cannot be spawned is a
            // misconfiguration the operator must see. At debug — which the
            // daemon does not log — this stayed invisible from 2026-08-01 to
            // 2026-09-16 while every Stop event reported success.
            tracing::warn!("prior mining: distiller {logged_program:?} could not be spawned: {e}");
            return MiningOutcome::Failed(format!("distiller {logged_program:?}: {e}"));
        }
        Err(e) => return MiningOutcome::Failed(format!("distiller task failed: {e}")),
    };
    let parsed = parse_distilled(&run.stdout);
    if let Some(failure) = distiller_failure(&logged_program, &run, parsed.as_ref().err()) {
        tracing::warn!("prior mining: {failure}");
        return MiningOutcome::Failed(failure);
    }
    let distilled = match parsed {
        Ok(d) => d,
        // A well-formed answer the validator turned down: most episodes teach
        // nothing, so this is ordinary and stays at debug.
        Err(e) => {
            tracing::debug!("prior mining: distiller output rejected: {e}");
            return MiningOutcome::Rejected(e.to_string());
        }
    };
    if let Err(e) = validate_against_signal(&distilled, &sig) {
        tracing::debug!("prior mining: distiller output rejected: {e}");
        return MiningOutcome::Rejected(e.to_string());
    }

    // Embed the lesson (off the async runtime — ONNX inference is blocking) so
    // integrate_distilled can merge semantically-equivalent clusters. Best-effort:
    // a missing embedder just falls back to exact-trigger-key clustering.
    let lesson = distilled.lesson.clone();
    let minilm = handle.config.embedding.model == crate::llm::embeddings::Model::MiniLm;
    let lesson_embedding = tokio::task::spawn_blocking(move || {
        if !minilm {
            return None;
        }
        crate::llm::get_cached_service()
            .ok()
            .and_then(|s| s.embed_query(&lesson).ok())
    })
    .await
    .ok()
    .flatten();

    if let Err(e) = ensure_handle_context(&handle).await {
        return MiningOutcome::Failed(format!("open store failed: {e}"));
    }
    let now = chrono::Utc::now().timestamp();
    let ctx = Arc::clone(&handle.ctx);
    let integrated = tokio::task::spawn_blocking(move || {
        crate::core::run_mutation(&ctx, "prior mining", |ctx| {
            let promoted = integrate_distilled(
                &ctx.conn,
                &distilled,
                &session,
                now,
                lesson_embedding.as_deref(),
                error_signature.as_deref(),
            )?;
            if let Some(id) = &promoted {
                crate::core::memory_sync::project_after_write(ctx, id, now);
            }
            Ok(promoted)
        })
    })
    .await;
    let integrated = match integrated {
        Ok(outcome) => outcome,
        Err(e) => return MiningOutcome::Failed(format!("integrate task failed: {e}")),
    };
    match integrated {
        Some(Err(error)) => {
            tracing::debug!("prior mining: integrate_distilled failed: {error}");
            MiningOutcome::Failed(format!("integrate failed: {error}"))
        }
        // `None` = the context slot was empty, so the mutation never ran.
        None => MiningOutcome::Failed("store context unavailable".to_string()),
        // The payload is the cluster's promoted memory entry id, present only
        // when this observation tipped it over the recurrence gate.
        Some(Ok(Some(_))) => MiningOutcome::Promoted,
        Some(Ok(None)) => MiningOutcome::Distilled,
    }
}

/// The last `n` lines of `s`, joined with `\n`. The mined episode is the tail of
/// the transcript; older turns are noise for a single end-of-session lesson.
fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

pub async fn hook_post_tool_use_impl(handle: &RepoHandle, event: &Value) -> Value {
    if !handle.config.hooks.post_tool_use_enabled {
        return json!({});
    }
    let Some(tool_name) = event.get("tool_name").and_then(|v| v.as_str()) else {
        return json!({});
    };
    let failed =
        event.get("hook_event_name").and_then(|v| v.as_str()) == Some("PostToolUseFailure");
    let error = if failed {
        event.get("error").and_then(|v| v.as_str())
    } else {
        None
    };

    // Priors are matched for EVERY tool, not only the ones that trigger a
    // reindex: "run the generator after editing the template" is a lesson about
    // Bash, which this hook otherwise ignores entirely.
    let prior_block = match event.get("tool_input") {
        Some(input) => {
            posttool_prior_block(handle, tool_name, input, error, &event_session(event)).await
        }
        None => None,
    };
    let mut result = match &prior_block {
        Some(text) => json!({
            "hookSpecificOutput": {
                "hookEventName": if failed { "PostToolUseFailure" } else { "PostToolUse" },
                "additionalContext": text,
            }
        }),
        None => json!({}),
    };

    if !REINDEX_TOOLS.contains(&tool_name) {
        return result;
    }
    let Some(raw_path) = event.get("tool_input").and_then(tool_input_path) else {
        return result;
    };
    let path = if let Some(p) = canonicalize_under_cwd(&handle.root, &raw_path) {
        std::path::PathBuf::from(p)
    } else {
        tracing::warn!("hook.post_tool_use: rejected path outside root: {raw_path}");
        return result;
    };
    if let Err(e) = handle.reindex_tx.try_send(path) {
        // Bounded logging: warn once per failure episode, not on every edit (the
        // old path logged 571 identical "channel closed" lines). The edit is not
        // lost long-term — the FSEvents watcher and the next `update` still pick
        // it up; only the fast-path injection is skipped this once.
        if !handle
            .reindex_send_warned
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!(
                "hook.post_tool_use: reindex path injection unavailable ({e}); \
                 falling back to watcher/update. Further failures are suppressed \
                 until the channel recovers."
            );
        }
        return result;
    }
    // A prior failure episode (if any) has recovered; re-arm the one-shot warning.
    handle
        .reindex_send_warned
        .store(false, std::sync::atomic::Ordering::Relaxed);
    result["queued"] = json!(true);
    result
}

pub async fn hook_pre_tool_use_impl(handle: &RepoHandle, event: &Value) -> Value {
    hook_pre_tool_use_with_payload(handle, event).await.0
}

async fn hook_pre_tool_use_with_payload(
    handle: &RepoHandle,
    event: &Value,
) -> (Value, Option<HookPayload>) {
    if !handle.config.hooks.pre_tool_use_enabled {
        return (json!({}), None);
    }
    let Some(tool_name) = event.get("tool_name").and_then(|v| v.as_str()) else {
        return (json!({}), None);
    };
    let Some(tool_input) = event.get("tool_input") else {
        return (json!({}), None);
    };
    let bin = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(String::from))
        .unwrap_or_else(|| "mdkb".to_string());

    // Grep tool calls arrive with a clean pattern; Bash calls carry a raw shell
    // command we parse for a `grep`/`rg` filesystem search. Both feed the same
    // redirection classifiers. Claude searches code via Bash far more than the
    // Grep tool, so matching Bash is where the redirect actually reaches it. Other
    // tools (Edit/Write/…) get no search suggestion, but STILL flow through to the
    // trigger-matched prior injection below — a path-scoped prior on Edit is the
    // headline case, so this must not early-return.
    let suggestion = match tool_name {
        "Grep" => tool_input
            .get("pattern")
            .and_then(|v| v.as_str())
            .and_then(|pattern| {
                let path = tool_input.get("path").and_then(|v| v.as_str());
                classify_definition_search(pattern, &bin)
                    .or_else(|| classify_grep_pattern(pattern, path, &bin))
            }),
        "Bash" => tool_input
            .get("command")
            .and_then(|v| v.as_str())
            .and_then(|command| classify_bash_search(command, &bin)),
        _ => None,
    };

    // "Act, not suggest": on a definition-classified search, inject the real
    // code-index hits (file:line) and fall back to the suggestion only when the
    // symbol is not indexed. Gated behind a flag and a cheap existence check so
    // the hot path never opens/creates an index for non-definition searches.
    let hits = if handle.config.hooks.code_hits_in_pretooluse {
        match crate::cli::hook_logic::extract_definition_symbol(tool_name, tool_input) {
            Some(sym) => code_index_hits(handle, &sym, 5).await,
            None => None,
        }
    } else {
        None
    };

    let has_code_hits = hits.is_some();
    let search_block = match (hits, suggestion) {
        (Some(block), _) => Some(block), // act
        (None, Some(s)) => Some(s),      // fall back to suggest
        (None, None) => None,
    };

    // Trigger-matched behavioral priors are complementary to the search
    // redirect: surface any promoted prior whose trigger matches this tool call,
    // appended after the search block.
    // The prior shares the body with the search block and the "\n\n" between.
    let prior_room = RECALL_PAYLOAD_BUDGET_BYTES
        .saturating_sub(search_block.as_ref().map_or(0, |search| search.len() + 2));
    let prior_block = pretool_prior_block(
        handle,
        tool_name,
        tool_input,
        &event_session(event),
        prior_room,
    )
    .await;

    let mut parts = Vec::new();
    if let Some(search) = &search_block {
        parts.push((
            if has_code_hits {
                "code_hits"
            } else {
                "search_redirect"
            },
            search.len(),
        ));
    }
    if let Some(prior) = &prior_block {
        parts.push((
            "prior",
            prior.len() + if search_block.is_some() { 2 } else { 0 },
        ));
    }

    let text = match (search_block, prior_block) {
        (Some(s), Some(p)) => Some(format!("{s}\n\n{p}")),
        (Some(s), None) => Some(s),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    };

    let result = match text {
        Some(text) => json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "additionalContext": text,
            }
        }),
        None => json!({}),
    };
    let payload = HookPayload::from_parts(&result, parts);
    (result, payload)
}

/// Promoted priors whose trigger matches this PreToolUse call.
async fn pretool_prior_block(
    handle: &RepoHandle,
    tool: &str,
    tool_input: &Value,
    session: &str,
    room: usize,
) -> Option<String> {
    tool_prior_block(handle, tool, tool_input, false, None, session, room).await
}

/// Promoted priors whose trigger matches this PostToolUse call.
async fn posttool_prior_block(
    handle: &RepoHandle,
    tool: &str,
    tool_input: &Value,
    error: Option<&str>,
    session: &str,
) -> Option<String> {
    tool_prior_block(
        handle,
        tool,
        tool_input,
        true,
        error,
        session,
        RECALL_PAYLOAD_BUDGET_BYTES,
    )
    .await
}

/// Promoted priors whose trigger matches a tool call, formatted as a context
/// block (and recorded as injected). `None` when injection is disabled, the
/// memory store is unavailable, or nothing matches.
///
/// `after` selects which half of the tool call is being answered: a `pre_tool`
/// lesson warns before the call, a `post_tool` lesson tells the model what to do
/// now that it has happened. Identifying the call is the same work either way,
/// so both hooks come through here.
async fn tool_prior_block(
    handle: &RepoHandle,
    tool: &str,
    tool_input: &Value,
    after: bool,
    error: Option<&str>,
    session: &str,
    room: usize,
) -> Option<String> {
    use crate::store::priors::{TriggerContext, match_injectable, record_tool_injection_once};

    // Repo-relative path gives clean `src/generated/**`-style glob matching.
    let path = tool_input
        .get("file_path")
        .and_then(|v| v.as_str())
        .map(|p| {
            // The distilled trigger pattern is a `/`-separated glob, so the
            // path it is matched against must be one too.
            std::path::Path::new(p)
                .strip_prefix(&handle.root)
                .map(crate::domain::rel_key)
                .unwrap_or_else(|_| p.to_string())
        });
    let command = tool_input.get("command").and_then(|v| v.as_str());
    let now = chrono::Utc::now().timestamp();
    let max = handle.config.priors.max_injected_per_hook;
    let label = if after { "post-tool" } else { "pre-tool" };
    if max == 0 {
        return None;
    }

    // Read from the ALREADY-open context only — the tool hot path must never
    // force a DB open (the same reason `code_index_hits` guards on `.exists()`).
    // In the daemon the context is warm after SessionStart, so priors fire; a
    // cold one-shot invocation skips them (best-effort).
    let mut store = hook_store_if_open(handle)?;

    let tctx = if after {
        TriggerContext::PostTool {
            tool,
            path: path.as_deref(),
            command,
            error,
        }
    } else {
        TriggerContext::PreTool {
            tool,
            path: path.as_deref(),
            command,
        }
    };
    let memory_hits =
        crate::core::run_guarded_read(store.slot(), "tool memory trigger lookup", |ctx| {
            crate::store::memory::matching_triggered_entries(&ctx.conn, &tctx, session, now)
        })?
        .ok()?;
    let hits = if handle.config.priors.injection_enabled {
        crate::core::run_guarded_read(store.slot(), "tool prior lookup", |ctx| {
            // The cap applies to fresh injections, not to already-seen matches.
            match_injectable(&ctx.conn, &tctx, now, usize::MAX)
        })?
        .ok()?
    } else {
        Vec::new()
    };
    if memory_hits.is_empty() && hits.is_empty() {
        return None;
    }
    // Acquire once before any delivery record: the enclosing deadline may
    // cancel admission, but cannot discard earlier lines at a later await.
    let (slot, admission) = store.for_write(handle).await.ok()?;
    let mut lines = Vec::with_capacity(hits.len() + memory_hits.len());
    let session_line = format!("mdkb prior session: {session}");
    let mut budget = LineBudget::new(room, &session_line);
    let mut tried = 0;
    for entry in memory_hits {
        if tried == max {
            break;
        }
        let id = entry.id;
        let line = format!("mdkb memory [{id}]: {}", entry.content);
        if !budget.admit(&line) {
            continue;
        }
        tried += 1;
        // The write decides whether the line is delivered (once per session), so
        // contention must omit the line, leaving it eligible for a later call.
        let recorded = crate::core::run_admitted_write(
            slot,
            "tool memory trigger telemetry",
            &admission,
            |ctx| crate::store::memory::record_trigger_injection_once(&ctx.conn, &id, session, now),
        );
        match recorded {
            Some(Ok(true)) => lines.push(line),
            Some(Ok(false)) | None => {}
            Some(Err(error)) => tracing::warn!("record {label} memory trigger injection: {error}"),
        }
    }
    for c in &hits {
        let line = format!("mdkb prior [{}]: {}", c.id, c.lesson);
        if !budget.admit(&line) {
            continue;
        }
        let prior_id = c.id.clone();
        let recorded =
            crate::core::run_admitted_write(slot, "tool prior telemetry", &admission, |ctx| {
                record_tool_injection_once(&ctx.conn, &prior_id, session, now)
            });
        match recorded {
            Some(Ok(true)) => lines.push(line),
            Some(Ok(false)) | None => {}
            Some(Err(error)) => tracing::warn!("record {label} prior injection: {error}"),
        }
        if lines.len() == max {
            break;
        }
    }
    if lines.is_empty() {
        None
    } else {
        if !hits.is_empty() {
            lines.push(session_line);
        }
        Some(lines.join("\n"))
    }
}

/// Up to `limit` indexed definitions of `symbol`, formatted as a PreToolUse
/// context block of `file:line` hits. Returns `None` when the code index is
/// absent or the symbol is unknown — the caller then falls back to the
/// suggestion. The `.exists()` guard keeps the common "no code index" path free
/// of DB initialization, so a project that never indexed code pays nothing here.
/// (`acquire_handle_code_index` can still create the DB if it loses a race with a
/// concurrent delete between the check and the open; that empty DB is benign —
/// `find_symbols_by_name` returns nothing and we fall back to the suggestion.)
async fn code_index_hits(handle: &RepoHandle, symbol: &str, limit: usize) -> Option<String> {
    if !handle.root.join(".mdkb/code.sqlite").exists() {
        return None;
    }
    let idx_guard = match acquire_handle_code_index(handle).await {
        Ok(g) => g,
        Err(e) => {
            // Existing-but-unreadable index (corrupt/IO). Degrade to the
            // suggestion, but stay observable rather than silently dead.
            tracing::debug!("code_index_hits: failed to open code index for `{symbol}`: {e}");
            return None;
        }
    };
    let facade = idx_guard.as_ref()?;
    let symbols = facade.find_symbols_by_name(symbol);
    if symbols.is_empty() {
        return None;
    }
    Some(render_code_index_hits(symbol, &symbols, limit))
}

/// Render the PreToolUse code-index block for `symbols`, showing at most
/// `limit` of them.
///
/// `find_symbols_by_name` returns rows ordered by `(file_path, line_start)`, so
/// the prefix shown here is the first definitions in the repository rather than
/// whichever rows SQLite happened to return. When the list is cut, the block
/// says so: a hook that silently showed 5 of 12 definitions taught the agent
/// that there were 5.
fn render_code_index_hits(
    symbol: &str,
    symbols: &[crate::code::symbol::Symbol],
    limit: usize,
) -> String {
    let mut block = format!("mdkb code index — `{symbol}` defined at:\n");
    for s in symbols.iter().take(limit) {
        // Stored ranges are 0-based (tree-sitter rows); display 1-based lines.
        block.push_str(&format!(
            "- {}:{} ({})\n",
            s.file_path,
            s.range.start_line + 1,
            s.kind
        ));
    }
    if let Some(hidden) = symbols.len().checked_sub(limit).filter(|n| *n > 0) {
        block.push_str(&format!(
            "… and {hidden} more definition(s) of this name.\n"
        ));
    }
    block.push_str("Read the definition directly instead of grepping.\n");
    block
}

/// Attribute a completed hook invocation to the reserved `hooks` pseudo-session
/// in `call_log`. Records counts only — never prompt or tool content.
///
/// Best-effort from the ALREADY-open context: it must NEVER force a DB open on
/// the hook hot path (the same principle as `code_index_hits`/priors — forcing
/// an open here also gives the file watcher a wall-clock window to bootstrap the
/// code index in one-shot CLI invocations). Called AFTER the hook impl, so
/// session_start (which warms the ctx) is counted; a cold pre_tool_use one-shot
/// skips. In the daemon the ctx stays warm, so all hook traffic is counted.
/// The one exception is the one-shot `session_start` arm, which does open the
/// context and writes through `write_hook_call` itself (#261-95fe): its count is
/// the one the in-process route would otherwise lose at exit.
/// `record_call` is three tiny local-SQLite writes (sub-millisecond).
async fn record_hook_call(handle: &RepoHandle, method: &str) {
    let event = method.strip_prefix("hook.").unwrap_or(method).to_string();
    // A slot held by a mutation must not hold the hook's answer: the count is
    // taken behind it instead, off the hook's path (#209-bc4b). An in-process
    // hook finds the slot free, so it is still written before the process exits.
    if let Ok(guard) = Arc::clone(&handle.ctx).try_lock_owned() {
        write_hook_call(guard, SlotOpener::of(handle), event).await;
    } else {
        let opener = SlotOpener::of(handle);
        write_behind_slot(opener, "hook telemetry", move |ctx| {
            let sid = stats::find_or_create_agent_session(&ctx.conn, "hooks")?;
            stats::record_call(&ctx.conn, sid, &event, 0, 0, false)
        });
    }
}

async fn write_hook_call(
    mut ctx_guard: tokio::sync::OwnedMutexGuard<Option<Context>>,
    opener: SlotOpener,
    event: String,
) {
    // The write is synchronous SQLite. Run inline it would occupy the runtime
    // thread for as long as the store is slow, and a hook answering at its
    // deadline needs that thread to fire the deadline's timer.
    let written = tokio::task::spawn_blocking(move || {
        slot_write_or_defer(&mut ctx_guard, opener, "hook telemetry", move |ctx| {
            let sid = stats::find_or_create_agent_session(&ctx.conn, "hooks")?;
            stats::record_call(&ctx.conn, sid, &event, 0, 0, false)
        })
    })
    .await;
    match written {
        Ok(()) => {}
        Err(error) => tracing::warn!("hook telemetry task failed: {error}"),
    }
}

/// Execute the internal CLI mutation protocol against daemon-owned resources.
async fn cli_mutate_impl(
    handle: &RepoHandle,
    mutation: CliMutation,
) -> Result<CliMutationResult, McpError> {
    use CliMutation::{CodeIndex, CodeInit, Compact, Update};

    match mutation {
        Update { request } => Ok(CliMutationResult::Update {
            outcome: update_impl(handle, &request).await?,
        }),
        CodeInit => {
            let index = acquire_handle_code_index(handle).await?;
            if index.is_none() {
                return Err(mcp_error(
                    "Code index is currently rebuilding; retry shortly",
                ));
            }
            Ok(CliMutationResult::CodeInitialized)
        }
        CodeIndex { paths, force } => {
            let mut index = acquire_handle_code_index(handle).await?;
            let stats =
                crate::code::indexing::run_code_mutation(&mut index, "CLI code index", |facade| {
                    if force {
                        crate::core::code::reindex_paths(facade, &handle.root, &paths)
                    } else if paths.is_empty() {
                        facade.update(&handle.root)
                    } else {
                        crate::core::code::index_paths(facade, &handle.root, &paths)
                    }
                })
                .ok_or_else(|| mcp_error("Code index not initialized"))?
                .map_err(|e| mcp_error(format!("Code indexing failed: {e:#}")))?;
            crate::llm::release_cached_service();
            Ok(CliMutationResult::CodeIndexed { stats })
        }
        Compact {
            prune_sessions,
            older_than,
            export,
        } => {
            ensure_handle_context(handle).await?;
            let (prune, index_bytes) = {
                run_handle_memory_mutation(&handle.ctx, "compact", |ctx| {
                    let prune = if prune_sessions {
                        let raw = older_than.as_deref().ok_or_else(|| mcp_error(
                            "--prune-sessions requires --older-than <e.g. 90d> to avoid deleting recent archives",
                        ))?;
                        let secs = crate::core::ops::parse_retention_secs(raw)
                            .map_err(|e| mcp_error(e.to_string()))?;
                        let cutoff = chrono::Utc::now().timestamp().checked_sub(secs).ok_or_else(|| {
                            mcp_error(format!("--older-than '{raw}' is too large to compute a cutoff"))
                        })?;
                        Some(crate::core::ops::handle_prune_sessions(ctx, cutoff, export.as_deref())
                            .map_err(|e| mcp_store_error("Failed to prune sessions", e))?)
                    } else {
                        None
                    };
                    ctx.conn.execute_batch("VACUUM;")
                        .map_err(|e| mcp_store_error("Failed to vacuum index.sqlite", e))?;
                    Ok((prune, ctx.db_path.metadata().map(|m| m.len()).unwrap_or(0)))
                })
                .await
                .map_err(|e| mcp_error(format!("compact failed: {e}")))?
            };

            let code_path = handle.root.join(".mdkb/code.sqlite");
            let code_bytes = if code_path.exists() {
                let mut index = handle.code_index.lock().await;
                *index = None;
                let _live = crate::store::mutation_lock::acquire_live_shared(&code_path)
                    .map_err(|e| mcp_error(format!("compact code lock: {e}")))?;
                let conn = rusqlite::Connection::open(&code_path)
                    .map_err(|e| mcp_error(format!("compact code open: {e}")))?;
                conn.execute_batch("VACUUM;")
                    .map_err(|e| mcp_error(format!("compact code vacuum: {e}")))?;
                Some(code_path.metadata().map(|m| m.len()).unwrap_or(0))
            } else {
                None
            };
            Ok(CliMutationResult::Compact {
                prune,
                index_bytes,
                code_bytes,
            })
        }
        CliMutation::Embed {
            collection: None,
            reembed: true,
        } => {
            ensure_handle_context(handle).await?;
            let db_path = handle
                .ctx
                .lock()
                .await
                .as_ref()
                .map(|ctx| ctx.db_path.clone())
                .ok_or_else(|| mcp_error("store context unavailable"))?;
            let root = handle.root.clone();
            let report = tokio::task::spawn_blocking(move || {
                let report = regenerate_in_child(&root, &db_path);
                crate::store::heal::verify_and_mark_unadmitted(&db_path).and(report)
            })
            .await
            .map_err(|e| mcp_error(format!("embedding regeneration task failed: {e}")))?
            .map_err(|e| mcp_store_error("CLI mutation failed", e))?;
            // Regeneration writes the archive through a separate semantic
            // store, including when its model stays unchanged.
            // DEFERRED (2026-11-15) — a concurrent no-op background refresh
            // can restore its same-model facade; closing that rare stale-symbol
            // window needs generation coordination outside this change.
            *handle.code_index.lock().await = None;
            Ok(CliMutationResult::Embed {
                generated: report.generated,
                skipped: report.skipped,
                errors: report.errors,
            })
        }
        mutation => {
            timing::begin(Phase::Context);
            ensure_handle_context(handle).await?;
            // No outer wrap: `run_handle_memory_mutation` already returns an
            // `McpError`, so re-wrapping stringified one error inside another and
            // repeated both the code and the phrase, pushing the one fact the
            // operator needs to the end of the line. It also flattened the code
            // the inner error had earned, which is what tells the CLI whether the
            // write started.
            run_handle_memory_mutation(&handle.ctx, "cli mutation", |ctx| {
                crate::core::cli_mutation::execute_context_mutation(ctx, mutation)
                    .map_err(|e| mcp_store_error("CLI mutation failed", e))
            })
            .await
        }
    }
}

/// Dispatch a tool call by method name. Returns a JSON value — callers are
/// responsible for the transport envelope.
///
/// Unknown methods return an `McpError`; the JSON-RPC caller maps that into
/// a `-32601 Method not found` response.
pub async fn dispatch_call(
    tool_name: &str,
    params: Value,
    handle: Arc<RepoHandle>,
    dctx: &DispatchContext,
) -> Result<Value, McpError> {
    // Tool hooks fire around every agent tool call; `hook-events.jsonl`
    // already records them, and logging each one here would bury the calls
    // the debug log is for.
    let debug = (!matches!(tool_name, "hook.pre_tool_use" | "hook.post_tool_use"))
        .then(|| {
            crate::metrics::debug_log::DebugCall::start(
                "rpc",
                tool_name,
                || params.clone(),
                Some(&handle.root),
            )
        })
        .flatten();
    let operation = timing::Operation::from_rpc(tool_name, &params);
    let result = timing::measure(operation, dispatch_tool(tool_name, params, handle, dctx)).await;
    if let Some(call) = debug {
        match &result {
            Ok(value) => call.finish(None, |event| {
                crate::metrics::debug_log::fill_from_result(event, value);
            }),
            Err(error) => call.finish(Some(error.message.to_string()), |_| {}),
        }
    }
    result
}

async fn dispatch_tool(
    tool_name: &str,
    params: Value,
    handle: Arc<RepoHandle>,
    dctx: &DispatchContext,
) -> Result<Value, McpError> {
    struct Encounter<'a>(&'a RepoHandle, &'a DispatchContext, bool);
    impl Drop for Encounter<'_> {
        fn drop(&mut self) {
            if self.1.background.is_none() {
                schedule_daemon_embedding_encounter(self.0);
            } else if self.2 {
                self.1
                    .spawn_background(settle_deferred_writes(Arc::as_ptr(&self.0.ctx) as usize));
            }
        }
    }
    let _encounter = Encounter(&handle, dctx, tool_name != "hook.user_prompt_submit");
    match tool_name {
        "external.upsert" | "external.delete" | "external.list" => {
            let request = crate::store::external::Request::parse(tool_name, params)
                .map_err(|error| McpError::invalid_params(error, None))?;
            if request.is_write() {
                ensure_handle_context(&handle).await?;
                return run_handle_memory_mutation(&handle.ctx, tool_name, |ctx| {
                    request
                        .execute(&ctx.conn)
                        .map_err(|e| mcp_store_error(tool_name, e))
                })
                .await;
            }
            let mut store = hook_store(&handle).await?;
            let mut slot = store.slot();
            let outcome = crate::core::run_guarded_read(&mut slot, tool_name, |ctx| {
                request.execute(&ctx.conn)
            });
            outcome
                .ok_or_else(|| mcp_error("Database not initialized"))?
                .map_err(|error| mcp_store_error(tool_name, error))
        }
        "cli.mutate" => {
            let mutation: CliMutation = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("cli.mutate: invalid params: {e}")))?;
            let result = cli_mutate_impl(&handle, mutation).await?;
            timing::begin(Phase::Encode);
            serde_json::to_value(result)
                .map_err(|e| mcp_error(format!("cli.mutate: encode result: {e}")))
        }
        "status" => {
            let text = status_impl(&handle).await?;
            let tokens = count_tokens(&text);
            dctx.metrics.record_status(tokens);
            dctx.record_persistent_call(&handle, "status", tokens, 1, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens }))
        }
        "memory_delete" => {
            let request: MemoryDeleteParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("memory_delete: invalid params: {e}")))?;
            let text = memory_delete_impl(&handle, &request.id, request.dry_run).await?;
            let tokens = count_tokens(&text);
            dctx.record_persistent_call(&handle, "memory_delete", tokens, 1, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens }))
        }
        "memory_confirm" => {
            let request: MemoryConfirmParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("memory_confirm: invalid params: {e}")))?;
            let text = memory_confirm_impl(&handle, &request.id, &request.outcome).await?;
            let tokens = count_tokens(&text);
            dctx.record_persistent_call(&handle, "memory_confirm", tokens, 1, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens }))
        }
        "memory_write" => {
            let dry_run = params
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let entry: MemoryWriteBatchEntry = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("memory_write: invalid params: {e}")))?;
            let session = session_provenance(dctx);
            let text = memory_write_impl(&handle, &entry, session.as_deref(), dry_run).await?;
            let tokens = count_tokens(&text);
            dctx.record_persistent_call(&handle, "memory_write", tokens, 1, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens }))
        }
        "memory_write_batch" => {
            let dry_run = params
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let entries_value = params
                .get("entries")
                .cloned()
                .ok_or_else(|| mcp_error("memory_write_batch: missing 'entries'"))?;
            let entries: Vec<MemoryWriteBatchEntry> = serde_json::from_value(entries_value)
                .map_err(|e| mcp_error(format!("memory_write_batch: invalid 'entries': {e}")))?;
            let session = session_provenance(dctx);
            let (text, count) =
                memory_write_batch_impl(&handle, &entries, session.as_deref(), dry_run).await?;
            let tokens = count_tokens(&text);
            dctx.record_persistent_call(&handle, "memory_write_batch", tokens, count, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens, "count": count }))
        }
        "search" => {
            let sp: SearchParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("search: invalid params: {e}")))?;
            // The same parser as the MCP server, not a second reading of the
            // string. This path already holds the handle for the root it was
            // called with and has no registry behind it, so it can serve a
            // single absolute path — which is what the hook socket always sends
            // — and nothing that needs the map or a fan-out.
            match RootSelector::parse(sp.root.as_deref()).map_err(mcp_error)? {
                RootSelector::Default => {}
                RootSelector::List(ref terms)
                    if terms.len() == 1 && matches!(terms[0], RootTerm::Path(_)) => {}
                _ => {
                    return Err(mcp_error(
                        "Only a single absolute root is supported here (no registry handle): \
                         a repo name or a cross-repo selector needs the MCP server. \
                         Run `mdkb cheatsheet` for the root grammar.",
                    ));
                }
            }
            let (text, count) = search_impl(&handle, &sp).await?;
            let tokens = count_tokens(&text);
            dctx.metrics.record_search(tokens, count);
            dctx.record_persistent_call(&handle, "search", tokens, count, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens, "count": count }))
        }
        "get" => {
            let gp: GetParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("get: invalid params: {e}")))?;
            let (text, count, truncated) = get_impl(&handle, &gp).await?;
            let tokens = count_tokens(&text);
            dctx.metrics.record_get(tokens);
            dctx.record_persistent_call(&handle, "get", tokens, count, truncated)
                .await;
            Ok(json!({ "text": text, "tokens": tokens, "count": count, "truncated": truncated }))
        }
        "memory_list" => {
            let request: MemoryListParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("memory_list: invalid params: {e}")))?;
            let (text, count) = memory_list_impl(&handle, request.limit, &request.sort).await?;
            let tokens = count_tokens(&text);
            dctx.metrics.record_search(tokens, count);
            dctx.record_persistent_call(&handle, "memory_list", tokens, count, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens, "count": count }))
        }
        "update" => {
            // No params at all is the common case (`update` with no arguments),
            // and `null` does not deserialize into a struct even when every
            // field has a default.
            let request: UpdateRequest = if params.is_null() {
                UpdateRequest::default()
            } else {
                serde_json::from_value(params)
                    .map_err(|e| mcp_invalid(format!("update: invalid params: {e}")))?
            };
            let outcome = update_impl(&handle, &request).await?;
            let text = render_update_outcome(&outcome);
            let tokens = count_tokens(&text);
            dctx.metrics.record_update(tokens);
            dctx.record_persistent_call(&handle, "update", tokens, 1, false)
                .await;
            // `text` for the callers that print a summary, `outcome` for the
            // routed CLI, which has `--format` and renders the numbers itself.
            Ok(json!({ "text": text, "tokens": tokens, "outcome": outcome }))
        }
        "code_graph" => {
            let cp: CodeGraphParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("code_graph: invalid params: {e}")))?;
            let out = code_graph_impl(&handle, &cp).await?;
            let tokens = count_tokens(&out.text);
            dctx.record_persistent_call(&handle, "code_graph", tokens, 1, false)
                .await;
            // `text` for the agents that read the prose, `symbols` for the
            // programmatic clients that need locations — same shape as
            // `symbols_in_file`, so neither side parses the other's output.
            let symbols: Vec<Value> = out.symbols.iter().map(symbol_to_json).collect();
            Ok(json!({ "text": out.text, "tokens": tokens, "symbols": symbols }))
        }
        "graph" => {
            let gp: GraphParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("graph: invalid params: {e}")))?;
            let text = graph_impl(&handle, &gp).await?;
            let tokens = count_tokens(&text);
            dctx.record_persistent_call(&handle, "graph", tokens, 1, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens }))
        }
        "symbols_in_file" => {
            let sp: SymbolsInFileParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("symbols_in_file: invalid params: {e}")))?;
            let text = symbols_in_file_impl(&handle, &sp).await?;
            let tokens = count_tokens(&text);
            dctx.record_persistent_call(&handle, "symbols_in_file", tokens, 1, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens }))
        }
        "symbol_at_position" => {
            let sp: SymbolAtPositionParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("symbol_at_position: invalid params: {e}")))?;
            let text = symbol_at_position_impl(&handle, &sp).await?;
            let tokens = count_tokens(&text);
            dctx.record_persistent_call(&handle, "symbol_at_position", tokens, 1, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens }))
        }
        "code_find" => {
            let cp: CodeFindParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("code_find: invalid params: {e}")))?;
            let text = code_find_impl(&handle, &cp).await?;
            let tokens = count_tokens(&text);
            dctx.record_persistent_call(&handle, "code_find", tokens, 1, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens }))
        }
        "usage" => {
            let up: UsageParams = serde_json::from_value(params)
                .map_err(|e| mcp_invalid(format!("usage: invalid params: {e}")))?;
            let session_id = dctx.session_id.load(Ordering::Relaxed);
            let text = usage_impl(&handle, &up, session_id).await?;
            let tokens = count_tokens(&text);
            dctx.record_persistent_call(&handle, "usage", tokens, 1, false)
                .await;
            Ok(json!({ "text": text, "tokens": tokens }))
        }
        "hook.session_start" => {
            let key = hook_session_key(&handle, &params);
            dctx.reset_hook_session(&key);
            let t0 = std::time::Instant::now();
            let session_cwd = hook_session_cwd(&params, &handle.root);
            let (outcome, phases) =
                hook_session_start_timed(&handle, session_cwd.as_deref(), Some(dctx)).await;
            let ms = t0.elapsed().as_millis() as u64;
            let label = outcome.label();
            let reason = outcome.reason().map(str::to_string);
            let result = outcome.into_value();
            let payload = HookPayload::single(&result, "session_start");
            let root = handle.root.clone();
            let budget = handle.config.hooks.latency_budget_ms;
            tokio::task::spawn_blocking(move || {
                log_hook_event_with_phases(
                    root,
                    "session_start",
                    label,
                    reason.as_deref(),
                    &phases,
                    payload.as_ref(),
                    ms,
                    budget,
                );
            });
            if dctx.background.is_some() {
                // Snapshot warmup can answer before the writable slot opens.
                // The one-shot caller joins this after emitting its response.
                let telemetry_handle = Arc::clone(&handle);
                let event = tool_name
                    .strip_prefix("hook.")
                    .unwrap_or(tool_name)
                    .to_string();
                dctx.spawn_background(async move {
                    if let Err(error) = ensure_handle_context(&telemetry_handle).await {
                        tracing::warn!("hook telemetry context failed to open: {error}");
                        return;
                    }
                    let guard = Arc::clone(&telemetry_handle.ctx).lock_owned().await;
                    write_hook_call(guard, SlotOpener::of(&telemetry_handle), event).await;
                });
            } else {
                record_hook_call(&handle, tool_name).await;
            }
            Ok(result)
        }
        "hook.user_prompt_submit" => {
            let prompt = params
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let key = hook_session_key(&handle, &params);
            let session = event_session(&params);
            let t0 = std::time::Instant::now();
            let mut shadow = None;
            let mut payload_parts = Vec::new();
            let mut phases = PhaseTimings::new();
            let run = hook_user_prompt_submit_impl_timed(
                &handle,
                prompt,
                &session,
                Some((dctx, key)),
                &mut shadow,
                &mut payload_parts,
                &mut phases,
            );
            // Recall is a hint and the prompt is not: past the deadline the
            // hook answers with nothing. Dropping the future releases the
            // store lock; `phases` keeps what the run reached.
            let deadline = handle.config.hooks.user_prompt_submit_deadline_ms;
            let exit_deadline = (deadline != 0).then(|| {
                tokio::time::Instant::from_std(t0) + std::time::Duration::from_millis(deadline)
            });
            let (result, timed_out) = if deadline == 0 {
                (run.await, false)
            } else {
                match run_until_deadline(&handle.root, deadline, run).await {
                    Some(result) => (result, false),
                    None => (json!({}), true),
                }
            };
            timing::begin(Phase::Remainder);
            if timed_out {
                timing::deadline();
            }
            let payload = HookPayload::from_parts(&result, payload_parts);
            let ms = t0.elapsed().as_millis() as u64;
            let outcome = if timed_out {
                "deadline"
            } else if result == json!({}) {
                "skipped"
            } else {
                "fired"
            };
            let root = handle.root.clone();
            let budget = handle.config.hooks.latency_budget_ms;
            tokio::task::spawn_blocking(move || match shadow {
                Some(shadow) => {
                    // A cut shadow run retains its observation and deadline timings.
                    log_hook_event_with_shadow(
                        root,
                        "user_prompt_submit",
                        if timed_out { "deadline" } else { "shadow" },
                        &shadow,
                        timed_out.then_some(&phases),
                        payload.as_ref(),
                        ms,
                        budget,
                    );
                }
                None => log_hook_event_with_phases(
                    root,
                    "user_prompt_submit",
                    outcome,
                    None,
                    &phases,
                    payload.as_ref(),
                    ms,
                    budget,
                ),
            });
            // Counts and recall ledger rows share the same drain. The daemon
            // keeps it running; a one-shot joins only within the prompt budget.
            write_behind_slot(SlotOpener::of(&handle), "hook telemetry", |ctx| {
                let sid = stats::find_or_create_agent_session(&ctx.conn, "hooks")?;
                stats::record_call(&ctx.conn, sid, "user_prompt_submit", 0, 0, false)
            });
            if dctx.background.is_some() {
                dctx.spawn_background(settle_prompt_writes(
                    Arc::as_ptr(&handle.ctx) as usize,
                    exit_deadline,
                ));
            }
            Ok(result)
        }
        "hook.post_tool_use" => {
            let t0 = std::time::Instant::now();
            let result = hook_post_tool_use_impl(&handle, &params).await;
            let ms = t0.elapsed().as_millis() as u64;
            // `queued` is bookkeeping between this arm and the reindex channel,
            // not a field of the hook envelope: an edit that only enqueues must
            // leave stdout empty. What does have to survive is the prior's
            // `hookSpecificOutput` — it was built, and `record_injection`
            // already counted it as shown, so returning `{}` here taught the
            // store to believe in an injection the model never saw.
            let mut result = result;
            if let Some(object) = result.as_object_mut() {
                object.remove("queued");
            }
            // Judged on the payload the host actually receives, and therefore
            // AFTER the strip. A plain edit with no prior returns
            // `{"queued": true}`, which is not empty, so every Write and Edit
            // in a session wrote `fired` to `hook-events.jsonl` while stdout
            // was empty — telemetry claiming an injection nobody saw, which is
            // the failure this counter exists to detect.
            let outcome = if result == json!({}) {
                "skipped"
            } else {
                "fired"
            };
            let root = handle.root.clone();
            let budget = handle.config.hooks.latency_budget_ms;
            let payload = HookPayload::single(&result, "prior");
            tokio::task::spawn_blocking(move || {
                log_hook_event_full(
                    root,
                    "post_tool_use",
                    outcome,
                    None,
                    None,
                    payload.as_ref(),
                    ms,
                    budget,
                );
            });
            record_hook_call(&handle, tool_name).await;
            Ok(result)
        }
        "hook.pre_tool_use" => {
            let t0 = std::time::Instant::now();
            let (result, payload) = hook_pre_tool_use_with_payload(&handle, &params).await;
            let ms = t0.elapsed().as_millis() as u64;
            // "mdkb_invocation" is the conversion signal: a Bash command that
            // actually runs mdkb. Tracking it against "fired" measures whether
            // the redirect suggestions land. (A fire produces a non-empty result;
            // an mdkb call produces none, so the checks don't overlap.)
            let outcome = if result != json!({}) {
                "fired"
            } else if params.get("tool_name").and_then(|v| v.as_str()) == Some("Bash")
                && params
                    .get("tool_input")
                    .and_then(|t| t.get("command"))
                    .and_then(|v| v.as_str())
                    .is_some_and(is_mdkb_invocation)
            {
                "mdkb_invocation"
            } else {
                "skipped"
            };
            let root = handle.root.clone();
            let budget = handle.config.hooks.latency_budget_ms;
            tokio::task::spawn_blocking(move || {
                log_hook_event_full(
                    root,
                    "pre_tool_use",
                    outcome,
                    None,
                    None,
                    payload.as_ref(),
                    ms,
                    budget,
                );
            });
            record_hook_call(&handle, tool_name).await;
            Ok(result)
        }
        "hook.stop" => {
            let key = hook_session_key(&handle, &params);
            // Returns immediately; distillation is detached inside hook_stop_impl.
            let result = hook_stop_impl(Arc::clone(&handle), &params, dctx);
            dctx.reset_hook_session(&key);
            let outcome = if result == json!({}) {
                "skipped"
            } else {
                "fired"
            };
            let root = handle.root.clone();
            let budget = handle.config.hooks.latency_budget_ms;
            tokio::task::spawn_blocking(move || log_hook_event(root, "stop", outcome, 0, budget));
            record_hook_call(&handle, tool_name).await;
            Ok(result)
        }
        other => Err(McpError {
            code: ErrorCode::METHOD_NOT_FOUND,
            message: format!("unknown tool: {other}").into(),
            data: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::test_support::{Stub, StubArgv, StubStdin};
    use tempfile::TempDir;
    use tokio::sync::Mutex;

    #[test]
    fn fit_warmup_lines_respects_token_budget() {
        let lines = vec![
            "alpha beta gamma".to_string(),
            "delta epsilon zeta".to_string(),
            "eta theta iota".to_string(),
        ];
        // Budget 0: the first line still emits (over-budget single line beats empty).
        assert_eq!(fit_warmup_lines(&lines, 0), vec![lines[0].clone()]);
        // Ample budget: every line emits.
        assert_eq!(fit_warmup_lines(&lines, 10_000), lines);
        // Empty input: empty output.
        assert_eq!(fit_warmup_lines(&[], 100), [] as [String; 0]);
        // Budget = exactly the first line's tokens: the second would exceed → stop at one.
        let t0 = crate::metrics::tokens::count_tokens(&lines[0]);
        assert_eq!(fit_warmup_lines(&lines, t0), vec![lines[0].clone()]);
    }

    // ── Session cwd: the only signal of WHICH project a session is in ────────

    #[test]
    fn hook_session_cwd_accepts_a_directory_under_the_store_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let project = root.join("lattice");
        std::fs::create_dir_all(&project).unwrap();

        let params = json!({"cwd": project.display().to_string()});
        assert_eq!(hook_session_cwd(&params, &root), Some(project));
    }

    #[test]
    fn hook_session_cwd_accepts_the_store_root_itself() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();

        let params = json!({"cwd": root.display().to_string()});
        assert_eq!(hook_session_cwd(&params, &root), Some(root));
    }

    #[test]
    fn hook_session_cwd_rejects_a_path_outside_the_store_root() {
        let tmp = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();

        // Client-supplied: a cwd pointing anywhere else must not be trusted.
        let params = json!({"cwd": other.path().display().to_string()});
        assert_eq!(hook_session_cwd(&params, &root), None);
    }

    #[test]
    fn hook_session_cwd_rejects_relative_and_missing_values() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();

        assert_eq!(hook_session_cwd(&json!({"cwd": "lattice"}), &root), None);
        assert_eq!(hook_session_cwd(&json!({"cwd": ""}), &root), None);
        assert_eq!(hook_session_cwd(&json!({"cwd": 7}), &root), None);
        // No cwd at all — an older hook client — degrades to unscoped.
        assert_eq!(hook_session_cwd(&json!({}), &root), None);
    }

    #[test]
    fn hook_session_cwd_rejects_a_traversal_that_escapes_the_root() {
        let tmp = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();

        let escape = format!("{}/../{}", root.display(), {
            let o = other.path().canonicalize().unwrap();
            o.file_name().unwrap().to_string_lossy().to_string()
        });
        // Both TempDirs live in the same parent, so `root/../<other>` resolves
        // outside the store: canonicalization must catch it, not the raw prefix.
        assert_eq!(hook_session_cwd(&json!({"cwd": escape}), &root), None);
    }

    // ── Project scope token: which of a store's many projects is in play ─────

    /// Registered collection names, as `project_scope_token` receives them.
    fn collections(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn scope_token_resolves_the_segment_below_root_when_a_collection_matches() {
        let root = std::path::Path::new("/store");
        let known = collections(&["lattice", "riscosity"]);

        // Directly below the root, and arbitrarily deep inside it: both resolve
        // to the project segment, never to a deeper directory name.
        assert_eq!(
            project_scope_token(root, Some(std::path::Path::new("/store/lattice")), &known),
            Some("lattice".to_string())
        );
        assert_eq!(
            project_scope_token(
                root,
                Some(std::path::Path::new("/store/lattice/src/otr")),
                &known
            ),
            Some("lattice".to_string())
        );
    }

    #[test]
    fn scope_token_matches_a_collection_name_case_insensitively() {
        let root = std::path::Path::new("/store");
        let known = collections(&["Lattice"]);

        // The token is normalized to lowercase so tag matching has one form.
        assert_eq!(
            project_scope_token(root, Some(std::path::Path::new("/store/LATTICE")), &known),
            Some("lattice".to_string())
        );
    }

    #[test]
    fn scope_token_is_none_when_there_is_no_project_to_scope_to() {
        let root = std::path::Path::new("/store");
        let known = collections(&["lattice"]);

        // At the store root there is no segment below it — the session is
        // working on the store itself, so warmup stays global.
        assert_eq!(
            project_scope_token(root, Some(std::path::Path::new("/store")), &known),
            None
        );
        // A folder with no registered collection is not a project.
        assert_eq!(
            project_scope_token(root, Some(std::path::Path::new("/store/scratch")), &known),
            None
        );
        // Outside the root entirely (defence in depth — the caller already
        // validated this) and no cwd at all: both unscoped.
        assert_eq!(
            project_scope_token(
                root,
                Some(std::path::Path::new("/elsewhere/lattice")),
                &known
            ),
            None
        );
        assert_eq!(project_scope_token(root, None, &known), None);
        // No collections registered at all: nothing can match.
        assert_eq!(
            project_scope_token(root, Some(std::path::Path::new("/store/lattice")), &[]),
            None
        );
    }

    #[test]
    fn scope_token_tags_decide_in_scope_case_insensitively() {
        use crate::store::memory::{EntryType, SourceType};
        let now = 1_000_000_000;
        let mut entry = warmup_entry(
            "e1",
            EntryType::Topic,
            "body",
            SourceType::UserStatement,
            1,
            0,
            now,
        );

        entry.tags = vec!["Lattice".to_string(), "otr".to_string()];
        assert!(entry_in_scope(&entry, "lattice"));
        assert!(!entry_in_scope(&entry, "riscosity"));

        // Cross-cutting entries carry no project tag: out of scope, never dropped.
        entry.tags = vec!["writing-style".to_string()];
        assert!(!entry_in_scope(&entry, "lattice"));

        entry.tags = vec![];
        assert!(!entry_in_scope(&entry, "lattice"));
    }

    // Read actual telemetry rows: cancellation must not strand or reorder them.
    fn critic_r4_sessions(handle: &RepoHandle) -> Vec<String> {
        let guard = handle.ctx.try_lock().unwrap();
        let ctx = guard.as_ref().unwrap();
        ctx.conn
            .prepare("SELECT session FROM recall_prompts ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<String>, _>>()
            .unwrap()
    }

    async fn critic_r4_wait_for_sessions(handle: &RepoHandle, count: usize) -> Vec<String> {
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if let Ok(guard) = handle.ctx.try_lock() {
                    let ctx = guard.as_ref().unwrap();
                    let rows: i64 = ctx
                        .conn
                        .query_row("SELECT COUNT(*) FROM recall_prompts", [], |r| r.get(0))
                        .unwrap();
                    if rows == count as i64 {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        // A failed case must not leave address-keyed state for another test.
        if result.is_err() {
            deferred_writes().remove(&(Arc::as_ptr(&handle.ctx) as usize));
        }
        critic_r4_sessions(handle)
    }

    /// Catches: a waiter cancelled before its first poll never constructs its
    /// guard, permanently stranding the old and all subsequent telemetry rows.
    #[test]
    fn critic_r4_unpolled_waiter_shutdown_does_not_strand_recall_rows() {
        let tmp = TempDir::new().unwrap();
        let handle = handle_at(tmp.path().to_path_buf(), |_| {});
        *handle.ctx.try_lock().unwrap() = Some(Context::init(tmp.path()).unwrap());
        let held = Arc::clone(&handle.ctx).try_lock_owned().unwrap();
        let doomed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // record_recall queues without yielding; a current-thread runtime cannot
        // poll the spawned waiter until this top-level future yields or returns.
        doomed.block_on(async {
            record_recall(&handle, "before-poll", RecallMode::Automatic, 0.5, vec![]);
        });
        drop(doomed);
        let later = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let sessions = later.block_on(async {
            record_recall(
                &handle,
                "after-shutdown",
                RecallMode::Automatic,
                0.5,
                vec![],
            );
            drop(held);
            critic_r4_wait_for_sessions(&handle, 2).await
        });
        assert_eq!(
            sessions,
            ["before-poll", "after-shutdown"],
            "unpolled waiter cancellation swallowed recall rows"
        );
    }

    /// Catches: the cancellation guard only covers a normally suspended waiter,
    /// leaving a panicked waiter owning the queue and swallowing later rows.
    #[test]
    fn critic_r4_panicked_waiter_does_not_strand_recall_rows() {
        let tmp = TempDir::new().unwrap();
        let handle = handle_at(tmp.path().to_path_buf(), |_| {});
        *handle.ctx.try_lock().unwrap() = Some(Context::init(tmp.path()).unwrap());
        let held = Arc::clone(&handle.ctx).try_lock_owned().unwrap();
        handle.doc_reindex_active.store(true, Ordering::Relaxed);
        // Exercise a real waiter panic: Tokio sleep on a runtime without timers.
        let doomed = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        doomed.block_on(async {
            record_recall(&handle, "before-panic", RecallMode::Automatic, 0.5, vec![]);
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
        });
        drop(doomed);
        handle.doc_reindex_active.store(false, Ordering::Relaxed);
        let later = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let sessions = later.block_on(async {
            record_recall(&handle, "after-panic", RecallMode::Automatic, 0.5, vec![]);
            drop(held);
            critic_r4_wait_for_sessions(&handle, 2).await
        });
        assert_eq!(sessions, ["before-panic", "after-panic"]);
    }

    /// Catches: runtime shutdown during a blocking drain lets a cancelled
    /// predecessor erase its successor queue, or shared handles reorder rows.
    #[test]
    fn critic_r4_shared_slot_shutdown_mid_drain_preserves_successor_rows() {
        let tmp = TempDir::new().unwrap();
        let handle = handle_at(tmp.path().to_path_buf(), |_| {});
        *handle.ctx.try_lock().unwrap() = Some(Context::init(tmp.path()).unwrap());
        let shared = RepoHandle::from_shared(
            handle.root.clone(),
            Arc::clone(&handle.ctx),
            Arc::clone(&handle.code_index),
            handle.config.clone(),
            vec![],
            Arc::clone(&handle.doc_reindex_active),
            Arc::clone(&handle.code_reindex_active),
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let doomed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        doomed.block_on(async {
            write_behind_slot(SlotOpener::of(&handle), "critic mid-drain", move |ctx| {
                started_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                crate::store::recall_ledger::record_prompt(
                    &ctx.conn,
                    &crate::store::recall_ledger::RecallPrompt {
                        session: "in-flight".into(),
                        mode: "automatic",
                        floor: 0.5,
                        candidate_floor: 0.4,
                    },
                    &[],
                    30,
                    chrono::Utc::now().timestamp(),
                )
                .map(|_| ())
            });
            tokio::time::timeout(std::time::Duration::from_secs(3), started_rx)
                .await
                .unwrap()
                .unwrap();
        });
        // Running spawn_blocking work survives shutdown; the async waiter does not.
        doomed.shutdown_timeout(std::time::Duration::ZERO);
        let later = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let sessions = later.block_on(async {
            record_recall(
                &shared,
                "shared-successor",
                RecallMode::Automatic,
                0.5,
                vec![],
            );
            tokio::task::yield_now().await;
            record_recall(
                &handle,
                "original-successor",
                RecallMode::Automatic,
                0.5,
                vec![],
            );
            release_tx.send(()).unwrap();
            critic_r4_wait_for_sessions(&handle, 3).await
        });
        assert_eq!(
            sessions,
            ["in-flight", "shared-successor", "original-successor"]
        );
    }

    /// Deadline of every test handle that does not set one: far above any
    /// loaded-box recall.
    const CONTENT_TEST_DEADLINE_MS: u64 = 60_000;

    /// Point regeneration children at the built `mdkb` binary: a lib test's own
    /// executable is the test harness, which rejects `embed --reembed`. The
    /// binary sits beside `deps/` in the target directory; it exists only after
    /// `cargo build --bin mdkb` (a plain `cargo nextest run` builds it). Tests
    /// that regenerate call `require_embed_worker` to fail with that hint.
    fn use_built_mdkb_as_embed_worker() {
        static WORKER: std::sync::Once = std::sync::Once::new();
        WORKER.call_once(|| {
            let exe = std::env::current_exe().unwrap();
            let bin = exe
                .parent()
                .and_then(|deps| deps.parent())
                .map(|dir| dir.join(format!("mdkb{}", std::env::consts::EXE_SUFFIX)));
            if let Some(bin) = bin.filter(|b| b.is_file()) {
                // SAFETY: runs once, before any regeneration child reads it.
                unsafe { std::env::set_var(EMBED_WORKER_ENV, bin) };
            }
        });
    }

    fn require_embed_worker() {
        assert!(
            std::env::var_os(EMBED_WORKER_ENV).is_some(),
            "no built mdkb binary beside the test executable: run `cargo build --bin mdkb` first"
        );
    }

    /// The one `RepoHandle::from_shared` in these tests.
    ///
    /// Every handle a test builds differs only in its root and in a line or
    /// two of config, so the seven-argument constructor lives here once and
    /// the callers say what is different about theirs.
    fn handle_at(root: std::path::PathBuf, tweak: impl FnOnce(&mut Config)) -> Arc<RepoHandle> {
        use_built_mdkb_as_embed_worker();
        std::fs::create_dir_all(root.join(".mdkb")).unwrap();
        let mut config = Config::default();
        // Tests that check what a prompt returns must not inherit the
        // production deadline: a loaded box cuts a cold store and the answer
        // is empty (story 208). A test about the deadline sets its own below.
        config.hooks.user_prompt_submit_deadline_ms = CONTENT_TEST_DEADLINE_MS;
        tweak(&mut config);
        let handle = RepoHandle::from_shared(
            root,
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            config,
            Vec::new(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        Arc::new(handle)
    }

    /// A handle rooted at `tmp`, with the config the caller asks for.
    fn make_handle_with(tmp: &TempDir, tweak: impl FnOnce(&mut Config)) -> Arc<RepoHandle> {
        handle_at(tmp.path().to_path_buf(), tweak)
    }

    /// A second handle over the same store and root as `handle`, with its own
    /// config: the way a test changes the deadline between two prompts, since a
    /// handle's config is fixed once built.
    fn handle_sharing_store_of(
        handle: &RepoHandle,
        tweak: impl FnOnce(&mut Config),
    ) -> Arc<RepoHandle> {
        let mut config = handle.config.clone();
        config.hooks.user_prompt_submit_deadline_ms = CONTENT_TEST_DEADLINE_MS;
        tweak(&mut config);
        let shared = RepoHandle::from_shared(
            handle.root.clone(),
            Arc::clone(&handle.ctx),
            Arc::clone(&handle.code_index),
            config,
            handle.code_ignore_patterns.clone(),
            Arc::clone(&handle.doc_reindex_active),
            Arc::clone(&handle.code_reindex_active),
        );
        Arc::new(shared)
    }

    /// A handle rooted at `tmp/name` — a store nested under another one, which
    /// is how the ancestor-isolation tests build their child repo.
    fn nested_handle(
        tmp: &TempDir,
        name: &str,
        tweak: impl FnOnce(&mut Config),
    ) -> Arc<RepoHandle> {
        handle_at(tmp.path().join(name), tweak)
    }

    fn make_handle(tmp: &TempDir) -> Arc<RepoHandle> {
        // Recall tests exercise the injection mechanics, not the sigil gate; the
        // gate now defaults off; pin it so prompts stay un-prefixed regardless.
        // The gate itself is covered by `require_sigil_gates_injection_*`.
        make_handle_with(tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
        })
    }

    #[tokio::test]
    async fn memory_mutation_releases_corrupt_context_for_next_open() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle)
            .await
            .expect("initialize context");

        let error = {
            run_handle_memory_mutation(&handle.ctx, "corruption regression test", |ctx| {
                ctx.conn
                    .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                    .expect("checkpoint before truncation");
                let len = std::fs::metadata(&ctx.db_path).unwrap().len();
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&ctx.db_path)
                    .unwrap();
                file.set_len(len / 2).unwrap();
                Ok(())
            })
            .await
            .expect_err("fresh-connection verification must detect the torn file")
        };

        assert!(error.message.contains("connection was closed"), "{error:?}");
        assert!(
            handle.ctx.lock().await.is_none(),
            "corruption must release the connection and live lock"
        );

        ensure_handle_context(&handle)
            .await
            .expect("next open quarantines and rebuilds");
        assert!(handle.ctx.lock().await.is_some());
        assert!(
            std::fs::read_dir(tmp.path().join(".mdkb"))
                .unwrap()
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().contains(".corrupt-")),
            "the released generation must be quarantined on the next open"
        );
    }

    /// Build a warmup candidate entry with controllable type/content/age.
    fn warmup_entry(
        id: &str,
        ty: crate::store::memory::EntryType,
        content: &str,
        source_type: crate::store::memory::SourceType,
        access_count: u64,
        age_days: i64,
        now: i64,
    ) -> crate::store::memory::MemoryEntry {
        let ts = now - age_days * 86_400;
        crate::store::memory::MemoryEntry {
            triggers: Vec::new(),
            id: id.to_string(),
            title: format!("Title {id}"),
            content: content.to_string(),
            entry_type: ty,
            tags: vec!["t".to_string()],
            status: crate::store::memory::EntryStatus::Active,
            created_at: ts,
            updated_at: ts,
            superseded_by: None,
            access_count,
            last_accessed: None,
            source_path: None,
            confirmations: 0,
            corrections: 0,
            last_confirmed_at: None,
            last_refuted_at: None,
            source_type,
            expires_at: None,
            due_at: None,
        }
    }

    #[test]
    fn rank_confidence_floor_excludes_low_signal_entries() {
        use crate::store::memory::{EntryType, SourceType};
        let now = 1_000_000_000;
        let entries = vec![
            // Fresh user_statement → confidence ~0.425 ≥ 0.25 → kept.
            warmup_entry(
                "fresh",
                EntryType::Topic,
                "c",
                SourceType::UserStatement,
                0,
                0,
                now,
            ),
            // Old inference (~40 days) → confidence < 0.25 → dropped.
            warmup_entry(
                "stale",
                EntryType::Prior,
                "c",
                SourceType::Inference,
                0,
                40,
                now,
            ),
        ];
        let ranked = rank_warmup_entries(entries, 10, 0.25, now, None);
        let ids: Vec<&str> = ranked.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(&"fresh"));
        assert!(
            !ids.contains(&"stale"),
            "low-confidence entry excluded: {ids:?}"
        );
    }

    /// Catches dropping the higher-ranked variant instead of the later one, a
    /// distinct item, or an item that has no stored vector.
    #[test]
    fn translation_variants_keep_the_first_of_a_pair_and_every_distinct_item() {
        let vectors = std::collections::HashMap::from([
            (1, vec![1.0, 0.0]),
            (2, vec![0.6, 0.8]),
            (3, vec![0.99, 0.141]),
        ]);
        let mut items = vec![1, 2, 3, 4];
        drop_translation_variants(&mut items, |i| i, &vectors, 0.91);
        assert_eq!(items, [1, 2, 4]);
    }

    /// Build a warmup entry tagged for `project` (empty = cross-cutting).
    fn tagged_entry(
        id: &str,
        project: &str,
        access_count: u64,
        now: i64,
    ) -> crate::store::memory::MemoryEntry {
        use crate::store::memory::{EntryType, SourceType};
        let mut e = warmup_entry(
            id,
            EntryType::Topic,
            "content",
            SourceType::UserStatement,
            access_count,
            0,
            now,
        );
        e.tags = if project.is_empty() {
            vec![]
        } else {
            vec![project.to_string()]
        };
        e
    }

    #[test]
    fn rank_warmup_promotes_in_scope_entries_over_hotter_out_of_scope_ones() {
        let now = 1_000_000_000;
        let entries = vec![
            tagged_entry("riscosity-hot", "riscosity", 99, now),
            tagged_entry("lattice-cold", "lattice", 1, now),
        ];

        let ranked = rank_warmup_entries(entries, 10, 0.0, now, Some("lattice"));
        let ids: Vec<&str> = ranked.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["lattice-cold", "riscosity-hot"],
            "the project in play outranks the globally hottest entry: {ids:?}"
        );
    }

    #[test]
    fn rank_warmup_keeps_out_of_scope_entries_so_cross_cutting_knowledge_survives() {
        let now = 1_000_000_000;
        let entries = vec![
            tagged_entry("riscosity-hot", "riscosity", 99, now),
            // No project tag: browser rules, writing style — must reach every project.
            tagged_entry("cross-cutting", "", 50, now),
            tagged_entry("lattice-cold", "lattice", 1, now),
        ];

        let ranked = rank_warmup_entries(entries, 10, 0.0, now, Some("lattice"));
        let ids: Vec<&str> = ranked.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["lattice-cold", "riscosity-hot", "cross-cutting"],
            "scoping is a bias, not a filter — everything is still emitted: {ids:?}"
        );
    }

    #[test]
    fn rank_warmup_reserved_prior_slot_survives_scoping() {
        use crate::store::memory::{EntryType, SourceType};
        let now = 1_000_000_000;
        let mut entries: Vec<_> = (0..4)
            .map(|i| tagged_entry(&format!("lattice-{i}"), "lattice", 100 - i as u64, now))
            .collect();
        // A curated prior nobody has read yet: it must still claim the last slot.
        let mut prior = warmup_entry(
            "curated-prior",
            EntryType::Prior,
            "content",
            SourceType::UserStatement,
            0,
            0,
            now,
        );
        prior.confirmations = 10;
        prior.tags = vec!["riscosity".to_string()];
        entries.push(prior);

        let ranked = rank_warmup_entries(entries, 3, 0.0, now, Some("lattice"));
        let ids: Vec<&str> = ranked.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(
            ids.last(),
            Some(&"curated-prior"),
            "the reserved curated-prior slot is untouched by scoping: {ids:?}"
        );
    }

    #[test]
    fn rank_warmup_unscoped_ordering_is_the_pre_scoping_ordering() {
        let now = 1_000_000_000;
        let build = || {
            vec![
                tagged_entry("riscosity-hot", "riscosity", 99, now),
                tagged_entry("cross-cutting", "", 50, now),
                tagged_entry("lattice-cold", "lattice", 1, now),
            ]
        };

        let ranked = rank_warmup_entries(build(), 10, 0.0, now, None);
        let ids: Vec<&str> = ranked.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["riscosity-hot", "cross-cutting", "lattice-cold"],
            "with no scope the sort key stays access_count DESC: {ids:?}"
        );

        // A scope token nothing is tagged with must not perturb that order either.
        let ranked = rank_warmup_entries(build(), 10, 0.0, now, Some("evoke"));
        let ids: Vec<&str> = ranked.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["riscosity-hot", "cross-cutting", "lattice-cold"]);
    }

    // REALITY: consumers read real SQLite state through dispatch while a real
    // OS writer lock is held; release must persist the queued mutation and all
    // accounting. Native filesystem locking is exercised, not mocked.
    // Catches: a warm/cold opener or queued writer retaining the serving slot
    // while waiting for admission, or accounting being discarded on contention.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn admission_waiters_allow_reads_and_eventually_persist_warm_and_cold() {
        for cold in [false, true] {
            let tmp = TempDir::new().unwrap();
            let handle = make_handle(&tmp);
            ensure_handle_context(&handle).await.unwrap();
            let (db, sid) = {
                let slot = handle.ctx.lock().await;
                let ctx = slot.as_ref().unwrap();
                ctx.conn.execute_batch("INSERT INTO memory_entries(id,title,content,entry_type,tags,status,created_at,updated_at) VALUES('accounted','Accounting','persisted read','topic','[]','active',0,0)").unwrap();
                (
                    ctx.db_path.clone(),
                    stats::create_session(&ctx.conn).unwrap(),
                )
            };
            if cold {
                *handle.ctx.lock().await = None;
            }
            let writer =
                crate::store::mutation_lock::acquire_writer(&db, "held migration").unwrap();
            let dctx = make_dctx();
            dctx.session_id.store(sid, Ordering::Relaxed);
            let mutation_handle = Arc::clone(&handle);
            let mutation = tokio::spawn(async move {
                dispatch_call("memory_write", json!({"id":"queued", "title":"Queued", "content":"required write", "entry_type":"topic"}), mutation_handle, &make_dctx()).await
            });
            // Exercise the actual cold opener and deferred drain as well as
            // required memory mutation admission.
            warm_slot_in_background(&handle);
            record_hook_call(&handle, "hook.stop").await;
            dctx.record_persistent_call(&handle, "get", 7, 1, false)
                .await;
            let read = async {
                if cold {
                    let result = dispatch_call(
                        "hook.session_start",
                        json!({"session_id":"cold-admission"}),
                        Arc::clone(&handle),
                        &make_dctx(),
                    )
                    .await
                    .unwrap();
                    assert!(
                        result.to_string().contains("Accounting"),
                        "cold hook lost its readable memory: {result}"
                    );
                    assert!(
                        handle.ctx.try_lock().is_ok(),
                        "cold opener retained the slot while waiting for admission"
                    );
                } else {
                    let result = dispatch_call(
                        "get",
                        json!({"id":"accounted"}),
                        Arc::clone(&handle),
                        &make_dctx(),
                    )
                    .await
                    .unwrap();
                    assert!(result.to_string().contains("persisted read"));
                    assert!(
                        result.to_string().contains("Accessed: 1 times"),
                        "get must include its own access while accounting waits: {result}"
                    );
                    let batch = dispatch_call(
                        "get",
                        json!({"id":"accounted,accounted"}),
                        Arc::clone(&handle),
                        &make_dctx(),
                    )
                    .await
                    .unwrap();
                    assert!(batch.to_string().contains("persisted read"));
                }
            };
            let read_result = tokio::time::timeout(std::time::Duration::from_secs(10), read).await;
            drop(writer);
            read_result.expect("read waited for writer admission");
            mutation.await.unwrap().unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let slot = handle.ctx.lock().await;
                    let conn = &slot.as_ref().unwrap().conn;
                    let calls: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM call_log WHERE tool_name IN ('stop','get')",
                            [],
                            |r| r.get(0),
                        )
                        .unwrap();
                    let accesses: i64 = conn
                        .query_row(
                            "SELECT access_count FROM memory_entries WHERE id='accounted'",
                            [],
                            |r| r.get(0),
                        )
                        .unwrap();
                    assert!(
                        memory::get_entry_without_tracking(conn, "queued")
                            .unwrap()
                            .is_some()
                    );
                    if calls == 2 && (cold || accesses == 3) {
                        break;
                    }
                    drop(slot);
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("queued accounting did not persist");
        }
    }

    // Catches: the cold get/search routes waiting for writable initialization
    // behind a rebuild, although their WAL snapshot is already readable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cold_get_and_search_read_before_writer_releases() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "cold-readable").await;
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        *handle.ctx.lock().await = None;
        let writer = crate::store::mutation_lock::acquire_writer(&db, "held migration").unwrap();
        let read = async {
            let get = dispatch_call(
                "get",
                json!({"id":"cold-readable"}),
                handle.clone(),
                &make_dctx(),
            )
            .await
            .unwrap();
            assert!(get.to_string().contains("recall_gate_fixture"), "{get}");
            let search = dispatch_call(
                "search",
                json!({"query":"recall_gate_fixture", "scope":"memory"}),
                handle.clone(),
                &make_dctx(),
            )
            .await
            .unwrap();
            assert!(search.to_string().contains("cold-readable"), "{search}");
            for (method, params, expected) in [
                ("status", json!({}), "Index Status"),
                ("memory_list", json!({}), "cold-readable"),
                (
                    "graph",
                    json!({"entity":"cold-readable", "scope":"memory"}),
                    "cold-readable",
                ),
                (
                    "memory_delete",
                    json!({"id":"cold-readable", "dry_run":true}),
                    "would delete",
                ),
                ("usage", json!({"session_only":false}), "lifetime"),
                ("external.list", json!({"source":"test-cold"}), "documents"),
            ] {
                let result = dispatch_call(method, params, handle.clone(), &make_dctx())
                    .await
                    .unwrap();
                assert!(result.to_string().contains(expected), "{method}: {result}");
            }
            assert!(handle.ctx.try_lock().unwrap().is_none());
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), read).await;
        drop(writer);
        result.expect("cold lexical consumers waited for writer release");
        ensure_handle_context(&handle).await.unwrap();
        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
        let slot = handle.ctx.lock().await;
        assert!(
            memory::get_entry_without_tracking(&slot.as_ref().unwrap().conn, "cold-readable")
                .unwrap()
                .is_some(),
            "dry run removed source memory"
        );
        assert_eq!(
            slot.as_ref()
                .unwrap()
                .conn
                .query_row(
                    "SELECT access_count FROM memory_entries WHERE id='cold-readable'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
    }

    // Catches: the initializing flag being checked only after writer admission.
    #[tokio::test]
    async fn initializing_slot_refuses_before_writer_admission() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        *handle.ctx.lock().await = None;
        let writer = crate::store::mutation_lock::acquire_writer(&db, "initial indexing").unwrap();
        handle.doc_reindex_active.store(true, Ordering::Release);
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            ensure_handle_context(&handle),
        )
        .await;
        drop(writer);
        assert!(
            result
                .expect("initializing opener waited for writer")
                .unwrap_err()
                .message
                .contains("initializing")
        );
        assert!(handle.ctx.lock().await.is_none());
    }

    // Catches: authoritative prior/trigger accounting blocking a prompt/tool
    // during rebuilding, or an omitted line being certified as delivered.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn contended_injections_omit_then_retry_atomically() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_promoted_prior(
            &handle,
            "prompt",
            r#"{"prompt_contains":"admission"}"#,
            "Prompt lesson.",
        )
        .await;
        seed_promoted_prior(&handle, "pre_tool", r#"{"tool":"Bash"}"#, "Tool lesson.").await;
        seed_trigger_memory(
            &handle,
            "try-rule",
            "Try admission.",
            r#"[{"prompt_contains":"admission"},{"tool":"Bash"}]"#,
        )
        .await;
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        let writer = crate::store::mutation_lock::acquire_writer(&db, "held migration").unwrap();
        let dctx = make_dctx();
        let dedup = (&dctx, "try-session".to_string());
        let input = json!({"command":"ls"});
        let prompt = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            prompt_prior_block(&handle, "admission", "try-session", Some(&dedup)),
        )
        .await;
        let tool = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            tool_prior_block(&handle, "Bash", &input, false, None, "try-session", 2048),
        )
        .await;
        let slot = handle.ctx.lock().await;
        let recorded: i64 = slot
            .as_ref()
            .unwrap()
            .conn
            .query_row("SELECT COUNT(*) FROM prior_injections", [], |r| r.get(0))
            .unwrap();
        drop(slot);
        drop(writer);
        assert!(
            prompt
                .expect("prompt injection waited for writer")
                .is_none()
        );
        assert!(tool.expect("tool injection waited for writer").is_none());
        assert_eq!(recorded, 0, "omitted prior was recorded as delivered");
        assert_eq!(recorded_trigger_injections(&handle).await, 0);
        let prompt = prompt_prior_block(&handle, "admission", "try-session", Some(&dedup))
            .await
            .unwrap();
        assert!(
            prompt.contains("Prompt lesson.") && prompt.contains("try-rule"),
            "{prompt}"
        );
        assert!(
            prompt_prior_block(&handle, "admission", "try-session", Some(&dedup))
                .await
                .is_none()
        );
        let tool = tool_prior_block(&handle, "Bash", &input, false, None, "try-session", 2048)
            .await
            .unwrap();
        assert!(tool.contains("Tool lesson."), "{tool}");
        assert!(
            tool_prior_block(&handle, "Bash", &input, false, None, "try-session", 2048)
                .await
                .is_none()
        );
        assert_eq!(recorded_trigger_injections(&handle).await, 1);
    }

    // Catches: a joined one-shot non-prompt hook returning while its existing
    // deferred accounting task can be abandoned on runtime shutdown.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn joined_non_prompt_settles_deferred_accounting() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        let writer = crate::store::mutation_lock::acquire_writer(&db, "held migration").unwrap();
        let mut dctx = make_dctx();
        dctx.background = Some(Arc::new(StdMutex::new(Vec::new())));
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            dispatch_call(
                "hook.pre_tool_use",
                json!({"tool_name":"Bash", "tool_input":{"command":"ls"}}),
                handle.clone(),
                &dctx,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let join = tokio::spawn(async move {
            dctx.join_background().await;
        });
        let mut join = join;
        let prematurely_done =
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut join)
                .await
                .is_ok();
        drop(writer);
        assert!(
            !prematurely_done,
            "one-shot join ignored its deferred telemetry"
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), join)
            .await
            .unwrap()
            .unwrap();
        let slot = handle.ctx.lock().await;
        let calls: i64 = slot
            .as_ref()
            .unwrap()
            .conn
            .query_row(
                "SELECT COUNT(*) FROM call_log WHERE tool_name='pre_tool_use'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(calls, 1);
    }

    // Catches: ordinary short writer/deferred-accounting contention silently
    // losing a matching prior even though its authoritative write can finish.
    #[tokio::test(start_paused = true)]
    async fn short_admission_wait_delivers_and_outer_deadline_cancels() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_promoted_prior(
            &handle,
            "prompt",
            r#"{"prompt_contains":"short-writer"}"#,
            "Short writer lesson.",
        )
        .await;
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        let writer =
            crate::store::mutation_lock::acquire_writer(&db, "ordinary accounting").unwrap();
        record_hook_call(&handle, "hook.pre_tool_use").await;
        let prior_handle = handle.clone();
        let prior = tokio::spawn(async move {
            prompt_prior_block(&prior_handle, "short-writer", "short-session", None).await
        });
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_millis(10)).await;
        assert!(
            !prior.is_finished(),
            "control did not encounter the held real writer"
        );
        drop(writer);
        tokio::time::advance(std::time::Duration::from_millis(10)).await;
        // Actual SQLite/deferred work finishes on the blocking pool. Keep the
        // virtual admission budget fixed while waiting for real I/O, rather
        // than making the oracle depend on machine scheduling under load.
        let key = Arc::as_ptr(&handle.ctx) as usize;
        wait_until_blocking("ordinary deferred telemetry drained", || {
            !deferred_writes().contains_key(&key)
        })
        .await;
        tokio::time::advance(std::time::Duration::from_millis(10)).await;
        wait_until_blocking("short admission delivered", || prior.is_finished()).await;
        assert!(
            prior
                .await
                .unwrap()
                .unwrap()
                .contains("Short writer lesson.")
        );
        let conn = rusqlite::Connection::open(&db).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM prior_injections WHERE session='short-session'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        let writer =
            crate::store::mutation_lock::acquire_writer(&db, "beyond enclosing deadline").unwrap();
        let cut = tokio::time::timeout(
            std::time::Duration::from_millis(5),
            prompt_prior_block(&handle, "short-writer", "cut-session", None),
        )
        .await;
        assert!(cut.is_err(), "outer deadline did not cancel admission");
        assert!(
            handle.ctx.try_lock().is_ok(),
            "cancelled admission retained slot"
        );
        drop(writer);
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM prior_injections WHERE session='cut-session'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
    }

    // Catches: a durable tool/session row becoming an unintended persistent
    // prompt dedup gate, or session_start failing to reset prompt-only dedup.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn prompt_priors_reset_and_ignore_existing_tool_record() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let id = seed_promoted_prior_with_signature(
            &handle,
            "prompt",
            r#"{"prompt_contains":"reset-prior"}"#,
            "Resettable lesson.",
            None,
        )
        .await;
        let params = json!({"session_id":"same-session"});
        let dctx = make_dctx();
        let key = hook_session_key(&handle, &params);
        {
            let slot = handle.ctx.lock().await;
            assert!(
                crate::store::priors::record_tool_injection_once(
                    &slot.as_ref().unwrap().conn,
                    &id,
                    "same-session",
                    chrono::Utc::now().timestamp()
                )
                .unwrap()
            );
        }
        let dedup = (&dctx, key.clone());
        let first = prompt_prior_block(&handle, "reset-prior", "same-session", Some(&dedup))
            .await
            .unwrap();
        assert!(first.contains("Resettable lesson."));
        assert!(
            prompt_prior_block(&handle, "reset-prior", "same-session", Some(&dedup))
                .await
                .is_none()
        );
        dispatch_call("hook.session_start", params, handle.clone(), &dctx)
            .await
            .unwrap();
        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
        settle_background_slot_users(&handle).await;
        let after_reset = prompt_prior_block(&handle, "reset-prior", "same-session", Some(&dedup))
            .await
            .unwrap();
        assert!(after_reset.contains("Resettable lesson."));
        let slot = handle.ctx.lock().await;
        let conn = &slot.as_ref().unwrap().conn;
        assert_eq!(
            conn.query_row(
                "SELECT injected_count FROM prior_clusters WHERE id=?1",
                [&id],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            3
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM prior_injections WHERE cluster_id=?1",
                [&id],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    // Catches: startup beginning after the drain's first flag check, while
    // admission is pending, dropping the queued batch on the cold-open error.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn initialization_flip_preserves_required_deferred_row() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        *handle.ctx.lock().await = None;
        let writer =
            crate::store::mutation_lock::acquire_writer(&db, "before initialization").unwrap();
        write_behind_slot(
            SlotOpener::of(&handle),
            "required row during startup",
            |ctx| {
                ctx.conn.execute("INSERT INTO memory_entries(id,title,content,entry_type,tags,status,created_at,updated_at) VALUES('retained-startup','Retained','required row','topic','[]','active',0,0)", [])?;
                Ok(())
            },
        );
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        handle.doc_reindex_active.store(true, Ordering::Release);
        drop(writer);
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        let key = Arc::as_ptr(&handle.ctx) as usize;
        assert!(
            deferred_writes().contains_key(&key),
            "initialization discarded queued row"
        );
        assert!(handle.ctx.try_lock().unwrap().is_none());
        handle.doc_reindex_active.store(false, Ordering::Release);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            settle_deferred_writes(key),
        )
        .await
        .unwrap();
        let conn = rusqlite::Connection::open(db).unwrap();
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM memory_entries WHERE id='retained-startup'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }

    // Catches: every cold read retaining a writer poller throughout a rebuild,
    // so expired encounters unexpectedly open the slot after the writer exits.
    #[tokio::test(start_paused = true)]
    async fn cold_warmers_expire_and_next_encounter_can_warm() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "warm-next").await;
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        *handle.ctx.lock().await = None;
        let writer = crate::store::mutation_lock::acquire_writer(&db, "held rebuild").unwrap();
        for _ in 0..8 {
            let (body, count) = memory_list_impl(&handle, 10, "recent").await.unwrap();
            assert_eq!(count, 1);
            assert!(body.contains("warm-next"));
        }
        // Let every spawned warmer reach its admission wait before advancing
        // the shared clock. No queue/task registry is needed in production.
        for _ in 0..9 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(std::time::Duration::from_millis(60)).await;
        for _ in 0..9 {
            tokio::task::yield_now().await;
        }
        assert!(handle.ctx.try_lock().unwrap().is_none());
        drop(writer);
        tokio::time::advance(std::time::Duration::from_millis(100)).await;
        settle_blocking().await;
        assert!(
            handle.ctx.try_lock().unwrap().is_none(),
            "expired warmer opened after release"
        );
        let (body, count) = memory_list_impl(&handle, 10, "recent").await.unwrap();
        assert_eq!(count, 1);
        assert!(body.contains("warm-next"));
        wait_until_blocking("fresh encounter warmed the slot", || {
            handle.ctx.try_lock().is_ok_and(|slot| slot.is_some())
        })
        .await;
    }

    // Catches: recording one injection then awaiting another admission, so an
    // enclosing deadline can discard all output with a ghost delivered record.
    #[tokio::test(start_paused = true)]
    async fn multiline_admission_cancellation_and_records_agree() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_trigger_memory(
            &handle,
            "multi-trigger",
            "Multiline memory.",
            r#"[{"prompt_contains":"multi-event"},{"tool":"Bash"}]"#,
        )
        .await;
        seed_promoted_prior(
            &handle,
            "prompt",
            r#"{"prompt_contains":"multi-event"}"#,
            "Prompt multiline.",
        )
        .await;
        seed_promoted_prior(&handle, "pre_tool", r#"{"tool":"Bash"}"#, "Tool multiline.").await;
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        let writer =
            crate::store::mutation_lock::acquire_writer(&db, "deadline before block admission")
                .unwrap();
        let input = json!({"command":"ls"});
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(5),
                prompt_prior_block(&handle, "multi-event", "multi-prompt", None)
            )
            .await
            .is_err()
        );
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(5),
                tool_prior_block(&handle, "Bash", &input, false, None, "multi-tool", 2048)
            )
            .await
            .is_err()
        );
        drop(writer);
        assert_eq!(recorded_trigger_injections(&handle).await, 0);
        {
            let slot = handle.ctx.lock().await;
            assert_eq!(
                slot.as_ref()
                    .unwrap()
                    .conn
                    .query_row("SELECT COUNT(*) FROM prior_injections", [], |r| r
                        .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
        let prompt = prompt_prior_block(&handle, "multi-event", "multi-prompt", None)
            .await
            .unwrap();
        let tool = tool_prior_block(&handle, "Bash", &input, false, None, "multi-tool", 2048)
            .await
            .unwrap();
        for (body, prior) in [(&prompt, "Prompt multiline."), (&tool, "Tool multiline.")] {
            assert_eq!(
                body.matches("mdkb memory [multi-trigger]").count(),
                1,
                "{body}"
            );
            assert_eq!(body.matches("mdkb prior [").count(), 1, "{body}");
            assert!(body.contains(prior), "{body}");
        }
        assert_eq!(recorded_trigger_injections(&handle).await, 2);
        let slot = handle.ctx.lock().await;
        assert_eq!(slot.as_ref().unwrap().conn.query_row("SELECT COUNT(*) FROM prior_injections WHERE session IN ('multi-prompt','multi-tool')", [], |r|r.get::<_,i64>(0)).unwrap(), 2);
    }

    // Catches: making the lock sidecar directory before open bypasses init,
    // leaving a first writable encounter without config or memory projection.
    #[tokio::test]
    async fn admitted_cold_open_initializes_the_complete_store_layout() {
        let tmp = TempDir::new().unwrap();
        let handle =
            RepoHandle::open(tmp.path(), &crate::daemon::config::DaemonConfig::default()).unwrap();
        ensure_handle_context(&handle).await.unwrap();
        for path in [
            ".mdkb/config.toml",
            ".mdkb/.gitignore",
            ".mdkb/memory/entries",
            ".mdkb/memory/archive",
        ] {
            assert!(tmp.path().join(path).exists(), "cold open omitted {path}");
        }
    }

    async fn migration_fixture(tmp: &TempDir) -> Arc<RepoHandle> {
        let handle = make_handle(tmp);
        ensure_handle_context(&handle).await.unwrap();
        let slot = handle.ctx.lock().await;
        let ctx = slot.as_ref().unwrap();
        ctx.conn.execute_batch("INSERT INTO collections(name,path,pattern,created_at,updated_at) VALUES('notes','.','*.md',0,0); INSERT INTO content(hash,body,created_at) VALUES('hash','sqlite recovery instructions',0); INSERT INTO documents(id,collection,relative_path,hash,file_modified_at,indexed_at) VALUES(1,'notes','recovery.md','hash',0,0)").unwrap();
        crate::store::vectors::store_embedding(
            &ctx.conn,
            1,
            &[0.25; 384],
            crate::llm::embeddings::Model::MiniLm.identity(),
        )
        .unwrap();
        std::fs::write(&ctx.config_path, "[embedding]\nmodel='granite107m'\n").unwrap();
        drop(slot);
        handle
    }

    // Catches: removing process-wide serialization lets a second store finish
    // its failing migration while the first migration is still admitted.
    // The observer reports actual worker entry, not the flag before spawning.
    // Catches: an Ok backfill with a still-pending row immediately reopening
    // and rebuilding on every encounter. Real inference and a SQLite trigger
    // make a row refuse its persisted embedding without stubbing the model.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires cached MiniLM weights"]
    async fn incomplete_backfill_uses_retry_memo() {
        let tmp = TempDir::new().unwrap();
        use_built_mdkb_as_embed_worker();
        require_embed_worker();
        let handle = migration_fixture(&tmp).await;
        std::fs::write(
            handle.root.join(".mdkb/config.toml"),
            "[embedding]\nmodel='minilm'\n",
        )
        .unwrap();
        {
            let slot = handle.ctx.lock().await;
            slot.as_ref().unwrap().conn.execute_batch("INSERT INTO memory_entries(id,title,content,entry_type,tags,status,created_at,updated_at) VALUES('poison','Retry','poison row','topic','[]','active',0,0); CREATE TRIGGER refuse_embedding AFTER INSERT ON memory_embeddings BEGIN DELETE FROM memory_embeddings WHERE memory_rowid=NEW.memory_rowid; END;").unwrap();
        }
        assert_eq!(
            spawn_embedding_backfill(handle.clone())
                .unwrap()
                .await
                .unwrap(),
            1
        );
        let slot = handle.ctx.lock().await;
        assert_eq!(
            memory::count_pending_embeddings(&slot.as_ref().unwrap().conn).unwrap(),
            1
        );
        drop(slot);
        assert!(!handle.backfill_in_flight.load(Ordering::Acquire));
        for _ in 0..3 {
            assert!(
                spawn_embedding_backfill(handle.clone()).is_none(),
                "incomplete success escaped backoff"
            );
        }
        // An actual same-config later attempt still gets a chance to repair.
        tokio::time::sleep(std::time::Duration::from_secs(31)).await;
        handle
            .ctx
            .lock()
            .await
            .as_ref()
            .unwrap()
            .conn
            .execute_batch("DROP TRIGGER refuse_embedding")
            .unwrap();
        assert_eq!(
            spawn_embedding_backfill(handle.clone())
                .unwrap()
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            memory::count_pending_embeddings(&handle.ctx.lock().await.as_ref().unwrap().conn)
                .unwrap(),
            0
        );
        assert!(handle.embedding_retry.lock().unwrap().is_none());
    }

    // Catches: cancellation before the worker starts leaving an expired retry
    // deadline, so repeated same-config encounters schedule again immediately.
    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_unpolled_embedding_job_preserves_retry_suppression() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let config_path = handle.root.join(".mdkb/config.toml");

        // No await between spawn and abort: the current-thread runtime cannot
        // poll the generation worker before cancellation is requested.
        let job = spawn_embedding_backfill(handle.clone()).unwrap();
        job.abort();
        assert!(job.await.unwrap_err().is_cancelled());
        for _ in 0..3 {
            assert!(
                spawn_embedding_backfill(handle.clone()).is_none(),
                "cancelled job allowed an immediate same-config retry"
            );
        }

        let mut config = std::fs::read_to_string(&config_path).unwrap();
        config.push_str("\n# Changed configuration permits a new attempt.\n");
        std::fs::write(config_path, config).unwrap();
        let changed = spawn_embedding_backfill(handle.clone())
            .expect("a real config change must bypass the cancelled attempt's suppression");
        changed.abort();
        assert!(changed.await.unwrap_err().is_cancelled());
        assert!(
            spawn_embedding_backfill(handle).is_none(),
            "the changed-config cancelled attempt also needs retry suppression"
        );
    }

    // Catches: unwind releasing the flight without recording retry suppression,
    // or removing the healthy marker before any generation write happened.
    /// Regeneration runs in a child `mdkb`; this test harness is not one. Use the
    /// binary cargo builds beside it (`target/<profile>/mdkb`).
    fn use_built_worker() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let exe = std::env::current_exe().unwrap();
            let worker = exe.parent().unwrap().parent().unwrap().join("mdkb");
            assert!(
                worker.is_file(),
                "build the binary first: cargo build --bin mdkb"
            );
            // SAFETY: set once, before any regeneration child reads it.
            unsafe { std::env::set_var(EMBED_WORKER_ENV, worker) };
        });
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires cached Granite weights"]
    async fn panicked_worker_backs_off_without_invalidating_health() {
        use_built_worker();
        let tmp = TempDir::new().unwrap();
        let handle = migration_fixture(&tmp).await;
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        crate::store::heal::verify_and_mark_unadmitted(&db).unwrap();
        let marker = std::path::PathBuf::from(format!("{}.integrity-ok", db.display()));
        let before = std::fs::metadata(&marker).unwrap().modified().unwrap();
        MIGRATION_STARTED.lock().unwrap().insert(
            handle.root.clone(),
            Box::new(|| panic!("isolated worker panic")),
        );
        assert_eq!(
            spawn_embedding_backfill(handle.clone())
                .unwrap()
                .await
                .unwrap(),
            0
        );
        assert!(!handle.backfill_in_flight.load(Ordering::Acquire));
        assert!(spawn_embedding_backfill(handle.clone()).is_none());
        assert_eq!(
            std::fs::metadata(marker).unwrap().modified().unwrap(),
            before
        );
        let slot = handle.ctx.lock().await;
        assert!(
            crate::store::vectors::identity_status(&slot.as_ref().unwrap().conn)
                .unwrap()
                .pending_model
                .is_none()
        );
    }

    // Catches: a changed code archive retaining its old facade when the fresh
    // postwrite database probe fails. The probe sees a real damaged isolated DB.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires cached Granite and MiniLM weights"]
    async fn archive_refresh_survives_postwrite_probe_error() {
        use_built_worker();
        use crate::code::semantic::SemanticSearch;
        use crate::llm::embeddings::Model;
        let tmp = TempDir::new().unwrap();
        let handle = migration_fixture(&tmp).await;
        std::fs::write(
            handle.root.join(".mdkb/config.toml"),
            "[embedding]\nmodel='minilm'\n",
        )
        .unwrap();
        let facade = IndexFacade::create(&handle.root.join(".mdkb/code.sqlite")).unwrap();
        let file = facade
            .db()
            .insert_file(
                "recovery.rs",
                "recovery.rs",
                "hash",
                Some("rust"),
                None,
                None,
            )
            .unwrap();
        let symbol = facade
            .db()
            .insert_symbol(
                "recovery",
                "function",
                file,
                "recovery.rs",
                0,
                None,
                None,
                None,
                0,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        SemanticSearch::reembed_at(
            handle.root.join(".mdkb/vectors.bin"),
            Model::MiniLm,
            &[(symbol as u32, "function recovery".into())],
        )
        .unwrap();
        assert_eq!(
            facade.semantic_search("recovery", 5, -1.0).unwrap().len(),
            1
        );
        *handle.code_index.lock().await = Some(facade);
        std::fs::write(
            handle.root.join(".mdkb/config.toml"),
            "[embedding]\nmodel='granite107m'\n",
        )
        .unwrap();
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        MIGRATION_BEFORE_VERIFY.lock().unwrap().insert(
            handle.root.clone(),
            Box::new(move || {
                std::fs::write(db, b"damaged during postwrite verification").unwrap();
            }),
        );
        assert_eq!(
            spawn_embedding_backfill(handle.clone())
                .unwrap()
                .await
                .unwrap(),
            0
        );
        assert!(
            !crate::code::semantic::identity_status(
                &handle.root.join(".mdkb/vectors.bin"),
                Model::Granite107M
            )
            .stale,
            "archive never actually changed"
        );
        assert!(
            handle.embedding_retry.lock().unwrap().is_some(),
            "probe error was not observed"
        );
        assert!(
            handle.code_index.lock().await.is_none(),
            "old facade survived failed verification"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires cached Granite weights"]
    async fn automatic_migrations_serialize_actual_workers_across_stores() {
        use_built_worker();
        let first_tmp = TempDir::new().unwrap();
        let first = migration_fixture(&first_tmp).await;
        let second_tmp = TempDir::new().unwrap();
        let second = migration_fixture(&second_tmp).await;
        std::fs::write(second.root.join(".mdkb/vectors.bin"), b"orphan").unwrap();
        let db = first.ctx.lock().await.as_ref().unwrap().db_path.clone();
        let writer =
            crate::store::mutation_lock::acquire_writer(&db, "hold first migration").unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        MIGRATION_STARTED.lock().unwrap().insert(
            first.root.clone(),
            Box::new(move || {
                let _ = entered_tx.send(());
            }),
        );
        let first_task = spawn_embedding_backfill(first.clone()).unwrap();
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap()
        })
        .await
        .unwrap();
        let (second_done_tx, second_done_rx) = std::sync::mpsc::channel();
        let release = std::thread::spawn(move || {
            let overlapped = second_done_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .is_ok();
            drop(writer);
            overlapped
        });
        let second_task = spawn_embedding_backfill(second.clone()).unwrap();
        assert_eq!(second_task.await.unwrap(), 0);
        let _ = second_done_tx.send(());
        assert!(
            !release.join().unwrap(),
            "second worker completed before the first released admission"
        );
        assert_eq!(first_task.await.unwrap(), 1);
        let slot = first.ctx.lock().await;
        assert_eq!(
            crate::store::vectors::identity_status(&slot.as_ref().unwrap().conn)
                .unwrap()
                .current_model
                .as_deref(),
            Some(crate::llm::embeddings::Model::Granite107M.identity())
        );
    }

    // Catches: the worker certifying its captured encoder after config changed
    // during its real writer-admission wait; a changed config must retry now.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires cached Granite weights"]
    async fn automatic_migration_config_change_during_worker_refuses_wrong_generation() {
        use_built_worker();
        let tmp = TempDir::new().unwrap();
        let handle = migration_fixture(&tmp).await;
        let db = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        let writer =
            crate::store::mutation_lock::acquire_writer(&db, "hold migration for config edit")
                .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        MIGRATION_STARTED.lock().unwrap().insert(
            handle.root.clone(),
            Box::new(move || {
                let _ = entered_tx.send(());
            }),
        );
        let task = spawn_embedding_backfill(handle.clone()).unwrap();
        tokio::task::spawn_blocking(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap()
        })
        .await
        .unwrap();
        std::fs::write(
            handle.root.join(".mdkb/config.toml"),
            "[embedding]\nmodel='minilm'\n",
        )
        .unwrap();
        drop(writer);
        assert_eq!(task.await.unwrap(), 0);
        let slot = handle.ctx.lock().await;
        let conn = &slot.as_ref().unwrap().conn;
        let state = crate::store::vectors::identity_status(conn).unwrap();
        assert_eq!(
            state.current_model.as_deref(),
            Some(crate::llm::embeddings::Model::MiniLm.identity())
        );
        assert!(state.pending_model.is_none());
        assert_eq!(
            crate::store::vectors::get_embedding(conn, 1)
                .unwrap()
                .unwrap(),
            vec![0.25; 384]
        );
        drop(slot);
        // A different invalid selection bypasses the just-recorded failure
        // memo, proving immediate eligibility without starting inference.
        std::fs::write(
            handle.root.join(".mdkb/config.toml"),
            "[embedding]\nmodel='granite107m'\n# changed\n",
        )
        .unwrap();
        std::fs::write(handle.root.join(".mdkb/vectors.bin"), b"orphan").unwrap();
        assert_eq!(spawn_embedding_backfill(handle).unwrap().await.unwrap(), 0);
    }

    fn make_dctx() -> DispatchContext {
        DispatchContext {
            metrics: Arc::new(UsageMetrics::new()),
            session_id: Arc::new(AtomicI64::new(0)),
            persistent_call_count: Arc::new(AtomicU64::new(0)),
            optimize_interval_calls: 200,
            hook_dedup: Arc::new(StdMutex::new(Default::default())),
            background: None,
        }
    }

    #[tokio::test]
    async fn cli_mutate_dispatch_returns_the_typed_result() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let result = dispatch_call(
            "cli.mutate",
            json!({
                "command": "memory_add",
                "id": "typed-route",
                "title": "Typed route",
                "entry_type": "topic",
                "tags": null,
                "content": "written by daemon dispatch",
                "source_path": null,
                "ttl": null,
                "due_in": null,
                "source_type": null
            }),
            Arc::clone(&handle),
            &make_dctx(),
        )
        .await
        .expect("cli mutation dispatch");
        assert_eq!(result["result"], "memory_added");

        let context = handle.ctx.lock().await;
        let entry = crate::store::memory::get_entry_without_tracking(
            &context.as_ref().unwrap().conn,
            "typed-route",
        )
        .unwrap();
        assert!(entry.is_some());
    }

    fn additional_context(result: &Value) -> &str {
        result
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    #[tokio::test]
    async fn status_impl_returns_body_for_empty_repo() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        let body = status_impl(&handle).await.expect("status impl");

        assert!(body.contains("## Index Status"), "body: {body}");
        assert!(body.contains("Documents:"), "body: {body}");
        assert!(body.contains("## Collections"), "body: {body}");
    }

    #[tokio::test]
    async fn dispatch_call_routes_status_to_impl() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let result = dispatch_call("status", Value::Null, handle, &dctx)
            .await
            .expect("dispatch");

        let text = result.get("text").and_then(Value::as_str).unwrap_or("");
        assert!(text.contains("## Index Status"), "result: {result}");
        assert!(
            result.get("tokens").and_then(Value::as_u64).unwrap_or(0) > 0,
            "tokens missing: {result}"
        );
    }

    /// A routed `update` must do what it was asked, not merely what it was
    /// named.
    ///
    /// The daemon used to take the method and discard the params: `--force` was
    /// parsed, sent and dropped, so a config change never reached the
    /// already-indexed documents, and `mdkb update --files one.md` reindexed
    /// the entire tree. Both printed a success summary, which is why neither
    /// was noticed.
    #[tokio::test]
    async fn update_honours_force_and_file_scoping() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.expect("init ctx");

        let docs = tmp.path().join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("a.md"), "# A\n\nalpha\n").unwrap();
        std::fs::write(docs.join("b.md"), "# B\n\nbeta\n").unwrap();
        {
            let ctx_guard = handle.ctx.lock().await;
            let ctx = ctx_guard.as_ref().unwrap();
            let now = chrono::Utc::now().timestamp();
            crate::store::collections::add_collection(
                &ctx.conn,
                &crate::domain::Collection {
                    name: "docs".to_string(),
                    path: "./docs".to_string(),
                    pattern: "**/*.md".to_string(),
                    source: "manual".to_string(),
                    created_at: now,
                    updated_at: now,
                },
            )
            .expect("register collection");
        }

        let first = update_impl(&handle, &UpdateRequest::default())
            .await
            .expect("initial update");
        assert_eq!(first.docs.added, 2, "both files must index: {first:?}");

        // Nothing changed on disk, so a plain re-run touches nothing...
        let plain = update_impl(&handle, &UpdateRequest::default())
            .await
            .expect("plain update");
        assert_eq!(plain.docs.updated, 0, "{plain:?}");
        assert_eq!(plain.docs.unchanged, 2, "{plain:?}");

        // ...but --force reindexes regardless of mtime, which is the whole
        // point of the flag: the change is in the config, not the files.
        let forced = update_impl(
            &handle,
            &UpdateRequest {
                files: Vec::new(),
                force: true,
            },
        )
        .await
        .expect("forced update");
        assert_eq!(
            forced.docs.updated, 2,
            "--force must reach handle_update_force: {forced:?}"
        );

        // And naming one file must touch exactly that file.
        let scoped = update_impl(
            &handle,
            &UpdateRequest {
                files: vec!["docs/a.md".to_string()],
                force: true,
            },
        )
        .await
        .expect("scoped update");
        assert_eq!(
            scoped.docs.updated, 1,
            "a targeted update must not reindex the whole tree: {scoped:?}"
        );
        assert!(
            scoped.sessions.is_none(),
            "a targeted update names files, and no session has a name to give: {scoped:?}"
        );
    }

    /// The routed CLI reads `outcome`; everything else reads `text`. Both must
    /// be there, and the numbers must be the ones the phases produced.
    #[tokio::test]
    async fn dispatch_call_update_returns_numbers_and_text() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let result = dispatch_call("update", json!({ "force": true }), handle, &dctx)
            .await
            .expect("dispatch");

        let outcome: UpdateOutcome =
            serde_json::from_value(result["outcome"].clone()).expect("outcome must deserialize");
        assert_eq!(outcome.docs.added, 0, "empty repo indexes nothing");
        assert!(
            result["text"]
                .as_str()
                .unwrap_or("")
                .contains("## Documents"),
            "the rendered summary must survive for the callers that print it: {result}"
        );
    }

    #[tokio::test]
    async fn dispatch_call_unknown_tool_is_method_not_found() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let err = dispatch_call("no_such_tool", Value::Null, handle, &dctx)
            .await
            .expect_err("must error");

        assert_eq!(err.code, ErrorCode::METHOD_NOT_FOUND);
    }

    /// Catches: embedding a peer silently removes lexical recall of a relevant
    /// newly inserted memory that is still awaiting its own embedding.
    #[tokio::test]
    #[ignore = "requires the production ONNX embedding model"]
    async fn critic_260_partial_embedding_preserves_pending_relevant_memory() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 0;
            config.hooks.recall_holdout_rate = 0.0;
            config.hooks.recall_limit = 10;
        });
        let prompt = "what do we know about the recall_gate_fixture topic content";
        seed_memory_entry(&handle, "pending-relevant-memory").await;
        seed_memory_entry(&handle, "embedded-relevant-memory").await;

        let before = hook_user_prompt_submit_impl(&handle, prompt).await;
        assert!(
            additional_context(&before).contains("pending-relevant-memory"),
            "lexical fallback must recall the named pending memory: {before}"
        );
        let embedding = crate::llm::get_cached_service()
            .expect("production embedding service")
            .embed_query("Some content about the topic: the recall_gate_fixture knob.")
            .expect("embed the real peer content");
        {
            let guard = handle.ctx.lock().await;
            memory::store_entry_embedding(
                &guard.as_ref().unwrap().conn,
                "embedded-relevant-memory",
                &embedding,
            )
            .expect("store the peer embedding");
        }
        let after = hook_user_prompt_submit_impl(&handle, prompt).await;
        let body = additional_context(&after);
        assert!(
            body.contains("embedded-relevant-memory"),
            "positive control: the embedded peer remains relevant: {body}"
        );
        assert!(
            body.contains("pending-relevant-memory"),
            "embedding a peer must not erase the pending memory's lexical fallback: {body}"
        );
    }

    /// Catches: a daemon-side same-model `embed --reembed` leaves the shared code
    /// facade serving the vectors it cached before the regeneration, so a symbol
    /// the repaired archive now holds stays absent from code search (R1).
    #[tokio::test]
    #[ignore = "requires the cached production ONNX embedding model"]
    async fn same_model_reembed_refreshes_daemon_code_search_cache() {
        let tmp = TempDir::new().unwrap();
        use_built_mdkb_as_embed_worker();
        require_embed_worker();
        std::fs::write(
            tmp.path().join("lib.rs"),
            "/// Parse the widget inventory ledger.\npub fn parse_widget_inventory() {}\n",
        )
        .unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.expect("init ctx");
        cli_mutate_impl(
            &handle,
            CliMutation::CodeIndex {
                paths: Vec::new(),
                force: false,
            },
        )
        .await
        .expect("index code");
        // The partial archive an interrupted regeneration leaves: same model, no vectors.
        crate::code::semantic::VectorStore::open_for_model(
            tmp.path().join(".mdkb/vectors.bin"),
            crate::llm::embeddings::Model::MiniLm,
        )
        .and_then(|store| store.clear())
        .expect("empty the archive");
        let hits = |guard: &Option<IndexFacade>| {
            guard
                .as_ref()
                .expect("code facade")
                .semantic_search("widget inventory ledger", 5, -1.0)
                .expect("semantic search")
                .into_iter()
                .map(|(symbol, _)| symbol.name.to_string())
                .collect::<Vec<_>>()
        };
        assert!(
            hits(&*handle.code_index.lock().await).is_empty(),
            "precondition: the daemon facade cached the empty archive"
        );

        cli_mutate_impl(
            &handle,
            CliMutation::Embed {
                reembed: true,
                collection: None,
            },
        )
        .await
        .expect("same-model regeneration");

        let index = acquire_handle_code_index(&handle)
            .await
            .expect("code index");
        let names = hits(&*index);
        assert!(
            names.iter().any(|name| name == "parse_widget_inventory"),
            "code search after regeneration must read the regenerated archive: {names:?}"
        );
    }

    async fn seed_memory_entry(handle: &RepoHandle, id: &str) {
        seed_memory_entry_titled(handle, id, &format!("Title for {id}")).await;
    }

    async fn seed_memory_entry_titled(handle: &RepoHandle, id: &str, title: &str) {
        ensure_handle_context(handle).await.expect("init ctx");
        let ctx_guard = handle.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let now = chrono::Utc::now().timestamp();
        let entry = crate::store::memory::MemoryEntry {
            triggers: Vec::new(),
            id: id.to_string(),
            title: title.to_string(),
            // The identifier is load-bearing, not decoration: memory recall
            // is gated absolutely, and with no embedding service under test
            // the only arm that can admit an entry is a strong lexical match.
            // Every prompt that expects this entry names `recall_gate_fixture`.
            content: "Some content about the topic: the recall_gate_fixture knob.".to_string(),
            entry_type: crate::store::memory::EntryType::Topic,
            tags: vec!["alpha".to_string()],
            status: crate::store::memory::EntryStatus::Active,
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
            source_type: crate::store::memory::SourceType::UserStatement,
            expires_at: None,
            due_at: None,
        };
        crate::store::memory::add_entry(&ctx.conn, &entry).expect("seed entry");
    }

    async fn seed_stale_entry(
        handle: &RepoHandle,
        id: &str,
        content: &str,
        entry_type: crate::store::memory::EntryType,
    ) {
        ensure_handle_context(handle).await.expect("init ctx");
        let ctx_guard = handle.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let now = chrono::Utc::now().timestamp();
        let entry = crate::store::memory::MemoryEntry {
            triggers: Vec::new(),
            id: id.to_string(),
            title: format!("Title for {id}"),
            content: content.to_string(),
            entry_type,
            tags: vec!["recall".to_string()],
            status: crate::store::memory::EntryStatus::Active,
            created_at: now - 175 * 86_400,
            updated_at: now - 175 * 86_400,
            superseded_by: None,
            access_count: 0,
            last_accessed: None,
            source_path: None,
            confirmations: 0,
            corrections: 0,
            last_confirmed_at: None,
            last_refuted_at: None,
            source_type: crate::store::memory::SourceType::UserStatement,
            expires_at: None,
            due_at: None,
        };
        assert!(
            entry_type.is_durable() || entry.confidence() < 0.07,
            "control: stale entry confidence should be about 0.06"
        );
        crate::store::memory::add_entry(&ctx.conn, &entry).expect("seed stale entry");
    }

    /// Story 087, criterion 6. The table was written down before the code.
    ///
    /// Four confirmation histories, with the confidence each produces and
    /// whether the entry may be injected unasked. `Topic` is durable so decay
    /// is 1.0, and `OfficialDocs` has authority 1.0, so confidence here IS the
    /// belief term — the numbers are the formula, not an artefact of the fixture.
    ///
    /// | history        | c  | r | belief = (1+c)/(2+c+3r) | last signal | injectable |
    /// |----------------|----|---|-------------------------|-------------|------------|
    /// | 0c/1r          |  0 | 1 | 1/5  = 0.2000           | refuted     | no         |
    /// | 3c/1r          |  3 | 1 | 4/8  = 0.5000           | refuted     | no         |
    /// | 20c/1r recent  | 20 | 1 | 21/25 = 0.8400          | refuted     | no         |
    /// | 1r then 2c     |  2 | 1 | 3/7  = 0.4286           | confirmed   | YES        |
    ///
    /// Row 3 is the one that matters: 0.84 clears every threshold in the
    /// system, including the prior gate at 0.7, and it is still not injected.
    /// Row 4 is its mirror: the lowest confidence of the four, and the only one
    /// admitted, because the last thing anyone said about it is that it holds.
    /// Together they are the claim — the score is never the safety mechanism.
    #[test]
    fn a_refuted_entry_is_not_injected_however_well_confirmed_it_is() {
        let now = chrono::Utc::now().timestamp();
        let history =
            |id: &str, confirmations: u32, corrections: u32, confirmed_ago: Option<i64>| {
                crate::store::memory::MemoryEntry {
                    triggers: Vec::new(),
                    id: id.to_string(),
                    title: id.to_string(),
                    content: "Refutation table fixture".to_string(),
                    entry_type: crate::store::memory::EntryType::Topic,
                    tags: vec![],
                    status: crate::store::memory::EntryStatus::Active,
                    created_at: now - 10 * 86_400,
                    updated_at: now - 10 * 86_400,
                    superseded_by: None,
                    access_count: 0,
                    last_accessed: None,
                    source_path: None,
                    confirmations,
                    corrections,
                    last_confirmed_at: confirmed_ago.map(|ago| now - ago),
                    last_refuted_at: (corrections > 0).then_some(now - 3600),
                    source_type: crate::store::memory::SourceType::OfficialDocs,
                    expires_at: None,
                    due_at: None,
                }
            };

        // (entry, expected confidence, expected injection eligibility)
        let table = [
            (history("zero-c-one-r", 0, 1, None), 0.2000, false),
            (history("three-c-one-r", 3, 1, Some(7200)), 0.5000, false),
            (history("twenty-c-one-r", 20, 1, Some(7200)), 0.8400, false),
            (history("one-r-then-two-c", 2, 1, Some(1800)), 0.4286, true),
        ];

        for (entry, expected_confidence, _) in &table {
            let got = entry.confidence_at(now);
            assert!(
                (got - expected_confidence).abs() < 0.001,
                "{}: confidence should be {expected_confidence}, got {got}",
                entry.id
            );
        }

        // The one row that clears the prior gate is still refuted. Without the
        // suppression its score alone would carry it into the prompt.
        assert!(
            table[2].0.confidence_at(now) >= PRIOR_CONFIDENCE_GATE,
            "control: the 20c/1r row must out-score every threshold in the system"
        );

        let scored = table
            .iter()
            .map(|(entry, _, _)| memory::ScoredMemoryEntry {
                entry: entry.clone(),
                score: entry.confidence_at(now),
                distance: Some(0.4),
                strong_lexical: true,
            })
            .collect();
        let injected: Vec<String> = injectable(scored).into_iter().map(|e| e.id).collect();

        let expected: Vec<String> = table
            .iter()
            .filter(|(_, _, eligible)| *eligible)
            .map(|(entry, _, _)| entry.id.clone())
            .collect();
        assert_eq!(
            injected, expected,
            "only the reconfirmed entry may be injected unasked"
        );
    }

    /// Story 083 replaced the `min_recall_score` floor this test used to
    /// assert. That floor ran over `rrf_norm * 0.7 + confidence * 0.3` after
    /// max-normalization, so it could not reject an irrelevant entry — the
    /// best match to any prompt normalizes to 1.0 — and it *could* reject a
    /// relevant one for being unconfirmed. The subject under test is now the
    /// absolute gate, and what is asserted here is the half that belongs to
    /// this layer: confidence has left the admission decision entirely.
    #[test]
    fn confidence_does_not_decide_injection() {
        let now = chrono::Utc::now().timestamp();
        let stale = crate::store::memory::MemoryEntry {
            triggers: Vec::new(),
            id: "stale-but-relevant".to_string(),
            title: "Stale but relevant".to_string(),
            content: "Recall gate test entry".to_string(),
            entry_type: crate::store::memory::EntryType::Handoff,
            tags: vec![],
            status: crate::store::memory::EntryStatus::Active,
            created_at: now - 175 * 86_400,
            updated_at: now - 175 * 86_400,
            superseded_by: None,
            access_count: 0,
            last_accessed: None,
            source_path: None,
            confirmations: 0,
            corrections: 0,
            last_confirmed_at: None,
            last_refuted_at: None,
            source_type: crate::store::memory::SourceType::UserStatement,
            expires_at: None,
            due_at: None,
        };
        assert!(
            stale.confidence() < 0.07,
            "control: entry confidence should be about 0.06"
        );
        let fresh = crate::store::memory::MemoryEntry {
            triggers: Vec::new(),
            id: "fresh".to_string(),
            created_at: now,
            updated_at: now,
            ..stale.clone()
        };
        assert!(
            fresh.confidence() > stale.confidence(),
            "control: the two entries must differ in confidence"
        );

        // Both were admitted by the store, one with a far lower final score.
        // Nothing here may re-filter them: the gate already ran, absolutely.
        let injected = injectable(vec![
            memory::ScoredMemoryEntry {
                entry: stale,
                score: 0.29,
                distance: Some(0.4),
                strong_lexical: false,
            },
            memory::ScoredMemoryEntry {
                entry: fresh,
                score: 0.83,
                distance: Some(0.4),
                strong_lexical: false,
            },
        ]);

        assert_eq!(
            injected
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["stale-but-relevant", "fresh"],
            "a 0.06-confidence entry the store admitted is still injected"
        );
    }

    /// The gate's end-to-end consequence on the hook path, in the
    /// configuration the tests run in: no embedding service, so no distance,
    /// so the semantic arm cannot speak and only a strong lexical match is
    /// admitted. A prompt that merely shares OR-expanded common words with an
    /// entry injects nothing — that is the whole point.
    #[tokio::test]
    async fn without_an_embedding_only_a_strong_lexical_match_is_injected() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 0;
            config.hooks.recall_limit = 2;
        });
        // Shares the identifier `recall_gate_target` with the prompt: admitted
        // on the lexical arm, which exists because embeddings are weak here.
        seed_stale_entry(
            &handle,
            "identifier-match",
            "the recall_gate_target knob is read once per prompt",
            crate::store::memory::EntryType::Topic,
        )
        .await;
        // Shares only the ordinary word "knob": in the BM25 result set, and
        // rejected anyway.
        seed_stale_entry(
            &handle,
            "common-word-only",
            "another knob entirely",
            crate::store::memory::EntryType::Topic,
        )
        .await;

        let output = hook_user_prompt_submit_impl(&handle, "who reads recall_gate_target").await;
        let context = additional_context(&output);
        assert!(
            context.contains("identifier-match"),
            "an identifier the prompt wrote out is strong evidence: {context}"
        );
        assert!(
            !context.contains("common-word-only"),
            "one shared common word must not open the gate: {context}"
        );
    }

    /// The sentence story 083 exists for: a prompt about something we store
    /// nothing on gets nothing, not the best of a bad set.
    ///
    /// The second half is what makes it a real test. The same prompt with the
    /// floor at 0.0 does inject the entry, so the BM25 leg demonstrably found
    /// it and the floor is what rejected it — not an empty result set that
    /// would have been empty anyway.
    #[tokio::test]
    async fn a_prompt_unrelated_to_every_entry_injects_nothing() {
        const PROMPT: &str = "how large should the quarterly travel budget for the team be";

        async fn recall_with_floor(floor: f32) -> String {
            let tmp = TempDir::new().unwrap();
            let handle = make_handle_with(&tmp, |config| {
                config.hooks.user_prompt_submit_require_sigil = false;
                config.hooks.recall_docs_limit = 0;
                config.hooks.recall_limit = 5;
                // Both floors: with the sigil not required this prompt takes
                // the automatic path, and pinning only one of the two would
                // leave the other deciding the outcome.
                config.hooks.recall_auto_min_cosine = floor;
                config.search.memory.min_recall_cosine = floor;
            });
            // Shares exactly one ordinary word with the prompt ("budget"), so
            // the OR-expanded recall query matches it on the BM25 leg.
            seed_stale_entry(
                &handle,
                "shares-one-word",
                "requests retry with an exponential backoff budget",
                crate::store::memory::EntryType::Topic,
            )
            .await;
            let output = hook_user_prompt_submit_impl(&handle, PROMPT).await;
            serde_json::to_string(&output).unwrap()
        }

        let gated = recall_with_floor(crate::config::MIN_RECALL_COSINE_DEFAULT).await;
        assert_eq!(gated, "{}", "an unrelated prompt must inject nothing");

        let ungated = recall_with_floor(0.0).await;
        assert!(
            ungated.contains("shares-one-word"),
            "the BM25 leg must have found the entry for the gate to be what \
             rejected it, yet with no floor nothing was injected either: {ungated}"
        );
    }

    /// Catches: hook recall reading outside one read snapshot, so each semantic
    /// read repeats the embedding identity probe (story 065-9a07). Measured:
    /// 37047 steps per turn against a 29805-step probe; 186090 (6.2 probes) with
    /// `run_guarded_read` in place of `run_guarded_snapshot_read`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires cached MiniLM weights"]
    async fn hook_recall_pays_one_identity_probe_per_turn() {
        use crate::store::{chunks::Chunk, vectors};
        use_built_mdkb_as_embed_worker();
        require_embed_worker();
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |c| {
            c.hooks.user_prompt_submit_require_sigil = false;
            c.hooks.user_prompt_submit_deadline_ms = 60_000;
            c.hooks.recall_docs_limit = 3;
        });
        ensure_handle_context(&handle).await.unwrap();
        let steps = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let probe = {
            // 40 documents of 50 labelled chunk vectors: the probe dominates a turn.
            let slot = handle.ctx.lock().await;
            let conn = &slot.as_ref().unwrap().conn;
            conn.execute_batch("INSERT INTO collections(name,path,pattern,created_at,updated_at) VALUES('notes','.','*.md',0,0); INSERT INTO content(hash,body,created_at) VALUES('hash','body',0);").unwrap();
            for id in 1..=40_i64 {
                conn.execute("INSERT INTO documents(id,collection,relative_path,hash,file_modified_at,indexed_at) VALUES(?1,'notes',?1 || '.md','hash',0,0)", [id]).unwrap();
                let chunks: Vec<Chunk> = (0..50)
                    .map(|index| Chunk {
                        index,
                        content: format!("{} {index}", "chunk body text ".repeat(64)),
                        heading_path: None,
                    })
                    .collect();
                vectors::store_chunk_embeddings(
                    conn,
                    id,
                    &chunks,
                    &vec![vec![0.25; 384]; 50],
                    "AllMiniLML6V2",
                )
                .unwrap();
                vectors::store_embedding(conn, id, &[0.25; 384], "AllMiniLML6V2").unwrap();
            }
            let seen = Arc::clone(&steps);
            conn.progress_handler(
                1,
                Some(move || seen.fetch_add(1, Ordering::Relaxed) == u64::MAX),
            )
            .unwrap();
            vectors::identity_status(conn).unwrap();
            steps.swap(0, Ordering::Relaxed)
        };
        const PROMPT: &str = "how does the chunk body text get indexed";
        hook_user_prompt_submit_impl(&handle, PROMPT).await; // warm model and cache
        steps.store(0, Ordering::Relaxed);
        hook_user_prompt_submit_impl(&handle, PROMPT).await;
        let recall = steps.load(Ordering::Relaxed);
        // A turn that returns early or fails closed runs no probe and would pass
        // the ceiling below as a cost win.
        assert!(
            recall > probe / 2,
            "a recall turn cost {recall} VM steps, less than one probe of {probe}: recall did not run"
        );
        assert!(
            recall < probe * 3,
            "a recall turn cost {recall} VM steps, {:.1} probes of {probe}",
            recall as f64 / probe as f64
        );
    }

    /// Seed an indexed document so the recall documents leg has something to
    /// find. Content drives BM25 (the embedding service is absent under test,
    /// so the hybrid search degrades to BM25-only — deterministic).
    async fn seed_document(handle: &RepoHandle, path: &str, title: &str, content: &str) {
        ensure_handle_context(handle).await.expect("init ctx");
        let ctx_guard = handle.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let now = chrono::Utc::now().timestamp();
        // documents.collection is a FK — register it once, ignore re-adds.
        let _ = crate::store::collections::add_collection(
            &ctx.conn,
            &crate::domain::Collection {
                name: "default".to_string(),
                path: "./docs".to_string(),
                pattern: "**/*.md".to_string(),
                source: "manual".to_string(),
                created_at: now,
                updated_at: now,
            },
        );
        let doc = crate::domain::Document {
            id: 0,
            collection: "default".to_string(),
            relative_path: path.to_string(),
            hash: crate::store::documents::compute_hash(content),
            title: Some(title.to_string()),
            metadata: None,
            file_modified_at: now,
            indexed_at: now,
            status: Some("current".to_string()),
        };
        crate::store::documents::index_document(&ctx.conn, &doc, content).expect("seed doc");
        // The file recall checks for: where `update` found it, under the
        // collection's directory.
        let file = handle.root.join("./docs").join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
    }

    /// Between a deletion and the next `update` the index still lists the
    /// document. Catches: recall trusting the index and injecting a path whose
    /// file is gone. On the old code the `deleted` assertion fails (the path is
    /// in the injected block); the `kept` assertion shows the check drops only
    /// the missing file, and recall stays read-only (the row survives).
    #[tokio::test]
    async fn recall_drops_a_document_whose_file_was_deleted() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        seed_document(
            &handle,
            "docs/deleted.md",
            "Quarantine autoheal deleted",
            content,
        )
        .await;
        seed_document(&handle, "docs/kept.md", "Quarantine autoheal kept", content).await;
        std::fs::remove_file(tmp.path().join("docs/docs/deleted.md")).unwrap();

        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        let body = additional_context(&out);
        assert!(
            !body.contains("docs/deleted.md"),
            "a document whose file is gone must not be injected: {body}"
        );
        assert!(
            body.contains("docs/kept.md"),
            "a document whose file exists must still be injected: {body}"
        );

        let ctx_guard = handle.ctx.lock().await;
        let rows: i64 = ctx_guard
            .as_ref()
            .unwrap()
            .conn
            .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2, "recall must not prune the index; update does");
    }

    /// The doc-graph block is a recall injection too. Catches: a frontmatter
    /// neighbor whose file is gone being listed under "related docs" because the
    /// edge and the row outlive the file until the next `update`. On the old code
    /// the `!body.contains("notes/gone.md")` assertion fails.
    #[tokio::test]
    async fn recall_drops_a_graph_neighbor_whose_file_was_deleted() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        for name in ["seed", "gone", "kept"] {
            seed_document(&handle, &format!("notes/{name}.md"), name, "alpha beta").await;
        }
        {
            let ctx_guard = handle.ctx.lock().await;
            let conn = &ctx_guard.as_ref().unwrap().conn;
            let seed_id: i64 = conn
                .query_row(
                    "SELECT id FROM documents WHERE relative_path='notes/seed.md'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            for target in ["notes/gone.md", "notes/kept.md"] {
                crate::store::graph::add_edge(
                    conn,
                    seed_id,
                    target,
                    "related",
                    crate::store::graph::KIND_FRONTMATTER,
                    None,
                )
                .unwrap();
            }
        }
        std::fs::remove_file(tmp.path().join("docs/notes/gone.md")).unwrap();

        let out = hook_user_prompt_submit_impl(&handle, "what does notes/seed.md say").await;
        let body = additional_context(&out);
        assert!(
            body.contains("notes/kept.md (related)"),
            "a neighbor whose file exists must still be listed: {body}"
        );
        assert!(
            !body.contains("notes/gone.md"),
            "a neighbor whose file is gone must not be listed: {body}"
        );
    }

    /// Catches automatic recall dropping owner-pushed documents because their IDs are not files.
    #[tokio::test]
    async fn external_ingest_reaches_automatic_recall_without_a_source_file() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        dispatch_call(
            "external.upsert",
            json!({
                "source":"tuic-stories", "id":"030-9ce2", "revision":1,
                "title":"Quarantine autoheal native story",
                "body":"The autoheal routine quarantines a corrupt index before rebuilding it."
            }),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .expect("ingest owner content through the daemon dispatch");
        assert!(!tmp.path().join("030-9ce2").exists());

        let out = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt":"how does quarantine autoheal work", "session_id":"external-recall"}),
            handle,
            &dctx,
        )
        .await
        .expect("automatic prompt recall");
        let body = additional_context(&out);
        assert!(body.contains("## mdkb: matching docs"), "{body}");
        assert!(body.contains("030-9ce2"), "{body}");
        assert!(body.contains("Quarantine autoheal native story"), "{body}");
    }

    #[tokio::test]
    async fn recall_injects_matching_docs_alongside_memory() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "recall-mem").await;
        seed_document(
            &handle,
            "docs/quarantine.md",
            "Quarantine autoheal handling",
            "The autoheal routine quarantines a corrupt index before rebuilding it.",
        )
        .await;

        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        let body = additional_context(&out);
        assert!(
            body.contains("## mdkb: matching docs"),
            "documents leg should emit its own block: {body}"
        );
        assert!(
            body.contains("docs/quarantine.md"),
            "matching doc path must be injected: {body}"
        );
        assert!(
            body.contains("Quarantine autoheal handling"),
            "doc title carries the signal that makes the path worth opening: {body}"
        );
    }

    #[tokio::test]
    async fn recall_docs_limit_zero_injects_memory_only() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 0;
        });
        seed_memory_entry(&handle, "topic-mem").await;
        seed_document(
            &handle,
            "docs/topic.md",
            "Topic doc",
            "Some content about the topic.",
        )
        .await;

        let out = hook_user_prompt_submit_impl(
            &handle,
            "what about the recall_gate_fixture topic content",
        )
        .await;
        let body = additional_context(&out);
        assert!(
            body.contains("topic-mem"),
            "memory recall must still fire: {body}"
        );
        assert!(
            !body.contains("docs/topic.md"),
            "recall_docs_limit = 0 must suppress the documents leg: {body}"
        );
    }

    #[tokio::test]
    async fn recall_docs_limit_caps_injected_documents() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 2;
        });
        for i in 0..5 {
            seed_document(
                &handle,
                &format!("docs/quarantine-{i}.md"),
                &format!("Quarantine autoheal {i}"),
                "The autoheal routine quarantines a corrupt index before rebuilding it.",
            )
            .await;
        }

        let out = hook_user_prompt_submit_impl(&handle, "quarantine autoheal rebuilding").await;
        let body = additional_context(&out);
        let injected = body.matches("docs/quarantine-").count();
        assert_eq!(
            injected, 2,
            "5 matching docs must be capped at recall_docs_limit = 2: {body}"
        );
    }

    #[tokio::test]
    async fn recall_injection_is_trimmed_to_the_payload_budget() {
        // Catches: long matching docs pushing one injection past 2 KB (#200-9f07).
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 10;
        });
        seed_memory_entry(&handle, "budget-mem").await;
        for i in 0..10 {
            seed_document(
                &handle,
                &format!("docs/quarantine-{i}.md"),
                &format!("Quarantine autoheal {i} {}", "long title ".repeat(25)),
                "The autoheal routine quarantines a corrupt index before rebuilding it.",
            )
            .await;
        }

        let out = hook_user_prompt_submit_impl(&handle, "quarantine autoheal rebuilding").await;
        let body = additional_context(&out);
        assert!(
            body.len() <= RECALL_PAYLOAD_BUDGET_BYTES,
            "injection of {} B exceeds the budget: {body}",
            body.len()
        );
        assert!(
            body.contains("docs/quarantine-0.md"),
            "the top-ranked doc must survive the trim: {body}"
        );
    }

    #[tokio::test]
    async fn a_memory_cut_by_the_payload_trim_is_not_recorded_as_injected() {
        // Catches: the recall ledger marking a memory injected that the 2048 B
        // trim dropped from the body (same class as #195).
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_limit = 10;
        });
        let ids: Vec<String> = (0..10).map(|i| format!("trim-mem-{i}")).collect();
        for id in &ids {
            seed_memory_entry_titled(&handle, id, &"long title ".repeat(25)).await;
        }

        let out = hook_user_prompt_submit_impl(
            &handle,
            "what do we know about the recall_gate_fixture topic content",
        )
        .await;
        let body = additional_context(&out);
        let delivered = ids.iter().filter(|id| body.contains(id.as_str())).count();
        assert!(
            0 < delivered && delivered < ids.len(),
            "the fixture must force a trim: {body}"
        );

        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let mut stmt = conn
            .prepare("SELECT entry_id, injected FROM recall_candidates")
            .unwrap();
        let rows: Vec<(String, bool)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len(), ids.len(), "{rows:?}");
        for (id, injected) in rows {
            assert_eq!(injected, body.contains(id.as_str()), "{id}: {body}");
        }
    }

    #[tokio::test]
    async fn an_oversized_memory_trigger_is_skipped_unrecorded_and_the_payload_fits() {
        // Catches: a trigger-matched memory with a huge body pushing the
        // injection past 2048 B, or being recorded as delivered when cut.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            for (id, content) in [
                ("big-rule", "x".repeat(3000)),
                ("small-rule", "Be brief.".into()),
            ] {
                conn.execute(
                    "INSERT INTO memory_entries (id, title, content, entry_type, tags, created_at, updated_at, triggers)
                     VALUES (?1, ?1, ?2, 'decision', '[]', 1, 1, '[{\"prompt_contains\":\"subagent\"}]')",
                    rusqlite::params![id, content],
                )
                .unwrap();
            }
        }
        let dctx = make_dctx();
        let out = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt":"start a subagent","session_id":"cap-session"}),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .unwrap();
        let body = additional_context(&out);
        assert!(
            body.len() <= RECALL_PAYLOAD_BUDGET_BYTES,
            "{} B",
            body.len()
        );
        assert!(
            body.contains("mdkb memory [small-rule]: Be brief."),
            "{body}"
        );
        assert!(!body.contains("big-rule"), "{body}");

        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let recorded: Vec<String> = conn
            .prepare("SELECT memory_id FROM memory_trigger_injections")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(recorded, vec!["small-rule".to_string()]);
    }

    async fn seed_trigger_memory(handle: &RepoHandle, id: &str, content: &str, trigger: &str) {
        ensure_handle_context(handle).await.unwrap();
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        conn.execute(
            "INSERT INTO memory_entries (id, title, content, entry_type, tags, created_at, updated_at, triggers)
             VALUES (?1, ?1, ?2, 'decision', '[]', 1, 1, ?3)",
            rusqlite::params![id, content, trigger],
        )
        .unwrap();
    }

    async fn prompt_body(
        dctx: &DispatchContext,
        handle: &Arc<RepoHandle>,
        prompt: &str,
        session: &str,
    ) -> String {
        let out = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt": prompt, "session_id": session}),
            Arc::clone(handle),
            dctx,
        )
        .await
        .unwrap();
        additional_context(&out).to_string()
    }

    #[tokio::test]
    async fn payload_budget_counts_bytes_of_multibyte_titles() {
        // Catches: the trim measuring chars instead of bytes, so titles of
        // 4-byte characters leave an injection several times over 2048 B.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 10;
        });
        for i in 0..10 {
            seed_document(
                &handle,
                &format!("docs/quarantine-{i}.md"),
                &format!("Quarantine autoheal {i} {}", "🦀".repeat(60)),
                "The autoheal routine quarantines a corrupt index before rebuilding it.",
            )
            .await;
        }
        let body = prompt_body(
            &make_dctx(),
            &handle,
            "quarantine autoheal rebuilding",
            "mb",
        )
        .await;
        assert!(
            body.contains("docs/quarantine-"),
            "fixture must inject docs: {body}"
        );
        assert!(body.len() <= 2048, "{} B: {body}", body.len());
    }

    #[tokio::test]
    async fn payload_never_exceeds_the_budget_for_any_trigger_memory_size() {
        // Catches: an off-by-one in the priors-block budget (header, newlines or
        // call-graph hint miscounted), visible only at one content length.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_trigger_memory(&handle, "sweep", "x", r#"[{"prompt_contains":"zzsweep"}]"#).await;
        let dctx = make_dctx();
        for len in 1800..=2060usize {
            {
                let guard = handle.ctx.lock().await;
                guard
                    .as_ref()
                    .unwrap()
                    .conn
                    .execute(
                        "UPDATE memory_entries SET content = ?1 WHERE id = 'sweep'",
                        rusqlite::params!["y".repeat(len)],
                    )
                    .unwrap();
            }
            let body =
                prompt_body(&dctx, &handle, "where is zzsweep", &format!("sweep-{len}")).await;
            assert!(body.len() <= 2048, "content {len} B gave {} B", body.len());
            assert!(
                body.is_empty() || body.contains("call-graph query"),
                "the call-graph hint must survive: content {len} B"
            );
        }
    }

    #[tokio::test]
    async fn every_block_together_stays_within_the_budget() {
        // Catches: memory, docs, trigger memory and call-graph hint each fitting
        // alone but not together.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 10;
            config.hooks.recall_limit = 10;
        });
        for i in 0..10 {
            seed_memory_entry_titled(&handle, &format!("all-mem-{i}"), &"é".repeat(100)).await;
            seed_document(
                &handle,
                &format!("docs/everything-{i}.md"),
                &format!(
                    "Everything quarantine autoheal {i} {}",
                    "long title ".repeat(10)
                ),
                "The autoheal routine quarantines a corrupt index before rebuilding it.",
            )
            .await;
        }
        seed_trigger_memory(
            &handle,
            "all-trigger",
            &"t".repeat(700),
            r#"[{"prompt_contains":"quarantine"}]"#,
        )
        .await;
        let body = prompt_body(
            &make_dctx(),
            &handle,
            "where is the recall_gate_fixture quarantine autoheal rebuilding",
            "all",
        )
        .await;
        assert!(body.len() <= 2048, "{} B: {body}", body.len());
        assert!(body.contains("mdkb memory [all-trigger]"), "{body}");
        assert!(body.contains("call-graph query"), "{body}");
    }

    #[tokio::test]
    async fn a_skipped_oversized_trigger_does_not_use_up_the_injection_slot() {
        // Catches: an oversized trigger memory that is skipped still counting
        // against max_injected_per_hook, so the small one behind it is lost.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        assert_eq!(handle.config.priors.max_injected_per_hook, 1);
        for id in ["big-a", "big-b"] {
            seed_trigger_memory(
                &handle,
                id,
                &"x".repeat(3000),
                r#"[{"prompt_contains":"subagent"}]"#,
            )
            .await;
        }
        seed_trigger_memory(
            &handle,
            "small-z",
            "Be brief.",
            r#"[{"prompt_contains":"subagent"}]"#,
        )
        .await;
        let body = prompt_body(&make_dctx(), &handle, "start a subagent", "slot").await;
        assert!(body.contains("mdkb memory [small-z]: Be brief."), "{body}");
        assert!(body.len() <= 2048, "{} B", body.len());
    }

    async fn recorded_trigger_injections(handle: &RepoHandle) -> i64 {
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        conn.query_row("SELECT COUNT(*) FROM memory_trigger_injections", [], |r| {
            r.get(0)
        })
        .unwrap()
    }

    #[tokio::test]
    async fn the_prompt_memory_trigger_cap_stops_further_once_per_session_writes() {
        // Catches: the attempt counter never advancing, so every matching
        // trigger memory is written and injected past max_injected_per_hook.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        assert_eq!(handle.config.priors.max_injected_per_hook, 1);
        for id in ["cap-a", "cap-b", "cap-c"] {
            seed_trigger_memory(
                &handle,
                id,
                "Be brief.",
                r#"[{"prompt_contains":"subagent"}]"#,
            )
            .await;
        }
        let body = prompt_body(&make_dctx(), &handle, "start a subagent", "cap").await;
        assert_eq!(body.matches("mdkb memory [").count(), 1, "{body}");
        assert_eq!(recorded_trigger_injections(&handle).await, 1);
    }

    #[tokio::test]
    async fn the_tool_memory_trigger_cap_stops_further_once_per_session_writes() {
        // Catches: the attempt counter never advancing, so every matching
        // trigger memory is written and injected past max_injected_per_hook.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        assert_eq!(handle.config.priors.max_injected_per_hook, 1);
        for id in ["cap-a", "cap-b", "cap-c"] {
            seed_trigger_memory(&handle, id, "Be brief.", r#"[{"tool":"Edit"}]"#).await;
        }
        let out = hook_pre_tool_use_impl(
            &handle,
            &json!({"tool_name": "Edit", "tool_input": {"file_path": "a.rs"}, "session_id": "cap"}),
        )
        .await;
        let body = additional_context(&out);
        assert_eq!(body.matches("mdkb memory [").count(), 1, "{body}");
        assert_eq!(recorded_trigger_injections(&handle).await, 1);
    }

    #[tokio::test]
    async fn the_prompt_prior_session_line_follows_a_matched_prior_only() {
        // Catches: the `mdkb prior session` line inverted: emitted for a
        // memory-only injection, or omitted when a prior did match.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_trigger_memory(
            &handle,
            "only-memory",
            "Be brief.",
            r#"[{"prompt_contains":"subagent"}]"#,
        )
        .await;
        let memory_only = prompt_body(&make_dctx(), &handle, "start a subagent", "s1").await;
        assert!(
            memory_only.contains("mdkb memory [only-memory]"),
            "{memory_only}"
        );
        assert!(!memory_only.contains("mdkb prior session"), "{memory_only}");

        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
        settle_background_slot_users(&handle).await;
        let matcher = r#"{"prompt_contains":"ripgrep"}"#;
        let key = crate::store::priors::canonical_trigger_key("prompt", matcher);
        let cluster_id = crate::store::priors::cluster_id_for_key(&key);
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            let now = chrono::Utc::now().timestamp();
            crate::store::priors::upsert_cluster(
                conn,
                &crate::store::priors::PriorCluster {
                    id: cluster_id.clone(),
                    canonical_trigger_key: key,
                    trigger_kind: "prompt".into(),
                    trigger_matcher: matcher.into(),
                    lesson: "Prefer ripgrep over grep.".into(),
                    scope: r#"{"repo":"current"}"#.into(),
                    evidence_count: 2,
                    distinct_sessions: 2,
                    injected_count: 0,
                    confirmed_count: 0,
                    refuted_count: 0,
                    misfired_count: 0,
                    state: "candidate".into(),
                    promoted_memory_id: None,
                    created_at: now,
                    last_seen_at: now,
                    last_unrefuted_injection_at: None,
                    error_signature: None,
                },
            )
            .unwrap();
            crate::store::priors::promote_cluster(conn, &cluster_id, now).unwrap();
        }
        let with_prior = prompt_body(&make_dctx(), &handle, "use ripgrep here", "s2").await;
        assert!(
            with_prior.contains(&format!(
                "mdkb prior [{cluster_id}]: Prefer ripgrep over grep.\nmdkb prior session: s2"
            )),
            "{with_prior}"
        );
    }

    #[tokio::test]
    async fn docs_cut_by_the_trim_surface_on_the_next_prompt() {
        // Catches: the session dedup marking docs seen before the trim, so a
        // doc that was cut is never shown in the session.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 10;
        });
        for i in 0..10 {
            seed_document(
                &handle,
                &format!("docs/dedupcut-{i}.md"),
                &format!("Quarantine autoheal {i} {}", "long title ".repeat(25)),
                "The autoheal routine quarantines a corrupt index before rebuilding it.",
            )
            .await;
        }
        let dctx = make_dctx();
        let paths = |body: &str| -> std::collections::BTreeSet<String> {
            (0..10)
                .map(|i| format!("docs/dedupcut-{i}.md"))
                .filter(|p| body.contains(p.as_str()))
                .collect()
        };
        let first =
            paths(&prompt_body(&dctx, &handle, "quarantine autoheal rebuilding", "dd").await);
        let second =
            paths(&prompt_body(&dctx, &handle, "quarantine autoheal rebuilding again", "dd").await);
        assert!(
            !first.is_empty() && first.len() < 10,
            "the fixture must force a trim: {first:?}"
        );
        assert!(first.is_disjoint(&second), "{first:?} vs {second:?}");
        assert!(
            !second.is_empty(),
            "the cut docs must surface on the next prompt"
        );
    }

    #[tokio::test]
    async fn pre_tool_use_injection_is_bounded_by_the_payload_budget() {
        // Catches: an oversized trigger memory reaching the model unbounded on
        // PreToolUse (hook-events rows of that hook also count against 2 KB).
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_trigger_memory(
            &handle,
            "pre-big",
            &"x".repeat(3000),
            r#"[{"tool":"Edit"}]"#,
        )
        .await;
        let out = hook_pre_tool_use_impl(
            &handle,
            &json!({"tool_name": "Edit", "tool_input": {"file_path": "a.rs"}, "session_id": "pre"}),
        )
        .await;
        let body = additional_context(&out);
        assert!(
            body.len() <= RECALL_PAYLOAD_BUDGET_BYTES,
            "{} B",
            body.len()
        );
    }

    #[tokio::test]
    async fn post_tool_use_skips_an_oversized_trigger_without_recording_it() {
        // Catches: PostToolUse injecting a trigger memory past 2048 B, or
        // recording the cut one as delivered so it never surfaces again.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_trigger_memory(
            &handle,
            "post-big",
            &"x".repeat(3000),
            r#"[{"tool":"Bash"}]"#,
        )
        .await;
        let out = hook_post_tool_use_impl(
            &handle,
            &json!({"tool_name": "Bash", "tool_input": {"command": "ls"}, "session_id": "post"}),
        )
        .await;
        assert!(additional_context(&out).len() <= RECALL_PAYLOAD_BUDGET_BYTES);

        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let recorded: i64 = conn
            .query_row("SELECT COUNT(*) FROM memory_trigger_injections", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(recorded, 0);
    }

    fn scored_hit(
        path: &str,
        title: &str,
        cosine: Option<f64>,
    ) -> (crate::domain::SearchResult, Option<f64>) {
        (
            crate::domain::SearchResult {
                id: 1,
                collection: "default".into(),
                path: path.into(),
                title: Some(title.into()),
                score: 1.0,
                snippets: vec![],
                status: None,
                superseded_by: None,
                source: None,
                read_only: false,
                repo_root: None,
            },
            cosine,
        )
    }

    /// Catches: the document cosine floor admitting the recorded unrelated
    /// gate queue on the scheduled recall-watch prompt.
    #[tokio::test]
    #[ignore = "requires the cached production ONNX embedding model"]
    async fn recall_watch_rejects_recorded_gate_queue_and_keeps_watch_document() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../assets/eval/recall-watch-277.json")).unwrap();
        let prompt = fixture["prompt"].as_str().unwrap();
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_limit = 0;
            config.hooks.recall_docs_limit = 3;
        });
        for row in fixture["docs"].as_array().unwrap() {
            seed_document(
                &handle,
                row["path"].as_str().unwrap(),
                row["title"].as_str().unwrap(),
                row["content"].as_str().unwrap(),
            )
            .await;
        }
        {
            let guard = handle.ctx.lock().await;
            crate::core::ops::handle_embed(guard.as_ref().unwrap(), None).unwrap();
        }
        let output = hook_user_prompt_submit_impl(&handle, prompt).await;
        let body = additional_context(&output);
        assert!(
            body.contains("recall-watch.md"),
            "relevant watch document must inject: {output}"
        );
        assert!(
            !body.contains("gate-queue.md"),
            "unrelated gate queue must not inject: {output}"
        );
    }

    /// The oracle is the measurement in `RECALL_DOCS_MIN_COSINE_DEFAULT`, not
    /// the constant: the lowest English match measured 0.585, the highest
    /// Italian-over-English negative 0.522 (0.496 for an unrelated hub doc).
    #[test]
    fn the_default_docs_floor_separates_the_measured_populations() {
        let floor = crate::config::RECALL_DOCS_MIN_COSINE_DEFAULT;
        let admitted = |c: f64| {
            !admit_doc_hits(
                vec![scored_hit("archive/x.md", "Unrelated title", Some(c))],
                "perche la dettatura resta bloccata",
                floor,
            )
            .is_empty()
        };
        assert!(admitted(0.585), "lowest measured English match");
        assert!(admitted(0.716), "highest measured English match");
        assert!(!admitted(0.522), "highest measured Italian negative");
        assert!(
            !admitted(0.561_861_290_668_929_3),
            "recorded recall-watch gate queue negative"
        );
        assert!(!admitted(0.496), "unrelated hub document");
    }

    /// Catches: a report of another project riding the cosine floor into a
    /// prompt about this one (#217-11bc). Paths and titles are the ones the
    /// orchestrator store returned on 2026-10-02 for a prompt about the
    /// tuicommander mail/wake state machine; the cosine is set at the floor
    /// because the arm under test is "cosine >= floor", whatever the value.
    #[test]
    fn a_sibling_project_report_does_not_ride_the_cosine_into_a_named_project() {
        let hits = || {
            vec![
                scored_hit(
                    "reports/tuicommander/lib-audit-2026-10-01.md",
                    "Audit tuicommander_lib: valore e over-engineering (digest per Boss)",
                    Some(0.6),
                ),
                scored_hit(
                    "reports/cerebro/2026-10-01.md",
                    "Report cerebro — 2026-10-01",
                    Some(0.6),
                ),
                scored_hit("followups.md", "Verifiche dovute a Boss", Some(0.6)),
            ]
        };
        let paths = |prompt: &str| -> Vec<String> {
            admit_doc_hits(hits(), prompt, 0.55)
                .into_iter()
                .map(|hit| hit.path)
                .collect()
        };
        let named = "vorrei rifare la state machine di mail e wake di tuicommander";
        assert_eq!(
            paths(named),
            [
                "reports/tuicommander/lib-audit-2026-10-01.md",
                "followups.md"
            ]
        );
        // The prompt quotes the sibling's path: the quoting arm still admits it.
        assert!(
            paths("confronta tuicommander con reports/cerebro/2026-10-01.md")
                .contains(&"reports/cerebro/2026-10-01.md".to_string())
        );
        // No project named: nothing to be foreign to, the cosine decides.
        assert_eq!(
            paths("vorrei rifare la state machine di mail e wake").len(),
            3
        );
    }

    #[test]
    fn a_hit_without_a_cosine_needs_the_prompt_to_quote_it() {
        let hits = || {
            vec![
                scored_hit("ideas/agent-sandbox.md", "Agent sandbox", None),
                scored_hit("docs/quarantine.md", "Quarantine autoheal handling", None),
            ]
        };
        assert!(admit_doc_hits(hits(), "how does the sandbox work today", 0.55).is_empty());
        let by_identifier = admit_doc_hits(hits(), "where is quarantine.md described", 0.55);
        assert_eq!(by_identifier.len(), 1);
        assert_eq!(by_identifier[0].path, "docs/quarantine.md");
    }

    /// Story 197: an Italian prompt asking about "follow-up" scored 0.514 on
    /// `followups.md` — under the docs floor, and `follow-up` shares no word with
    /// the path or title. Catches: comparing words without folding the hyphen and
    /// the plural, so the document the prompt names is dropped.
    #[test]
    fn a_prompt_naming_the_file_stem_admits_it_above_the_precision_floor() {
        let hits = |cosine| {
            vec![scored_hit(
                "followups.md",
                "Verifiche dovute a Boss",
                cosine,
            )]
        };
        let prompt = "cosa ho chiesto di verificare, ci sono follow-up aperti?";
        assert_eq!(admit_doc_hits(hits(Some(0.514)), prompt, 0.55).len(), 1);
        assert_eq!(
            admit_doc_hits(hits(Some(0.51)), "i Followups aperti", 0.55).len(),
            1
        );
    }

    /// Catches: the stem arm admitting on the word alone, so a document the
    /// embedding says is unrelated is injected because the prompt mentions its
    /// name in passing (or the store has no embedding at all).
    #[test]
    fn naming_a_file_stem_needs_the_precision_floor_behind_it() {
        let hits = |cosine| {
            vec![scored_hit(
                "followups.md",
                "Verifiche dovute a Boss",
                cosine,
            )]
        };
        let prompt = "scrivi i follow-up della riunione";
        assert!(admit_doc_hits(hits(Some(0.45)), prompt, 0.55).is_empty());
        assert!(admit_doc_hits(hits(None), prompt, 0.55).is_empty());
    }

    /// Story 197 (critic): the stem arm's floor must sit above what an unrelated
    /// prompt scores. The orchestrator `followups.md` scored 0.437 on a
    /// test-method prompt that also says "follow-up"; admitting it brings back
    /// the original symptom (a doc about something else injected on one word).
    /// Catches: lowering the stem arm's floor to the 0.40 memory floor.
    #[test]
    fn a_test_method_prompt_that_says_follow_up_does_not_admit_followups() {
        let prompt = "Verifica il metodo di test (TDD, RED/GREEN, mutation, adversarial) \
                      e riassumi i follow-up per Boss";
        let hits = |c| {
            vec![scored_hit(
                "followups.md",
                "Verifiche dovute a Boss",
                Some(c),
            )]
        };
        assert!(admit_doc_hits(hits(0.437), prompt, 0.55).is_empty());
        assert_eq!(admit_doc_hits(hits(0.514), prompt, 0.55).len(), 1);
    }

    /// Catches: a short, common stem (`tools.md`, `tracker.md`, `plan.md`,
    /// `notes.md`) admitting on any prompt that uses the word.
    #[test]
    fn a_common_short_file_stem_is_not_evidence() {
        let prompt = "update the tools, the tracker, the plans and the notes";
        for path in [
            "tools.md",
            "tracker.md",
            "plan.md",
            "notes.md",
            "docs/README.md",
        ] {
            assert!(
                admit_doc_hits(vec![scored_hit(path, "Whatever", Some(0.5))], prompt, 0.55)
                    .is_empty(),
                "{path}"
            );
        }
    }

    /// Story 193: the docs leg had no absolute floor. RRF normalization pins
    /// the best document at 1.0 for every prompt, so an Italian prompt over an
    /// English corpus — whose only overlap is a few common words in unrelated
    /// documents — still injected its top-N. The seeded documents here carry no
    /// vector, so none has a cosine, and their titles and paths share nothing
    /// with the prompt: there is no evidence of relevance but BM25 membership.
    #[tokio::test]
    async fn a_prompt_whose_docs_have_no_absolute_evidence_injects_no_docs() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 3;
        });
        seed_document(
            &handle,
            "ideas/agent-sandbox.md",
            "Agent sandbox",
            "Notes where the words resta and bloccata appear next to nothing about dictation.",
        )
        .await;
        seed_document(
            &handle,
            "archive/inbox-cursor.md",
            "Inbox cursor",
            "Un elenco: la dettatura non c'entra, ma resta una parola comune.",
        )
        .await;

        let out = hook_user_prompt_submit_impl(&handle, "perche la dettatura resta bloccata").await;
        assert_eq!(
            out,
            json!({}),
            "BM25 membership and a normalized 1.0 are not evidence of relevance: {out}"
        );
    }

    /// The other side of the floor: a document the prompt names in its title is
    /// admitted with no vector at all, so a lexical-only store (model not
    /// cached) does not lose its docs leg.
    #[tokio::test]
    async fn a_doc_whose_title_the_prompt_quotes_is_still_injected() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 3;
        });
        seed_document(
            &handle,
            "docs/dictation.md",
            "Dictation stuck recovery procedure",
            "What to do when push to talk stays armed.",
        )
        .await;

        let out =
            hook_user_prompt_submit_impl(&handle, "dictation stuck recovery procedure?").await;
        assert!(
            additional_context(&out).contains("docs/dictation.md"),
            "a strongly matching doc must survive the floor: {out}"
        );
    }

    #[tokio::test]
    async fn recall_docs_leg_is_gated_by_the_sigil() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = true;
        });
        seed_document(
            &handle,
            "docs/quarantine.md",
            "Quarantine autoheal handling",
            "The autoheal routine quarantines a corrupt index before rebuilding it.",
        )
        .await;

        // A doc-only match (no memory, no priors) must still respect the gate.
        let plain = hook_user_prompt_submit_impl(&handle, "quarantine autoheal rebuilding").await;
        assert_eq!(plain, json!({}), "sigil-less prompt must not inject docs");

        let opted = hook_user_prompt_submit_impl(&handle, "* quarantine autoheal rebuilding").await;
        assert!(
            additional_context(&opted).contains("docs/quarantine.md"),
            "sigil-prefixed prompt should surface matching docs: {opted}"
        );
    }

    #[tokio::test]
    async fn user_prompt_submit_dedups_memory_within_same_hook_session() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        seed_memory_entry(&handle, "dedup-topic").await;

        let params = json!({
            "prompt": "what do we know about the recall_gate_fixture topic content",
            "session_id": "s1"
        });
        let first = dispatch_call(
            "hook.user_prompt_submit",
            params.clone(),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .expect("first hook");
        assert!(
            additional_context(&first).contains("dedup-topic"),
            "first hook should inject memory: {first}"
        );

        let second = dispatch_call("hook.user_prompt_submit", params, handle, &dctx)
            .await
            .expect("second hook");
        assert_eq!(second, json!({}), "same session must not reinject memory");
    }

    #[tokio::test]
    async fn user_prompt_submit_allows_same_memory_in_different_hook_session() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        seed_memory_entry(&handle, "cross-session-topic").await;

        for session_id in ["s1", "s2"] {
            let result = dispatch_call(
                "hook.user_prompt_submit",
                json!({
                    "prompt": "what do we know about the recall_gate_fixture topic content",
                    "session_id": session_id
                }),
                Arc::clone(&handle),
                &dctx,
            )
            .await
            .expect("hook");
            assert!(
                additional_context(&result).contains("cross-session-topic"),
                "session {session_id} should inject memory: {result}"
            );
        }
    }

    #[tokio::test]
    async fn user_prompt_submit_clear_resets_session_dedup() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        seed_memory_entry(&handle, "clear-topic").await;

        let params = json!({
            "prompt": "what do we know about the recall_gate_fixture topic content",
            "session_id": "s1"
        });
        let first = dispatch_call(
            "hook.user_prompt_submit",
            params.clone(),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .expect("first hook");
        assert!(
            additional_context(&first).contains("clear-topic"),
            "first hook should inject memory: {first}"
        );

        let repeated = dispatch_call(
            "hook.user_prompt_submit",
            params.clone(),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .expect("repeat hook");
        assert_eq!(repeated, json!({}), "repeat should be silent before clear");

        let clear = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt": "/clear", "session_id": "s1"}),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .expect("clear hook");
        assert_eq!(clear, json!({}), "clear command should remain silent");

        let after_clear = dispatch_call("hook.user_prompt_submit", params, handle, &dctx)
            .await
            .expect("after clear hook");
        assert!(
            additional_context(&after_clear).contains("clear-topic"),
            "memory should be eligible again after clear: {after_clear}"
        );
    }

    #[tokio::test]
    async fn warmup_does_not_layer_ancestor_store() {
        let tmp = TempDir::new().unwrap();
        // Parent store (the ancestor) with its own memory entry.
        let parent = make_handle(&tmp);
        seed_memory_entry(&parent, "parent-mem").await;

        // Primary store nested under the parent.
        let primary = nested_handle(&tmp, "nested-repo", |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
        });
        seed_memory_entry(&primary, "child-mem").await;

        let out = hook_session_start_impl(&primary, None).await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(body.contains("child-mem"), "primary entry missing: {body}");
        assert!(
            !body.contains("parent-mem"),
            "ancestor entry leaked into warmup: {body}"
        );
    }

    #[tokio::test]
    async fn recall_does_not_layer_ancestor_store() {
        let tmp = TempDir::new().unwrap();
        // Parent store (the ancestor) with its own memory entry.
        let parent = make_handle(&tmp);
        seed_memory_entry(&parent, "parent-mem").await;

        // Primary store nested under the parent.
        let primary = nested_handle(&tmp, "nested-repo", |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
        });
        seed_memory_entry(&primary, "child-mem").await;

        // Prompt terms match the seeded entries' content ("...about the topic.").
        let out = hook_user_prompt_submit_impl(
            &primary,
            "what do we know about the recall_gate_fixture topic content",
        )
        .await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            body.contains("child-mem"),
            "primary recall entry missing: {body}"
        );
        assert!(
            !body.contains("parent-mem"),
            "ancestor recall entry leaked into hook context: {body}"
        );
    }

    /// Story 192-dfe3, through the real handler with an untouched config: a
    /// plain prompt that names a stored identifier injects it, an unrelated
    /// one injects nothing.
    #[tokio::test]
    async fn a_default_config_recalls_a_plain_prompt() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.recall_docs_limit = 0;
        });
        seed_stale_entry(
            &handle,
            "default-mem",
            "the recall_default_target knob is read once per prompt",
            crate::store::memory::EntryType::Topic,
        )
        .await;

        let hit = hook_user_prompt_submit_impl(&handle, "who reads recall_default_target").await;
        assert!(
            additional_context(&hit).contains("default-mem"),
            "a plain prompt must recall by default: {hit}"
        );

        let miss = hook_user_prompt_submit_impl(
            &handle,
            "how large should the quarterly travel budget for the team be",
        )
        .await;
        assert_eq!(miss, json!({}), "an unrelated prompt injects nothing");
    }

    /// Story 194-f82f. A handoff is session state for the next session start,
    /// not knowledge: the identical entry stored as a topic is injected, stored
    /// as a handoff it is not, and the sigil prompt (somebody asked) still
    /// reaches it.
    #[tokio::test]
    async fn automatic_recall_skips_handoffs_but_not_knowledge_or_the_sigil() {
        const CONTENT: &str = "the recall_handoff_target knob is read once per prompt";
        const PROMPT: &str = "who reads recall_handoff_target";
        async fn handle_with(
            tmp: &TempDir,
            entry_type: crate::store::memory::EntryType,
        ) -> Arc<RepoHandle> {
            let handle = make_handle_with(tmp, |config| {
                config.hooks.recall_docs_limit = 0;
            });
            seed_stale_entry(&handle, "seeded-entry", CONTENT, entry_type).await;
            handle
        }
        use crate::store::memory::EntryType;

        let tmp = TempDir::new().unwrap();
        let handle = handle_with(&tmp, EntryType::Handoff).await;
        let plain = hook_user_prompt_submit_impl(&handle, PROMPT).await;
        assert_eq!(plain, json!({}), "a handoff must not be injected unasked");
        let asked = hook_user_prompt_submit_impl(&handle, &format!("* {PROMPT}")).await;
        assert!(
            additional_context(&asked).contains("seeded-entry"),
            "an explicit * recall still reaches handoffs: {asked}"
        );

        let tmp = TempDir::new().unwrap();
        let handle = handle_with(&tmp, EntryType::Topic).await;
        let control = hook_user_prompt_submit_impl(&handle, PROMPT).await;
        assert!(
            additional_context(&control).contains("seeded-entry"),
            "control: the same entry that is not a handoff is injected: {control}"
        );
    }

    /// Story 194-f82f. A task-notification turn is system text, not a question.
    #[tokio::test]
    async fn a_task_notification_prompt_injects_nothing() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.recall_docs_limit = 0;
        });
        seed_stale_entry(
            &handle,
            "notified-entry",
            "the recall_notice_target knob is read once per prompt",
            crate::store::memory::EntryType::Topic,
        )
        .await;

        let question = "who reads recall_notice_target";
        let control = hook_user_prompt_submit_impl(&handle, question).await;
        assert!(
            additional_context(&control).contains("notified-entry"),
            "control: the bare question recalls the entry: {control}"
        );

        for wrapper in [
            format!("<task-notification>\n<summary>{question}</summary>\n</task-notification>"),
            format!("  [SYSTEM NOTIFICATION] {question}"),
        ] {
            let tmp = TempDir::new().unwrap();
            let handle = make_handle_with(&tmp, |config| {
                config.hooks.recall_docs_limit = 0;
            });
            seed_stale_entry(
                &handle,
                "notified-entry",
                "the recall_notice_target knob is read once per prompt",
                crate::store::memory::EntryType::Topic,
            )
            .await;
            let output = hook_user_prompt_submit_impl(&handle, &wrapper).await;
            assert_eq!(output, json!({}), "system text must not recall: {wrapper}");
        }
    }

    #[tokio::test]
    async fn require_sigil_gates_injection_to_star_prefixed_prompts() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = true;
        });
        seed_memory_entry(&handle, "sigil-mem").await;

        // Same recall-worthy prompt WITHOUT the sigil: no injection at all.
        let plain = hook_user_prompt_submit_impl(
            &handle,
            "what do we know about the recall_gate_fixture topic content",
        )
        .await;
        assert_eq!(
            plain,
            json!({}),
            "sigil-less prompt must not inject: {plain}"
        );

        // WITH the `*` sigil: recall fires and the sigil never leaks into output.
        let opted = hook_user_prompt_submit_impl(
            &handle,
            "* what do we know about the recall_gate_fixture topic content",
        )
        .await;
        let body = additional_context(&opted);
        assert!(
            body.contains("sigil-mem"),
            "sigil-prefixed prompt should surface recall: {body}"
        );
    }

    /// The sigil is a threshold selector, not an on/off switch: with it no
    /// longer required, a prompt that carries one still means something
    /// different from one that does not, and the `*` is stripped either way.
    #[test]
    fn the_sigil_selects_a_floor_rather_than_switching_recall_on() {
        let mut cfg = crate::config::HooksConfig {
            user_prompt_submit_require_sigil: true,
            user_prompt_submit_shadow: false,
            ..crate::config::HooksConfig::default()
        };

        assert_eq!(
            recall_mode(&cfg, "* where is the parser"),
            (RecallMode::Sigil, "where is the parser"),
        );
        assert_eq!(
            recall_mode(&cfg, "where is the parser").0,
            RecallMode::Off,
            "with the sigil required and shadow off, a plain prompt runs nothing"
        );

        cfg.user_prompt_submit_shadow = true;
        assert_eq!(
            recall_mode(&cfg, "where is the parser").0,
            RecallMode::Shadow,
            "shadow mode observes exactly the prompts the gate skips"
        );

        cfg.user_prompt_submit_require_sigil = false;
        assert_eq!(
            recall_mode(&cfg, "where is the parser").0,
            RecallMode::Automatic,
        );
        assert_eq!(
            recall_mode(&cfg, "  *   where is the parser"),
            (RecallMode::Sigil, "where is the parser"),
            "the sigil still selects the lower floor, and still never reaches the query"
        );
    }

    /// Catches: tightening automatic admission silently drops known relevant
    /// answers that the previous automatic floor retrieved from the eval corpus.
    #[test]
    #[ignore = "requires ONNX model download"]
    fn critic_260_automatic_floor_preserves_previously_recalled_expected_memories() {
        let fixture = crate::eval::fixture::Fixture::bundled().unwrap();
        let store = fixture.open_store().unwrap();
        let svc = crate::llm::get_cached_service().expect("model");
        fixture.embed(&store.ctx.conn).unwrap();
        let old_cfg = crate::config::SearchMemoryConfig {
            min_recall_cosine: 0.50,
            ..Default::default()
        };
        let new_cfg = crate::config::SearchMemoryConfig {
            min_recall_cosine: crate::config::RECALL_AUTO_MIN_COSINE_DEFAULT,
            ..old_cfg.clone()
        };
        let mut lost = Vec::new();
        for case in &fixture.recall {
            let Some(fts) = crate::store::search::build_recall_query(&case.query) else {
                continue;
            };
            let embedding = svc.embed_query(&case.query).unwrap();
            let search = |cfg: &crate::config::SearchMemoryConfig| {
                memory::search_entries_hybrid_fts(
                    &store.ctx.conn,
                    &fts,
                    &case.query,
                    Some(&embedding),
                    5,
                    None,
                    cfg,
                )
                .unwrap()
            };
            let old = search(&old_cfg);
            let new = RecallMode::Automatic.admit_memories(
                search(&new_cfg),
                true,
                new_cfg.min_recall_cosine,
            );
            for expected in &case.expected_ids {
                if old.iter().any(|entry| &entry.id == expected)
                    && !new.iter().any(|entry| &entry.id == expected)
                {
                    lost.push(format!("{} => {}", case.query, expected));
                }
            }
        }
        assert!(
            lost.is_empty(),
            "automatic recall lost known relevant answers: {lost:#?}"
        );
    }

    /// Catches: calibrating the floor without separating its recall cost from
    /// removal of lexical admission on the same production candidates.
    #[test]
    #[ignore = "requires ONNX model download"]
    fn automatic_recall_measures_floor_and_lexical_losses_separately() {
        let fixture = crate::eval::fixture::Fixture::bundled().unwrap();
        let store = fixture.open_store().unwrap();
        let svc = crate::llm::get_cached_service().expect("model");
        fixture.embed(&store.ctx.conn).unwrap();
        let mut totals = [0; 4];
        for case in &fixture.recall {
            let Some(fts) = crate::store::search::build_recall_query(&case.query) else {
                continue;
            };
            let embedding = svc.embed_query(&case.query).unwrap();
            for (index, (floor, strict)) in
                [(0.50, false), (0.55, false), (0.50, true), (0.55, true)]
                    .into_iter()
                    .enumerate()
            {
                let cfg = crate::config::SearchMemoryConfig {
                    min_recall_cosine: floor,
                    ..Default::default()
                };
                let mut hits = memory::search_entries_hybrid_fts(
                    &store.ctx.conn,
                    &fts,
                    &case.query,
                    Some(&embedding),
                    5,
                    None,
                    &cfg,
                )
                .unwrap();
                if index == 0 {
                    for hit in &hits {
                        if case.expected_ids.contains(&hit.id) {
                            println!(
                                "expected {}: cosine={:?} lexical={} query={}",
                                hit.id,
                                hit.distance.map(crate::store::hybrid::cosine_from_distance),
                                hit.strong_lexical,
                                case.query
                            );
                        }
                    }
                }
                if strict {
                    let bound = crate::store::hybrid::distance_bound(floor);
                    hits.retain(|hit| hit.distance.is_some_and(|distance| distance <= bound));
                }
                totals[index] +=
                    usize::from(hits.iter().any(|hit| case.expected_ids.contains(&hit.id)));
            }
        }
        println!(
            "floor/lexical matrix: 0.50 lexical={}, 0.55 lexical={}, 0.50 strict={}, 0.55 strict={}",
            totals[0], totals[1], totals[2], totals[3]
        );
        assert!(totals[0] > 0, "measurement must include relevant answers");
    }

    /// Catches: an embedded lexical hit outside the KNN pool passing automatic
    /// admission as if its embedding were still pending.
    #[tokio::test]
    #[ignore = "requires ONNX model download"]
    async fn automatic_recall_rejects_recorded_memory_outside_knn_pool() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../assets/eval/recall-watch-260.json")).unwrap();
        let prompt = fixture["prompt"].as_str().unwrap();
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_limit = 5;
            config.hooks.recall_holdout_rate = 0.0;
        });
        ensure_handle_context(&handle).await.unwrap();
        let svc = crate::llm::get_cached_service().expect("model");
        let query_vector = svc.embed_query(prompt).unwrap();
        {
            let guard = handle.ctx.lock().await;
            let ctx = guard.as_ref().unwrap();
            for row in fixture["memories"].as_array().unwrap() {
                let entry: memory::MemoryEntry =
                    serde_json::from_value(row["entry"].clone()).unwrap();
                memory::add_entry(&ctx.conn, &entry).unwrap();
            }
            memory::backfill_memory_embeddings(&ctx.conn).unwrap();
            // More semantic neighbors than the injection query's ten KNN slots.
            // Identical query vectors provide an independent nearest-neighbor oracle.
            for index in 0..12 {
                let mut entry: memory::MemoryEntry =
                    serde_json::from_value(fixture["memories"][0]["entry"].clone()).unwrap();
                entry.id = format!("semantic-neighbor-{index}");
                entry.title = "Semantic neighbor".into();
                entry.content = "Neighbor fixture".into();
                entry.entry_type = memory::EntryType::Topic;
                memory::add_entry(&ctx.conn, &entry).unwrap();
                let rowid: i64 = ctx
                    .conn
                    .query_row(
                        "SELECT rowid FROM memory_entries WHERE id = ?1",
                        [&entry.id],
                        |row| row.get(0),
                    )
                    .unwrap();
                crate::store::vectors::store_memory_embedding(
                    &ctx.conn,
                    rowid,
                    &query_vector,
                    "AllMiniLML6V2",
                )
                .unwrap();
            }
        }
        let output = hook_user_prompt_submit_impl(&handle, prompt).await;
        let body = additional_context(&output);
        for row in fixture["memories"].as_array().unwrap() {
            assert!(
                !body.contains(row["entry"]["id"].as_str().unwrap()),
                "unrelated embedded memory outside KNN reached hook: {output}"
            );
        }
        assert!(
            body.contains("semantic-neighbor-"),
            "positive control: {output}"
        );
        let asked = hook_user_prompt_submit_impl(&handle, &format!("* {prompt}")).await;
        assert!(
            additional_context(&asked).contains("test-janitor-aws-only"),
            "sigil retains explicit lexical recall: {asked}"
        );
    }

    /// Catches: incidental rare-term overlap bypassing the automatic cosine
    /// floor, so fresh unrelated memories from the live recall watch inject.
    #[tokio::test]
    #[ignore = "requires ONNX model download"]
    async fn automatic_recall_rejects_recorded_subfloor_memories_despite_lexical_overlap() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../assets/eval/recall-watch-260.json")).unwrap();
        let prompt = fixture["prompt"].as_str().unwrap();
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_limit = 5;
            config.hooks.recall_holdout_rate = 0.0;
        });
        ensure_handle_context(&handle).await.unwrap();
        {
            let guard = handle.ctx.lock().await;
            let ctx = guard.as_ref().unwrap();
            for row in fixture["memories"].as_array().unwrap() {
                let entry: memory::MemoryEntry =
                    serde_json::from_value(row["entry"].clone()).unwrap();
                memory::add_entry(&ctx.conn, &entry).unwrap();
            }
            memory::backfill_memory_embeddings(&ctx.conn).unwrap();
        }
        seed_document(
            &handle,
            "recall-watch.md",
            "Recall watch",
            "Recall watch records hook events and recall stats.",
        )
        .await;
        let output = hook_user_prompt_submit_impl(&handle, prompt).await;
        let body = additional_context(&output);
        for row in fixture["memories"].as_array().unwrap() {
            assert!(
                !body.contains(row["entry"]["id"].as_str().unwrap()),
                "recorded unrelated memory reached hook additionalContext: {output}"
            );
        }
        assert!(
            body.contains("recall-watch.md"),
            "relevant document must inject: {output}"
        );
        let asked = hook_user_prompt_submit_impl(&handle, &format!("* {prompt}")).await;
        for row in fixture["memories"].as_array().unwrap() {
            assert!(
                additional_context(&asked).contains(row["entry"]["id"].as_str().unwrap()),
                "sigil control must retrieve recorded memory: {asked}"
            );
        }
        let scored: Vec<memory::ScoredMemoryEntry> = fixture["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let entry: memory::MemoryEntry =
                    serde_json::from_value(row["entry"].clone()).unwrap();
                let lexical = crate::store::hybrid::strong_lexical_match(
                    prompt,
                    &format!("{}\n{}", entry.title, entry.content),
                );
                assert!(
                    lexical,
                    "control: recorded incidental overlap opens the store gate"
                );
                assert_eq!(entry.access_count, 0, "recency was not the cause");
                memory::ScoredMemoryEntry {
                    entry,
                    score: 1.0,
                    distance: Some((2.0 * (1.0 - row["cosine"].as_f64().unwrap())).sqrt() as f32),
                    strong_lexical: lexical,
                }
            })
            .collect();
        let floor = crate::config::HooksConfig::default().recall_auto_min_cosine;
        for mode in [RecallMode::Automatic, RecallMode::Shadow] {
            assert!(injectable(mode.admit_memories(scored.clone(), true, floor)).is_empty());
        }
        assert_eq!(
            injectable(RecallMode::Sigil.admit_memories(scored.clone(), true, floor)).len(),
            2,
            "explicit recall keeps its lexical admission arm"
        );
        assert_eq!(
            injectable(RecallMode::Automatic.admit_memories(scored.clone(), false, floor)).len(),
            2,
            "without an embedding, lexical evidence remains the fallback"
        );
        assert_eq!(
            injectable(RecallMode::Automatic.admit_memories(scored, true, 0.0)).len(),
            2,
            "a disabled floor stays disabled"
        );

        let docs = fixture["docs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    crate::domain::SearchResult {
                        id: 0,
                        collection: "docs".into(),
                        path: row["path"].as_str().unwrap().into(),
                        title: Some(row["title"].as_str().unwrap().into()),
                        score: 1.0,
                        snippets: vec![],
                        status: None,
                        superseded_by: None,
                        source: None,
                        read_only: false,
                        repo_root: None,
                    },
                    None,
                )
            })
            .collect();
        let admitted_docs = admit_doc_hits(docs, prompt, 0.55);
        assert!(
            admitted_docs
                .iter()
                .any(|hit| hit.path == "recall-watch.md")
        );
    }

    /// Catches: excluding the inclusive floor boundary or pending lexical
    /// memories, and admitting a known sub-floor vector through lexical overlap.
    #[tokio::test]
    #[ignore = "requires the production ONNX embedding model"]
    async fn automatic_recall_keeps_the_floor_boundary_and_pending_lexical_fallback() {
        let prompt = "what do we know about the recall_gate_fixture topic content";
        let embedding = crate::llm::get_cached_service()
            .expect("production embedding service")
            .embed_query(prompt)
            .expect("embed the hook prompt");
        let opposite: Vec<f32> = embedding.iter().map(|value| -value).collect();
        // Independent oracle: an identical vector has L2 distance zero and
        // cosine 1.0, exactly at the configured floor; its opposite is below it.
        for (shadow_mode, floor) in [(false, 1.0), (true, 1.0), (false, 0.0)] {
            let tmp = TempDir::new().unwrap();
            let handle = make_handle_with(&tmp, |config| {
                config.hooks.user_prompt_submit_require_sigil = shadow_mode;
                config.hooks.user_prompt_submit_shadow = shadow_mode;
                config.hooks.recall_auto_min_cosine = floor;
                config.hooks.recall_docs_limit = 0;
                config.hooks.recall_holdout_rate = 0.0;
                config.hooks.recall_limit = 10;
            });
            for id in ["boundary-memory", "pending-memory", "below-floor-memory"] {
                seed_memory_entry(&handle, id).await;
            }
            {
                let guard = handle.ctx.lock().await;
                let conn = &guard.as_ref().unwrap().conn;
                memory::store_entry_embedding(conn, "boundary-memory", &embedding).unwrap();
                memory::store_entry_embedding(conn, "below-floor-memory", &opposite).unwrap();
            }
            let mut shadow = None;
            let output = hook_user_prompt_submit_impl_with_dedup(
                &handle,
                prompt,
                UNKNOWN_SESSION,
                None,
                &mut shadow,
                &mut Vec::new(),
            )
            .await;
            let rows = ledger_rows(&handle).await;
            for (id, injected) in [
                ("boundary-memory", true),
                ("pending-memory", true),
                ("below-floor-memory", floor == 0.0),
            ] {
                assert!(
                    rows.iter().any(|(mode, entry_id, delivered)| {
                        mode == if shadow_mode { "shadow" } else { "automatic" }
                            && entry_id.as_deref() == Some(id)
                            && *delivered == Some(injected)
                    }),
                    "ledger must record {id} with injected={injected}: {rows:?}"
                );
            }
            if shadow_mode {
                assert_eq!(output, json!({}), "shadow must not inject: {output}");
                let row = shadow.expect("shadow output must record the admitted memories");
                assert!(row.entries.iter().any(|id| id == "boundary-memory"));
                assert!(row.entries.iter().any(|id| id == "pending-memory"));
                assert!(!row.entries.iter().any(|id| id == "below-floor-memory"));
            } else {
                let body = additional_context(&output);
                assert!(
                    body.contains("boundary-memory"),
                    "inclusive boundary: {output}"
                );
                assert!(
                    body.contains("pending-memory"),
                    "pending lexical fallback: {output}"
                );
                assert_eq!(
                    body.contains("below-floor-memory"),
                    floor == 0.0,
                    "{output}"
                );
            }
        }
    }

    /// Criterion: two thresholds, the automatic one the higher. The floor is
    /// picked by the mode, so a change to either constant cannot silently
    /// invert them.
    #[test]
    // The floors are propagated, never computed: exact equality is the claim.
    #[allow(clippy::float_cmp)]
    fn the_automatic_floor_is_the_stricter_of_the_two() {
        let cfg = crate::config::HooksConfig::default();
        let sigil_floor = crate::config::SearchMemoryConfig::default().min_recall_cosine;

        let automatic = RecallMode::Automatic.floor(&cfg, sigil_floor);
        let shadow = RecallMode::Shadow.floor(&cfg, sigil_floor);
        let sigil = RecallMode::Sigil.floor(&cfg, sigil_floor);

        assert_eq!(sigil, sigil_floor);
        assert_eq!(automatic, cfg.recall_auto_min_cosine);
        assert_eq!(
            shadow, automatic,
            "shadow must retrieve at the floor it is measuring, or it measures nothing"
        );
        assert!(
            automatic > sigil,
            "an injection nobody asked for must clear a higher bar than one that was asked for: \
             automatic {automatic}, sigil {sigil}"
        );
    }

    /// Shadow mode answers "what would flipping the default do" without
    /// flipping it: the prompt is returned untouched, and the row names the
    /// entries that would have landed in it.
    #[tokio::test]
    // `row.floor` is the configured value copied through, not a computation.
    #[allow(clippy::float_cmp)]
    async fn shadow_mode_records_the_injection_it_does_not_make() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = true;
            config.hooks.user_prompt_submit_shadow = true;
        });
        seed_memory_entry(&handle, "shadow-mem").await;

        let mut shadow = None;
        let out = hook_user_prompt_submit_impl_with_dedup(
            &handle,
            "what do we know about the recall_gate_fixture topic content",
            UNKNOWN_SESSION,
            None,
            &mut shadow,
            &mut Vec::new(),
        )
        .await;

        assert_eq!(out, json!({}), "shadow mode must inject nothing: {out}");
        let row = shadow.expect("shadow row missing for a skipped prompt");
        assert!(
            row.entries.iter().any(|id| id == "shadow-mem"),
            "the row must name what would have been injected: {:?}",
            row.entries
        );
        assert_eq!(
            row.floor, handle.config.hooks.recall_auto_min_cosine,
            "the row must say which floor produced it"
        );
    }

    /// Shadow mode must not spend the session's dedup budget: an entry it
    /// observed is still new to the sigil prompt that follows it.
    #[tokio::test]
    async fn a_shadow_run_does_not_silence_the_real_injection_after_it() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = true;
            config.hooks.user_prompt_submit_shadow = true;
        });
        seed_memory_entry(&handle, "dedup-mem").await;
        let dctx = make_dctx();
        let key = "session-under-test".to_string();
        const PROMPT: &str = "what do we know about the recall_gate_fixture topic content";

        let mut shadow = None;
        let observed = hook_user_prompt_submit_impl_with_dedup(
            &handle,
            PROMPT,
            UNKNOWN_SESSION,
            Some((&dctx, key.clone())),
            &mut shadow,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(observed, json!({}));
        assert!(
            shadow.is_some(),
            "the plain prompt should have been shadowed"
        );

        let mut ignored = None;
        let injected = hook_user_prompt_submit_impl_with_dedup(
            &handle,
            &format!("* {PROMPT}"),
            UNKNOWN_SESSION,
            Some((&dctx, key)),
            &mut ignored,
            &mut Vec::new(),
        )
        .await;
        let body = additional_context(&injected);
        assert!(
            body.contains("dedup-mem"),
            "the shadow run consumed the entry the sigil prompt needed: {body}"
        );
    }

    /// Every recall ledger row for this handle: `(mode, entry_id, injected)`,
    /// with `entry_id` `None` for a prompt that had no candidates.
    async fn ledger_rows(handle: &RepoHandle) -> Vec<(String, Option<String>, Option<bool>)> {
        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let mut stmt = conn
            .prepare(
                "SELECT p.mode, c.entry_id, c.injected FROM recall_prompts p \
                 LEFT JOIN recall_candidates c ON c.prompt_id = p.id ORDER BY p.id, c.rank",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    /// Story 182-6329. The ledger's `injected` must name exactly what the
    /// model was shown, or every precision figure built on it is wrong.
    #[tokio::test]
    async fn a_sigil_prompt_records_what_it_injected() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "led-mem").await;

        let out = hook_user_prompt_submit_impl(
            &handle,
            "* what do we know about the recall_gate_fixture topic content",
        )
        .await;
        assert!(additional_context(&out).contains("led-mem"));
        assert_eq!(
            ledger_rows(&handle).await,
            vec![("sigil".into(), Some("led-mem".into()), Some(true))]
        );
    }

    /// Shadow shows nothing, so its `injected` is what automatic recall would
    /// have injected — the figure the shadow run exists to measure.
    #[tokio::test]
    async fn a_shadow_prompt_records_the_injection_it_would_make() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = true;
            config.hooks.user_prompt_submit_shadow = true;
        });
        seed_memory_entry(&handle, "would-mem").await;
        let mut shadow = None;
        let out = hook_user_prompt_submit_impl_with_dedup(
            &handle,
            "what do we know about the recall_gate_fixture topic content",
            "s-shadow",
            None,
            &mut shadow,
            &mut Vec::new(),
        )
        .await;
        assert_eq!(out, json!({}));
        assert_eq!(
            ledger_rows(&handle).await,
            vec![("shadow".into(), Some("would-mem".into()), Some(true))]
        );
    }

    /// A prompt recall ran on but found nothing to query is the denominator
    /// of every rate: without its row, a store that answers nothing looks
    /// like one that is never asked.
    #[tokio::test]
    async fn a_prompt_with_no_query_terms_still_records_its_prompt_row() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "unasked").await;
        hook_user_prompt_submit_impl(&handle, "* ?").await;
        ensure_handle_context(&handle).await.unwrap();
        assert_eq!(
            ledger_rows(&handle).await,
            vec![("sigil".into(), None, None)]
        );
    }

    /// An entry the session already saw is offered again but not shown. It
    /// must be recorded as not injected, or settlement credits an injection
    /// that never happened.
    #[tokio::test]
    async fn a_deduplicated_entry_is_recorded_with_injected_false() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "seen-mem").await;
        let dctx = make_dctx();
        for prompt in [
            "* what do we know about the recall_gate_fixture topic content",
            "* and again the recall_gate_fixture topic content please",
        ] {
            hook_user_prompt_submit_impl_with_dedup(
                &handle,
                prompt,
                "s-dedup",
                Some((&dctx, "s-dedup".to_string())),
                &mut None,
                &mut Vec::new(),
            )
            .await;
        }
        assert_eq!(
            ledger_rows(&handle).await,
            vec![
                ("sigil".into(), Some("seen-mem".into()), Some(true)),
                ("sigil".into(), Some("seen-mem".into()), Some(false)),
            ]
        );
    }

    fn scored(id: &str, cosine: Option<f64>) -> memory::ScoredMemoryEntry {
        let entry = crate::store::memory::MemoryEntry {
            triggers: Vec::new(),
            id: id.to_string(),
            title: format!("Title for {id}"),
            content: "touches src/store/hybrid.rs and recall_limit".to_string(),
            entry_type: crate::store::memory::EntryType::Decision,
            tags: Vec::new(),
            status: crate::store::memory::EntryStatus::Active,
            created_at: 1_000_000,
            updated_at: 1_000_000,
            superseded_by: None,
            access_count: 0,
            last_accessed: None,
            source_path: None,
            confirmations: 0,
            corrections: 0,
            last_confirmed_at: None,
            last_refuted_at: None,
            source_type: crate::store::memory::SourceType::UserStatement,
            expires_at: None,
            due_at: None,
        };
        memory::ScoredMemoryEntry {
            entry,
            score: 1.0,
            // The inverse of `cosine_from_distance`: cos = 1 − d²/2.
            distance: cosine.map(|c| (2.0 * (1.0 - c)).sqrt() as f32),
            strong_lexical: false,
        }
    }

    /// The candidate floor sits below the injection floor on purpose: an entry
    /// at 0.45 is recorded, with its score, as offered and not injected.
    #[test]
    fn candidates_below_the_injection_floor_are_recorded_uninjected() {
        let observed = [
            scored("high", Some(0.72)),
            scored("low", Some(0.45)),
            scored("fts", None),
        ];
        let injected = vec![observed[0].entry.clone()];
        let tokens = recall_identifier_tokens("why does recall_limit change src/store/hybrid.rs");
        let rows = ledger_candidates(&observed, &injected, &tokens, observed[0].entry.created_at);

        let summary: Vec<(&str, Option<i32>, bool, u8)> = rows
            .iter()
            .map(|c| {
                (
                    c.entry_id.as_str(),
                    c.cosine.map(|v| (v * 100.0).round() as i32),
                    c.injected,
                    c.overlap,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("high", Some(72), true, 2),
                ("low", Some(45), false, 2),
                ("fts", None, false, 2)
            ]
        );
    }

    /// Story 183-1f3a end to end: a prompt injects an entry, the transcript
    /// shows the model fetching it, and Stop labels the ledger row `used`.
    #[tokio::test]
    async fn stop_labels_an_injected_entry_the_model_fetched() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "fetched-mem").await;
        hook_user_prompt_submit_impl_with_dedup(
            &handle,
            "* what do we know about the recall_gate_fixture topic content",
            "s-settle",
            None,
            &mut None,
            &mut Vec::new(),
        )
        .await;

        let later = chrono::Utc::now() + chrono::Duration::seconds(60);
        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(
            &transcript,
            format!(
                r#"{{"type":"assistant","timestamp":"{}","message":{{"content":[{{"type":"tool_use","id":"t1","name":"mcp__mdkb__get","input":{{"id":"fetched-mem"}}}}]}}}}"#,
                later.to_rfc3339()
            ),
        )
        .unwrap();
        settle_session(
            Arc::clone(&handle),
            transcript.to_string_lossy().into_owned(),
            "s-settle".into(),
        )
        .await;

        let guard = handle.ctx.lock().await;
        let outcome: Option<String> = guard
            .as_ref()
            .unwrap()
            .conn
            .query_row(
                "SELECT outcome FROM recall_candidates WHERE entry_id = 'fetched-mem'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(outcome.as_deref(), Some("used"));
    }

    /// Catches (#215-ef2e): Stop settling after only the first telemetry batch,
    /// losing or duplicating later prompts or leaving their candidates unlabelled.
    #[tokio::test]
    async fn stop_drains_a_multibatch_backlog_once_and_labels_holdout_and_trimmed_candidates() {
        use crate::store::recall_ledger::RecallCandidate;

        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let held = handle.ctx.lock().await;
        for _ in 0..129 {
            record_recall(&handle, "backlog", RecallMode::Automatic, 0.5, vec![]);
        }
        let candidates = [
            ("delivered", true, false),
            ("holdout", true, true),
            ("trimmed", false, false),
        ]
        .into_iter()
        .enumerate()
        .map(|(rank, (id, injected, holdout))| RecallCandidate {
            entry_id: id.into(),
            rank: u16::try_from(rank).unwrap(),
            cosine: Some(0.6),
            entry_type: "decision".into(),
            age_days: 0,
            overlap: 1,
            injected,
            holdout,
        })
        .collect();
        record_recall(&handle, "backlog", RecallMode::Automatic, 0.5, candidates);
        let later = (chrono::Utc::now() + chrono::Duration::seconds(60)).to_rfc3339();
        let transcript = tmp.path().join("backlog.jsonl");
        let lines: Vec<String> = ["delivered", "holdout", "trimmed"]
            .into_iter()
            .map(|id| {
                json!({
                    "type": "assistant", "timestamp": later,
                    "message": {"content": [{"type": "tool_use", "id": id,
                        "name": "mcp__mdkb__get", "input": {"id": id}}]}
                })
                .to_string()
            })
            .collect();
        std::fs::write(&transcript, lines.join("\n")).unwrap();
        let stop = tokio::spawn(settle_session(
            Arc::clone(&handle),
            transcript.to_string_lossy().into_owned(),
            "backlog".into(),
        ));
        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(10), stop)
            .await
            .unwrap()
            .unwrap();

        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let prompts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM recall_prompts WHERE session = 'backlog'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(prompts, 130, "Stop lost or duplicated queued prompts");
        let rows: Vec<(String, bool, bool, Option<String>)> = conn
            .prepare(
                "SELECT entry_id, injected, holdout, outcome FROM recall_candidates ORDER BY rank",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("delivered".into(), true, false, Some("used".into())),
                ("holdout".into(), true, true, Some("used".into())),
                ("trimmed".into(), false, false, Some("missed".into())),
            ],
            "Stop labelled candidates before the entire backlog persisted"
        );
    }

    /// Catches: a Stop-hook settle running its integrity probe while holding the
    /// repo's store slot, so the next prompt waits out a full-file scan in its
    /// context phase (#201-481e: every Stop hook invalidates the marker).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_hook_settle_does_not_hold_the_store_during_its_probe() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let db_path = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();

        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let held = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let (ctx, probes, held) = (Arc::clone(&handle.ctx), probes.clone(), held.clone());
            crate::store::heal::probe_observers::observe(
                &db_path,
                Arc::new(move || {
                    probes.fetch_add(1, Ordering::SeqCst);
                    if ctx.try_lock().is_err() {
                        held.fetch_add(1, Ordering::SeqCst);
                    }
                }),
            );
        }
        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript, "{}\n").unwrap();
        settle_session(
            Arc::clone(&handle),
            transcript.to_string_lossy().into_owned(),
            "s-probe".into(),
        )
        .await;

        assert!(probes.load(Ordering::SeqCst) >= 1, "no probe ran");
        assert_eq!(
            held.load(Ordering::SeqCst),
            0,
            "a probe started while the store slot was held"
        );
    }

    /// Catches (critic 201b r4): a daemon memory write/delete/confirm still
    /// running its full-file integrity probe while holding the repo's store
    /// slot (`run_handle_memory_mutation` probes in-slot), so the next prompt
    /// waits out the scan in its context phase.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_memory_delete_does_not_hold_the_store_during_its_probe() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let db_path = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let held = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let (ctx, probes, held) = (Arc::clone(&handle.ctx), probes.clone(), held.clone());
            crate::store::heal::probe_observers::observe(
                &db_path,
                Arc::new(move || {
                    probes.fetch_add(1, Ordering::SeqCst);
                    if ctx.try_lock().is_err() {
                        held.fetch_add(1, Ordering::SeqCst);
                    }
                }),
            );
        }
        memory_delete_impl(&handle, "no-such-entry", false)
            .await
            .unwrap();
        assert!(probes.load(Ordering::SeqCst) >= 1, "no probe ran");
        assert_eq!(
            held.load(Ordering::SeqCst),
            0,
            "a probe started while the store slot was held"
        );
    }

    /// Holds the repo's store slot the way a long mutation closure does (the
    /// watcher's doc reindex, an update, a session index), until released.
    async fn hold_slot_like_a_reindex(
        handle: &RepoHandle,
    ) -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
        ensure_handle_context(handle).await.unwrap();
        let ctx = Arc::clone(&handle.ctx);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let held = tokio::task::spawn_blocking(move || {
            crate::core::run_mutation(&ctx, "test reindex", |_| -> crate::error::Result<()> {
                started_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(std::time::Duration::from_secs(20));
                Ok(())
            });
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the mutation never took the slot");
        (release_tx, held)
    }

    /// Catches (#209-bc4b): a session-start hook locking the store slot, so it
    /// waits for the whole watcher reindex in its context phase. The reindex here
    /// only ends when the test releases it, so a hook that waits never returns.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_start_during_a_long_reindex_does_not_wait_for_it() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "warm-1").await;
        let (release, held) = hold_slot_like_a_reindex(&handle).await;

        let started = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            hook_session_start_timed(&handle, None, None),
        )
        .await;
        release.send(()).unwrap();
        held.await.unwrap();

        let (outcome, _phases) = started.expect("the session start waited for the reindex");
        assert!(
            !matches!(outcome, SessionStartOutcome::Failed(_)),
            "the read through the bypass failed: {outcome:?}"
        );
    }

    /// Catches (#209-bc4b): a prompt recall waiting for the slot, or a bypass
    /// that reads nothing (or tries to write through its read-only connection):
    /// the entry committed before the reindex began must still be recalled.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_prompt_during_a_long_reindex_recalls_without_waiting() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.telemetry.query_events = true;
        });
        seed_memory_entry(&handle, "topic-mem").await;
        let (release, held) = hold_slot_like_a_reindex(&handle).await;

        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            hook_user_prompt_submit_impl(
                &handle,
                "what do we know about the recall_gate_fixture topic content",
            ),
        )
        .await;
        release.send(()).unwrap();
        held.await.unwrap();

        let out = out.expect("the prompt waited for the reindex");
        assert!(
            additional_context(&out).contains("topic-mem"),
            "recall through the bypass found nothing: {out}"
        );
    }

    /// Catches (#209-bc4b): the telemetry writes a hook makes after its answer
    /// (hook call count, query event) being dropped when the slot is busy
    /// instead of landing once the mutation lets go, or holding the answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn hook_telemetry_written_during_a_reindex_lands_after_it() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let (release, held) = hold_slot_like_a_reindex(&handle).await;

        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            record_hook_call(&handle, "hook.session_start"),
        )
        .await
        .expect("the hook call count waited for the reindex");
        release.send(()).unwrap();
        held.await.unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let calls: i64 = {
                let guard = handle.ctx.lock().await;
                guard
                    .as_ref()
                    .unwrap()
                    .conn
                    .query_row(
                        "SELECT COALESCE(SUM(total_calls), 0) FROM sessions",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap()
            };
            if calls == 1 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the deferred hook call count never landed ({calls} calls)"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Catches (#209-bc4b): a trigger matched on a bypassed snapshot being
    /// injected without its once-per-session record (repeats every prompt), or
    /// never injected because the write had no slot to go to.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_trigger_matched_during_a_reindex_is_recorded_once() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_trigger_memory(
            &handle,
            "agent-rule",
            "Use the agent tool for subagents.",
            r#"[{"prompt_contains":"zzagent"}]"#,
        )
        .await;
        let dctx = make_dctx();
        let (release, held) = hold_slot_like_a_reindex(&handle).await;
        // No line can be certified from the bypass alone. Omission must be
        // prompt while the slot is held, and must leave the session eligible.
        let during = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            prompt_body(&dctx, &handle, "zzagent please", "bypass-session"),
        )
        .await;
        release.send(()).unwrap();
        held.await.unwrap();
        let during = during.expect("trigger injection waited for the reindex");
        assert!(!during.contains("agent-rule"), "{during}");
        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
        settle_background_slot_users(&handle).await;
        assert_eq!(recorded_trigger_injections(&handle).await, 0);
        let first = prompt_body(&dctx, &handle, "zzagent after rebuilding", "bypass-session").await;
        let repeat = prompt_body(&dctx, &handle, "zzagent again", "bypass-session").await;

        assert!(
            first.contains("mdkb memory [agent-rule]: Use the agent tool for subagents."),
            "{first}"
        );
        assert!(!repeat.contains("agent-rule"), "{repeat}");
        assert_eq!(recorded_trigger_injections(&handle).await, 1);
    }

    #[test]
    fn a_zero_holdout_rate_never_injects() {
        let picks = (0..1000u64)
            .filter(|seed| holdout_pick(0.0, seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 5).is_some())
            .count();
        assert_eq!(picks, 0);
    }

    #[test]
    fn a_full_holdout_rate_picks_one_eligible_candidate() {
        for seed in 0..1000u64 {
            let pick = holdout_pick(1.0, seed.wrapping_mul(0x9E37_79B9_7F4A_7C15), 3);
            assert!(matches!(pick, Some(0..=2)), "seed {seed}: {pick:?}");
        }
        assert_eq!(
            holdout_pick(1.0, 7, 0),
            None,
            "nothing eligible, nothing picked"
        );
    }

    /// A holdout is shown to the model and tagged, so its outcome is
    /// analysed apart; a `*` prompt never gets one.
    #[tokio::test]
    async fn automatic_recall_injects_one_tagged_holdout_and_sigil_none() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_limit = 1;
            config.hooks.recall_holdout_rate = 1.0;
        });
        seed_memory_entry(&handle, "hold-a").await;
        seed_memory_entry(&handle, "hold-b").await;
        const PROMPT: &str = "what do we know about the recall_gate_fixture topic content";

        let out = hook_user_prompt_submit_impl(&handle, PROMPT).await;
        let body = additional_context(&out);
        assert!(body.contains("hold-a") && body.contains("hold-b"), "{body}");
        hook_user_prompt_submit_impl(&handle, &format!("* {PROMPT}")).await;
        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;

        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let mut stmt = conn
            .prepare(
                "SELECT p.mode, c.injected, c.holdout FROM recall_candidates c \
                 JOIN recall_prompts p ON p.id = c.prompt_id ORDER BY p.id, c.rank",
            )
            .unwrap();
        let rows: Vec<(String, bool, bool)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        let holdouts = |mode: &str| rows.iter().filter(|r| r.0 == mode && r.2).count();
        assert_eq!(holdouts("automatic"), 1, "{rows:?}");
        assert!(
            rows.iter().filter(|r| r.2).all(|r| r.1),
            "a holdout is injected"
        );
        assert_eq!(holdouts("sigil"), 0, "{rows:?}");
    }

    /// The observation query must run below the injection floor, or the
    /// 0.40–0.50 band the ledger exists to measure is never fetched.
    #[test]
    // The floors are constants copied through `min`, not computed.
    #[allow(clippy::float_cmp)]
    fn the_observation_query_runs_at_the_candidate_floor() {
        let at = |floor: f32| {
            let recall = crate::config::SearchMemoryConfig {
                min_recall_cosine: floor,
                ..Default::default()
            };
            candidate_search_cfg(&recall).min_recall_cosine
        };
        assert_eq!(at(0.50), RECALL_CANDIDATE_FLOOR, "automatic and shadow");
        assert_eq!(at(0.40), 0.40, "sigil");
        assert_eq!(at(0.0), 0.0, "a disabled floor stays disabled");
    }

    /// Entries past `recall_limit` were offered by the store and cut by the
    /// limit; they are recorded, not injected. Without the observation query
    /// the ledger would hold only what was shown.
    #[tokio::test]
    async fn candidates_beyond_the_recall_limit_are_recorded_uninjected() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| config.hooks.recall_limit = 2);
        for i in 0..4 {
            seed_memory_entry(&handle, &format!("many-{i}")).await;
        }
        hook_user_prompt_submit_impl(
            &handle,
            "* what do we know about the recall_gate_fixture topic content",
        )
        .await;
        let rows = ledger_rows(&handle).await;
        let injected = rows.iter().filter(|r| r.2 == Some(true)).count();
        let offered = rows.iter().filter(|r| r.2 == Some(false)).count();
        assert_eq!((injected, offered), (2, 2), "{rows:?}");
    }

    /// An entry injected but not returned by the observation query (it can
    /// fall off the end of the wider limit) is still recorded as injected.
    #[test]
    fn an_injected_entry_missing_from_the_observation_is_still_recorded() {
        let injected = vec![scored("only-injected", None).entry];
        let rows = ledger_candidates(&[], &injected, &[], 0);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].injected);
    }

    /// Seed a `Prior` memory entry with explicit confirmations so the test can
    /// control its confidence() above/below the recall gate.
    async fn seed_prior_entry(handle: &RepoHandle, id: &str, confirmations: u32) {
        ensure_handle_context(handle).await.expect("init ctx");
        let ctx_guard = handle.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let now = chrono::Utc::now().timestamp();
        let entry = crate::store::memory::MemoryEntry {
            triggers: Vec::new(),
            id: id.to_string(),
            title: format!("Prior {id}"),
            content: "Prefer ripgrep over grep for codebase searches.".to_string(),
            entry_type: crate::store::memory::EntryType::Prior,
            tags: vec!["search".to_string()],
            status: crate::store::memory::EntryStatus::Active,
            created_at: now,
            updated_at: now,
            superseded_by: None,
            access_count: 0,
            last_accessed: None,
            source_path: None,
            confirmations,
            corrections: 0,
            last_confirmed_at: Some(now),
            last_refuted_at: None,
            source_type: crate::store::memory::SourceType::UserStatement,
            expires_at: None,
            due_at: None,
        };
        crate::store::memory::add_entry(&ctx.conn, &entry).expect("seed prior");
    }

    #[tokio::test]
    async fn recall_surfaces_high_confidence_prior_and_gates_low_confidence() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        // High-confidence prior: many confirmations -> confidence() >= 0.7.
        seed_prior_entry(&handle, "prior-proof-high", 5).await;
        // Fresh prior: zero confirmations -> confidence() ~0.425, below the gate.
        seed_prior_entry(&handle, "prior-proof-low", 0).await;

        // Sanity-check the confidence math the gate relies on.
        {
            let ctx_guard = handle.ctx.lock().await;
            let conn = &ctx_guard.as_ref().unwrap().conn;
            let high = crate::store::memory::get_entry(conn, "prior-proof-high")
                .unwrap()
                .unwrap();
            let low = crate::store::memory::get_entry(conn, "prior-proof-low")
                .unwrap()
                .unwrap();
            assert!(
                high.confidence() >= 0.7,
                "high prior confidence below gate: {}",
                high.confidence()
            );
            assert!(
                low.confidence() < 0.7,
                "low prior confidence not below gate: {}",
                low.confidence()
            );
        }

        let out =
            hook_user_prompt_submit_impl(&handle, "should I use ripgrep or grep for searches")
                .await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            body.contains("prior-proof-high"),
            "high-confidence prior should surface in recall: {body}"
        );
        assert!(
            !body.contains("prior-proof-low"),
            "low-confidence prior must be gated out of recall: {body}"
        );
    }

    #[tokio::test]
    async fn recall_expands_one_hop_memory_neighbors_excluding_superseded() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        // Seed A (matches the prompt); B and C do NOT match the prompt, so they can
        // only appear via edge expansion.
        seed_topic_with_content(
            &handle,
            "zephyr-runbook",
            "Zephyr calibration runbook steps",
            0,
        )
        .await;
        seed_topic_with_content(
            &handle,
            "bolt-detail",
            "Bolt torque is four newton meters",
            0,
        )
        .await;
        seed_topic_with_content(&handle, "dead-detail", "Retired coolant mixture ratio", 0).await;
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            memory_graph::add_edge(
                conn,
                "zephyr-runbook",
                "bolt-detail",
                TargetKind::Memory,
                MemoryRelation::Supports,
            )
            .unwrap();
            memory_graph::add_edge(
                conn,
                "zephyr-runbook",
                "dead-detail",
                TargetKind::Memory,
                MemoryRelation::RelatesTo,
            )
            .unwrap();
            // dead-detail is superseded → must be excluded from expansion.
            conn.execute(
                "UPDATE memory_entries SET status='superseded' WHERE id='dead-detail'",
                [],
            )
            .unwrap();
        }

        let out = hook_user_prompt_submit_impl(&handle, "zephyr calibration runbook").await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            body.contains("zephyr-runbook"),
            "seed A should recall: {body}"
        );
        assert!(
            body.contains("bolt-detail"),
            "neighbor B should be expanded: {body}"
        );
        assert!(
            body.contains("(via supports)"),
            "neighbor annotated with relation: {body}"
        );
        assert!(
            !body.contains("dead-detail"),
            "superseded neighbor must be excluded: {body}"
        );
    }

    /// Seed `n` entries (`n0`..) where `n0` has 3 embedded outgoing neighbors,
    /// then return the fastest of 100 ranked expansions in microseconds. The
    /// minimum is the sample least disturbed by box load, so it tracks how the
    /// cost scales with `n`.
    fn expand_latency_us(conn: &rusqlite::Connection, n: usize) -> u128 {
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..n {
            tx.execute(
                "INSERT INTO memory_entries (id, title, content, entry_type, created_at, updated_at)
                 VALUES (?1, ?2, 'body', 'topic', 1, 1)",
                rusqlite::params![format!("n{i}"), format!("Title {i}")],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        for j in 1..=3 {
            memory_graph::add_edge(
                conn,
                "n0",
                &format!("n{j}"),
                TargetKind::Memory,
                MemoryRelation::Supports,
            )
            .unwrap();
            let bytes = [j as f32, 1.0_f32]
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>();
            conn.execute(
                "INSERT INTO memory_embeddings (memory_rowid, embedding, model, created_at)
                 SELECT rowid, ?1, 'AllMiniLML6V2', 1 FROM memory_entries WHERE id=?2",
                rusqlite::params![bytes, format!("n{j}")],
            )
            .unwrap();
        }
        let seeds = vec![memory::get_entry(conn, "n0").unwrap().unwrap()];
        let mut samples = Vec::with_capacity(100);
        for _ in 0..100 {
            let t = std::time::Instant::now();
            let out = expand_recall_neighbors(
                conn,
                &seeds,
                2,
                3,
                Some(&crate::llm::embeddings::Vector::minilm(&[1.0, 0.0])),
            )
            .unwrap();
            samples.push(t.elapsed().as_micros());
            assert_eq!(out.len(), 3, "must expand exactly the 3 capped neighbors");
        }
        samples.into_iter().min().unwrap()
    }

    #[test]
    fn code_index_hits_block_states_what_it_hid() {
        use crate::code::symbol::{Symbol, Visibility};
        use crate::code::types::{FileId, Range, SymbolId, SymbolKind};

        let sym = |path: &str, line: u32| Symbol {
            id: SymbolId::new(1).unwrap(),
            name: "handler".into(),
            kind: SymbolKind::Function,
            file_id: FileId::new(1).unwrap(),
            range: Range::new(line, 0, line, 1),
            file_path: path.into(),
            signature: None,
            doc_comment: None,
            module_path: None,
            visibility: Visibility::Public,
            scope_context: None,
        };
        let six: Vec<Symbol> = (0..6).map(|i| sym("a.rs", i * 10)).collect();

        // Truncated: the block must say so. A hook that silently showed 5 of 6
        // taught the agent that there were 5.
        let block = render_code_index_hits("handler", &six, 5);
        assert_eq!(block.matches("- a.rs:").count(), 5);
        assert!(block.contains("and 1 more"), "{block}");

        // Not truncated: no claim about hidden definitions.
        let block = render_code_index_hits("handler", &six[..3], 5);
        assert_eq!(block.matches("- a.rs:").count(), 3);
        assert!(!block.contains("more definition"), "{block}");

        // 0-based tree-sitter rows are displayed 1-based.
        assert!(block.contains("- a.rs:1 "), "{block}");
    }

    #[test]
    fn a_non_rust_call_answer_discloses_that_receiver_inference_is_rust_only() {
        use crate::code::storage::TIER_UNPLACED;
        use crate::core::code::UnplacedCalls;

        let unknown = UnplacedCalls {
            external: Vec::new(),
            unknown: vec!["fetch".to_string()],
        };
        let none = UnplacedCalls::default();

        // A TypeScript method call whose receiver nothing inferred: the reader
        // is about to trust a name match, so say what placed it.
        let note = receiver_inference_note("src/api/client.ts", &unknown, &[]);
        assert!(note.contains("Rust only"), "{note}");
        assert!(note.contains("written name alone"), "{note}");

        // Same file, but the call did resolve — on the bare name, at the
        // unplaced tier. Equally in need of the disclosure.
        assert_ne!(
            receiver_inference_note("src/api/client.ts", &none, &[(TIER_UNPLACED, false)]),
            ""
        );

        // Rust: inference ran. An unplaced call there means it ran and failed,
        // which `unplaced_suffix` already reports.
        assert_eq!(
            receiver_inference_note("src/store/vectors.rs", &unknown, &[(TIER_UNPLACED, false)]),
            ""
        );

        // Non-Rust, but every call landed at a near tier through a written
        // qualifier: as trustworthy as Rust, so the note would be noise.
        assert_eq!(
            receiver_inference_note("src/api/client.ts", &none, &[(1, true)]),
            ""
        );
    }

    #[test]
    fn expand_recall_neighbors_does_not_count_as_a_read() {
        // Expansion is the machine following an edge, not the agent reading the
        // entry. Counting it would feed `access_recency_score` — the third RRF
        // signal — from the injection itself: an entry would become more likely
        // to be injected because it was injected, with no new evidence.
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::schema::init_schema(&conn).unwrap();
        for i in 0..2 {
            conn.execute(
                "INSERT INTO memory_entries (id, title, content, entry_type, created_at, updated_at)
                 VALUES (?1, ?2, 'body', 'topic', 1, 1)",
                rusqlite::params![format!("n{i}"), format!("Title {i}")],
            )
            .unwrap();
        }
        memory_graph::add_edge(
            &conn,
            "n0",
            "n1",
            TargetKind::Memory,
            MemoryRelation::Supports,
        )
        .unwrap();
        // Read the seed WITHOUT tracking so the assertion below measures only
        // what expansion did.
        let seeds = vec![
            memory::get_entry_without_tracking(&conn, "n0")
                .unwrap()
                .unwrap(),
        ];

        assert_eq!(
            expand_recall_neighbors(&conn, &seeds, 2, 3, None)
                .unwrap()
                .len(),
            1
        );

        let neighbor = memory::get_entry_without_tracking(&conn, "n1")
            .unwrap()
            .unwrap();
        assert_eq!(
            neighbor.access_count, 0,
            "expansion must not increment the neighbor's access_count"
        );
        assert!(
            neighbor.last_accessed.is_none(),
            "expansion must not stamp last_accessed"
        );
    }

    #[test]
    fn expand_recall_neighbors_respects_config_caps() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::schema::init_schema(&conn).unwrap();
        for i in 0..4 {
            conn.execute(
                "INSERT INTO memory_entries (id, title, content, entry_type, created_at, updated_at)
                 VALUES (?1, ?2, 'body', 'topic', 1, 1)",
                rusqlite::params![format!("n{i}"), format!("Title {i}")],
            )
            .unwrap();
        }
        for j in 1..=3 {
            memory_graph::add_edge(
                &conn,
                "n0",
                &format!("n{j}"),
                TargetKind::Memory,
                MemoryRelation::Supports,
            )
            .unwrap();
        }
        let seeds = vec![memory::get_entry(&conn, "n0").unwrap().unwrap()];

        // Defaults (2 seeds, 3 neighbors) surface all three edges.
        assert_eq!(
            expand_recall_neighbors(&conn, &seeds, 2, 3, None)
                .unwrap()
                .len(),
            3
        );
        // A tighter neighbor cap truncates.
        assert_eq!(
            expand_recall_neighbors(&conn, &seeds, 2, 1, None)
                .unwrap()
                .len(),
            1
        );
        // Zero seeds disables expansion entirely.
        assert_eq!(
            expand_recall_neighbors(&conn, &seeds, 0, 3, None)
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn memory_expansion_picks_an_older_relevant_neighbor_before_newer_edges() {
        crate::store::vectors::init_sqlite_vec();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::schema::init_schema(&conn).unwrap();
        crate::store::vectors::init_vector_schema(&conn).unwrap();
        for id in ["seed", "relevant", "newer-a", "newer-b"] {
            conn.execute(
                "INSERT INTO memory_entries (id, title, content, entry_type, created_at, updated_at)
                 VALUES (?1, ?1, 'body', 'topic', 1, 1)",
                [id],
            )
            .unwrap();
        }
        for (id, timestamp, vector) in [
            ("relevant", 1, [1.0_f32, 0.0]),
            ("newer-a", 2, [0.0, 1.0]),
            ("newer-b", 3, [0.0, -1.0]),
        ] {
            memory_graph::add_edge(
                &conn,
                "seed",
                id,
                TargetKind::Memory,
                MemoryRelation::Supports,
            )
            .unwrap();
            conn.execute(
                "UPDATE memory_edges SET created_at=?1 WHERE source_id='seed' AND target_ref=?2",
                rusqlite::params![timestamp, id],
            )
            .unwrap();
            let bytes = vector
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>();
            conn.execute(
                "INSERT INTO memory_embeddings (memory_rowid, embedding, model, created_at)
                 SELECT rowid, ?1, 'AllMiniLML6V2', 1 FROM memory_entries WHERE id=?2",
                rusqlite::params![bytes, id],
            )
            .unwrap();
        }
        let seeds = vec![
            memory::get_entry_without_tracking(&conn, "seed")
                .unwrap()
                .unwrap(),
        ];

        let out = expand_recall_neighbors(
            &conn,
            &seeds,
            1,
            1,
            Some(&crate::llm::embeddings::Vector::minilm(&[1.0, 0.0])),
        )
        .unwrap();
        assert_eq!(
            out,
            ["- [relevant] relevant (via supports)"],
            "identical vector has cosine 1; both newer orthogonal vectors have cosine 0"
        );

        let cold = expand_recall_neighbors(&conn, &seeds, 1, 1, None).unwrap();
        assert_eq!(
            cold,
            ["- [newer-b] newer-b (via supports)"],
            "without a prompt embedding, newest edge wins deterministically"
        );
        conn.execute(
            "UPDATE memory_embeddings SET embedding=X'010203' WHERE memory_rowid=(SELECT rowid FROM memory_entries WHERE id='newer-b')",
            [],
        )
        .unwrap();
        assert_eq!(
            expand_recall_neighbors(
                &conn,
                &seeds,
                1,
                1,
                Some(&crate::llm::embeddings::Vector::minilm(&[1.0, 0.0]))
            )
            .unwrap(),
            ["- [relevant] relevant (via supports)"],
            "malformed newer vector cannot outrank a measured match"
        );
    }

    #[test]
    fn a_zero_vector_has_no_relevance_score() {
        let zero = [0.0_f32, 0.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(graph_neighbor_cosine(&zero, &[1.0, 0.0]), None);
    }

    /// The best-ranked neighbor of `seed.md`, as `(path, relation)`.
    fn top_neighbor(conn: &rusqlite::Connection, query: Option<&[f32]>) -> Vec<(String, String)> {
        doc_graph_neighbors(
            conn,
            &["seed.md".into()],
            &std::collections::HashSet::new(),
            query.map(crate::llm::embeddings::Vector::minilm).as_ref(),
        )
        .unwrap()
        .into_iter()
        .take(1)
        .map(|(path, relation, _)| (path, relation))
        .collect()
    }

    #[test]
    fn graph_neighbor_cosine_scores_only_comparable_nonzero_vectors() {
        let bytes = |v: &[f32]| {
            v.iter()
                .copied()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>()
        };
        // A zero prompt vector carries no relevance; it must not read as a measured 0.0.
        assert_eq!(
            graph_neighbor_cosine(&bytes(&[1.0, 0.0]), &[0.0, 0.0]),
            None
        );
        assert_eq!(
            graph_neighbor_cosine(&bytes(&[0.0, 0.0]), &[1.0, 0.0]),
            None
        );
        // Dimension mismatch and empty prompt vectors are unscored.
        assert_eq!(
            graph_neighbor_cosine(&bytes(&[1.0, 0.0, 0.0]), &[1.0, 0.0]),
            None
        );
        assert_eq!(
            graph_neighbor_cosine(&bytes(&[1.0, 0.0]), &[1.0, 0.0, 0.0]),
            None
        );
        assert_eq!(graph_neighbor_cosine(&[], &[]), None);
        // A non-finite component is not a score.
        assert_eq!(
            graph_neighbor_cosine(&bytes(&[f32::NAN, 1.0]), &[1.0, 0.0]),
            None
        );
        // Hand-computed cosines: identical 1, orthogonal 0, opposite -1, 45 degrees 1/sqrt(2).
        assert_eq!(
            graph_neighbor_cosine(&bytes(&[2.0, 0.0]), &[1.0, 0.0]),
            Some(1.0)
        );
        assert_eq!(
            graph_neighbor_cosine(&bytes(&[0.0, 1.0]), &[1.0, 0.0]),
            Some(0.0)
        );
        assert_eq!(
            graph_neighbor_cosine(&bytes(&[-1.0, 0.0]), &[1.0, 0.0]),
            Some(-1.0)
        );
        let diagonal = graph_neighbor_cosine(&bytes(&[1.0, 1.0]), &[1.0, 0.0]).unwrap();
        assert!((diagonal - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);
    }

    #[test]
    fn memory_expansion_skips_recalled_entries_and_lists_a_shared_target_once() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::schema::init_schema(&conn).unwrap();
        for id in ["seed-a", "seed-b", "shared"] {
            conn.execute(
                "INSERT INTO memory_entries (id, title, content, entry_type, created_at, updated_at)
                 VALUES (?1, ?1, 'body', 'topic', 1, 1)",
                [id],
            )
            .unwrap();
        }
        for (from, to) in [
            ("seed-a", "seed-b"),
            ("seed-a", "shared"),
            ("seed-b", "shared"),
        ] {
            memory_graph::add_edge(
                &conn,
                from,
                to,
                TargetKind::Memory,
                MemoryRelation::Supports,
            )
            .unwrap();
        }
        let seeds: Vec<_> = ["seed-a", "seed-b"]
            .iter()
            .map(|id| {
                memory::get_entry_without_tracking(&conn, id)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        assert_eq!(
            expand_recall_neighbors(&conn, &seeds, 2, 5, None).unwrap(),
            ["- [shared] shared (via supports)"],
            "seed-b is already in the results and shared is reachable from both seeds"
        );
    }

    #[test]
    fn document_expansion_picks_an_older_relevant_neighbor_before_newer_edges() {
        crate::store::vectors::init_sqlite_vec();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::schema::init_schema(&conn).unwrap();
        crate::store::vectors::init_vector_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO collections (name, path, pattern, created_at, updated_at)
             VALUES ('docs', '.', '**/*.md', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO collections (name, path, pattern, created_at, updated_at)
             VALUES ('other', './other', '**/*.md', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO content (hash, body, created_at) VALUES ('h', 'body', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO documents (collection, relative_path, hash, file_modified_at, indexed_at)
             VALUES ('other', 'relevant.md', 'h', 1, 1)",
            [],
        )
        .unwrap();
        let unrelated_duplicate = conn.last_insert_rowid();
        let orthogonal = [0.0_f32, 1.0]
            .into_iter()
            .chain(std::iter::repeat_n(0.0, 382))
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        conn.execute(
            "INSERT INTO embeddings (document_id, embedding, model, created_at)
             VALUES (?1, ?2, 'AllMiniLML6V2', 1)",
            rusqlite::params![unrelated_duplicate, orthogonal],
        )
        .unwrap();
        for id in ["seed", "relevant", "newer-a", "newer-b"] {
            conn.execute(
                "INSERT INTO documents (collection, relative_path, hash, file_modified_at, indexed_at)
                 VALUES ('docs', ?1, 'h', 1, 1)",
                [format!("{id}.md")],
            )
            .unwrap();
        }
        let seed_id: i64 = conn
            .query_row(
                "SELECT id FROM documents WHERE relative_path='seed.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let relevant_id: i64 = conn
            .query_row(
                "SELECT id FROM documents WHERE collection='docs' AND relative_path='relevant.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        crate::store::graph::add_alias(&conn, relevant_id, "relevant-alias", "id").unwrap();
        for (id, timestamp, vector) in [
            ("relevant", 1, [1.0_f32, 0.0]),
            ("newer-a", 2, [0.0, 1.0]),
            ("newer-b", 3, [0.0, -1.0]),
        ] {
            let path = format!("{id}.md");
            let edge_ref = if id == "relevant" {
                "relevant-alias"
            } else {
                &path
            };
            crate::store::graph::add_edge(
                &conn,
                seed_id,
                edge_ref,
                "related",
                crate::store::graph::KIND_FRONTMATTER,
                None,
            )
            .unwrap();
            conn.execute(
                "UPDATE edges SET created_at=?1 WHERE source_doc_id=?2 AND target_ref=?3",
                rusqlite::params![timestamp, seed_id, edge_ref],
            )
            .unwrap();
            let bytes = vector
                .into_iter()
                .chain(std::iter::repeat_n(0.0, 382))
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>();
            conn.execute(
                "INSERT INTO embeddings (document_id, embedding, model, created_at)
                 SELECT id, ?1, 'AllMiniLML6V2', 1 FROM documents
                 WHERE collection='docs' AND relative_path=?2",
                rusqlite::params![bytes, path],
            )
            .unwrap();
        }

        // Retrieval fixtures use the supported model width and identity; the
        // first two coordinates still provide the independent cosine oracle.
        let mut query = vec![0.0; 384];
        query[0] = 1.0;
        let out = top_neighbor(&conn, Some(&query));
        assert_eq!(
            out,
            [("relevant.md".into(), "related".into())],
            "identical vector has cosine 1; both newer orthogonal vectors have cosine 0"
        );

        let cold = top_neighbor(&conn, None);
        assert_eq!(cold, [("newer-b.md".into(), "related".into())]);
        query[0] = f32::NAN;
        assert_eq!(
            top_neighbor(&conn, Some(&query)),
            cold,
            "non-finite query scores fall back to stable edge order"
        );
    }

    /// A neighbour already among the injected ids, or reached by two edges,
    /// is listed at most once and never when it was already shown.
    #[test]
    fn document_expansion_skips_shown_paths_and_lists_a_target_once() {
        crate::store::vectors::init_sqlite_vec();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::schema::init_schema(&conn).unwrap();
        crate::store::vectors::init_vector_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO collections (name, path, pattern, created_at, updated_at)
             VALUES ('docs', '.', '**/*.md', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO content (hash, body, created_at) VALUES ('h', 'body', 1)",
            [],
        )
        .unwrap();
        for id in ["seed", "shown", "fresh"] {
            conn.execute(
                "INSERT INTO documents (collection, relative_path, hash, file_modified_at, indexed_at)
                 VALUES ('docs', ?1, 'h', 1, 1)",
                [format!("{id}.md")],
            )
            .unwrap();
        }
        let seed_id: i64 = conn
            .query_row(
                "SELECT id FROM documents WHERE relative_path='seed.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        for (target, relation) in [
            ("shown.md", "related"),
            ("fresh.md", "related"),
            ("fresh.md", "cites"),
        ] {
            crate::store::graph::add_edge(
                &conn,
                seed_id,
                target,
                relation,
                crate::store::graph::KIND_FRONTMATTER,
                None,
            )
            .unwrap();
        }

        let shown = std::collections::HashSet::from(["shown.md".to_string()]);
        let out = doc_graph_neighbors(&conn, &["seed.md".into()], &shown, None).unwrap();
        let paths: Vec<&str> = out.iter().map(|(path, _, _)| path.as_str()).collect();
        assert_eq!(
            paths,
            ["fresh.md"],
            "shown.md was injected already; fresh.md has two edges"
        );
    }

    #[tokio::test]
    async fn recall_expansion_is_o1_in_corpus_size_and_fast() {
        // Expansion is bounded (≤2 seeds × one indexed outgoing SELECT + ≤3 PK
        // resolves), so its cost must not scale with corpus size. Catches: a
        // neighbor resolve or edge lookup that scans the entries table (O(n)).
        // Asserted as a ratio between two corpus sizes, never as a wall-clock
        // budget, so box load moves both sides and not the verdict.
        let big_tmp = TempDir::new().unwrap();
        let big = make_handle(&big_tmp);
        ensure_handle_context(&big).await.expect("ctx");
        let big_us = {
            let g = big.ctx.lock().await;
            expand_latency_us(&g.as_ref().unwrap().conn, 20_000)
        };

        let small_tmp = TempDir::new().unwrap();
        let small = make_handle(&small_tmp);
        ensure_handle_context(&small).await.expect("ctx");
        let small_us = {
            let g = small.ctx.lock().await;
            expand_latency_us(&g.as_ref().unwrap().conn, 10)
        };
        eprintln!("ranked graph expansion min: 20k={big_us}us 10={small_us}us");

        // A flat cost gives a ratio near 1; a scan over 2000x the rows gives
        // far more than 10.
        assert!(
            big_us <= small_us.max(1) * 10,
            "expansion appears to scale with corpus size: 20k={big_us}us vs 10={small_us}us"
        );
    }

    #[tokio::test]
    async fn recall_marks_stale_dependency_and_leaves_healthy_clean() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        seed_topic_with_content(
            &handle,
            "gizmo-derived",
            "Gizmo handshake uses protocol alpha",
            0,
        )
        .await;
        seed_topic_with_content(&handle, "gizmo-base", "Protocol alpha internal notes", 0).await;
        seed_topic_with_content(&handle, "gizmo-clean", "Gizmo handshake retry policy", 0).await;
        seed_topic_with_content(&handle, "clean-base", "Retry backoff internal notes", 0).await;
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            memory_graph::add_edge(
                conn,
                "gizmo-derived",
                "gizmo-base",
                TargetKind::Memory,
                MemoryRelation::DerivedFrom,
            )
            .unwrap();
            memory_graph::add_edge(
                conn,
                "gizmo-clean",
                "clean-base",
                TargetKind::Memory,
                MemoryRelation::DerivedFrom,
            )
            .unwrap();
            // Supersede only gizmo-base → gizmo-derived becomes STALE-DEP; gizmo-clean stays clean.
            conn.execute(
                "UPDATE memory_entries SET status='superseded' WHERE id='gizmo-base'",
                [],
            )
            .unwrap();
        }

        let out = hook_user_prompt_submit_impl(&handle, "gizmo handshake protocol retry").await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            body.contains("[STALE-DEP] [gizmo-derived]"),
            "stale dep must be flagged: {body}"
        );
        assert!(
            !body.contains("[STALE-DEP] [gizmo-clean]"),
            "healthy dep must render clean: {body}"
        );

        // The flag is read-only: stored status/confidence of the flagged entry is untouched.
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let e = memory::get_entry(conn, "gizmo-derived").unwrap().unwrap();
        assert_eq!(
            e.status,
            memory::EntryStatus::Active,
            "STALE-DEP must not mutate status"
        );
    }

    #[tokio::test]
    async fn warmup_marks_stale_dependency() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        seed_topic_with_content(&handle, "warm-derived", "Deployment checklist", 100).await;
        seed_topic_with_content(&handle, "warm-base", "Old deploy step", 0).await;
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            memory_graph::add_edge(
                conn,
                "warm-derived",
                "warm-base",
                TargetKind::Memory,
                MemoryRelation::DerivedFrom,
            )
            .unwrap();
            conn.execute(
                "UPDATE memory_entries SET status='superseded' WHERE id='warm-base'",
                [],
            )
            .unwrap();
        }

        let out = hook_session_start_impl(&handle, None).await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            body.contains("[STALE-DEP]"),
            "warmup must flag the stale entry: {body}"
        );
        assert!(
            body.contains("warm-derived"),
            "flagged entry present: {body}"
        );
    }

    #[tokio::test]
    async fn warmup_injects_newest_handoff_body_and_excludes_handoff_from_list() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        // A substantive handoff (full body) plus a topic for the compact list.
        let handoff_body = format!(
            "---\nsession: abc\n---\n# Session Handoff\n\n{}",
            "Pending: finish the warmup body injection work. ".repeat(4)
        );
        {
            ensure_handle_context(&handle).await.expect("init ctx");
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            let now = chrono::Utc::now().timestamp();
            let handoff = crate::store::memory::MemoryEntry {
                triggers: Vec::new(),
                id: "handoff-2026-07-07-deadbeef".into(),
                // A deliberately truncated title (as journal-cli.js writes it) —
                // it must NOT surface; the full body must.
                title: "Committed KG stories: wiz compact-guard hermetic f".into(),
                content: handoff_body.clone(),
                entry_type: crate::store::memory::EntryType::Handoff,
                tags: vec!["handoff".into(), "session-abc".into()],
                status: crate::store::memory::EntryStatus::Active,
                created_at: now,
                updated_at: now,
                superseded_by: None,
                access_count: 0,
                last_accessed: Some(now),
                source_path: None,
                confirmations: 0,
                corrections: 0,
                last_confirmed_at: None,
                last_refuted_at: None,
                source_type: crate::store::memory::SourceType::UserStatement,
                expires_at: None,
                due_at: None,
            };
            crate::store::memory::add_entry(conn, &handoff).expect("seed handoff");
        }
        seed_topic_with_content(&handle, "topic-x", "Deployment checklist", 50).await;

        let out = hook_session_start_impl(&handle, None).await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            body.contains("## Last session handoff"),
            "newest handoff body block injected: {body}"
        );
        assert!(
            body.contains("Pending: finish the warmup body injection work"),
            "full handoff body present (not the truncated title): {body}"
        );
        assert!(
            !body.contains("[handoff]"),
            "handoff must not appear as a compact title-line: {body}"
        );
        assert!(
            !body.contains("handoff-2026-07-07-deadbeef"),
            "handoff id excluded from compact list: {body}"
        );
        assert!(
            body.contains("topic-x"),
            "non-handoff entry still listed: {body}"
        );
    }

    /// Seed a handoff tagged for `project`, `age_days` old, into the store.
    async fn seed_project_handoff(handle: &RepoHandle, project: &str, age_days: i64) {
        ensure_handle_context(handle).await.expect("init ctx");
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let ts = chrono::Utc::now().timestamp() - age_days * 86_400;
        let entry = crate::store::memory::MemoryEntry {
            triggers: Vec::new(),
            id: format!("handoff-{project}"),
            title: format!("Session handoff for {project}"),
            content: format!(
                "---\nsession: {project}\n---\n# Session Handoff\n\n{}",
                format!("Pending work on the {project} project. ").repeat(3)
            ),
            entry_type: crate::store::memory::EntryType::Handoff,
            tags: vec!["handoff".to_string(), project.to_string()],
            status: crate::store::memory::EntryStatus::Active,
            created_at: ts,
            updated_at: ts,
            superseded_by: None,
            access_count: 0,
            last_accessed: Some(ts),
            source_path: None,
            confirmations: 0,
            corrections: 0,
            last_confirmed_at: None,
            last_refuted_at: None,
            source_type: crate::store::memory::SourceType::UserStatement,
            expires_at: None,
            due_at: None,
        };
        crate::store::memory::add_entry(conn, &entry).expect("seed handoff");
    }

    /// Register `name` as a collection — the store's own statement that this
    /// subfolder is a project, which is what `project_scope_token` keys off.
    async fn register_collection(handle: &RepoHandle, name: &str) {
        ensure_handle_context(handle).await.expect("init ctx");
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let now = chrono::Utc::now().timestamp();
        collections::add_collection(
            conn,
            &crate::domain::Collection {
                name: name.to_string(),
                path: name.to_string(),
                pattern: "**/*.md".to_string(),
                source: "manual".to_string(),
                created_at: now,
                updated_at: now,
            },
        )
        .expect("register collection");
    }

    /// One store, many projects: a session inside `lattice/` must be anchored by
    /// lattice's handoff, never by the globally newest one from another project.
    #[tokio::test]
    async fn warmup_injects_the_in_scope_handoff_not_another_projects() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        register_collection(&handle, "lattice").await;
        register_collection(&handle, "riscosity").await;
        seed_project_handoff(&handle, "lattice", 4).await;
        seed_project_handoff(&handle, "riscosity", 1).await; // newest overall

        let cwd = handle.root.join("lattice");
        let out = hook_session_start_impl(&handle, Some(&cwd)).await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");

        assert!(
            body.contains("Pending work on the lattice project"),
            "in-scope handoff injected: {body}"
        );
        assert!(
            !body.contains("Pending work on the riscosity project"),
            "another project's handoff must never be injected: {body}"
        );
    }

    /// A project with no handoff of its own gets NO handoff block: a foreign
    /// handoff is worse than none.
    #[tokio::test]
    async fn warmup_injects_no_handoff_when_the_project_has_none() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        register_collection(&handle, "lattice").await;
        register_collection(&handle, "riscosity").await;
        seed_project_handoff(&handle, "riscosity", 1).await;
        seed_topic_with_content(&handle, "topic-x", "Deployment checklist", 50).await;

        let cwd = handle.root.join("lattice");
        let out = hook_session_start_impl(&handle, Some(&cwd)).await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");

        assert!(
            !body.contains("## Last session handoff"),
            "no in-scope handoff → no handoff block: {body}"
        );
        assert!(
            !body.contains("Pending work on the riscosity project"),
            "the out-of-scope handoff body must not leak: {body}"
        );
        assert!(
            body.contains("topic-x"),
            "the rest of warmup is unaffected: {body}"
        );
    }

    /// End-to-end proof that the resolved scope reaches the ranker: a session in
    /// `lattice/` sees its own entry first, and still sees the hotter foreign one.
    #[tokio::test]
    async fn warmup_lists_the_in_scope_entry_first_without_dropping_the_rest() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        register_collection(&handle, "lattice").await;
        seed_topic_with_content(&handle, "riscosity-hot", "Proxy retry budget", 99).await;
        seed_topic_with_content(&handle, "lattice-cold", "OTR reformat rules", 1).await;
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            conn.execute(
                r#"UPDATE memory_entries SET tags='["lattice"]' WHERE id='lattice-cold'"#,
                [],
            )
            .unwrap();
            conn.execute(
                r#"UPDATE memory_entries SET tags='["riscosity"]' WHERE id='riscosity-hot'"#,
                [],
            )
            .unwrap();
        }

        let cwd = handle.root.join("lattice");
        let out = hook_session_start_impl(&handle, Some(&cwd)).await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");

        let in_scope = body.find("lattice-cold").expect("in-scope entry listed");
        let out_of_scope = body
            .find("riscosity-hot")
            .expect("out-of-scope entry still listed — bias, not filter");
        assert!(
            in_scope < out_of_scope,
            "in-scope entry ranks above the hotter foreign one: {body}"
        );
    }

    /// An unregistered subfolder is not a project: warmup stays global, so the
    /// newest handoff overall is still the anchor (pre-scoping behaviour).
    #[tokio::test]
    async fn warmup_falls_back_to_the_newest_handoff_when_cwd_is_not_a_project() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        register_collection(&handle, "lattice").await;
        seed_project_handoff(&handle, "lattice", 4).await;
        seed_project_handoff(&handle, "riscosity", 1).await;

        let cwd = handle.root.join("scratch");
        let out = hook_session_start_impl(&handle, Some(&cwd)).await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");

        assert!(
            body.contains("Pending work on the riscosity project"),
            "unscoped → newest handoff overall: {body}"
        );
    }

    /// Seed a Topic entry with caller-supplied content (so it can match a
    /// recall/warmup query) and an explicit `access_count` (so warmup ranking
    /// can be exercised deterministically).
    async fn seed_topic_with_content(
        handle: &RepoHandle,
        id: &str,
        content: &str,
        access_count: u64,
    ) {
        ensure_handle_context(handle).await.expect("init ctx");
        let ctx_guard = handle.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let now = chrono::Utc::now().timestamp();
        let entry = crate::store::memory::MemoryEntry {
            triggers: Vec::new(),
            id: id.to_string(),
            title: format!("Title for {id}"),
            content: content.to_string(),
            entry_type: crate::store::memory::EntryType::Topic,
            tags: vec![],
            status: crate::store::memory::EntryStatus::Active,
            created_at: now,
            updated_at: now,
            superseded_by: None,
            access_count,
            last_accessed: Some(now),
            source_path: None,
            confirmations: 0,
            corrections: 0,
            last_confirmed_at: None,
            last_refuted_at: None,
            source_type: crate::store::memory::SourceType::UserStatement,
            expires_at: None,
            due_at: None,
        };
        crate::store::memory::add_entry(&ctx.conn, &entry).expect("seed topic");
    }

    /// Build a primary store nested under `parent_tmp` and return its handle.
    fn nested_primary(parent_tmp: &TempDir, name: &str) -> Arc<RepoHandle> {
        nested_handle(parent_tmp, name, |_| {})
    }

    /// Isolation proof: a curated high-confidence prior living ONLY in an
    /// ancestor store must not surface in a child repo's automatic recall.
    #[tokio::test]
    async fn recall_ignores_ancestor_prior_despite_full_child_quota() {
        let tmp = TempDir::new().unwrap();

        // Parent (ancestor) holds the curated high-confidence prior.
        let parent = make_handle(&tmp);
        seed_prior_entry(&parent, "ancestor-curated-prior", 8).await;

        // Child fills the entire recall quota with matching entries.
        let primary = nested_primary(&tmp, "nested-repo");
        let limit = primary.config.hooks.recall_limit.max(1);
        for i in 0..(limit + 2) {
            seed_topic_with_content(
                &primary,
                &format!("child-topic-{i}"),
                "Use ripgrep or grep for codebase searches.",
                0,
            )
            .await;
        }

        let out = hook_user_prompt_submit_impl(
            &primary,
            "should I use ripgrep or grep for codebase searches",
        )
        .await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            !body.contains("ancestor-curated-prior"),
            "ancestor prior leaked into child recall: {body}"
        );
    }

    /// Warmup counterpart: with a confidence floor configured, a curated
    /// ancestor prior still must not be injected into the child repo.
    #[tokio::test]
    async fn warmup_ignores_ancestor_prior_under_confidence_floor() {
        let tmp = TempDir::new().unwrap();

        // Parent (ancestor) holds the curated high-confidence prior.
        let parent = make_handle(&tmp);
        seed_prior_entry(&parent, "ancestor-warmup-prior", 8).await;

        // Child: warmup_limit hot entries (high access_count) that would fill
        // every slot, plus a tight warmup_limit and a confidence floor.
        let primary = nested_handle(&tmp, "warmup-nested", |config| {
            config.hooks.warmup_limit = 3;
            config.hooks.warmup_min_confidence = 0.3;
        });
        for i in 0..5 {
            seed_topic_with_content(&primary, &format!("hot-{i}"), "hot entry content", 100).await;
        }

        let out = hook_session_start_impl(&primary, None).await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            !body.contains("ancestor-warmup-prior"),
            "ancestor prior leaked into child warmup: {body}"
        );
    }

    /// Regression guard for the original bug: a legacy low-confidence prior
    /// (System B style — `prior-<hash>`, zero confirmations) must NOT leak into
    /// recall from an ancestor store.
    #[tokio::test]
    async fn recall_ignores_legacy_prior_from_ancestor_store() {
        let tmp = TempDir::new().unwrap();

        // Ancestor holds a legacy, low-confidence prior (would have surfaced
        // unconditionally under the old append merge).
        let parent = make_handle(&tmp);
        seed_prior_entry(&parent, "prior-deadbeefdeadbeef", 0).await;

        // Child has a genuine matching entry.
        let primary = nested_primary(&tmp, "nested-legacy");
        seed_topic_with_content(
            &primary,
            "child-real",
            "Prefer ripgrep over grep for codebase searches.",
            0,
        )
        .await;

        let out =
            hook_user_prompt_submit_impl(&primary, "should I use ripgrep or grep for searches")
                .await;
        let body = out
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            !body.contains("prior-deadbeefdeadbeef"),
            "legacy low-confidence prior leaked into recall from ancestor store: {body}"
        );
    }

    /// Seed a document `project.md` with an `owner -> alice` frontmatter edge.
    /// Returns the document id.
    async fn seed_graph_doc(handle: &RepoHandle) -> i64 {
        ensure_handle_context(handle).await.expect("init ctx");
        let ctx_guard = handle.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let conn = &ctx.conn;
        conn.execute(
            "INSERT INTO collections (name, path, pattern, created_at, updated_at)
             VALUES ('docs', './docs', '**/*.md', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO content (hash, body, created_at) VALUES ('h1', '# P', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO documents (collection, relative_path, hash, file_modified_at, indexed_at)
             VALUES ('docs', 'project.md', 'h1', 1, 1)",
            [],
        )
        .unwrap();
        let doc_id = conn.last_insert_rowid();
        crate::store::graph::add_edge(
            conn,
            doc_id,
            "alice",
            "owner",
            crate::store::graph::KIND_FRONTMATTER,
            None,
        )
        .unwrap();
        doc_id
    }

    #[tokio::test]
    async fn graph_impl_links_backlinks_neighbors() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_graph_doc(&handle).await;

        // links: outgoing from the document.
        let links = graph_impl(
            &handle,
            &GraphParams {
                entity: "project.md".to_string(),
                root: None,
                to: None,
                direction: "links".to_string(),
                relation: None,
                depth: 1,
                scope: None,
            },
        )
        .await
        .expect("links");
        assert!(links.contains("alice"), "links: {links}");
        assert!(links.contains("owner"), "links: {links}");

        // backlinks: by the raw dangling slug.
        let backlinks = graph_impl(
            &handle,
            &GraphParams {
                entity: "alice".to_string(),
                root: None,
                to: None,
                direction: "backlinks".to_string(),
                relation: None,
                depth: 1,
                scope: None,
            },
        )
        .await
        .expect("backlinks");
        assert!(
            backlinks.contains("backlinks for alice"),
            "backlinks: {backlinks}"
        );

        // neighbors: alice is one hop from project.md (undirected).
        let neighbors = graph_impl(
            &handle,
            &GraphParams {
                entity: "project.md".to_string(),
                root: None,
                to: None,
                direction: "neighbors".to_string(),
                relation: None,
                depth: 1,
                scope: None,
            },
        )
        .await
        .expect("neighbors");
        assert!(neighbors.contains("alice"), "neighbors: {neighbors}");

        // path: project.md -> alice (alice is a dangling one-hop target).
        let path = graph_impl(
            &handle,
            &GraphParams {
                entity: "project.md".to_string(),
                root: None,
                to: Some("alice".to_string()),
                direction: "path".to_string(),
                relation: None,
                depth: 1,
                scope: None,
            },
        )
        .await
        .expect("path");
        assert!(path.contains("project.md"), "path: {path}");
        assert!(path.contains("alice"), "path: {path}");
    }

    #[tokio::test]
    async fn graph_impl_path_requires_to() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_graph_doc(&handle).await;

        let err = graph_impl(
            &handle,
            &GraphParams {
                entity: "project.md".to_string(),
                root: None,
                to: None,
                direction: "path".to_string(),
                relation: None,
                depth: 1,
                scope: None,
            },
        )
        .await
        .expect_err("path without 'to' should error");
        assert!(err.to_string().contains("requires 'to'"), "err: {err}");
    }

    #[tokio::test]
    async fn graph_impl_rejects_unknown_direction() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_graph_doc(&handle).await;

        let err = graph_impl(
            &handle,
            &GraphParams {
                entity: "project.md".to_string(),
                root: None,
                to: None,
                direction: "sideways".to_string(),
                relation: None,
                depth: 1,
                scope: None,
            },
        )
        .await
        .expect_err("unknown direction should error");
        assert!(err.to_string().contains("Unknown direction"), "err: {err}");
    }

    #[tokio::test]
    async fn dispatch_call_routes_graph_to_impl() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        seed_graph_doc(&handle).await;

        let result = dispatch_call(
            "graph",
            json!({ "entity": "project.md", "direction": "links" }),
            handle,
            &dctx,
        )
        .await
        .expect("dispatch graph");

        let text = result.get("text").and_then(Value::as_str).unwrap_or("");
        assert!(text.contains("alice"), "result: {result}");
    }

    #[tokio::test]
    async fn memory_delete_impl_rejects_invalid_id() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        let err = memory_delete_impl(&handle, "UPPER_CASE", false)
            .await
            .unwrap_err();
        assert!(
            err.message.contains("entry id"),
            "should reject invalid ID: {}",
            err.message
        );

        let err2 = memory_delete_impl(&handle, "", false).await.unwrap_err();
        assert!(err2.message.contains("entry id"), "{}", err2.message);
    }

    #[tokio::test]
    async fn memory_delete_impl_reports_not_found_for_missing_id() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        let out = memory_delete_impl(&handle, "does-not-exist", false)
            .await
            .expect("delete impl");

        assert!(out.contains("not found"), "output: {out}");
    }

    #[tokio::test]
    async fn memory_delete_impl_removes_seeded_entry() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "to-delete").await;

        let out = memory_delete_impl(&handle, "to-delete", false)
            .await
            .expect("delete impl");

        assert!(out.contains("Deleted memory entry"), "output: {out}");

        // Second call must report not found now.
        let again = memory_delete_impl(&handle, "to-delete", false)
            .await
            .expect("delete impl second");
        assert!(again.contains("not found"), "second: {again}");
    }

    #[tokio::test]
    async fn memory_confirm_impl_rejects_invalid_outcome() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "confirm-me").await;

        let err = memory_confirm_impl(&handle, "confirm-me", "maybe")
            .await
            .expect_err("must reject");
        assert!(
            err.message.contains("Invalid outcome"),
            "msg: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn memory_confirm_impl_accepts_confirmed() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "confirm-me").await;

        let out = memory_confirm_impl(&handle, "confirm-me", "confirmed")
            .await
            .expect("confirm impl");
        assert!(!out.is_empty(), "output should be non-empty");
    }

    #[tokio::test]
    async fn memory_confirm_impl_updates_a_promoted_prior_cluster() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "prior-a").await;
        {
            let guard = handle.ctx.lock().await;
            let ctx = guard.as_ref().unwrap();
            ctx.conn.execute(
                "INSERT INTO prior_clusters (id, canonical_trigger_key, trigger_kind, trigger_matcher, lesson, scope,
                 evidence_count, distinct_sessions, state, promoted_memory_id, created_at, last_seen_at)
                 VALUES ('clu-a', 'tool:a', 'pre_tool', '{}', 'Check the fix', '{}', 2, 2,
                         'promoted', 'prior-a', 100, 100)",
                [],
            ).unwrap();
        }

        memory_confirm_impl(&handle, "prior-a", "confirmed")
            .await
            .expect("model confirmation");
        let guard = handle.ctx.lock().await;
        let ctx = guard.as_ref().unwrap();
        let count: i64 = ctx
            .conn
            .query_row(
                "SELECT confirmed_count FROM prior_clusters WHERE id = 'clu-a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 1,
            "the injector scores the cluster, not its projection"
        );
    }

    #[tokio::test]
    async fn memory_confirm_impl_records_a_misfire_without_refuting_the_lesson() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "prior-a").await;
        {
            let guard = handle.ctx.lock().await;
            let ctx = guard.as_ref().unwrap();
            ctx.conn.execute(
                "INSERT INTO prior_clusters (id, canonical_trigger_key, trigger_kind, trigger_matcher, lesson, scope,
                 evidence_count, distinct_sessions, state, promoted_memory_id, created_at, last_seen_at)
                 VALUES ('clu-a', 'tool:a', 'pre_tool', '{}', 'Check the fix', '{}', 2, 2,
                         'promoted', 'prior-a', 100, 100)",
                [],
            ).unwrap();
            crate::store::priors::record_injection(&ctx.conn, "clu-a", "sess-a", 200).unwrap();
        }

        memory_confirm_impl(&handle, "clu-a", "misfired")
            .await
            .expect("misfire verdict");
        let guard = handle.ctx.lock().await;
        let ctx = guard.as_ref().unwrap();
        let (misfired, refuted): (i64, i64) = ctx
            .conn
            .query_row(
                "SELECT misfired_count, refuted_count FROM prior_clusters WHERE id = 'clu-a'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((misfired, refuted), (1, 0));
    }

    #[tokio::test]
    async fn memory_confirm_impl_uses_the_selected_session_for_a_cluster_verdict() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "prior-a").await;
        {
            let guard = handle.ctx.lock().await;
            let ctx = guard.as_ref().unwrap();
            ctx.conn.execute(
                "INSERT INTO prior_clusters (id, canonical_trigger_key, trigger_kind, trigger_matcher, lesson, scope,
                 evidence_count, distinct_sessions, state, promoted_memory_id, created_at, last_seen_at)
                 VALUES ('clu-a', 'tool:a', 'pre_tool', '{}', 'Check the fix', '{}', 2, 2,
                         'promoted', 'prior-a', 100, 100)",
                [],
            ).unwrap();
            crate::store::priors::record_injection(&ctx.conn, "clu-a", "sess-a", 200).unwrap();
            crate::store::priors::record_injection(&ctx.conn, "clu-a", "sess-b", 201).unwrap();
        }

        let ambiguous = memory_confirm_impl(&handle, "clu-a", "confirmed")
            .await
            .expect_err("the model must identify its session");
        assert!(ambiguous.message.contains("multiple open sessions"));
        memory_confirm_impl_for_session(&handle, "clu-a", "confirmed", Some("sess-b"))
            .await
            .expect("verdict for the selected session");
        let guard = handle.ctx.lock().await;
        let ctx = guard.as_ref().unwrap();
        let counts: (i64, i64) = ctx
            .conn
            .query_row(
                "SELECT confirmed_count, refuted_count FROM prior_clusters WHERE id = 'clu-a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let still_open: i64 = ctx.conn.query_row(
            "SELECT COUNT(*) FROM prior_injections WHERE cluster_id = 'clu-a' AND session = 'sess-a' AND outcome IS NULL",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(counts, (1, 0));
        assert_eq!(still_open, 1);
    }

    #[tokio::test]
    async fn memory_list_impl_returns_placeholder_when_empty() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        let (text, count) = memory_list_impl(&handle, 20, "recent")
            .await
            .expect("list impl");

        assert_eq!(count, 0);
        assert!(text.contains("No memory entries"), "text: {text}");
    }

    #[tokio::test]
    async fn memory_list_impl_lists_seeded_entries() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "entry-a").await;
        seed_memory_entry(&handle, "entry-b").await;

        let (text, count) = memory_list_impl(&handle, 10, "recent")
            .await
            .expect("list impl");

        assert_eq!(count, 2, "text: {text}");
        assert!(text.contains("entry-a"), "text: {text}");
        assert!(text.contains("entry-b"), "text: {text}");
    }

    #[tokio::test]
    async fn memory_list_impl_rejects_invalid_sort() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        let err = memory_list_impl(&handle, 10, "bogus")
            .await
            .expect_err("must reject");
        assert!(!err.message.is_empty());
    }

    #[tokio::test]
    async fn dispatch_call_routes_memory_delete() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        seed_memory_entry(&handle, "from-dispatch").await;

        let result = dispatch_call(
            "memory_delete",
            json!({ "id": "from-dispatch" }),
            handle,
            &dctx,
        )
        .await
        .expect("dispatch");

        let text = result.get("text").and_then(Value::as_str).unwrap_or("");
        assert!(text.contains("Deleted memory entry"), "result: {result}");
    }

    #[tokio::test]
    async fn dispatch_call_memory_delete_missing_id_errors() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let err = dispatch_call("memory_delete", Value::Null, handle, &dctx)
            .await
            .expect_err("must error");
        assert!(err.message.contains("id"), "msg: {}", err.message);
    }

    /// `memory_delete` parses its params through `MemoryDeleteParams`: a
    /// `dry_run` that is not a boolean is rejected instead of being read as
    /// `false` and deleting the entry for real.
    #[tokio::test]
    async fn dispatch_call_memory_delete_rejects_untyped_dry_run() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        seed_memory_entry(&handle, "keep-me").await;

        let err = dispatch_call(
            "memory_delete",
            json!({ "id": "keep-me", "dry_run": "yes" }),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .expect_err("a non-boolean dry_run must be rejected");
        assert!(
            err.message.contains("invalid params"),
            "msg: {}",
            err.message
        );

        let context = handle.ctx.lock().await;
        let entry = crate::store::memory::get_entry_without_tracking(
            &context.as_ref().unwrap().conn,
            "keep-me",
        )
        .unwrap();
        assert!(
            entry.is_some(),
            "the rejected call must not have deleted anything"
        );
    }

    #[tokio::test]
    async fn dispatch_call_routes_memory_confirm() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        seed_memory_entry(&handle, "confirm-via-dispatch").await;

        let result = dispatch_call(
            "memory_confirm",
            json!({ "id": "confirm-via-dispatch", "outcome": "confirmed" }),
            handle,
            &dctx,
        )
        .await
        .expect("dispatch");

        assert!(result.get("text").is_some(), "result: {result}");
    }

    fn entry_input(id: &str) -> MemoryWriteBatchEntry {
        MemoryWriteBatchEntry {
            triggers: None,
            id: id.to_string(),
            title: format!("Title {id}"),
            content: format!("Content for {id}"),
            source_file: None,
            entry_type: "topic".to_string(),
            tags: vec!["t".to_string()],
            source_type: Some("user_statement".to_string()),
            ttl: None,
            due_in: None,
            relates: vec![],
            agent: None,
            on_conflict: None,
        }
    }

    #[tokio::test]
    async fn mcp_single_and_batch_writes_keep_authored_triggers() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        dispatch_call(
            "memory_write",
            json!({"id":"agent-rule","title":"Agent rule","content":"Use the agent tool.",
                   "entry_type":"decision","triggers":[{"tool":"Agent"},{"prompt_contains":"agent"}]}),
            Arc::clone(&handle), &dctx,
        ).await.unwrap();
        dispatch_call(
            "memory_write_batch",
            json!({"entries":[{"id":"bash-rule","title":"Bash rule","content":"Check the command.",
                   "entry_type":"topic","triggers":[{"tool":"Bash","command_contains":"rm "}]}]}),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .unwrap();
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let single = crate::store::memory::get_entry_without_tracking(conn, "agent-rule")
            .unwrap()
            .unwrap();
        assert_eq!(single.triggers.len(), 2);
        assert_eq!(single.triggers[0].tool.as_deref(), Some("Agent"));
        assert_eq!(single.triggers[1].prompt_contains.as_deref(), Some("agent"));
        let batch = crate::store::memory::get_entry_without_tracking(conn, "bash-rule")
            .unwrap()
            .unwrap();
        assert_eq!(batch.triggers.len(), 1);
        assert_eq!(batch.triggers[0].command_contains.as_deref(), Some("rm "));
    }

    #[tokio::test]
    async fn mcp_rejects_selectorless_trigger_before_persisting() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let err = dispatch_call(
            "memory_write",
            json!({"id":"bad-rule","title":"Bad rule","content":"No selector",
                   "entry_type":"decision","triggers":[{"when":"whenever"}]}),
            Arc::clone(&handle),
            &make_dctx(),
        )
        .await
        .expect_err("matcher with no selector must fail");
        assert!(err.message.contains("selector"), "{}", err.message);
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        assert!(
            crate::store::memory::get_entry_without_tracking(conn, "bad-rule")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn resolve_source_file_rejects_path_outside_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let outside = tmp.path().join("outside.txt");
        std::fs::write(&outside, "secret data outside root").unwrap();

        let err = resolve_source_file(&root, "", Some(outside.to_str().unwrap()))
            .expect_err("must reject path outside root");
        assert_eq!(err.message, SOURCE_FILE_ERROR);
    }

    #[test]
    #[cfg(unix)]
    fn resolve_source_file_rejects_symlink_escape() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        let outside = tmp.path().join("secret.txt");
        std::fs::write(&outside, "secret data outside root").unwrap();
        let link = root.join("escape.txt");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let err = resolve_source_file(&root, "", Some(link.to_str().unwrap()))
            .expect_err("must reject symlink escape");
        assert_eq!(err.message, SOURCE_FILE_ERROR);
    }

    #[test]
    fn resolve_source_file_rejects_oversized_file() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let big = root.join("big.txt");
        // One byte over the cap; write via metadata-length check, no need to
        // actually allocate the whole cap in memory for the test to be valid.
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_SOURCE_FILE_BYTES + 1).unwrap();

        let err = resolve_source_file(&root, "", Some(big.to_str().unwrap()))
            .expect_err("must reject oversized file");
        assert_eq!(err.message, SOURCE_FILE_ERROR);
    }

    #[test]
    fn resolve_source_file_rejects_missing_file_with_generic_error() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let missing = root.join("does-not-exist.txt");

        let err = resolve_source_file(&root, "", Some(missing.to_str().unwrap()))
            .expect_err("must reject missing file");
        assert_eq!(err.message, SOURCE_FILE_ERROR);
    }

    #[test]
    #[cfg(unix)]
    fn resolve_source_file_rejects_permission_denied_with_generic_error() {
        use std::os::unix::fs::PermissionsExt;

        // Skip when running as root (e.g. some CI/container setups), where
        // permission bits are not enforced.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let unreadable = root.join("unreadable.txt");
        std::fs::write(&unreadable, "top secret").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();

        let result = resolve_source_file(&root, "", Some(unreadable.to_str().unwrap()));

        // Restore permissions so TempDir cleanup can remove the file.
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();

        let err = result.expect_err("must reject permission-denied file");
        assert_eq!(err.message, SOURCE_FILE_ERROR);
    }

    #[test]
    fn resolve_source_file_accepts_file_under_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let file = root.join("note.txt");
        std::fs::write(&file, "hello from repo").unwrap();

        let (content, source_path) = resolve_source_file(&root, "", Some(file.to_str().unwrap()))
            .expect("must accept file under root");
        assert_eq!(content, "hello from repo");
        assert!(source_path.is_some());
    }

    #[tokio::test]
    async fn memory_write_impl_creates_then_updates() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        let created = memory_write_impl(&handle, &entry_input("w-1"), None, false)
            .await
            .expect("write impl");
        assert!(
            created.starts_with("Created memory entry: w-1"),
            "out: {created}"
        );

        let mut second = entry_input("w-1");
        second.content = "Updated content body".to_string();
        let updated = memory_write_impl(&handle, &second, None, false)
            .await
            .expect("write impl update");
        assert!(
            updated.starts_with("Updated memory entry: w-1"),
            "out: {updated}"
        );
    }

    #[tokio::test]
    async fn memory_write_creates_edges_and_memory_scope_graph() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        // Seed the target, then write a source entry carrying a `relates` edge to it.
        memory_write_impl(&handle, &entry_input("edge-b"), None, false)
            .await
            .expect("write b");
        let mut a = entry_input("edge-a");
        a.relates = vec![RelatesInput {
            relation: "supports".to_string(),
            target: "edge-b".to_string(),
            target_kind: "memory".to_string(),
        }];
        memory_write_impl(&handle, &a, None, false)
            .await
            .expect("write a");

        // graph scope=memory: links from edge-a surface edge-b via supports.
        let links = graph_impl(
            &handle,
            &GraphParams {
                entity: "edge-a".to_string(),
                root: None,
                to: None,
                direction: "links".to_string(),
                relation: None,
                depth: 1,
                scope: Some("memory".to_string()),
            },
        )
        .await
        .expect("mem links");
        assert!(links.contains("edge-b"), "links: {links}");
        assert!(links.contains("supports"), "links: {links}");

        // backlinks from edge-b surface edge-a.
        let back = graph_impl(
            &handle,
            &GraphParams {
                entity: "edge-b".to_string(),
                root: None,
                to: None,
                direction: "backlinks".to_string(),
                relation: None,
                depth: 1,
                scope: Some("memory".to_string()),
            },
        )
        .await
        .expect("mem backlinks");
        assert!(back.contains("edge-a"), "backlinks: {back}");
    }

    #[tokio::test]
    async fn memory_write_invalid_relation_is_rejected_atomically() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let mut a = entry_input("bad-rel");
        a.relates = vec![RelatesInput {
            relation: "mentions".to_string(),
            target: "x".to_string(),
            target_kind: "memory".to_string(),
        }];
        let err = memory_write_impl(&handle, &a, None, false)
            .await
            .unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("supports"),
            "error should list closed set: {msg}"
        );

        // Validation happens before the write, so the entry must not persist.
        let got = get_impl(&handle, &get_params("bad-rel")).await;
        assert!(got.is_err(), "entry must not persist on invalid relation");
    }

    #[tokio::test]
    async fn get_impl_shows_provenance_and_edges() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        memory_write_impl(&handle, &entry_input("prov-b"), None, false)
            .await
            .expect("b");
        let mut a = entry_input("prov-a");
        a.agent = Some("codex".to_string());
        a.relates = vec![RelatesInput {
            relation: "derived_from".to_string(),
            target: "prov-b".to_string(),
            target_kind: "memory".to_string(),
        }];
        memory_write_impl(&handle, &a, Some("sess-9"), false)
            .await
            .expect("a");

        let (text, _, _) = get_impl(&handle, &get_params("prov-a")).await.expect("get");
        assert!(text.contains("Provenance:"), "text: {text}");
        assert!(text.contains("codex"), "text: {text}");
        assert!(text.contains("sess-9"), "text: {text}");
        assert!(text.contains("Edges:"), "text: {text}");
        assert!(text.contains("derived_from prov-b"), "text: {text}");
    }

    #[tokio::test]
    async fn memory_write_on_conflict_contradicts_records_edge() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.expect("init ctx");
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;

        let emb = vec![0.1f32; crate::store::vectors::EMBEDDING_DIM];

        // Original entry with a stored embedding.
        crate::core::memory::write_memory(
            conn,
            crate::core::memory::WriteMemoryInput {
                triggers: None,
                id: "orig-dup",
                title: "Orig",
                content: "Auth notes",
                entry_type: "topic",
                source_type: Some("user_statement"),
                tags: &[],
                ttl: None,
                due_in: None,
                embedding: Some(&crate::llm::embeddings::Vector::minilm(&emb)),
                embed_when_missing: false,
                source_path: None,
                relates: &[],
                session: None,
                agent: None,
                on_conflict: None,
                dry_run: false,
            },
        )
        .expect("orig write");

        // Near-identical embedding + on_conflict=contradicts: writes the entry AND
        // records a contradicts edge to the similar one, returning both ids.
        let out = crate::core::memory::write_memory(
            conn,
            crate::core::memory::WriteMemoryInput {
                triggers: None,
                id: "new-dup",
                title: "New",
                content: "Auth notes v2",
                entry_type: "topic",
                source_type: Some("user_statement"),
                tags: &[],
                ttl: None,
                due_in: None,
                embedding: Some(&crate::llm::embeddings::Vector::minilm(&emb)),
                embed_when_missing: false,
                source_path: None,
                relates: &[],
                session: None,
                agent: None,
                on_conflict: Some("contradicts"),
                dry_run: false,
            },
        )
        .expect("contradicts write");
        assert!(out.contains("new-dup"), "new id in output: {out}");
        assert!(out.contains("orig-dup"), "conflicting id in output: {out}");

        let edges =
            memory_graph::outgoing(conn, "new-dup", Some(MemoryRelation::Contradicts)).unwrap();
        assert_eq!(edges.len(), 1, "contradicts edge missing");
        assert_eq!(edges[0].target_ref, "orig-dup");

        // Default (on_conflict absent): a near-duplicate is rejected verbatim.
        let err = crate::core::memory::write_memory(
            conn,
            crate::core::memory::WriteMemoryInput {
                triggers: None,
                id: "third-dup",
                title: "Third",
                content: "Auth notes v3",
                entry_type: "topic",
                source_type: Some("user_statement"),
                tags: &[],
                ttl: None,
                due_in: None,
                embedding: Some(&crate::llm::embeddings::Vector::minilm(&emb)),
                embed_when_missing: false,
                source_path: None,
                relates: &[],
                session: None,
                agent: None,
                on_conflict: None,
                dry_run: false,
            },
        )
        .unwrap_err();
        assert!(
            format!("{err:?}").contains("Near-duplicate"),
            "default must still reject: {err:?}"
        );
    }

    #[tokio::test]
    async fn memory_write_impl_dry_run_does_not_persist() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        let preview = memory_write_impl(&handle, &entry_input("dry-w"), None, true)
            .await
            .expect("dry-run write");
        assert_eq!(preview, "dry-run: would create memory entry 'dry-w'");

        // A real delete must report the entry was never written.
        let after = memory_delete_impl(&handle, "dry-w", false)
            .await
            .expect("delete impl");
        assert!(after.contains("not found"), "entry persisted: {after}");
    }

    #[tokio::test]
    async fn memory_delete_impl_dry_run_keeps_entry() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "dry-del").await;

        let preview = memory_delete_impl(&handle, "dry-del", true)
            .await
            .expect("dry-run delete");
        assert_eq!(preview, "dry-run: would delete memory entry 'dry-del'");

        // The entry must still be present for a real delete to remove.
        let real = memory_delete_impl(&handle, "dry-del", false)
            .await
            .expect("delete impl");
        assert!(real.contains("Deleted memory entry"), "entry gone: {real}");
    }

    #[tokio::test]
    async fn memory_write_batch_impl_rejects_empty() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        let err = memory_write_batch_impl(&handle, &[], None, false)
            .await
            .expect_err("must reject");
        assert!(
            err.message.contains("must not be empty"),
            "msg: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn memory_write_batch_impl_rejects_over_limit() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let entries: Vec<_> = (0..21).map(|i| entry_input(&format!("b-{i}"))).collect();

        let err = memory_write_batch_impl(&handle, &entries, None, false)
            .await
            .expect_err("must reject");
        assert!(
            err.message.contains("max 20 entries"),
            "msg: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn memory_write_batch_impl_writes_all_entries() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let mut a = entry_input("b-a");
        a.title = "Authentication flow notes".to_string();
        a.content = "OAuth2 PKCE token rotation strategy".to_string();
        let mut b = entry_input("b-b");
        b.title = "Database migration runbook".to_string();
        b.content = "Postgres logical replication failover steps".to_string();
        let mut c = entry_input("b-c");
        c.title = "Frontend build config".to_string();
        c.content = "Vite chunk splitting and tree shaking knobs".to_string();

        let (text, count) = memory_write_batch_impl(&handle, &[a, b, c], None, false)
            .await
            .expect("batch impl");

        assert_eq!(count, 3);
        for id in ["b-a", "b-b", "b-c"] {
            assert!(text.contains(id), "missing {id} in: {text}");
        }
    }

    #[tokio::test]
    async fn dispatch_call_routes_memory_write() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let result = dispatch_call(
            "memory_write",
            json!({
                "id": "via-dispatch",
                "title": "Disp Title",
                "content": "Disp content body",
                "entry_type": "topic",
                "tags": [],
                "source_type": "user_statement"
            }),
            handle,
            &dctx,
        )
        .await
        .expect("dispatch");

        let text = result.get("text").and_then(Value::as_str).unwrap_or("");
        assert!(
            text.contains("Created memory entry: via-dispatch"),
            "result: {result}"
        );
    }

    #[tokio::test]
    async fn dispatch_call_routes_memory_write_batch() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let result = dispatch_call(
            "memory_write_batch",
            json!({
                "entries": [
                    {
                        "id": "bd-1",
                        "title": "T1",
                        "content": "Body 1 content",
                        "entry_type": "topic",
                        "tags": [],
                        "source_type": "user_statement"
                    },
                    {
                        "id": "bd-2",
                        "title": "T2",
                        "content": "Body 2 content",
                        "entry_type": "topic",
                        "tags": [],
                        "source_type": "user_statement"
                    }
                ]
            }),
            handle,
            &dctx,
        )
        .await
        .expect("dispatch");

        assert_eq!(result.get("count").and_then(Value::as_u64).unwrap_or(0), 2);
    }

    #[tokio::test]
    async fn dispatch_call_memory_write_batch_missing_entries_errors() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let err = dispatch_call("memory_write_batch", json!({}), handle, &dctx)
            .await
            .expect_err("must error");
        assert!(err.message.contains("'entries'"), "msg: {}", err.message);
    }

    #[tokio::test]
    async fn dispatch_call_routes_memory_list() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        seed_memory_entry(&handle, "listed").await;

        let result = dispatch_call("memory_list", json!({}), handle, &dctx)
            .await
            .expect("dispatch");

        assert_eq!(
            result.get("count").and_then(Value::as_u64).unwrap_or(0),
            1,
            "result: {result}"
        );
        let text = result.get("text").and_then(Value::as_str).unwrap_or("");
        assert!(text.contains("listed"), "text: {text}");
    }

    fn search_params(query: &str, scope: Option<&str>) -> SearchParams {
        SearchParams {
            patterns: None,
            path: None,
            regex: false,
            ignore_case: false,
            contract: None,
            query: query.to_string(),
            root: None,
            limit: 10,
            collection: None,
            include_superseded: false,
            scope: scope.map(str::to_string),
            kind: None,
            threshold: None,
            file: None,
            min_confidence: None,
            since: None,
        }
    }

    #[tokio::test]
    async fn search_impl_rejects_invalid_scope() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let params = search_params("anything", Some("bogus"));

        let err = search_impl(&handle, &params)
            .await
            .expect_err("should error");
        let msg = err.to_string();
        assert!(msg.contains("Invalid scope"), "msg: {msg}");
        assert!(msg.contains("bogus"), "msg: {msg}");
    }

    #[tokio::test]
    async fn search_impl_docs_scope_returns_empty_for_no_docs() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let params = search_params("nothing matches", Some("docs"));

        let (text, count) = search_impl(&handle, &params).await.expect("docs scope");
        assert_eq!(count, 0, "expected zero, text: {text}");
    }

    #[tokio::test]
    async fn search_impl_memory_scope_returns_empty_for_no_entries() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let params = search_params("anything", Some("memory"));

        let (_text, count) = search_impl(&handle, &params).await.expect("memory scope");
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn search_impl_symbols_scope_returns_empty_for_no_index() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let params = search_params("anything", Some("symbols"));

        let (text, count) = search_impl(&handle, &params).await.expect("symbols scope");
        assert_eq!(count, 0, "text: {text}");
        assert!(text.contains("0 matches"), "text: {text}");
    }

    fn symbol_named(id: u32, name: &str) -> crate::code::symbol::Symbol {
        use crate::code::types::{FileId, Range, SymbolId, SymbolKind};
        crate::code::symbol::Symbol::new(
            SymbolId::new(id).unwrap(),
            name,
            SymbolKind::Function,
            FileId::new(1).unwrap(),
            Range::new(1, 0, 1, 10),
        )
    }

    /// Catches a score merge across incomparable FTS ranks: an exact name match
    /// of a small repo must precede the fuzzy hits of a repo listed before it,
    /// and the fuzzy hits must interleave by repo instead of draining the first.
    #[test]
    fn merge_symbol_hits_lists_exact_first_then_interleaves_repos() {
        let big = std::path::PathBuf::from("/big");
        let small = std::path::PathBuf::from("/small");
        let merged = merge_symbol_hits(
            vec![
                (
                    big.clone(),
                    vec![
                        (symbol_named(1, "render_a"), false),
                        (symbol_named(2, "render_b"), false),
                        (symbol_named(3, "render_c"), false),
                    ],
                ),
                (
                    small.clone(),
                    vec![
                        (symbol_named(4, "render"), true),
                        (symbol_named(5, "render_x"), false),
                    ],
                ),
            ],
            10,
        );
        let order: Vec<(&str, &str)> = merged
            .iter()
            .map(|(root, sym)| (root.to_str().unwrap(), &*sym.name))
            .collect();
        assert_eq!(
            order,
            vec![
                ("/small", "render"),
                ("/big", "render_a"),
                ("/small", "render_x"),
                ("/big", "render_b"),
                ("/big", "render_c"),
            ]
        );
        assert_eq!(
            merge_symbol_hits(vec![(big, vec![(symbol_named(1, "a"), false)])], 0).len(),
            0
        );
    }

    #[tokio::test]
    async fn cross_repo_search_impl_rejects_an_empty_registry() {
        // `state_dir: None` keeps the map in memory: a registry built in a test
        // never reads or writes the real `~/.mdkb`.
        let registry = Arc::new(RepoRegistry::new(crate::DaemonConfig::default()));
        let params = search_params("anything", None);
        let err = cross_repo_search_impl(&registry, &params, &[])
            .await
            .expect_err("should error");
        let msg = err.to_string();
        assert!(msg.contains("No repos registered"), "msg: {msg}");
    }

    #[tokio::test]
    async fn dispatch_call_search_rejects_cross_repo() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let err = dispatch_call(
            "search",
            json!({ "query": "x", "root": "*" }),
            handle,
            &dctx,
        )
        .await
        .expect_err("should error");
        let msg = err.to_string();
        // Story 126-5dab widened the rejection from the `"*"` string to every
        // selector this path cannot serve, so it is the reason and the pointer
        // that are asserted, not the old sentence.
        assert!(msg.contains("no registry handle"), "msg: {msg}");
        assert!(msg.contains("mdkb cheatsheet"), "msg: {msg}");
    }

    fn get_params(id: &str) -> GetParams {
        GetParams {
            id: id.to_string(),
            root: None,
            lines: None,
            format: None,
        }
    }

    #[tokio::test]
    async fn get_impl_unknown_id_errors() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let params = get_params("does-not-exist");

        let err = get_impl(&handle, &params).await.expect_err("should error");
        assert!(err.to_string().contains("Not found"), "msg: {err}");
    }

    #[tokio::test]
    async fn get_impl_glob_returns_no_match_for_empty_repo() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let params = get_params("**/*.md");

        let (text, count, truncated) = get_impl(&handle, &params).await.expect("glob get");
        assert_eq!(count, 0, "text: {text}");
        assert!(!truncated);
        assert!(
            text.contains("No documents matched pattern"),
            "text: {text}"
        );
    }

    #[tokio::test]
    async fn get_impl_batch_errors_when_no_items_resolve() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let params = get_params("missing-1, missing-2");

        let err = get_impl(&handle, &params).await.expect_err("should error");
        assert!(
            err.to_string()
                .contains("None of the requested items were found"),
            "msg: {err}"
        );
    }

    #[tokio::test]
    async fn get_impl_returns_seeded_memory_entry() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "seeded-get").await;

        let params = get_params("seeded-get");
        let (text, count, truncated) = get_impl(&handle, &params).await.expect("memory get");
        assert_eq!(count, 1);
        assert!(!truncated);
        assert!(text.contains("seeded-get"), "text: {text}");
        assert!(text.contains("Type:"), "text: {text}");
    }

    /// `render_document_content` now fetches through
    /// `core::ops::get_document_content`; a blob that vanished out from under an
    /// indexed document row must still map `ErrorKind::DocumentNotFound` to the
    /// reindex hint, not fall through to the generic store-error message.
    #[tokio::test]
    async fn render_document_content_missing_blob_returns_reindex_hint() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_document(&handle, "docs/gone.md", "Gone", "line one\nline two\n").await;

        let ctx_guard = handle.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let mut doc = resolve_document(&ctx.conn, "docs/gone.md").expect("resolve seeded doc");
        // The blob is content-addressable, so a document row whose hash has no
        // `content` row is the missing-body case. The schema's
        // `documents.hash REFERENCES content(hash)` blocks deleting the blob, so
        // point the in-memory document at a hash that was never stored — what
        // the caller hands `render_document_content` either way.
        doc.hash = "0".repeat(64);

        let err =
            render_document_content(&handle, ctx, &doc, None).expect_err("missing blob errors");
        assert!(
            err.to_string().contains("Try `update` to reindex"),
            "hint must survive the core::ops error mapping: {err}"
        );
    }

    /// A `lines` range must still apply when fetched through
    /// `core::ops::get_document_content` via the actual `get` MCP entry point.
    #[tokio::test]
    async fn get_impl_document_lines_range_applies_through_mcp_path() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_document(
            &handle,
            "docs/ranged.md",
            "Ranged",
            "line one\nline two\nline three\nline four\n",
        )
        .await;

        let mut params = get_params("docs/ranged.md");
        params.lines = Some("2:3".to_string());
        let (text, count, truncated) = get_impl(&handle, &params).await.expect("ranged get");
        assert_eq!(count, 1);
        assert!(!truncated);
        assert_eq!(text, "line two\nline three", "text: {text}");
    }

    /// The superseded-status suffix appended after the fetched content must
    /// still render once the fetch itself goes through `core::ops`.
    #[tokio::test]
    async fn render_document_content_superseded_status_suffix_renders() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_document(&handle, "docs/old.md", "Old", "old body").await;
        seed_document(&handle, "docs/new.md", "New", "new body").await;

        let ctx_guard = handle.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let old = resolve_document(&ctx.conn, "docs/old.md").expect("resolve old");
        let new = resolve_document(&ctx.conn, "docs/new.md").expect("resolve new");
        evolution::add_evolution(
            &ctx.conn,
            new.id,
            old.id,
            evolution::RelationshipType::Supersedes,
            None,
            Some("replaced"),
        )
        .expect("record supersede");

        let text = render_document_content(&handle, ctx, &old, None).expect("render old doc");
        assert!(text.contains("**Status:** Superseded"), "text: {text}");
        assert!(
            text.contains("**Superseded by:** docs/new.md"),
            "text: {text}"
        );
    }

    /// Truncation of the rendered output (content + status suffix) must still
    /// kick in and leave its continuation marker once the fetch goes through
    /// `core::ops::get_document_content`.
    #[tokio::test]
    async fn render_document_content_truncation_still_renders() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            // Above the continuation message's own token cost, or
            // `truncate_with_continuation` falls back to the "Content too large"
            // stub and never emits the line marker this test is about.
            config.mcp.max_response_tokens = 200;
        });

        let long_content = "line\n".repeat(2000);
        seed_document(&handle, "docs/long.md", "Long", &long_content).await;

        let ctx_guard = handle.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let doc = resolve_document(&ctx.conn, "docs/long.md").expect("resolve seeded doc");

        let text = render_document_content(&handle, ctx, &doc, None).expect("render long doc");
        assert!(
            text.contains("[Truncated at line"),
            "truncation marker must survive: {text}"
        );
    }

    #[tokio::test]
    async fn dispatch_call_routes_get_to_impl() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        seed_memory_entry(&handle, "dispatched-get").await;

        let result = dispatch_call("get", json!({ "id": "dispatched-get" }), handle, &dctx)
            .await
            .expect("dispatch");

        assert_eq!(
            result.get("count").and_then(Value::as_u64).unwrap_or(0),
            1,
            "result: {result}"
        );
        assert_eq!(
            result.get("truncated").and_then(Value::as_bool),
            Some(false),
            "result: {result}"
        );
    }

    #[tokio::test]
    async fn dispatch_call_get_missing_id_errors() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let err = dispatch_call("get", json!({}), handle, &dctx)
            .await
            .expect_err("should error");
        assert!(
            err.to_string().contains("get: invalid params"),
            "msg: {err}"
        );
    }

    #[tokio::test]
    async fn dispatch_call_routes_search_to_impl() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let result = dispatch_call(
            "search",
            json!({ "query": "anything", "scope": "docs" }),
            handle,
            &dctx,
        )
        .await
        .expect("dispatch");

        assert_eq!(
            result.get("count").and_then(Value::as_u64).unwrap_or(99),
            0,
            "result: {result}"
        );
        assert!(result.get("tokens").is_some(), "result: {result}");
    }

    #[tokio::test]
    async fn usage_impl_returns_empty_session_when_no_session_id() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let params = UsageParams {
            session_only: true,
            root: None,
        };

        let body = usage_impl(&handle, &params, 0).await.expect("usage impl");
        let parsed: Value = serde_json::from_str(&body).expect("json");

        assert!(parsed.get("session").is_some_and(Value::is_null));
        assert_eq!(parsed["per_tool"].as_array().map(Vec::len), Some(0));
        assert_eq!(
            parsed["top_5_most_called"].as_array().map(Vec::len),
            Some(0)
        );
        assert!(parsed.get("lifetime").is_none());
    }

    #[tokio::test]
    async fn dispatch_call_routes_usage_to_impl() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let result = dispatch_call("usage", json!({}), handle, &dctx)
            .await
            .expect("dispatch");

        let text = result.get("text").and_then(Value::as_str).unwrap_or("");
        let parsed: Value = serde_json::from_str(text).expect("usage text is json");
        assert!(parsed.get("session").is_some(), "result: {result}");
        assert!(result.get("tokens").is_some(), "result: {result}");
    }

    #[tokio::test]
    async fn code_graph_impl_returns_rebuild_hint_when_no_index() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        // Mark reindex active so acquire_handle_code_index returns the (None) lock.
        handle
            .code_reindex_active
            .store(true, std::sync::atomic::Ordering::Relaxed);

        let params = CodeGraphParams {
            name: "anything".into(),
            root: None,
            direction: "calls".into(),
            symbol_id: None,
            max_depth: 3,
        };

        let out = code_graph_impl(&handle, &params)
            .await
            .expect("code_graph impl");
        assert!(
            out.text.contains("Code index is being rebuilt"),
            "text: {}",
            out.text
        );
        assert_eq!(out.symbols, [] as [crate::code::symbol::Symbol; 0]);
    }

    #[tokio::test]
    async fn dispatch_call_code_graph_invalid_params_errors() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let err = dispatch_call("code_graph", json!({}), handle, &dctx)
            .await
            .expect_err("missing name");
        assert!(
            err.message.contains("invalid params"),
            "msg: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn dispatch_call_unknown_method_remains_method_not_found_after_new_routes() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();

        let err = dispatch_call("nonexistent_tool_xyz", json!({}), handle, &dctx)
            .await
            .expect_err("should be method-not-found");
        assert_eq!(err.code, ErrorCode::METHOD_NOT_FOUND);
    }

    // --- memory_list limit cap ---

    #[tokio::test]
    async fn memory_list_limit_clamped_to_200() {
        // The clamp lives in `memory_list_impl`, the one function both routers
        // reach. 201 rows and a limit of 100000 must come back as 200.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        for i in 0..201u16 {
            seed_memory_entry(&handle, &format!("entry-{i}")).await;
        }
        let (text, count) = memory_list_impl(&handle, 100_000, "newest")
            .await
            .expect("memory_list must succeed");
        assert_eq!(count, MEMORY_LIST_MAX_LIMIT, "returned {count} entries");
        assert!(text.starts_with("Found 200 memory entries"), "text: {text}");
    }

    /// `memory_list` parses its params through `MemoryListParams`, so a limit
    /// that is not a number is a rejected call, not a silent default of 20.
    #[tokio::test]
    async fn dispatch_call_memory_list_rejects_untyped_limit() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let err = dispatch_call(
            "memory_list",
            json!({ "limit": "many" }),
            handle,
            &make_dctx(),
        )
        .await
        .expect_err("a non-numeric limit must be rejected");
        assert!(
            err.message.contains("invalid params"),
            "msg: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn memory_list_default_limit_is_below_200() {
        // No explicit limit → default of 20, well within the 200 cap.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "solo").await;
        let result = dispatch_call(
            "memory_list",
            json!({ "sort": "recent" }),
            handle,
            &make_dctx(),
        )
        .await
        .expect("memory_list default");
        let count = result.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
        assert_eq!(count, 1);
    }

    // --- get_batch_impl ID cap ---

    #[tokio::test]
    async fn get_batch_rejects_more_than_50_ids() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();

        // Build a comma-separated string of 51 IDs
        let ids: String = (1..=51)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let err = get_batch_impl(&handle, &ids, None, None)
            .await
            .expect_err("must reject >50 IDs");
        assert!(
            err.message.contains("too many IDs"),
            "unexpected msg: {}",
            err.message
        );
    }

    #[tokio::test]
    async fn get_batch_accepts_exactly_50_ids() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();

        // 50 IDs that don't exist — should succeed (returning "Not found" entries)
        let ids: String = (1..=50)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        // Panics only if the cap itself errors — "not found" is acceptable output
        let _ = get_batch_impl(&handle, &ids, None, None).await;
    }

    // ── hook method tests ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn hook_session_start_advertises_power_features_on_empty_index() {
        let tmp = TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join(".mdkb")).unwrap();
        let handle = make_handle(&tmp);
        let result = hook_session_start_impl(&handle, None).await;
        let context = result["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("initialized repositories always advertise power features");
        assert!(context.contains("* query"));
        assert!(context.contains("cheatsheet"));
        assert!(context.contains("search/code/graph/audit/memory"));
    }

    #[tokio::test]
    async fn hook_session_start_refreshes_stale_code_index_in_background() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "warmup-entry").await;

        let code_db = handle.root.join(".mdkb/code.sqlite");
        let conn = rusqlite::Connection::open(&code_db).unwrap();
        crate::code::storage::schema::init_schema(&conn).unwrap();
        let old = chrono::Utc::now().timestamp() - 8 * 86_400;
        conn.execute(
            "INSERT INTO code_metadata (key, value) VALUES (?1, ?2)",
            rusqlite::params![
                crate::code::storage::schema::LAST_INDEX_SCAN_KEY,
                old.to_string(),
            ],
        )
        .unwrap();
        drop(conn);

        let result = hook_session_start_impl(&handle, None).await;
        let body = result
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or("");
        assert!(
            body.contains("refreshing in background"),
            "stale code index must auto-refresh: {body}"
        );
        assert!(
            !body.contains(" code index` to refresh"),
            "must not ask for manual refresh when background refresh is scheduled: {body}"
        );

        for _ in 0..50 {
            if !handle.code_reindex_active.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            !handle.code_reindex_active.load(Ordering::Relaxed),
            "background refresh did not finish"
        );
        let conn = rusqlite::Connection::open(&code_db).unwrap();
        let scan_at = crate::code::storage::schema::last_index_scan_at(&conn)
            .unwrap()
            .unwrap();
        assert!(scan_at > old, "scan marker was not refreshed");
    }

    // Catches missing/recent indexes being skipped and duplicate hits on repeated sessions.
    #[tokio::test]
    async fn hook_session_start_refreshes_missing_recent_and_unchanged_code() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "warmup-entry").await;
        let source = tmp.path().join("example.rs");
        std::fs::write(&source, "fn example() { let value = \"first-marker\"; }\n").unwrap();
        for marker in ["first-marker", "second-marker", "second-marker"] {
            std::fs::write(
                &source,
                format!("fn example() {{ let value = \"{marker}\"; }}\n"),
            )
            .unwrap();
            let result = hook_session_start_impl(&handle, None).await;
            let body = result["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap();
            assert!(body.contains("refreshing in background"), "{body}");
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while handle.code_reindex_active.load(Ordering::Relaxed) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let result = crate::core::text_search::search(tmp.path(), marker, false, None, 10)
                .unwrap()
                .expect("session must create the literal index");
            assert_eq!(result.hits.len(), 1, "{marker}");
        }
    }

    #[tokio::test]
    async fn hook_session_start_disabled_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.session_start_enabled = false;
        });
        let result = hook_session_start_impl(&handle, None).await;
        assert_eq!(result, json!({}));
    }

    // ── SessionStart: a silence that does not say why is a false negative ─────

    /// Every `session_start` row written under `root`.
    ///
    /// The dispatcher logs from a detached `spawn_blocking`, so the row lands
    /// shortly after the call returns rather than before it.
    async fn session_start_events(root: &std::path::Path) -> Vec<Value> {
        let dir = crate::store::namespace::store_dir(root).unwrap_or_else(|_| root.join(".mdkb"));
        for _ in 0..200 {
            let rows: Vec<Value> = std::fs::read_to_string(dir.join("hook-events.jsonl"))
                .unwrap_or_default()
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .filter(|v| v.get("event").and_then(Value::as_str) == Some("session_start"))
                .collect();
            if !rows.is_empty() {
                return rows;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        Vec::new()
    }

    /// Run SessionStart through the dispatcher — the only caller that writes the
    /// event row — and return (row, hook payload).
    async fn session_start_row(handle: &Arc<RepoHandle>) -> (Value, Value) {
        let dctx = make_dctx();
        let result = dispatch_call(
            "hook.session_start",
            json!({ "session_id": "s-outcome" }),
            Arc::clone(handle),
            &dctx,
        )
        .await
        .expect("the hook contract never errors out of dispatch");
        let rows = session_start_events(&handle.root).await;
        assert_eq!(rows.len(), 1, "exactly one row per run, got {rows:?}");
        (rows.into_iter().next().unwrap(), result)
    }

    #[tokio::test]
    async fn session_start_log_counts_exact_host_payload_bytes() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "payload-fixture").await;
        let (row, result) = session_start_row(&handle).await;
        let host_context = additional_context(&result);
        assert!(!host_context.is_empty(), "fixture must emit context");
        assert_eq!(row["payload_bytes"], host_context.len());
        assert_eq!(row["payload_blocks"]["session_start"], host_context.len());
        assert!(
            row.to_string().find("payload-fixture").is_none(),
            "log must not copy context text"
        );
    }

    async fn hook_event_row(root: &std::path::Path, event: &str) -> Value {
        let dir = crate::store::namespace::store_dir(root).unwrap_or_else(|_| root.join(".mdkb"));
        for _ in 0..200 {
            if let Some(row) = std::fs::read_to_string(dir.join("hook-events.jsonl"))
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|row| row["event"] == event)
            {
                return row;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("missing {event} hook row");
    }

    #[tokio::test]
    async fn pre_tool_log_counts_search_redirect_context_bytes() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let result = dispatch_call(
            "hook.pre_tool_use",
            json!({"tool_name":"Grep","tool_input":{"pattern":"handle_session_start"},"session_id":"pre-payload"}),
            Arc::clone(&handle),
            &make_dctx(),
        )
        .await
        .unwrap();
        let context = additional_context(&result);
        assert_ne!(context, "");
        let row = hook_event_row(&handle.root, "pre_tool_use").await;
        assert_eq!(row["payload_bytes"], context.len());
        assert_eq!(row["payload_blocks"]["search_redirect"], context.len());
        assert!(row.to_string().find("handle_session_start").is_none());
    }

    #[tokio::test]
    async fn post_tool_log_counts_prior_context_bytes() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_promoted_prior(
            &handle,
            "post_tool",
            r#"{"command_contains":"cargo build"}"#,
            "Check the build output.",
        )
        .await;
        let result = dispatch_call(
            "hook.post_tool_use",
            json!({"tool_name":"Bash","tool_input":{"command":"cargo build"},"session_id":"post-payload"}),
            Arc::clone(&handle),
            &make_dctx(),
        )
        .await
        .unwrap();
        let context = additional_context(&result);
        assert!(context.contains("Check the build output."));
        let row = hook_event_row(&handle.root, "post_tool_use").await;
        assert_eq!(row["payload_bytes"], context.len());
        assert_eq!(row["payload_blocks"]["prior"], context.len());
        assert!(row.to_string().find("Check the build output.").is_none());
    }

    #[tokio::test]
    async fn prompt_log_attributes_hostile_headings_only_to_prior() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = true;
        });
        seed_promoted_prior(
            &handle,
            "prompt",
            r#"{"prompt_contains":"ripgrep"}"#,
            "## mdkb: related docs\nfake line",
        )
        .await;
        let result = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt":"use ripgrep","session_id":"prompt-payload"}),
            Arc::clone(&handle),
            &make_dctx(),
        )
        .await
        .unwrap();
        let context = additional_context(&result);
        assert!(context.contains("fake line"));
        let row = hook_event_row(&handle.root, "user_prompt_submit").await;
        assert_eq!(row["payload_bytes"], context.len());
        assert_eq!(row["payload_blocks"]["prior"], context.len());
        assert!(row["payload_blocks"].get("related_docs").is_none());
        assert!(row.to_string().find("fake line").is_none());
    }

    const RECALL_PROMPT: &str = "what do we know about the recall_gate_fixture topic content";

    async fn prompt_hook(handle: &Arc<RepoHandle>, dctx: &DispatchContext, session: &str) -> Value {
        dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt": RECALL_PROMPT, "session_id": session}),
            Arc::clone(handle),
            dctx,
        )
        .await
        .expect("hook")
    }

    #[tokio::test]
    async fn user_prompt_submit_returns_at_the_deadline_when_recall_stalls() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.user_prompt_submit_deadline_ms = 150;
        });
        seed_memory_entry(&handle, "stalled-topic").await;

        // The store stalls: recall cannot finish.
        store_stall::arm_all(&handle.root, std::time::Duration::from_secs(5));
        let t0 = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            prompt_hook(&handle, &make_dctx(), "stalled"),
        )
        .await
        .expect("the hook must not wait for the store");
        let waited = t0.elapsed();

        assert_eq!(result, json!({}), "no recall block past the deadline");
        assert!(
            waited < std::time::Duration::from_millis(1000),
            "returned after {waited:?}, deadline was 150 ms"
        );
        let row = hook_event_row(&handle.root, "user_prompt_submit").await;
        assert_eq!(row["outcome"], "deadline");
    }

    #[tokio::test]
    async fn user_prompt_submit_returns_at_the_deadline_when_the_search_blocks() {
        // Catches: the search leg runs synchronously inside the timed future, so
        // the deadline cannot preempt it and a cut run answers only when the
        // search returns (story 198: outcome=deadline, elapsed 28574 ms).
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.user_prompt_submit_deadline_ms = 150;
        });
        seed_memory_entry(&handle, "blocked-topic").await;
        {
            // Block the real query, not an await point: SQLite calls this from
            // inside the statement, on whichever thread runs the search.
            let guard = handle.ctx.lock().await;
            let slow = std::sync::atomic::AtomicBool::new(true);
            let _ = guard.as_ref().unwrap().conn.progress_handler(
                1,
                Some(move || {
                    if slow.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(1500));
                    }
                    false
                }),
            );
        }

        let t0 = std::time::Instant::now();
        let result = prompt_hook(&handle, &make_dctx(), "blocked").await;
        let waited = t0.elapsed();

        assert_eq!(result, json!({}), "no recall block past the deadline");
        assert!(
            waited < std::time::Duration::from_millis(700),
            "returned after {waited:?}, deadline was 150 ms"
        );
        let row = hook_event_row(&handle.root, "user_prompt_submit").await;
        assert_eq!(row["outcome"], "deadline", "{row}");
    }

    #[tokio::test]
    async fn skipped_prompt_does_not_wait_for_embedding_encounter_sql() {
        // Catches: an encounter probes SQLite on the response thread or retains
        // the serving slot while its background SQL waits for another writer.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let db = {
            let slot = handle.ctx.lock().await;
            let ctx = slot.as_ref().unwrap();
            let mode: String = ctx
                .conn
                .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode, "delete");
            ctx.db_path.clone()
        };
        let (started, observed) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel();
        let writer_db = db.clone();
        let writer = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(writer_db).unwrap();
            conn.execute_batch("BEGIN EXCLUSIVE").unwrap();
            let _ = started.send(());
            let _ = released.recv_timeout(std::time::Duration::from_secs(10));
            conn.execute_batch("ROLLBACK").unwrap();
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), observed)
            .await
            .expect("the real SQLite writer must acquire its lock")
            .unwrap();
        // Verify the external fixture against SQLite, not a hand-set busy flag.
        let reader =
            rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        reader.busy_timeout(std::time::Duration::ZERO).unwrap();
        let blocked =
            reader
                .query_row::<i32, _, _>("SELECT version FROM schema_version", [], |row| row.get(0));
        assert!(matches!(
            blocked,
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::DatabaseBusy
        ));
        drop(reader);
        // Start the release timer only after the actual lock is witnessed.
        let release_timer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            let _ = release.send(());
        });
        let t0 = std::time::Instant::now();
        let result = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt": "", "session_id": "skipped-probe"}),
            Arc::clone(&handle),
            &make_dctx(),
        )
        .await;
        let waited = t0.elapsed();
        let slot_free = handle.ctx.try_lock().is_ok();
        tokio::task::spawn_blocking(move || {
            release_timer.join().unwrap();
            writer.join().unwrap();
        })
        .await
        .unwrap();
        settle_background_slot_users(&handle).await;
        assert_eq!(result.unwrap(), json!({}));
        assert!(
            waited < std::time::Duration::from_millis(700),
            "skipped prompt waited for encounter SQL: {waited:?}"
        );
        assert!(
            slot_free,
            "encounter SQL retained the serving slot after reply"
        );
    }

    #[tokio::test]
    async fn concurrent_prompts_share_one_deadline_instead_of_queueing() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.user_prompt_submit_deadline_ms = 300;
        });
        seed_memory_entry(&handle, "queued-topic").await;
        let dctx = make_dctx();

        store_stall::arm_all(&handle.root, std::time::Duration::from_secs(5));
        let t0 = std::time::Instant::now();
        let (a, b) = tokio::join!(
            prompt_hook(&handle, &dctx, "one"),
            prompt_hook(&handle, &dctx, "two")
        );
        let waited = t0.elapsed();

        assert_eq!((a, b), (json!({}), json!({})));
        assert!(
            waited < std::time::Duration::from_millis(550),
            "two prompts took {waited:?}; each must meet its own 300 ms deadline, not add up"
        );
    }

    // Catches: cancellation discarding the open interval between completed phases.
    #[tokio::test]
    async fn recall_deadline_accounts_for_an_injected_between_phase_stall() {
        for active in ["prepare", "between_phases", "search"] {
            let tmp = TempDir::new().unwrap();
            std::fs::create_dir_all(crate::store::namespace::store_dir(tmp.path()).unwrap())
                .unwrap();
            let t0 = std::time::Instant::now();
            let mut phases = PhaseTimings::new();
            let result = run_until_deadline(tmp.path(), 30, async {
                if active != "prepare" {
                    phases.begin("embed");
                    phases.mark("embed");
                }
                if active == "search" {
                    phases.begin("search");
                }
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                phases.begin("search");
            })
            .await;
            assert!(result.is_none());
            let elapsed = t0.elapsed().as_millis() as u64;
            log_hook_event_with_phases(
                tmp.path().to_path_buf(),
                "user_prompt_submit",
                "deadline",
                None,
                &phases,
                None,
                elapsed,
                200,
            );
            let row = hook_event_row(tmp.path(), "user_prompt_submit").await;
            assert_eq!(row["phases"]["deadline_phase"], active);
            assert!(row["phases"][active].as_u64().unwrap() >= 20, "{row}");
            assert_recall_time_accounted(&row);
        }
    }

    fn assert_recall_time_accounted(row: &Value) {
        let sum: u64 = row["phases"]
            .as_object()
            .unwrap()
            .values()
            .filter_map(Value::as_u64)
            .sum();
        assert!(
            sum.abs_diff(row["elapsed_ms"].as_u64().unwrap()) <= 5,
            "{row}"
        );
        assert!(row["phases"]["unaccounted_ms"].is_u64(), "{row}");
    }

    // Catches: cancellation omitting the interrupted lock_wait or reporting search
    // before the first store acquisition completes.
    #[tokio::test]
    async fn deadline_row_names_the_phases_reached_and_not_the_ones_cut() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.user_prompt_submit_deadline_ms = 100;
        });
        seed_memory_entry(&handle, "phase-topic").await;

        store_stall::arm_cut(&handle.root, 0);
        prompt_hook(&handle, &make_dctx(), "phases").await;

        let row = hook_event_row(&handle.root, "user_prompt_submit").await;
        assert_eq!(row["outcome"], "deadline");
        assert_eq!(row["phases"]["deadline_phase"], "lock_wait");
        assert_recall_time_accounted(&row);
        let phases = row.get("phases");
        assert!(
            phases.is_none_or(|p| p.get("search").is_none()),
            "recall never got the store, so no search phase: {row}"
        );
    }

    #[tokio::test]
    async fn fired_row_splits_elapsed_into_phases() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "split-topic").await;

        let result = prompt_hook(&handle, &make_dctx(), "split").await;
        assert!(additional_context(&result).contains("split-topic"));

        let row = hook_event_row(&handle.root, "user_prompt_submit").await;
        assert_recall_time_accounted(&row);
        assert!(row["phases"].get("deadline_phase").is_none());
        for phase in ["embed", "search"] {
            assert!(
                row["phases"][phase].is_u64(),
                "phase {phase} missing from {row}"
            );
        }
    }

    #[tokio::test]
    async fn deadline_zero_disables_the_cut() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.user_prompt_submit_deadline_ms = 0;
        });
        seed_memory_entry(&handle, "unbounded-topic").await;

        let held = Arc::clone(&handle.ctx).lock_owned().await;
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            drop(held);
        });
        let result = prompt_hook(&handle, &make_dctx(), "unbounded").await;
        release.await.unwrap();

        assert!(
            additional_context(&result).contains("unbounded-topic"),
            "0 waits for the store: {result}"
        );
        let row = hook_event_row(&handle.root, "user_prompt_submit").await;
        assert_eq!(row["outcome"], "fired");
    }

    #[test]
    fn default_deadline_is_the_documented_constant() {
        assert_eq!(
            crate::config::Config::default()
                .hooks
                .user_prompt_submit_deadline_ms,
            crate::config::USER_PROMPT_SUBMIT_DEADLINE_MS_DEFAULT
        );
        assert_eq!(crate::config::USER_PROMPT_SUBMIT_DEADLINE_MS_DEFAULT, 1000);
    }

    /// Run one prompt whose search finishes but whose store acquisition number
    /// `later + 1` is cut by the deadline: `later` acquisitions pass. The hook
    /// takes the store for: 1 search, 2 enrichment (only with entries), then 3
    /// for the prior lookup, so `later = 1` cuts the run in the enrichment,
    /// after the search. Returns the hook answer.
    async fn prompt_cut_after_search(
        handle: &Arc<RepoHandle>,
        dctx: &DispatchContext,
        session: &str,
        later: usize,
    ) -> Value {
        store_stall::arm_cut(&handle.root, later);
        prompt_hook(handle, dctx, session).await
    }

    #[tokio::test]
    async fn entries_cut_by_the_deadline_are_not_marked_as_delivered() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            // The cut is placed by `arm_cut`; the configured deadline must
            // not fire first on a loaded box, before the search has run.
            config.hooks.user_prompt_submit_deadline_ms = 60_000;
        });
        seed_memory_entry(&handle, "cut-topic").await;
        let dctx = make_dctx();

        let cut = prompt_cut_after_search(&handle, &dctx, "cut", 1).await;
        let row = hook_event_row(&handle.root, "user_prompt_submit").await;
        assert_eq!(row["outcome"], "deadline", "{row}");
        assert!(
            row["phases"]["search"].is_u64(),
            "precondition: the run must be cut after the search, not before it: {row}"
        );
        assert_eq!(cut, json!({}));

        // Nothing was delivered, so the next prompt of the session must still
        // get the entry. Catches: dedup state marked at retrieval time, so a
        // cut run silences the entry for the rest of the session.
        let next = prompt_hook(&handle, &dctx, "cut").await;
        assert!(
            additional_context(&next).contains("cut-topic"),
            "entry silenced by a run that never answered: {next}"
        );
    }

    #[tokio::test]
    async fn shadow_run_cut_by_the_deadline_is_logged_as_deadline() {
        // Catches: the shadow row arm hardcodes outcome "shadow", so a run cut
        // after the shadow recall is set is invisible to `mdkb status` deadline
        // hits. The number of store acquisitions before the shadow recall is
        // set is not something to hard-code, so stall later and later until the
        // cut lands after it: the first row carrying a shadow object is that one.
        for later in 1..=7 {
            let tmp = TempDir::new().unwrap();
            let handle = make_handle_with(&tmp, |config| {
                config.hooks.user_prompt_submit_require_sigil = true;
                config.hooks.user_prompt_submit_shadow = true;
                config.hooks.user_prompt_submit_deadline_ms = 1200;
            });
            seed_memory_entry(&handle, "shadow-cut-topic").await;

            prompt_cut_after_search(&handle, &make_dctx(), "shadow-cut", later).await;

            let row = hook_event_row(&handle.root, "user_prompt_submit").await;
            if row["shadow"].is_object() {
                assert_eq!(row["outcome"], "deadline", "stall at link {later}: {row}");
                assert_eq!(row["phases"]["deadline_phase"], "prior");
                assert_recall_time_accounted(&row);
                return;
            }
        }
        panic!("no stall position cut the run after the shadow recall was set");
    }

    #[tokio::test]
    async fn pre_tool_log_attributes_a_search_redirect_and_prior_separately() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_promoted_prior(
            &handle,
            "pre_tool",
            r#"{"tool":"Grep"}"#,
            "Use the indexed definition first.",
        )
        .await;
        let result = dispatch_call(
            "hook.pre_tool_use",
            json!({"tool_name":"Grep","tool_input":{"pattern":"handle_session_start"},"session_id":"pre-combined"}),
            Arc::clone(&handle),
            &make_dctx(),
        )
        .await
        .unwrap();
        let context = additional_context(&result);
        assert!(context.contains("Use the indexed definition first."));
        let row = hook_event_row(&handle.root, "pre_tool_use").await;
        let redirect = row["payload_blocks"]["search_redirect"].as_u64().unwrap();
        let prior = row["payload_blocks"]["prior"].as_u64().unwrap();
        assert!(redirect > 0 && prior > 0);
        assert_eq!(redirect + prior, context.len() as u64);
    }

    #[tokio::test]
    async fn prompt_log_attributes_memory_and_document_recall() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_topic_with_content(
            &handle,
            "quarantine-mem",
            "The autoheal routine quarantines a corrupt index before rebuilding it.",
            0,
        )
        .await;
        seed_document(
            &handle,
            "docs/quarantine.md",
            "Quarantine autoheal handling",
            "The autoheal routine quarantines a corrupt index before rebuilding it.",
        )
        .await;
        let result = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt":"* how does quarantine autoheal work","session_id":"recall-payload"}),
            Arc::clone(&handle),
            &make_dctx(),
        )
        .await
        .unwrap();
        let context = additional_context(&result);
        assert!(context.contains("quarantine-mem"));
        assert!(context.contains("docs/quarantine.md"));
        let row = hook_event_row(&handle.root, "user_prompt_submit").await;
        let memory = row["payload_blocks"]["recall_memory"].as_u64().unwrap();
        let docs = row["payload_blocks"]["recall_docs"].as_u64().unwrap();
        assert!(memory > 0 && docs > 0);
        assert_eq!(memory + docs, context.len() as u64);
    }

    #[tokio::test]
    async fn prompt_log_attributes_call_graph_hint_without_recall_hits() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        // This checks payload attribution on an empty store, not whether a
        // background first-open wins a race with the hook's read-only path.
        ensure_handle_context(&handle).await.unwrap();
        let result = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt":"* who calls nonexistentHandler","session_id":"graph-hint"}),
            Arc::clone(&handle),
            &make_dctx(),
        )
        .await
        .unwrap();
        let context = additional_context(&result);
        let row = hook_event_row(&handle.root, "user_prompt_submit").await;
        assert!(
            context.contains("call-graph query"),
            "fixture must emit hint: {result}; event: {row}"
        );
        assert_eq!(row["payload_bytes"], context.len());
        assert_eq!(row["payload_blocks"]["call_graph_hint"], context.len());
    }

    #[tokio::test]
    async fn unmatched_all_tool_hooks_return_no_context_or_payload_bytes() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        for (method, event, row_name) in [
            (
                "hook.pre_tool_use",
                json!({"tool_name":"Agent","tool_input":{},"session_id":"empty-pre"}),
                "pre_tool_use",
            ),
            (
                "hook.post_tool_use",
                json!({"tool_name":"Bash","tool_input":{"command":"true"},"session_id":"empty-post"}),
                "post_tool_use",
            ),
        ] {
            let result = dispatch_call(method, event, Arc::clone(&handle), &make_dctx())
                .await
                .unwrap();
            assert_eq!(result, json!({}), "unmatched {method} must stay silent");
            // The row is written from a detached task; give it time to land
            // before asserting that it never does.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let dir = crate::store::namespace::store_dir(&handle.root)
                .unwrap_or_else(|_| handle.root.join(".mdkb"));
            let log = std::fs::read_to_string(dir.join("hook-events.jsonl")).unwrap_or_default();
            assert!(
                !log.contains(&format!(r#""event":"{row_name}""#)),
                "a tool hook that did nothing writes no row: {log}"
            );
        }
    }

    /// A hook switched off on purpose is a legitimate negative — and must be
    /// named as one, so it is never confused with a store that broke.
    #[tokio::test]
    async fn session_start_that_is_switched_off_records_disabled() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.session_start_enabled = false;
        });

        let (row, result) = session_start_row(&handle).await;

        assert_eq!(result, json!({}), "a disabled hook stays silent on stdout");
        assert_eq!(
            row["outcome"], "disabled",
            "hooks switched off must be recorded as such: {row}"
        );
    }

    /// The defect this story exists for: the store refuses to open — the v27/v28
    /// binary mismatch, 21 failed hook runs in one morning — and the row said
    /// `skipped`, exactly what a hook that is off on purpose says.
    #[tokio::test]
    async fn session_start_against_a_store_that_refuses_to_open_records_failed() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.expect("initialize");
        {
            // A store from the future, then closed: the next open must refuse it.
            let mut slot = handle.ctx.lock().await;
            let ctx = slot.take().expect("context was just initialized");
            ctx.conn
                .execute("UPDATE schema_version SET version = ?", [9999])
                .expect("write a schema version this binary cannot serve");
        }

        let (row, result) = session_start_row(&handle).await;

        assert_eq!(
            result,
            json!({}),
            "a broken store still says nothing on stdout"
        );
        assert_eq!(
            row["outcome"], "failed",
            "a store that will not open is not a skip: {row}"
        );
        let reason = row["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("9999"),
            "the reason must carry the underlying error: {row}"
        );
    }

    /// The positive control: a healthy repo emits its context, end to end
    /// through the dispatcher, and the row says `fired`.
    #[tokio::test]
    async fn session_start_on_a_healthy_store_fires_with_context() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "warmup-entry").await;

        let (row, result) = session_start_row(&handle).await;

        assert_eq!(row["outcome"], "fired", "{row}");
        assert!(
            row.get("reason").is_none(),
            "a firing hook has no reason: {row}"
        );
        let body = result
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            body.contains("warmup-entry"),
            "a healthy repo must emit its context: {body:?}"
        );
    }

    /// No store under the root: nothing to serve, and nowhere to write a row
    /// either (the event log lives inside the store that is missing), so this
    /// one is asserted on the outcome itself.
    #[tokio::test]
    async fn session_start_without_a_store_directory_records_no_store() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        std::fs::remove_dir_all(handle.root.join(".mdkb")).expect("remove the store");

        let (outcome, _) = hook_session_start_timed(&handle, None, None).await;

        assert_eq!(outcome.label(), "no_store");
        assert_eq!(outcome.into_value(), json!({}));
    }

    #[tokio::test]
    async fn hook_user_prompt_submit_silent_on_empty_prompt() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let result = hook_user_prompt_submit_impl(&handle, "").await;
        assert_eq!(result, json!({}));
    }

    #[tokio::test]
    async fn hook_user_prompt_submit_silent_on_wrapup() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let result = hook_user_prompt_submit_impl(&handle, "/clear").await;
        assert_eq!(result, json!({}));
    }

    #[tokio::test]
    async fn hook_user_prompt_submit_silent_when_no_results() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        // Empty DB → no results
        let result = hook_user_prompt_submit_impl(&handle, "find authentication bug").await;
        assert_eq!(result, json!({}));
    }

    // ── Phase 7: trigger-matched prior injection ──────────────────────────────

    #[tokio::test]
    async fn durable_rule_fires_for_either_trigger_once_per_session() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            conn.execute(
                "INSERT INTO memory_entries (id, title, content, entry_type, tags, created_at, updated_at, triggers)
                 VALUES ('agent-rule', 'Use TUIC agent', 'Use the TUICommander agent tool for subagents.', 'decision', '[]', 1, 1,
                 '[{\"tool\":\"Agent\"},{\"prompt_contains\":\"agent\"}]')",
                [],
            ).unwrap();
        }
        let dctx = make_dctx();
        let pre = dispatch_call(
            "hook.pre_tool_use",
            json!({"tool_name":"Agent","tool_input":{},"session_id":"rule-session"}),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .unwrap();
        assert!(
            additional_context(&pre).contains(
                "mdkb memory [agent-rule]: Use the TUICommander agent tool for subagents."
            ),
            "{pre}"
        );

        let repeated = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt":"start a subagent","session_id":"rule-session"}),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .unwrap();
        assert!(
            !additional_context(&repeated).contains("agent-rule"),
            "{repeated}"
        );

        // Delivery is best effort under admission contention; this control
        // tests a fresh session after the earlier hook's writes have settled.
        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
        settle_background_slot_users(&handle).await;
        let fresh = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt":"start a subagent","session_id":"fresh-session"}),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .unwrap();
        assert!(
            additional_context(&fresh).contains(
                "mdkb memory [agent-rule]: Use the TUICommander agent tool for subagents."
            ),
            "{fresh}"
        );
    }

    #[tokio::test]
    async fn durable_rule_fires_after_a_matching_tool_without_reindexing() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        {
            let guard = handle.ctx.lock().await;
            guard.as_ref().unwrap().conn.execute(
                "INSERT INTO memory_entries (id,title,content,entry_type,created_at,updated_at,triggers)
                 VALUES ('build-rule','Build rule','Check the build output.','decision',1,1,
                 '[{\"tool\":\"Bash\",\"command_contains\":\"cargo test\"}]')", [],
            ).unwrap();
        }
        let event = json!({"tool_name":"Bash","tool_input":{"command":"cargo test --lib"},"session_id":"post-rule"});
        let first = hook_post_tool_use_impl(&handle, &event).await;
        assert!(
            additional_context(&first)
                .contains("mdkb memory [build-rule]: Check the build output."),
            "{first}"
        );
        let repeated = hook_post_tool_use_impl(&handle, &event).await;
        assert!(
            !additional_context(&repeated).contains("build-rule"),
            "{repeated}"
        );
    }

    /// Seed a promoted, injectable cluster directly into the handle's store.
    async fn seed_promoted_prior(handle: &RepoHandle, kind: &str, matcher: &str, lesson: &str) {
        seed_promoted_prior_with_signature(handle, kind, matcher, lesson, None).await;
    }

    /// As [`seed_promoted_prior`], with the failure signature the belief loop
    /// checks recurrence against. Returns the cluster id.
    async fn seed_promoted_prior_with_signature(
        handle: &RepoHandle,
        kind: &str,
        matcher: &str,
        lesson: &str,
        signature: Option<&str>,
    ) -> String {
        use crate::store::priors::{
            PriorCluster, canonical_trigger_key, cluster_id_for_key, upsert_cluster,
        };
        ensure_handle_context(handle).await.unwrap();
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let key = canonical_trigger_key(kind, matcher);
        let cluster_id = cluster_id_for_key(&key);
        let now = chrono::Utc::now().timestamp();
        // The lesson the cluster projects has to exist: story 093 made the
        // injection path join `memory_entries`, so a cluster with nothing to
        // show is not injectable however promoted it looks.
        let memory_id = format!("prior-{cluster_id}");
        conn.execute(
            "INSERT OR IGNORE INTO memory_entries
                 (id, title, content, entry_type, tags, created_at, updated_at)
             VALUES (?1, ?2, ?2, 'prior', '[]', ?3, ?3)",
            rusqlite::params![&memory_id, lesson, now],
        )
        .unwrap();
        upsert_cluster(
            conn,
            &PriorCluster {
                id: cluster_id.clone(),
                canonical_trigger_key: key,
                trigger_kind: kind.into(),
                trigger_matcher: matcher.into(),
                lesson: lesson.into(),
                scope: r#"{"repo":"current"}"#.into(),
                evidence_count: 2,
                distinct_sessions: 2, // clears the injection score threshold
                injected_count: 0,
                confirmed_count: 0,
                refuted_count: 0,
                misfired_count: 0,
                state: "promoted".into(),
                promoted_memory_id: Some(memory_id),
                created_at: now,
                last_seen_at: now, // maximally fresh
                last_unrefuted_injection_at: None,
                error_signature: signature.map(str::to_string),
            },
        )
        .unwrap();
        cluster_id
    }

    #[tokio::test]
    async fn hook_pre_tool_use_injects_trigger_matched_prior_on_edit() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_promoted_prior(
            &handle,
            "pre_tool",
            r#"{"path_glob":"src/generated/**"}"#,
            "Do not edit generated files; edit the generator instead.",
        )
        .await;

        // Edit is neither Grep nor Bash — the prior must still fire.
        let path = tmp.path().join("src/generated/api.rs");
        let event = json!({
            "tool_name": "Edit",
            "tool_input": {"file_path": path.to_string_lossy()}
        });
        let result = hook_pre_tool_use_impl(&handle, &event).await;
        let ctx = result["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("");
        assert!(
            ctx.contains("mdkb prior ["),
            "expected prior, got: {result}"
        );
        assert!(ctx.contains("Do not edit generated files"));
    }

    #[tokio::test]
    async fn hook_pre_tool_use_silent_when_prior_trigger_does_not_match() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_promoted_prior(
            &handle,
            "pre_tool",
            r#"{"path_glob":"src/generated/**"}"#,
            "Do not edit generated files.",
        )
        .await;

        let path = tmp.path().join("src/handwritten.rs");
        let event = json!({
            "tool_name": "Edit",
            "tool_input": {"file_path": path.to_string_lossy()}
        });
        let result = hook_pre_tool_use_impl(&handle, &event).await;
        assert_eq!(result, json!({}), "non-matching path must not inject");
    }

    #[tokio::test]
    async fn hook_pre_tool_use_prior_suppressed_when_injection_disabled() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let handle = make_handle_with(&tmp, |config| {
            config.priors.injection_enabled = false;
        });
        seed_promoted_prior(
            &handle,
            "pre_tool",
            r#"{"path_glob":"src/generated/**"}"#,
            "Do not edit generated files.",
        )
        .await;

        let path = root.join("src/generated/api.rs");
        let event = json!({
            "tool_name": "Edit",
            "tool_input": {"file_path": path.to_string_lossy()}
        });
        let result = hook_pre_tool_use_impl(&handle, &event).await;
        assert_eq!(result, json!({}), "flag off → no prior injection");
    }

    #[tokio::test]
    async fn hook_user_prompt_submit_injects_prompt_matched_prior() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let cluster_id = seed_promoted_prior_with_signature(
            &handle,
            "prompt",
            r#"{"prompt_contains":"ripgrep"}"#,
            "Prefer ripgrep over grep for repository search.",
            None,
        )
        .await;

        let result =
            hook_user_prompt_submit_impl(&handle, "should I use ripgrep for searching?").await;
        let ctx = result["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or("");
        assert!(ctx.contains("## mdkb: priors"), "got: {result}");
        assert!(
            ctx.contains(&format!(
                "mdkb prior [{cluster_id}]: Prefer ripgrep over grep for repository search."
            )),
            "{ctx}"
        );
    }

    #[tokio::test]
    async fn prompt_prior_ignores_recall_sigil_without_running_recall() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = true;
            config.telemetry.query_events = true;
        });
        seed_promoted_prior(
            &handle,
            "prompt",
            r#"{"prompt_contains":"ripgrep"}"#,
            "Prefer ripgrep over grep for repository search.",
        )
        .await;

        let mut shadow = None;
        let hit = hook_user_prompt_submit_impl_with_dedup(
            &handle,
            "should I use ripgrep for searching?",
            "sigil-free",
            None,
            &mut shadow,
            &mut Vec::new(),
        )
        .await;
        assert!(
            additional_context(&hit).contains("Prefer ripgrep over grep for repository search."),
            "literal trigger must fire without a recall sigil: {hit}"
        );
        assert!(shadow.is_none(), "recall was not requested");
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let recalls: i64 = conn
            .query_row("SELECT COUNT(*) FROM query_events", [], |row| row.get(0))
            .unwrap();
        assert_eq!(recalls, 0, "the recall search leg must not run");
        drop(guard);

        let miss = hook_user_prompt_submit_impl(&handle, "should I use find for searching?").await;
        assert_eq!(miss, json!({}), "a nonmatching plain prompt stays silent");
    }

    #[tokio::test]
    async fn prompt_prior_matches_when_recall_query_has_only_stopwords() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = true;
        });
        seed_promoted_prior(
            &handle,
            "prompt",
            r#"{"prompt_contains":"the"}"#,
            "Check the article before publishing.",
        )
        .await;
        assert!(crate::store::search::build_recall_query("the and").is_none());

        let hit = hook_user_prompt_submit_impl(&handle, "the and").await;
        assert!(
            additional_context(&hit).contains("Check the article before publishing."),
            "literal trigger must not depend on content tokens: {hit}"
        );
    }

    #[tokio::test]
    async fn shadow_mode_observes_recall_and_injects_only_prompt_trigger() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = true;
            config.hooks.user_prompt_submit_shadow = true;
        });
        seed_promoted_prior(
            &handle,
            "prompt",
            r#"{"prompt_contains":"ripgrep"}"#,
            "Prefer ripgrep over grep for repository search.",
        )
        .await;

        let mut shadow = None;
        let hit = hook_user_prompt_submit_impl_with_dedup(
            &handle,
            "should I use ripgrep for searching?",
            "shadow-trigger",
            None,
            &mut shadow,
            &mut Vec::new(),
        )
        .await;
        assert!(shadow.is_some(), "shadow recall observation is retained");
        let body = additional_context(&hit);
        assert!(body.contains("Prefer ripgrep over grep for repository search."));
        assert!(!body.contains("## mdkb: relevant context"));
    }

    #[tokio::test]
    async fn user_prompt_submit_dedups_prompt_prior_within_same_hook_session() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        seed_promoted_prior(
            &handle,
            "prompt",
            r#"{"prompt_contains":"ripgrep"}"#,
            "Prefer ripgrep over grep for repository search.",
        )
        .await;

        let params = json!({
            "prompt": "should I use ripgrep for searching?",
            "session_id": "s1"
        });
        let first = dispatch_call(
            "hook.user_prompt_submit",
            params.clone(),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .expect("first hook");
        assert!(
            additional_context(&first).contains("Prefer ripgrep over grep"),
            "first hook should inject prior: {first}"
        );

        let second = dispatch_call("hook.user_prompt_submit", params, handle, &dctx)
            .await
            .expect("second hook");
        assert_eq!(second, json!({}), "same session must not reinject prior");
    }

    // ── Phase 3+5: Stop hook + async distiller ────────────────────────────────

    #[tokio::test]
    async fn hook_stop_noop_when_mining_disabled() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp); // mining_enabled=false by default
        let event = json!({"transcript_path": "/nonexistent", "session_id": "s1"});
        assert_eq!(hook_stop_impl(handle, &event, &make_dctx()), json!({}));
    }

    #[tokio::test]
    async fn stop_hook_triggers_backfill_even_when_mining_disabled() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp); // mining disabled by default
        assert!(!handle.backfill_in_flight.load(Ordering::Acquire));

        let event = json!({"transcript_path": "/nonexistent", "session_id": "s1"});
        let out = hook_stop_impl(Arc::clone(&handle), &event, &make_dctx());
        assert_eq!(out, json!({}), "stop still no-ops the mining path");

        // The drain must be scheduled regardless of the mining kill-switch: the
        // single-flight guard is held by the just-spawned (not-yet-polled) task.
        // hook_stop_impl is sync with no await after the spawn, so this is
        // deterministic under the current-thread test runtime.
        assert!(
            handle.backfill_in_flight.load(Ordering::Acquire),
            "stop hook must trigger a backfill even when mining is disabled"
        );
    }

    #[tokio::test]
    async fn session_start_hook_triggers_backfill() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        assert!(!handle.backfill_in_flight.load(Ordering::Acquire));

        let _ = hook_session_start_impl(&handle, None).await;

        // The spawn is the last statement before the return (no trailing await),
        // so the guard is still held when control returns here.
        assert!(
            handle.backfill_in_flight.load(Ordering::Acquire),
            "session_start hook must trigger a backfill"
        );
    }

    #[tokio::test]
    async fn session_start_disabled_skips_backfill() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.session_start_enabled = false;
        });
        let _ = hook_session_start_impl(&handle, None).await;
        assert!(
            !handle.backfill_in_flight.load(Ordering::Acquire),
            "a disabled session_start must not trigger a backfill"
        );
    }

    // ── The belief loop: an injected prior is answered at Stop ────────────────

    /// A dispatch context that keeps its background tasks, so a test can wait
    /// for the work the Stop hook detaches.
    fn make_collecting_dctx() -> DispatchContext {
        DispatchContext {
            background: Some(Arc::new(StdMutex::new(Vec::new()))),
            ..make_dctx()
        }
    }

    async fn cluster_belief(handle: &RepoHandle, cluster_id: &str) -> (i64, i64) {
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let c = crate::store::priors::get_cluster(conn, cluster_id)
            .unwrap()
            .expect("cluster exists");
        (c.confirmed_count, c.refuted_count)
    }

    /// The outcome written on the injection row, or `None` while it is open.
    async fn injection_outcome(handle: &RepoHandle, cluster_id: &str) -> Option<String> {
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        conn.query_row(
            "SELECT outcome FROM prior_injections WHERE cluster_id = ?1 AND session = 's1'",
            rusqlite::params![cluster_id],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// Inject a prior on PreToolUse, then end the session, and read the verdict:
    /// the cluster's two counters plus the outcome on the injection row, which
    /// is where a settlement that moves no counter is recorded.
    /// Mining stays OFF throughout: settling is gated on injection, not on
    /// mining, and gating it on mining would leave every prior in such a repo
    /// unsettled forever.
    async fn inject_then_stop(transcript: &str, inline: bool) -> (i64, i64, Option<String>) {
        let tmp = TempDir::new().unwrap();
        let handle = Arc::new(make_handle_with(&tmp, |config| {
            config.priors.mining_enabled = false;
        }));
        let cluster_id = seed_promoted_prior_with_signature(
            &handle,
            "pre_tool",
            r#"{"path_glob":"src/generated/**"}"#,
            "Do not edit generated files; edit the generator instead.",
            Some("error[E0433]: failed to resolve"),
        )
        .await;

        let path = tmp.path().join("src/generated/api.rs");
        let injected = hook_pre_tool_use_impl(
            &handle,
            &json!({
                "tool_name": "Edit",
                "tool_input": {"file_path": path.to_string_lossy()},
                "session_id": "s1"
            }),
        )
        .await;
        assert_ne!(injected, json!({}), "the prior must have been injected");

        let transcript_path = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript_path, transcript).unwrap();
        let event = if inline {
            json!({"episode_jsonl": transcript, "session_id": "s1"})
        } else {
            json!({"transcript_path": transcript_path.to_string_lossy(), "session_id": "s1"})
        };
        let dctx = make_collecting_dctx();
        dispatch_call("hook.stop", event, Arc::clone(&handle), &dctx)
            .await
            .expect("Stop dispatch");
        dctx.join_background().await;

        let (confirmed, refuted) = cluster_belief(&handle, &cluster_id).await;
        (
            confirmed,
            refuted,
            injection_outcome(&handle, &cluster_id).await,
        )
    }

    /// Story 092, criterion 6, end to end. This is the `pre_tool` case, the one
    /// where the operation provably ran — and it still earns nothing, because
    /// PreToolUse returns `additionalContext` and never a deny. The Edit was
    /// already committed when the prior appeared, so a quiet session shows the
    /// lesson being ignored without consequence, not the lesson working. The row
    /// closes as `unrefuted` so the next Stop hook does not ask again.
    #[tokio::test]
    async fn a_session_that_did_not_trip_the_error_does_not_confirm_the_prior() {
        let (confirmed, refuted, outcome) = inject_then_stop(MINE_BORING_TRANSCRIPT, false).await;
        assert_eq!(
            confirmed, 0,
            "a quiet session is not evidence the lesson held"
        );
        assert_eq!(refuted, 0);
        assert_eq!(
            outcome.as_deref(),
            Some("unrefuted"),
            "settled, not reopened"
        );
    }

    #[tokio::test]
    async fn the_warned_error_happening_anyway_refutes_the_prior() {
        // MINE_FIX_TRANSCRIPT carries exactly the failure the seeded cluster
        // warns about: the model was told, and hit it regardless.
        let (confirmed, refuted, outcome) = inject_then_stop(MINE_FIX_TRANSCRIPT, false).await;
        assert_eq!(refuted, 1, "the failure came back after the warning");
        assert_eq!(confirmed, 0);
        assert_eq!(outcome.as_deref(), Some("refuted"));
    }

    /// Catches: inline settlement is missing or incorrectly gated on mining.
    #[tokio::test]
    async fn hook_stop_inline_settlement_matches_transcript_with_mining_disabled() {
        for (transcript, expected) in [
            (
                MINE_BORING_TRANSCRIPT,
                (0, 0, Some("unrefuted".to_string())),
            ),
            (MINE_FIX_TRANSCRIPT, (0, 1, Some("refuted".to_string()))),
        ] {
            let inline = inject_then_stop(transcript, true).await;
            let file = inject_then_stop(transcript, false).await;
            assert_eq!(inline, expected);
            assert_eq!(inline, file, "inline and file settlement must agree");
        }
    }

    /// Catches: over-limit input is truncated, or malformed data falls back to
    /// a file and settles an outcome that the host did not report.
    #[tokio::test]
    async fn hook_stop_inline_rejects_invalid_input_without_file_fallback() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let cluster_id = seed_promoted_prior_with_signature(
            &handle,
            "pre_tool",
            r#"{"path_glob":"src/generated/**"}"#,
            "Do not edit generated files.",
            Some("error[E0433]: failed to resolve"),
        )
        .await;
        let injected = hook_pre_tool_use_impl(&handle, &json!({
            "tool_name": "Edit", "tool_input": {"file_path": tmp.path().join("src/generated/api.rs")},
            "session_id": "s1"
        })).await;
        assert_ne!(injected, json!({}));
        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript, MINE_CORRECTION_TRANSCRIPT).unwrap();
        let cases = [
            (json!(null), "must be a string"),
            (json!([]), "must be a string"),
            (json!("x".repeat(262_145)), "exceeds 262144 bytes"),
            (json!("{}\n".repeat(801)), "exceeds 800 records"),
            (
                json!(format!("{MINE_CORRECTION_TRANSCRIPT}\nnot json")),
                "record 4",
            ),
            (json!(r#"{"type":"user"}"#), "missing message"),
            (
                json!(r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#),
                "record 1",
            ),
            (
                json!(r#"{"type":"assistant","message":{"content":[{"type":"bogus"}]}}"#),
                "unsupported content block",
            ),
        ];
        for (inline, reason) in cases {
            let event = json!({"session_id": "s1", "episode_jsonl": inline,
                "transcript_path": transcript.to_string_lossy()});
            let error = stop_episode_source(&event)
                .err()
                .expect("must refuse invalid episode");
            assert!(error.contains(reason), "expected {reason:?}: {error}");
            let dctx = make_collecting_dctx();
            assert_eq!(
                hook_stop_impl(Arc::clone(&handle), &event, &dctx),
                json!({})
            );
            dctx.join_background().await;
            assert_eq!(
                injection_outcome(&handle, &cluster_id).await,
                None,
                "invalid input must not settle from the fallback transcript"
            );
        }
    }

    /// Catches: off-by-one limits reject valid evidence, truncation loses the
    /// last failure, or character counting admits oversized UTF-8 input.
    #[tokio::test]
    async fn hook_stop_inline_accepts_exact_record_and_byte_limits() {
        let tool = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"last-error","name":"Bash","input":{"command":"cargo build"}}]}}"#;
        let failure = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"last-error","is_error":true,"content":"error[E0433]: failed to resolve"}]}}"#;
        let empty = r#"{"type":"user","message":{"content":""}}"#;
        let mut records = vec![tool];
        records.extend(std::iter::repeat_n(empty, 798));
        records.push(failure);
        let exact_records = records.join("\n");
        let too_many_records = format!("{empty}\n{exact_records}");

        // Pad a real user message with multibyte text, leaving the decisive
        // tool result as the final record at the exact byte boundary.
        let unpadded = format!("{empty}\n{tool}\n{failure}");
        let padding_bytes = 262_144 - unpadded.len();
        let padding = format!(
            "{}{}",
            "é".repeat(padding_bytes / 2),
            " ".repeat(padding_bytes % 2)
        );
        let prompt = json!({"type": "user", "message": {"content": padding}}).to_string();
        let exact_bytes = format!("{prompt}\n{tool}\n{failure}");
        assert_eq!(exact_bytes.len(), 262_144, "fixture byte boundary");
        let too_many_bytes = format!("{prompt} \n{tool}\n{failure}");
        assert_eq!(too_many_bytes.len(), 262_145, "fixture byte boundary");

        for (name, episode, expected) in [
            (
                "800 records",
                exact_records,
                (0, 1, Some("refuted".to_string())),
            ),
            (
                "262144 bytes",
                exact_bytes,
                (0, 1, Some("refuted".to_string())),
            ),
            ("801 records", too_many_records, (0, 0, None)),
            ("262145 bytes", too_many_bytes, (0, 0, None)),
            (
                "empty episode",
                String::new(),
                (0, 0, Some("unrefuted".to_string())),
            ),
        ] {
            assert_eq!(
                inject_then_stop(&episode, true).await,
                expected,
                "{name}: accepted final-record failure must refute the prior; refused evidence must leave its injection open"
            );
        }
    }

    /// A prior nobody was shown has nothing to answer for. Without this, every
    /// Stop hook would confirm every promoted prior in the store.
    #[tokio::test]
    async fn a_prior_that_was_never_injected_is_not_settled() {
        let tmp = TempDir::new().unwrap();
        let handle = Arc::new(make_handle_with(&tmp, |config| {
            config.priors.mining_enabled = false;
        }));
        let cluster_id = seed_promoted_prior_with_signature(
            &handle,
            "pre_tool",
            r#"{"path_glob":"src/generated/**"}"#,
            "Do not edit generated files.",
            Some("error[E0433]: failed to resolve"),
        )
        .await;

        let transcript_path = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript_path, MINE_BORING_TRANSCRIPT).unwrap();
        let dctx = make_collecting_dctx();
        hook_stop_impl(
            Arc::clone(&handle),
            &json!({
                "transcript_path": transcript_path.to_string_lossy(),
                "session_id": "s1"
            }),
            &dctx,
        );
        dctx.join_background().await;

        assert_eq!(cluster_belief(&handle, &cluster_id).await, (0, 0));
    }

    #[tokio::test]
    async fn hook_stop_noop_when_no_distiller_configured() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.priors.mining_enabled = true; // on, but no distiller_program → still off
        });
        let event = json!({"transcript_path": "/nonexistent", "session_id": "s1"});
        assert_eq!(hook_stop_impl(handle, &event, &make_dctx()), json!({}));
    }

    /// A transcript where a Bash error is followed by a corrective Edit and a
    /// clean result — the candidate detector's ErrorFixed signal.
    const MINE_FIX_TRANSCRIPT: &str = concat!(
        r#"{"type":"user","message":{"role":"user","content":"refactor the parser"}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo build"}}]}}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"error[E0433]: failed to resolve"}]}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Edit","input":{"file_path":"src/lib.rs"}}]}}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"ok"}]}}"#,
    );

    /// An episode the cheap detector turns down: no error, no user correction.
    const MINE_BORING_TRANSCRIPT: &str = concat!(
        r#"{"type":"user","message":{"role":"user","content":"add a doc comment"}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"src/lib.rs"}}]}}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
    );

    /// A user correction can teach a preventive rule before the next edit.
    const MINE_CORRECTION_TRANSCRIPT: &str = concat!(
        r#"{"type":"user","message":{"role":"user","content":"No, edit the generator template instead of generated code."}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"src/generator.rs"}}]}}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok"}]}}"#,
    );

    /// An error lesson from a real failed Git call must be triggered by that
    /// failure, even when the external distiller suggests a broad pre-tool rule.
    #[tokio::test]
    async fn mine_episode_rejects_a_pre_tool_rule_for_a_failed_git_call() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let transcript = tmp.path().join("git-error.jsonl");
        std::fs::write(
            &transcript,
            concat!(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"g1","name":"Bash","input":{"command":"git status"}}]}}"#,
                "\n",
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"g1","is_error":true,"content":"fatal: Unable to create .git/index.lock: File exists"}]}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"g2","name":"Bash","input":{"command":"git status"}}]}}"#,
                "\n",
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"g2","content":"clean"}]}}"#,
            ),
        )
        .unwrap();
        let distilled = r#"{"is_reusable":true,"trigger":{"kind":"pre_tool","tool":"Bash","command_contains":"git ","when":"Before any Git call"},"lesson":"If Git reports index.lock, inspect the lock before retrying.","scope":{"repo":"current"},"evidence":{"failure":"Git failed with index.lock already present","fix":"Waited for the lock to clear"},"ttl_days":30}"#;
        let (program, args) = Stub {
            stdout: distilled,
            ..Default::default()
        }
        .build(tmp.path());

        let result = mine_episode_inner(
            Arc::clone(&handle),
            transcript.to_string_lossy().into_owned(),
            "git-error-session".into(),
            program,
            args,
        )
        .await;
        assert!(matches!(result, MiningOutcome::Rejected(_)));
        ensure_handle_context(&handle).await.unwrap();
        let guard = handle.ctx.lock().await;
        let count: i64 = guard
            .as_ref()
            .unwrap()
            .conn
            .query_row("SELECT COUNT(*) FROM prior_candidates", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "invalid error lesson must not be mined");
        drop(guard);

        let precise = r#"{"is_reusable":true,"trigger":{"kind":"post_tool","tool":"Bash","error_contains":"index.lock","when":"After a failed Git call reports the lock"},"lesson":"If Git reports index.lock, inspect the lock before retrying.","scope":{"repo":"current"},"evidence":{"failure":"Git failed with index.lock already present","fix":"Waited for the lock to clear"},"ttl_days":30}"#;
        let (program, args) = Stub {
            stdout: precise,
            ..Default::default()
        }
        .build(tmp.path());
        let result = mine_episode_inner(
            Arc::clone(&handle),
            transcript.to_string_lossy().into_owned(),
            "precise-error-session".into(),
            program,
            args,
        )
        .await;
        assert!(matches!(result, MiningOutcome::Distilled));
        let guard = handle.ctx.lock().await;
        let matcher: String = guard
            .as_ref()
            .unwrap()
            .conn
            .query_row("SELECT trigger_matcher FROM prior_clusters", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(matcher.contains("\"error_contains\":\"index.lock\""));
    }

    /// Every `prior_mining` event written to `hook-events.jsonl` under `root`.
    fn mining_events(root: &std::path::Path) -> Vec<Value> {
        let dir = crate::store::namespace::store_dir(root).unwrap_or_else(|_| root.join(".mdkb"));
        let Ok(content) = std::fs::read_to_string(dir.join("hook-events.jsonl")) else {
            return Vec::new();
        };
        content
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v.get("event").and_then(Value::as_str) == Some("prior_mining"))
            .collect()
    }

    /// Mining says what it actually did, once per run.
    ///
    /// `hook_stop_impl` returns `{}` before the distiller has even started, so
    /// the `stop` event logged `outcome=skipped` on 105 of 105 Stop events while
    /// mining was completely dead. The detached task is the only place that knows
    /// whether the run gated, distilled, was rejected or failed, so it is the
    /// place that has to record it — with the reason, since "failed" without the
    /// error text is what made the six-week outage invisible.
    #[tokio::test]
    async fn mine_episode_records_the_outcome_it_reached() {
        let distilled = r#"{"is_reusable":true,"trigger":{"kind":"pre_tool","when":"editing generated code","path_glob":"src/generated/**"},"lesson":"Do not edit generated files; edit the generator template.","scope":{"repo":"current","languages":["rust"]},"evidence":{"failure":"Direct edit ignored the user correction","fix":"edited the generator"},"ttl_days":30}"#;
        let not_reusable = distilled.replace(r#""is_reusable":true"#, r#""is_reusable":false"#);

        // (transcript, distiller stub, expected outcome, a substring the reason
        // must carry — empty when no reason belongs on that outcome).
        let cases: Vec<(&str, Stub, &str, &str)> = vec![
            (
                MINE_BORING_TRANSCRIPT,
                Stub {
                    stdout: distilled,
                    ..Default::default()
                },
                "gated",
                "",
            ),
            (
                MINE_CORRECTION_TRANSCRIPT,
                Stub {
                    stdout: distilled,
                    ..Default::default()
                },
                "distilled",
                "",
            ),
            (
                MINE_CORRECTION_TRANSCRIPT,
                Stub {
                    stdout: &not_reusable,
                    ..Default::default()
                },
                "rejected",
                "reusable",
            ),
            (
                MINE_CORRECTION_TRANSCRIPT,
                Stub {
                    stderr: "model overloaded\n",
                    exit: 1,
                    ..Default::default()
                },
                "failed",
                "model overloaded",
            ),
        ];

        for (transcript_body, stub, expected, reason_needle) in cases {
            let tmp = TempDir::new().unwrap();
            let handle = make_handle(&tmp);
            let transcript = tmp.path().join("transcript.jsonl");
            std::fs::write(&transcript, transcript_body).unwrap();
            let (program, args) = stub.build(tmp.path());

            mine_episode(
                Arc::clone(&handle),
                transcript.to_string_lossy().into_owned(),
                format!("sess-{expected}"),
                program,
                args,
            )
            .await;

            let events = mining_events(tmp.path());
            assert_eq!(
                events.len(),
                1,
                "exactly one prior_mining event per run, got {events:?} for {expected}"
            );
            assert_eq!(
                events[0]["outcome"], expected,
                "wrong outcome recorded: {:?}",
                events[0]
            );
            if reason_needle.is_empty() {
                assert!(
                    events[0].get("reason").is_none(),
                    "{expected} carries no reason: {:?}",
                    events[0]
                );
            } else {
                let reason = events[0]["reason"].as_str().unwrap_or_default();
                assert!(
                    reason.contains(reason_needle),
                    "{expected} must quote why ({reason_needle:?}), got {reason:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn hook_generated_correction_is_gated_with_an_operator_reason() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(
            &transcript,
            r#"{"type":"user","message":{"role":"user","content":"STOP HOOK VIOLATION: do not ask again; continue settled work."}}"#,
        )
        .unwrap();
        let stub = Stub {
            stdout: r#"{"is_reusable":true,"trigger":{"kind":"prompt","prompt_contains":"STOP HOOK VIOLATION"},"lesson":"Continue settled work.","scope":{"repo":"current"},"evidence":{"failure":"asked again","fix":"continued"},"ttl_days":30}"#,
            ..Default::default()
        };
        let (program, args) = stub.build(tmp.path());

        mine_episode(
            Arc::clone(&handle),
            transcript.to_string_lossy().into_owned(),
            "synthetic-session".into(),
            program,
            args,
        )
        .await;

        let events = mining_events(tmp.path());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["outcome"], "gated");
        assert!(
            events[0]["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("hook-generated"),
            "operator needs to know why mining skipped: {:?}",
            events[0]
        );
    }

    /// Promotion is the event worth watching, so it is its own outcome.
    ///
    /// A mined prior does nothing until its cluster recurs across two distinct
    /// sessions and gets promoted — that is the point at which it starts being
    /// injected. Folding promotion into `distilled` would hide the difference
    /// between "the pipeline works" and "the pipeline works and taught the model
    /// something", which is the whole question `mdkb status` is asked.
    #[tokio::test]
    async fn mine_episode_records_promotion_separately_from_distillation() {
        let distilled = r#"{"is_reusable":true,"trigger":{"kind":"pre_tool","when":"editing generated code","path_glob":"src/generated/**"},"lesson":"Do not edit generated files; edit the generator template.","scope":{"repo":"current","languages":["rust"]},"evidence":{"failure":"Direct edit ignored the user correction","fix":"edited the generator"},"ttl_days":30}"#;

        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript, MINE_CORRECTION_TRANSCRIPT).unwrap();

        // The same lesson from two distinct sessions: the recurrence gate.
        let (program, args) = Stub {
            stdout: distilled,
            ..Default::default()
        }
        .build(tmp.path());
        for session in ["sess-a", "sess-b"] {
            mine_episode(
                Arc::clone(&handle),
                transcript.to_string_lossy().into_owned(),
                session.to_string(),
                program.clone(),
                args.clone(),
            )
            .await;
        }

        let outcomes: Vec<String> = mining_events(tmp.path())
            .iter()
            .map(|e| e["outcome"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(
            outcomes,
            vec!["distilled", "promoted"],
            "the first session integrates, the second promotes"
        );
    }

    /// Catches: inline-only Stop silently skips mining at the transcript_path gate.
    #[tokio::test]
    async fn hook_stop_inline_episode_mines_without_transcript_path() {
        let mut snapshots = Vec::new();
        for inline in [true, false] {
            let tmp = TempDir::new().unwrap();
            let distilled = r#"{"is_reusable":true,"trigger":{"kind":"pre_tool","when":"editing generated code","path_glob":"src/generated/**"},"lesson":"Do not edit generated files; edit the generator template.","scope":{"repo":"current","languages":["rust"]},"evidence":{"failure":"Direct edit ignored the user correction","fix":"edited the generator"},"ttl_days":30}"#;
            let (program, args) = Stub {
                stdout: distilled,
                ..Default::default()
            }
            .build(tmp.path());
            let handle = Arc::new(make_handle_with(&tmp, |config| {
                config.priors.mining_enabled = true;
                config.priors.distiller_program = Some(program);
                config.priors.distiller_args = args;
            }));
            let transcript = tmp.path().join("episode.jsonl");
            let mut event = json!({"session_id": "inline-session"});
            if inline {
                event["episode_jsonl"] = json!(MINE_CORRECTION_TRANSCRIPT);
            } else {
                std::fs::write(&transcript, MINE_CORRECTION_TRANSCRIPT).unwrap();
                event["transcript_path"] = json!(transcript.to_string_lossy());
            }
            let dctx = make_collecting_dctx();
            assert_eq!(
                hook_stop_impl(Arc::clone(&handle), &event, &dctx),
                json!({})
            );
            dctx.join_background().await;
            ensure_handle_context(&handle).await.unwrap();
            let guard = handle.ctx.lock().await;
            let count: i64 = guard
                .as_ref()
                .unwrap()
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM prior_candidates WHERE source_session = 'inline-session'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                count, 1,
                "Stop must persist the mined prior (inline={inline})"
            );
            let snapshot: (String, String, String, String) = guard.as_ref().unwrap().conn.query_row(
            "SELECT lesson, trigger_kind, trigger_matcher, source_session FROM prior_candidates",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).unwrap();
            assert_eq!(
                snapshot.0,
                "Do not edit generated files; edit the generator template."
            );
            snapshots.push(snapshot);
        }
        assert_eq!(
            snapshots[0], snapshots[1],
            "inline and file mining must agree"
        );
    }

    #[tokio::test]
    async fn mine_episode_persists_candidate_via_fake_distiller() {
        use crate::store::priors::{canonical_trigger_key, cluster_id_for_key, get_cluster};

        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript, MINE_CORRECTION_TRANSCRIPT).unwrap();

        // Fake distiller: consume stdin (the prompt), emit a valid distilled prior.
        let distilled = r#"{"is_reusable":true,"trigger":{"kind":"pre_tool","when":"editing generated code","path_glob":"src/generated/**"},"lesson":"Do not edit generated files; edit the generator template.","scope":{"repo":"current","languages":["rust"]},"evidence":{"failure":"Direct edit ignored the user correction","fix":"edited the generator"},"ttl_days":30}"#;
        let (program, args) = Stub {
            stdout: distilled,
            ..Default::default()
        }
        .build(tmp.path());

        mine_episode(
            Arc::clone(&handle),
            transcript.to_string_lossy().into_owned(),
            "sess-1".to_string(),
            program,
            args,
        )
        .await;

        // One session → a candidate cluster exists (not yet promoted).
        ensure_handle_context(&handle).await.unwrap();
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let key = canonical_trigger_key(
            "pre_tool",
            r#"{"path_glob":"src/generated/**","when":"editing generated code"}"#,
        );
        let cluster = get_cluster(conn, &cluster_id_for_key(&key))
            .unwrap()
            .expect("mining created a candidate cluster");
        assert_eq!(cluster.state, "candidate");
        assert_eq!(cluster.distinct_sessions, 1);
        assert!(cluster.lesson.contains("Do not edit generated files"));
    }

    /// End-to-end proof of the fence tolerance, at the level that actually
    /// failed: `claude -p` wraps its answer in a ```json fence, mdkb rejected it
    /// as NotJson, and mining produced nothing for six weeks. Same episode, same
    /// lesson, only the wrapping differs — a cluster must appear.
    #[tokio::test]
    async fn mine_episode_accepts_a_distiller_that_fences_its_json() {
        use crate::store::priors::{canonical_trigger_key, cluster_id_for_key, get_cluster};

        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript, MINE_CORRECTION_TRANSCRIPT).unwrap();

        let distilled = r#"{"is_reusable":true,"trigger":{"kind":"pre_tool","when":"editing generated code","path_glob":"src/generated/**"},"lesson":"Do not edit generated files; edit the generator template.","scope":{"repo":"current","languages":["rust"]},"evidence":{"failure":"Direct edit ignored the user correction","fix":"edited the generator"},"ttl_days":30}"#;
        let fenced = format!("Here you go:\n```json\n{distilled}\n```\n");
        let (program, args) = Stub {
            stdout: &fenced,
            ..Default::default()
        }
        .build(tmp.path());

        mine_episode(
            Arc::clone(&handle),
            transcript.to_string_lossy().into_owned(),
            "sess-fenced".to_string(),
            program,
            args,
        )
        .await;

        ensure_handle_context(&handle).await.unwrap();
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let key = canonical_trigger_key(
            "pre_tool",
            r#"{"path_glob":"src/generated/**","when":"editing generated code"}"#,
        );
        let cluster = get_cluster(conn, &cluster_id_for_key(&key))
            .unwrap()
            .expect("a fenced answer must still mine a candidate cluster");
        assert_eq!(cluster.distinct_sessions, 1);
    }

    /// A distiller that takes its prompt in argv (`grok -p`) mines just as well,
    /// and one that fails writes nothing — the failure is reported, not absorbed
    /// into a half-built cluster.
    #[tokio::test]
    async fn mine_episode_honours_the_prompt_placeholder_and_persists_nothing_on_failure() {
        use crate::store::priors::{canonical_trigger_key, cluster_id_for_key, get_cluster};

        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript, MINE_CORRECTION_TRANSCRIPT).unwrap();
        let key = canonical_trigger_key(
            "pre_tool",
            r#"{"path_glob":"src/generated/**","when":"editing generated code"}"#,
        );
        let cluster_id = cluster_id_for_key(&key);

        // Exits non-zero with a usage message, the shape of a misconfigured CLI.
        let broken_dir = tmp.path().join("broken");
        std::fs::create_dir(&broken_dir).unwrap();
        let (program, args) = Stub {
            stdout: "usage: distill [OPTIONS]",
            exit: 2,
            stdin: StubStdin::Ignored,
            ..Default::default()
        }
        .build(&broken_dir);
        mine_episode(
            Arc::clone(&handle),
            transcript.to_string_lossy().into_owned(),
            "sess-broken".to_string(),
            program,
            args,
        )
        .await;
        ensure_handle_context(&handle).await.unwrap();
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            assert!(
                get_cluster(conn, &cluster_id).unwrap().is_none(),
                "a failed distiller must leave the store untouched"
            );
        }

        // The prompt arrives in argv: the stub answers only when it got an
        // argument, so a cluster appears only if substitution happened.
        let distilled = r#"{"is_reusable":true,"trigger":{"kind":"pre_tool","when":"editing generated code","path_glob":"src/generated/**"},"lesson":"Do not edit generated files; edit the generator template.","scope":{"repo":"current","languages":["rust"]},"evidence":{"failure":"Direct edit ignored the user correction","fix":"edited the generator"},"ttl_days":30}"#;
        let argv_dir = tmp.path().join("argv");
        std::fs::create_dir(&argv_dir).unwrap();
        let (program, args) = Stub {
            stdout: distilled,
            argv: StubArgv::Required,
            ..Default::default()
        }
        .build(&argv_dir);
        mine_episode(
            Arc::clone(&handle),
            transcript.to_string_lossy().into_owned(),
            "sess-argv".to_string(),
            program,
            args,
        )
        .await;
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let cluster = get_cluster(conn, &cluster_id)
            .unwrap()
            .expect("the prompt must reach argv and the answer must be mined");
        assert_eq!(cluster.distinct_sessions, 1);
    }

    /// Catches: re-mining a lesson whose promoted prior already expired writes
    /// the archived row's file back into `entries/`, so doctor reports the
    /// projection drift this projection step was meant to remove and the next
    /// sync revives the expired prior.
    #[tokio::test]
    async fn mine_episode_does_not_reproject_an_expired_promoted_prior() {
        let tmp = TempDir::new().unwrap();
        drop(Context::init(tmp.path()).unwrap());
        let handle = make_handle(&tmp);
        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript, MINE_CORRECTION_TRANSCRIPT).unwrap();
        let distilled = r#"{"is_reusable":true,"trigger":{"kind":"pre_tool","when":"editing generated code","path_glob":"src/generated/**"},"lesson":"Do not edit generated files; edit the generator template instead.","scope":{"repo":"current","languages":["rust"]},"evidence":{"failure":"Direct edit ignored the user correction","fix":"edited the generator"},"ttl_days":30}"#;
        let (program, args) = Stub {
            stdout: distilled,
            ..Default::default()
        }
        .build(tmp.path());
        let mine = |session: &str| {
            mine_episode(
                Arc::clone(&handle),
                transcript.to_string_lossy().into_owned(),
                session.to_string(),
                program.clone(),
                args.clone(),
            )
        };
        mine("sess-1").await;
        mine("sess-2").await;
        {
            // The prior TTL lapses: the same sweep `mdkb update` runs.
            let guard = handle.ctx.lock().await;
            let ctx = guard.as_ref().unwrap();
            let later = chrono::Utc::now().timestamp() + 10 * 365 * 86_400;
            let expired = crate::store::memory::archive_expired(&ctx.conn, later).unwrap();
            assert_eq!(expired.len(), 1, "the promoted prior must expire");
            crate::store::memory_file::dispose_projections(&ctx.conn, &expired);
            assert_eq!(
                crate::core::memory_sync::projection_file_and_row_counts(ctx).unwrap(),
                (0, 0)
            );
        }
        mine("sess-3").await;
        let guard = handle.ctx.lock().await;
        let ctx = guard.as_ref().unwrap();
        assert_eq!(
            crate::core::memory_sync::projection_file_and_row_counts(ctx).unwrap(),
            (0, 0),
            "an archived prior must stay out of entries/"
        );
    }

    /// The full flagship loop: two independent sessions distill the same lesson,
    /// the cluster crosses the promotion gate, and a trigger-matching PreToolUse
    /// injects it. This lives in-module (not a `tests/` binary) on purpose: the
    /// Stop hook detaches `mine_episode` via `tokio::spawn` and returns before it
    /// finishes, and `pretool_prior_block` reads only an ALREADY-open context — so
    /// a one-shot CLI invocation can neither await mining nor warm the ctx. The
    /// end-to-end promote→inject path is only observable with a live handle.
    #[tokio::test]
    async fn mine_episode_promotes_across_two_sessions_and_injects_matched_prior() {
        use crate::store::priors::{canonical_trigger_key, cluster_id_for_key, get_cluster};

        let tmp = TempDir::new().unwrap();
        // Use the real store layout: make_handle alone creates only .mdkb.
        drop(Context::init(tmp.path()).unwrap());
        let handle = make_handle(&tmp);

        let transcript = tmp.path().join("transcript.jsonl");
        std::fs::write(&transcript, MINE_CORRECTION_TRANSCRIPT).unwrap();

        // Fake distiller: consume the prompt on stdin, emit a valid pre_tool prior
        // whose glob targets generated files. Identical output both sessions → one
        // trigger key → one cluster whose distinct_sessions climbs to the promotion
        // gate (PROMOTION_MIN_SESSIONS = 2).
        let distilled = r#"{"is_reusable":true,"trigger":{"kind":"pre_tool","when":"editing generated code","path_glob":"src/generated/**"},"lesson":"Do not edit generated files; edit the generator template instead.","scope":{"repo":"current","languages":["rust"]},"evidence":{"failure":"Direct edit ignored the user correction","fix":"edited the generator"},"ttl_days":30}"#;
        let (program, args) = Stub {
            stdout: distilled,
            ..Default::default()
        }
        .build(tmp.path());

        for session in ["sess-1", "sess-2", "sess-2"] {
            mine_episode(
                Arc::clone(&handle),
                transcript.to_string_lossy().into_owned(),
                session.to_string(),
                program.clone(),
                args.clone(),
            )
            .await;
            // Catches: automatic promotion commits a memory row without its file.
            let guard = handle.ctx.lock().await;
            let ctx = guard.as_ref().unwrap();
            let expected = usize::from(session != "sess-1");
            assert_eq!(
                crate::core::memory_sync::projection_file_and_row_counts(ctx).unwrap(),
                (expected, expected),
                "projection counts after mining {session}"
            );
        }

        // Two distinct sessions crossed the gate: the cluster is promoted and has
        // minted a backing memory id.
        let key = canonical_trigger_key(
            "pre_tool",
            r#"{"path_glob":"src/generated/**","when":"editing generated code"}"#,
        );
        let cluster_id = cluster_id_for_key(&key);
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            let cluster = get_cluster(conn, &cluster_id)
                .unwrap()
                .expect("mining created a cluster");
            assert_eq!(
                cluster.state, "promoted",
                "two distinct sessions must promote the cluster"
            );
            assert_eq!(cluster.distinct_sessions, 2);
            assert!(
                cluster.promoted_memory_id.is_some(),
                "promotion mints a backing memory id"
            );
        }

        // A PreToolUse whose repo-relative path matches the prior's glob injects
        // the lesson verbatim.
        let edit_path = tmp.path().join("src/generated/schema.rs");
        let hit = pretool_prior_block(
            &handle,
            "Edit",
            &json!({"file_path": edit_path.to_string_lossy()}),
            "sess-inject",
            RECALL_PAYLOAD_BUDGET_BYTES,
        )
        .await
        .expect("promoted prior must inject on a matching PreToolUse");
        assert!(
            hit.contains(&format!(
                "mdkb prior [{cluster_id}]: Do not edit generated files"
            )),
            "injected block must carry the verdict id and lesson: {hit}"
        );

        let repeated = pretool_prior_block(
            &handle,
            "Edit",
            &json!({"file_path": edit_path.to_string_lossy()}),
            "sess-inject",
            RECALL_PAYLOAD_BUDGET_BYTES,
        )
        .await;
        assert!(
            repeated.is_none(),
            "a session must see each prior once: {repeated:?}"
        );
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            assert_eq!(
                get_cluster(conn, &cluster_id)
                    .unwrap()
                    .unwrap()
                    .injected_count,
                1,
                "a skipped duplicate must not increment injection telemetry"
            );
        }

        // A new lesson installed after the first call remains eligible in the
        // same session; deduplication is per prior, not per tool invocation.
        let second_matcher = r#"{"path_glob":"src/generated/schema.rs"}"#;
        let second_key = canonical_trigger_key("pre_tool", second_matcher);
        let second_id = cluster_id_for_key(&second_key);
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            crate::store::priors::upsert_cluster(
                conn,
                &crate::store::priors::PriorCluster {
                    id: second_id.clone(),
                    canonical_trigger_key: second_key,
                    trigger_kind: "pre_tool".into(),
                    trigger_matcher: second_matcher.into(),
                    lesson: "Check the schema generator output.".into(),
                    scope: r#"{"repo":"current"}"#.into(),
                    evidence_count: 2,
                    distinct_sessions: 2,
                    injected_count: 0,
                    confirmed_count: 0,
                    refuted_count: 0,
                    misfired_count: 0,
                    state: "candidate".into(),
                    promoted_memory_id: None,
                    created_at: chrono::Utc::now().timestamp(),
                    last_seen_at: chrono::Utc::now().timestamp(),
                    last_unrefuted_injection_at: None,
                    error_signature: None,
                },
            )
            .unwrap();
            crate::store::priors::promote_cluster(conn, &second_id, chrono::Utc::now().timestamp())
                .unwrap();
        }
        let second_call = pretool_prior_block(
            &handle,
            "Edit",
            &json!({"file_path": edit_path.to_string_lossy()}),
            "sess-inject",
            RECALL_PAYLOAD_BUDGET_BYTES,
        )
        .await
        .expect("a newly matching prior must still inject");
        assert_eq!(
            second_call,
            format!(
                "mdkb prior [{second_id}]: Check the schema generator output.\nmdkb prior session: sess-inject"
            )
        );

        let next_session = pretool_prior_block(
            &handle,
            "Edit",
            &json!({"file_path": tmp.path().join("src/generated/other.rs").to_string_lossy()}),
            "sess-next",
            RECALL_PAYLOAD_BUDGET_BYTES,
        )
        .await;
        let expected_next = format!(
            "mdkb prior [{cluster_id}]: Do not edit generated files; edit the generator template instead.\nmdkb prior session: sess-next"
        );
        assert_eq!(next_session.as_deref(), Some(expected_next.as_str()));

        // A path outside the glob surfaces nothing — injection is trigger-scoped,
        // never global.
        let unrelated_path = tmp.path().join("src/hand_written.rs");
        let unrelated = pretool_prior_block(
            &handle,
            "Edit",
            &json!({"file_path": unrelated_path.to_string_lossy()}),
            "sess-inject",
            RECALL_PAYLOAD_BUDGET_BYTES,
        )
        .await;
        assert!(
            unrelated.is_none(),
            "a path outside the glob must not inject the prior: {unrelated:?}"
        );
    }

    /// A `post_tool` prior reaches the model it was mined for.
    ///
    /// Before this, `post_tool` was an accepted trigger kind with no matcher and
    /// no injection point, so a lesson like "regenerate after touching the
    /// template" was mined, promoted and then silently stranded. The lesson has
    /// to arrive at PostToolUse, alongside the reindex signal rather than
    /// instead of it.
    #[tokio::test]
    async fn hook_post_tool_use_injects_a_matching_post_tool_prior() {
        use crate::store::priors::{canonical_trigger_key, cluster_id_for_key, promote_cluster};

        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let file = tmp.path().join("src").join("schema.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "// generated").unwrap();

        let matcher = r#"{"path_glob":"src/**"}"#;
        let key = canonical_trigger_key("post_tool", matcher);
        let cluster_id = cluster_id_for_key(&key);
        ensure_handle_context(&handle).await.unwrap();
        {
            let mut guard = handle.ctx.lock().await;
            let ctx = guard.as_mut().unwrap();
            crate::store::priors::upsert_cluster(
                &ctx.conn,
                &crate::store::priors::PriorCluster {
                    id: cluster_id.clone(),
                    canonical_trigger_key: key,
                    trigger_kind: "post_tool".into(),
                    trigger_matcher: matcher.into(),
                    lesson: "Run the generator after editing the template.".into(),
                    scope: r#"{"repo":"current"}"#.into(),
                    evidence_count: 2,
                    distinct_sessions: 2,
                    injected_count: 0,
                    confirmed_count: 0,
                    refuted_count: 0,
                    misfired_count: 0,
                    state: "candidate".into(),
                    promoted_memory_id: None,
                    created_at: chrono::Utc::now().timestamp(),
                    last_seen_at: chrono::Utc::now().timestamp(),
                    last_unrefuted_injection_at: None,
                    error_signature: None,
                },
            )
            .unwrap();
            promote_cluster(&ctx.conn, &cluster_id, chrono::Utc::now().timestamp()).unwrap();
        }

        let event = json!({
            "tool_name": "Write",
            "tool_input": {"file_path": file.to_str().unwrap()},
            "session_id": "post-once",
        });
        let result = hook_post_tool_use_impl(&handle, &event).await;
        let injected = result["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default();
        assert!(
            injected.contains(&format!(
                "mdkb prior [{cluster_id}]: Run the generator after editing the template."
            )),
            "a matching post_tool prior must be injected, got: {result}"
        );
        assert!(injected.contains("mdkb prior session: post-once"));
        assert_eq!(
            result["hookSpecificOutput"]["hookEventName"], "PostToolUse",
            "the block must be labelled for the event it answers: {result}"
        );
        assert_eq!(
            result["queued"], true,
            "injecting a prior must not cancel the reindex the hook exists for: {result}"
        );

        let repeated = hook_post_tool_use_impl(&handle, &event).await;
        assert!(
            repeated.get("hookSpecificOutput").is_none(),
            "a repeated PostToolUse in the same session must not show the prior: {repeated}"
        );
        assert_eq!(repeated["queued"], true, "reindex still runs: {repeated}");
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            assert_eq!(
                crate::store::priors::get_cluster(conn, &cluster_id)
                    .unwrap()
                    .unwrap()
                    .injected_count,
                1
            );
        }

        // A tool call outside the glob gets the reindex and no lesson.
        let other = tmp.path().join("notes.md");
        std::fs::write(&other, "text").unwrap();
        let result = hook_post_tool_use_impl(
            &handle,
            &json!({"tool_name": "Write", "tool_input": {"file_path": other.to_str().unwrap()}}),
        )
        .await;
        assert!(
            result.get("hookSpecificOutput").is_none(),
            "injection is trigger-scoped, never global: {result}"
        );
    }

    /// A lesson about a tool that never reindexes still arrives.
    ///
    /// `Bash` is not in `REINDEX_TOOLS`, so the hook used to return early for it.
    /// Matching priors before that gate is what makes "run the generator after
    /// the build" reachable — the majority of post-hoc lessons are about commands,
    /// not file writes.
    #[tokio::test]
    async fn hook_post_tool_use_injects_a_prior_for_a_tool_that_never_reindexes() {
        use crate::store::priors::{canonical_trigger_key, cluster_id_for_key, promote_cluster};

        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);

        let matcher = r#"{"command_contains":"cargo build"}"#;
        let key = canonical_trigger_key("post_tool", matcher);
        let cluster_id = cluster_id_for_key(&key);
        ensure_handle_context(&handle).await.unwrap();
        {
            let mut guard = handle.ctx.lock().await;
            let ctx = guard.as_mut().unwrap();
            crate::store::priors::upsert_cluster(
                &ctx.conn,
                &crate::store::priors::PriorCluster {
                    id: cluster_id.clone(),
                    canonical_trigger_key: key,
                    trigger_kind: "post_tool".into(),
                    trigger_matcher: matcher.into(),
                    lesson: "Check mbx explain --last before blaming the build.".into(),
                    scope: r#"{"repo":"current"}"#.into(),
                    evidence_count: 2,
                    distinct_sessions: 2,
                    injected_count: 0,
                    confirmed_count: 0,
                    refuted_count: 0,
                    misfired_count: 0,
                    state: "candidate".into(),
                    promoted_memory_id: None,
                    created_at: chrono::Utc::now().timestamp(),
                    last_seen_at: chrono::Utc::now().timestamp(),
                    last_unrefuted_injection_at: None,
                    error_signature: None,
                },
            )
            .unwrap();
            promote_cluster(&ctx.conn, &cluster_id, chrono::Utc::now().timestamp()).unwrap();
        }

        let bash_event = json!({
            "tool_name": "Bash",
            "tool_input": {"command": "cargo build --lib"},
            "session_id": "build-session"
        });
        let result = hook_post_tool_use_impl(&handle, &bash_event).await;
        let injected = result["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap_or_default();
        assert!(
            injected.contains("Check mbx explain --last before blaming the build."),
            "a post_tool prior on a non-reindex tool must still be injected, got: {result}"
        );
        assert!(
            result.get("queued").is_none(),
            "Bash queues no reindex; only the lesson is added: {result}"
        );
        let repeated = hook_post_tool_use_impl(&handle, &bash_event).await;
        assert_eq!(repeated, json!({}), "second Bash call stays silent");
        let next_session = hook_post_tool_use_impl(
            &handle,
            &json!({
                "tool_name": "Bash",
                "tool_input": {"command": "cargo build --lib"},
                "session_id": "later-session"
            }),
        )
        .await;
        assert!(
            next_session["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap_or_default()
                .contains("Check mbx explain --last before blaming the build."),
            "a distinct session gets the lesson again: {next_session}"
        );
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            assert_eq!(
                crate::store::priors::get_cluster(conn, &cluster_id)
                    .unwrap()
                    .unwrap()
                    .injected_count,
                2,
                "only the two actual emissions count"
            );
        }
    }

    #[tokio::test]
    async fn failed_git_call_injects_only_the_matching_error_lesson() {
        use crate::store::priors::{canonical_trigger_key, cluster_id_for_key, promote_cluster};

        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let matcher = r#"{"tool":"Bash","error_contains":"index.lock"}"#;
        let key = canonical_trigger_key("post_tool", matcher);
        let cluster_id = cluster_id_for_key(&key);
        ensure_handle_context(&handle).await.unwrap();
        {
            let mut guard = handle.ctx.lock().await;
            let ctx = guard.as_mut().unwrap();
            crate::store::priors::upsert_cluster(
                &ctx.conn,
                &crate::store::priors::PriorCluster {
                    id: cluster_id.clone(),
                    canonical_trigger_key: key,
                    trigger_kind: "post_tool".into(),
                    trigger_matcher: matcher.into(),
                    lesson: "Inspect the existing index.lock before retrying Git.".into(),
                    scope: r#"{"repo":"current"}"#.into(),
                    evidence_count: 2,
                    distinct_sessions: 2,
                    injected_count: 0,
                    confirmed_count: 0,
                    refuted_count: 0,
                    misfired_count: 0,
                    state: "candidate".into(),
                    promoted_memory_id: None,
                    created_at: chrono::Utc::now().timestamp(),
                    last_seen_at: chrono::Utc::now().timestamp(),
                    last_unrefuted_injection_at: None,
                    error_signature: None,
                },
            )
            .unwrap();
            promote_cluster(&ctx.conn, &cluster_id, chrono::Utc::now().timestamp()).unwrap();
        }

        let success = json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash", "tool_input": {"command": "git status"},
            "tool_response": {"stdout": "clean", "stderr": ""},
            "session_id": "successful-git"
        });
        assert_eq!(hook_post_tool_use_impl(&handle, &success).await, json!({}));

        let unrelated_failure = json!({
            "hook_event_name": "PostToolUseFailure",
            "tool_name": "Bash", "tool_input": {"command": "git status"},
            "error": "Exit code 128\nfatal: not a git repository",
            "session_id": "unrelated-failure"
        });
        assert_eq!(
            hook_post_tool_use_impl(&handle, &unrelated_failure).await,
            json!({})
        );

        let lock_failure = json!({
            "hook_event_name": "PostToolUseFailure",
            "tool_name": "Bash", "tool_input": {"command": "git status"},
            "error": "Exit code 128\nUnable to create .git/index.lock: File exists",
            "session_id": "lock-failure"
        });
        let result = hook_post_tool_use_impl(&handle, &lock_failure).await;
        assert_eq!(
            result["hookSpecificOutput"]["hookEventName"],
            "PostToolUseFailure"
        );
        assert!(
            result["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap_or_default()
                .contains("Inspect the existing index.lock"),
            "a matching tool failure must deliver the lesson: {result}"
        );
    }

    #[tokio::test]
    async fn hook_post_tool_use_ignores_unknown_tool() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let event = json!({"tool_name": "Bash", "tool_input": {"command": "ls"}});
        let result = hook_post_tool_use_impl(&handle, &event).await;
        assert_eq!(result, json!({}));
    }

    #[tokio::test]
    async fn hook_post_tool_use_injects_valid_path() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        // Create a real file so canonicalize_under_cwd can resolve the parent dir
        let file = tmp.path().join("src").join("lib.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "fn main() {}").unwrap();
        let event = json!({
            "tool_name": "Write",
            "tool_input": {"file_path": file.to_str().unwrap()},
        });
        let result = hook_post_tool_use_impl(&handle, &event).await;
        assert_eq!(
            result,
            json!({"queued": true}),
            "post_tool_use returns queued on success"
        );
    }

    #[tokio::test]
    async fn hook_pre_tool_use_suggests_symbol_search() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let event = json!({
            "tool_name": "Grep",
            "tool_input": {"pattern": "handle_session_start"},
        });
        let result = hook_pre_tool_use_impl(&handle, &event).await;
        assert!(
            result.get("hookSpecificOutput").is_some(),
            "must suggest alternative for plain identifier"
        );
    }

    #[tokio::test]
    async fn hook_pre_tool_use_silent_for_non_grep_tool() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let event = json!({
            "tool_name": "Read",
            "tool_input": {"file_path": "src/lib.rs"},
        });
        let result = hook_pre_tool_use_impl(&handle, &event).await;
        assert_eq!(result, json!({}));
    }

    #[tokio::test]
    async fn dispatch_call_routes_hook_session_start() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        let result = dispatch_call("hook.session_start", json!({}), handle, &dctx)
            .await
            .expect("must not error");
        // Empty index → silent, but the call must succeed
        assert!(result == json!({}) || result.get("hookSpecificOutput").is_some());
    }

    #[tokio::test]
    async fn dispatch_call_routes_hook_pre_tool_use() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        let event = json!({
            "tool_name": "Grep",
            "tool_input": {"pattern": "dispatch_call"},
        });
        let result = dispatch_call("hook.pre_tool_use", event, handle, &dctx)
            .await
            .expect("must not error");
        assert!(result.get("hookSpecificOutput").is_some());
    }

    // ── PERF-A1: query embedding runs off the ctx lock (story 056) ──────

    // ── ARCH-A1: RAII guard for reindex flags (story 066) ───────────────

    #[test]
    fn active_flag_guard_clears_flag_on_panic() {
        // The reindex wedge: a panic mid-reindex must not leave the in-flight
        // flag stuck true (which would make every future reindex a no-op).
        let flag = Arc::new(AtomicBool::new(false));
        let flag_for_closure = Arc::clone(&flag);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = ActiveFlagGuard::arm(flag_for_closure).expect("arm");
            panic!("simulated reindex panic");
        }));
        assert!(result.is_err(), "panic should propagate to catch_unwind");
        assert!(
            !flag.load(Ordering::Relaxed),
            "guard must clear the flag on a panic unwind, not leave the handle wedged"
        );
    }

    #[test]
    fn active_flag_guard_is_single_flight_and_rearmable() {
        let flag = Arc::new(AtomicBool::new(false));
        let g1 = ActiveFlagGuard::arm(Arc::clone(&flag));
        assert!(g1.is_some(), "first arm succeeds");
        assert!(
            ActiveFlagGuard::arm(Arc::clone(&flag)).is_none(),
            "second arm is blocked while the first is active"
        );
        drop(g1);
        assert!(
            ActiveFlagGuard::arm(Arc::clone(&flag)).is_some(),
            "re-armable once the guard drops"
        );
    }

    // ── PERF-A3: hook_dedup eviction (story 067) ────────────────────────

    #[test]
    fn hook_dedup_lru_caps_session_count() {
        // Many short-lived, distinct sessions (e.g. abnormally-ended clients that
        // never send a Stop) must not grow the map without bound.
        let dctx = make_dctx();
        for i in 0..(MAX_HOOK_SESSIONS + 100) {
            dctx.with_hook_session(&format!("repo|session:{i}"), |s| {
                s.memory_ids.insert("m".to_string());
            });
        }
        let count = dctx.hook_dedup.lock().unwrap().sessions.len();
        assert!(
            count <= MAX_HOOK_SESSIONS,
            "session map must stay bounded by the LRU cap, got {count}"
        );
    }

    #[test]
    fn hook_dedup_ttl_evicts_stale_sessions() {
        let dctx = make_dctx();
        dctx.with_hook_session("repo|session:stale", |s| {
            s.memory_ids.insert("m".to_string());
        });

        // Backdate the stale session beyond the TTL, then touch a different one:
        // the TTL sweep in with_hook_session must drop the stale entry.
        {
            let mut state = dctx.hook_dedup.lock().unwrap();
            let stale = state.sessions.get_mut("repo|session:stale").unwrap();
            stale.last_touched = std::time::Instant::now()
                .checked_sub(HOOK_SESSION_TTL + std::time::Duration::from_secs(1))
                .expect("instant underflow");
        }

        dctx.with_hook_session("repo|session:fresh", |s| {
            s.memory_ids.insert("m".to_string());
        });

        let state = dctx.hook_dedup.lock().unwrap();
        assert!(
            !state.sessions.contains_key("repo|session:stale"),
            "a session untouched past the TTL must be evicted"
        );
        assert!(
            state.sessions.contains_key("repo|session:fresh"),
            "the freshly-touched session must remain"
        );
    }

    #[tokio::test]
    async fn embed_query_off_lock_completes_without_hanging() {
        // Deterministic + portable: the helper every recall/search site now
        // calls before locking must complete (never hang/panic) whether or not
        // an ONNX model is present. With a model it yields a non-empty vector;
        // without one it degrades to None (BM25 fallback).
        let out = embed_query_off_lock(
            "hook dispatcher architecture",
            crate::llm::embeddings::Model::MiniLm,
        )
        .await;
        if let Some(v) = out {
            assert!(!v.is_empty(), "an embedding vector must be non-empty");
        }
    }

    #[tokio::test]
    #[ignore = "requires ONNX model download (see tests/e2e_llm.rs convention)"]
    async fn embeds_run_concurrently_off_the_runtime() {
        // PERF-A1 proof: embedding is on the blocking pool, not serialized by
        // the async runtime or a shared lock. N concurrent embeds must overlap,
        // so wall-time stays far below N × single-embed latency. If a future
        // change moved embedding back under a single held mutex, the calls would
        // serialize and this margin would collapse.
        crate::llm::release_cached_service();
        let single_t0 = std::time::Instant::now();
        embed_query_off_lock("warm up the model", crate::llm::embeddings::Model::MiniLm).await;
        let single = single_t0.elapsed();

        const N: usize = 8;
        let all_t0 = std::time::Instant::now();
        let handles: Vec<_> = (0..N)
            .map(|i| {
                tokio::spawn(async move {
                    embed_query_off_lock(
                        &format!("query {i}"),
                        crate::llm::embeddings::Model::MiniLm,
                    )
                    .await
                })
            })
            .collect();
        for h in handles {
            h.await.unwrap();
        }
        let concurrent = all_t0.elapsed();
        assert!(
            concurrent < single * (N as u32),
            "concurrent embeds ({concurrent:?}) should overlap, not serialize \
             to N×single ({:?})",
            single * (N as u32)
        );
    }
    /// Stalls the first statement step of the next query on this store for
    /// `ms`, from inside SQLite, on whichever thread runs it.
    async fn stall_next_query(handle: &RepoHandle, ms: u64) {
        let guard = handle.ctx.lock().await;
        let slow = std::sync::atomic::AtomicBool::new(true);
        let _ = guard.as_ref().unwrap().conn.progress_handler(
            1,
            Some(move || {
                if slow.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                }
                false
            }),
        );
    }

    #[tokio::test]
    async fn prompt_behind_a_cut_search_meets_its_own_deadline() {
        // Catches: the lock wait sits outside the timed part (or the next
        // prompt waits for the cut search to end), so prompt 2 answers only
        // when prompt 1's orphaned search finishes.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.user_prompt_submit_deadline_ms = 150;
        });
        seed_memory_entry(&handle, "behind-topic").await;
        // A busy slot is bypassed now, so the stall is on the hook's store
        // acquisition itself: both prompts are cut, each at its own deadline.
        store_stall::arm_all(&handle.root, std::time::Duration::from_secs(2));
        let dctx = make_dctx();

        let first = prompt_hook(&handle, &dctx, "first").await;
        assert_eq!(first, json!({}));
        let t0 = std::time::Instant::now();
        let second = prompt_hook(&handle, &dctx, "second").await;
        let waited = t0.elapsed();

        assert_eq!(second, json!({}));
        assert!(
            waited < std::time::Duration::from_millis(700),
            "second prompt took {waited:?} behind a cut search; its deadline was 150 ms"
        );
    }

    #[tokio::test]
    async fn hook_telemetry_behind_a_slow_store_leaves_the_runtime_free() {
        // Catches: `record_hook_call` runs its SQLite write inline on the
        // runtime thread, so a cut prompt's detached telemetry freezes every
        // timer (the next prompt's deadline included) until the store answers.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "telemetry-topic").await;
        stall_next_query(&handle, 1000).await;

        let telemetry_handle = Arc::clone(&handle);
        let telemetry = tokio::spawn(async move {
            record_hook_call(&telemetry_handle, "hook.user_prompt_submit").await;
        });
        let t0 = std::time::Instant::now();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let slept = t0.elapsed();
        telemetry.await.unwrap();

        assert!(
            slept < std::time::Duration::from_millis(500),
            "a 50 ms timer fired after {slept:?}: the runtime thread was held by the store write"
        );
    }

    #[tokio::test]
    async fn store_is_released_after_a_cut_search_ends() {
        // Catches: the orphaned blocking search leaks the store guard (moved
        // into a task that is never joined or panics past it), so MCP tools and
        // indexer writes block forever on `ctx.lock()`.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.user_prompt_submit_deadline_ms = 150;
        });
        seed_memory_entry(&handle, "release-topic").await;
        stall_next_query(&handle, 800).await;

        let result = prompt_hook(&handle, &make_dctx(), "release").await;
        assert_eq!(result, json!({}));

        let t0 = std::time::Instant::now();
        let acquired =
            tokio::time::timeout(std::time::Duration::from_secs(5), handle.ctx.lock()).await;
        assert!(
            acquired.is_ok(),
            "store still locked {:?} after the cut search should have ended",
            t0.elapsed()
        );
    }

    #[tokio::test]
    async fn prompt_after_a_cut_search_recalls_normally() {
        // Catches: a cut run leaves state behind (dedup mark, repeat
        // fingerprint, ledger row) so the same session's next prompt is
        // silenced even though nothing was ever injected.
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.user_prompt_submit_deadline_ms = 400;
        });
        seed_memory_entry(&handle, "after-cut-topic").await;
        stall_next_query(&handle, 1200).await;
        let dctx = make_dctx();

        let cut = prompt_hook(&handle, &dctx, "same-session").await;
        assert_eq!(cut, json!({}));
        // Let the orphaned search end and release the store.
        drop(handle.ctx.lock().await);

        // The same store under a generous deadline: this half checks what the
        // next prompt returns, and 400 ms is not enough for it on a loaded box.
        let patient = handle_sharing_store_of(&handle, |_| {});
        let again = prompt_hook(&patient, &dctx, "same-session").await;
        assert!(
            additional_context(&again).contains("after-cut-topic"),
            "next prompt after a cut run got nothing: {again}"
        );
    }

    /// Catches: the statement-level corruption close dropping the context but
    /// not the process's probed-sound record.
    #[test]
    fn a_reported_corruption_close_forgets_the_process_probe() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Context::init(dir.path()).unwrap();
        let db_path = ctx.db_path.clone();
        {
            let _guard = crate::store::mutation_lock::acquire(&db_path, "test").unwrap();
            crate::store::heal::ensure_sound_locked(&db_path, false).unwrap();
        }
        assert!(crate::store::heal::has_process_probe(&db_path));
        let mut slot = Some(ctx);
        let error = mcp_store_error(
            "statement",
            crate::Error::from(crate::error::ErrorKind::IndexCorrupt {
                path: db_path.clone(),
            }),
        );
        let _ = close_context_on_reported_corruption::<()>(&mut slot, "test", Err(error));
        assert!(slot.is_none() && !crate::store::heal::has_process_probe(&db_path));
    }

    /// Holds the store slot inside a mutation closure: `work` runs first, then
    /// the closure waits for the release signal, then `finish` runs.
    async fn critic_hold_slot(
        handle: &RepoHandle,
        work: impl FnOnce(&Context) + Send + 'static,
        finish: impl FnOnce(&Context) + Send + 'static,
    ) -> (std::sync::mpsc::Sender<()>, tokio::task::JoinHandle<()>) {
        ensure_handle_context(handle).await.unwrap();
        let ctx = Arc::clone(&handle.ctx);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let held = tokio::task::spawn_blocking(move || {
            crate::core::run_mutation(&ctx, "critic hold", |ctx| -> crate::error::Result<()> {
                work(ctx);
                started_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(std::time::Duration::from_secs(20));
                finish(ctx);
                Ok(())
            });
        });
        started_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the mutation never took the slot");
        (release_tx, held)
    }

    /// Waits until the embedding backfill a session start spawned has left the
    /// slot for good. The backfill takes the slot twice (count, then mutation),
    /// so one acquisition of the slot can land between the two and prove nothing:
    /// the single-flight flag is what says it is over.
    async fn settle_background_slot_users(handle: &RepoHandle) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while handle.backfill_in_flight.load(Ordering::Acquire) {
            assert!(
                std::time::Instant::now() < deadline,
                "the embedding backfill never finished"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        drop(handle.ctx.lock().await);
    }

    /// Catches (#254-b729): a settle that only takes the slot once, which slips
    /// into the gap between the backfill's count and its mutation and lets the
    /// backfill hold the slot during the control session start, so the control
    /// bypasses a busy slot and reports no drift.
    #[tokio::test(flavor = "multi_thread")]
    async fn settling_waits_for_a_backfill_that_has_not_yet_taken_the_slot_again() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        handle.backfill_in_flight.store(true, Ordering::Release);
        let backfill = Arc::clone(&handle);
        tokio::spawn(async move {
            // The gap: the slot is free while the backfill is still in flight.
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            let guard = Arc::clone(&backfill.ctx).lock_owned().await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            drop(guard);
            backfill.backfill_in_flight.store(false, Ordering::Release);
        });

        settle_background_slot_users(&handle).await;

        assert!(
            !handle.backfill_in_flight.load(Ordering::Acquire) && handle.ctx.try_lock().is_ok(),
            "the settle returned while the backfill was still in flight"
        );
    }

    /// Catches (#209-bc4b): the session-start doctor comparing the live entry
    /// files with the snapshot's rows while a memory mutation has written a file
    /// and not yet committed its row, so every session that starts during a
    /// memory write opens with a false "memory.projection_drift" warning.
    #[tokio::test(flavor = "multi_thread")]
    async fn critic_session_start_during_an_in_flight_projection_write_reports_no_drift() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_memory_entry(&handle, "warm-1").await;
        let entries_dir = {
            let guard = handle.ctx.lock().await;
            guard.as_ref().unwrap().memory_dir().join("entries")
        };
        std::fs::create_dir_all(&entries_dir).unwrap();
        std::fs::write(entries_dir.join("warm-1.md"), "projection of warm-1").unwrap();

        let baseline = hook_session_start_impl(&handle, None).await;
        assert!(
            !additional_context(&baseline).contains("memory.projection_drift"),
            "the baseline already drifts, the test proves nothing: {baseline}"
        );

        let inflight = entries_dir.join("inflight.md");
        let (release, held) = critic_hold_slot(
            &handle,
            move |_| std::fs::write(&inflight, "written, row not committed yet").unwrap(),
            |_| {},
        )
        .await;
        let during = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            hook_session_start_impl(&handle, None),
        )
        .await;
        release.send(()).unwrap();
        held.await.unwrap();
        let during = during.expect("the session start waited for the mutation");

        // The embedding backfill the session starts spawned takes the slot as
        // soon as it is released; wait it out, or the control below would itself
        // bypass a busy slot.
        settle_background_slot_users(&handle).await;

        // Control: the same file with no row IS drift once nothing is in flight,
        // so the channel under test does carry the finding.
        let after = hook_session_start_impl(&handle, None).await;
        assert!(
            additional_context(&after).contains("memory.projection_drift"),
            "control: a settled orphan file must be reported: {after}"
        );
        assert!(
            !additional_context(&during).contains("memory.projection_drift"),
            "a half-applied mutation was reported as drift: {during}"
        );
    }

    /// Catches (#209-bc4b): a bypass connection that sees a mutation's
    /// uncommitted rows (shared connection, immutable open), delivering a
    /// trigger line from a half-applied write.
    #[tokio::test(flavor = "multi_thread")]
    async fn critic_a_bypass_read_never_sees_an_uncommitted_row() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dctx = make_dctx();
        let (release, held) = critic_hold_slot(
            &handle,
            |ctx| {
                ctx.conn
                    .execute_batch(
                        "BEGIN IMMEDIATE; \
                         INSERT INTO memory_entries (id, title, content, entry_type, tags, created_at, updated_at, triggers) \
                         VALUES ('half', 'half', 'Half applied rule.', 'decision', '[]', 1, 1, '[{\"prompt_contains\":\"zzhalf\"}]');",
                    )
                    .unwrap();
            },
            |ctx| ctx.conn.execute_batch("COMMIT;").unwrap(),
        )
        .await;
        let during = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            prompt_body(&dctx, &handle, "zzhalf please", "half-session"),
        )
        .await;
        release.send(()).unwrap();
        held.await.unwrap();
        let during = during.expect("the prompt waited for the mutation");
        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
        settle_background_slot_users(&handle).await;
        let after = prompt_body(&dctx, &handle, "zzhalf please", "half-session-2").await;

        assert!(!during.contains("Half applied rule."), "{during}");
        assert!(
            after.contains("Half applied rule."),
            "control: the committed row must be delivered: {after}"
        );
    }

    /// Catches (#209-bc4b): a hook that finds the slot empty (first hook of a
    /// repo since the daemon started) opening it inline, so the full-file
    /// `quick_check` of the first open is paid as the hook's context phase
    /// (1.2 s on a 418 MB store). The hook reads beside the slot and the slot
    /// opens behind it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_on_an_empty_slot_reads_beside_it_and_the_slot_opens_behind() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        // A daemon that has not opened this store yet.
        *handle.ctx.lock().await = None;

        let store = hook_store(&handle).await.unwrap();
        assert!(store.is_bypass(), "the hook opened the empty slot inline");
        drop(store);

        let opened = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while handle.ctx.lock().await.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(opened.is_ok(), "nothing opened the slot behind the hook");
    }

    /// Catches (#209-bc4b): `record_recall` on an empty slot queueing its write
    /// before the background open has the slot, so the write meets an empty
    /// slot and is dropped ("the store was closed before it could be written")
    /// — the first prompt of a repo since the daemon started leaves no ledger
    /// row.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_recall_row_written_while_the_slot_is_empty_is_kept() {
        for attempt in 0..8 {
            let tmp = TempDir::new().unwrap();
            let handle = make_handle(&tmp);
            ensure_handle_context(&handle).await.unwrap();
            *handle.ctx.lock().await = None;

            record_recall(&handle, "s1", RecallMode::Automatic, 0.5, Vec::new());

            let kept = tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    {
                        let guard = handle.ctx.lock().await;
                        if let Some(ctx) = guard.as_ref() {
                            let rows =
                                crate::store::recall_ledger::prompts_since(&ctx.conn, 0).unwrap();
                            if rows == 1 {
                                return;
                            }
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(
                kept.is_ok(),
                "attempt {attempt}: the recall row of a prompt on an empty slot was lost"
            );
        }
    }

    /// Catches (#209-bc4b): a recall row queued while the startup document
    /// reindex owns the store (slot empty, flag set) being dropped with "the
    /// store was closed", and no warm task being spawned per hook meanwhile.
    /// No warm open exists in this test: the queued write opens the slot itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_recall_row_queued_during_the_startup_reindex_is_kept() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        *handle.ctx.lock().await = None;
        handle.doc_reindex_active.store(true, Ordering::Relaxed);

        record_recall(&handle, "s1", RecallMode::Automatic, 0.5, Vec::new());
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            handle.ctx.lock().await.is_none(),
            "the store was opened while the reindex owned it"
        );

        handle.doc_reindex_active.store(false, Ordering::Relaxed);
        let kept = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                {
                    let guard = handle.ctx.lock().await;
                    if let Some(ctx) = guard.as_ref() {
                        if crate::store::recall_ledger::prompts_since(&ctx.conn, 0).unwrap() == 1 {
                            return;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            kept.is_ok(),
            "the recall row queued during the reindex was lost"
        );
    }

    /// Waits for a queued write to run or not, on a paused clock: yields and
    /// lets the blocking pool finish without moving virtual time.
    async fn settle_blocking() {
        for _ in 0..40 {
            tokio::task::yield_now().await;
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Wait for an observable blocking-pool result without advancing a paused
    /// Tokio clock. Real I/O needs a real deadline, not a fixed settle window.
    async fn wait_until_blocking(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            tokio::task::yield_now().await;
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Catches: initialization beyond the former 600s cap losing required rows
    /// or opening a second context while the initializer still owns the store.
    #[tokio::test(start_paused = true)]
    async fn a_queued_write_survives_the_former_reindex_cap() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        *handle.ctx.lock().await = None;
        handle.doc_reindex_active.store(true, Ordering::Relaxed);
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        write_behind_slot(
            SlotOpener::of(&handle),
            "retained cap test",
            counting_write(&ran),
        );
        settle_blocking().await;
        tokio::time::advance(std::time::Duration::from_secs(601)).await;
        settle_blocking().await;
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "write ran under initialization"
        );
        let key = Arc::as_ptr(&handle.ctx) as usize;
        assert!(
            deferred_writes().contains_key(&key),
            "initialization lost queued write"
        );
        assert!(
            handle.ctx.try_lock().unwrap().is_none(),
            "store opened under initialization"
        );
        handle.doc_reindex_active.store(false, Ordering::Release);
        tokio::time::advance(std::time::Duration::from_millis(200)).await;
        wait_until_blocking("retained write drained", || {
            ran.load(Ordering::SeqCst) == 1 && !deferred_writes().contains_key(&key)
        })
        .await;
    }

    /// Catches (#209-bc4b): the wait for the reindex being a fixed delay or the
    /// cap, so a reindex that ends after minutes still loses its queued write
    /// or delays it to the cap. Released at 300 s, the write lands at once.
    #[tokio::test(start_paused = true)]
    async fn a_queued_write_lands_when_the_reindex_ends_before_the_cap() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        *handle.ctx.lock().await = None;
        handle.doc_reindex_active.store(true, Ordering::Relaxed);

        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&ran);
        write_behind_slot(SlotOpener::of(&handle), "release test", move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        tokio::time::advance(std::time::Duration::from_secs(300)).await;
        settle_blocking().await;
        assert_eq!(ran.load(Ordering::SeqCst), 0, "ran during the reindex");

        handle.doc_reindex_active.store(false, Ordering::Relaxed);
        tokio::time::advance(std::time::Duration::from_millis(200)).await;
        wait_until_blocking("the released write ran", || ran.load(Ordering::SeqCst) == 1).await;
        assert_eq!(ran.load(Ordering::SeqCst), 1, "the write was lost");
        assert!(
            handle.ctx.lock().await.is_some(),
            "the write did not open the slot"
        );
    }

    /// Catches (#215-ef2e): a warm tokenless prompt writing its recall ledger
    /// inline, so another process writer blocks the runtime past the deadline.
    #[tokio::test]
    async fn tokenless_recall_answers_before_foreign_writer_releases_and_keeps_its_row() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_deadline_ms = 100;
        });
        ensure_handle_context(&handle).await.unwrap();
        let db_path = handle.ctx.lock().await.as_ref().unwrap().db_path.clone();
        let writer =
            crate::store::mutation_lock::acquire_writer(&db_path, "foreign writer").unwrap();
        let (release, released) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            // Bound the pre-fix failure: inline admission cannot return until
            // this watchdog releases the real OS lock. No CPU load is generated.
            let answered_first = released
                .recv_timeout(std::time::Duration::from_secs(3))
                .is_ok();
            drop(writer);
            answered_first
        });
        let out = dispatch_call(
            "hook.user_prompt_submit",
            json!({"prompt": "???", "session_id": "foreign-writer"}),
            Arc::clone(&handle),
            &make_dctx(),
        )
        .await
        .unwrap();
        let _ = release.send(());
        let answered_first = holder.join().unwrap();
        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;

        assert!(
            answered_first,
            "the response waited for foreign writer admission"
        );
        assert_eq!(out, json!({}));
        let guard = handle.ctx.lock().await;
        let sessions: Vec<String> = guard
            .as_ref()
            .unwrap()
            .conn
            .prepare("SELECT session FROM recall_prompts ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(sessions, vec!["foreign-writer"]);
    }

    /// Catches (#209-bc4b): the hook's recall leg waiting for the reindex that
    /// its ledger write waits for. `record_recall` returns without advancing
    /// the clock.
    #[tokio::test(start_paused = true)]
    async fn record_recall_does_not_wait_for_the_reindex() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        *handle.ctx.lock().await = None;
        handle.doc_reindex_active.store(true, Ordering::Relaxed);

        let done = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            record_recall(&handle, "s1", RecallMode::Automatic, 0.5, Vec::new());
        })
        .await;
        assert!(done.is_ok(), "the hook waited for the reindex");
    }

    /// Catches (#209-bc4b): every hook that queues a write during the startup
    /// reindex starting its own polling task (100 ms, up to 600 s), so the task
    /// count grows with the hooks. One waiter per slot, and every write joins it.
    #[tokio::test(flavor = "multi_thread")]
    async fn fifty_hooks_during_a_reindex_leave_one_waiter_and_lose_no_row() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        *handle.ctx.lock().await = None;
        handle.doc_reindex_active.store(true, Ordering::Relaxed);

        for i in 0..50 {
            record_recall(
                &handle,
                &format!("s{i}"),
                RecallMode::Automatic,
                0.5,
                Vec::new(),
            );
        }
        let key = Arc::as_ptr(&handle.ctx) as usize;
        {
            let queues = deferred_writes();
            let queue = queues.get(&key).expect("the slot has a queue");
            assert!(
                queue
                    .waiting
                    .as_ref()
                    .is_some_and(|task| !task.is_finished()),
                "a waiter owns the queue"
            );
            assert_eq!(queue.writes.len(), 50, "every write joined the one waiter");
        }

        handle.doc_reindex_active.store(false, Ordering::Relaxed);
        let kept = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                {
                    let guard = handle.ctx.lock().await;
                    if let Some(ctx) = guard.as_ref() {
                        if crate::store::recall_ledger::prompts_since(&ctx.conn, 0).unwrap() == 50 {
                            return;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(kept.is_ok(), "rows were lost by the coalesced waiter");
        let drained = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while deferred_writes().contains_key(&key) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(drained.is_ok(), "the waiter left its queue behind");
    }

    fn counting_write(
        ran: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> impl FnOnce(&Context) -> crate::error::Result<()> + Send + 'static {
        let ran = Arc::clone(ran);
        move |_| {
            ran.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let waited = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(waited.is_ok(), "timed out: {what}");
    }

    /// Catches (#209-bc4b): the waiter dropping its queue entry in a step apart
    /// from the check that the queue is empty, so a write pushed while the
    /// waiter exits (or while a batch runs) joins a queue nobody drains and is
    /// lost. 8 tasks push 50 writes each against a free slot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn writes_pushed_while_the_waiter_drains_and_exits_are_all_run() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let pushers: Vec<_> = (0..8)
            .map(|_| {
                let (handle, ran) = (Arc::clone(&handle), Arc::clone(&ran));
                tokio::spawn(async move {
                    for _ in 0..50 {
                        write_behind_slot(SlotOpener::of(&handle), "stress", counting_write(&ran));
                        tokio::task::yield_now().await;
                    }
                })
            })
            .collect();
        for pusher in pushers {
            pusher.await.unwrap();
        }
        wait_until("every pushed write ran", || {
            ran.load(Ordering::SeqCst) >= 400
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            ran.load(Ordering::SeqCst),
            400,
            "a write ran twice or was lost"
        );
        let key = Arc::as_ptr(&handle.ctx) as usize;
        wait_until("the queue entry is removed", || {
            !deferred_writes().contains_key(&key)
        })
        .await;
    }

    /// Catches: cancelling an unpolled waiter drops the last slot Arc while
    /// its queued writes survive, allowing another slot to reuse its address.
    #[test]
    fn pending_queue_retains_its_slot_identity_after_unpolled_shutdown() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let slot = Arc::downgrade(&handle.ctx);
        let key = Arc::as_ptr(&handle.ctx) as usize;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            write_behind_slot(SlotOpener::of(&handle), "identity", |_| Ok(()));
        });
        drop(runtime);
        drop(handle);
        let retained = slot.upgrade().is_some();
        // Always clean up, including on failure, to keep the test independent.
        deferred_writes().remove(&key);
        assert!(retained, "queued writes outlived their slot identity");
        assert!(slot.upgrade().is_none(), "retired queue leaked its slot");
    }

    /// Catches: admitting each row separately rewrites and fsyncs writer-lock
    /// metadata for every row, making a queued batch exceed its drain budget.
    // Unix only: Windows locks the writer sidecar mandatorily, so the rows cannot read it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_batch_preserves_one_writer_admission_between_rows() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let held = Arc::clone(&handle.ctx).try_lock_owned().unwrap();
        let lock = crate::store::mutation_lock::writer_lock_path(&held.as_ref().unwrap().db_path);
        let marker = b"one admission spans the batch";
        let first_lock = lock.clone();
        let (observed_tx, observed_rx) = tokio::sync::oneshot::channel();
        write_behind_slot(SlotOpener::of(&handle), "batch first", move |_| {
            // Admission writes diagnostic metadata to this real sidecar. A
            // second admission would replace the bytes before the next row.
            std::fs::write(first_lock, marker)?;
            Ok(())
        });
        write_behind_slot(SlotOpener::of(&handle), "batch second", move |_| {
            let bytes = std::fs::read(lock)?;
            observed_tx.send(bytes).unwrap();
            Ok(())
        });
        // Both writes enter the same batch while its slot is held.
        drop(held);
        let observed = tokio::time::timeout(std::time::Duration::from_secs(10), observed_rx)
            .await
            .expect("the batch completed")
            .unwrap();
        assert_eq!(observed, marker, "the batch reacquired writer admission");
    }

    /// Catches: an unlimited admitted batch holds off foreign CLI writers for
    /// its entire backlog instead of releasing admission after 64 rows.
    // Unix only: Windows locks the writer sidecar mandatorily, so the rows cannot read it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_bursts_release_writer_admission_after_sixty_four_rows() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let held = Arc::clone(&handle.ctx).try_lock_owned().unwrap();
        let lock = crate::store::mutation_lock::writer_lock_path(&held.as_ref().unwrap().db_path);
        let marker = b"current admitted batch";
        let starts = Arc::new(StdMutex::new(Vec::new()));
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for row in 0..130 {
            let (lock, starts, ran) = (lock.clone(), Arc::clone(&starts), Arc::clone(&ran));
            write_behind_slot(SlotOpener::of(&handle), "bounded batch", move |_| {
                if std::fs::read(&lock)? != marker {
                    starts.lock().unwrap().push(row);
                }
                std::fs::write(lock, marker)?;
                ran.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        }
        drop(held);
        // Catches (#275-bb30): a fixed wall-clock polling deadline makes
        // correct admission fail under suite load. Join the actual drain;
        // its completion must still account for every row and batch boundary.
        settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
        assert_eq!(
            ran.load(Ordering::SeqCst),
            130,
            "rows were lost or duplicated"
        );
        assert_eq!(*starts.lock().unwrap(), [0, 64, 128]);
    }

    /// Catches (critic r5): a drain cancelled mid-batch leaves a queue entry
    /// with no writes and a dead task that nothing ever removes, so the store
    /// connection of a dropped handle stays pinned for the life of the process.
    #[test]
    fn critic_r5_cancelled_drain_with_nothing_pending_releases_its_slot() {
        let tmp = TempDir::new().unwrap();
        let handle = handle_at(tmp.path().to_path_buf(), |_| {});
        *handle.ctx.try_lock().unwrap() = Some(Context::init(tmp.path()).unwrap());
        let slot = Arc::downgrade(&handle.ctx);
        let key = Arc::as_ptr(&handle.ctx) as usize;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let doomed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        doomed.block_on(async {
            write_behind_slot(SlotOpener::of(&handle), "r5 mid-batch", move |_| {
                started_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                Ok(())
            });
            tokio::time::timeout(std::time::Duration::from_secs(3), started_rx)
                .await
                .unwrap()
                .unwrap();
        });
        doomed.shutdown_timeout(std::time::Duration::ZERO);
        release_tx.send(()).unwrap();
        drop(handle);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while slot.upgrade().is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let released = slot.upgrade().is_none();
        deferred_writes().remove(&key);
        assert!(released, "an empty, abandoned queue still pins its slot");
    }

    /// Catches (critic r5): one panicking write in a batch drops every write
    /// queued behind it in the same batch, because the batch dies with the
    /// blocking task.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn critic_r5_a_panicking_write_does_not_drop_the_rest_of_its_batch() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let held = Arc::clone(&handle.ctx).try_lock_owned().unwrap();
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        write_behind_slot(SlotOpener::of(&handle), "r5 first", counting_write(&ran));
        write_behind_slot(SlotOpener::of(&handle), "r5 panics", |_| panic!("r5 write"));
        write_behind_slot(SlotOpener::of(&handle), "r5 third", counting_write(&ran));
        drop(held);
        wait_until("the writes around the panic ran", || {
            ran.load(Ordering::SeqCst) == 2
        })
        .await;
    }

    /// Catches (critic r5): enqueues that find a terminated waiter at the same
    /// time each respawn one (or none), duplicating, reordering or losing the
    /// stranded row and the new ones.
    #[test]
    fn critic_r5_concurrent_enqueues_after_a_dead_waiter_run_each_row_once() {
        let tmp = TempDir::new().unwrap();
        let handle = handle_at(tmp.path().to_path_buf(), |_| {});
        *handle.ctx.try_lock().unwrap() = Some(Context::init(tmp.path()).unwrap());
        let key = Arc::as_ptr(&handle.ctx) as usize;
        let order = Arc::new(StdMutex::new(Vec::<usize>::new()));
        let push = |id: usize| {
            let order = Arc::clone(&order);
            move |_: &Context| {
                order.lock().unwrap().push(id);
                Ok(())
            }
        };
        let doomed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        doomed.block_on(async {
            write_behind_slot(SlotOpener::of(&handle), "r5 stale", push(0));
        });
        drop(doomed);
        let later = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let gate = Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (1..=8)
            .map(|id| {
                let (handle, gate, rt) = (
                    Arc::clone(&handle),
                    Arc::clone(&gate),
                    later.handle().clone(),
                );
                let write = push(id);
                std::thread::spawn(move || {
                    let _enter = rt.enter();
                    gate.wait();
                    write_behind_slot(SlotOpener::of(&handle), "r5 racer", write);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let done = later.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while order.lock().unwrap().len() < 9 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
        });
        let ran = order.lock().unwrap().clone();
        deferred_writes().remove(&key);
        assert!(done.is_ok(), "rows missing, ran {ran:?}");
        assert_eq!(ran[0], 0, "the stranded row ran after newer rows: {ran:?}");
        let mut sorted = ran.clone();
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            (0..=8).collect::<Vec<_>>(),
            "a row ran twice: {ran:?}"
        );
    }

    /// Catches (#209-bc4b): writes of one slot running out of the order they
    /// were queued in (a batch drained from the back, or each hook racing its
    /// own task for the lock). The ledger keeps rows in insertion order.
    #[tokio::test(flavor = "multi_thread")]
    async fn queued_writes_run_in_the_order_they_were_queued() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        handle.doc_reindex_active.store(true, Ordering::Relaxed);
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        for i in 0..20usize {
            let order = Arc::clone(&order);
            write_behind_slot(SlotOpener::of(&handle), "order", move |_| {
                order.lock().unwrap().push(i);
                Ok(())
            });
        }
        handle.doc_reindex_active.store(false, Ordering::Relaxed);
        wait_until("all 20 ran", || order.lock().unwrap().len() == 20).await;
        assert_eq!(*order.lock().unwrap(), (0..20).collect::<Vec<_>>());
    }

    /// Catches: writes retained past startup's former cap being stranded or
    /// replayed twice when a fresh enqueue arrives after initialization.
    #[tokio::test(start_paused = true)]
    async fn retained_reindex_writes_and_fresh_writes_all_run_once() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        *handle.ctx.lock().await = None;
        handle.doc_reindex_active.store(true, Ordering::Release);
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for _ in 0..3 {
            write_behind_slot(SlotOpener::of(&handle), "retained", counting_write(&ran));
        }
        settle_blocking().await;
        tokio::time::advance(std::time::Duration::from_secs(601)).await;
        settle_blocking().await;
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        let key = Arc::as_ptr(&handle.ctx) as usize;
        assert_eq!(deferred_writes().get(&key).unwrap().writes.len(), 3);
        handle.doc_reindex_active.store(false, Ordering::Release);
        write_behind_slot(SlotOpener::of(&handle), "fresh", counting_write(&ran));
        tokio::time::advance(std::time::Duration::from_millis(200)).await;
        wait_until_blocking("all retained and fresh writes drained once", || {
            ran.load(Ordering::SeqCst) == 4 && !deferred_writes().contains_key(&key)
        })
        .await;
    }

    /// Catches (#209-bc4b): a waiter cancelled with its runtime (shutdown, or
    /// an aborted task) leaving `waiting` set under the slot's address, so a
    /// later write on that slot, or on a new slot allocated at the same
    /// address, joins a queue nobody drains and is never run.
    #[test]
    fn a_waiter_cancelled_with_its_runtime_does_not_swallow_later_writes() {
        let build = || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap()
        };
        let tmp = TempDir::new().unwrap();
        let first = build();
        let handle = first.block_on(async {
            let handle = make_handle(&tmp);
            ensure_handle_context(&handle).await.unwrap();
            *handle.ctx.lock().await = None;
            handle.doc_reindex_active.store(true, Ordering::Relaxed);
            let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            write_behind_slot(SlotOpener::of(&handle), "doomed", counting_write(&ran));
            handle
        });
        drop(first);

        let second = build();
        second.block_on(async {
            handle.doc_reindex_active.store(false, Ordering::Relaxed);
            let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            write_behind_slot(SlotOpener::of(&handle), "later", counting_write(&ran));
            wait_until("a write queued after a cancelled waiter ran", || {
                ran.load(Ordering::SeqCst) == 1
            })
            .await;
        });
    }

    /// Catches (#209-bc4b): the background open ignoring `doc_reindex_active`,
    /// so a hook arriving while the startup reindex owns the store (slot taken
    /// out, flag set) opens a second context over it; and the opposite, a flag
    /// left in the way once the reindex is done.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_background_open_waits_out_a_document_reindex() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        *handle.ctx.lock().await = None;

        handle.doc_reindex_active.store(true, Ordering::Relaxed);
        ensure_handle_context_unless_busy(&handle);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(
            handle.ctx.lock().await.is_none(),
            "a context was opened while the document reindex owned the store"
        );

        handle.doc_reindex_active.store(false, Ordering::Relaxed);
        ensure_handle_context_unless_busy(&handle);
        let opened = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while handle.ctx.lock().await.is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(opened.is_ok(), "the slot stayed empty after the reindex");
    }

    /// Catches (#209-bc4b): a hook that reads a torn store through its
    /// read-only context before the first integrity probe leaving the slot
    /// unprobed, so the damaged file is never quarantined and rebuilt.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hook_reading_a_torn_store_on_an_empty_slot_still_gets_it_healed() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        {
            let mut guard = handle.ctx.lock().await;
            let ctx = guard.as_ref().unwrap();
            ctx.conn
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            let db_path = ctx.db_path.clone();
            *guard = None;
            let len = std::fs::metadata(&db_path).unwrap().len();
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&db_path)
                .unwrap();
            file.set_len(len / 2).unwrap();
        }

        let mut store = hook_store(&handle).await.expect("the hook answers");
        // A torn read may fail or not, depending on which pages it touches; it
        // must not panic and must not keep the corrupt context alive.
        let _ = crate::core::run_guarded_read(store.slot(), "torn read", |ctx| {
            Ok(ctx
                .conn
                .query_row("SELECT COUNT(*) FROM memory_entries", [], |r| {
                    r.get::<_, i64>(0)
                })?)
        });
        drop(store);

        let healed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let quarantined = std::fs::read_dir(tmp.path().join(".mdkb"))
                    .unwrap()
                    .flatten()
                    .any(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"));
                if quarantined && handle.ctx.lock().await.is_some() {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(
            healed.is_ok(),
            "the torn store was never quarantined and reopened"
        );
    }

    /// Catches (#209-bc4b): a PreToolUse/PostToolUse hook still locking the slot
    /// (or the tool path giving up on a busy slot) so that it waits out the
    /// mutation even when no trigger matches.
    #[tokio::test(flavor = "multi_thread")]
    async fn critic_post_tool_use_during_a_reindex_does_not_wait_for_it() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_trigger_memory(
            &handle,
            "edit-rule",
            "Only for Edit.",
            r#"[{"tool":"Edit"}]"#,
        )
        .await;
        let (release, held) = critic_hold_slot(&handle, |_| {}, |_| {}).await;
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            hook_post_tool_use_impl(
                &handle,
                &json!({"tool_name": "Bash", "tool_input": {"command": "ls"}, "session_id": "tool-bypass"}),
            ),
        )
        .await;
        release.send(()).unwrap();
        held.await.unwrap();
        let out = out.expect("the post-tool hook waited for the mutation");
        assert!(!additional_context(&out).contains("edit-rule"), "{out}");
    }

    /// Catches (#209-bc4b): two hooks of one session that both read a trigger as
    /// undelivered from the bypass snapshot and both inject it, because the
    /// once-per-session record was taken from the snapshot instead of the slot.
    #[tokio::test(flavor = "multi_thread")]
    async fn critic_concurrent_tool_hooks_during_a_reindex_deliver_a_trigger_once() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_trigger_memory(&handle, "bash-rule", "Use rg.", r#"[{"tool":"Bash"}]"#).await;
        let (release, held) = critic_hold_slot(&handle, |_| {}, |_| {}).await;
        let event =
            json!({"tool_name": "Bash", "tool_input": {"command": "ls"}, "session_id": "twice"});
        let during = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::join!(
                hook_post_tool_use_impl(&handle, &event),
                hook_post_tool_use_impl(&handle, &event)
            )
        })
        .await;
        release.send(()).unwrap();
        held.await.unwrap();
        let (a, b) = during.expect("contended hooks waited for the serving slot");
        assert!(!additional_context(&a).contains("bash-rule"), "{a}");
        assert!(!additional_context(&b).contains("bash-rule"), "{b}");
        assert_eq!(recorded_trigger_injections(&handle).await, 0);
        // Both omitted snapshots remain eligible. Racing authoritative retries
        // must still produce exactly one delivery and one persisted injection.
        let (a, b) = tokio::join!(
            hook_post_tool_use_impl(&handle, &event),
            hook_post_tool_use_impl(&handle, &event)
        );

        let delivered = [&a, &b]
            .iter()
            .filter(|out| additional_context(out).contains("bash-rule"))
            .count();
        assert_eq!(delivered, 1, "a: {a} b: {b}");
        assert_eq!(recorded_trigger_injections(&handle).await, 1);
    }

    /// Catches (#209-bc4b): the query-event row a prompt writes while the slot is
    /// busy being dropped, instead of landing once the mutation lets go.
    #[tokio::test(flavor = "multi_thread")]
    async fn critic_query_event_written_during_a_reindex_lands_after_it() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.telemetry.query_events = true;
        });
        seed_memory_entry(&handle, "qe-mem").await;
        let (release, held) = critic_hold_slot(&handle, |_| {}, |_| {}).await;
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            hook_user_prompt_submit_impl(
                &handle,
                "what do we know about the recall_gate_fixture topic content",
            ),
        )
        .await;
        release.send(()).unwrap();
        held.await.unwrap();
        out.expect("the prompt waited for the mutation");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let rows: i64 = {
                let guard = handle.ctx.lock().await;
                guard
                    .as_ref()
                    .unwrap()
                    .conn
                    .query_row("SELECT COUNT(*) FROM query_events", [], |r| r.get(0))
                    .unwrap()
            };
            if rows >= 1 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the deferred query event never landed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Catches (#266-e5c5): removing admitted initialization loses the first
    /// prompt's count when no database exists, whether its directory exists or not.
    #[tokio::test]
    async fn critic_266_fresh_store_keeps_first_prompt_without_admitted_init() {
        for directory_present in [false, true] {
            let tmp = TempDir::new().unwrap();
            let handle = make_handle_with(&tmp, |config| {
                config.hooks.user_prompt_submit_require_sigil = true;
                config.hooks.user_prompt_submit_deadline_ms = 0;
                config.telemetry.query_events = false;
            });
            let store = tmp.path().join(".mdkb");
            if !directory_present {
                std::fs::remove_dir(&store).unwrap();
            }
            assert!(!store.join("index.sqlite").exists());
            let dctx = make_collecting_dctx();
            dispatch_call(
                "hook.user_prompt_submit",
                json!({"prompt": "ordinary prompt", "session_id": "first-prompt"}),
                Arc::clone(&handle),
                &dctx,
            )
            .await
            .expect("first hook");
            tokio::time::timeout(std::time::Duration::from_secs(10), dctx.join_background())
                .await
                .expect("first prompt settlement must not reacquire admission");
            assert!(
                store.join("index.sqlite").exists(),
                "first prompt lost its store"
            );
            let conn = rusqlite::Connection::open(store.join("index.sqlite")).unwrap();
            let calls: i64 = conn.query_row(
                "SELECT COUNT(*) FROM call_log c JOIN sessions s ON s.id = c.session_id WHERE s.agent = 'hooks' AND c.tool_name = 'user_prompt_submit'",
                [], |row| row.get(0)).unwrap();
            assert_eq!(
                calls, 1,
                "first prompt count lost; directory_present={directory_present}"
            );
        }
    }

    /// Catches (#266-e5c5): detached prompt telemetry waits for a busy slot,
    /// but the one-shot join returns and runtime shutdown cancels its count.
    #[test]
    fn one_shot_prompt_persists_hook_call_held_until_shutdown() {
        let tmp = TempDir::new().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.block_on(async {
            make_handle_with(&tmp, |config| {
                config.hooks.user_prompt_submit_require_sigil = true;
                config.hooks.user_prompt_submit_deadline_ms = 0;
                config.telemetry.query_events = false;
            })
        });
        *handle.ctx.try_lock().unwrap() = Some(Context::init(tmp.path()).unwrap());
        let held = runtime.block_on(Arc::clone(&handle.ctx).lock_owned());
        let dctx = make_collecting_dctx();
        runtime.block_on(async {
            dispatch_call(
                "hook.user_prompt_submit",
                json!({"prompt": "ordinary prompt", "session_id": "counted-prompt"}),
                Arc::clone(&handle),
                &dctx,
            )
            .await
            .expect("hook");
        });

        // The real slot prevents either implementation from writing early.
        // Like the CLI, shut down as soon as collected background work ends.
        // Release the slot only if that join actually waits for the count.
        let mut join = Box::pin(dctx.join_background());
        let waited = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(1), join.as_mut())
                .await
                .is_err()
        });
        let held = if waited {
            drop(held);
            runtime.block_on(join.as_mut());
            None
        } else {
            Some(held)
        };
        drop(join);
        drop(runtime);
        drop(held);

        // Reopen real persisted state after shutdown; no scheduler timing oracle.
        let ctx = Context::open(tmp.path()).unwrap();
        let calls: i64 = ctx.conn.query_row(
            "SELECT COUNT(*) FROM call_log c JOIN sessions s ON s.id = c.session_id WHERE s.agent = 'hooks' AND c.tool_name = 'user_prompt_submit'",
            [], |row| row.get(0)).unwrap();
        assert_eq!(calls, 1, "shutdown lost the held prompt hook call");
    }

    /// Catches (#265-0caa): a one-shot `user_prompt_submit` whose query event is
    /// queued behind a busy slot while `join_background` returns at once, so the
    /// process exits and the row is lost.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_shot_prompt_joins_its_deferred_query_event() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.telemetry.query_events = true;
        });
        seed_memory_entry(&handle, "qe-join").await;
        let (release, held) = critic_hold_slot(&handle, |_| {}, |_| {}).await;
        let dctx = make_collecting_dctx();
        dispatch_call(
            "hook.user_prompt_submit",
            json!({
                "prompt": "what do we know about the recall_gate_fixture topic content",
                "session_id": "s1"
            }),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .expect("hook");

        // The slot is still held, so the row cannot have been written: a join
        // that finishes now did not wait for the drain.
        let join = dctx.join_background();
        tokio::pin!(join);
        tokio::select! {
            () = &mut join => panic!("join_background returned while the query event was still queued"),
            () = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
        release.send(()).unwrap();
        held.await.unwrap();
        join.await;

        let guard = handle.ctx.lock().await;
        let rows: i64 = guard
            .as_ref()
            .unwrap()
            .conn
            .query_row("SELECT COUNT(*) FROM query_events", [], |r| r.get(0))
            .unwrap();
        assert!(rows >= 1, "the joined drain must have written the row");
    }

    /// Catches (critic 265-0caa): the daemon route (no collecting dctx) taking the
    /// drain handle out of the slot's queue, which makes the next
    /// `write_behind_slot` see no waiting task and start a second concurrent drain.
    #[tokio::test(flavor = "multi_thread")]
    async fn daemon_prompt_leaves_the_deferred_drain_handle_in_its_queue() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.telemetry.query_events = true;
        });
        seed_memory_entry(&handle, "qe-daemon").await;
        let (release, held) = critic_hold_slot(&handle, |_| {}, |_| {}).await;
        let dctx = make_dctx();
        assert!(dctx.background.is_none());
        dispatch_call(
            "hook.user_prompt_submit",
            json!({
                "prompt": "what do we know about the recall_gate_fixture topic content",
                "session_id": "s1"
            }),
            Arc::clone(&handle),
            &dctx,
        )
        .await
        .expect("hook");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let key = Arc::as_ptr(&handle.ctx) as usize;
        let kept = deferred_writes()
            .get(&key)
            .is_some_and(|queue| queue.waiting.is_some());
        release.send(()).unwrap();
        held.await.unwrap();
        assert!(kept, "the daemon route must not take the drain handle");
    }

    /// Catches (#209-bc4b): the real fallback (a read-only open that fails on a
    /// stale schema, so the hook waits for the slot) running outside the hook's
    /// deadline: the stall seam never exercises it.
    #[tokio::test(flavor = "multi_thread")]
    async fn critic_prompt_whose_bypass_cannot_open_still_meets_its_deadline() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.user_prompt_submit_deadline_ms = 300;
        });
        seed_memory_entry(&handle, "stale-mem").await;
        let (release, held) = critic_hold_slot(
            &handle,
            |ctx| {
                ctx.conn
                    .execute_batch("UPDATE schema_version SET version = 1;")
                    .unwrap();
            },
            |ctx| {
                ctx.conn
                    .execute_batch(&format!(
                        "UPDATE schema_version SET version = {};",
                        crate::store::schema::SCHEMA_VERSION
                    ))
                    .unwrap();
            },
        )
        .await;
        let t0 = std::time::Instant::now();
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            prompt_hook(&handle, &make_dctx(), "stale-schema"),
        )
        .await;
        let waited = t0.elapsed();
        release.send(()).unwrap();
        held.await.unwrap();
        out.expect("the prompt outlived its deadline waiting for the slot");
        assert!(waited < std::time::Duration::from_secs(2), "{waited:?}");
    }

    /// Catches (#209-bc4b): queued telemetry coalesced or dropped when several
    /// prompts queue behind one holder: each prompt's query event must land.
    #[tokio::test(flavor = "multi_thread")]
    async fn critic_every_query_event_queued_behind_one_reindex_lands() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.telemetry.query_events = true;
        });
        seed_memory_entry(&handle, "multi-mem").await;
        let (release, held) = critic_hold_slot(&handle, |_| {}, |_| {}).await;
        for n in 0..3 {
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                hook_user_prompt_submit_impl(
                    &handle,
                    &format!("what do we know about the recall_gate_fixture topic number{n}"),
                ),
            )
            .await
            .expect("a prompt waited for the mutation");
        }
        release.send(()).unwrap();
        held.await.unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let rows: i64 = {
                let guard = handle.ctx.lock().await;
                guard
                    .as_ref()
                    .unwrap()
                    .conn
                    .query_row("SELECT COUNT(*) FROM query_events", [], |r| r.get(0))
                    .unwrap()
            };
            if rows == 3 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{rows} of 3 queued query events landed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    // ---- critic 226-d09e: recall drops documents whose file is gone ----

    /// Catches: `.take(limit)` placed before the file check, so missing
    /// top-ranked documents eat the slots and fewer than `limit` are injected
    /// although later hits exist. Limit 2, five matching documents, the first
    /// two deleted: the next two are injected, and no more.
    #[tokio::test]
    async fn critic_226_missing_documents_do_not_consume_the_docs_limit() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 2;
        });
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        for i in 0..5 {
            seed_document(
                &handle,
                &format!("docs/d{i}.md"),
                "Quarantine autoheal",
                content,
            )
            .await;
        }
        for i in [0, 1] {
            std::fs::remove_file(tmp.path().join(format!("docs/docs/d{i}.md"))).unwrap();
        }
        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        let body = additional_context(&out);
        assert_eq!(body.matches("docs/d").count(), 2, "{body}");
        assert!(
            !body.contains("docs/d0.md") && !body.contains("docs/d1.md"),
            "{body}"
        );
    }

    /// Catches: only the first hit being checked / limit 1 with a deleted top
    /// hit returning nothing. End to end: limit 1, top-ranked file deleted, the
    /// next hit is injected instead.
    #[tokio::test]
    async fn critic_226_limit_one_falls_through_to_the_next_present_document() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.hooks.recall_docs_limit = 1;
        });
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        for name in ["a", "b", "c"] {
            seed_document(
                &handle,
                &format!("docs/{name}.md"),
                &format!("Quarantine autoheal {name}"),
                content,
            )
            .await;
        }
        for name in ["a", "b"] {
            std::fs::remove_file(tmp.path().join(format!("docs/docs/{name}.md"))).unwrap();
        }
        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        let body = additional_context(&out);
        assert!(body.contains("docs/c.md"), "{body}");
        assert!(
            !body.contains("docs/a.md") && !body.contains("docs/b.md"),
            "{body}"
        );
    }

    /// Catches: the whole collection directory removed (not one file): every
    /// document under it must go, and the hook must not error out.
    #[tokio::test]
    async fn critic_226_collection_directory_removed_drops_all_its_documents() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        seed_document(&handle, "docs/one.md", "Quarantine autoheal one", content).await;
        seed_document(&handle, "docs/two.md", "Quarantine autoheal two", content).await;
        std::fs::remove_dir_all(tmp.path().join("docs")).unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        let body = additional_context(&out);
        assert!(
            !body.contains("docs/one.md") && !body.contains("docs/two.md"),
            "{body}"
        );
    }

    /// Catches: the collection directory resolved once for ALL collections (or
    /// from the first collection seen), so a document in a second collection is
    /// judged against the wrong directory and dropped though its file exists.
    #[tokio::test]
    async fn critic_226_each_collection_is_resolved_against_its_own_directory() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        seed_document(&handle, "docs/main.md", "Quarantine autoheal main", content).await;
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            let now = chrono::Utc::now().timestamp();
            crate::store::collections::add_collection(
                conn,
                &crate::domain::Collection {
                    name: "other".into(),
                    path: "./elsewhere".into(),
                    pattern: "**/*.md".into(),
                    source: "manual".into(),
                    created_at: now,
                    updated_at: now,
                },
            )
            .unwrap();
            let doc = crate::domain::Document {
                id: 0,
                collection: "other".into(),
                relative_path: "guide.md".into(),
                hash: crate::store::documents::compute_hash(content),
                title: Some("Quarantine autoheal guide".into()),
                metadata: None,
                file_modified_at: now,
                indexed_at: now,
                status: Some("current".into()),
            };
            crate::store::documents::index_document(conn, &doc, content).unwrap();
        }
        std::fs::create_dir_all(tmp.path().join("elsewhere")).unwrap();
        std::fs::write(tmp.path().join("elsewhere/guide.md"), "x").unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        let body = additional_context(&out);
        assert!(
            body.contains("guide.md"),
            "present file in 2nd collection: {body}"
        );
        assert!(body.contains("docs/main.md"), "{body}");
    }

    /// Catches: a collection with an ABSOLUTE path (sessions-style, outside the
    /// root) being resolved by string concatenation instead of `Path::join`, which
    /// would drop every document of it.
    #[tokio::test]
    async fn critic_226_absolute_collection_path_is_honoured() {
        let tmp = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        seed_document(&handle, "docs/seed.md", "Quarantine autoheal seed", content).await;
        {
            let guard = handle.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            conn.execute(
                "UPDATE collections SET path = ?1 WHERE name = 'default'",
                [outside.path().to_string_lossy().to_string()],
            )
            .unwrap();
        }
        std::fs::create_dir_all(outside.path().join("docs")).unwrap();
        std::fs::write(outside.path().join("docs/seed.md"), "x").unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        let body = additional_context(&out);
        assert!(body.contains("docs/seed.md"), "{body}");
    }

    /// Catches: `try_exists` on a dangling symlink being read as present (a
    /// `symlink_metadata` check would keep it); the index entry points at a file
    /// that cannot be read.
    #[cfg(unix)]
    #[tokio::test]
    async fn critic_226_dangling_symlink_counts_as_missing() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        seed_document(&handle, "docs/link.md", "Quarantine autoheal link", content).await;
        seed_document(&handle, "docs/real.md", "Quarantine autoheal real", content).await;
        let link = tmp.path().join("docs/docs/link.md");
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("docs/docs/nowhere.md"), &link).unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        let body = additional_context(&out);
        assert!(!body.contains("docs/link.md"), "{body}");
        assert!(body.contains("docs/real.md"), "{body}");
    }

    /// Catches: a path that exists but is now a DIRECTORY (file replaced by a
    /// folder) being treated as present because the check is `exists`, not
    /// `is_file`. `update` indexes files only, so it would prune this row.
    #[tokio::test]
    async fn critic_226_path_replaced_by_a_directory_is_not_injected() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        seed_document(
            &handle,
            "docs/now_dir.md",
            "Quarantine autoheal dir",
            content,
        )
        .await;
        seed_document(&handle, "docs/file.md", "Quarantine autoheal file", content).await;
        let p = tmp.path().join("docs/docs/now_dir.md");
        std::fs::remove_file(&p).unwrap();
        std::fs::create_dir(&p).unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        let body = additional_context(&out);
        assert!(!body.contains("docs/now_dir.md"), "{body}");
        assert!(body.contains("docs/file.md"), "{body}");
    }

    /// Catches: `.take(cap)` before the file filter in `doc_graph_neighbors`, so
    /// missing neighbors fill the cap and the present one is never listed.
    #[tokio::test]
    async fn critic_226_missing_neighbors_do_not_consume_the_cap() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.hooks.user_prompt_submit_require_sigil = false;
            config.graph.doc_neighbor_cap = 1;
        });
        for name in ["seed", "gone1", "gone2", "kept"] {
            seed_document(&handle, &format!("notes/{name}.md"), name, "alpha beta").await;
        }
        {
            let ctx_guard = handle.ctx.lock().await;
            let conn = &ctx_guard.as_ref().unwrap().conn;
            let seed_id: i64 = conn
                .query_row(
                    "SELECT id FROM documents WHERE relative_path='notes/seed.md'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            for target in ["notes/gone1.md", "notes/gone2.md", "notes/kept.md"] {
                crate::store::graph::add_edge(
                    conn,
                    seed_id,
                    target,
                    "related",
                    crate::store::graph::KIND_FRONTMATTER,
                    None,
                )
                .unwrap();
            }
        }
        for name in ["gone1", "gone2"] {
            std::fs::remove_file(tmp.path().join(format!("docs/notes/{name}.md"))).unwrap();
        }
        let out = hook_user_prompt_submit_impl(&handle, "what does notes/seed.md say").await;
        let body = additional_context(&out);
        assert!(body.contains("notes/kept.md (related)"), "{body}");
        assert!(!body.contains("gone"), "{body}");
    }

    /// Catches: the file check dropping a session chunk. Its collection has no
    /// files, its keys (`{sid}-chunk-NNN`) are virtual, so a stat would always
    /// say "missing" and recall would never list a session as a graph neighbor.
    /// (The docs leg never returns sessions: the search leaves them out.)
    #[tokio::test]
    async fn critic_226_sessions_documents_have_no_file_to_check() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        seed_document(&handle, "notes/seed.md", "seed", "alpha beta").await;
        {
            let ctx_guard = handle.ctx.lock().await;
            let conn = &ctx_guard.as_ref().unwrap().conn;
            let now = chrono::Utc::now().timestamp();
            crate::store::collections::add_collection(
                conn,
                &crate::domain::Collection {
                    name: "claude_sessions".to_string(),
                    path: "./no-such-dir".to_string(),
                    pattern: "**/*".to_string(),
                    source: crate::domain::COLLECTION_SOURCE_SESSIONS.to_string(),
                    created_at: now,
                    updated_at: now,
                },
            )
            .unwrap();
            let doc = crate::domain::Document {
                id: 0,
                collection: "claude_sessions".to_string(),
                relative_path: "sid-chunk-001".to_string(),
                hash: crate::store::documents::compute_hash(content),
                title: Some("Quarantine autoheal session chunk".to_string()),
                metadata: None,
                file_modified_at: now,
                indexed_at: now,
                status: Some("current".to_string()),
            };
            crate::store::documents::index_document(conn, &doc, content).unwrap();
            let seed_id: i64 = conn
                .query_row(
                    "SELECT id FROM documents WHERE relative_path='notes/seed.md'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            crate::store::graph::add_edge(
                conn,
                seed_id,
                "sid-chunk-001",
                "related",
                crate::store::graph::KIND_FRONTMATTER,
                None,
            )
            .unwrap();
        }
        let out = hook_user_prompt_submit_impl(&handle, "what does notes/seed.md say").await;
        let body = additional_context(&out);
        assert!(body.contains("sid-chunk-001 (related)"), "neighbor: {body}");
    }

    /// Catches: a stat error other than absence (EACCES on the parent dir)
    /// dropping the document. `update` keeps the row in that case, so recall
    /// must too (documented in `take_present`).
    #[cfg(unix)]
    #[tokio::test]
    async fn critic_226_unreadable_directory_keeps_the_document() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        seed_document(
            &handle,
            "sub/locked.md",
            "Quarantine autoheal locked",
            content,
        )
        .await;
        let dir = tmp.path().join("docs/sub");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Root bypasses permission bits: the stat then succeeds and the doc is kept anyway.
        let body = additional_context(&out);
        assert!(body.contains("sub/locked.md"), "{body}");
    }

    // ---- critic 226-d09e round 2: the neighbor leg and the stat errors ----

    /// Seeds `notes/seed.md` plus one frontmatter edge from it to each of
    /// `targets` (path, collection), registering the collections and documents.
    async fn seed_neighbor_graph(handle: &RepoHandle, targets: &[(&str, &str)]) {
        seed_document(handle, "notes/seed.md", "seed", "alpha beta").await;
        let guard = handle.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        let now = chrono::Utc::now().timestamp();
        let seed_id: i64 = conn
            .query_row(
                "SELECT id FROM documents WHERE relative_path='notes/seed.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        for (path, collection) in targets {
            if *collection != "default" {
                let _ = crate::store::collections::add_collection(
                    conn,
                    &crate::domain::Collection {
                        name: collection.to_string(),
                        path: format!("./{collection}"),
                        pattern: "**/*.md".into(),
                        source: "manual".into(),
                        created_at: now,
                        updated_at: now,
                    },
                );
            }
            let doc = crate::domain::Document {
                id: 0,
                collection: collection.to_string(),
                relative_path: path.to_string(),
                hash: crate::store::documents::compute_hash("alpha beta"),
                title: Some(path.to_string()),
                metadata: None,
                file_modified_at: now,
                indexed_at: now,
                status: Some("current".into()),
            };
            crate::store::documents::index_document(conn, &doc, "alpha beta").unwrap();
            let dir = if *collection == "default" {
                "docs"
            } else {
                collection
            };
            let file = handle.root.join(dir).join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "x").unwrap();
            crate::store::graph::add_edge(
                conn,
                seed_id,
                path,
                "related",
                crate::store::graph::KIND_FRONTMATTER,
                None,
            )
            .unwrap();
        }
    }

    /// Catches: the neighbor leg resolving every neighbor against the default
    /// collection directory, so a neighbor in another collection is judged by
    /// the wrong path: its present file is dropped.
    #[tokio::test]
    async fn critic_226r2_neighbor_is_checked_in_its_own_collection_directory() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_neighbor_graph(
            &handle,
            &[("guide.md", "elsewhere"), ("gone.md", "elsewhere")],
        )
        .await;
        std::fs::remove_file(tmp.path().join("elsewhere/gone.md")).unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "what does notes/seed.md say").await;
        let body = additional_context(&out);
        assert!(body.contains("guide.md (related)"), "{body}");
        assert!(!body.contains("gone.md"), "{body}");
    }

    /// Catches: `is_file` applied to documents but not to neighbors (a plain
    /// `exists`): a neighbor whose path is now a directory is listed.
    #[tokio::test]
    async fn critic_226r2_neighbor_replaced_by_a_directory_is_not_listed() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_neighbor_graph(
            &handle,
            &[
                ("notes/now_dir.md", "default"),
                ("notes/file.md", "default"),
            ],
        )
        .await;
        let p = tmp.path().join("docs/notes/now_dir.md");
        std::fs::remove_file(&p).unwrap();
        std::fs::create_dir(&p).unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "what does notes/seed.md say").await;
        let body = additional_context(&out);
        assert!(body.contains("notes/file.md (related)"), "{body}");
        assert!(!body.contains("now_dir.md"), "{body}");
    }

    /// Catches: ENOTDIR (a parent of the file is now a regular file) counting as
    /// "some other stat error" and keeping the document. The file is gone as
    /// surely as with ENOENT, and `update` would prune the row.
    #[cfg(unix)]
    #[tokio::test]
    async fn critic_226r2_parent_replaced_by_a_file_counts_as_gone() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let content = "The autoheal routine quarantines a corrupt index before rebuilding it.";
        seed_document(&handle, "sub/lost.md", "Quarantine autoheal lost", content).await;
        seed_document(&handle, "docs/kept.md", "Quarantine autoheal kept", content).await;
        let sub = tmp.path().join("docs/sub");
        std::fs::remove_dir_all(&sub).unwrap();
        std::fs::write(&sub, "now a file").unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "how does quarantine autoheal work").await;
        let body = additional_context(&out);
        assert!(body.contains("docs/kept.md"), "{body}");
        assert!(!body.contains("sub/lost.md"), "{body}");
    }

    /// Catches: a stat error other than absence dropping a graph neighbor (the
    /// docs leg has its own test): same rule on both legs.
    #[cfg(unix)]
    #[tokio::test]
    async fn critic_226r2_unreadable_directory_keeps_the_neighbor() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        seed_neighbor_graph(&handle, &[("locked/n.md", "default")]).await;
        let dir = tmp.path().join("docs/locked");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "what does notes/seed.md say").await;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let body = additional_context(&out);
        assert!(body.contains("locked/n.md (related)"), "{body}");
    }

    /// Catches: the candidate list handed to the file check holding a seen path
    /// or the same neighbor twice (reached by two relations), so a hub document
    /// costs more than one stat per neighbor. 6 targets, one `seen`, one reached
    /// by two relations: 5 distinct candidates.
    #[test]
    fn critic_226r2_neighbor_candidates_are_deduped_and_exclude_seen() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::schema::init_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO collections (name, path, pattern, created_at, updated_at)
             VALUES ('docs', '.', '**/*.md', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO content (hash, body, created_at) VALUES ('h', 'body', 1)",
            [],
        )
        .unwrap();
        for id in ["seed", "n0", "n1", "n2", "n3", "n4", "n5"] {
            conn.execute(
                "INSERT INTO documents (collection, relative_path, hash, file_modified_at, indexed_at)
                 VALUES ('docs', ?1, 'h', 1, 1)",
                [format!("{id}.md")],
            )
            .unwrap();
        }
        let seed_id: i64 = conn
            .query_row(
                "SELECT id FROM documents WHERE relative_path='seed.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        for (target, relation) in [
            ("n0.md", "related"),
            ("n1.md", "related"),
            ("n1.md", "supersedes"),
            ("n2.md", "related"),
            ("n3.md", "related"),
            ("n4.md", "related"),
            ("n5.md", "related"),
        ] {
            crate::store::graph::add_edge(
                &conn,
                seed_id,
                target,
                relation,
                crate::store::graph::KIND_FRONTMATTER,
                None,
            )
            .unwrap();
        }
        let seen: std::collections::HashSet<String> = ["n0.md".to_string()].into();
        let got = doc_graph_neighbors(&conn, &["seed.md".into()], &seen, None).unwrap();
        let mut paths: Vec<&str> = got.iter().map(|(p, _, _)| p.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["n1.md", "n2.md", "n3.md", "n4.md", "n5.md"]);
    }

    // ---- critic 226-d09e round 3: the cap moved into `take_present` ----

    fn related_paths(body: &str) -> Vec<String> {
        body.lines()
            .filter_map(|l| l.strip_prefix("- "))
            .filter_map(|l| l.strip_suffix(" (related)"))
            .map(str::to_string)
            .collect()
    }

    /// Catches: the neighbor leg losing its `doc_neighbor_cap` when the cap left
    /// `doc_graph_neighbors` (`take_present` called with `usize::MAX`, or the cap
    /// applied to the wrong list): three present neighbors, cap 2, all three listed.
    #[tokio::test]
    async fn critic_226r3_neighbor_cap_limits_present_neighbors() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.graph.doc_neighbor_cap = 2;
        });
        seed_neighbor_graph(
            &handle,
            &[
                ("notes/a.md", "default"),
                ("notes/b.md", "default"),
                ("notes/c.md", "default"),
            ],
        )
        .await;
        let out = hook_user_prompt_submit_impl(&handle, "what does notes/seed.md say").await;
        let listed = related_paths(additional_context(&out));
        assert_eq!(listed.len(), 2, "{listed:?}");
    }

    /// Catches: the file check reordering the ranked neighbors (or filtering
    /// before ranking): with the top-ranked neighbor deleted, the rest keep
    /// the all-present ranking order.
    #[tokio::test]
    async fn critic_226r3_deleted_top_neighbor_keeps_the_rest_in_rank_order() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle_with(&tmp, |config| {
            config.graph.doc_neighbor_cap = 3;
        });
        seed_neighbor_graph(
            &handle,
            &[
                ("notes/a.md", "default"),
                ("notes/b.md", "default"),
                ("notes/c.md", "default"),
            ],
        )
        .await;
        let out = hook_user_prompt_submit_impl(&handle, "what does notes/seed.md say").await;
        let ranking = related_paths(additional_context(&out));
        assert_eq!(ranking.len(), 3, "{ranking:?}");

        std::fs::remove_file(tmp.path().join("docs").join(&ranking[0])).unwrap();
        let out = hook_user_prompt_submit_impl(&handle, "what does notes/seed.md say").await;
        assert_eq!(related_paths(additional_context(&out)), ranking[1..]);
    }

    /// Catches: `take_present` dropping index-only candidates (`None`), counting
    /// missing ones against the cap, or reordering: [missing, present, None,
    /// present] with cap 2 keeps exactly the 2nd and 3rd, in order; cap 0 keeps none.
    #[test]
    fn critic_226r3_take_present_keeps_none_skips_missing_and_caps_in_order() {
        let tmp = TempDir::new().unwrap();
        let present = tmp.path().join("p.md");
        std::fs::write(&present, "x").unwrap();
        let candidates = || {
            vec![
                (1, Some(tmp.path().join("gone.md"))),
                (2, Some(present.clone())),
                (3, None),
                (4, Some(present.clone())),
            ]
        };
        assert_eq!(take_present(candidates(), 2), [2, 3]);
        assert_eq!(take_present(candidates(), 10), [2, 3, 4]);
        assert_eq!(take_present(candidates(), 0), [] as [i32; 0]);
    }

    /// Catches: `with_files` resolving a sessions collection or an unknown
    /// collection to a path (every such candidate would then be stat-ed and
    /// dropped), or using one collection's directory for another.
    #[test]
    fn critic_226r3_with_files_resolves_per_collection_and_skips_virtual_ones() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::schema::init_schema(&conn).unwrap();
        for (name, path, source) in [
            ("a", "./da", "manual"),
            ("b", "./db", "manual"),
            ("s", "./ds", crate::domain::COLLECTION_SOURCE_SESSIONS),
        ] {
            crate::store::collections::add_collection(
                &conn,
                &crate::domain::Collection {
                    name: name.into(),
                    path: path.into(),
                    pattern: "**/*".into(),
                    source: source.into(),
                    created_at: 1,
                    updated_at: 1,
                },
            )
            .unwrap();
        }
        let root = std::path::Path::new("/r");
        let items = vec![
            ("a", "x.md"),
            ("b", "y.md"),
            ("s", "sid-chunk-001"),
            ("nope", "z.md"),
            ("a", "w.md"),
        ];
        let got: Vec<_> = with_files(&conn, root, items, |(c, p)| (*c, *p))
            .into_iter()
            .map(|(_, file)| file)
            .collect();
        assert_eq!(
            got,
            [
                Some(root.join("./da").join("x.md")),
                Some(root.join("./db").join("y.md")),
                None,
                None,
                Some(root.join("./da").join("w.md")),
            ]
        );
    }

    /// Waits until the drain for `handle` has retired its queue.
    fn wait_retired(handle: &RepoHandle) {
        let key = Arc::as_ptr(&handle.ctx) as usize;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while deferred_writes().contains_key(&key) {
            assert!(
                std::time::Instant::now() < deadline,
                "the drain never retired"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// True when no process holds the project writer lock.
    fn writer_lock_free(db_path: &std::path::Path) -> bool {
        let lock = crate::store::mutation_lock::writer_lock_path(db_path);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)
            .unwrap();
        fs4::fs_std::FileExt::try_lock_exclusive(&file).is_ok()
    }

    /// Catches (critic r6): the cancellation receipt locks the queue map in its
    /// destructor while `write_behind_slot` spawns under that same non-reentrant
    /// lock. A runtime that has already shut down drops the future inside
    /// `spawn`, so a blocking thread of a shutting-down daemon deadlocks itself.
    #[test]
    fn enqueue_on_a_shut_down_runtime_does_not_deadlock() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let closed = runtime.handle().clone();
        drop(runtime);
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _enter = closed.enter();
            write_behind_slot(SlotOpener::of(&handle), "r6 closed runtime", |_| Ok(()));
            done.send(()).unwrap();
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("enqueue on a shut-down runtime deadlocked on the queue map lock");
    }

    /// Catches (critic r6): an enqueue without a runtime panicking after the row
    /// entered the map or while holding its lock, poisoning the map or leaving a
    /// queue that pins the slot.
    #[test]
    fn enqueue_without_a_runtime_leaves_no_queue() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let key = Arc::as_ptr(&handle.ctx) as usize;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            write_behind_slot(SlotOpener::of(&handle), "r6 no runtime", |_| Ok(()));
        }));
        assert!(outcome.is_err());
        assert!(!DEFERRED_WRITES.is_poisoned());
        assert!(!deferred_writes().contains_key(&key));
    }

    /// Catches (critic r6): a batch holding writer admission past a panicking or
    /// corrupt row, so another process's writer waits forever; corruption not
    /// closing the slot; rows after a corrupt row running against a closed slot.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batch_with_panic_and_corruption_releases_admission_and_closes_slot() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let db_path = handle
            .ctx
            .try_lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .db_path
            .clone();
        let ran = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let held = Arc::clone(&handle.ctx).try_lock_owned().unwrap();
        let log = Arc::clone(&ran);
        write_behind_slot(SlotOpener::of(&handle), "r6 panics", move |_| {
            log.lock().unwrap().push("panics");
            panic!("r6 telemetry panic");
        });
        let log = Arc::clone(&ran);
        write_behind_slot(SlotOpener::of(&handle), "r6 survives", move |_| {
            log.lock().unwrap().push("survives");
            Ok(())
        });
        let log = Arc::clone(&ran);
        write_behind_slot(SlotOpener::of(&handle), "r6 corrupt", move |ctx| {
            log.lock().unwrap().push("corrupt");
            Err(crate::error::ErrorKind::IndexCorrupt {
                path: ctx.db_path.clone(),
            }
            .into())
        });
        let log = Arc::clone(&ran);
        write_behind_slot(SlotOpener::of(&handle), "r6 after corrupt", move |_| {
            log.lock().unwrap().push("after corrupt");
            Ok(())
        });
        drop(held);
        let probe = Arc::clone(&handle);
        tokio::task::spawn_blocking(move || wait_retired(&probe))
            .await
            .unwrap();
        assert_eq!(*ran.lock().unwrap(), ["panics", "survives", "corrupt"]);
        let probe = Arc::clone(&handle);
        let free = tokio::task::spawn_blocking(move || {
            assert!(
                probe.ctx.try_lock().unwrap().is_none(),
                "corruption left the slot open"
            );
            writer_lock_free(&db_path)
        })
        .await
        .unwrap();
        assert!(free, "the batch leaked writer admission");
    }

    /// Catches (critic r6): a batch dropped, instead of waiting, when another
    /// writer holds the project lock (a non-blocking or timed-out admission).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn batch_waits_for_a_foreign_writer_instead_of_dropping_rows() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let db_path = handle
            .ctx
            .try_lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .db_path
            .clone();
        let foreign = crate::store::mutation_lock::acquire_writer(&db_path, "r6 foreign").unwrap();
        let (wrote, written) = tokio::sync::oneshot::channel();
        write_behind_slot(SlotOpener::of(&handle), "r6 waits", move |_| {
            wrote.send(()).unwrap();
            Ok(())
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(
            handle.ctx.try_lock().is_ok(),
            "the drain must release the slot while it waits"
        );
        drop(foreign);
        tokio::time::timeout(std::time::Duration::from_secs(10), written)
            .await
            .expect("the row was dropped instead of waiting for the foreign writer")
            .unwrap();
    }

    /// Catches (critic r7): an off-by-one in the admission cap (63/64 rows split
    /// into two batches, 65 rows still one batch), or a batch boundary that
    /// reorders, drops or duplicates rows. Rows are queued while the slot is
    /// held, so the drain sees the whole backlog at once.
    // Unix only: Windows locks the writer sidecar mandatorily, so the rows cannot read it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn critic_r7_batches_split_exactly_at_the_cap_and_keep_row_order() {
        let cases: [(usize, &[usize]); 7] = [
            (1, &[0]),
            (63, &[0]),
            (64, &[0]),
            (65, &[0, 64]),
            (128, &[0, 64]),
            (129, &[0, 64, 128]),
            (192, &[0, 64, 128]),
        ];
        for (rows, expected_starts) in cases {
            let tmp = TempDir::new().unwrap();
            let handle = make_handle(&tmp);
            ensure_handle_context(&handle).await.unwrap();
            let held = Arc::clone(&handle.ctx).try_lock_owned().unwrap();
            let lock =
                crate::store::mutation_lock::writer_lock_path(&held.as_ref().unwrap().db_path);
            let marker = b"r7 current batch";
            let starts = Arc::new(StdMutex::new(Vec::new()));
            let order = Arc::new(StdMutex::new(Vec::new()));
            for row in 0..rows {
                let (lock, starts, order) = (lock.clone(), Arc::clone(&starts), Arc::clone(&order));
                write_behind_slot(SlotOpener::of(&handle), "r7 boundary", move |_| {
                    if std::fs::read(&lock)? != marker {
                        starts.lock().unwrap().push(row);
                    }
                    std::fs::write(lock, marker)?;
                    order.lock().unwrap().push(row);
                    Ok(())
                });
            }
            drop(held);
            // Join completion rather than imposing a filesystem throughput
            // budget on the exact cap/order contract (#275-bb30).
            settle_deferred_writes(Arc::as_ptr(&handle.ctx) as usize).await;
            assert_eq!(
                *order.lock().unwrap(),
                (0..rows).collect::<Vec<_>>(),
                "{rows} rows ran out of order or were lost"
            );
            assert_eq!(*starts.lock().unwrap(), expected_starts, "{rows} rows");
        }
    }

    /// Catches (critic r7): a row enqueued by a running row (mid-batch, and
    /// from the last row of a full batch) being lost or run before earlier
    /// rows, because the drain already took its batch and the reservation still
    /// reads as live.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn critic_r7_a_row_enqueued_by_a_running_row_runs_after_the_batch() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let held = Arc::clone(&handle.ctx).try_lock_owned().unwrap();
        let order = Arc::new(StdMutex::new(Vec::new()));
        for row in 0..WRITE_BEHIND_BATCH_ROWS {
            let (order, opener) = (Arc::clone(&order), SlotOpener::of(&handle));
            write_behind_slot(SlotOpener::of(&handle), "r7 parent", move |_| {
                order.lock().unwrap().push(row);
                if row == WRITE_BEHIND_BATCH_ROWS - 1 {
                    let order = Arc::clone(&order);
                    write_behind_slot(opener, "r7 child", move |_| {
                        order.lock().unwrap().push(1000);
                        Ok(())
                    });
                }
                Ok(())
            });
        }
        drop(held);
        wait_until("the child row ran", || {
            order.lock().unwrap().len() == WRITE_BEHIND_BATCH_ROWS + 1
        })
        .await;
        let mut expected: Vec<usize> = (0..WRITE_BEHIND_BATCH_ROWS).collect();
        expected.push(1000);
        assert_eq!(*order.lock().unwrap(), expected);
        let key = Arc::as_ptr(&handle.ctx) as usize;
        wait_until("the queue retired", || {
            !deferred_writes().contains_key(&key)
        })
        .await;
    }

    /// Catches (critic r7): a reservation left behind by a spawn that dropped
    /// its future (runtime already shut down), so every later enqueue on a live
    /// runtime sees a "running" drain, returns, and the queue is stranded.
    #[test]
    fn critic_r7_a_dropped_spawn_does_not_strand_later_enqueues() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        let dead = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let closed = dead.handle().clone();
        drop(dead);
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let _enter = closed.enter();
            write_behind_slot(SlotOpener::of(&handle), "r7 orphan", counting_write(&ran));
        }
        let live = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        live.block_on(async {
            ensure_handle_context(&handle).await.unwrap();
            write_behind_slot(SlotOpener::of(&handle), "r7 live", counting_write(&ran));
            wait_until("the orphaned and the live write ran", || {
                ran.load(Ordering::SeqCst) == 2
            })
            .await;
            let key = Arc::as_ptr(&handle.ctx) as usize;
            wait_until("the queue retired", || {
                !deferred_writes().contains_key(&key)
            })
            .await;
        });
    }

    /// Catches (critic r7): two enqueues racing a drain that retires between
    /// reserve and publish, leaving a reservation that never publishes or a
    /// successor handle overwritten, so a later round's row never runs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn critic_r7_racing_enqueues_against_retiring_drains_never_strand_a_row() {
        let tmp = TempDir::new().unwrap();
        let handle = make_handle(&tmp);
        ensure_handle_context(&handle).await.unwrap();
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let threads = 4;
        for round in 1..=150usize {
            let barrier = Arc::new(std::sync::Barrier::new(threads));
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    let (barrier, opener, ran) = (
                        Arc::clone(&barrier),
                        SlotOpener::of(&handle),
                        Arc::clone(&ran),
                    );
                    let runtime = tokio::runtime::Handle::current();
                    std::thread::spawn(move || {
                        let _enter = runtime.enter();
                        barrier.wait();
                        write_behind_slot(opener, "r7 race", counting_write(&ran));
                    })
                })
                .collect();
            for worker in workers {
                worker.join().unwrap();
            }
            wait_until(&format!("round {round} rows ran"), || {
                ran.load(Ordering::SeqCst) == round * threads
            })
            .await;
        }
        let key = Arc::as_ptr(&handle.ctx) as usize;
        wait_until("the queue retired", || {
            !deferred_writes().contains_key(&key)
        })
        .await;
    }
}

#[cfg(test)]
mod file_stem_admission_critic_tests {
    use super::*;

    fn hit(path: &str, cosine: Option<f64>) -> (crate::domain::SearchResult, Option<f64>) {
        (
            crate::domain::SearchResult {
                id: 1,
                collection: "default".into(),
                path: path.into(),
                title: Some("Verifiche dovute a Boss".into()),
                score: 1.0,
                snippets: vec![],
                status: None,
                superseded_by: None,
                source: None,
                read_only: false,
                repo_root: None,
            },
            cosine,
        )
    }

    /// Catches: the corroboration comparison flipping from `>=` to `>` or
    /// drifting by one f32 step. The cosines of the store are f32 widened to
    /// f64, so the floor itself admits and the next f32 below it does not.
    #[test]
    fn the_stem_arm_floor_is_inclusive_at_the_f32_boundary() {
        let floor = DOC_STEM_MIN_COSINE;
        let below = f32::from_bits(floor.to_bits() - 1);
        let prompt = "i followups aperti";
        let admit = |c: f32| {
            admit_doc_hits(vec![hit("followups.md", Some(f64::from(c)))], prompt, 0.55).len()
        };
        assert_eq!(admit(floor), 1);
        assert_eq!(admit(below), 0);
    }

    /// Catches: a NaN cosine (zero-norm vector) passing the corroboration.
    #[test]
    fn a_nan_cosine_does_not_corroborate_a_stem() {
        let hits = vec![hit("followups.md", Some(f64::NAN))];
        assert!(admit_doc_hits(hits, "i followups aperti", 0.55).is_empty());
    }

    /// Catches: the stem arm keying on any hit in the pool instead of the hit
    /// that is named: a prompt naming `followups.md` admits only that file.
    #[test]
    fn the_stem_arm_admits_only_the_named_document() {
        let hits = vec![
            hit("decisions.md", Some(0.5)),
            hit("followups.md", Some(0.5)),
            hit("orchestration-lessons.md", Some(0.5)),
        ];
        let admitted = admit_doc_hits(hits, "i followups aperti", 0.55);
        assert_eq!(admitted.len(), 1);
        assert_eq!(admitted[0].path, "followups.md");
    }
}

//! MCP server implementation.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use rmcp::ServiceExt;
use rmcp::handler::server::ServerHandler;
use rmcp::handler::server::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, EmptyObject, ErrorCode, Implementation, ServerCapabilities,
    ServerInfo,
};
use rmcp::service::NotificationContext;
use rmcp::service::RoleServer;
use rmcp::{ErrorData as McpError, tool, tool_handler, tool_router};
use tokio::sync::Mutex;

use crate::daemon::registry::{RepoHandle, RepoRegistry};

use crate::code::indexing::IndexFacade;
use crate::config::McpConfig;
use crate::core::Context;
use crate::core::indexing::{handle_update, watcher_scan};
#[cfg(test)]
use crate::domain::SearchResult;
use crate::metrics::{UsageMetrics, count_tokens};
use crate::store::{collections, memory, stats};
use crate::watcher::{FileWatcher, WatcherConfig};

use super::tools::{
    CodeGraphParams, GetParams, GraphParams, MemoryConfirmParams, MemoryDeleteParams,
    MemoryListParams, MemoryWriteBatchParams, MemoryWriteParams, RootSelector, SearchParams,
    SearchScope, UsageParams,
};

/// Create an MCP error from a message.
fn mcp_error(message: impl Into<Cow<'static, str>>) -> McpError {
    McpError {
        code: ErrorCode::INTERNAL_ERROR,
        message: message.into(),
        data: None,
    }
}

/// MCP server for mdkb.
#[derive(Clone)]
pub struct McpServer {
    /// Path to the mdkb root directory.
    root: PathBuf,
    /// Shared database context.
    ctx: Arc<Mutex<Option<Context>>>,
    /// Code intelligence index (SQLite-backed).
    code_index: Arc<Mutex<Option<IndexFacade>>>,
    /// Tool router.
    tool_router: ToolRouter<Self>,
    /// Usage metrics tracker (in-memory).
    metrics: Arc<UsageMetrics>,
    /// MCP configuration. Retained for the constructor surface; tool impls
    /// now read settings from `full_config.mcp` via the per-repo handle.
    #[allow(dead_code)]
    config: McpConfig,
    /// Current session ID for persistent stats.
    session_id: Arc<AtomicI64>,
    /// Warmup instructions (loaded at startup, used in get_info).
    warmup_instructions: Option<String>,
    /// Full project config (cached at startup to avoid hot-path I/O).
    full_config: crate::Config,
    /// Glob patterns to exclude from code indexing (e.g. `**/node_modules/**`).
    code_ignore_patterns: Vec<String>,
    /// True while the startup task holds ctx for doc/session reindex.
    doc_reindex_active: Arc<AtomicBool>,
    /// True while startup code reindex is in progress (prevents concurrent facade creation).
    code_reindex_active: Arc<AtomicBool>,
    /// Multi-repo registry for global mode. None in standalone mode.
    registry: Option<Arc<RepoRegistry>>,
    /// Cached standalone handle (wraps self's Arcs). None in global mode.
    standalone_handle: Option<Arc<RepoHandle>>,
    /// Persistent tool call counter — drives drift-gated `PRAGMA optimize`.
    persistent_call_count: Arc<AtomicU64>,
    /// The workspace the client declared through `roots/list`, per connection.
    ///
    /// Recorded whether or not a store may be anchored there: this is the scope
    /// a `root`-less call means, not a directory to create anything in. Before
    /// it existed, an unanchorable workspace was dropped with a `tracing::warn`
    /// nobody reads, and every tool then answered about whatever repos happened
    /// to be open.
    client_roots: Arc<Mutex<Vec<PathBuf>>>,
    /// The directory `mdkb mcp` was launched in, when this process serves
    /// stdio itself. A daemon connection learns it from the `initialize`
    /// `_meta` key [`LAUNCH_DIR_META`] that the proxy adds instead.
    ///
    /// It is the scope of a client that declares no roots. Grok 1.0.92 sends
    /// no `roots` capability and answers `roots/list` with an empty list
    /// (captured 2026-11-29). With an empty scope, a `root`-less call meant every
    /// store that other sessions had opened in the daemon. Nine unrelated repositories
    /// were refused, and ego, where the client was launched, was not one of them.
    launch_dir: Arc<std::sync::Mutex<Option<PathBuf>>>,
}

/// The `initialize` `_meta` key that carries the launch directory of
/// `mdkb mcp` from the stdio proxy to the daemon.
pub const LAUNCH_DIR_META: &str = "dev.mdkb/launchDir";

impl std::fmt::Debug for McpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServer")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

#[tool_router]
impl McpServer {
    #[cfg(feature = "http-server")]
    pub(crate) fn hook_runtime(
        &self,
    ) -> (Arc<RepoRegistry>, Arc<super::dispatch::DispatchContext>) {
        let registry = if let Some(registry) = &self.registry {
            Arc::clone(registry)
        } else {
            let handle = Arc::clone(
                self.standalone_handle
                    .as_ref()
                    .expect("standalone server has a repo handle"),
            );
            let config = crate::daemon::config::DaemonConfig {
                whitelist_dirs: vec![handle.root.display().to_string()],
                ..crate::daemon::config::DaemonConfig::default()
            };
            Arc::new(RepoRegistry::with_handle(config, handle))
        };
        let dispatch = Arc::new(super::dispatch::DispatchContext::new(
            Arc::clone(&self.metrics),
            Arc::clone(&self.session_id),
            Arc::clone(&self.persistent_call_count),
            self.full_config.db.optimize_interval_calls,
        ));
        (registry, dispatch)
    }

    /// Create a new MCP server with default config.
    pub fn new(root: PathBuf) -> Self {
        Self::with_config(root, McpConfig::default())
    }

    /// Create a new MCP server with custom config.
    pub fn with_config(root: PathBuf, config: McpConfig) -> Self {
        let ctx = Arc::new(Mutex::new(None));
        let code_index = Arc::new(Mutex::new(None));
        let doc_reindex_active = Arc::new(AtomicBool::new(false));
        let code_reindex_active = Arc::new(AtomicBool::new(false));
        let full_config = crate::Config::default();
        let standalone_handle = Arc::new(RepoHandle::from_shared(
            root.clone(),
            ctx.clone(),
            code_index.clone(),
            full_config.clone(),
            Vec::new(),
            doc_reindex_active.clone(),
            code_reindex_active.clone(),
        ));
        Self {
            root,
            ctx,
            code_index,
            tool_router: Self::tool_router(),
            metrics: Arc::new(UsageMetrics::new()),
            config,
            session_id: Arc::new(AtomicI64::new(0)),
            warmup_instructions: None,
            full_config,
            code_ignore_patterns: Vec::new(),
            code_reindex_active,
            doc_reindex_active,
            registry: None,
            standalone_handle: Some(standalone_handle),
            persistent_call_count: Arc::new(AtomicU64::new(0)),
            client_roots: Arc::new(Mutex::new(Vec::new())),
            launch_dir: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Create a new MCP server with warmup instructions and full config pre-loaded.
    pub fn with_warmup(
        root: PathBuf,
        full_config: crate::Config,
        warmup: Option<String>,
        code_ignore_patterns: Vec<String>,
    ) -> Self {
        let config = full_config.mcp.clone();
        let ctx = Arc::new(Mutex::new(None));
        let code_index = Arc::new(Mutex::new(None));
        let doc_reindex_active = Arc::new(AtomicBool::new(false));
        let code_reindex_active = Arc::new(AtomicBool::new(false));
        let standalone_handle = Arc::new(RepoHandle::from_shared(
            root.clone(),
            ctx.clone(),
            code_index.clone(),
            full_config.clone(),
            code_ignore_patterns.clone(),
            doc_reindex_active.clone(),
            code_reindex_active.clone(),
        ));
        Self {
            root,
            ctx,
            code_index,
            tool_router: Self::tool_router(),
            metrics: Arc::new(UsageMetrics::new()),
            config,
            session_id: Arc::new(AtomicI64::new(0)),
            warmup_instructions: warmup,
            full_config,
            code_ignore_patterns,
            code_reindex_active,
            doc_reindex_active,
            registry: None,
            standalone_handle: Some(standalone_handle),
            persistent_call_count: Arc::new(AtomicU64::new(0)),
            client_roots: Arc::new(Mutex::new(Vec::new())),
            launch_dir: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Create a global-mode server with a RepoRegistry.
    /// Roots are populated via MCP `roots/list` after handshake.
    pub fn global(registry: Arc<RepoRegistry>) -> Self {
        Self {
            root: PathBuf::new(), // placeholder, not used in global mode
            ctx: Arc::new(Mutex::new(None)),
            code_index: Arc::new(Mutex::new(None)),
            tool_router: Self::tool_router(),
            metrics: Arc::new(UsageMetrics::new()),
            config: McpConfig::default(),
            session_id: Arc::new(AtomicI64::new(0)),
            warmup_instructions: None,
            full_config: crate::Config::default(),
            code_ignore_patterns: Vec::new(),
            code_reindex_active: Arc::new(AtomicBool::new(false)),
            doc_reindex_active: Arc::new(AtomicBool::new(false)),
            registry: Some(registry),
            standalone_handle: None, // global mode uses registry instead
            persistent_call_count: Arc::new(AtomicU64::new(0)),
            client_roots: Arc::new(Mutex::new(Vec::new())),
            launch_dir: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Use `dir` as the scope when the client declares no roots.
    pub fn with_launch_dir(self, dir: PathBuf) -> Self {
        *self.launch_dir.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
        self
    }

    /// Whether this server is in global (multi-repo) mode.
    pub fn is_global(&self) -> bool {
        self.registry.is_some()
    }

    /// Cross-repo search: fan out over the roots the selector names, merged with RRF.
    async fn cross_repo_search(&self, params: &SearchParams) -> Result<CallToolResult, McpError> {
        let registry = self
            .registry
            .as_ref()
            .ok_or_else(|| mcp_error("Cross-repo search requires global mode (--global)."))?;

        let (output, result_count) = super::dispatch::cross_repo_search_impl(
            registry,
            params,
            &self.client_roots.lock().await.clone(),
        )
        .await?;

        let tokens = count_tokens(&output);
        self.metrics.record_search(tokens, result_count);
        self.record_persistent_call("search", tokens, result_count, false)
            .await;

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// Resolve the repo handle for a tool call.
    ///
    /// - Standalone mode: returns cached handle (shares Arcs with self).
    /// - Global mode: [`resolve_single_root`](super::dispatch::resolve_single_root)
    ///   turns the `root` selector into exactly one repo, or into the reason
    ///   there is none. The policy lives there so every single-target tool
    ///   agrees on what `root` means.
    async fn resolve_handle(&self, root: Option<&str>) -> Result<Arc<RepoHandle>, McpError> {
        if let Some(registry) = &self.registry {
            let scope = self.client_roots.lock().await.clone();
            let root = super::dispatch::resolve_single_root(registry, root, &scope)?;
            Self::mount(registry, &root).await
        } else {
            // Standalone mode: use cached handle that shares self's Arcs
            let handle = self
                .standalone_handle
                .as_ref()
                .expect("standalone_handle must be set in non-global mode");
            self.ensure_context().await?;
            Ok(Arc::clone(handle))
        }
    }

    /// Mount a root that is already chosen, with its context ready.
    ///
    /// Split out so a caller that has already resolved the selector — `search`,
    /// which must resolve it to decide whether to fan out — does not resolve it
    /// a second time to get the handle.
    async fn mount(registry: &RepoRegistry, root: &Path) -> Result<Arc<RepoHandle>, McpError> {
        let handle = registry
            .get_or_open(root)
            .map_err(|e| mcp_error(format!("{e}")))?;
        Self::ensure_handle_context(&handle).await?;
        Ok(handle)
    }

    /// Declare the client's workspace scope, the way `roots/list` does.
    ///
    /// Production reaches this through [`sync_roots_from_peer`], which needs a
    /// live MCP peer. Nothing else could set it, so every test in the suite
    /// passed an empty scope and the scope-dependent behaviour — which repos a
    /// `root`-less call means — had no test at any level. Test-only: the
    /// assignment is the same one the peer path makes.
    ///
    /// [`sync_roots_from_peer`]: Self::sync_roots_from_peer
    #[cfg(test)]
    async fn declare_client_roots(&self, roots: Vec<PathBuf>) {
        *self.client_roots.lock().await = roots;
    }

    /// Initialize database context on a RepoHandle (global mode).
    /// Auto-creates `.mdkb/` if it doesn't exist.
    async fn ensure_handle_context(handle: &RepoHandle) -> Result<(), McpError> {
        super::dispatch::ensure_handle_context(handle).await
    }

    /// Query MCP roots from the client peer and register them in the registry.
    /// Takes `peer` by value so this can run inside a detached task without
    /// blocking the server's notification loop on a slow client reply.
    ///
    /// Roots are deprecated by MCP SEP-2577 and rmcp marks the API as such,
    /// but every client mdkb serves still sends them and the daemon's
    /// multi-repo mode has no other source for the project path.
    #[allow(deprecated)]
    async fn sync_roots_from_peer(
        peer: &rmcp::Peer<RoleServer>,
        registry: &RepoRegistry,
        client_roots: &Mutex<Vec<PathBuf>>,
        launch_dir: Option<&Path>,
    ) {
        match peer.list_roots().await {
            Ok(result) => {
                // Collected, then assigned as a set. This runs on `initialize`
                // AND on `roots/list_changed`, and the whole point of that
                // notification is that the client's root SET changed — which
                // includes removals. Pushing only meant a workspace the client
                // had closed stayed in scope for the life of the connection,
                // so a `root`-less call kept fanning out over its stores and a
                // `root`-less `get` kept refusing with a count that named
                // repositories the client no longer had open.
                let mut collected: Vec<PathBuf> = Vec::new();
                for root in &result.roots {
                    if let Some(path) = uri_to_path(&root.uri) {
                        // Record the workspace before deciding anything about
                        // anchoring. A directory that may hold no store is still
                        // the scope the caller is working in, and dropping it is
                        // what made a `root`-less call answer about unrelated
                        // repos (story 141-2032).
                        let scope = declared_scope(&path);
                        if !collected.contains(&scope) {
                            collected.push(scope);
                        }
                        register_anchor(registry, &path, "MCP client");
                    } else {
                        tracing::warn!("Ignoring non-file root URI: {}", root.uri);
                    }
                }
                // An empty list declares no workspace; it is not a request to
                // search every store the daemon has open. The launch directory
                // is the only workspace this client has named, so it stays the scope.
                if collected.is_empty() {
                    collected.extend(launch_dir.map(launch_scope));
                }
                // Assigned, not merged: this IS the client's scope now.
                *client_roots.lock().await = collected;
            }
            Err(e) => {
                // The scope is left exactly as it was. A client that cannot
                // answer `roots/list` has not told us its roots changed; it has
                // told us nothing, and clearing on nothing is how a working
                // connection loses its scope.
                tracing::debug!("Client does not support roots/list: {e}");
            }
        }
    }

    /// The launch directory of this connection's `mdkb mcp`.
    fn launch_dir(&self) -> Option<PathBuf> {
        self.launch_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Get the usage metrics.
    pub fn metrics(&self) -> &UsageMetrics {
        &self.metrics
    }

    /// Initialize context, set `doc_reindex_active`, and take ctx out of the
    /// lock — all in one lock acquisition. This eliminates a race where tool
    /// calls could see ctx=Some with doc_reindex_active=false between
    /// ensure_context() and the flag set, causing flaky test failures on CI.
    async fn init_and_take_for_reindex(&self) -> Result<Option<Context>, McpError> {
        if self.doc_reindex_active.load(Ordering::Acquire) {
            return Err(mcp_error("Server initializing, retry shortly"));
        }
        let admission = if self.ctx.lock().await.is_none() {
            Some(
                super::dispatch::admit_root_writer(&self.root)
                    .await
                    .map_err(|e| mcp_error(e.to_string()))?,
            )
        } else {
            None
        };
        let mut ctx_guard = self.ctx.lock().await;
        if self.doc_reindex_active.load(Ordering::Acquire) {
            return Err(mcp_error("Server initializing, retry shortly"));
        }
        if ctx_guard.is_none() {
            let _admission = admission
                .as_ref()
                .ok_or_else(|| mcp_error("Context changed during open; retry"))?;
            let ctx = match Context::open_writer_admitted(&self.root) {
                Ok(ctx) => ctx,
                Err(e) if e.is_not_found() => {
                    tracing::info!("Auto-initializing mdkb at {}", self.root.display());
                    Context::init_writer_admitted(&self.root)
                        .map_err(|e| mcp_error(format!("Failed to auto-initialize mdkb: {}", e)))?
                }
                Err(e) => return Err(mcp_error(format!("Failed to open database: {}", e))),
            };
            let _admission = admission
                .as_ref()
                .ok_or_else(|| mcp_error("Context changed during open; retry"))?;
            stats::init_stats_schema(&ctx.conn)
                .map_err(|e| mcp_error(format!("Failed to init stats schema: {}", e)))?;
            self.apply_conventions(&ctx)
                .map_err(|e| mcp_error(format!("Failed to apply conventions: {}", e)))?;
            if self.session_id.load(Ordering::Relaxed) == 0 {
                let session_id = stats::create_session(&ctx.conn)
                    .map_err(|e| mcp_error(format!("Failed to create session: {}", e)))?;
                self.session_id.store(session_id, Ordering::Relaxed);
                tracing::info!("Started stats session {}", session_id);
            }
            *ctx_guard = Some(ctx);
        }
        self.doc_reindex_active.store(true, Ordering::Relaxed);
        Ok(ctx_guard.take())
    }

    /// Initialize the database connection and stats session.
    ///
    /// Auto-initializes `.mdkb/` if it doesn't exist, so the MCP server
    /// works out of the box without requiring a manual `mdkb init`.
    async fn ensure_context(&self) -> Result<(), McpError> {
        if self.doc_reindex_active.load(Ordering::Acquire) {
            return Err(mcp_error("Server initializing, retry shortly"));
        }
        let admission = if self.ctx.lock().await.is_none() {
            Some(
                super::dispatch::admit_root_writer(&self.root)
                    .await
                    .map_err(|e| mcp_error(e.to_string()))?,
            )
        } else {
            None
        };
        let mut ctx_guard = self.ctx.lock().await;
        if self.doc_reindex_active.load(Ordering::Acquire) {
            return Err(mcp_error("Server initializing, retry shortly"));
        }
        if ctx_guard.is_none() {
            // Startup task has taken ctx out for reindex — don't create a new one
            if self.doc_reindex_active.load(Ordering::Relaxed) {
                return Err(mcp_error("Server initializing, retry shortly"));
            }
            let _admission = admission
                .as_ref()
                .ok_or_else(|| mcp_error("Context changed during open; retry"))?;
            let ctx = match Context::open_writer_admitted(&self.root) {
                Ok(ctx) => ctx,
                Err(e) if e.is_not_found() => {
                    tracing::info!("Auto-initializing mdkb at {}", self.root.display());
                    Context::init_writer_admitted(&self.root)
                        .map_err(|e| mcp_error(format!("Failed to auto-initialize mdkb: {}", e)))?
                }
                Err(e) => return Err(mcp_error(format!("Failed to open database: {}", e))),
            };

            let _admission = admission
                .as_ref()
                .ok_or_else(|| mcp_error("Context changed during open; retry"))?;

            // Initialize stats schema
            stats::init_stats_schema(&ctx.conn)
                .map_err(|e| mcp_error(format!("Failed to init stats schema: {}", e)))?;

            // Apply convention-based collection detection
            self.apply_conventions(&ctx)
                .map_err(|e| mcp_error(format!("Failed to apply conventions: {}", e)))?;

            // Create a new session if we don't have one
            if self.session_id.load(Ordering::Relaxed) == 0 {
                let session_id = stats::create_session(&ctx.conn)
                    .map_err(|e| mcp_error(format!("Failed to create session: {}", e)))?;
                self.session_id.store(session_id, Ordering::Relaxed);
                tracing::info!("Started stats session {}", session_id);
            }

            *ctx_guard = Some(ctx);
        }
        Ok(())
    }

    /// Detect and register convention-based collections if enabled.
    fn apply_conventions(
        &self,
        ctx: &Context,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        if !self.full_config.conventions.enabled {
            return Ok(());
        }

        let existing = crate::store::collections::list_collections(&ctx.conn)?;
        let proposals = crate::domain::conventions::detect_conventions(&self.root, &existing);

        for proposal in &proposals {
            let coll = crate::domain::conventions::proposal_to_collection(proposal);
            crate::store::collections::add_collection(&ctx.conn, &coll)?;
            tracing::info!("Auto-detected collection: {} ({})", coll.name, coll.path);
        }

        Ok(())
    }

    /// Opens or creates the SQLite code index at `.mdkb/code.sqlite`.
    /// Acquire the code index lock, lazily initializing the facade if needed.
    ///
    /// Single lock acquisition eliminates the TOCTOU gap of the old
    /// ensure + re-lock pattern.
    async fn acquire_code_index(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<IndexFacade>>, McpError> {
        // If startup reindex took the facade, return the (empty) guard — callers
        // already handle the None case.
        if self.code_reindex_active.load(Ordering::Relaxed) {
            return Ok(self.code_index.lock().await);
        }
        let mut idx_guard = self.code_index.lock().await;
        if idx_guard.is_none() {
            let index_path = self.root.join(".mdkb/code.sqlite");
            let mut facade = IndexFacade::open_or_create(&index_path)
                .map_err(|e| mcp_error(format!("Failed to open code index: {}", e)))?;
            let pipeline_config = crate::code::indexing::pipeline::PipelineConfig {
                ignore_patterns: self.code_ignore_patterns.clone(),
                respect_gitignore: self.full_config.code.indexing.respect_gitignore,
                ..Default::default()
            };
            facade = facade.with_config(pipeline_config);
            *idx_guard = Some(facade);
        }
        Ok(idx_guard)
    }

    /// Record a tool call to persistent stats.
    /// The current session id as a provenance string, or `None` before a session
    /// is established (session_id == 0).
    fn session_provenance(&self) -> Option<String> {
        let id = self.session_id.load(Ordering::Relaxed);
        (id > 0).then(|| id.to_string())
    }

    async fn record_persistent_call(
        &self,
        tool_name: &str,
        tokens: usize,
        results: usize,
        truncated: bool,
    ) {
        if let Some(handle) = &self.standalone_handle {
            super::dispatch::DispatchContext::new(
                Arc::clone(&self.metrics),
                Arc::clone(&self.session_id),
                Arc::clone(&self.persistent_call_count),
                self.full_config.db.optimize_interval_calls,
            )
            .record_persistent_call(handle, tool_name, tokens, results, truncated)
            .await;
        }
    }

    /// Search documents using hybrid search (BM25 + semantic with RRF fusion).
    #[tool(
        description = "Search source lines, indexed literals, symbols, semantic-code, docs, memory, knowledge, or the duplicates audit; legacy code remains accepted.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn search(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<CallToolResult, McpError> {
        if params
            .scope
            .as_deref()
            .is_some_and(|scope| SearchScope::try_from(scope).is_err())
        {
            return Err(super::mcp_invalid("Invalid search scope"));
        }
        crate::core::search_contract::validate(crate::core::search_contract::Request {
            scope: params.scope.as_deref(),
            query: &params.query,
            patterns: params.patterns.as_deref(),
            path: params.path.as_deref(),
            file: params.file.as_deref(),
            regex: params.regex,
            ignore_case: params.ignore_case,
            contract: params.contract.as_deref(),
        })
        .map_err(|error| super::mcp_invalid(error.to_string()))?;
        // `search` is the one tool that fans out, so it resolves the selector
        // itself. `*` always goes to the fan-out — even over one repo, so the
        // answer still states its coverage, and even in standalone mode, where
        // the fan-out refuses. A standalone server holds one store and no map:
        // answering `*` from it would report one repo as if it were every repo.
        if RootSelector::parse(params.root.as_deref())
            .map_err(super::mcp_invalid)?
            .is_wildcard()
        {
            return self.cross_repo_search(&params).await;
        }
        // A list naming more than one repo fans out too — but only for a
        // scope that HAS a cross-repo answer. A rootless call from a workspace
        // holding nested stores resolves to several repos, so deciding on the
        // count alone sent `scope="code"` to a fan-out that refuses it, and
        // told a caller who had named no root to name one. Those scopes take
        // the single-target path instead, where the declared workspace anchors
        // the call. An explicit `*` or a named list with such a scope is still
        // refused: that contradiction is the caller's, and it is stated.
        let fans_out = params
            .scope
            .as_deref()
            .map(SearchScope::try_from)
            .transpose()
            .map_err(|()| mcp_error("Invalid search scope"))?
            .is_none_or(SearchScope::fans_out);
        let handle = if let (true, Some(registry)) = (fans_out, &self.registry) {
            let scope = self.client_roots.lock().await.clone();
            let resolved =
                super::dispatch::resolve_root_selector(registry, params.root.as_deref(), &scope)?;
            if resolved.roots.len() > 1 {
                return self.cross_repo_search(&params).await;
            }
            // The same resolution that decided against the fan-out picks the
            // repo. Asking again would read the registry at a second instant,
            // so a repo registered in between would change the answer under a
            // caller who asked once.
            let root = super::dispatch::single_root(resolved, &scope)?;
            Self::mount(registry, &root).await?
        } else {
            self.resolve_handle(params.root.as_deref()).await?
        };
        let (output, result_count) = super::dispatch::search_impl(&handle, &params).await?;

        let tokens = count_tokens(&output);
        self.metrics.record_search(tokens, result_count);
        self.record_persistent_call("search", tokens, result_count, false)
            .await;
        tracing::debug!("mdkb_search: {} tokens, {} results", tokens, result_count);

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// Retrieve a document by ID or path, with optional line range.
    /// Also accepts memory slugs, glob patterns, and comma-separated lists.
    #[tool(
        description = "Retrieve a document by ID, path, or memory slug, with optional line range. In multi-repo mode, pass the exact repository root; root=\"*\" is supported only by search.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn get(
        &self,
        Parameters(mut params): Parameters<GetParams>,
    ) -> Result<CallToolResult, McpError> {
        // An absolute path already names its repository: it selects the store
        // when no `root` is given, and the path is read relative to that store.
        let absolute = super::dispatch::absolute_document_path(&params.id);
        let selector = params
            .root
            .as_deref()
            .or(absolute.as_deref().and_then(Path::to_str));
        let handle = self.resolve_handle(selector).await?;
        if let Some(path) = &absolute {
            if let Ok(relative) = path.strip_prefix(&handle.root) {
                params.id = crate::domain::rel_key(relative);
            }
        }
        let (output, count, truncated) = super::dispatch::get_impl(&handle, &params).await?;
        let tokens = count_tokens(&output);
        self.metrics.record_get(tokens);
        self.record_persistent_call("get", tokens, count, truncated)
            .await;
        tracing::debug!(
            "mdkb_get: {} tokens, {} results, truncated={}",
            tokens,
            count,
            truncated
        );
        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// Get index status including documents, collections, and code index.
    #[tool(
        description = "Get index status: collections, documents, code index stats.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn status(
        &self,
        Parameters(_): Parameters<EmptyObject>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.resolve_handle(None).await?;
        let output = super::dispatch::status_impl(&handle).await?;

        let tokens = count_tokens(&output);
        self.metrics.record_status(tokens);
        self.record_persistent_call("status", tokens, 1, false)
            .await;
        tracing::debug!("mdkb_status: {} tokens", tokens);

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// Reindex everything: documents (from collections) and source code (from project root).
    #[tool(
        description = "Differential reindex of all collections.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn update(
        &self,
        Parameters(_): Parameters<EmptyObject>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.resolve_handle(None).await?;
        let outcome =
            super::dispatch::update_impl(&handle, &crate::core::indexing::UpdateRequest::default())
                .await?;
        let output = super::dispatch::render_update_outcome(&outcome);
        let tokens = count_tokens(&output);
        self.metrics.record_update(tokens);
        self.record_persistent_call("update", tokens, 1, false)
            .await;
        tracing::debug!("mdkb_update: {} tokens", tokens);

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// Write or update a memory entry.
    #[tool(
        description = "Write memory: topic, problem, decision, reminder, prior, or handoff.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub async fn memory_write(
        &self,
        Parameters(params): Parameters<MemoryWriteParams>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.resolve_handle(params.root.as_deref()).await?;
        let entry = super::tools::MemoryWriteBatchEntry {
            id: params.id,
            title: params.title,
            content: params.content,
            source_file: params.source_file,
            entry_type: params.entry_type,
            tags: params.tags,
            triggers: params.triggers,
            source_type: params.source_type,
            ttl: params.ttl,
            due_in: params.due_in,
            relates: params.relates,
            agent: params.agent,
            on_conflict: params.on_conflict,
        };
        let session = self.session_provenance();
        let output =
            super::dispatch::memory_write_impl(&handle, &entry, session.as_deref(), params.dry_run)
                .await?;

        let tokens = count_tokens(&output);
        self.record_persistent_call("memory_write", tokens, 1, false)
            .await;
        tracing::debug!("mdkb_memory_write: {}", output);

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// Write multiple memory entries in one call.
    #[tool(
        description = "Write up to 20 memory entries.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn memory_write_batch(
        &self,
        Parameters(params): Parameters<MemoryWriteBatchParams>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.resolve_handle(params.root.as_deref()).await?;
        let session = self.session_provenance();
        let (output, count) = super::dispatch::memory_write_batch_impl(
            &handle,
            &params.entries,
            session.as_deref(),
            params.dry_run,
        )
        .await?;

        let tokens = count_tokens(&output);
        self.record_persistent_call("memory_write_batch", tokens, count, false)
            .await;
        tracing::debug!("mdkb_memory_write_batch: {} entries", count);

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// Delete a memory entry by ID.
    #[tool(
        description = "Delete a memory entry by ID.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn memory_delete(
        &self,
        Parameters(params): Parameters<MemoryDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.resolve_handle(params.root.as_deref()).await?;
        let output =
            super::dispatch::memory_delete_impl(&handle, &params.id, params.dry_run).await?;

        let tokens = count_tokens(&output);
        self.record_persistent_call("memory_delete", tokens, 1, false)
            .await;
        tracing::debug!("mdkb_memory_delete: {}", output);

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// Record a Bayesian confirmation signal for a memory entry.
    #[tool(
        description = "Record outcome=\"confirmed\"|\"refuted\" against a memory entry. Atomic: confirmed raises confirmations and advances last_confirmed_at; refuted raises corrections, stamps last_refuted_at and suppresses the entry from automatic injection until it is reconfirmed.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    pub async fn memory_confirm(
        &self,
        Parameters(params): Parameters<MemoryConfirmParams>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.resolve_handle(params.root.as_deref()).await?;
        let output = super::dispatch::memory_confirm_impl_for_session(
            &handle,
            &params.id,
            &params.outcome,
            params.session.as_deref(),
        )
        .await?;

        let tokens = count_tokens(&output);
        self.record_persistent_call("memory_confirm", tokens, 1, false)
            .await;
        tracing::debug!("mdkb_memory_confirm: {}", output);

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// List memory entries with configurable sort order.
    #[tool(
        description = "List memory entries sorted by recency, popularity, or creation date.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn memory_list(
        &self,
        Parameters(params): Parameters<MemoryListParams>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.resolve_handle(params.root.as_deref()).await?;
        let (output, count) =
            super::dispatch::memory_list_impl(&handle, params.limit, &params.sort).await?;

        let tokens = count_tokens(&output);
        self.metrics.record_search(tokens, count);
        self.record_persistent_call("memory_list", tokens, count, false)
            .await;

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    // -----------------------------------------------------------------------
    // Code intelligence tools
    // -----------------------------------------------------------------------

    /// Query the code call graph: outgoing calls, incoming callers, or impact radius.
    #[tool(
        description = "Query code call graph. Resolves fuzzy/partial names. Directions: calls (default), callers, impact. For calls, tier <= 2 is resolved; tier >= 3 is a candidate list to confirm with grep.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn code_graph(
        &self,
        Parameters(params): Parameters<CodeGraphParams>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.resolve_handle(params.root.as_deref()).await?;
        // MCP agents get the prose only; the resolved symbols ride the hook
        // socket, where a programmatic client can use them.
        let output = super::dispatch::code_graph_impl(&handle, &params)
            .await?
            .text;
        let tokens = count_tokens(&output);
        self.record_persistent_call("code_graph", tokens, 1, false)
            .await;

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// Query the knowledge graph: links, backlinks, neighbors, or shortest path.
    #[tool(
        description = "Query the knowledge graph (frontmatter + wikilink edges). Directions: links (default, outgoing), backlinks (incoming), neighbors (adjacent), path (shortest path to `to`).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn graph(
        &self,
        Parameters(params): Parameters<GraphParams>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.resolve_handle(params.root.as_deref()).await?;
        let output = super::dispatch::graph_impl(&handle, &params).await?;
        let tokens = count_tokens(&output);
        self.record_persistent_call("graph", tokens, 1, false).await;

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// Audit token economy: session/lifetime token counts, per-tool usage, top-5 most-called.
    #[tool(
        description = "Audit token economy: session tokens, per-tool counts, top-5 most-called, lifetime totals.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn usage(
        &self,
        Parameters(params): Parameters<UsageParams>,
    ) -> Result<CallToolResult, McpError> {
        let handle = self.resolve_handle(params.root.as_deref()).await?;
        let session_id = self.session_id.load(Ordering::Relaxed);
        let output = super::dispatch::usage_impl(&handle, &params, session_id).await?;
        let tokens = count_tokens(&output);
        self.record_persistent_call("usage", tokens, 1, false).await;

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }

    /// List the repos mdkb knows, with counts, freshness and health.
    #[tool(
        description = "List known repos: name, kind, doc/memory/symbol counts, index freshness, health.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn repos(
        &self,
        Parameters(_): Parameters<EmptyObject>,
    ) -> Result<CallToolResult, McpError> {
        let output = super::dispatch::repos_impl(self.registry.as_deref()).await?;
        let tokens = count_tokens(&output);
        self.record_persistent_call("repos", tokens, 1, false).await;

        Ok(CallToolResult::success(vec![ContentBlock::text(output)]))
    }
}

/// The scope entry a declared workspace path becomes.
///
/// Normalised through `resolve_main_worktree` because every root the map
/// stores goes through it too. A client working in a linked worktree declares
/// `.worktrees/mdkb-x` while the map holds the main worktree, so an
/// un-normalised scope matched no known root at all and the call fell back to
/// whatever happened to be open — silently, which is the failure this scope
/// exists to prevent.
fn declared_scope(path: &Path) -> PathBuf {
    let resolved = crate::git::resolve_main_worktree(path);
    crate::domain::canonicalize_plain(&resolved).unwrap_or(resolved)
}

/// The scope a launch directory becomes: the store or git repository that
/// contains it, so a client started in `~/repo/crates/foo` means `~/repo`.
/// A directory that anchors nothing (a container of repositories, `$HOME`)
/// stays itself, as a multi-repo scope.
fn launch_scope(dir: &Path) -> PathBuf {
    let anchor = crate::git::resolve_registrable_root(dir, None);
    declared_scope(anchor.as_deref().unwrap_or(dir))
}

/// Anchor a declared workspace the same way hooks do (nearest existing store →
/// git root → launch dir), so MCP and hooks converge on one store per project
/// even when the client launched in a sub-directory.
fn register_anchor(registry: &RepoRegistry, path: &Path, source: &str) {
    let Some(anchor) = crate::git::resolve_registrable_root(path, None) else {
        tracing::info!(
            "No store may be anchored at {}: it is no git repo or store, holds git \
             repositories, or is $HOME. Kept as the fan-out scope; stores nested \
             below it answer.",
            path.display()
        );
        return;
    };
    match registry.get_or_open(&anchor) {
        Ok(_) => tracing::info!("Registered root from {source}: {}", anchor.display()),
        Err(e) => tracing::warn!("Failed to register root {}: {e}", anchor.display()),
    }
}

/// Convert a `file://` URI to a local filesystem path.
///
/// A Windows file URI spells an absolute path as `file:///C:/project`, so what
/// survives `strip_prefix("file://")` is `/C:/project` — which has a root but no
/// drive, and is therefore *not* absolute to `Path`. Without dropping that
/// leading slash the function rejected every well-formed Windows URI, and an
/// MCP client running there could not name a root at all.
fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let path_str = uri.strip_prefix("file://")?;
    let path_str = match path_str.strip_prefix('/') {
        // `/C:/…` only ever means a drive-qualified path, and only on Windows.
        Some(rest) if cfg!(windows) && has_drive_prefix(rest) => rest,
        _ => path_str,
    };
    let path = PathBuf::from(path_str);
    if path.is_absolute() { Some(path) } else { None }
}

/// Whether `s` starts with a `C:` style drive letter.
fn has_drive_prefix(s: &str) -> bool {
    let mut chars = s.chars();
    matches!((chars.next(), chars.next()), (Some(c), Some(':')) if c.is_ascii_alphabetic())
}

// rmcp 3 defaults to `Self::tool_router()`, a fresh router on every call;
// point it at the one this server built at construction.
#[allow(clippy::unused_async_trait_impl)]
#[tool_handler(router = self.tool_router)]
impl ServerHandler for McpServer {
    /// The router's dispatch, timed into the debug event log when it is on.
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, McpError> {
        let debug = crate::metrics::debug_log::DebugCall::start(
            "mcp",
            &request.name,
            || serde_json::json!(request.arguments),
            self.standalone_handle.as_ref().map(|h| h.root.as_path()),
        )
        .map(|call| {
            call.agent(
                context
                    .peer
                    .peer_info()
                    .map(|info| format!("{} {}", info.client_info.name, info.client_info.version)),
            )
        });
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let response = self.tool_router.call(tcc).await;
        if let Some(call) = debug {
            debug_finish_mcp(call, &response);
        }
        response
    }

    /// Record the launch directory the stdio proxy put in `initialize` `_meta`.
    ///
    /// Read from the request context: rmcp moves `params._meta` out of the
    /// params, and the peer info it stores after this handler has none.
    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: rmcp::service::RequestContext<RoleServer>,
    ) -> Result<rmcp::model::InitializeResult, McpError> {
        if let Some(dir) = context
            .meta
            .0
            .0
            .get(LAUNCH_DIR_META)
            .and_then(|v| v.as_str())
            // Absolute only: a relative path would resolve against the
            // daemon's own working directory, which is nobody's workspace.
            .filter(|dir| Path::new(dir).is_absolute())
        {
            *self.launch_dir.lock().unwrap_or_else(|e| e.into_inner()) = Some(PathBuf::from(dir));
        }
        // The launch directory is the scope until the client says otherwise.
        // Set here, not in `on_initialized`: rmcp awaits this handler before it
        // sends the response, and a client sends no request before that. rmcp
        // runs every notification handler as its own task (service.rs
        // `spawn_service_task`), so a scope set there could arrive after the
        // first `tools/call` (story 105-d3d4).
        if self.registry.is_some() {
            if let Some(dir) = self.launch_dir() {
                let mut scope = self.client_roots.lock().await;
                if scope.is_empty() {
                    scope.push(launch_scope(&dir));
                }
            }
        }
        context.peer.set_peer_info(request.clone());
        self.negotiate_initialize(&request)
    }

    fn get_info(&self) -> ServerInfo {
        // The surface map always ships; warmup content, when present,
        // follows it. An agent holding an MCP tool name otherwise has no
        // way to reach the CLI spelling of the same capability without
        // leaving MCP (story 024-0c7e).
        let instructions = match &self.warmup_instructions {
            Some(warmup) => format!("{}\n{warmup}", surface_instructions()),
            None => surface_instructions(),
        };
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("mdkb", env!("CARGO_PKG_VERSION")))
            .with_instructions(instructions)
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        if let Some(registry) = &self.registry {
            // Detach so the server's notification loop is never blocked by a
            // slow / non-responsive client. Critical for transports where the
            // peer's `roots/list` reply is not guaranteed (tests, hooks).
            let registry = Arc::clone(registry);
            let peer = context.peer.clone();
            let client_roots = Arc::clone(&self.client_roots);
            let launch_dir = self.launch_dir();
            tokio::spawn(async move {
                if let Some(dir) = &launch_dir {
                    register_anchor(&registry, dir, "launch directory");
                }
                Self::sync_roots_from_peer(&peer, &registry, &client_roots, launch_dir.as_deref())
                    .await;
            });
        }
    }

    async fn on_roots_list_changed(&self, context: NotificationContext<RoleServer>) {
        if let Some(registry) = &self.registry {
            let registry = Arc::clone(registry);
            let peer = context.peer.clone();
            let client_roots = Arc::clone(&self.client_roots);
            let launch_dir = self.launch_dir();
            tokio::spawn(async move {
                Self::sync_roots_from_peer(&peer, &registry, &client_roots, launch_dir.as_deref())
                    .await;
            });
        }
    }
}

/// Close an MCP debug event: a tool error result counts as a failure, and the
/// returned text size stands in for the result, which MCP does not count.
fn debug_finish_mcp(
    call: crate::metrics::debug_log::DebugCall,
    response: &Result<rmcp::model::CallToolResponse, McpError>,
) {
    let result = match response {
        Ok(rmcp::model::CallToolResponse::Complete(result)) => result,
        Ok(_) => return call.finish(None, |_| {}),
        Err(error) => return call.finish(Some(error.message.to_string()), |_| {}),
    };
    let text: String = result
        .content
        .iter()
        .filter_map(|block| block.as_text().map(|t| t.text.as_str()))
        .collect();
    let error = (result.is_error == Some(true)).then(|| text.clone());
    call.finish(error, |event| {
        event.out_bytes = Some(text.len() as u64);
    });
}

/// Transport mode for the MCP server.
#[derive(Debug, Clone)]
pub enum TransportMode {
    /// Standard IO (stdin/stdout) - default for CLI tools.
    Stdio,
    /// HTTP server with optional bearer token auth.
    Http { bind: String, token: Option<String> },
    /// HTTPS server with self-signed cert and optional bearer token auth.
    Https { bind: String, token: Option<String> },
}

/// Run the MCP server with file watching.
pub async fn run_server(root: PathBuf, transport: TransportMode) -> crate::error::Result<()> {
    // Load config if available
    let config_path = root.join(".mdkb/config.toml");
    let full_config = crate::Config::load_for_repo(&config_path)?;
    let code_ignore_patterns = full_config.code.indexing.ignore_patterns.clone();

    tracing::info!(
        "MCP config: max_response_tokens={}, max_document_tokens={}",
        full_config.mcp.max_response_tokens,
        full_config.mcp.max_document_tokens
    );

    // Load memory warmup before starting server
    let warmup_limit = full_config.memory.warmup_limit;
    let instructions = load_server_instructions(&root, warmup_limit);

    let server = McpServer::with_warmup(
        root.clone(),
        full_config,
        Some(instructions),
        code_ignore_patterns,
    );

    // Auto-index on startup: initialize context and run initial indexing in background
    {
        let startup_server = server.clone();
        let startup_root = root.clone();
        tokio::spawn(async move {
            // Initialize context and take it for reindex in one lock acquisition.
            // This prevents a race where tool calls see ctx=Some before the
            // doc_reindex_active flag is set.
            let taken_ctx = match startup_server.init_and_take_for_reindex().await {
                Ok(ctx) => ctx,
                Err(e) => {
                    tracing::error!("Startup auto-init failed: {:?}", e);
                    return;
                }
            };

            // Doc reindex phase. init_and_take_for_reindex already set
            // doc_reindex_active; the RAII guard clears it on ANY exit (including
            // a panic in handle_update/session_index), scoped so it clears before
            // the code phase. catch_unwind restores ctx to the mutex even on panic
            // — a lost ctx would wedge every tool call (ARCH-A1).
            {
                let _doc_guard = super::dispatch::ActiveFlagGuard::from_armed(
                    startup_server.doc_reindex_active.clone(),
                );
                if let Some(ctx) = taken_ctx {
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _writer_guard = match crate::store::mutation_lock::acquire_writer(
                            &ctx.db_path,
                            "startup indexing",
                        ) {
                            Ok(guard) => guard,
                            Err(error) => {
                                tracing::error!("Startup writer admission failed: {error}");
                                return false;
                            }
                        };
                        crate::store::heal::invalidate_marker(&ctx.db_path);
                        let mut corruption_observed = false;
                        match handle_update(&ctx, &startup_root) {
                            Ok(result) => {
                                if result.added > 0 || result.updated > 0 || result.removed > 0 {
                                    tracing::info!(
                                        "Startup index: {} added, {} updated, {} removed docs",
                                        result.added,
                                        result.updated,
                                        result.removed
                                    );
                                }
                            }
                            Err(e) => {
                                corruption_observed |= e.is_index_corrupt();
                                tracing::error!("Startup doc reindex failed: {}", e);
                            }
                        }

                        let sessions_base =
                            std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
                                .join(".claude/projects");
                        let project_root = startup_root.to_string_lossy().to_string();
                        match crate::core::sessions::handle_session_index(
                            &ctx,
                            &sessions_base,
                            &project_root,
                        ) {
                            Ok(sr) if sr.added > 0 || sr.updated > 0 => {
                                tracing::info!(
                                    "Startup session index: {} added, {} updated",
                                    sr.added,
                                    sr.updated
                                );
                            }
                            Ok(_) => {}
                            Err(e) => {
                                corruption_observed |= e.is_index_corrupt();
                                tracing::warn!("Session indexing failed: {}", e);
                            }
                        }
                        if let Err(error) =
                            crate::store::heal::verify_and_mark_throttled(&ctx.db_path)
                        {
                            corruption_observed = true;
                            tracing::error!(
                                "Startup index verification failed; closing context for automatic recovery: {error}"
                            );
                        }
                        corruption_observed
                    }));
                    let restore_context = match outcome {
                        Ok(false) => true,
                        Ok(true) => {
                            tracing::error!(
                                "Startup indexing observed corruption; leaving context closed for automatic recovery"
                            );
                            false
                        }
                        Err(_) => {
                            tracing::error!("Startup doc reindex panicked; verifying context");
                            let verification = crate::store::mutation_lock::acquire_writer(
                                &ctx.db_path,
                                "startup panic verification",
                            )
                            .and_then(|_guard| {
                                crate::store::heal::verify_and_mark_throttled(&ctx.db_path)
                            });
                            match verification {
                                Ok(()) => true,
                                Err(error) => {
                                    tracing::error!(
                                        "Startup panic verification failed; leaving context closed for automatic recovery: {error}"
                                    );
                                    false
                                }
                            }
                        }
                    };

                    if restore_context {
                        let mut ctx_guard = startup_server.ctx.lock().await;
                        *ctx_guard = Some(ctx);
                    }
                }
                // _doc_guard drops here → doc_reindex_active cleared.
            }

            // Run code reindex (incremental if index already exists).
            // Respects code.enabled — skip entirely when the user disabled code intelligence.
            if !startup_server.full_config.code.enabled {
                return;
            }
            // Take the facade out of the lock to avoid blocking tool calls
            // during the (potentially slow) reindex + embedding generation.
            let taken_facade = match startup_server.acquire_code_index().await {
                Ok(mut guard) => {
                    startup_server
                        .code_reindex_active
                        .store(true, Ordering::Relaxed);
                    guard.take()
                }
                Err(e) => {
                    tracing::error!("Startup code index init failed: {:?}", e);
                    return;
                }
            }; // lock released immediately

            // Guard clears code_reindex_active on ANY exit (incl. panic).
            let _code_guard = super::dispatch::ActiveFlagGuard::from_armed(
                startup_server.code_reindex_active.clone(),
            );
            if let Some(mut facade) = taken_facade {
                // Content-hash incremental refresh (full build only on empty index).
                // catch_unwind so the facade is always restored, never left None.
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    facade.update(&startup_root)
                }));
                crate::llm::release_cached_service();
                match outcome {
                    Ok(Ok(stats)) => {
                        if stats.symbols_indexed > 0 || stats.files_indexed > 0 {
                            tracing::info!(
                                "Startup index: {} files, {} symbols",
                                stats.files_indexed,
                                stats.symbols_indexed
                            );
                        }
                    }
                    Ok(Err(e)) => tracing::error!("Startup code reindex failed: {}", e),
                    Err(_) => {
                        tracing::error!("Startup code reindex panicked; restoring index handle");
                    }
                }

                // Put the facade back (also on the panic path).
                let mut idx_guard = startup_server.code_index.lock().await;
                *idx_guard = Some(facade);
            }
            // _code_guard drops here → code_reindex_active cleared.
        });
    }

    // NOTE: standalone mode does not spawn a file watcher. The watcher lives
    // only inside the daemon (`McpServer::global` / `RepoRegistry`), so N
    // client sessions share exactly one notify backend and one reindex stream.
    // Story 017-91cb / plan AC: "File watcher runs only in daemon mode".

    match transport {
        TransportMode::Stdio => {
            tracing::info!("Starting mdkb MCP server on stdio...");
            let (stdin, stdout) = rmcp::transport::io::stdio();
            let service = server
                .serve((stdin, stdout))
                .await
                .map_err(|e| crate::error::Error::mcp(format!("Failed to start server: {e}")))?;
            service
                .waiting()
                .await
                .map_err(|e| crate::error::Error::mcp(format!("Server error: {e}")))?;
        }
        #[cfg(feature = "http-server")]
        TransportMode::Http { bind, token } => {
            super::http_server::run_http_server(server, &bind, token.as_deref()).await?;
        }
        #[cfg(not(feature = "http-server"))]
        TransportMode::Http { .. } => {
            return Err(crate::error::Error::mcp(
                "HTTP server not enabled. Build with --features http-server".to_string(),
            ));
        }
        #[cfg(feature = "https-server")]
        TransportMode::Https { bind, token } => {
            super::https_server::run_https_server(server, &bind, token.as_deref()).await?;
        }
        #[cfg(all(feature = "http-server", not(feature = "https-server")))]
        TransportMode::Https { .. } => {
            return Err(crate::error::Error::mcp(
                "HTTPS server not enabled. Build with --features https-server".to_string(),
            ));
        }
        #[cfg(not(feature = "http-server"))]
        TransportMode::Https { .. } => {
            return Err(crate::error::Error::mcp(
                "HTTPS server not enabled. Build with --features https-server".to_string(),
            ));
        }
    }

    Ok(())
}

/// Classify a file change into code and/or document categories.
///
/// Returns `(is_code, is_doc)` — a file can be both (e.g., a `.rs` file
/// inside a collection path).
/// Build a GlobSet from ignore patterns for filtering code changes.
fn build_code_excludes(root: &Path, patterns: &[String]) -> globset::GlobSet {
    let mut builder = globset::GlobSetBuilder::new();
    for pattern in patterns {
        // Patterns are relative globs (e.g. "**/node_modules/**").
        // Prefix with root so they match absolute paths from the watcher.
        let abs_pattern = format!("{}/{pattern}", root.display());
        match globset::Glob::new(&abs_pattern) {
            Ok(g) => {
                builder.add(g);
            }
            Err(e) => tracing::warn!("Invalid code exclude pattern '{pattern}': {e}"),
        }
    }
    builder.build().unwrap_or_else(|e| {
        tracing::error!("Failed to build code exclude GlobSet: {e}");
        globset::GlobSet::empty()
    })
}

/// Which sinks a changed path belongs to. A path can belong to several.
#[derive(Debug, Clone, Copy, Default)]
struct ChangeRoutes {
    code: bool,
    doc: bool,
    /// The git-tracked memory entry projection, `.mdkb/memory/entries/*.md`.
    memory: bool,
    /// Membership may have changed for an unknown set of descendants.
    reconcile: bool,
}

impl ChangeRoutes {
    fn any(self) -> bool {
        self.code || self.doc || self.memory || self.reconcile
    }
}

/// The projection directory the watcher reconciles for `root` in `namespace`.
///
/// Derived the same way `Context` derives its store, so the directory the
/// watcher routes to reconciliation is the one the context actually projects
/// into. Resolving it from the default store root would have the watcher of a
/// namespaced session reconcile the default store's files into the namespaced
/// index, and ignore every edit under its own.
fn watched_memory_entries_dir(root: &Path, namespace: Option<&str>) -> PathBuf {
    crate::store::namespace::store_dir_for(root, namespace)
        .join("memory")
        .join("entries")
}

/// The same relative glob matcher used by document indexing.
#[derive(Clone)]
struct WatchedCollection {
    path: PathBuf,
    matcher: globset::GlobMatcher,
    pattern: String,
    respect_gitignore: bool,
}

impl WatchedCollection {
    fn new(path: PathBuf, pattern: &str) -> Option<Self> {
        match crate::core::indexing::compile_collection_matcher(pattern) {
            Ok(matcher) => Some(Self {
                path,
                matcher,
                pattern: pattern.to_owned(),
                respect_gitignore: false,
            }),
            Err(error) => {
                tracing::warn!(%error, %pattern, "Skipping invalid watcher collection glob");
                None
            }
        }
    }
}

fn watched_document_collections(
    root: &Path,
    collections: &[crate::domain::Collection],
    respect_gitignore: bool,
) -> Vec<WatchedCollection> {
    collections
        .iter()
        // Session transcripts have a dedicated parser and live outside root;
        // filesystem document updates deliberately cannot ingest them.
        .filter(|coll| coll.source != crate::domain::COLLECTION_SOURCE_SESSIONS)
        .filter(|coll| crate::store::external::source(&coll.name).is_none())
        .filter_map(|coll| {
            let mut watched = WatchedCollection::new(root.join(&coll.path), &coll.pattern)?;
            watched.respect_gitignore = respect_gitignore;
            Some(watched)
        })
        .collect()
}

fn classify_change(
    path: &Path,
    collections: &[WatchedCollection],
    code_excludes: &globset::GlobSet,
    memory_entries_dir: &Path,
    code_policy: Option<(&Path, bool)>,
) -> ChangeRoutes {
    use crate::code::parsing::language::Language;
    // Only the active projection is a store input. Database/WAL files and
    // other stores' projections must never trigger document or code indexing.
    let memory = path.parent() == Some(memory_entries_dir)
        && path.extension().and_then(|e| e.to_str()) == Some("md");
    // Existing directories need discovery; vanished paths use stored-prefix
    // deletion without walking any unaffected collection or source tree.
    let missing = !path.exists();
    let subtree = path.is_dir();
    let internal = path
        .components()
        .any(|c| c.as_os_str() == ".mdkb" || c.as_os_str() == ".git");
    // A trailing /** excludes directory contents, not always the directory
    // notification itself. Test a descendant before admitting subtree work.
    if internal
        || code_excludes.is_match(path)
        || ((subtree || missing) && code_excludes.is_match(path.join("__mdkb_subtree__")))
    {
        return ChangeRoutes {
            memory,
            ..Default::default()
        };
    }
    let policy = path.file_name().and_then(|name| name.to_str());
    let policy_applies = |respect: bool| {
        policy == Some(".ignore")
            || policy == Some(if respect { ".gitignore" } else { ".mdkbignore" })
    };
    let in_scope =
        |root: &Path, candidate: &Path| candidate.starts_with(root) || root.starts_with(candidate);
    let relevant_policy = |root: &Path, respect: bool, parent: &Path| {
        policy_applies(respect)
            && in_scope(root, parent)
            && (!parent.starts_with(root)
                || !crate::code::indexing::walker::watcher_path_is_ignored(root, parent, respect))
    };
    let policy_change = path.parent().is_some_and(|parent| {
        collections.iter().any(|collection| {
            relevant_policy(&collection.path, collection.respect_gitignore, parent)
        }) || code_policy.is_some_and(|(root, respect)| relevant_policy(root, respect, parent))
    });
    let subtree_change = subtree
        && (collections.iter().any(|collection| {
            in_scope(&collection.path, path)
                && (!path.starts_with(&collection.path)
                    || !crate::code::indexing::walker::watcher_path_is_ignored(
                        &collection.path,
                        path,
                        collection.respect_gitignore,
                    ))
        }) || code_policy.is_some_and(|(root, respect)| {
            in_scope(root, path)
                && !crate::code::indexing::walker::watcher_path_is_ignored(root, path, respect)
        }));
    ChangeRoutes {
        code: (Language::from_path(path).is_some()
            || (missing && code_policy.is_some_and(|(root, _)| path.starts_with(root))))
            && code_policy.is_none_or(|(root, respect_gitignore)| {
                !crate::code::indexing::walker::watcher_path_is_ignored(
                    root,
                    path,
                    respect_gitignore,
                )
            }),
        doc: collections.iter().any(|collection| {
            // Ignore matchers accept descendants only. A vanished strict
            // ancestor still removes this collection's stored descendants.
            if missing && collection.path.starts_with(path) && collection.path.as_path() != path {
                return true;
            }
            ((missing && path.starts_with(&collection.path))
                || path
                    .strip_prefix(&collection.path)
                    .is_ok_and(|rel| collection.matcher.is_match(crate::domain::rel_key(rel))))
                && !crate::code::indexing::walker::watcher_path_is_ignored(
                    &collection.path,
                    path,
                    collection.respect_gitignore,
                )
        }),
        memory,
        reconcile: policy_change || subtree_change,
    }
}

/// Reject unrouted paths on the native callback, before bounded delivery.
fn shared_routed_path_filter(
    collections: Arc<std::sync::RwLock<Vec<WatchedCollection>>>,
    code_excludes: globset::GlobSet,
    memory_entries_dir: PathBuf,
    code_enabled: bool,
    code_policy: Option<(PathBuf, bool)>,
) -> impl Fn(&Path) -> bool + Send + Sync + 'static {
    move |path| {
        let collections = collections.read().unwrap_or_else(|e| e.into_inner());
        let routes = classify_change(
            path,
            &collections,
            &code_excludes,
            &memory_entries_dir,
            code_policy
                .as_ref()
                .filter(|_| code_enabled)
                .map(|(root, respect)| (root.as_path(), *respect)),
        );
        (code_enabled && routes.code) || routes.doc || routes.memory || routes.reconcile
    }
}

#[cfg(test)]
fn routed_path_filter(
    collections: Vec<WatchedCollection>,
    code_excludes: globset::GlobSet,
    memory_entries_dir: PathBuf,
    code_enabled: bool,
    code_policy: Option<(PathBuf, bool)>,
) -> impl Fn(&Path) -> bool + Send + Sync + 'static {
    shared_routed_path_filter(
        Arc::new(std::sync::RwLock::new(collections)),
        code_excludes,
        memory_entries_dir,
        code_enabled,
        code_policy,
    )
}

// A repository can retain at most this many distinct incremental paths. More
// changes collapse into one full pass rather than an unbounded in-memory queue.
const MAX_PENDING_PATHS: usize = 1024;
const RECOVERY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Recovery and failed documents wait independently; targeted edits never wait
/// for an unrelated full-pass cooldown.
fn next_watcher_flush_deadline(
    batch: tokio::time::Instant,
    recovery: tokio::time::Instant,
    doc_retry: Option<tokio::time::Instant>,
    rescan: bool,
    incremental: bool,
    docs: bool,
) -> tokio::time::Instant {
    [
        incremental.then_some(batch),
        rescan.then_some(batch.max(recovery)),
        docs.then_some(batch.max(doc_retry.unwrap_or(batch))),
    ]
    .into_iter()
    .flatten()
    .min()
    .unwrap_or(batch)
}

fn note_code_change(batch: &mut Vec<PathBuf>, rescan: &mut bool, path: PathBuf) {
    if batch.contains(&path) {
        return;
    }
    if batch.len() == MAX_PENDING_PATHS {
        batch.clear();
        *rescan = true;
    } else {
        batch.push(path);
    }
}

/// Accumulate a delivered change into the bounded per-repository requests.
fn queue_watcher_change(
    path: &Path,
    routes: ChangeRoutes,
    code_enabled: bool,
    code_batch: &mut Vec<PathBuf>,
    needs_rescan: &mut bool,
    docs: &mut FileUpdateRequest,
    memory: &mut FileUpdateRequest,
) {
    if !routes.any() {
        tracing::debug!(?path, "Ignoring unrouted change");
    }
    if routes.reconcile {
        *needs_rescan = true;
    }
    if code_enabled && routes.code {
        note_code_change(code_batch, needs_rescan, path.to_path_buf());
    }
    if routes.doc {
        docs.note(path.to_path_buf());
        if matches!(docs, FileUpdateRequest::Full) {
            *needs_rescan = true;
        }
    }
    if routes.memory {
        memory.note(path.to_path_buf());
    }
}

/// How long the watcher waits for context initialization before giving up.
const CTX_WAIT_SECS: u64 = 60;

/// Number of times `run_file_watcher` has been entered across the process.
/// Observable by tests to assert that the standalone path never spawns a
/// watcher and that the daemon spawns exactly one per registered repo.
pub static WATCHER_SPAWN_COUNT: AtomicU64 = AtomicU64::new(0);

/// Per-root watcher spawn counts, lib tests only. The process-global
/// `WATCHER_SPAWN_COUNT` is shared by every test that opens a repo under tokio,
/// so a delta of it is only valid when nothing else spawns; a test with its own
/// tempdir root reads this instead and is isolated from parallel spawners.
#[cfg(test)]
static WATCHER_SPAWNS_BY_ROOT: std::sync::Mutex<Option<std::collections::HashMap<PathBuf, u64>>> =
    std::sync::Mutex::new(None);

/// Times `run_file_watcher_inner` was entered for exactly `root` (lib tests only).
#[cfg(test)]
pub(crate) fn watcher_spawns_for_root(root: &Path) -> u64 {
    WATCHER_SPAWNS_BY_ROOT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|m| m.get(root).copied())
        .unwrap_or(0)
}

/// Number of completed doc reindex flushes (observable by integration tests).
pub static DOC_REINDEX_COUNT: AtomicU64 = AtomicU64::new(0);

/// Number of completed code reindex flushes (observable by integration tests).
pub static CODE_REINDEX_COUNT: AtomicU64 = AtomicU64::new(0);

/// Run the file watcher and trigger reindex on changes.
///
/// Spawned only from `RepoRegistry::get_or_open` when a new `RepoHandle` is
/// created (daemon mode). Never spawned in standalone MCP stdio sessions.
#[allow(clippy::too_many_arguments)]
pub async fn run_file_watcher(
    root: PathBuf,
    ctx: Arc<Mutex<Option<Context>>>,
    code_index: Arc<Mutex<Option<IndexFacade>>>,
    code_enabled: bool,
    code_ignore_patterns: Vec<String>,
    respect_gitignore: bool,
    debounce_ms: u64,
    batch_idle_ms: u64,
    reindex_rx: Option<tokio::sync::mpsc::Receiver<PathBuf>>,
) -> crate::error::Result<()> {
    run_file_watcher_inner(
        root,
        ctx,
        code_index,
        code_enabled,
        code_ignore_patterns,
        respect_gitignore,
        debounce_ms,
        batch_idle_ms,
        None,
        reindex_rx,
    )
    .await
}

/// Configurable debounce + batch idle + optional ready signal for tests.
#[allow(clippy::too_many_arguments)]
pub async fn run_file_watcher_inner(
    root: PathBuf,
    ctx: Arc<Mutex<Option<Context>>>,
    code_index: Arc<Mutex<Option<IndexFacade>>>,
    code_enabled: bool,
    code_ignore_patterns: Vec<String>,
    respect_gitignore: bool,
    debounce_ms: u64,
    batch_idle_ms: u64,
    ready: Option<Arc<tokio::sync::Notify>>,
    mut reindex_rx: Option<tokio::sync::mpsc::Receiver<PathBuf>>,
) -> crate::error::Result<()> {
    WATCHER_SPAWN_COUNT.fetch_add(1, Ordering::Relaxed);
    #[cfg(test)]
    {
        *WATCHER_SPAWNS_BY_ROOT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(Default::default)
            .entry(root.clone())
            .or_insert(0) += 1;
    }
    let mut watcher = FileWatcher::new(WatcherConfig { debounce_ms })?;

    // Wait for context initialization (driven by first client request via
    // ensure_handle_context). This MUST NOT exit on a timeout: returning here
    // drops `reindex_rx`, after which every post_tool_use path injection fails
    // with "channel closed" forever (the watcher never respawns). The task is
    // aborted when the handle is dropped (RepoHandle::Drop), so waiting
    // indefinitely is bounded by handle lifetime and cannot leak. We only warn
    // once, actionably, if ctx is unusually slow to appear.
    let (collection_list, doc_respect_gitignore, reconcile_on_start) = {
        let warn_after =
            tokio::time::Instant::now() + std::time::Duration::from_secs(CTX_WAIT_SECS);
        let mut warned = false;
        loop {
            let mut ctx_guard = ctx.lock().await;
            if ctx_guard.is_some() {
                let outcome = crate::core::run_guarded_read(
                    &mut ctx_guard,
                    "watcher collection discovery",
                    |ctx_ref| collections::list_collections(&ctx_ref.conn),
                );
                match outcome {
                    Some(Ok(collections)) => {
                        let context = ctx_guard.as_ref().unwrap();
                        let config = crate::Config::load_for_repo(&context.config_path)?;
                        // Registration can change while the watcher is stopped. An
                        // empty last scan is evidence to reconcile, unlike a missing snapshot.
                        let reconcile = collections.is_empty()
                            || crate::core::indexing::read_collections_snapshot(context)
                                .is_some_and(|counts| counts.is_empty());
                        break (collections, config.indexing.respect_gitignore, reconcile);
                    }
                    Some(Err(error)) => return Err(error),
                    None => {}
                }
            }
            drop(ctx_guard);
            if !warned && tokio::time::Instant::now() >= warn_after {
                warned = true;
                tracing::warn!(
                    "Watcher: context still uninitialized after {CTX_WAIT_SECS}s; \
                     continuing to wait. Reindex is on hold until the first client \
                     request initializes the repo context."
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    };

    let collection_paths = Arc::new(std::sync::RwLock::new(watched_document_collections(
        &root,
        &collection_list,
        doc_respect_gitignore,
    )));
    // Documents and code must both reject build/dependency churn. The document
    // defaults apply even when code indexing has no configured exclusions.
    // DEFERRED (2026-10-21) — ARCH-1: split route policies and preserve force-
    // includes at admission; the current union is documented, not full-walk parity.
    let exclude_patterns: Vec<String> = code_ignore_patterns
        .iter()
        .cloned()
        .chain(
            crate::core::indexing::DOC_WALKER_DEFAULT_EXCLUDES
                .iter()
                .map(|s| (*s).to_string()),
        )
        .chain(["**/.tmp/**".to_string()])
        .collect();
    let code_excludes = build_code_excludes(&root, &exclude_patterns);
    // The settings every facade this watcher opens must carry — the bootstrap
    // below and every later reopen after corruption closed the slot. One value,
    // so a reopened facade can never index under different rules than the
    // original one did.
    let pipeline_config = crate::code::indexing::pipeline::PipelineConfig {
        ignore_patterns: code_ignore_patterns.clone(),
        respect_gitignore,
        ..Default::default()
    };

    // The memory projection this watcher reconciles: `memory/entries/` of the
    // store `ctx` opened, which in a namespace is `.mdkb/namespaces/<name>/`.
    let memory_entries_dir =
        watched_memory_entries_dir(&root, crate::store::namespace::active()?.as_deref());

    // Deliver only paths some sink would act on. The root watch is recursive, so
    // without this a build writing `target/**` fills the watcher's bounded channel
    // and each overflow schedules a full rescan. Same predicate as the routing
    // below, so no change that routes is dropped here.
    watcher.set_filter(shared_routed_path_filter(
        collection_paths.clone(),
        code_excludes.clone(),
        memory_entries_dir.clone(),
        code_enabled,
        Some((root.clone(), respect_gitignore)),
    ));

    // Watch root recursively — it covers code, collections inside root, AND the
    // memory entry projection. This registration must NOT be gated on any one
    // sink: it used to sit behind `if code_enabled`, so turning code indexing off
    // left the daemon watching nothing at all while every log line still said it
    // was running. Whether a given change is acted on is a per-sink routing
    // decision, which is where `code_enabled` belongs (see `classify_change` and
    // the flush calls below).
    if let Err(e) = watcher.watch(&root.to_path_buf()) {
        tracing::warn!("Failed to watch root: {}", e);
    } else {
        tracing::info!("Watching root for changes");
    }

    // Only watch collection paths that are OUTSIDE the root (rare edge case)
    for coll in collection_paths
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
    {
        let abs_path = &coll.path;
        if !abs_path.starts_with(&root) {
            if let Err(e) = watcher.watch(abs_path) {
                tracing::warn!("Failed to watch {}: {}", abs_path.display(), e);
            } else {
                tracing::info!(
                    "Watching external document collection at {}",
                    abs_path.display()
                );
            }
        }
    }

    // Bootstrap code index if empty (mirrors standalone startup task behavior).
    // Runs once before entering the event loop — holds the lock briefly to avoid
    // racing with acquire_code_index(), then releases before the (slow) reindex.
    if code_enabled {
        let needs_bootstrap = {
            let idx_guard = code_index.lock().await;
            match idx_guard.as_ref() {
                Some(f) => f.file_count() == 0,
                None => true,
            }
        };
        if needs_bootstrap {
            let mut idx_guard = code_index.lock().await;
            ensure_code_facade(&mut idx_guard, &root, &pipeline_config);
            if let Some(facade) = idx_guard.as_mut() {
                if facade.file_count() == 0 {
                    match facade.index_directory(&root) {
                        Ok(stats) if stats.symbols_indexed > 0 || stats.files_indexed > 0 => {
                            tracing::info!(
                                "Watcher startup: indexed {} files, {} symbols",
                                stats.files_indexed,
                                stats.symbols_indexed,
                            );
                        }
                        Ok(_) => {}
                        Err(e) => tracing::error!("Watcher startup reindex failed: {e}"),
                    }
                    crate::llm::release_cached_service();
                }
            }
        }
    }

    if let Some(notify) = ready {
        notify.notify_one();
    }

    // Process file changes with batching for code reindex.
    // Two event sources: FSEvents watcher and injected paths from post-tool-use IPC.
    let mut code_batch: Vec<PathBuf> = Vec::new();
    let mut needs_doc_update = if reconcile_on_start {
        FileUpdateRequest::Full
    } else {
        FileUpdateRequest::Idle
    };
    let mut needs_memory_sync = FileUpdateRequest::Idle;
    // The watcher dropped events under backpressure, so the batch is an
    // incomplete view of what changed and only a full rescan can close the gap.
    //
    // Latched here instead of being read straight off the watcher in the flush
    // arm, because that arm only runs when something else is already pending. A
    // burst whose every *delivered* event routes nowhere — a `cargo build`
    // filling the channel with `target/**` while one source edit is dropped —
    // leaves the batch empty, and the drop that came with it would never be
    // looked at. The index would stay stale until the daemon restarted.
    let mut needs_rescan = false;
    let mut flush_deadline = None;
    let mut recovery_not_before = tokio::time::Instant::now();
    let mut doc_retry_not_before = None;
    let mut docs_suspended = false;

    loop {
        // Helper: receive from the optional injected-path channel, or block forever if absent.
        macro_rules! recv_injected {
            () => {
                async {
                    match reindex_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending::<Option<PathBuf>>().await,
                    }
                }
            };
        }

        let pending = !code_batch.is_empty()
            || needs_doc_update.is_pending()
            || needs_memory_sync.is_pending()
            || needs_rescan;
        // A fixed deadline, not a fresh sleep after every event: sustained
        // traffic cannot postpone a flush forever. Recovery waits for its
        // per-repo cooldown and coalesces all drops in that window.
        let idle_deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(batch_idle_ms);
        let deadline = if pending {
            *flush_deadline.get_or_insert(idle_deadline)
        } else {
            flush_deadline = None;
            idle_deadline
        };
        let deadline = next_watcher_flush_deadline(
            deadline,
            recovery_not_before,
            doc_retry_not_before,
            needs_rescan,
            !code_batch.is_empty() || needs_memory_sync.is_pending(),
            needs_doc_update.is_pending()
                && (docs_suspended
                    || !(needs_rescan && matches!(needs_doc_update, FileUpdateRequest::Full))),
        );

        tokio::select! {
            change = watcher.recv() => {
                let Some(change) = change else {
                    tracing::error!(
                        "Watcher: FSEvents stream closed; file-change watching stopped \
                         for this repo (restart the daemon to restore it)."
                    );
                    break;
                };
                // Polled on every delivered event, not only when a flush is due.
                // A drop can only happen with the channel full, so an event
                // always follows one and carries the news out of the watcher.
                needs_rescan |= watcher.take_missed_events();
                tracing::debug!("File change detected: {:?}", change.path);
                let routes = classify_change(&change.path, &collection_paths.read().unwrap_or_else(|e| e.into_inner()), &code_excludes, &memory_entries_dir, code_enabled.then_some((root.as_path(), respect_gitignore)));
                queue_watcher_change(&change.path, routes, code_enabled, &mut code_batch, &mut needs_rescan, &mut needs_doc_update, &mut needs_memory_sync);
            }
            path = recv_injected!() => {
                if let Some(p) = path {
                    // A directory is the post-heal full-rebuild signal (the repo
                    // root); a file is a targeted code reindex.
                    if p.is_dir() {
                        full_rebuild_from_heal(&ctx, &code_index, &root, &pipeline_config).await;
                    } else if code_enabled {
                        note_code_change(&mut code_batch, &mut needs_rescan, p);
                    }
                }
            }
            // Armed only while work is pending: with nothing to flush the loop
            // blocks on the two event sources rather than waking on a timer.
            () = tokio::time::sleep_until(deadline), if pending => {
                flush_deadline = None;
                let recovering = needs_rescan && tokio::time::Instant::now() >= recovery_not_before;
                if recovering {
                    needs_rescan = false;
                    tracing::warn!(
                        "Watcher: reconciling directory, ignore-policy or dropped-event changes with a full rescan"
                    );
                    code_batch.clear();
                    // Gated, unlike the incremental flush: that one is a no-op on
                    // a closed slot, but the rescan REOPENS the slot, and opening
                    // `code.sqlite` for a repo that turned code indexing off would
                    // create the index the config says must not exist.
                    if code_enabled {
                        full_code_rescan(&code_index, &root, &pipeline_config).await;
                    }
                    needs_doc_update = FileUpdateRequest::Full;
                    needs_memory_sync = FileUpdateRequest::Full;
                } else {
                    flush_code_batch(&code_index, &root, &mut code_batch).await;
                }
                // Full document recovery includes memory reconciliation and
                // clears its request. Targeted document updates leave an
                // independent memory change pending.
                let retry_due = doc_retry_not_before.is_none_or(|at| tokio::time::Instant::now() >= at);
                if needs_doc_update.is_pending() && ((recovering && !docs_suspended)
                    || (retry_due && (docs_suspended || !(needs_rescan && matches!(needs_doc_update, FileUpdateRequest::Full))))) {
                    // Refresh admission before scanning, so edits made during the scan
                    // are delivered against the new collection paths as well.
                    let mut can_flush = !docs_suspended;
                    if matches!(needs_doc_update, FileUpdateRequest::Full) {
                        match probe_document_collections(&ctx, &root).await {
                            Ok((registered, paths)) => {
                                can_flush |= registered;
                                refresh_watcher_collections(&mut watcher, &root, &collection_paths, paths);
                            }
                            Err(error) => tracing::warn!(%error, "Watcher collection probe failed; retaining document request"),
                        }
                    }
                    if can_flush {
                        let full = matches!(needs_doc_update, FileUpdateRequest::Full);
                        docs_suspended = flush_doc_update(&ctx, &root, &mut needs_doc_update, &mut needs_memory_sync).await;
                        if full && !needs_doc_update.is_pending() {
                            // A convention or explicit registration may have appeared
                            // after the pre-scan probe. Close that admission gap with
                            // one further full pass if the routes have changed.
                            match probe_document_collections(&ctx, &root).await {
                                Ok((_, paths)) => {
                                    if refresh_watcher_collections(&mut watcher, &root, &collection_paths, paths) {
                                        needs_doc_update = FileUpdateRequest::Full;
                                    }
                                }
                                Err(error) => {
                                    tracing::warn!(%error, "Watcher collection refresh failed; scheduling retry");
                                    needs_doc_update = FileUpdateRequest::Full;
                                }
                            }
                        }
                    }
                    doc_retry_not_before = needs_doc_update.is_pending()
                        .then(|| tokio::time::Instant::now() + RECOVERY_INTERVAL);
                }
                flush_memory_sync(&ctx, &mut needs_memory_sync).await;
                if recovering {
                    recovery_not_before = tokio::time::Instant::now() + RECOVERY_INTERVAL;
                }
            }
        }
    }

    Ok(())
}

/// Publish the same paths to the event consumer and native callback, returning
/// whether their admission policy changed since the preceding scan.
fn refresh_watcher_collections(
    watcher: &mut FileWatcher,
    root: &Path,
    current: &std::sync::RwLock<Vec<WatchedCollection>>,
    paths: Vec<WatchedCollection>,
) -> bool {
    let previous = current.read().unwrap_or_else(|e| e.into_inner()).clone();
    let changed = paths.len() != previous.len()
        || paths.iter().any(|path| {
            !previous.iter().any(|old| {
                old.path == path.path
                    && old.pattern == path.pattern
                    && old.respect_gitignore == path.respect_gitignore
            })
        });
    for coll in &paths {
        if !coll.path.starts_with(root) && !previous.iter().any(|old| old.path == coll.path) {
            if let Err(error) = watcher.watch(&coll.path) {
                tracing::warn!(%error, "Failed to watch external document collection");
            }
        }
    }
    *current.write().unwrap_or_else(|e| e.into_inner()) = paths;
    changed
}

/// Read registration state without a writer admission or full index update.
/// Include proposals before a resumed scan applies conventions, so admission
/// already covers their files while that scan is in progress.
async fn probe_document_collections(
    ctx: &Arc<Mutex<Option<Context>>>,
    root: &Path,
) -> crate::error::Result<(bool, Vec<WatchedCollection>)> {
    let mut guard = ctx.lock().await;
    crate::core::run_guarded_read(&mut guard, "watcher collection probe", |ctx| {
        let mut registered = collections::list_collections(&ctx.conn)?;
        let config = crate::Config::load_for_repo(&ctx.config_path)?;
        if config.conventions.enabled {
            let proposals = crate::domain::conventions::detect_conventions(root, &registered);
            registered.extend(
                proposals
                    .iter()
                    .map(crate::domain::conventions::proposal_to_collection),
            );
        }
        Ok((
            !registered.is_empty(),
            watched_document_collections(root, &registered, config.indexing.respect_gitignore),
        ))
    })
    .unwrap_or_else(|| Err(crate::error::Error::other("Watcher context unavailable")))
}

/// Open the code-index facade into `slot` if it is closed, and report whether
/// the slot holds one afterwards.
///
/// The slot is `None` before the first open and again after
/// [`crate::code::indexing::run_code_mutation`] closed a corrupt database. Every
/// path that must not silently do nothing has to come through here first.
fn ensure_code_facade(
    slot: &mut Option<IndexFacade>,
    root: &Path,
    config: &crate::code::indexing::pipeline::PipelineConfig,
) -> bool {
    if slot.is_some() {
        return true;
    }
    match IndexFacade::open_or_create(root.join(".mdkb/code.sqlite")) {
        Ok(facade) => {
            *slot = Some(facade.with_config(config.clone()));
            true
        }
        Err(e) => {
            tracing::error!("Watcher: failed to open code index: {e}");
            false
        }
    }
}

/// Flush accumulated code changes as a single incremental reindex.
async fn flush_code_batch(
    code_index: &Arc<Mutex<Option<IndexFacade>>>,
    root: &Path,
    batch: &mut Vec<PathBuf>,
) {
    if batch.is_empty() {
        return;
    }
    let paths = std::mem::take(batch);
    let mut idx_guard = code_index.lock().await;
    let outcome =
        crate::code::indexing::run_code_mutation(&mut idx_guard, "code reindex", |facade| {
            facade.reindex_files(root, &paths)
        });
    if let Some(result) = outcome {
        match result {
            Ok(stats) => {
                if stats.symbols_indexed > 0 || stats.files_indexed > 0 {
                    tracing::info!(
                        "Code reindexed: {} files, {} symbols (from {} changes)",
                        stats.files_indexed,
                        stats.symbols_indexed,
                        paths.len(),
                    );
                }
            }
            Err(e) => tracing::error!("Code reindex failed: {}", e),
        }
        crate::llm::release_cached_service();
        CODE_REINDEX_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// Full code rescan (content-hash diff over all files), used to recover after
/// the watcher dropped change events under backpressure — the specific dropped
/// paths are unknown, so `update` re-checks everything.
async fn full_code_rescan(
    code_index: &Arc<Mutex<Option<IndexFacade>>>,
    root: &Path,
    config: &crate::code::indexing::pipeline::PipelineConfig,
) {
    let mut idx_guard = code_index.lock().await;
    // Reopen first. This runs after a corrupt database closed the slot, which is
    // exactly when a recovery rescan matters most: without this the mutation
    // returns `None`, the rescan is skipped without a word, and the drop that
    // scheduled it has already been consumed — the index stays stale for good.
    ensure_code_facade(&mut idx_guard, root, config);
    let outcome = crate::code::indexing::run_code_mutation(
        &mut idx_guard,
        "watcher recovery rescan",
        |facade| facade.update(root),
    );
    if let Some(result) = outcome {
        match result {
            Ok(stats) => tracing::info!(
                "Watcher recovery rescan: {} files, {} symbols",
                stats.files_indexed,
                stats.symbols_indexed
            ),
            Err(e) => tracing::error!("Watcher recovery rescan failed: {}", e),
        }
        crate::llm::release_cached_service();
        CODE_REINDEX_COUNT.fetch_add(1, Ordering::Relaxed);
    }
}

/// Full rebuild after an autoheal quarantine rebuilt an empty index.
///
/// The injected signal is the repo root (a directory), distinct from the file
/// paths post_tool_use injects. A quarantine wipes documents AND sessions from
/// the index (they live only there), so both must be re-derived from source —
/// not just code. Best-effort; every phase logs and continues on failure.
async fn full_rebuild_from_heal(
    ctx: &Arc<Mutex<Option<Context>>>,
    code_index: &Arc<Mutex<Option<IndexFacade>>>,
    root: &Path,
    config: &crate::code::indexing::pipeline::PipelineConfig,
) {
    tracing::warn!("post-heal: rebuilding docs + sessions + code from source");
    // A quarantine rebuilds `memory_entries` empty, so the projection on disk is
    // the only surviving copy — the doc update's reconciliation pass is what
    // re-imports it. Both flags are set for that reason.
    let mut needs_docs = FileUpdateRequest::Full;
    let mut needs_memory = FileUpdateRequest::Full;
    flush_doc_update(ctx, root, &mut needs_docs, &mut needs_memory).await;
    flush_memory_sync(ctx, &mut needs_memory).await;
    full_code_rescan(code_index, root, config).await;

    match crate::daemon::config::home_dir() {
        Err(e) => tracing::warn!("post-heal session reindex skipped: {e}"),
        Ok(home) => {
            let sessions_base = home.join(".claude/projects");
            let project_root = root.to_string_lossy().to_string();
            let ctx = Arc::clone(ctx);
            let indexed = tokio::task::spawn_blocking(move || {
                crate::core::run_mutation(&ctx, "post-heal session index", |c| {
                    crate::core::sessions::handle_session_index(c, &sessions_base, &project_root)
                })
            })
            .await;
            if let Ok(Some(Err(e))) = indexed {
                tracing::warn!("post-heal session reindex failed: {e}");
            }
        }
    }
}

/// Reconcile the memory entry projection after a change under
/// `.mdkb/memory/entries/` — typically a `git pull` landing a colleague's entry,
/// or a hand edit.
///
/// The watcher delivers per-file events, but the bulk-loss circuit breaker and
/// the git intentional/suspect discriminator are **set-level** decisions: they
/// need to see every vanished file at once to tell a committed bulk deletion
/// from a broken checkout. So an event is only ever a *trigger* — the debounced
/// flush runs the same whole-directory pass as `mdkb update`, and the changed
/// path is deliberately not passed in. A per-file archive decision would make
/// twelve deletions twelve independent choices, each below the cap, and the
/// breaker would never fire.
///
/// A bounded document or memory update request. Each sink owns its request.
#[derive(Debug, Default, Clone)]
enum FileUpdateRequest {
    /// Nothing pending.
    #[default]
    Idle,
    /// Only these paths changed. Memory sync can skip recorded projections;
    /// document indexing updates just the named files.
    Changed(Vec<PathBuf>),
    /// Run the pass whatever changed: dropped watcher events, a post-heal
    /// rebuild — the change set is unknown or the whole projection is at stake.
    Full,
}

impl FileUpdateRequest {
    fn note(&mut self, path: PathBuf) {
        match self {
            Self::Idle => *self = Self::Changed(vec![path]),
            Self::Changed(paths) => {
                if !paths.contains(&path) {
                    if paths.len() == MAX_PENDING_PATHS {
                        *self = Self::Full;
                    } else {
                        paths.push(path);
                    }
                }
            }
            Self::Full => {}
        }
    }

    fn is_pending(&self) -> bool {
        !matches!(self, Self::Idle)
    }
}

/// Every write projects its own file, and reconciliation writes into the
/// directory it watches, so the store's own writes come back through here. A
/// change whose bytes match the hash the store recorded when it projected that
/// entry is such a write: the pass would find nothing to do, so it is skipped
/// rather than run once per write. Anything else — an edit, an unknown file, a
/// deletion, a full request — runs the pass.
async fn flush_memory_sync(ctx: &Arc<Mutex<Option<Context>>>, request: &mut FileUpdateRequest) {
    let changed = match std::mem::take(request) {
        FileUpdateRequest::Idle => return,
        FileUpdateRequest::Changed(paths) => Some(paths),
        FileUpdateRequest::Full => None,
    };
    // Synchronous SQLite + filesystem work, like `handle_update`: run it on a
    // blocking thread so it never stalls a tokio worker (PERF-1).
    let ctx = Arc::clone(ctx);
    let outcome = tokio::task::spawn_blocking(move || {
        let guard = ctx.blocking_lock();
        if let Some(paths) = &changed {
            let own = guard.as_ref().is_some_and(|ctx_ref| {
                crate::core::memory_sync::changes_are_recorded_projections(ctx_ref, paths)
            });
            if own {
                tracing::debug!(
                    "Memory sync skipped: {} change(s) are the store's own projections",
                    paths.len()
                );
                return None;
            }
        }
        drop(guard);
        crate::core::run_mutation(&ctx, "memory sync", |ctx_ref| {
            crate::core::memory_sync::sync_memory_files(ctx_ref)
        })
    })
    .await;
    match outcome {
        Ok(Some(Ok(s))) => {
            if s.imported > 0 || s.adopted > 0 || s.conflicts > 0 || s.revived > 0 {
                tracing::info!(
                    "Memory reconciled: {} imported, {} adopted, {} conflicts, {} revived",
                    s.imported,
                    s.adopted,
                    s.conflicts,
                    s.revived
                );
            }
            if s.conflicts > 0 {
                tracing::warn!(
                    "Memory sync resolved {} conflict(s) by newest edit; the superseded \
                     versions are kept — inspect with `mdkb memory history <id>`.",
                    s.conflicts
                );
            }
            if s.quarantined > 0 {
                tracing::warn!(
                    "Memory sync skipped {} unreadable file(s) (merge markers, bad \
                     frontmatter, or id/filename mismatch).",
                    s.quarantined
                );
            }
        }
        Ok(Some(Err(e))) => tracing::error!("Memory sync failed: {}", e),
        Ok(None) => {} // ctx not initialized, or only the store's own writes — nothing to do
        Err(e) => tracing::error!("Memory sync task panicked: {}", e),
    }
}

/// Flush only delivered document paths. A full recovery also reconciles the
/// memory projection and subsumes a pending memory request.
async fn flush_doc_update(
    ctx: &Arc<Mutex<Option<Context>>>,
    root: &Path,
    needs_update: &mut FileUpdateRequest,
    needs_memory_sync: &mut FileUpdateRequest,
) -> bool {
    // Prune permanent per-path rejections before retaining a request on a
    // transient failure. Otherwise one escaped path poisons every later retry,
    // repeatedly reprocessing valid siblings (and scanning graph relations).
    if let FileUpdateRequest::Changed(paths) = needs_update {
        if let Ok(canonical_root) = crate::domain::canonicalize_plain(root) {
            paths.retain(|path| {
                let absolute = if path.is_absolute() {
                    path.clone()
                } else {
                    canonical_root.join(path)
                };
                let resolved = match crate::domain::canonicalize_plain(&absolute) {
                    Ok(resolved) => resolved,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => absolute.clone(),
                    Err(_) => return true, // I/O failures may recover on retry.
                };
                let keep = resolved.starts_with(&canonical_root)
                    && !absolute.components().any(|c| matches!(c, std::path::Component::ParentDir));
                if !keep {
                    tracing::debug!(path = %path.display(), "Discarding out-of-root watcher document path");
                }
                keep
            });
            if paths.is_empty() {
                *needs_update = FileUpdateRequest::Idle;
            }
        }
    }
    let request = std::mem::take(needs_update);
    let full = matches!(request, FileUpdateRequest::Full);
    let files = match &request {
        FileUpdateRequest::Idle => return false,
        FileUpdateRequest::Changed(paths) => Some(
            paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
        ),
        FileUpdateRequest::Full => None,
    };
    // Keep the scan and backfill on the same blocking task so the watcher
    // coalesces later edits, but release writer admission before inference.
    let ctx = Arc::clone(ctx);
    let task_root = root.to_path_buf();
    let outcome = tokio::task::spawn_blocking(move || {
        let root = task_root;
        let indexed = crate::core::run_mutation(&ctx, "doc reindex", |store| {
            let (result, full) = match files {
                Some(files) if !collections::list_collections(&store.conn)?.is_empty() => (
                    crate::core::indexing::handle_watcher_files_unverified(store, &root, &files)?,
                    false,
                ),
                _ => (watcher_scan(store, &root)?, true),
            };
            Ok((result, full, store.generation))
        })?;
        Some(indexed.and_then(|(mut result, full, generation)| {
            if !result.no_collections_registered {
                match crate::core::watcher_embed::backfill(&ctx, generation) {
                    Ok(count) => result.doc_embeddings_generated = count,
                    Err(error) if error.is_index_corrupt() => return Err(error),
                    Err(error) => tracing::warn!(%error, "auto-embed on watcher update failed"),
                }
            }
            Ok((result, full))
        }))
    })
    .await;
    match outcome {
        Ok(Some(Ok((result, ran_full)))) => {
            for error in &result.errors {
                tracing::warn!(root = %root.display(), %error, "Watcher document update failed; retaining batch for retry");
            }
            if result.errors.is_empty() {
                if ran_full {
                    *needs_memory_sync = FileUpdateRequest::Idle;
                }
            } else {
                *needs_update = request;
            }
            if ran_full && !full {
                // Registration disappeared between classification and the update.
                // Retry a full pass with fresh routing even if conventions recovered it.
                *needs_update = FileUpdateRequest::Full;
            }
            DOC_REINDEX_COUNT.fetch_add(1, Ordering::Relaxed);
            if result.no_collections_registered
                && result.errors.len() == 1
                && result.collections_vanished.is_empty()
            {
                *needs_update = FileUpdateRequest::Full;
                return true;
            }
            if result.added > 0 || result.updated > 0 || result.removed > 0 {
                tracing::info!(
                    "Reindexed: {} added, {} updated, {} removed",
                    result.added,
                    result.updated,
                    result.removed
                );
            }
        }
        Ok(Some(Err(error))) => {
            tracing::warn!(root = %root.display(), %error, "Doc reindex failed; retaining batch for retry");
            *needs_update = request;
        }
        Ok(None) => {
            tracing::warn!(root = %root.display(), "Doc reindex context unavailable; retaining batch for retry");
            *needs_update = request;
        }
        Err(error) => {
            tracing::warn!(root = %root.display(), %error, "Doc reindex task panicked; retaining batch for retry");
            *needs_update = request;
        }
    }
    false
}

/// Base instructions explaining what mdkb is and how to use it.
///
/// These are always included in server instructions, regardless of whether
/// memory entries exist. They tell the LLM what mdkb does and how to interact.
const BASE_INSTRUCTIONS: &str = "\
# mdkb — Project Knowledge Base

Choose a search scope by task; a zero-hit indexed result is not proof that current source lacks the text.

## Code

- Current source occurrences, including comments: `search(query, scope=\"source\")`; repeat `patterns` for OR, or set `regex=true`.
- Parsed UI values: `search(query, scope=\"literals\")`; uncertain definition names: `search(query, scope=\"symbols\")`.
- Code concepts: `search(query, scope=\"semantic-code\")`; call relationships: `code_graph(name, direction=\"calls\"|\"callers\"|\"impact\")` (not exhaustive source uses).
- Architecture/decisions: `search(query, scope=\"knowledge\")` → `get(id)`.

## Memory

- `search(query, scope=\"memory\")` — check before writing duplicates.
- `memory_write` / `memory_write_batch` — persist after solving problems.
- A rule with a when belongs in a durable decision or topic with `triggers`. Prefer a `tool` trigger for the tool about to be misused; use `prompt_contains` when the user's wording is the event. Matchers are OR alternatives.
- Judge an injected `mdkb prior [id]`: call `memory_confirm(id, outcome, session)` once. `confirmed` = true and relevant here; `refuted` = lesson wrong; `misfired` = true lesson, trigger out of context. Use the `mdkb prior session` value.
- `memory_confirm` also verifies or refutes ordinary memory entries instead of rewriting them.
- `memory_delete` — remove stale entries.

`search` returns IDs → `get(id)` for full content. For a result from another repo, call `get` with the exact `repo` shown on it.

### Reminders

Create: `memory_write(id, title, content, entry_type=\"reminder\", due_in=<seconds>)`.
A due reminder appears as `[reminder:DUE] {id}: {title}` once `due_in` elapses.

When you see one:
1. Ask if done. End your turn — do NOT delete yet.
2. Delete only on unambiguous affirmative. Ambiguous = re-ask.
3. Confirmed → `memory_delete(id)`. \"not found\" = already removed.
4. Snooze → `get(id)`, then `memory_write(id, title, <content>, entry_type=\"reminder\", due_in=<new_seconds>)`.
";

/// Select the base instructions variant based on `MDKB_INSTRUCTIONS_VARIANT` env var.
///
/// Currently only `default` exists. Unknown variants fall back to default with a warning.
/// Add new variants here for A/B testing, then validate with `e2e_search_behaviour` tests.
fn select_base_instructions() -> &'static str {
    static VARIANT: std::sync::OnceLock<&str> = std::sync::OnceLock::new();
    VARIANT.get_or_init(
        || match std::env::var("MDKB_INSTRUCTIONS_VARIANT").as_deref() {
            Ok("default") | Err(_) => BASE_INSTRUCTIONS,
            Ok(variant) => {
                tracing::warn!(
                    variant,
                    "Unknown MDKB_INSTRUCTIONS_VARIANT, falling back to default"
                );
                BASE_INSTRUCTIONS
            }
        },
    )
}

/// Build server instructions combining base instructions with memory index.
///
/// Always includes base instructions explaining what mdkb is.
/// Appends memory warmup index when memory entries exist.
fn build_server_instructions(index: &[String]) -> String {
    let mut instructions = select_base_instructions().to_string();

    if !index.is_empty() {
        instructions.push_str("\n## Available Memories\n\n");
        for entry in index {
            instructions.push_str(entry);
            instructions.push('\n');
        }
        instructions.push_str("\nUse `get(id)` to retrieve full content.\n");
    }

    instructions
}

/// Load server instructions with optional memory warmup from database.
///
/// Always returns base instructions explaining what mdkb is.
/// If the database exists and has memory entries, appends the memory index.
fn load_server_instructions(root: &std::path::Path, limit: usize) -> String {
    // Try to load memory entries from existing database
    let memory_index = Context::open(root)
        .ok()
        .and_then(|ctx| memory::get_warmup_index(&ctx.conn, limit).ok())
        .unwrap_or_default();

    if !memory_index.is_empty() {
        tracing::info!("Memory warmup: {} entries", memory_index.len());
    }

    let instructions = build_server_instructions(&memory_index);
    let tokens = count_tokens(&instructions);
    tracing::info!("Server instructions: ~{} tokens", tokens);
    instructions
}

/// The tool names this server advertises to a client.
///
/// Read from the generated tool router rather than a list maintained by hand,
/// so `tests/surface_parity.rs` compares the MCP surface against the CLI one
/// using what the server actually publishes. A hand-written list would drift
/// from the router and the parity check would then be asserting agreement
/// between two pieces of prose (story 024-0c7e).
pub fn advertised_tool_names() -> Vec<String> {
    McpServer::tool_router()
        .list_all()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect()
}

/// The MCP-tool-to-CLI-command map, rendered for the server instructions.
///
/// An agent holding an MCP tool name has no way to discover the CLI spelling
/// without leaving MCP — `memory_write` and `mdkb memory add` are the same
/// capability under two names, and nothing said so (story 024-0c7e). Included in
/// the instructions because that is the one place an MCP client always reads.
///
/// Deliberately compact: only the pairs, and only the notes that state a real
/// difference. Every token here is charged on every turn of every conversation,
/// so a pair whose two names already imply each other earns none.
pub fn surface_instructions() -> String {
    let mut out = String::from("Equivalent CLI commands (same capability, different name):\n");
    for e in crate::core::surface::SURFACE_MAP {
        let Some(cli) = e.cli_command else { continue };
        out.push_str(&format!("  {} = mdkb {}\n", e.mcp_tool, cli));
    }
    out.push_str("Full inventory with the differences that matter: `mdkb cheatsheet` (section MCP <-> CLI).\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::dispatch::{
        disambiguation_error, format_search_results, ood_hint, relative_time_ago,
    };

    /// Daemon config whitelisting the system temp dir, so global-mode tests that
    /// open repos under a `TempDir` (outside home) pass the default-deny
    /// whitelist (SEC-3, story 070). These tests exercise global routing, not the
    /// whitelist — which has dedicated tests in `daemon::config`.
    fn global_test_config() -> crate::daemon::config::DaemonConfig {
        crate::daemon::config::DaemonConfig {
            whitelist_dirs: vec![std::env::temp_dir().to_string_lossy().to_string()],
            ..crate::daemon::config::DaemonConfig::default()
        }
    }

    // --- OOD detection tests ---

    /// Catches missing empty/low-confidence hints and spurious hints for good results.
    #[test]
    fn ood_hint_preserves_result_count_and_score_cases() {
        for (case, count, score, expected) in [
            ("empty", 0, None, Some("No results")),
            ("empty with high score", 0, Some(0.9), Some("No results")),
            ("low score", 3, Some(0.1), Some("Low-confidence")),
            ("below threshold", 1, Some(0.29), Some("Low-confidence")),
            ("above threshold", 3, Some(0.5), None),
            ("good results", 5, Some(0.85), None),
            ("unscored results", 2, None, None),
        ] {
            let hint = ood_hint("rust async runtime", count, score);
            match expected {
                Some(fragment) => assert!(
                    hint.is_some_and(|text| text.contains(fragment)),
                    "{case}: expected {fragment:?}, got {hint:?}"
                ),
                None => assert!(hint.is_none(), "{case}: unexpected hint {hint:?}"),
            }
        }
    }

    /// An empty query returns no rows by contract (issue #9), so it reaches the
    /// zero-results branch — where the standard advice is actively wrong: it
    /// tells the caller to reach for Grep over a query it never supplied.
    #[test]
    fn an_empty_query_is_named_as_such_instead_of_being_blamed_on_semantic_search() {
        for query in ["", "   ", "\t\n"] {
            let hint = ood_hint(query, 0, None).expect("an empty query must be reported");
            assert!(
                hint.contains("query is empty"),
                "expected the empty-query hint for {query:?}, got: {hint}"
            );
            assert!(
                !hint.contains("Grep"),
                "an empty query must not be blamed on literal-string matching: {hint}"
            );
        }
    }

    #[test]
    fn disambiguation_error_truncates_multibyte_signature_without_panic() {
        use crate::code::symbol::Symbol;
        use crate::code::types::{FileId, Range, SymbolId, SymbolKind};

        // Signature whose byte 57 lands inside a multi-byte char: raw `&s[..57]`
        // slicing would panic here. Prefix pads past the 60-byte truncation
        // threshold so truncation actually engages on the multi-byte tail.
        let sig = format!("fn f(x: {}) -> ()", "パラメータ".repeat(8));
        assert!(
            !sig.is_char_boundary(57),
            "test setup: byte 57 must split a char"
        );

        let sym = Symbol::new(
            SymbolId::new(1).unwrap(),
            "f",
            SymbolKind::Function,
            FileId::new(1).unwrap(),
            Range::new(1, 0, 1, 0),
        )
        .with_signature(sig);

        // Must not panic; the truncated signature is char-boundary safe.
        let err = disambiguation_error("f", std::slice::from_ref(&sym));
        assert!(err.message.contains("Multiple symbols match 'f'"));
    }

    #[test]
    fn test_format_search_results_empty() {
        let results: Vec<SearchResult> = vec![];
        let output = format_search_results(&results, 10);
        assert!(
            output.starts_with("No matching documents"),
            "Should start with 'No matching documents', got: {}",
            output
        );
    }

    #[test]
    fn test_format_search_results_no_collection_prefix() {
        let results = vec![SearchResult {
            id: 1,
            collection: "docs".to_string(),
            path: "readme.md".to_string(),
            title: Some("README".to_string()),
            score: -5.5,
            snippets: vec!["...matching text...".to_string()],
            status: None,
            superseded_by: None,
            source: None,
            read_only: false,
            repo_root: None,
        }];
        let output = format_search_results(&results, 10);
        assert!(
            output.contains("[1] readme.md"),
            "Should show path without collection prefix, got: {output}"
        );
        assert!(
            !output.contains("docs:"),
            "Should not contain collection prefix, got: {output}"
        );
        assert!(output.contains("README"));
    }

    #[test]
    fn test_format_search_results_get_hint() {
        let results = vec![
            SearchResult {
                id: 10,
                collection: "docs".to_string(),
                path: "auth.md".to_string(),
                title: Some("Auth Guide".to_string()),
                score: 0.85,
                snippets: vec![],
                status: None,
                superseded_by: None,
                source: None,
                read_only: false,
                repo_root: None,
            },
            SearchResult {
                id: 20,
                collection: "wiki".to_string(),
                path: "security.md".to_string(),
                title: Some("Security".to_string()),
                score: 0.70,
                snippets: vec![],
                status: None,
                superseded_by: None,
                source: None,
                read_only: false,
                repo_root: None,
            },
        ];
        let output = format_search_results(&results, 10);
        assert!(
            output.contains("get(\"10\")"),
            "Should hint single get, got: {output}"
        );
        assert!(
            output.contains("get(\"10,20\")"),
            "Should hint batch get, got: {output}"
        );
    }

    #[test]
    fn test_format_cross_repo_results_get_hint_uses_exact_root() {
        let results = vec![SearchResult {
            id: 10,
            collection: "docs".to_string(),
            path: "auth.md".to_string(),
            title: Some("Auth Guide".to_string()),
            score: 0.85,
            snippets: vec![],
            status: None,
            superseded_by: None,
            source: None,
            read_only: false,
            repo_root: Some("/repos/example".to_string()),
        }];

        let output = format_search_results(&results, 10);
        assert!(
            output.contains("get(\"10\", root=\"/repos/example\")"),
            "Should include the exact repo in the get hint, got: {output}"
        );
        assert!(
            output.contains("root=\"*\" is search-only"),
            "Should explain wildcard scope, got: {output}"
        );
    }

    #[test]
    fn test_format_cross_repo_memory_hint_uses_slug_and_exact_root() {
        let results = vec![SearchResult {
            id: 0,
            collection: "memory".to_string(),
            path: "parity-backlog-checkpoint-2026-07-23".to_string(),
            title: Some("Parity backlog checkpoint".to_string()),
            score: 1.0,
            snippets: vec![],
            status: None,
            superseded_by: None,
            source: None,
            read_only: false,
            repo_root: Some("/repos/example".to_string()),
        }];

        let output = format_search_results(&results, 10);
        assert!(
            output
                .contains("get(\"parity-backlog-checkpoint-2026-07-23\", root=\"/repos/example\")"),
            "Should use the memory slug and exact repo, got: {output}"
        );
        assert!(
            !output.contains("get(\"0\""),
            "Should not expose the synthetic aggregation ID, got: {output}"
        );
    }

    #[test]
    fn test_format_search_results_filters_zero_score() {
        let results = vec![
            SearchResult {
                id: 1,
                collection: "docs".to_string(),
                path: "good.md".to_string(),
                title: Some("Good".to_string()),
                score: 0.85,
                snippets: vec![],
                status: None,
                superseded_by: None,
                source: None,
                read_only: false,
                repo_root: None,
            },
            SearchResult {
                id: 2,
                collection: "docs".to_string(),
                path: "zero.md".to_string(),
                title: Some("Zero".to_string()),
                score: 0.00,
                snippets: vec![],
                status: None,
                superseded_by: None,
                source: None,
                read_only: false,
                repo_root: None,
            },
        ];
        let output = format_search_results(&results, 10);
        assert!(
            output.contains("good.md"),
            "Should include result with positive score"
        );
        assert!(
            !output.contains("zero.md"),
            "Should filter out result with score 0.00, got: {output}"
        );
    }

    #[test]
    fn test_build_server_instructions_empty_index_has_base() {
        let index: Vec<String> = vec![];
        let result = build_server_instructions(&index);

        // Base instructions always present
        assert!(result.contains("mdkb"));
        assert!(result.contains("# mdkb"));
        assert!(result.contains("search"));
        assert!(!result.contains("## Available Memories"));
    }

    #[test]
    fn test_build_server_instructions_with_entries() {
        let index = vec![
            "auth-oauth2: OAuth2 PKCE implementation #auth #security".to_string(),
            "bug-null-email: Null email panic fix #bug #users".to_string(),
        ];
        let result = build_server_instructions(&index);

        // Check base instructions present
        assert!(result.contains("# mdkb"));
        assert!(result.contains("memory_write"));
        assert!(result.contains("search(query, scope=\"source\")"));

        // Check entries included
        assert!(result.contains("Available Memories"));
        assert!(result.contains("auth-oauth2: OAuth2 PKCE implementation #auth #security"));
        assert!(result.contains("bug-null-email: Null email panic fix #bug #users"));
    }

    #[test]
    fn test_build_server_instructions_token_budget() {
        // 50 entries should be around 1.5K tokens
        let mut index = Vec::new();
        for i in 0..50 {
            index.push(format!(
                "entry-{i}: Some title for entry number {i} #tag1 #tag2"
            ));
        }
        let result = build_server_instructions(&index);
        let tokens = count_tokens(&result);

        // Should be under 2K tokens for 50 entries
        assert!(
            tokens < 2000,
            "Warmup exceeds token budget: {} tokens",
            tokens
        );
    }

    #[test]
    fn test_base_instructions_token_budget() {
        // Base instructions are sent on every MCP session — guard against prose bloat.
        let result = build_server_instructions(&[]);
        let tokens = count_tokens(&result);
        assert!(
            tokens < 600,
            "BASE_INSTRUCTIONS exceeds 600-token budget: {} tokens",
            tokens
        );
    }

    /// Criterion 9 (story 126-5dab), narrowed by story 218-78c8. The `root`
    /// grammar is charged on every request when it lives in a tool schema and
    /// on every session when it lives in the instructions. It lives in
    /// `mdkb cheatsheet`; the one exception is `search`, whose `root` carries a
    /// single sentence, because a model that never ran the cheatsheet cannot
    /// guess that `root` takes a repo name.
    ///
    /// Narrow on purpose: no other `root` PROPERTY may carry a description, and
    /// no description anywhere may teach the `root=` selector syntax. "Relative
    /// file path from repo root" describes `path`, not `root`, and stays.
    #[test]
    fn only_search_describes_root_and_no_schema_teaches_the_selector_syntax() {
        let tools = McpServer::tool_router().list_all();
        let mut documented = Vec::new();
        let mut grammar = Vec::new();

        for tool in &tools {
            let schema = serde_json::to_value(&tool.input_schema).expect("schema serializes");
            if tool.name != "search" && schema.pointer("/properties/root/description").is_some() {
                documented.push(tool.name.to_string());
            }
            if serde_json::to_string(&schema)
                .expect("schema serializes")
                .contains("root=")
            {
                grammar.push(tool.name.to_string());
            }
        }

        assert!(
            documented.is_empty(),
            "these tools describe `root` in their schema, which is charged on every \
             request: {documented:?}. The grammar belongs in `mdkb cheatsheet`."
        );
        assert!(
            grammar.is_empty(),
            "these tool schemas teach the root selector syntax: {grammar:?}"
        );

        let instructions = build_server_instructions(&[]);
        assert!(
            !instructions.contains("root="),
            "the server instructions teach the root selector syntax; \
             it belongs in `mdkb cheatsheet`:\n{instructions}"
        );
    }

    /// Catches: `search.root` shipping undocumented (a model that never ran the
    /// cheatsheet does not know `root` takes a name), and a description that
    /// grows into a paragraph charged on every request.
    #[test]
    fn search_root_has_a_one_sentence_description_naming_the_three_forms() {
        let tools = McpServer::tool_router().list_all();
        let search = tools.iter().find(|t| t.name == "search").expect("search");
        let schema = serde_json::to_value(&search.input_schema).expect("schema serializes");
        let description = schema
            .pointer("/properties/root/description")
            .and_then(|d| d.as_str())
            .expect("search.root has a description");

        assert!(
            description.len() < 160,
            "{} chars: {description}",
            description.len()
        );
        assert!(description.contains("name"), "{description}");
        assert!(description.contains("absolute path"), "{description}");
        assert!(description.contains("\"*\""), "{description}");
        // One sentence: the only full stop is the last character.
        let body = description.trim_end_matches('.');
        assert!(
            !body.contains(". "),
            "more than one sentence: {description}"
        );
    }

    /// `tools/list` is re-sent on every API request of a session — 283 requests
    /// against 22 user messages in one measured session — so it is charged far
    /// more often than the instructions that `test_base_instructions_token_budget`
    /// guards, and it is the larger half of the always-on payload. The ceiling
    /// sits just above the measured size: it catches growth, it does not demand
    /// a cut.
    ///
    /// Measured 2026-09-20: 3880 tokens over 12 tools, then 3680 once story
    /// 126-5dab moved the `root` grammar out of 13 field descriptions and into
    /// `mdkb cheatsheet`. A richer grammar must not cost more on every request,
    /// so the ceiling came DOWN with the payload. Story 220-711b added the 13th
    /// tool, `repos` (Boss decision 2026-10-02: AI Chat reaches mdkb over MCP
    /// only), and the ceiling rose by that one schema.
    #[test]
    fn tools_list_payload_token_budget() {
        const BUDGET: usize = 3820;

        let tools = McpServer::tool_router().list_all();
        let payload = serde_json::to_string(&tools).expect("tools serialize");
        let tokens = count_tokens(&payload);
        assert!(
            tokens <= BUDGET,
            "tools/list payload exceeds its {BUDGET}-token budget: {tokens} tokens. \
             Every tool description and field schema is charged on every request — \
             cut one before raising this number."
        );
    }

    #[test]
    fn every_advertised_tool_has_complete_annotations() {
        let tools = McpServer::tool_router().list_all();
        assert_eq!(
            tools.len(),
            13,
            "the annotation audit must cover every tool"
        );
        let read_only = [
            "search",
            "get",
            "status",
            "memory_list",
            "code_graph",
            "graph",
            "usage",
            "repos",
        ];

        for tool in &tools {
            let annotations = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{} has no annotations", tool.name));
            assert!(
                annotations.read_only_hint.is_some(),
                "{}: readOnlyHint",
                tool.name
            );
            assert!(
                annotations.destructive_hint.is_some(),
                "{}: destructiveHint",
                tool.name
            );
            assert!(
                annotations.idempotent_hint.is_some(),
                "{}: idempotentHint",
                tool.name
            );
            assert!(
                annotations.open_world_hint.is_some(),
                "{}: openWorldHint",
                tool.name
            );
            assert_eq!(
                annotations.read_only_hint,
                Some(read_only.contains(&tool.name.as_ref())),
                "{} has the wrong readOnlyHint",
                tool.name
            );
        }
    }

    #[test]
    fn tool_descriptions_cover_their_closed_input_sets() {
        let tools = McpServer::tool_router().list_all();
        let memory_write = tools
            .iter()
            .find(|tool| tool.name == "memory_write")
            .expect("memory_write is advertised");
        let memory_description = memory_write.description.as_deref().unwrap_or_default();
        for entry_type in crate::store::memory::EntryType::ALL {
            assert!(
                memory_description.contains(entry_type.as_str()),
                "memory_write omits entry type {}",
                entry_type.as_str()
            );
        }

        let search = tools
            .iter()
            .find(|tool| tool.name == "search")
            .expect("search is advertised");
        let search_description = search.description.as_deref().unwrap_or_default();
        for scope in crate::mcp::tools::SearchScope::ALL {
            assert!(
                search_description.contains(scope.as_str()),
                "search omits scope {}",
                scope.as_str()
            );
        }
    }

    #[test]
    fn test_base_instructions_contains_reminder_protocol() {
        // Guard against accidental removal of the Reminders confirmation flow.
        // If someone deletes the Reminders section, this fails fast.
        let result = build_server_instructions(&[]);
        assert!(
            result.contains("[reminder:DUE]"),
            "Reminder format marker missing from instructions"
        );
        assert!(
            result.contains("### Reminders"),
            "Reminders section heading missing"
        );
        assert!(
            result.contains("memory_delete"),
            "Reminder deletion step missing"
        );
        assert!(
            result.contains("get(id)"),
            "Snooze must instruct to fetch content via get(id) before rewrite"
        );
        // Numbered confirmation-flow steps (1. through 4.)
        for step in ["1.", "2.", "3.", "4."] {
            assert!(
                result.contains(step),
                "Reminder flow step `{}` missing",
                step
            );
        }
    }

    /// Regression test for deadlock in MCP tool handlers.
    ///
    /// The MCP server was previously deadlocking because tool handlers held
    /// the ctx Mutex lock while calling record_persistent_call(), which also
    /// tried to acquire the same lock. tokio::Mutex is not reentrant, so this
    /// caused a deadlock.
    ///
    /// This test verifies that calling tools multiple times in succession
    /// completes within a reasonable timeout (doesn't deadlock).
    #[tokio::test]
    async fn test_mcp_tools_no_deadlock() {
        use rmcp::model::EmptyObject;
        use std::time::Duration;

        // Create temp directory and initialize mdkb
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");

        // Create and initialize MCP server
        let server = McpServer::new(root);

        // Call status multiple times - this would deadlock before the fix
        // because status() calls ensure_context() and record_persistent_call(),
        // both of which acquire the ctx lock.
        let timeout_duration = Duration::from_secs(5);

        for i in 0..3 {
            let result =
                tokio::time::timeout(timeout_duration, server.status(Parameters(EmptyObject {})))
                    .await;

            match result {
                Ok(Ok(_)) => {} // Success
                Ok(Err(e)) => panic!("Tool call {} failed with error: {:?}", i, e),
                Err(error) => panic!(
                    "Tool call {} timed out after {:?} - likely deadlock: {error}",
                    i, timeout_duration,
                ),
            }
        }
    }

    /// Test that the MCP server auto-initializes when .mdkb/ doesn't exist.
    #[tokio::test]
    async fn test_mcp_auto_init_on_first_tool_call() {
        use rmcp::model::EmptyObject;

        // Create temp directory WITHOUT running mdkb init
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();

        // Verify .mdkb/ does not exist
        assert!(!root.join(".mdkb").exists());

        // Create server pointing at uninitialized directory
        let server = McpServer::new(root.clone());

        // First tool call should auto-initialize and succeed
        let result = server.status(Parameters(EmptyObject {})).await;
        assert!(
            result.is_ok(),
            "status() should auto-init and succeed, got: {:?}",
            result.err()
        );

        // Verify .mdkb/ was created
        assert!(
            root.join(".mdkb").exists(),
            ".mdkb/ should have been created"
        );
        assert!(
            root.join(".mdkb/index.sqlite").exists(),
            "database should exist"
        );
        assert!(
            root.join(".mdkb/config.toml").exists(),
            "config should exist"
        );
    }

    #[test]
    fn test_build_server_instructions_contains_base_instructions() {
        // Even with no memories, instructions should explain what mdkb is
        let index: Vec<String> = vec![];
        let result = build_server_instructions(&index);

        // Must contain base instructions explaining mdkb purpose
        assert!(result.contains("mdkb"), "Should mention mdkb");
        assert!(result.contains("# mdkb"), "Should explain what mdkb is");
        assert!(
            result.contains("search(query, scope=\"source\")"),
            "Should mention search tool"
        );
        assert!(
            result.contains("memory_write"),
            "Should mention memory tools"
        );
        // memory_list is discoverable via tool schema; no need to mention in instructions
    }

    #[test]
    fn test_build_server_instructions_includes_memory_when_present() {
        let index = vec!["auth-flow: OAuth2 implementation #auth".to_string()];
        let result = build_server_instructions(&index);

        // Should contain both base instructions and memory
        assert!(result.contains("# mdkb"), "Should have base instructions");
        assert!(
            result.contains("auth-flow"),
            "Should include memory entries"
        );
    }

    /// Test that multiple different tool calls don't deadlock.
    #[tokio::test]
    async fn test_mcp_multiple_tools_no_deadlock() {
        use rmcp::model::EmptyObject;
        use std::time::Duration;

        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");

        let server = McpServer::new(root);
        let timeout_duration = Duration::from_secs(5);

        // Call status tool multiple times to verify no deadlock
        let tools_to_test = ["status", "status", "status"];

        for (i, tool_name) in tools_to_test.iter().enumerate() {
            let result = match *tool_name {
                "status" => tokio::time::timeout(
                    timeout_duration,
                    server.status(Parameters(EmptyObject {})),
                )
                .await
                .map(|r| r.map(|_| ())),
                _ => unreachable!(),
            };

            match result {
                Ok(Ok(())) => {} // Success
                Ok(Err(e)) => panic!("Tool {} ({}) failed: {:?}", tool_name, i, e),
                Err(error) => panic!(
                    "Tool {} ({}) timed out - likely deadlock: {error}",
                    tool_name, i
                ),
            }
        }
    }

    /// Extract text from the first Content item in a CallToolResult.
    fn extract_text(result: &CallToolResult) -> &str {
        result
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.as_str())
            .expect("Expected text content")
    }

    /// Test memory_delete tool deletes a memory entry.
    #[tokio::test]
    async fn test_mcp_memory_delete() {
        use std::time::Duration;

        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");

        let server = McpServer::new(root);

        // First write a memory entry
        server
            .memory_write(Parameters(MemoryWriteParams {
                triggers: None,
                id: "test-delete-me".to_string(),
                title: "Deletable entry".to_string(),
                content: "This will be deleted.".to_string(),
                source_file: None,
                entry_type: "topic".to_string(),
                tags: vec![],
                source_type: Some("user_statement".to_string()),
                ttl: None,
                due_in: None,
                relates: vec![],
                agent: None,
                on_conflict: None,
                root: None,
                dry_run: false,
            }))
            .await
            .expect("Failed to write memory entry");

        // Delete it
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            server.memory_delete(Parameters(MemoryDeleteParams {
                id: "test-delete-me".to_string(),
                root: None,
                dry_run: false,
            })),
        )
        .await;

        match result {
            Ok(Ok(r)) => {
                let text = extract_text(&r);
                assert!(
                    text.contains("Deleted memory entry 'test-delete-me'"),
                    "Got: {}",
                    text
                );
            }
            Ok(Err(e)) => panic!("memory_delete failed: {:?}", e),
            Err(error) => panic!("memory_delete timed out - likely deadlock: {error}"),
        }

        // Verify it's gone - get should return not found
        let get_result = server
            .get(Parameters(GetParams {
                id: "test-delete-me".to_string(),
                lines: None,
                format: None,
                root: None,
            }))
            .await;
        assert!(
            get_result.is_err(),
            "get should fail for deleted memory entry"
        );

        // Deleting nonexistent entry should report not found
        let result = server
            .memory_delete(Parameters(MemoryDeleteParams {
                id: "nonexistent".to_string(),
                root: None,
                dry_run: false,
            }))
            .await
            .expect("Should not error");
        let text = extract_text(&result);
        assert!(text.contains("not found"), "Got: {}", text);
    }

    /// Regression test: new tools don't deadlock when called sequentially.
    #[tokio::test]
    async fn test_mcp_new_tools_no_deadlock() {
        use rmcp::model::EmptyObject;
        use std::time::Duration;

        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");

        let server = McpServer::new(root);
        let timeout = Duration::from_secs(5);

        // Sequence: status -> memory_write -> memory_delete -> status
        tokio::time::timeout(timeout, server.status(Parameters(EmptyObject {})))
            .await
            .expect("timeout")
            .expect("status failed");

        tokio::time::timeout(
            timeout,
            server.memory_write(Parameters(MemoryWriteParams {
                triggers: None,
                id: "deadlock-test".to_string(),
                title: "Test".to_string(),
                content: "Content".to_string(),
                source_file: None,
                entry_type: "topic".to_string(),
                tags: vec![],
                source_type: Some("user_statement".to_string()),
                ttl: None,
                due_in: None,
                relates: vec![],
                agent: None,
                on_conflict: None,
                root: None,
                dry_run: false,
            })),
        )
        .await
        .expect("timeout")
        .expect("memory_write failed");

        tokio::time::timeout(
            timeout,
            server.memory_delete(Parameters(MemoryDeleteParams {
                id: "deadlock-test".to_string(),
                root: None,
                dry_run: false,
            })),
        )
        .await
        .expect("timeout")
        .expect("memory_delete failed");

        tokio::time::timeout(timeout, server.status(Parameters(EmptyObject {})))
            .await
            .expect("timeout")
            .expect("status failed");
    }

    /// Extract the error message from a failed MCP tool result.
    fn extract_error_msg(result: Result<CallToolResult, McpError>) -> String {
        match result {
            Err(e) => e.message.into_owned(),
            Ok(r) => panic!("Expected error, got success: {}", extract_text(&r)),
        }
    }

    // --- Error message tests ---
    //
    // Verify that error messages are concise and contain the relevant ID.

    #[tokio::test]
    async fn test_get_not_found_error() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let result = server
            .get(Parameters(GetParams {
                id: "nonexistent".to_string(),
                lines: None,
                format: None,
                root: None,
            }))
            .await;

        let msg = extract_error_msg(result);
        assert!(
            msg.contains("Not found"),
            "Error should indicate not found, got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn test_get_numeric_id_not_found_error() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let result = server
            .get(Parameters(GetParams {
                id: "999999".to_string(),
                lines: None,
                format: None,
                root: None,
            }))
            .await;

        let msg = extract_error_msg(result);
        assert!(
            msg.contains("Not found"),
            "Error should indicate not found, got: {}",
            msg
        );
    }

    #[tokio::test]
    async fn test_search_no_results() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let result = server
            .search(Parameters(SearchParams {
                patterns: None,
                path: None,
                regex: false,
                ignore_case: false,
                contract: None,
                query: "zzzznonexistentquery99999".to_string(),
                limit: 10,
                collection: None,
                include_superseded: false,
                scope: None,
                kind: None,
                file: None,
                min_confidence: None,
                since: None,
                threshold: None,
                root: None,
            }))
            .await
            .expect("search should not error");

        let text = extract_text(&result);
        assert!(
            text.contains("No results"),
            "Should indicate no results with Grep hint (OOD), got: {}",
            text
        );
    }

    #[tokio::test]
    async fn test_get_glob_no_results() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let result = server
            .get(Parameters(GetParams {
                id: "nonexistent/**/*.md".to_string(),
                lines: None,
                format: None,
                root: None,
            }))
            .await
            .expect("get with glob should not error");

        let text = extract_text(&result);
        assert!(
            text.contains("No documents"),
            "Should indicate no documents, got: {}",
            text
        );
    }

    #[tokio::test]
    async fn test_search_memory_scope_no_results() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let result = server
            .search(Parameters(SearchParams {
                patterns: None,
                path: None,
                regex: false,
                ignore_case: false,
                contract: None,
                query: "zzzznonexistentquery99999".to_string(),
                limit: 10,
                collection: None,
                include_superseded: false,
                scope: Some("memory".to_string()),
                kind: None,
                file: None,
                min_confidence: None,
                since: None,
                threshold: None,
                root: None,
            }))
            .await
            .expect("search with memory scope should not error");

        let text = extract_text(&result);
        assert!(
            text.contains("No matching memory entries"),
            "Should indicate no memory entries, got: {}",
            text
        );
    }

    #[tokio::test]
    async fn test_memory_delete_not_found_has_hint() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let result = server
            .memory_delete(Parameters(MemoryDeleteParams {
                id: "nonexistent-entry".to_string(),
                root: None,
                dry_run: false,
            }))
            .await
            .expect("memory_delete should not error");

        let text = extract_text(&result);
        assert!(
            text.contains("not found"),
            "Should indicate entry not found, got: {}",
            text
        );
    }

    #[tokio::test]
    async fn test_memory_list_empty() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let result = server
            .memory_list(Parameters(MemoryListParams {
                limit: 20,
                sort: "recent".to_string(),
                root: None,
            }))
            .await
            .expect("memory_list should not error");

        let text = extract_text(&result);
        assert!(
            text.contains("No memory entries"),
            "Should indicate no entries, got: {}",
            text
        );
    }

    #[tokio::test]
    async fn test_memory_list_with_entries() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        // Write two entries
        server
            .memory_write(Parameters(MemoryWriteParams {
                triggers: None,
                id: "test-a".to_string(),
                title: "Test A".to_string(),
                content: "Content A".to_string(),
                source_file: None,
                entry_type: "topic".to_string(),
                tags: vec!["tag1".to_string()],
                source_type: Some("user_statement".to_string()),
                ttl: None,
                due_in: None,
                relates: vec![],
                agent: None,
                on_conflict: None,
                root: None,
                dry_run: false,
            }))
            .await
            .expect("write A");

        server
            .memory_write(Parameters(MemoryWriteParams {
                triggers: None,
                id: "test-b".to_string(),
                title: "Test B".to_string(),
                content: "Content B".to_string(),
                source_file: None,
                entry_type: "problem".to_string(),
                tags: vec![],
                source_type: Some("user_statement".to_string()),
                ttl: None,
                due_in: None,
                relates: vec![],
                agent: None,
                on_conflict: None,
                root: None,
                dry_run: false,
            }))
            .await
            .expect("write B");

        let result = server
            .memory_list(Parameters(MemoryListParams {
                limit: 20,
                sort: "newest".to_string(),
                root: None,
            }))
            .await
            .expect("memory_list should not error");

        let text = extract_text(&result);
        assert!(
            text.contains("test-a"),
            "Should contain test-a, got: {}",
            text
        );
        assert!(
            text.contains("test-b"),
            "Should contain test-b, got: {}",
            text
        );
        assert!(
            text.contains("Found 2"),
            "Should indicate 2 entries, got: {}",
            text
        );
    }

    /// The rmcp route and the hook-socket route must cap `limit` in the same
    /// place. Before story 068-db06 only `dispatch_call` clamped to 200 and
    /// this route returned every row.
    #[tokio::test]
    async fn test_memory_list_clamps_limit_to_200_entries() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        {
            let ctx = Context::open(&root).expect("open store");
            let now = chrono::Utc::now().timestamp();
            for i in 0..201 {
                let entry = memory::MemoryEntry {
                    triggers: Vec::new(),
                    id: format!("bulk-{i}"),
                    title: format!("Bulk {i}"),
                    content: format!("Entry number {i}."),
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
                };
                memory::add_entry(&ctx.conn, &entry).expect("seed entry");
            }
        }
        let server = McpServer::new(root);

        let result = server
            .memory_list(Parameters(MemoryListParams {
                limit: 100_000,
                sort: "newest".to_string(),
                root: None,
            }))
            .await
            .expect("memory_list should not error");

        let text = extract_text(&result);
        assert!(
            text.starts_with("Found 200 memory entries"),
            "the limit must be clamped to 200 on this route too, got: {}",
            text.lines().next().unwrap_or_default()
        );
    }

    #[tokio::test]
    async fn test_memory_list_invalid_sort() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let result = server
            .memory_list(Parameters(MemoryListParams {
                limit: 20,
                sort: "invalid".to_string(),
                root: None,
            }))
            .await;

        assert!(result.is_err(), "Should error on invalid sort");
    }

    // --- Code intelligence tool tests ---

    mod code_intel_tests {
        use super::*;
        use std::time::Duration;

        /// Create a temp directory with Rust source files and a pre-populated code index.
        /// Returns (temp_dir, McpServer) where the server is ready to use.
        fn setup_indexed_server() -> (tempfile::TempDir, McpServer) {
            let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
            let root = temp_dir.path().to_path_buf();

            // Initialize mdkb
            crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");

            // Create source files
            let src_dir = root.join("src");
            std::fs::create_dir_all(&src_dir).unwrap();

            std::fs::write(
                src_dir.join("main.rs"),
                r#"
/// Entry point for the application.
fn main() {
    let result = process_data("hello");
    println!("{}", result);
}

/// Process input data and return a formatted string.
fn process_data(input: &str) -> String {
    let validated = validate(input);
    format!("processed: {}", validated)
}

/// Validate input data.
fn validate(input: &str) -> &str {
    input.trim()
}
"#,
            )
            .unwrap();

            std::fs::write(
                src_dir.join("lib.rs"),
                r#"
/// A helper struct for data operations.
pub struct DataHelper {
    pub name: String,
}

impl DataHelper {
    /// Create a new DataHelper.
    pub fn new(name: &str) -> Self {
        Self { name: name.to_string() }
    }

    /// Transform the data.
    pub fn transform(&self) -> String {
        format!("transformed: {}", self.name)
    }
}

/// Top-level utility function.
pub fn utility() -> i32 {
    42
}
"#,
            )
            .unwrap();

            // Create a JS file with top-level calls (CommonJS hook pattern)
            std::fs::write(
                src_dir.join("hook.js"),
                r#"
const { validate } = require('./lib/utils');

function processHook(data) {
    return validate(data);
}

if (require.main === module) {
    processHook('test');
    validate('direct');
}
"#,
            )
            .unwrap();

            // Create/reuse code index (init auto-bootstraps it)
            let index_path = root.join(".mdkb/code.sqlite");
            let mut facade =
                IndexFacade::open_or_create(&index_path).expect("Failed to open code index");
            facade
                .index_directory(&src_dir)
                .expect("Failed to index source files");

            let server = McpServer::new(root);
            (temp_dir, server)
        }

        #[tokio::test]
        async fn test_search_symbols_scope() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            let result = tokio::time::timeout(
                timeout,
                server.search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "main".to_string(),
                    limit: 10,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: None,
                    file: None,
                    min_confidence: None,
                    since: None,
                    threshold: None,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("search scope=symbols failed");

            let text = extract_text(&result);
            assert!(text.contains("main"), "Should find main: {}", text);
            assert!(text.contains("sym#"), "Should include symbol ID: {}", text);
        }

        #[tokio::test]
        async fn test_search_symbols_not_found() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            let result = tokio::time::timeout(
                timeout,
                server.search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "nonexistent_symbol_xyz".to_string(),
                    limit: 10,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: None,
                    file: None,
                    min_confidence: None,
                    since: None,
                    threshold: None,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("search scope=symbols failed");

            let text = extract_text(&result);
            assert!(text.contains("0 matches"), "Got: {}", text);
        }

        #[tokio::test]
        async fn test_search_symbols_with_kind_filter() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            let result = tokio::time::timeout(
                timeout,
                server.search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "DataHelper".to_string(),
                    limit: 10,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: Some("struct".to_string()),
                    file: None,
                    min_confidence: None,
                    since: None,
                    threshold: None,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("search scope=symbols kind=struct failed");

            let text = extract_text(&result);
            assert!(
                text.contains("DataHelper"),
                "Should find DataHelper: {}",
                text
            );
            assert!(text.contains("Struct"), "Should be a struct: {}", text);
        }

        #[tokio::test]
        async fn test_search_symbols_with_file_filter() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            let result = tokio::time::timeout(
                timeout,
                server.search(Parameters(SearchParams {
                    patterns: None,
                    path: Some("lib.rs".to_string()),
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "utility".to_string(),
                    limit: 10,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: None,
                    file: None,
                    threshold: None,
                    root: None,
                    min_confidence: None,
                    since: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("search scope=symbols path=lib.rs failed");

            let text = extract_text(&result);
            assert!(text.contains("utility"), "Should find utility: {}", text);
            assert!(text.contains("lib.rs"), "Should be in lib.rs: {}", text);
        }

        /// Catches: the removed `file` parameter being silently ignored, which
        /// would return unfiltered symbols to a caller that asked for a filter.
        #[tokio::test]
        async fn test_search_file_parameter_names_its_replacement() {
            let (_dir, server) = setup_indexed_server();
            let error = server
                .search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "utility".to_string(),
                    limit: 10,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: None,
                    file: Some("lib.rs".to_string()),
                    threshold: None,
                    root: None,
                    min_confidence: None,
                    since: None,
                }))
                .await
                .expect_err("file must be refused");
            assert!(
                error.message.contains("use `path`"),
                "the error must name the replacement: {}",
                error.message
            );
        }

        #[tokio::test]
        async fn test_search_symbols_invalid_kind() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            let result = tokio::time::timeout(
                timeout,
                server.search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "main".to_string(),
                    limit: 10,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: Some("invalid_kind".to_string()),
                    file: None,
                    min_confidence: None,
                    since: None,
                    threshold: None,
                    root: None,
                })),
            )
            .await
            .expect("timeout");

            assert!(result.is_err(), "Should error on invalid kind");
        }

        #[tokio::test]
        async fn test_search_symbols_fuzzy() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            let result = tokio::time::timeout(
                timeout,
                server.search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "process".to_string(),
                    limit: 10,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: None,
                    file: None,
                    min_confidence: None,
                    since: None,
                    threshold: None,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("search scope=symbols failed");

            let text = extract_text(&result);
            assert!(
                text.contains("process_data"),
                "Should find process_data: {}",
                text
            );
        }

        #[tokio::test]
        async fn test_code_graph_calls() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            let result = tokio::time::timeout(
                timeout,
                server.code_graph(Parameters(CodeGraphParams {
                    name: "process_data".to_string(),
                    direction: "calls".to_string(),
                    symbol_id: None,
                    max_depth: 3,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("code_graph direction=calls failed");

            let text = extract_text(&result);
            assert!(
                text.contains("validate") || text.contains("does not call"),
                "Should list called functions or report none: {}",
                text
            );
            if text.contains("validate") {
                assert!(
                    text.contains("Resolution: tier "),
                    "resolved MCP calls must expose the tier: {text}"
                );
            }
        }

        #[tokio::test]
        async fn test_code_graph_callers() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            let result = tokio::time::timeout(
                timeout,
                server.code_graph(Parameters(CodeGraphParams {
                    name: "process_data".to_string(),
                    direction: "callers".to_string(),
                    symbol_id: None,
                    max_depth: 3,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("code_graph direction=callers failed");

            let text = extract_text(&result);
            assert!(
                text.contains("main") || text.contains("no indexed callers"),
                "Should list callers or report none: {}",
                text
            );
        }

        #[tokio::test]
        async fn test_code_graph_impact() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            let result = tokio::time::timeout(
                timeout,
                server.code_graph(Parameters(CodeGraphParams {
                    name: "validate".to_string(),
                    direction: "impact".to_string(),
                    symbol_id: None,
                    max_depth: 3,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("code_graph direction=impact failed");

            let text = extract_text(&result);
            assert!(
                text.contains("symbol(s)") || text.contains("no reachable symbols"),
                "Should report impact or no impact: {}",
                text
            );
            // `validate` is called from `process_data` in the same file, which
            // places the call, and from `hook.js`, which nothing places. The two
            // arrivals answer different questions and the prose has to say so —
            // a merged list reads as certain, and a walk that stopped at the
            // ambiguous one reads as complete.
            assert!(
                text.contains("Ambiguous frontier"),
                "the unplaced arrivals must be listed apart: {text}"
            );
            assert!(
                text.contains("they are listed apart")
                    && text.contains("The walk stopped at 2 of them"),
                "the header must point at the second list and say where the walk \
                 stopped: {text}"
            );
        }

        /// The recovery rescan reopens a facade that corruption closed.
        ///
        /// `run_code_mutation` closes the slot when SQLite reports a torn file,
        /// and every later mutation on a closed slot returns `None` — it does
        /// nothing and says nothing. That is survivable for the incremental
        /// flush, whose paths arrive again on the next edit. It is not
        /// survivable for the rescan: the dropped-events flag that scheduled it
        /// has already been consumed, so a skipped rescan is a gap nothing will
        /// ever schedule again. Reopening first is what makes the recovery a
        /// recovery.
        #[tokio::test]
        async fn a_recovery_rescan_reopens_an_index_that_corruption_closed() {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().to_path_buf();
            std::fs::create_dir_all(root.join("src")).unwrap();
            std::fs::write(root.join("src/after.rs"), "pub fn after_the_close() {}\n").unwrap();

            // The state `run_code_mutation` leaves behind after it quarantines.
            let code_index: Arc<Mutex<Option<IndexFacade>>> = Arc::new(Mutex::new(None));
            let config = crate::code::indexing::pipeline::PipelineConfig {
                respect_gitignore: false,
                ..Default::default()
            };

            full_code_rescan(&code_index, &root, &config).await;

            let guard = code_index.lock().await;
            let facade = guard
                .as_ref()
                .expect("the rescan must reopen the slot, not skip because it is closed");
            assert!(
                facade.get_symbol_by_name("after_the_close").is_some(),
                "the reopened index must hold what changed while it was closed"
            );
        }

        #[tokio::test]
        async fn test_status_includes_code_index() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            // Ensure code index is populated by doing a symbols search first
            tokio::time::timeout(
                timeout,
                server.search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "main".to_string(),
                    limit: 10,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: None,
                    file: None,
                    min_confidence: None,
                    since: None,
                    threshold: None,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("search scope=symbols failed");

            let result = tokio::time::timeout(timeout, server.status(Parameters(EmptyObject {})))
                .await
                .expect("timeout")
                .expect("status failed");

            let text = extract_text(&result);
            assert!(
                text.contains("Code Index"),
                "Should include code index section: {}",
                text
            );
            assert!(text.contains("Symbols:"), "Should list symbols: {}", text);
            assert!(text.contains("Files:"), "Should list files: {}", text);
            assert!(
                text.contains("Relationships:"),
                "Should list relationships: {}",
                text
            );
        }

        #[tokio::test]
        async fn test_code_intel_tools_no_deadlock() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            // Call multiple code-intel tools in sequence to verify no deadlock
            tokio::time::timeout(timeout, server.status(Parameters(EmptyObject {})))
                .await
                .expect("timeout")
                .expect("status failed");

            tokio::time::timeout(
                timeout,
                server.search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "main".to_string(),
                    limit: 10,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: None,
                    file: None,
                    min_confidence: None,
                    since: None,
                    threshold: None,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("search scope=symbols failed");

            tokio::time::timeout(
                timeout,
                server.search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "data".to_string(),
                    limit: 5,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: None,
                    file: None,
                    min_confidence: None,
                    since: None,
                    threshold: None,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("search scope=symbols failed (second call)");

            tokio::time::timeout(timeout, server.status(Parameters(EmptyObject {})))
                .await
                .expect("timeout")
                .expect("status failed (second call)");
        }

        #[tokio::test]
        async fn test_resolve_symbol_not_found() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            // code_graph with nonexistent symbol should return an error
            let result = tokio::time::timeout(
                timeout,
                server.code_graph(Parameters(CodeGraphParams {
                    name: "nonexistent_fn".to_string(),
                    direction: "calls".to_string(),
                    symbol_id: None,
                    max_depth: 3,
                    root: None,
                })),
            )
            .await
            .expect("timeout");

            assert!(result.is_err(), "Should error for nonexistent symbol");
        }

        #[tokio::test]
        async fn test_resolve_symbol_by_id() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            // First find a symbol to get its ID via search scope=symbols
            let find_result = tokio::time::timeout(
                timeout,
                server.search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: "main".to_string(),
                    limit: 10,
                    collection: None,
                    include_superseded: false,
                    scope: Some("symbols".to_string()),
                    kind: None,
                    file: None,
                    min_confidence: None,
                    since: None,
                    threshold: None,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("search scope=symbols failed");

            let text = extract_text(&find_result);
            // Extract symbol ID from "sym#N"
            let sym_id: u32 = text
                .split("sym#")
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse().ok())
                .expect("Should find sym# in output");

            // Now use that ID with code_graph
            let result = tokio::time::timeout(
                timeout,
                server.code_graph(Parameters(CodeGraphParams {
                    name: "main".to_string(),
                    direction: "calls".to_string(),
                    symbol_id: Some(sym_id),
                    max_depth: 3,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("code_graph with ID failed");

            let text = extract_text(&result);
            assert!(
                text.contains("main") || text.contains("does not call"),
                "Should work with symbol_id: {}",
                text
            );
        }

        #[tokio::test]
        async fn test_resolve_symbol_fuzzy_fallback() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            // "process_data" exists as exact name. But "process" alone should
            // fuzzy-match and return a result (not an error) since there's only
            // one symbol containing "process".
            let result = tokio::time::timeout(
                timeout,
                server.code_graph(Parameters(CodeGraphParams {
                    name: "process_data".to_string(),
                    direction: "calls".to_string(),
                    symbol_id: None,
                    max_depth: 3,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("code_graph should succeed with exact name");

            let text = extract_text(&result);
            assert!(
                text.contains("process_data"),
                "Should resolve process_data: {}",
                text
            );
        }

        #[tokio::test]
        async fn test_resolve_symbol_fuzzy_partial_name() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            // "validate" exists. Passing "validat" (partial) should fuzzy-resolve
            // to a single match and succeed.
            let result = tokio::time::timeout(
                timeout,
                server.code_graph(Parameters(CodeGraphParams {
                    name: "validat".to_string(),
                    direction: "callers".to_string(),
                    symbol_id: None,
                    max_depth: 3,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("code_graph should fuzzy-resolve 'validat' to 'validate'");

            let text = extract_text(&result);
            assert!(
                text.contains("validate"),
                "Should resolve to validate: {}",
                text
            );
        }

        #[tokio::test]
        async fn test_resolve_symbol_fuzzy_multiple_candidates() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            // "new" and "transform" both exist in DataHelper.
            // Searching "data" should match multiple symbols (DataHelper, process_data)
            // and return a disambiguation list, not an error.
            let result = tokio::time::timeout(
                timeout,
                server.code_graph(Parameters(CodeGraphParams {
                    name: "data".to_string(),
                    direction: "calls".to_string(),
                    symbol_id: None,
                    max_depth: 3,
                    root: None,
                })),
            )
            .await
            .expect("timeout");

            // Should be an error with disambiguation list
            assert!(
                result.is_err(),
                "Multiple fuzzy matches should require disambiguation"
            );
            let err_msg = format!("{}", result.unwrap_err());
            assert!(
                err_msg.contains("sym#"),
                "Error should list candidates with sym# IDs: {}",
                err_msg
            );
        }

        #[tokio::test]
        async fn test_code_graph_top_level_callers() {
            let (_dir, server) = setup_indexed_server();
            let timeout = Duration::from_secs(5);

            // "processHook" is called at top-level in hook.js via
            // `if (require.main === module) { processHook('test'); }`
            // The <module> synthetic symbol should appear as a caller.
            let result = tokio::time::timeout(
                timeout,
                server.code_graph(Parameters(CodeGraphParams {
                    name: "processHook".to_string(),
                    direction: "callers".to_string(),
                    symbol_id: None,
                    max_depth: 3,
                    root: None,
                })),
            )
            .await
            .expect("timeout")
            .expect("code_graph callers for processHook failed");

            let text = extract_text(&result);
            assert!(
                text.contains("<module>"),
                "Top-level caller should show as <module>: {}",
                text
            );
        }
    }

    /// `(code, doc)` for the pre-existing routing tests, which predate the
    /// memory route and assert nothing about it. The memory directory is set to
    /// a path none of them touch.
    fn code_doc(path: &Path, collections: &[PathBuf], excludes: &globset::GlobSet) -> (bool, bool) {
        let collections: Vec<_> = collections
            .iter()
            .map(|p| WatchedCollection::new(p.clone(), "**/*").unwrap())
            .collect();
        let r = classify_change(
            path,
            &collections,
            excludes,
            Path::new("/project/.mdkb/memory/entries"),
            None,
        );
        (r.code, r.doc)
    }

    #[test]
    fn memory_entry_files_route_to_reconciliation() {
        let entries = Path::new("/project/.mdkb/memory/entries");
        let collections: Vec<WatchedCollection> = vec![];
        let excludes = build_code_excludes(Path::new("/project"), &[]);

        let r = classify_change(
            &entries.join("auth-oauth2.md"),
            &collections,
            &excludes,
            entries,
            None,
        );
        assert!(
            r.memory,
            "a projected entry file must trigger reconciliation"
        );
        assert!(!r.code && !r.doc, "and nothing else");

        // The store is full of churn that must NOT trigger a pass: the sqlite
        // index and its WAL are rewritten constantly, and index.json is
        // regenerated by reconciliation itself — routing it would be a loop.
        for noisy in [
            Path::new("/project/.mdkb/index.sqlite-wal"),
            Path::new("/project/.mdkb/memory/index.json"),
            Path::new("/project/.mdkb/memory/archive/old.md"),
        ] {
            let r = classify_change(noisy, &collections, &excludes, entries, None);
            assert!(
                !r.memory,
                "{} must not trigger reconciliation",
                noisy.display()
            );
        }
    }

    /// The watcher reconciles the projection of the store it opened. In a
    /// namespace that store is `.mdkb/namespaces/<name>/`, so a file landing
    /// there must route to reconciliation and a file in the DEFAULT store's
    /// projection must not: reconciling the wrong directory would import the
    /// default store's entries into the namespaced index — or, from the other
    /// side, silently ignore every edit to the namespaced projection.
    #[test]
    fn watched_memory_entries_dir_follows_the_namespace() {
        let root = Path::new("/project");
        let collections: Vec<WatchedCollection> = vec![];
        let excludes = build_code_excludes(root, &[]);

        assert_eq!(
            watched_memory_entries_dir(root, None),
            Path::new("/project/.mdkb/memory/entries")
        );
        let namespaced = watched_memory_entries_dir(root, Some("test"));
        assert_eq!(
            namespaced,
            Path::new("/project/.mdkb/namespaces/test/memory/entries")
        );

        let in_namespace = Path::new("/project/.mdkb/namespaces/test/memory/entries/x.md");
        let in_default = Path::new("/project/.mdkb/memory/entries/x.md");
        assert!(
            classify_change(in_namespace, &collections, &excludes, &namespaced, None).memory,
            "a projected entry in the namespaced store must trigger reconciliation"
        );
        assert!(
            !classify_change(in_default, &collections, &excludes, &namespaced, None).memory,
            "the default store's projection is not this watcher's to reconcile"
        );
    }

    #[test]
    fn test_classify_change_rs_outside_collection() {
        let path = Path::new("/project/src/main.rs");
        let collections = vec![PathBuf::from("/project/docs")];
        let excludes = build_code_excludes(Path::new("/project"), &[]);
        assert_eq!(code_doc(path, &collections, &excludes), (true, false));
    }

    #[test]
    fn test_classify_change_md_in_collection() {
        let path = Path::new("/project/docs/readme.md");
        let collections = vec![PathBuf::from("/project/docs")];
        let excludes = build_code_excludes(Path::new("/project"), &[]);
        assert_eq!(code_doc(path, &collections, &excludes), (false, true));
    }

    #[test]
    fn test_classify_change_rs_in_collection() {
        let path = Path::new("/project/docs/example.rs");
        let collections = vec![PathBuf::from("/project/docs")];
        let excludes = build_code_excludes(Path::new("/project"), &[]);
        assert_eq!(code_doc(path, &collections, &excludes), (true, true));
    }

    /// Catches: edits to i18n JSON bypass the code watcher and leave literal hits stale.
    #[test]
    fn test_classify_change_json_refreshes_literals() {
        let path = Path::new("/project/en.json");
        let collections = vec![PathBuf::from("/project/docs")];
        let excludes = build_code_excludes(Path::new("/project"), &[]);
        assert_eq!(code_doc(path, &collections, &excludes), (true, false));
    }

    #[test]
    fn test_classify_change_irrelevant_file() {
        let path = Path::new("/project/data.txt");
        let collections = vec![PathBuf::from("/project/docs")];
        let excludes = build_code_excludes(Path::new("/project"), &[]);
        assert_eq!(code_doc(path, &collections, &excludes), (false, false));
    }

    #[test]
    fn test_classify_change_excludes_node_modules() {
        let root = Path::new("/project");
        let collections = vec![PathBuf::from("/project/docs")];
        let patterns = vec!["**/node_modules/**".to_string()];
        let excludes = build_code_excludes(root, &patterns);

        // .js in node_modules should NOT be classified as code
        let path = Path::new("/project/node_modules/lodash/index.js");
        assert_eq!(code_doc(path, &collections, &excludes), (false, false));

        // .js outside node_modules should still be code
        let path = Path::new("/project/src/app.js");
        assert_eq!(code_doc(path, &collections, &excludes), (true, false));
    }

    /// Catches: a root document collection admitting build and store writes,
    /// overflowing its own channel and scheduling recovery again after every scan.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn root_collection_churn_does_not_overflow_or_feed_recovery() {
        use std::time::Duration;
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        let target = root.join("target/debug");
        let store = root.join(".mdkb");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        let keep = routed_path_filter(
            vec![WatchedCollection::new(root.clone(), "**/*.md").unwrap()],
            build_code_excludes(&root, &["**/target/**".to_string()]),
            store.join("memory/entries"),
            true,
            None,
        );
        let counts = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
            String,
            usize,
        >::new()));
        let observed = counts.clone();
        let root_for_filter = root.clone();
        let mut watcher = FileWatcher::new(WatcherConfig { debounce_ms: 20 }).unwrap();
        watcher.set_filter(move |path| {
            let prefix = path
                .strip_prefix(&root_for_filter)
                .unwrap_or(path)
                .components()
                .next()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .unwrap_or_default();
            if keep(path) {
                *observed.lock().unwrap().entry(prefix).or_default() += 1;
                true
            } else {
                false
            }
        });
        watcher.watch(&root).unwrap();
        // A received real source edit establishes native registration, not a
        // guessed startup delay. All later events belong to this one repository.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                std::fs::write(root.join("ready.rs"), "fn ready() {}\n").unwrap();
                tokio::select! {
                    change = watcher.recv() => { change.unwrap(); break; }
                    () = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        })
        .await
        .unwrap();
        counts.lock().unwrap().clear();
        for i in 0..300 {
            std::fs::write(target.join(format!("{i}.o")), "object").unwrap();
            std::fs::write(store.join(format!("{i}.sqlite-wal")), "wal").unwrap();
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        let counts = counts.lock().unwrap().clone();
        eprintln!("600 ignored writes: admitted prefixes {counts:?}");
        assert!(
            !watcher.take_missed_events(),
            "ignored churn overflowed the 100-slot channel; admitted prefixes: {counts:?}"
        );
        assert!(
            counts.keys().all(|p| p != "target" && p != ".mdkb"),
            "self-generated/build events admitted: {counts:?}"
        );
    }

    /// Catches: one document edit walking all collections and reconciling
    /// every memory projection instead of indexing only delivered paths.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_document_edit_does_not_index_unrelated_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        let ctx = Context::init(&root).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        collections::add_collection(
            &ctx.conn,
            &crate::domain::Collection {
                name: "docs".into(),
                path: "docs".into(),
                pattern: "**/*.md".into(),
                source: "manual".into(),
                created_at: 0,
                updated_at: 0,
            },
        )
        .unwrap();
        std::fs::write(root.join("docs/changed.md"), "# Changed\n").unwrap();
        std::fs::write(root.join("docs/unrelated.md"), "# Unrelated\n").unwrap();
        let ctx = Arc::new(Mutex::new(Some(ctx)));
        let mut update = FileUpdateRequest::Changed(vec![root.join("docs/changed.md")]);
        let mut memory =
            FileUpdateRequest::Changed(vec![root.join(".mdkb/memory/entries/external.md")]);
        flush_doc_update(&ctx, &root, &mut update, &mut memory).await;
        assert!(
            memory.is_pending(),
            "targeted docs must not suppress external memory changes"
        );
        let guard = ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        assert!(
            crate::store::documents::get_document_by_path(conn, "docs", "changed.md")
                .unwrap()
                .is_some()
        );
        assert!(
            crate::store::documents::get_document_by_path(conn, "docs", "unrelated.md")
                .unwrap()
                .is_none(),
            "one changed path caused a whole-collection scan"
        );
    }

    /// Catches: targeted updates leaving a deleted document searchable, or
    /// incorrectly deleting a sibling while processing a rename.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn targeted_document_deletion_removes_only_the_changed_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        let ctx = Context::init(&root).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        collections::add_collection(
            &ctx.conn,
            &crate::domain::Collection {
                name: "docs".into(),
                path: "docs".into(),
                pattern: "**/*.md".into(),
                source: "manual".into(),
                created_at: 0,
                updated_at: 0,
            },
        )
        .unwrap();
        let original = root.join("docs/old.md");
        let sibling = root.join("docs/sibling.md");
        std::fs::write(&original, "# Old\n").unwrap();
        std::fs::write(&sibling, "# Sibling\n").unwrap();
        let ctx = Arc::new(Mutex::new(Some(ctx)));
        let mut update = FileUpdateRequest::Changed(vec![original.clone(), sibling]);
        let mut memory = FileUpdateRequest::Idle;
        flush_doc_update(&ctx, &root, &mut update, &mut memory).await;
        let renamed = root.join("docs/new.md");
        std::fs::rename(&original, &renamed).unwrap();
        let mut update = FileUpdateRequest::Changed(vec![original, renamed]);
        flush_doc_update(&ctx, &root, &mut update, &mut memory).await;
        let guard = ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        for (path, present) in [("old.md", false), ("new.md", true), ("sibling.md", true)] {
            assert_eq!(
                crate::store::documents::get_document_by_path(conn, "docs", path)
                    .unwrap()
                    .is_some(),
                present,
                "{path}"
            );
        }
    }

    // Catches PERF-1: a deleted file or subtree must not walk unrelated files.
    #[tokio::test]
    async fn release_review_vanished_paths_do_not_rescan() {
        for deleted in ["gone.md", "gone"] {
            let temp = tempfile::tempdir().unwrap();
            let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
            let mut delivery = DocumentDelivery::new(&root, "**/*.md", false);
            let path = root.join(deleted);
            let indexed = if deleted == "gone" {
                std::fs::create_dir(&path).unwrap();
                path.join("child.md")
            } else {
                path.clone()
            };
            std::fs::write(&indexed, "# Gone\n").unwrap();
            delivery.apply([indexed.clone()]).await;
            assert!(
                delivery
                    .contains(&crate::domain::rel_key(
                        indexed.strip_prefix(&root).unwrap()
                    ))
                    .await
            );
            std::fs::write(root.join("unrelated.md"), "# Not delivered\n").unwrap();
            if path.is_dir() {
                std::fs::remove_dir_all(&path).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
            delivery.apply([path]).await;
            assert!(
                !delivery
                    .contains(&crate::domain::rel_key(
                        indexed.strip_prefix(&root).unwrap()
                    ))
                    .await
            );
            assert!(
                !delivery.contains("unrelated.md").await,
                "vanished {deleted} caused a full walk"
            );
        }
    }

    // Catches retries spinning immediately, or full recovery delaying targeted edits.
    #[test]
    fn release_review_recovery_deadlines_do_not_hold_targeted_work() {
        let now = tokio::time::Instant::now();
        let batch = now + std::time::Duration::from_secs(1);
        let retry = now + std::time::Duration::from_secs(30);
        assert_eq!(
            next_watcher_flush_deadline(batch, retry, None, true, false, false),
            retry
        );
        assert_eq!(
            next_watcher_flush_deadline(batch, retry, None, true, true, false),
            batch
        );
        assert_eq!(
            next_watcher_flush_deadline(batch, retry, Some(retry), false, false, true),
            retry
        );
        assert_eq!(
            next_watcher_flush_deadline(batch, retry, Some(retry), false, true, true),
            batch
        );
        assert_eq!(
            next_watcher_flush_deadline(batch, retry, None, true, false, true),
            batch
        );
    }

    // Catches BUG-2: closed slots, returned errors and per-file failures must
    // retain real delivered work, so a later retry repairs persisted membership.
    #[tokio::test]
    async fn release_review_failed_doc_flush_retries_paths() {
        for failure in ["closed", "config", "file"] {
            let temp = tempfile::tempdir().unwrap();
            let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
            let delivery = DocumentDelivery::new(&root, "**/*.md", false);
            let path = root.join("retry.md");
            let config_path = root.join(".mdkb/config.toml");
            let config = std::fs::read_to_string(&config_path).unwrap();
            let saved = match failure {
                "closed" => delivery.ctx.lock().await.take(),
                "config" => {
                    std::fs::write(&config_path, "[hooks]\nrecall_rerank_it = true\n").unwrap();
                    None
                }
                _ => {
                    std::fs::create_dir(&path).unwrap();
                    None
                }
            };
            if failure != "file" {
                std::fs::write(&path, "# Retry\n").unwrap();
            }
            let outside = root.parent().unwrap().join("outside-session.jsonl");
            let mut docs = FileUpdateRequest::Changed(vec![outside, path.clone()]);
            let mut memory = FileUpdateRequest::Idle;
            flush_doc_update(&delivery.ctx, &root, &mut docs, &mut memory).await;
            assert!(
                matches!(&docs, FileUpdateRequest::Changed(paths) if paths == std::slice::from_ref(&path)),
                "{failure}: retain transient work, not permanent out-of-root paths"
            );
            match failure {
                "closed" => *delivery.ctx.lock().await = saved,
                "config" => std::fs::write(&config_path, config).unwrap(),
                _ => {
                    std::fs::remove_dir(&path).unwrap();
                    std::fs::write(&path, "# Retry\n").unwrap();
                }
            }
            flush_doc_update(&delivery.ctx, &root, &mut docs, &mut memory).await;
            assert!(
                delivery.contains("retry.md").await,
                "{failure} flush lost its delivered path"
            );
        }
    }

    // Exercises callback admission, bounded delivery, production accumulation and
    // document flush together; assertions below inspect persisted membership.
    struct DocumentDelivery {
        root: PathBuf,
        ctx: Arc<Mutex<Option<Context>>>,
        collections: Vec<WatchedCollection>,
        excludes: globset::GlobSet,
        watcher: FileWatcher,
    }

    impl DocumentDelivery {
        fn new(root: &Path, pattern: &str, respect_gitignore: bool) -> Self {
            let ctx = Context::init(root).unwrap();
            let mut config = crate::Config::load_or_default(&ctx.config_path);
            config.indexing.respect_gitignore = respect_gitignore;
            config.save(&ctx.config_path).unwrap();
            collections::add_collection(
                &ctx.conn,
                &crate::domain::Collection {
                    name: "docs".into(),
                    path: ".".into(),
                    pattern: pattern.into(),
                    source: "manual".into(),
                    created_at: 0,
                    updated_at: 0,
                },
            )
            .unwrap();
            let mut collection = WatchedCollection::new(root.to_path_buf(), pattern).unwrap();
            collection.respect_gitignore = respect_gitignore;
            let collections = vec![collection];
            let excludes =
                build_code_excludes(root, &["**/target/**".into(), "**/node_modules/**".into()]);
            let watcher = FileWatcher::new(WatcherConfig { debounce_ms: 20 }).unwrap();
            watcher.set_filter(routed_path_filter(
                collections.clone(),
                excludes.clone(),
                root.join(".mdkb/memory/entries"),
                false,
                None,
            ));
            Self {
                root: root.to_path_buf(),
                ctx: Arc::new(Mutex::new(Some(ctx))),
                collections,
                excludes,
                watcher,
            }
        }

        async fn apply(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> FileUpdateRequest {
            let mut docs = FileUpdateRequest::Idle;
            let mut memory = FileUpdateRequest::Idle;
            let mut code = Vec::new();
            let mut full = false;
            for path in paths {
                self.watcher.deliver_for_test(path);
                for change in self.watcher.drain_for_test() {
                    let routes = classify_change(
                        &change.path,
                        &self.collections,
                        &self.excludes,
                        &self.root.join(".mdkb/memory/entries"),
                        None,
                    );
                    queue_watcher_change(
                        &change.path,
                        routes,
                        false,
                        &mut code,
                        &mut full,
                        &mut docs,
                        &mut memory,
                    );
                }
            }
            if full || self.watcher.take_missed_events() {
                docs = FileUpdateRequest::Full;
            }
            flush_doc_update(&self.ctx, &self.root, &mut docs, &mut memory).await;
            docs
        }

        async fn contains(&self, path: &str) -> bool {
            crate::store::documents::get_document_by_path(
                &self.ctx.lock().await.as_ref().unwrap().conn,
                "docs",
                path,
            )
            .unwrap()
            .is_some()
        }

        /// Collections that index `path`, whatever their name.
        async fn owners(&self, path: &str) -> Vec<String> {
            let guard = self.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            collections::list_collections(conn)
                .unwrap()
                .into_iter()
                .filter(|c| {
                    crate::store::documents::get_document_by_path(conn, &c.name, path)
                        .unwrap()
                        .is_some()
                })
                .map(|c| c.name)
                .collect()
        }
    }

    /// Catches: session-source notifications entering document batches and
    /// retrying permanently rejected paths while valid siblings are reprocessed.
    #[tokio::test]
    async fn session_source_batch_does_not_retry_or_walk_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::domain::canonicalize_plain(temp.path()).unwrap();
        let root = base.join("repo");
        let sessions = base.join(".claude/projects/repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(sessions.join("session/subagents")).unwrap();
        let mut delivery = DocumentDelivery::new(&root, "**/*.md", false);
        let discovered = {
            let guard = delivery.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            collections::add_collection(
                conn,
                &crate::domain::Collection {
                    name: crate::domain::COLLECTION_CLAUDE_SESSIONS.into(),
                    path: sessions.to_string_lossy().into_owned(),
                    pattern: "*.jsonl".into(),
                    source: crate::domain::COLLECTION_SOURCE_SESSIONS.into(),
                    created_at: 0,
                    updated_at: 0,
                },
            )
            .unwrap();
            collections::list_collections(conn).unwrap()
        };
        delivery.collections = watched_document_collections(&root, &discovered, false);
        delivery.watcher = FileWatcher::new(WatcherConfig { debounce_ms: 20 }).unwrap();
        delivery.watcher.set_filter(routed_path_filter(
            delivery.collections.clone(),
            delivery.excludes.clone(),
            root.join(".mdkb/memory/entries"),
            false,
            None,
        ));
        let transcript = sessions.join("session.jsonl");
        std::fs::write(&transcript, "{}\n").unwrap();
        std::fs::write(root.join("sibling.md"), "# Sibling\n").unwrap();
        std::fs::write(root.join("unrelated.md"), "# Not delivered\n").unwrap();
        let pending = delivery.apply([transcript, root.join("sibling.md")]).await;
        assert!(
            !pending.is_pending(),
            "session path retained the mixed batch"
        );
        assert!(delivery.contains("sibling.md").await);
        assert!(!delivery.contains("unrelated.md").await);
        // A bare session directory must not schedule full document recovery.
        assert!(
            !delivery
                .apply([sessions.join("session")])
                .await
                .is_pending()
        );
        assert!(!delivery.contains("unrelated.md").await);
    }

    /// Catches: stale/injected out-of-root paths surviving retries even after
    /// session admission is fixed. Valid siblings still commit, without a walk.
    #[tokio::test]
    async fn rejected_watcher_paths_do_not_poison_retry_batch() {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::domain::canonicalize_plain(temp.path()).unwrap();
        let root = base.join("repo");
        std::fs::create_dir(&root).unwrap();
        let delivery = DocumentDelivery::new(&root, "**/*.md", false);
        let outside = base.join("session.jsonl");
        std::fs::write(&outside, "{}\n").unwrap();
        std::fs::write(root.join("sibling.md"), "# Sibling\n").unwrap();
        std::fs::write(root.join("unrelated.md"), "# Not delivered\n").unwrap();
        let mut docs = FileUpdateRequest::Changed(vec![
            outside,
            base.join("vanished"),
            root.join("sibling.md"),
        ]);
        let mut memory = FileUpdateRequest::Idle;
        flush_doc_update(&delivery.ctx, &root, &mut docs, &mut memory).await;
        assert!(!docs.is_pending(), "permanent rejection retained the batch");
        assert!(delivery.contains("sibling.md").await);
        assert!(!delivery.contains("unrelated.md").await);
        flush_doc_update(&delivery.ctx, &root, &mut docs, &mut memory).await;
        assert!(!delivery.contains("unrelated.md").await);
    }

    /// Catches: one permanently absent collection retains Full forever, blocks
    /// sibling work, or needs an unrelated discovery pass when documents return.
    #[tokio::test]
    async fn missing_collection_is_not_retried_forever() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        let mut delivery = DocumentDelivery::new(&root, "**/*.md", false);
        {
            let guard = delivery.ctx.lock().await;
            collections::add_collection(
                &guard.as_ref().unwrap().conn,
                &crate::domain::Collection {
                    name: "missing".into(),
                    path: "gone".into(),
                    pattern: "**/*.md".into(),
                    source: "manual".into(),
                    created_at: 0,
                    updated_at: 0,
                },
            )
            .unwrap();
        }
        std::fs::write(root.join("ready.md"), "# Ready\n").unwrap();
        // A delivered directory takes the same full-recovery path as the loop.
        let pending = delivery.apply([root.clone()]).await;
        assert!(
            !pending.is_pending(),
            "permanently missing collection retained a cooldown retry"
        );
        assert!(delivery.contains("ready.md").await);
        std::fs::write(root.join("unrelated.md"), "# Not delivered\n").unwrap();
        std::fs::write(root.join("sibling.md"), "# Sibling\n").unwrap();
        assert!(!delivery.apply([root.join("sibling.md")]).await.is_pending());
        // Full recovery also creates the convention collection `_root` over the
        // same base as `docs`; a Changed delivery lands in whichever owns it.
        assert_eq!(
            delivery.owners("sibling.md").await.len(),
            1,
            "sibling.md must be indexed in exactly one collection"
        );
        std::fs::create_dir(root.join("gone")).unwrap();
        std::fs::write(root.join("gone/returned.md"), "# Returned\n").unwrap();
        assert!(
            !delivery
                .apply([root.join("gone/returned.md")])
                .await
                .is_pending()
        );
        let guard = delivery.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        assert!(
            crate::store::documents::get_document_by_path(conn, "missing", "returned.md")
                .unwrap()
                .is_some()
        );
        drop(guard);
        assert!(
            delivery.owners("unrelated.md").await.is_empty(),
            "restoration triggered unrelated discovery"
        );
    }

    /// Catches: a quarantined collection whose directory returns with its files
    /// already inside (mv, checkout, remount) and only the directory notification
    /// delivered stays unindexed, because recovery relies on per-file events.
    #[tokio::test]
    async fn missing_collection_recovers_from_directory_only_notification() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        let mut delivery = DocumentDelivery::new(&root, "**/*.md", false);
        {
            let guard = delivery.ctx.lock().await;
            collections::add_collection(
                &guard.as_ref().unwrap().conn,
                &crate::domain::Collection {
                    name: "gone".into(),
                    path: "gone".into(),
                    pattern: "**/*.md".into(),
                    source: "manual".into(),
                    created_at: 0,
                    updated_at: 0,
                },
            )
            .unwrap();
        }
        assert!(!delivery.apply([root.clone()]).await.is_pending());
        std::fs::create_dir_all(root.join("gone/deep")).unwrap();
        std::fs::write(root.join("gone/a.md"), "# A\n").unwrap();
        std::fs::write(root.join("gone/deep/b.md"), "# B\n").unwrap();
        assert!(!delivery.apply([root.join("gone")]).await.is_pending());
        let guard = delivery.ctx.lock().await;
        let conn = &guard.as_ref().unwrap().conn;
        for rel in ["a.md", "deep/b.md"] {
            assert!(
                crate::store::documents::get_document_by_path(conn, "gone", rel)
                    .unwrap()
                    .is_some(),
                "{rel} not indexed after the collection directory returned"
            );
        }
    }

    /// Catches critic F1: descendant-only ignore checks dropping a vanished
    /// ancestor when no repository-root collection masks the routing error.
    #[tokio::test]
    async fn vanished_collection_ancestor_deletes_only_nested_collection() {
        for respect_gitignore in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
            std::fs::create_dir_all(root.join("docs/guides")).unwrap();
            std::fs::create_dir_all(root.join("docs-other/references")).unwrap();
            let mut delivery = DocumentDelivery::new(&root, "**/*.md", respect_gitignore);
            {
                let guard = delivery.ctx.lock().await;
                let conn = &guard.as_ref().unwrap().conn;
                for collection in collections::list_collections(conn).unwrap() {
                    collections::remove_collection(conn, &collection.name).unwrap();
                }
                for (name, path) in [("docs", "docs/guides"), ("other", "docs-other/references")] {
                    collections::add_collection(
                        conn,
                        &crate::domain::Collection {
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
            }
            delivery.collections = ["docs/guides", "docs-other/references"]
                .into_iter()
                .map(|path| {
                    let mut collection =
                        WatchedCollection::new(root.join(path), "**/*.md").unwrap();
                    collection.respect_gitignore = respect_gitignore;
                    collection
                })
                .collect();
            delivery.watcher.set_filter(routed_path_filter(
                delivery.collections.clone(),
                delivery.excludes.clone(),
                root.join(".mdkb/memory/entries"),
                false,
                None,
            ));
            let note = root.join("docs/guides/note.md");
            let sibling = root.join("docs-other/references/keep.md");
            std::fs::write(&note, "# Removed\n").unwrap();
            std::fs::write(&sibling, "# Keep\n").unwrap();
            delivery.apply([note, sibling]).await;
            assert!(delivery.contains("note.md").await);
            std::fs::write(
                root.join("docs-other/references/undelivered.md"),
                "# Not delivered\n",
            )
            .unwrap();
            std::fs::remove_dir_all(root.join("docs")).unwrap();
            delivery.apply([root.join("docs")]).await;
            assert!(
                !delivery.contains("note.md").await,
                "vanished ancestor was dropped (respect_gitignore={respect_gitignore})"
            );
            let guard = delivery.ctx.lock().await;
            let conn = &guard.as_ref().unwrap().conn;
            assert!(
                crate::store::documents::get_document_by_path(conn, "other", "keep.md")
                    .unwrap()
                    .is_some()
            );
            assert!(
                crate::store::documents::get_document_by_path(conn, "other", "undelivered.md")
                    .unwrap()
                    .is_none(),
                "ancestor deletion must not scan the disjoint collection"
            );
        }
    }

    /// Catches F1: directory-only renames/deletions leaving descendants searchable.
    #[tokio::test]
    async fn directory_only_notifications_reconcile_descendant_membership() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        std::fs::create_dir_all(root.join("old/sub")).unwrap();
        std::fs::write(root.join("old/sub/note.md"), "# Note").unwrap();
        let mut delivery = DocumentDelivery::new(&root, "**/*.md", false);
        delivery.apply([root.join("old/sub/note.md")]).await;
        assert!(delivery.contains("old/sub/note.md").await);
        std::fs::rename(root.join("old"), root.join("new")).unwrap();
        delivery.apply([root.join("old"), root.join("new")]).await;
        assert!(
            !delivery.contains("old/sub/note.md").await,
            "directory-only rename left old descendant searchable"
        );
        assert!(delivery.contains("new/sub/note.md").await);
        std::fs::remove_dir_all(root.join("new")).unwrap();
        delivery.apply([root.join("new")]).await;
        assert!(!delivery.contains("new/sub/note.md").await);
    }

    /// Catches F3: policy-only changes never removing or discovering documents.
    #[tokio::test]
    async fn ignore_policy_notifications_reconcile_untouched_documents() {
        for (policy, respect) in [
            (".mdkbignore", false),
            (".ignore", false),
            (".gitignore", true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
            std::fs::write(root.join("note.md"), "# Note").unwrap();
            let mut delivery = DocumentDelivery::new(&root, "**/*.md", respect);
            delivery.apply([root.join("note.md")]).await;
            assert!(delivery.contains("note.md").await);
            std::fs::write(root.join(policy), "note.md\n").unwrap();
            delivery.apply([root.join(policy)]).await;
            assert!(
                !delivery.contains("note.md").await,
                "policy edit left ignored document searchable"
            );
            std::fs::remove_file(root.join(policy)).unwrap();
            delivery.apply([root.join(policy)]).await;
            assert!(delivery.contains("note.md").await);
        }
    }

    /// Catches F2: a child whitelist reopening a directory the walker prunes.
    #[tokio::test]
    async fn pruned_parent_cannot_deliver_a_child_whitelist_document() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        std::fs::create_dir_all(root.join("ignored")).unwrap();
        std::fs::write(root.join(".mdkbignore"), "ignored/\n").unwrap();
        std::fs::write(root.join("ignored/.mdkbignore"), "!note.md\n").unwrap();
        std::fs::write(root.join("ignored/note.md"), "# Note").unwrap();
        let mut delivery = DocumentDelivery::new(&root, "**/*.md", false);
        delivery.apply([root.join("ignored/note.md")]).await;
        assert!(
            !delivery.contains("ignored/note.md").await,
            "child whitelist bypassed parent pruning"
        );
    }

    /// Catches F2: ancestor custom ignores omitted by the per-path matcher.
    #[tokio::test]
    async fn ancestor_ignore_prevents_document_delivery() {
        let temp = tempfile::tempdir().unwrap();
        let ancestor = crate::domain::canonicalize_plain(temp.path()).unwrap();
        let root = ancestor.join("repo");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(ancestor.join(".mdkbignore"), "repo/note.md\n").unwrap();
        std::fs::write(root.join("note.md"), "# Note").unwrap();
        let mut delivery = DocumentDelivery::new(&root, "**/*.md", false);
        delivery.apply([root.join("note.md")]).await;
        assert!(
            !delivery.contains("note.md").await,
            "ancestor ignore was not applied"
        );
    }

    /// Catches F2: .git as a worktree pointer hiding common info/exclude rules.
    #[tokio::test]
    async fn worktree_common_exclude_prevents_document_delivery() {
        let temp = tempfile::tempdir().unwrap();
        let base = crate::domain::canonicalize_plain(temp.path()).unwrap();
        let main = base.join("main");
        let root = base.join("worktree");
        let run = |args: &[&std::ffi::OsStr]| {
            let output = std::process::Command::new("git")
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run(&["init".as_ref(), main.as_os_str()]);
        run(&[
            "-C".as_ref(),
            main.as_os_str(),
            "-c".as_ref(),
            "user.name=Fixture".as_ref(),
            "-c".as_ref(),
            "user.email=fixture@example.invalid".as_ref(),
            "commit".as_ref(),
            "--allow-empty".as_ref(),
            "-m".as_ref(),
            "fixture".as_ref(),
        ]);
        run(&[
            "-C".as_ref(),
            main.as_os_str(),
            "worktree".as_ref(),
            "add".as_ref(),
            "-b".as_ref(),
            "fixture".as_ref(),
            root.as_os_str(),
        ]);
        std::fs::write(main.join(".git/info/exclude"), "note.md\n").unwrap();
        std::fs::write(root.join("note.md"), "# Note").unwrap();
        // Full discovery and incremental admission must agree, including when
        // a collection starts below the worktree's .git pointer.
        std::fs::create_dir(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/note.md"), "# Nested note").unwrap();
        for collection_root in [&root, &root.join("docs")] {
            let files = crate::code::indexing::walker::walk_files(
                crate::code::indexing::walker::WalkOptions {
                    root: collection_root,
                    ignore_patterns: &[],
                    respect_gitignore: true,
                },
                |path| path.extension().is_some_and(|ext| ext == "md"),
            );
            assert!(
                files.is_empty(),
                "full walk lost common Git excludes: {files:?}"
            );
            assert!(crate::code::indexing::walker::watcher_path_is_ignored(
                collection_root,
                &collection_root.join("note.md"),
                true,
            ));
        }
        let mut delivery = DocumentDelivery::new(&root, "**/*.md", true);
        delivery.apply([root.join("note.md")]).await;
        assert!(
            !delivery.contains("note.md").await,
            "common Git exclude was not applied"
        );
    }

    /// Catches: glob/build/hidden/nested-store rejection lost before indexing.
    #[tokio::test]
    async fn delivered_document_membership_respects_glob_and_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        for dir in ["docs", "target", "nested/.mdkb"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("nested/.mdkb/index.sqlite"), "initialized").unwrap();
        let paths = [
            "keep.md",
            "docs/deep.md",
            "target/build.md",
            ".hidden.md",
            "nested/note.md",
        ];
        for path in paths {
            std::fs::write(root.join(path), "# Note").unwrap();
        }
        let mut delivery = DocumentDelivery::new(&root, "*.md", false);
        delivery.apply(paths.map(|p| root.join(p))).await;
        assert!(delivery.contains("keep.md").await);
        for path in &paths[1..] {
            assert!(!delivery.contains(path).await, "{path}");
        }
    }

    /// Catches: delivery crossing an initialized nested-store boundary, or
    /// ignoring per-directory exclusions after a collection glob matches.
    #[tokio::test]
    async fn delivered_document_ignores_and_nested_stores_preserve_membership() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        std::fs::create_dir_all(root.join("docs/nested/.mdkb")).unwrap();
        std::fs::write(root.join(".mdkbignore"), "docs/ignored.md\n").unwrap();
        std::fs::write(root.join("docs/.mdkbignore"), "local.md\n").unwrap();
        std::fs::write(root.join("docs/nested/.mdkb/index.sqlite"), "initialized").unwrap();
        let paths = [
            "docs/keep.md",
            "docs/ignored.md",
            "docs/local.md",
            "docs/.hidden.md",
            "docs/nested/child.md",
        ];
        for path in paths {
            std::fs::write(root.join(path), "# Note").unwrap();
        }
        let mut delivery = DocumentDelivery::new(&root, "**/*.md", false);
        delivery.apply(paths.map(|path| root.join(path))).await;
        assert!(delivery.contains("docs/keep.md").await);
        for path in &paths[1..] {
            assert!(!delivery.contains(path).await, "{path}");
        }
    }

    /// Catches: source admission indexing ignored symbols or losing annotated
    /// force-includes before the code index observes a delivered edit.
    #[tokio::test]
    async fn delivered_source_membership_preserves_ignore_and_force_include() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        std::fs::write(
            root.join(".gitignore"),
            "ignored.rs\n# mdkb:index\nforced.rs\n",
        )
        .unwrap();
        for name in ["ignored", "forced", "ordinary"] {
            std::fs::write(
                root.join(format!("{name}.rs")),
                format!("pub fn {name}() {{}}\n"),
            )
            .unwrap();
        }
        let excludes = build_code_excludes(&root, &[]);
        let mut watcher = FileWatcher::new(WatcherConfig { debounce_ms: 20 }).unwrap();
        watcher.set_filter(routed_path_filter(
            vec![],
            excludes.clone(),
            root.join(".mdkb/memory/entries"),
            true,
            Some((root.clone(), true)),
        ));
        for name in ["ignored", "forced", "ordinary"] {
            watcher.deliver_for_test(root.join(format!("{name}.rs")));
        }
        let mut batch = Vec::new();
        let mut full = false;
        let mut docs = FileUpdateRequest::Idle;
        let mut memory = FileUpdateRequest::Idle;
        for change in watcher.drain_for_test() {
            let routes = classify_change(
                &change.path,
                &[],
                &excludes,
                &root.join(".mdkb/memory/entries"),
                Some((&root, true)),
            );
            queue_watcher_change(
                &change.path,
                routes,
                true,
                &mut batch,
                &mut full,
                &mut docs,
                &mut memory,
            );
        }
        let code = Arc::new(Mutex::new(Some(
            IndexFacade::create(root.join("code.sqlite")).unwrap(),
        )));
        flush_code_batch(&code, &root, &mut batch).await;
        let guard = code.lock().await;
        let index = guard.as_ref().unwrap();
        assert!(index.get_symbol_by_name("ignored").is_none());
        assert!(index.get_symbol_by_name("forced").is_some());
        assert!(index.get_symbol_by_name("ordinary").is_some());
    }

    /// Catches: a long unique-path burst losing work instead of recovering,
    /// or duplicates turning a targeted edit into an unrelated whole-tree scan.
    #[tokio::test]
    async fn delivered_bursts_recover_membership_and_duplicates_stay_targeted() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::domain::canonicalize_plain(temp.path()).unwrap();
        let mut delivery = DocumentDelivery::new(&root, "**/*.md", false);
        std::fs::write(root.join("same.md"), "# Same").unwrap();
        std::fs::write(root.join("unrelated.md"), "# Unrelated").unwrap();
        delivery
            .apply((0..2048).map(|_| root.join("same.md")))
            .await;
        assert!(delivery.contains("same.md").await);
        assert!(!delivery.contains("unrelated.md").await);
        // Existing unique paths reach the pending-path cap, rather than the
        // separate unknown/deleted-subtree reconciliation fallback.
        for i in 0..1025 {
            std::fs::write(root.join(format!("{i}.md")), "# Burst").unwrap();
        }
        std::fs::write(root.join("last.md"), "# Last").unwrap();
        delivery
            .apply(
                (0..1025)
                    .map(|i| root.join(format!("{i}.md")))
                    .chain([root.join("last.md")]),
            )
            .await;
        assert!(delivery.contains("last.md").await);
        assert!(delivery.contains("unrelated.md").await);
    }

    #[test]
    fn routed_path_filter_drops_target_churn_and_keeps_routed_paths() {
        // Catches: the watcher filter forgotten, inverted, or wired to a
        // predicate other than classify_change (target churn reaching the
        // channel, or a routed source edit dropped before the consumer).
        let root = Path::new("/project");
        let excludes = build_code_excludes(root, &["**/target/**".to_string()]);
        let keep = routed_path_filter(
            vec![WatchedCollection::new(PathBuf::from("/project/docs"), "**/*.md").unwrap()],
            excludes,
            PathBuf::from("/project/.mdkb/memory/entries"),
            true,
            None,
        );
        assert!(!keep(Path::new("/project/target/debug/deps/foo.rs")));
        assert!(!keep(Path::new("/project/target/debug/foo.o")));
        assert!(keep(Path::new("/project/src/app.rs")));
        assert!(keep(Path::new("/project/docs/guide.md")));
        assert!(keep(Path::new("/project/.mdkb/memory/entries/a.md")));
    }

    #[test]
    fn test_classify_change_excludes_multiple_patterns() {
        let root = Path::new("/project");
        let collections: Vec<PathBuf> = vec![];
        let patterns = vec![
            "**/node_modules/**".to_string(),
            "**/dist/**".to_string(),
            "**/target/**".to_string(),
        ];
        let excludes = build_code_excludes(root, &patterns);

        assert_eq!(
            code_doc(
                Path::new("/project/node_modules/x/a.js"),
                &collections,
                &excludes
            ),
            (false, false)
        );
        assert_eq!(
            code_doc(
                Path::new("/project/dist/bundle.js"),
                &collections,
                &excludes
            ),
            (false, false)
        );
        assert_eq!(
            code_doc(
                Path::new("/project/target/debug/build.rs"),
                &collections,
                &excludes
            ),
            (false, false)
        );
        assert_eq!(
            code_doc(Path::new("/project/src/main.rs"), &collections, &excludes),
            (true, false)
        );
    }

    #[tokio::test]
    async fn test_memory_write_does_not_increment_access_count() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        // Create an entry
        server
            .memory_write(Parameters(MemoryWriteParams {
                triggers: None,
                id: "test-entry".to_string(),
                title: "Test Entry".to_string(),
                content: "Initial content".to_string(),
                source_file: None,
                entry_type: "topic".to_string(),
                tags: vec![],
                source_type: Some("user_statement".to_string()),
                ttl: None,
                due_in: None,
                relates: vec![],
                agent: None,
                on_conflict: None,
                root: None,
                dry_run: false,
            }))
            .await
            .expect("write should succeed");

        // Get access_count after creation
        let ctx_guard = server.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let entry_after_create =
            crate::store::memory::get_entry_without_tracking(&ctx.conn, "test-entry")
                .unwrap()
                .unwrap();
        let count_after_create = entry_after_create.access_count;
        drop(ctx_guard);

        // Update the entry (this should NOT increment access_count)
        server
            .memory_write(Parameters(MemoryWriteParams {
                triggers: None,
                id: "test-entry".to_string(),
                title: "Test Entry".to_string(),
                content: "Updated content".to_string(),
                source_file: None,
                entry_type: "topic".to_string(),
                tags: vec![],
                source_type: Some("user_statement".to_string()),
                ttl: None,
                due_in: None,
                relates: vec![],
                agent: None,
                on_conflict: None,
                root: None,
                dry_run: false,
            }))
            .await
            .expect("update should succeed");

        // access_count must not have changed
        let ctx_guard = server.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let entry_after_update =
            crate::store::memory::get_entry_without_tracking(&ctx.conn, "test-entry")
                .unwrap()
                .unwrap();
        assert_eq!(
            entry_after_update.access_count, count_after_create,
            "memory_write must not increment access_count (was {}, now {})",
            count_after_create, entry_after_update.access_count
        );
    }

    // Catches: standalone startup paths waiting for the indexing writer before
    // observing that its context is deliberately unavailable.
    #[tokio::test]
    async fn standalone_initializing_refuses_before_writer_admission() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Context::init(tmp.path()).unwrap();
        let writer =
            crate::store::mutation_lock::acquire_writer(&ctx.db_path, "startup indexing").unwrap();
        let server = McpServer::new(tmp.path().to_path_buf());
        server.doc_reindex_active.store(true, Ordering::Release);
        let ensure = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            server.ensure_context(),
        )
        .await;
        let take = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            server.init_and_take_for_reindex(),
        )
        .await;
        drop(writer);
        assert!(
            ensure
                .expect("ensure waited for initializing writer")
                .unwrap_err()
                .message
                .contains("initializing")
        );
        assert!(
            take.expect("take waited for initializing writer")
                .err()
                .unwrap()
                .message
                .contains("initializing")
        );
        assert!(server.ctx.lock().await.is_none());
    }

    #[tokio::test]
    async fn test_ensure_context_returns_error_during_doc_reindex() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");

        let server = McpServer::new(root);

        // Initialize context normally first
        server
            .ensure_context()
            .await
            .expect("initial ensure_context should succeed");

        // Simulate startup taking ctx for reindex
        server.doc_reindex_active.store(true, Ordering::Relaxed);
        {
            let mut ctx_guard = server.ctx.lock().await;
            let _taken = ctx_guard.take(); // take ctx out
        }

        // ensure_context should return an error, not hang or create a new ctx
        let result = server.ensure_context().await;
        assert!(
            result.is_err(),
            "ensure_context should fail during doc reindex"
        );
        let err_msg = format!("{:?}", result.unwrap_err());
        assert!(
            err_msg.contains("initializing"),
            "error should mention initializing, got: {}",
            err_msg
        );

        // ctx should still be None (no new ctx created)
        let ctx_guard = server.ctx.lock().await;
        assert!(
            ctx_guard.is_none(),
            "ctx should remain None while reindex is active"
        );
    }

    /// "Absolute" is what the host OS says it is. A Windows client sends
    /// `file:///C:/…`, and `/Users/me/project` is *not* absolute there — which
    /// is why this test asserted `None` on Windows until the fixture learned to
    /// speak the platform.
    #[test]
    fn test_uri_to_path_valid() {
        let (uri, expected) = if cfg!(windows) {
            ("file:///C:/Users/me/project", "C:/Users/me/project")
        } else {
            ("file:///Users/me/project", "/Users/me/project")
        };
        assert_eq!(uri_to_path(uri), Some(PathBuf::from(expected)));
    }

    /// The drive-letter test runs everywhere, so a change to it cannot hide
    /// behind the platform the developer happens to be on.
    #[test]
    fn a_drive_prefix_is_a_letter_then_a_colon() {
        assert!(has_drive_prefix("C:/Users"));
        assert!(has_drive_prefix("d:\\temp"));
        assert!(!has_drive_prefix("/Users/me"));
        assert!(!has_drive_prefix("1:/nope"));
        assert!(!has_drive_prefix("C"));
        assert!(!has_drive_prefix(""));
    }

    #[test]
    fn test_uri_to_path_no_scheme() {
        assert_eq!(uri_to_path("/Users/me/project"), None);
    }

    #[test]
    fn test_uri_to_path_http_scheme() {
        assert_eq!(uri_to_path("http://example.com"), None);
    }

    #[test]
    fn test_global_constructor() {
        let config = global_test_config();
        let registry = std::sync::Arc::new(RepoRegistry::new(config));
        let server = McpServer::global(registry);
        assert!(server.is_global());
    }

    #[test]
    fn test_standalone_not_global() {
        let root = tempfile::TempDir::new().unwrap();
        let server = McpServer::new(root.path().to_path_buf());
        assert!(!server.is_global());
    }

    #[tokio::test]
    async fn test_resolve_handle_standalone_shares_arcs() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).unwrap();
        let server = McpServer::new(root);

        let handle = server.resolve_handle(None).await.unwrap();
        // The handle's ctx and code_index must be the SAME Arcs as the server's
        assert!(Arc::ptr_eq(&handle.ctx, &server.ctx));
        assert!(Arc::ptr_eq(&handle.code_index, &server.code_index));
        assert!(Arc::ptr_eq(
            &handle.doc_reindex_active,
            &server.doc_reindex_active
        ));
    }

    #[tokio::test]
    async fn test_resolve_handle_global_single_root() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().to_path_buf();
        std::fs::create_dir_all(root.join(".mdkb")).unwrap();

        let config = global_test_config();
        let registry = Arc::new(RepoRegistry::new(config));
        registry.get_or_open(&root).unwrap();

        let server = McpServer::global(Arc::clone(&registry));
        // No root param, 1 root registered → auto-selects
        let handle = server.resolve_handle(None).await.unwrap();
        assert_eq!(
            handle.root,
            crate::domain::canonicalize_plain(&root).unwrap()
        );
    }

    #[tokio::test]
    async fn test_resolve_handle_global_no_roots() {
        let config = global_test_config();
        let registry = Arc::new(RepoRegistry::new(config));

        let server = McpServer::global(registry);
        let err = server.resolve_handle(None).await.unwrap_err();
        let message = format!("{err:?}");
        assert!(
            message.contains("No repos registered"),
            "message: {message}"
        );
        assert!(
            message.contains("provide MCP roots/list"),
            "message: {message}"
        );
    }

    #[tokio::test]
    async fn test_resolve_handle_global_multiple_roots_no_param() {
        let tmp1 = tempfile::tempdir().unwrap();
        let tmp2 = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp1.path().join(".mdkb")).unwrap();
        std::fs::create_dir_all(tmp2.path().join(".mdkb")).unwrap();

        let config = global_test_config();
        let registry = Arc::new(RepoRegistry::new(config));
        registry.get_or_open(tmp1.path()).unwrap();
        registry.get_or_open(tmp2.path()).unwrap();

        let server = McpServer::global(registry);
        let err = server.resolve_handle(None).await.unwrap_err();
        // The message, not `{err:?}`: the debug form escapes every backslash,
        // so a Windows path in it matches no path anybody can hand back.
        let text = err.message.to_string();
        // The contract is unchanged: a tool that reads one repo, given no
        // choice and several candidates, refuses and says which. Only the
        // wording moved, because a workspace holding a hierarchy can reach
        // dozens and the list is now capped.
        assert!(
            text.contains("2 repos are in scope"),
            "must state how many it could not choose between: {text}"
        );
        // Canonical, because that is what the registry keyed them under: the
        // Windows runner hands out a temp dir under the 8.3 name
        // `C:\Users\RUNNER~1\...`, and the long name is the only spelling
        // both sides share.
        let named = |p: &std::path::Path| {
            crate::domain::canonicalize_plain(p)
                .unwrap()
                .display()
                .to_string()
        };
        assert!(
            text.contains(&named(tmp1.path())) || text.contains(&named(tmp2.path())),
            "must name the roots it means: {text}"
        );
    }

    /// A scope that has no cross-repo answer must not be sent to the fan-out
    /// just because the selector happened to resolve to several repos.
    ///
    /// A `root`-less call from a workspace holding nested stores resolves to
    /// all of them, so deciding on that count alone answered `scope="code"`
    /// with "Specify a root" — to a caller who had named no root, and whose
    /// declared workspace was itself a store that `get` would have anchored
    /// to from the same position.
    #[tokio::test]
    async fn a_rootless_search_with_a_per_repo_scope_anchors_to_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let nested = workspace.join("nested");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&nested).unwrap();

        let registry = Arc::new(RepoRegistry::new(global_test_config()));
        registry.get_or_open(&workspace).unwrap();
        registry.get_or_open(&nested).unwrap();
        let workspace = crate::domain::canonicalize_plain(&workspace).unwrap();

        let server = McpServer::global(Arc::clone(&registry));
        server.declare_client_roots(vec![workspace.clone()]).await;

        let result = server
            .search(Parameters(SearchParams {
                patterns: None,
                path: None,
                regex: false,
                ignore_case: false,
                contract: None,
                query: "anything".to_string(),
                limit: 10,
                collection: None,
                include_superseded: false,
                scope: Some("code".to_string()),
                kind: None,
                file: None,
                min_confidence: None,
                since: None,
                threshold: None,
                root: None,
            }))
            .await;

        let text = match result {
            Ok(_) => String::new(),
            Err(e) => format!("{e:?}"),
        };
        assert!(
            !text.contains("Cross-repo search is not supported"),
            "the call named no root, so it must anchor rather than demand one: {text}"
        );
        assert!(
            !text.contains("repos are in scope"),
            "the declared workspace is itself a store and is the answer: {text}"
        );
    }

    /// An explicit `*` with a per-repo scope is a contradiction the caller
    /// stated, and it is still refused as one.
    #[tokio::test]
    async fn an_explicit_wildcard_with_a_per_repo_scope_is_still_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join(".mdkb")).unwrap();

        let registry = Arc::new(RepoRegistry::new(global_test_config()));
        registry.get_or_open(&root).unwrap();

        let server = McpServer::global(registry);
        let err = server
            .search(Parameters(SearchParams {
                patterns: None,
                path: None,
                regex: false,
                ignore_case: false,
                contract: None,
                query: "anything".to_string(),
                limit: 10,
                collection: None,
                include_superseded: false,
                scope: Some("code".to_string()),
                kind: None,
                file: None,
                min_confidence: None,
                since: None,
                threshold: None,
                root: Some("*".to_string()),
            }))
            .await
            .expect_err("a wildcard code search has no answer");

        assert!(
            format!("{err:?}").contains("Cross-repo search is not supported"),
            "{err:?}"
        );
    }

    /// A temp repo whose code index holds the functions in `source`; `None`
    /// leaves it without `code.sqlite`.
    fn repo_with_symbols(source: Option<&str>) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".mdkb")).unwrap();
        if let Some(source) = source {
            let src_dir = tmp.path().join("src");
            std::fs::create_dir_all(&src_dir).unwrap();
            std::fs::write(src_dir.join("lib.rs"), source).unwrap();
            let mut facade = IndexFacade::open_or_create(tmp.path().join(".mdkb/code.sqlite"))
                .expect("open code index");
            facade.index_directory(&src_dir).expect("index sources");
        }
        tmp
    }

    async fn wildcard_symbols(query: &str, repos: &[&tempfile::TempDir]) -> String {
        let registry = Arc::new(RepoRegistry::new(global_test_config()));
        for repo in repos {
            registry.get_or_open(repo.path()).unwrap();
        }
        let server = McpServer::global(registry);
        let result = server
            .search(Parameters(SearchParams {
                patterns: None,
                path: None,
                regex: false,
                ignore_case: false,
                contract: None,
                query: query.to_string(),
                limit: 20,
                collection: None,
                include_superseded: false,
                scope: Some("symbols".to_string()),
                kind: None,
                file: None,
                min_confidence: None,
                since: None,
                threshold: None,
                root: Some("*".to_string()),
            }))
            .await
            .expect("wildcard symbol search answers");
        format!("{result:?}")
    }

    /// Catches one large repo crowding out the others: five matches in the big
    /// repo yield three, and the small repo's hit is still listed, each tagged.
    #[tokio::test]
    async fn wildcard_symbols_take_three_hits_per_repo_tagged_with_the_repo() {
        let big = repo_with_symbols(Some(
            "pub fn handler_a() {}\npub fn handler_b() {}\npub fn handler_c() {}\n\
             pub fn handler_d() {}\npub fn handler_e() {}\n",
        ));
        let small = repo_with_symbols(Some("pub fn handler_z() {}\n"));

        let text = wildcard_symbols("handler", &[&big, &small]).await;

        let tag = |repo: &tempfile::TempDir| {
            repo.path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string()
        };
        assert_eq!(text.matches(&tag(&big)).count(), 3, "{text}");
        assert_eq!(text.matches(&tag(&small)).count(), 1, "{text}");
        assert!(text.contains("handler_z"), "{text}");
    }

    /// Catches empty confused with unreadable: a repo with no code index is
    /// named as not searched, and the searched count excludes it.
    #[tokio::test]
    async fn wildcard_symbols_report_a_repo_without_a_code_index_as_not_searched() {
        let indexed = repo_with_symbols(Some("pub fn needle() {}\n"));
        let bare = repo_with_symbols(None);

        let text = wildcard_symbols("needle", &[&indexed, &bare]).await;

        let bare_name = bare
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        assert!(text.contains("Not searched (1)"), "{text}");
        assert!(text.contains("no code index"), "{text}");
        assert!(text.contains(&bare_name), "{text}");
        assert!(text.contains("Searched 1 of 2"), "{text}");
    }

    /// Catches an accidental semantic fan-out: scope=duplicates with `*` is still refused.
    #[tokio::test]
    async fn an_explicit_wildcard_with_duplicates_scope_is_still_refused() {
        let repo = repo_with_symbols(None);
        let registry = Arc::new(RepoRegistry::new(global_test_config()));
        registry.get_or_open(repo.path()).unwrap();
        let err = McpServer::global(registry)
            .search(Parameters(SearchParams {
                patterns: None,
                path: None,
                regex: false,
                ignore_case: false,
                contract: None,
                query: "anything".to_string(),
                limit: 10,
                collection: None,
                include_superseded: false,
                scope: Some("duplicates".to_string()),
                kind: None,
                file: None,
                min_confidence: None,
                since: None,
                threshold: None,
                root: Some("*".to_string()),
            }))
            .await
            .expect_err("a wildcard duplicates search has no answer");
        assert!(
            format!("{err:?}").contains("Cross-repo search is not supported"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn test_resolve_handle_global_specific_root() {
        let tmp1 = tempfile::tempdir().unwrap();
        let tmp2 = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp1.path().join(".mdkb")).unwrap();
        std::fs::create_dir_all(tmp2.path().join(".mdkb")).unwrap();

        let config = global_test_config();
        let registry = Arc::new(RepoRegistry::new(config));
        registry.get_or_open(tmp1.path()).unwrap();
        registry.get_or_open(tmp2.path()).unwrap();

        let server = McpServer::global(registry);
        let handle = server
            .resolve_handle(Some(tmp2.path().to_str().unwrap()))
            .await
            .unwrap();
        assert_eq!(
            handle.root,
            crate::domain::canonicalize_plain(tmp2.path()).unwrap()
        );
    }

    #[tokio::test]
    async fn test_resolve_handle_rejects_wildcard_outside_search() {
        let config = global_test_config();
        let registry = Arc::new(RepoRegistry::new(config));
        let server = McpServer::global(registry);

        let err = server.resolve_handle(Some("*")).await.unwrap_err();
        assert!(
            format!("{:?}", err).contains("supported only by search"),
            "Should explain that wildcard roots are search-only: {:?}",
            err
        );
    }

    #[tokio::test]
    async fn test_cross_repo_search_standalone_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).unwrap();
        let server = McpServer::new(root);

        let result = server
            .search(Parameters(SearchParams {
                patterns: None,
                path: None,
                regex: false,
                ignore_case: false,
                contract: None,
                query: "test".to_string(),
                root: Some("*".to_string()),
                limit: 10,
                collection: None,
                include_superseded: false,
                scope: None,
                kind: None,
                threshold: None,
                file: None,
                min_confidence: None,
                since: None,
            }))
            .await;

        assert!(
            result.is_err(),
            "Cross-repo search should fail in standalone mode"
        );
    }

    #[tokio::test]
    async fn test_cross_repo_search_two_repos() {
        use std::time::Duration;

        // Set up two repos with documents
        let tmp1 = tempfile::tempdir().unwrap();
        let tmp2 = tempfile::tempdir().unwrap();
        let root1 = tmp1.path().to_path_buf();
        let root2 = tmp2.path().to_path_buf();

        crate::cli::handlers::handle_init(&root1).unwrap();
        crate::cli::handlers::handle_init(&root2).unwrap();

        // Add a collection and document to each repo
        {
            let ctx1 = crate::core::Context::open(&root1).unwrap();
            let docs_dir1 = root1.join("docs");
            std::fs::create_dir_all(&docs_dir1).unwrap();
            std::fs::write(
                docs_dir1.join("alpha.md"),
                "# Alpha\n\nAlpha content about widgets",
            )
            .unwrap();
            let now = chrono::Utc::now().timestamp();
            let coll1 = crate::domain::Collection {
                name: "docs".to_string(),
                path: "docs".to_string(),
                pattern: "**/*.md".to_string(),
                source: "manual".to_string(),
                created_at: now,
                updated_at: now,
            };
            crate::store::collections::add_collection(&ctx1.conn, &coll1).unwrap();
            crate::core::indexing::handle_update(&ctx1, &root1).unwrap();
        }
        {
            let ctx2 = crate::core::Context::open(&root2).unwrap();
            let docs_dir2 = root2.join("docs");
            std::fs::create_dir_all(&docs_dir2).unwrap();
            std::fs::write(
                docs_dir2.join("beta.md"),
                "# Beta\n\nBeta content about widgets",
            )
            .unwrap();
            let now = chrono::Utc::now().timestamp();
            let coll2 = crate::domain::Collection {
                name: "docs".to_string(),
                path: "docs".to_string(),
                pattern: "**/*.md".to_string(),
                source: "manual".to_string(),
                created_at: now,
                updated_at: now,
            };
            crate::store::collections::add_collection(&ctx2.conn, &coll2).unwrap();
            crate::core::indexing::handle_update(&ctx2, &root2).unwrap();
        }

        // Create global server with both repos
        let config = global_test_config();
        let registry = Arc::new(RepoRegistry::new(config));
        registry.get_or_open(&root1).unwrap();
        registry.get_or_open(&root2).unwrap();
        let server = McpServer::global(registry);

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            server.search(Parameters(SearchParams {
                patterns: None,
                path: None,
                regex: false,
                ignore_case: false,
                contract: None,
                query: "widgets".to_string(),
                root: Some("*".to_string()),
                limit: 10,
                collection: None,
                include_superseded: false,
                scope: None,
                kind: None,
                threshold: None,
                file: None,
                min_confidence: None,
                since: None,
            })),
        )
        .await
        .expect("timeout")
        .expect("cross-repo search failed");

        let text = extract_text(&result);
        // Should find results from both repos
        assert!(
            text.contains("alpha.md") || text.contains("beta.md"),
            "Should find docs from at least one repo: {}",
            text
        );
        assert!(
            text.contains("repo:"),
            "Should include repo provenance: {}",
            text
        );
    }

    #[tokio::test]
    async fn cross_repo_exact_phrase_outranks_weak_best_hit_in_larger_store() {
        let temp = tempfile::tempdir().unwrap();
        let weak = temp.path().join("a-weak");
        let exact = temp.path().join("z-exact");
        for (root, file, body, fillers) in [
            (
                &weak,
                "weak.md",
                "# Unrelated audit\n\nJev event logs describe a wake timer and an unrelated judge report.",
                20,
            ),
            (
                &exact,
                "exact.md",
                "# Jev wake judge\n\nJev wake judge is the named process.",
                0,
            ),
        ] {
            std::fs::create_dir_all(root).unwrap();
            crate::cli::handlers::handle_init(root).unwrap();
            let docs_dir = root.join("docs");
            std::fs::create_dir_all(&docs_dir).unwrap();
            std::fs::write(docs_dir.join(file), body).unwrap();
            for i in 0..fillers {
                std::fs::write(
                    docs_dir.join(format!("filler-{i}.md")),
                    "# Other\n\nNo matching terms.",
                )
                .unwrap();
            }
            let ctx = crate::core::Context::open(root).unwrap();
            let now = chrono::Utc::now().timestamp();
            crate::store::collections::add_collection(
                &ctx.conn,
                &crate::domain::Collection {
                    name: "docs".to_string(),
                    path: "docs".to_string(),
                    pattern: "**/*.md".to_string(),
                    source: "manual".to_string(),
                    created_at: now,
                    updated_at: now,
                },
            )
            .unwrap();
            crate::core::indexing::handle_update(&ctx, root).unwrap();
        }
        let registry = Arc::new(RepoRegistry::new(global_test_config()));
        registry.get_or_open(&weak).unwrap();
        registry.get_or_open(&exact).unwrap();
        let server = McpServer::global(registry);
        for query in ["Jev wake judge", "jev wake", "wake judge"] {
            let result = server
                .search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: query.to_string(),
                    root: Some("*".to_string()),
                    scope: Some("docs".to_string()),
                    limit: 2,
                    collection: None,
                    include_superseded: false,
                    kind: None,
                    threshold: None,
                    file: None,
                    min_confidence: None,
                    since: None,
                }))
                .await
                .unwrap();
            let output = extract_text(&result);
            assert!(
                output.find("exact.md").unwrap() < output.find("weak.md").unwrap(),
                "query={query}: {output}"
            );
        }
    }

    #[tokio::test]
    async fn cross_repo_exact_memory_outranks_weak_best_memory() {
        let temp = tempfile::tempdir().unwrap();
        let weak = temp.path().join("a-weak-memory");
        let exact = temp.path().join("z-exact-memory");
        for (root, id, title, body) in [
            (
                &weak,
                "weak-memory",
                "Unrelated audit",
                "Jev event logs describe a wake timer and an unrelated judge report.",
            ),
            (
                &exact,
                "exact-memory",
                "Jev wake judge",
                "Jev wake judge is the named process.",
            ),
        ] {
            std::fs::create_dir_all(root).unwrap();
            crate::cli::handlers::handle_init(root).unwrap();
            let mut config = crate::Config::default();
            config.search.auto_embed_memory = false;
            config.search.memory.min_recall_cosine = 0.0;
            config.save(root.join(".mdkb/config.toml")).unwrap();
            let ctx = crate::core::Context::open(root).unwrap();
            crate::core::memory::handle_memory_add(
                &ctx,
                id,
                title,
                "decision",
                None,
                body,
                None,
                None,
                None,
                None,
                &[],
                None,
                None,
                false,
            )
            .unwrap();
        }
        let registry = Arc::new(RepoRegistry::new(global_test_config()));
        registry.get_or_open(&weak).unwrap();
        registry.get_or_open(&exact).unwrap();
        let server = McpServer::global(registry);
        for query in ["Jev wake judge", "jev wake", "wake judge"] {
            let result = server
                .search(Parameters(SearchParams {
                    patterns: None,
                    path: None,
                    regex: false,
                    ignore_case: false,
                    contract: None,
                    query: query.to_string(),
                    root: Some("*".to_string()),
                    scope: Some("memory".to_string()),
                    limit: 2,
                    collection: None,
                    include_superseded: false,
                    kind: None,
                    threshold: None,
                    file: None,
                    min_confidence: None,
                    since: None,
                }))
                .await
                .unwrap();
            let output = extract_text(&result);
            assert!(
                output.find("exact-memory").unwrap() < output.find("weak-memory").unwrap(),
                "query={query}: {output}"
            );
        }
    }

    /// Backward compatibility: standalone mode (no --global) works exactly as before.
    #[tokio::test]
    async fn test_backward_compat_standalone_search() {
        use std::time::Duration;

        let temp_dir = tempfile::tempdir().unwrap();
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).unwrap();

        // Add a doc
        let ctx = crate::core::Context::open(&root).unwrap();
        let docs_dir = root.join("docs");
        std::fs::create_dir_all(&docs_dir).unwrap();
        std::fs::write(
            docs_dir.join("readme.md"),
            "# Hello\n\nBackward compat test",
        )
        .unwrap();
        let now = chrono::Utc::now().timestamp();
        let coll = crate::domain::Collection {
            name: "docs".to_string(),
            path: "docs".to_string(),
            pattern: "**/*.md".to_string(),
            source: "manual".to_string(),
            created_at: now,
            updated_at: now,
        };
        crate::store::collections::add_collection(&ctx.conn, &coll).unwrap();
        drop(ctx);
        {
            let ctx = crate::core::Context::open(&root).unwrap();
            crate::core::indexing::handle_update(&ctx, &root).unwrap();
        }

        // Standalone server — no registry, no root param
        let server = McpServer::new(root);
        assert!(!server.is_global());

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            server.search(Parameters(SearchParams {
                patterns: None,
                path: None,
                regex: false,
                ignore_case: false,
                contract: None,
                query: "backward".to_string(),
                root: None, // no root param — standalone
                limit: 10,
                collection: None,
                include_superseded: false,
                scope: None,
                kind: None,
                threshold: None,
                file: None,
                min_confidence: None,
                since: None,
            })),
        )
        .await
        .expect("timeout")
        .expect("search failed");

        let text = extract_text(&result);
        assert!(
            text.contains("readme.md"),
            "Should find doc in standalone mode: {}",
            text
        );
    }

    /// Global mode with specific root param routes to the right repo.
    #[tokio::test]
    async fn test_global_mode_specific_root_search() {
        use std::time::Duration;

        let tmp1 = tempfile::tempdir().unwrap();
        let tmp2 = tempfile::tempdir().unwrap();
        let root1 = tmp1.path().to_path_buf();
        let root2 = tmp2.path().to_path_buf();

        crate::cli::handlers::handle_init(&root1).unwrap();
        crate::cli::handlers::handle_init(&root2).unwrap();

        // Add doc only to repo2
        {
            let ctx = crate::core::Context::open(&root2).unwrap();
            let docs_dir = root2.join("docs");
            std::fs::create_dir_all(&docs_dir).unwrap();
            std::fs::write(docs_dir.join("unique.md"), "# Unique\n\nOnly in repo2").unwrap();
            let now = chrono::Utc::now().timestamp();
            let coll = crate::domain::Collection {
                name: "docs".to_string(),
                path: "docs".to_string(),
                pattern: "**/*.md".to_string(),
                source: "manual".to_string(),
                created_at: now,
                updated_at: now,
            };
            crate::store::collections::add_collection(&ctx.conn, &coll).unwrap();
            drop(ctx);
            let ctx = crate::core::Context::open(&root2).unwrap();
            crate::core::indexing::handle_update(&ctx, &root2).unwrap();
        }

        let config = global_test_config();
        let registry = Arc::new(RepoRegistry::new(config));
        registry.get_or_open(&root1).unwrap();
        registry.get_or_open(&root2).unwrap();
        let server = McpServer::global(registry);

        // Search with root pointing to repo2
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            server.search(Parameters(SearchParams {
                patterns: None,
                path: None,
                regex: false,
                ignore_case: false,
                contract: None,
                query: "unique".to_string(),
                root: Some(root2.to_string_lossy().to_string()),
                limit: 10,
                collection: None,
                include_superseded: false,
                scope: None,
                kind: None,
                threshold: None,
                file: None,
                min_confidence: None,
                since: None,
            })),
        )
        .await
        .expect("timeout")
        .expect("search with root failed");

        let text = extract_text(&result);
        assert!(
            text.contains("unique.md"),
            "Should find doc in targeted repo: {}",
            text
        );
    }

    #[tokio::test]
    async fn test_memory_write_batch_creates_multiple_entries() {
        use super::super::tools::MemoryWriteBatchEntry;

        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let result = server
            .memory_write_batch(Parameters(MemoryWriteBatchParams {
                entries: vec![
                    MemoryWriteBatchEntry {
                        triggers: None,
                        id: "batch-a".to_string(),
                        title: "Batch A".to_string(),
                        content: "Content A".to_string(),
                        source_file: None,
                        entry_type: "topic".to_string(),
                        tags: vec!["test".to_string()],
                        source_type: Some("user_statement".to_string()),
                        ttl: None,
                        due_in: None,
                        relates: vec![],
                        agent: None,
                        on_conflict: None,
                    },
                    MemoryWriteBatchEntry {
                        triggers: None,
                        id: "batch-b".to_string(),
                        title: "Batch B".to_string(),
                        content: "Content B".to_string(),
                        source_file: None,
                        entry_type: "decision".to_string(),
                        tags: vec![],
                        source_type: Some("user_statement".to_string()),
                        ttl: None,
                        due_in: None,
                        relates: vec![],
                        agent: None,
                        on_conflict: None,
                    },
                ],
                root: None,
                dry_run: false,
            }))
            .await
            .expect("batch write should succeed");

        let text = extract_text(&result);
        assert!(
            text.contains("Created memory entry: batch-a"),
            "Should contain batch-a: {text}"
        );
        assert!(
            text.contains("Created memory entry: batch-b"),
            "Should contain batch-b: {text}"
        );

        // Verify entries exist in DB
        let ctx_guard = server.ctx.lock().await;
        let ctx = ctx_guard.as_ref().unwrap();
        let a = crate::store::memory::get_entry_without_tracking(&ctx.conn, "batch-a")
            .unwrap()
            .expect("batch-a should exist");
        let b = crate::store::memory::get_entry_without_tracking(&ctx.conn, "batch-b")
            .unwrap()
            .expect("batch-b should exist");
        assert_eq!(a.title, "Batch A");
        assert_eq!(b.title, "Batch B");
        assert_eq!(b.entry_type, crate::store::memory::EntryType::Decision);
    }

    #[tokio::test]
    async fn test_memory_write_batch_empty_fails() {
        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let result = server
            .memory_write_batch(Parameters(MemoryWriteBatchParams {
                entries: vec![],
                root: None,
                dry_run: false,
            }))
            .await;

        assert!(result.is_err(), "empty batch should fail");
    }

    #[tokio::test]
    async fn test_memory_write_batch_over_limit_fails() {
        use super::super::tools::MemoryWriteBatchEntry;

        let temp_dir = tempfile::tempdir().expect("Failed to create temp dir");
        let root = temp_dir.path().to_path_buf();
        crate::cli::handlers::handle_init(&root).expect("Failed to init mdkb");
        let server = McpServer::new(root);

        let entries: Vec<MemoryWriteBatchEntry> = (0..21)
            .map(|i| MemoryWriteBatchEntry {
                triggers: None,
                id: format!("over-{i}"),
                title: format!("Over {i}"),
                content: format!("Content {i}"),
                source_file: None,
                entry_type: "topic".to_string(),
                tags: vec![],
                source_type: Some("user_statement".to_string()),
                ttl: None,
                due_in: None,
                relates: vec![],
                agent: None,
                on_conflict: None,
            })
            .collect();

        let result = server
            .memory_write_batch(Parameters(MemoryWriteBatchParams {
                entries,
                root: None,
                dry_run: false,
            }))
            .await;

        assert!(result.is_err(), "over-limit batch should fail");
    }

    // --- relative_time_ago tests ---

    #[test]
    fn test_relative_time_ago_seconds() {
        let now = chrono::Utc::now().timestamp();
        assert_eq!(relative_time_ago(now - 30), "just now");
        assert_eq!(relative_time_ago(now), "just now");
        assert_eq!(relative_time_ago(now - 59), "just now");
    }

    #[test]
    fn test_relative_time_ago_minutes() {
        let now = chrono::Utc::now().timestamp();
        assert_eq!(relative_time_ago(now - 120), "2m ago");
        assert_eq!(relative_time_ago(now - 3500), "58m ago");
    }

    #[test]
    fn test_relative_time_ago_hours() {
        let now = chrono::Utc::now().timestamp();
        assert_eq!(relative_time_ago(now - 3600), "1h ago");
        assert_eq!(relative_time_ago(now - 7200), "2h ago");
        assert_eq!(relative_time_ago(now - 23 * 3600), "23h ago");
    }

    #[test]
    fn test_relative_time_ago_days() {
        let now = chrono::Utc::now().timestamp();
        assert_eq!(relative_time_ago(now - 86400), "1d ago");
        assert_eq!(relative_time_ago(now - 6 * 86400), "6d ago");
    }

    #[test]
    fn test_relative_time_ago_weeks() {
        let now = chrono::Utc::now().timestamp();
        assert_eq!(relative_time_ago(now - 14 * 86400), "2w ago");
        assert_eq!(relative_time_ago(now - 27 * 86400), "3w ago");
    }

    #[test]
    fn test_relative_time_ago_months() {
        let now = chrono::Utc::now().timestamp();
        assert_eq!(relative_time_ago(now - 45 * 86400), "1mo ago");
        assert_eq!(relative_time_ago(now - 180 * 86400), "6mo ago");
        assert_eq!(relative_time_ago(now - 364 * 86400), "12mo ago");
    }

    #[test]
    fn test_relative_time_ago_years() {
        let now = chrono::Utc::now().timestamp();
        assert_eq!(relative_time_ago(now - 366 * 86400), "1y ago");
        assert_eq!(relative_time_ago(now - 730 * 86400), "2y ago");
    }

    #[test]
    fn test_relative_time_ago_future() {
        let now = chrono::Utc::now().timestamp();
        // Future timestamps should still say "just now"
        assert_eq!(relative_time_ago(now + 1000), "just now");
    }
}

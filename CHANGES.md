# Changelog

## 4.2.0 (2026-12-24)

### New features

- **Optional RPC phase timings.** Set `MDKB_DISPATCH_TIMING=1` on the daemon
  to record routed memory additions, updates and prompt hooks in
  `dispatch-timing.jsonl` in the daemon home. The file resets at 1 MiB. It
  contains no request bodies, paths or error messages. Times exclude socket
  delivery and the diagnostic write itself.

- **Portable project knowledge snapshots.** `mdkb snapshot export <file>`
  transfers root-local indexed documents and memory in one JSON file.
  `mdkb snapshot import <file> --root <path>` relocates the index for a worker;
  `--merge` adds handback changes without deleting archive-only entries. Newer
  timestamps win, and equal-time authored conflicts keep both versions with
  stable conflict keys. Export is non-overwriting and imports are atomic.
  The source-code index and relationship tables are not included.

### Fixes

- **Windows snapshots retain root-local knowledge.** Export compares plain and
  extended-length path spellings consistently, including indexed files that
  are not present locally. Public Windows CI found the missing collection.

- **Timing logs can reset their size cap on Windows.** The log uses a writable
  handle for truncation and seeks to the end before writing. Public Windows CI
  caught an access-denied error in the capped-log regression test.

- **Exact symbol searches prefer matching file names.** Without a path
  filter, exact lookups now prefer matching file stems and then shallower
  matching paths before limiting results. Explicit path searches, fuzzy results
  and graph resolution keep their previous order.

- **Code indexing groups oversized-file warnings.** Each pipeline run now reports the
  count, size limit and largest example once across all reader threads.
  File read errors remain separate.

- **Signed macOS release binaries.** The release workflow signs the arm64 and
  x64 binaries with the maintainer's Developer ID before publishing them.

- **Memory writes no longer wait for the watcher to compute document vectors.**
  The operational review reproduced an 11.85-second lock wait while indexing
  300 documents. The watcher now computes vectors outside the repository lock
  and checks that the content and model still match before saving them.

- **The document watcher pauses when no collections are registered.** The
  operational review found repeated full updates every 30 seconds. The watcher
  now checks for registrations and enabled conventions without repeating the
  full update. It keeps memory sync active and refreshes file routing when
  document indexing resumes. A restart test also found a missed registration
  after an empty scan while the watcher was stopped.

- **Scoped source searches skip unrelated directory trees.** The operational
  review found that a single-file search visited the whole repository. Both
  search passes now prune unrelated branches. Missing-path hints stay inside
  the repository, and binary skips no longer hide other scan errors. An
  independent regression test also found that an unreadable ignored directory
  could look empty. These searches now report partial coverage.

- **Routed memory writes leave SQLite ownership with the daemon.** Wave validation
  found that checking embedding feedback in the CLI created local WAL/SHM files.
  The daemon now returns the warning with its acknowledgement, so the CLI prints
  it without opening the store.

- **Snapshot handback keeps unchanged superseded memory entries.** The snapshot
  review found that an equal-time conflict in their replacement could reject
  the whole handback. Unchanged archive entries now keep their original
  supersession reference while both replacement versions survive.

- **Memory writes identify deferred embeddings.** The release review found that
  a rewrite could commit its new text without a replacement vector and still
  report ordinary success. CLI, daemon-routed CLI, and MCP writes now give the
  same warning with `mdkb update --reembed` as the repair command. Response
  shapes stay unchanged.

- **Embedding rebuilds warn before a retry can discard vectors.** The release
  review found that model and settings mismatches gave the same retry advice
  as missing vectors.

- **Rust call targets agree across nested source layouts.** The release review
  found that example crates and repeated `src` components gave indexing and
  resolution different addresses; crate-qualified calls now use the innermost
  source root without losing the crate prefix.

- **Rust module-relative calls select their named module.** The release review
  found missing or ambiguous edges for nested `self` and `super` paths; these
  now resolve without falling back to same-named functions.

- **Incomplete embedding rebuilds report the document errors.** The release
  review found that the retry message gave only a count.

- **Incomplete embedding rebuilds no longer redo code vectors on each retry.**
  The release review found this during a retry with a missing document body.

- **Memory file updates regain their semantic vectors during sync.** A
  hand-edited memory no longer waits for a second update before semantic recall
  can find it. The release review found the missing backfill.

- **Interrupted embedding rebuilds resume without discarding finished work.**
  A retry keeps completed document and memory vectors when the pending model,
  chunking, and session-embedding settings still match. An incompatible or
  ambiguous partial generation starts over. Queries cannot use the partial
  generation; malformed configuration and incomplete rebuilds report an error
  rather than marking it ready. Stale code vectors are rebuilt as well. Caught
  by the interrupted-rebuild integration tests.

- **Local memory rewrites refresh embeddings.** With auto-embedding enabled
  and the model cached, changing a memory entry's title or content replaces
  its old vector, just as an MCP write does. Found by the Linux CLI/MCP parity
  test with an offline model cache.

## 4.1.0 (2026-11-30)

MCP fixes found from a Grok session: a client that declares no roots now works
in the directory it launched `mdkb mcp` from, `get` resolves the same
references as the CLI, and refusals say which argument to change.

### Added

- **Debug event log for mdkb development.** `[telemetry] debug_events = true`
  in `~/.mdkb/daemon.toml` (or `MDKB_DEBUG_TELEMETRY=1`) appends one JSON line
  per call to `~/.mdkb/debug-events/<UTC day>.jsonl`: every CLI command, MCP
  tool call and daemon RPC, with the query text, the agent session, the
  latency, the error and the result count. The existing query telemetry records
  only hook recall, without text or session, so a 67% zero-result rate could
  not be explained. Off by default; days beyond `retention_days` are deleted;
  `mdkb status` shows when it is on. Requested by the maintainer (story
  096-8769).

### Fixed

- **A client with no roots works in the directory it launched `mdkb mcp`
  from.** Grok 1.0.92 declares no `roots` capability and answers `roots/list`
  with an empty list. In that case a `root`-less call meant every store that
  other sessions had opened in the daemon. Single-repository tools refused
  with "9 repos are in scope", and knowledge search ranked unrelated
  repositories first. The launch directory is now the scope. Through the daemon,
  the proxy passes it in the `initialize` `_meta` key `dev.mdkb/launchDir`.
  Declared roots still replace it. Found by the maintainer from a Grok session
  in ego; the `roots/list` exchange was captured on the wire (story 103-87e5).
- **MCP `get` resolves the same document references as CLI `get`.** MCP `get`
  had its own resolver that stopped after the numeric id and the
  collection-relative path. So `docs/integrations/protocol-filter.md` returned
  "Not found" over MCP, and the CLI returned the document. Both now use one
  resolver, which also accepts `collection:path` and a missing `.md`. An
  absolute path also selects its own store, so `root` is not necessary for it.
  Found by the maintainer from the same Grok session (story 098-3807).
- **MCP `get` says why it found nothing.** A bare "Not found" was the answer
  for an unknown id, for a path form the resolver did not try, and for a source
  file that was never a document. For a file in the repository, the message now
  names the source search that reads it. For an unknown id, it lists the forms
  tried and says that the same id will not succeed (story 099-76f3).
- **MCP input refusals use the invalid-params code.** Every MCP refusal was
  JSON-RPC `-32603` (internal error): a bad `root`, a scope that cannot fan
  out, an unknown graph direction, a document that does not exist. The caller
  could not tell a bad argument from a broken store. These refusals are now
  `-32602`. A store that cannot be opened, and other failures of the server,
  stay `-32603`. On the daemon socket, `-32602` already meant "nothing was
  written", so CLI fallback is unchanged (story 100-6cf8).
- **The single-repository refusal stops suggesting `root="*"`.** When more
  than five stores were in scope, `get` and the other single-repository tools
  ended their refusal with `root="*" searches them all`, an argument that they
  refuse. The refusal now points at the `repos` tool for the full list
  (story 101-645e).
- **Search and `get` stop giving results that look like answers but are not.**
  A source search of a gitignored path scanned zero files and reported
  `complete`. Now it reports `partial`, counts the excluded files in
  `excluded_by_policy`, and names the ignore rule. A source path that does not
  exist no longer gives `os error 2`: the message says that the path is not in
  the repository and names a file with the same stem (`protocol_filter` →
  `protocol_filter.rs`). MCP `get` `format: "summary"` now returns the title
  and first paragraph of a document too, and an unknown format is refused with
  the accepted list. The `patterns` refusal names the scope of the call, and a
  symbol search for a phrase points at the `source` and `docs` scopes instead
  of "try a shorter name" (story 102-fab0).
- **The launch-directory scope is set before the first MCP call.** It was set
  in the `initialized` notification handler, which rmcp runs as its own task,
  so a very fast first `tools/call` could still see no scope. It is now set in
  `initialize`, which completes before the client may send a request. Found in
  review; not reproduced by a run (story 105-d3d4).
- **MCP `get` `format` works for lists and globs.** `format: "summary"` now
  shapes each document of a comma list or glob. `format: "history"` reads one
  memory entry, so on a list or glob it is refused instead of ignored
  (story 104-328b).

## 4.0.0 (2026-11-23)

A major version for the command-line and configuration changes that 3.16.0
already shipped: removed and renamed commands (`experiment`, the `search` file
filter, the overlapping read commands) and removed `daemon.toml` keys
(`socket_path`). Scripts written against 3.14 need the replacements listed
under 3.16.0 and 3.15.0 below.

### Added

- **Grok CLI and Antigravity CLI (`agy`) setup.** `mdkb setup mcp grok|agy`
  registers the MCP server (`~/.grok/config.toml`,
  `~/.gemini/config/mcp_config.json`); `mdkb setup hooks agy` adds an mdkb hook
  group to `~/.gemini/config/hooks.json`, and `mdkb hook agy <event>` speaks
  agy's own hook protocol, so memory warmup and prompt recall reach an agy model
  (prompt recall runs once per prompt, not before every model call). `mdkb setup
  hooks grok` registers the tool and stop hooks only: Grok drops session and
  prompt hook context, and it refuses while Grok already runs the Claude Code
  hooks. Each has a matching `setup remove`. Measured on grok 1.0.89 and agy
  1.5.10 (story 095-9bbf).

### Changed

- **Automatic re-embedding uses two threads.** The background migration that
  follows a model change ran with half the cores (7 of 14); migrating every
  store kept the machine busy for hours. It now uses the default ONNX budget of
  two threads (`MDKB_ORT_THREADS` still overrides it). A store takes about
  2.8x longer and costs less CPU in total. Reported by the maintainer.

### Fixed

- **Repositories without `.mdkb/config.toml` migrate to the `daemon.toml`
  model.** The background migration and `update --reembed` fell back to the
  built-in MiniLM for such a repository, while search used the model chosen in
  `~/.mdkb/daemon.toml`. The daemon refused the migration every time it opened
  the store ("embedding configuration changed"), so the store stayed
  lexical-only. Both now use the machine-wide model when the repository has no
  config file. Found by the maintainer while switching every repository to
  Granite (story 094-9a63).

## 3.16.0 (2026-11-23)

First public release since 3.14.0. It publishes the changes of 3.15.0 below,
which was not released separately.

### Added

- **One embedding model for every repository, set once.** `[embedding] model`
  in `~/.mdkb/daemon.toml` selects the model of every repository whose
  `.mdkb/config.toml` does not choose one; a repository's own choice still wins.
  The Granite floor defaults follow the effective model, also for a repository
  with no config file. Changing it makes the affected stores' vectors stale, and
  the daemon rebuilds them in the background. Processes started by `cargo test`
  and `cargo run` here ignore the key. Requested by the maintainer
  (story 094-9a63).

- **Query telemetry can be enabled for every repository on the machine.**
  `~/.mdkb/daemon.toml` `[telemetry]` accepts `query_events` and
  `retention_days`. A repository that tracks `.mdkb/config.toml` in Git can
  now record query events without a commit that enables telemetry for every
  team member. The order is: default, then `daemon.toml`, then the
  repository's own `[telemetry]` keys, key by key; a repository that sets
  `query_events = false` stays disabled. `mdkb status` reports the
  merged value. Found by the maintainer when telemetry could not be enabled
  in a team repository (story 083-74c1).

- **`memory audit` reports dead symbols.** An entry that cites a backticked
  `Type::method` or `function()` which the code index no longer defines and no
  tracked source mentions is listed as `dead_symbol_reference`. A standard
  library method is not reported, because the source still uses it. The pass
  runs only with a code index newer than HEAD in a git repository; otherwise
  `symbol_check_skipped` names the reason (story 081-1642).

- **`mdkb coupling --docs` pairs documents with the source they change
  with.** Plain `coupling` drops every file the code index does not parse, so
  documents never appeared. The new report lists document <-> source pairs
  and marks a pair `drifted` when the source changed after the document last
  did. Changelogs, `llms.txt`, todo, stories, plans and the memory projection
  are skipped. On mdkb's own history: 37 pairs, 14 drifted, 3 judged noise
  (story 081-1642).

### Breaking changes

- **Status, indexing and top-level commands are consolidated.** Found by the
  owner review of the 079 consolidation, 2026-11-22 (story 093-1e8d). Use the
  replacement names below; unsupported old forms fail with a one-line `Run:`
  error that prints the replacement with your arguments.
  - `mdkb status` replaces `stats`, `code info`, `daemon status` and
    `metrics status`. `--format json` is one object that keeps every `stats`
    key at the same path and adds `daemon` and `telemetry`. Every line that
    is not healthy ends with the command that fixes it. Outside a repository
    it prints the daemon section only.
  - `mdkb doctor --full` replaces `setup check`; it prints the distiller probe
    result and still exits non-zero on an error finding.
  - `mdkb update` replaces `code index`, `code init`, `embed` and
    `session index`: `--code [--force]`, `--sessions`, `--reembed` and
    `--collection NAME` (embed one collection, the only way to embed
    `claude_sessions`). There is no `--embed` flag: `update` already embeds.
  - `mdkb code dup` and `mdkb code coupling` replace `dup` and `coupling`;
    `coupling --docs` is now `mdkb graph coupling`.
  - `mdkb memory import --journal PATH` (a file or a directory) replaces
    `journal import` and `journal import-all`.
  - `rm` removes things everywhere (`collection rm`, `memory rm`,
    `evolve unlink`); `remove` and `delete` still work as hidden aliases.
  - `mdkb evolve link NEW RELATION OLD` replaces `evolve supersedes`,
    `updates`, `corrects`, `retracts` and `extends`; `evolve unlink ID`
    replaces `evolve remove`.
  - `--root` is accepted by every command in any position. Only search
    commands fan out over several repos; the others need one.
  - The TUICommander dashboard plugin reads `mdkb status` (version 1.5.0).

- **`mdkb experiment` is removed.** No search, recall or hook ever assigned a
  query to a variant or recorded a result, so `experiment status` always
  reported `n=0` and `end` never found a winner. The `create`, `status`,
  `end`, `cancel` and `list` subcommands are gone; compare configurations
  with `mdkb eval recall` or the developer telemetry profile. Existing
  `experiments*` tables in older stores are left in place and no longer
  read. Found by the 2026-11-22 documentation coverage audit (story
  084-ce57).

- **Overlapping CLI commands are removed.** Each removed name now fails and
  names its replacement:
  `mget` → `get PATTERN` (now with `--collection`);
  `history`, `current`, `superseded-by` → `evolve history|current|superseded-by`;
  `hook status` → `doctor` or `stats`.
  `memory search` and `search --file` stay until the Wiz bridge and the MCP
  `file` parameter move with them. Found by the 2026-11-21 command audit
  (story 079-c50c).

- **`search`, `code search` and `code grep` replace `search --scope`.** A
  model does not guess `--scope`, so each thing you look for has its own
  command. `search QUERY...` returns documents and memory as two groups with
  their own limits and joins unquoted words; `--docs`, `--memory` and
  `--entry-type` pick a group. `code search NAME` finds symbols (fuzzy, exact
  names first; `-k`, `--path`, `--exact`, `--semantic`). `code grep PATTERN`
  reads live source lines (`-e`, `--regex`, `-i`, `--path`); `--literals` reads
  indexed AST literals. `code find` is a hidden alias of `code search --exact`
  and its `--file` fails with the `--path` form. `memory search` is the same
  code path as `search --memory`. Removed from `search`: `-e`, `--regex`, `-i`,
  `-k`, `--path`, `--search-contract`, and the literal group in the default
  result. JSON of `search` is one shape, `{"documents": [...], "memory":
  [...]}`; the `text` key and the `{scope, hits}` envelope are gone.
  `search --scope NAME` stays as a hidden flag that maps every MCP scope name
  to the new commands, because MCP and the Wiz bridge use those names. The
  top-level `mget`, `history`, `current` and `superseded-by` are now unknown
  commands that name their replacement. Found by the owner review of the 079
  consolidation, 2026-11-22 (story 091-ba1b).

- **Every usage error is one line that names the command that works.** The
  form is `error: <what is wrong>. Run: <command>`, with no usage block, exit
  2 (runtime failures stay exit 1), and `{"error", "run"}` under `--format
  json`. A flag that belongs to another command names it and rewrites the
  command (`--entry-type belongs to memory search`). An unknown command goes
  through a table of typical guesses (`grep` → `code grep`, `find` → `code
  search`, `index` → `update`, `show` → `get`, `delete` → `memory rm`), then
  edit distance. `search` prints a `code search` hint on stderr when it finds
  nothing or the query looks like an identifier. Found by the owner review of
  the 079 consolidation, 2026-11-22 (story 091-ba1b).

- **Internal commands leave `--help`.** `hook`, `serve`, `mcp`, `eval`,
  `memory curate-priors`, `memory propose` and `code parse` still run but are
  hidden, as is `surface`, which now prints the "MCP <-> CLI" section of
  `mdkb cheatsheet`. The LLM guide moved from `--help` into `cheatsheet`, which
  is rewritten for the new commands; `schema` leaves out hidden commands.
  Found by the owner review of the 079 consolidation, 2026-11-22 (story
  091-ba1b).

### Changed

- **`serve --https` keeps its certificate in `~/.mdkb/certs`.** It used the
  platform config directory (`~/Library/Application Support/mdkb/certs` on
  macOS, `~/.config/mdkb/certs` on Linux), the only mdkb state outside
  `~/.mdkb`. The first `serve --https` start after the upgrade writes a new
  certificate there; delete the old directory by hand (story 089-0118).

### Fixed

- **`search --scope knowledge` no longer drops memory when many documents
  match.** Documents and memory shared one limit with documents first, so a
  query with `limit` or more matching documents returned zero memory hits. The
  CLI and the MCP `search` tool now return up to `limit` documents, then up to
  `limit` memory entries; `truncated` is true when either corpus had more.
  Found by the review of the CLI simplification proposal, 2026-11-22 (story
  092-9289).

- **The daemon starts from the home directory.** `serve --daemon`,
  `serve --global`, `daemon status|stop|restart` and `repos *` anchor no store,
  but the guard against anchoring one in `~` refused them too, so a daemon
  that an agent spawned from its home directory exited at once and MCP
  failed. Found by the 2026-11-22 documentation coverage audit (story
  090-a611).

- **`socket_path` in `daemon.toml` no longer breaks `mdkb mcp`.** The daemon
  always bound `~/.mdkb/daemon.sock`, but the `mdkb mcp` proxy dialled the
  configured `socket_path`, so every MCP session failed with "daemon did not
  become reachable". The key is removed: the proxy now dials the socket the
  daemon binds, a `daemon.toml` that still has the key loads with a warning,
  and `mdkb mcp --socket` stays as the one-off override. Found by the
  2026-11-22 documentation coverage audit (story 085-6db4).

- **`code init` and `--profile-dir` help name what they do.** `code init`
  said it creates `.mdkb/code/`; it creates `.mdkb/code.sqlite`.
  `setup hooks claude --profile-dir` and `setup remove hooks claude
  --profile-dir` said the default is `~/.claude`; `$CLAUDE_CONFIG_DIR` comes
  first when it is set. Found by the 2026-11-22 documentation coverage audit
  (stories 087-51ca, 088-6067).
- **`serve --https` renews its self-signed certificate.** It reused the
  cached `server.pem` whenever the file existed, so a year after first use
  every TLS client failed on the expired certificate. It now replaces a
  certificate that has expired, expires within 30 days or cannot be read.
  Found by the 2026-11-22 documentation coverage audit (story 086-28d6).

## 3.15.0 (2026-11-21)

### Added

- **CLI `graph` reads the memory graph and other repositories.** `graph links|backlinks --scope memory` walks `memory link` edges, as MCP `graph` with `scope: memory` does, and `graph --root NAME` reads one other known repository (story 078-fba4).

- **Choose an embedding model per store.** MiniLM remains the English default;
  `embedding.model = "granite107m"` selects the pinned multilingual FP32 encoder.
  Model identity now guards documents, chunks, memories and code vectors.
  Encountering an incompatible writable store schedules a background full model
  migration, without making the user run a recovery command. Serving keeps
  lexical retrieval available and never uses incompatible or partial vectors.
  Heavy migrations are serialized within the process; later encounters retry
  interrupted work. `mdkb embed --reembed` remains available for explicit full
  rebuilds. Regeneration preserves source content. Proven legacy MiniLM vectors
  remain usable; ambiguous or mixed legacy data requires safe regeneration. Stats and doctor
  expose stale and pending identities. Production reranking and its configuration
  have been removed. An isolated recall
  comparison found that the MiniLM memory threshold admitted unrelated Granite
  context: Granite now uses a provisional model-specific memory default for
  sigil recall and explicit memory search, while explicit thresholds are
  preserved. The default does not eliminate false admissions. Requested by the maintainer (story 058-0ed6).

- **`mdkb repos prune [PATH...] [--dry-run]` removes missing repositories from
  the registry.** A repository whose directory was deleted while the daemon ran
  stayed in `repos list` as Gone until the daemon restarted. The command asks
  the running daemon, which drops the Gone roots from its map and `repos.json`
  together. It removes only roots whose directory is gone. With no PATH every
  Gone root is removed and other roots are skipped silently. With PATHs, a path
  that exists, has no store, cannot be read or is unknown is refused and
  reported, the Gone paths of the same selection are still removed, and the
  exit status is non-zero. `--dry-run` changes nothing; `--format json` reports
  `removed` and `refused`. No repository, store or index is deleted, and
  hand-written scopes and `daemon.toml` stay. A write failure is an error, and
  the daemon keeps the root. With no daemon, or a daemon that predates the
  command, the command changes nothing and says what to do next. On Unix,
  install this build and run `mdkb daemon restart`; other platforms have no
  daemon to prune. Found by the maintainer
  (story 051-b9c6).

### Fixed

- **`repos prune` removes repositories without a store, and an empty `.mdkb`
  no longer counts as a store.** Scratch repositories that ran
  real agents had their store deleted by a cleanup that left an empty `.mdkb`
  folder. `repos list` showed them as NoStore, but the registry probe saw the
  folder and called them healthy, so neither the startup check nor `repos
  prune` removed them: 116 of 177 registry rows on the maintainer's machine.
  The registry now treats a `.mdkb` that is empty or holds only lock files as
  no store; a `.mdkb` that still holds anything else (a memory projection, a
  quarantined index) is kept, because it may be the only copy. `repos prune`
  removes NoStore roots as well as Gone ones. Found by the 2026-11-21 command
  audit (story 067-5c87). A root under a `daemon.toml` `ignore` path is now served
  but never recorded, so `ignore = ["~/Gits/.tmp"]` keeps scratch repositories
  out of the registry.

- **Command audit fixes.** A run of every CLI command against a scratch
  repository found these defects:
  - `evolve` accepted a cycle; `A supersedes B` then `B supersedes A` hid both
    documents from search and recall. The write is now refused with the chain,
    `current` reports an existing cycle, `doctor` lists them, and the new
    `mdkb evolve remove <id>` deletes one edge and makes the older document
    current again (story 069-cf5c).
  - `collection rename` failed with `FOREIGN KEY constraint failed` once the
    collection held documents. Documents now move with the name (070-0da0).
  - Symbol listings (`code find/search/callers/calls/impact/parse`,
    `search --scope symbols|semantic-code`, MCP `code_graph` text) printed
    0-based tree-sitter rows as `path:line`. Text and CSV lines are 1-based;
    JSON `range` stays 0-based (071-eb7b).
  - A store refusal routed through the daemon (unknown memory id, duplicate
    title, unknown collection) printed `invalid search query ... may still be
    writing`. Refusals now travel under their own code (-32010), print the bare
    cause and exit non-zero; `collection remove`, `memory rm` and
    `experiment status` of a missing name exit non-zero, and `search -c` with
    an unknown collection fails with the known names (072-e8e9).
  - `dup --file PATH` compared only code under PATH and missed every clone in
    another file. It now narrows the report like `--since` (073-504b).
  - `evolve`, `history`, `current` and `superseded-by` accepted only the exact
    stored path; they now resolve references like `get` and `graph`.
    `superseded-by` printed a truncated line; `history` prints edge ids
    (074-55bc).
  - `graph backlinks` matched only the literal target, so a document named by
    its `id:` or an alias had no backlinks by path. The CLI, MCP `graph` and
    traversal now resolve identities (075-b14e).
  - `memory list` listed superseded entries with no marker; it now lists active
    entries, `--status all` lists every status with a marker, and `memory show`
    prints status, confidence, provenance and edges (076-7514).
  - `memory add --dry-run` of a write the store would refuse exited 0; it now
    fails with the refusal (077-1b6c).
  - `update` labelled this run's code-index counts as totals, literal search
    printed index age in Unix seconds, `graph relations` read as if allowlist
    keys were ignored, the `stats` banner promised removal of quarantine
    copies the sweep keeps, and `daemon status` printed every registry row
    (080-4dae, 066-bbd4, 067-5c87).

  Found by the maintainer's command audit, not by a report.

- **Check the embedding identity once per recall turn.** The identity probe ran
  on every semantic read, nine times per prompt, and raised the recall search
  p50 from about 45 ms to 245 ms. The recall hook now runs its reads in one
  SQLite read snapshot, which reuses one probe, and the probe reads only the
  vector index shadow tables. Search p50 is 76-88 ms; the injected context is
  unchanged. Found by the maintainer's latency replay (story 065-9a07).

- **Keep session transcripts out of embedding regeneration.** `embed --reembed`
  and the automatic model migration embedded every transcript although
  `search.auto_embed_sessions` is false. On tuicommander 58% of the chunk
  vectors were transcripts, and the vector leg filled its pool with them, so
  only 24 of 276 recall document candidates kept a cosine. Regeneration now uses
  the configured scope. The chunk and document vector searches (`search`,
  `vsearch`, recall) apply the same scope as BM25 and widen the KNN until it
  holds enough in-scope documents. Found by the maintainer's model comparison
  (story 065-9a07).

- **Run daemon embedding regeneration in a lowered child process.** The daemon
  ran a full regeneration in its own process at nice 0 and competed with
  interactive work for its whole duration. It now starts `mdkb embed --reembed`
  as a child at `search.embed_nice`, with an ONNX pool of half the cores. An
  unbounded pool was slower than 8 threads and used 2.6 times the CPU. Found by
  the maintainer during the tuicommander migration (story 068-6648).

- **Wait for a routed mutation while the daemon is alive.** The CLI abandoned a
  routed mutation after one hour, although the daemon was still running it; a
  routed `embed --reembed` of a large store failed this way and the daemon
  finished it anyway. The client now waits while the daemon answers `ping`
  every 30 seconds, and stops with an undetermined result when it does not.
  Found by the maintainer.

- **Give vector hits a place in recall document pools.** Hybrid fusion weighted
  vectors at 0.7 against 1.0 for BM25. The best vector hit therefore scored
  below the 24th BM25 hit, and the 12-document recall pool held BM25 hits only,
  so a question in one language rarely reached a document in another. Both legs
  now weigh 1.0, and exact score ties sort by document id, so CLI and MCP return
  the same order. The Granite document floor (`recall_docs_min_cosine`) is now
  0.77 instead of 0.782. On 39 labelled questions against tuicommander, recall
  injected the target document for 24 instead of 16 (Italian 13/24 instead of
  8/24), and 1 of 20 process prompts got context, as before. `search` placed the
  target in the top 10 for 34 instead of 30. Found by the maintainer.

- **Inject one variant of a translated entry with Granite.** When a memory
  entry or a document exists in two languages, recall injected both and stated
  the answer twice. With the Granite model, recall now drops a memory entry or
  document whose stored vector scores at least 0.91 against a higher-ranked
  one. On the bilingual fixture, translation pairs score a median of about 0.94
  and distinct items at most 0.904, so 52 of 60 memory pairs and 39 of 50
  document pairs merge and no distinct item does; prompts with a duplicate fell
  from 31 to 3 of 40. MiniLM is unchanged: it scores a translation pair below
  many distinct entries. Found by the maintainer.

- **Keep direct code indexing's semantic archive usable in fresh processes.**
  Register the vector extension before the archive's SQLite identity check.
  Independent review identified the missing registration, and an isolated
  no-daemon CLI reproduction observed `no such module: vec0` while code indexing
  otherwise reported success.

- **Describe automatic embedding migration without requesting a second rebuild.**
  Non-ambiguous transitions in daemon-capable mode are warnings with lexical
  fallback guidance, not errors directing agents to a manual full regeneration.
  Ambiguous identities and direct/no-daemon recovery remain explicit errors;
  SQLite and code-archive details are preserved together. Independent review
  found the misleading guidance and obsolete reranker telemetry documentation.

- **Show the terminal distiller error instead of a startup warning.** When the
  distiller has no stdout, prefer its last explicit error line over surrounding
  progress logs. Keep diagnostics bounded and redact credential-shaped values
  before truncation. Found by a live setup check whose authentication error was
  hidden behind an initial warning.

- **Expire stale repository paths without a daemon restart.** Apply the configured
  inactivity limit to registrations whose directory has disappeared or no longer
  holds a store, including old paths left by a move or rename. Reuse the last
  successful access date; keep unreadable stores and explicit configuration.
  Remove only the registration, never repository files, indexes or memories.
  Found while checking the maintainer's request for stale-repository cleanup.

- **Reduce serial I/O in `mdkb stats` on large memory projections.** Read and
  parse entry files with at most four readers while preserving full malformed,
  unreadable and unprojected-memory diagnostics. Memory reconciliation uses
  the same parser; stats still changes neither memory data nor access tracking.
  Found through the maintainer's native CLI latency measurements.

- **Keep embedding identity inspection off the hook response thread.** A
  background migration check could still run SQLite after the prompt deadline
  and delay the response. Inspect on the existing worker, preserve single-flight
  ownership, reject read-only encounters before scheduling, and release the
  serving slot before model work. Found by the full Linux test gate
  (story 058-0ed6).

- **Keep opaque external IDs out of CLI text search results.** Show the source,
  title and numeric document ID instead. `mdkb get <id>` still retrieves the
  document; local file paths and structured output stay unchanged. Found by
  the maintainer in truncated search output (story 052-b7ce).

- **Build the embedding model once for concurrent first requests.** Callers
  that ask for the model while it loads now wait for that one load and share
  it. A failed load lets the next caller try again. Found by the maintainer's
  memory lifecycle benchmark: 8 concurrent cold callers built 8 models, about
  1640 MiB at peak (story 056-4b87).

- **Bound the ONNX threads of embedding and reranking.** Every model session
  now shares one ONNX Runtime pool of 2 intra-op threads instead of one thread
  per core. `MDKB_ORT_THREADS` sets another count; `0` restores one pool per
  session. Found by the maintainer's model benchmark: the recall reranker held
  9-11 cores per run and `mdkb embed` 7 (story 048-19eb).

- **Confirm a recalled prior in the session that received it.** The prompt
  hint now includes `--session`, and confirmation preserves it through the
  daemon and direct paths. Several open sessions no longer make the hinted
  command fail. Found by the maintainer's managed agents (story 042-d183).

- **Refresh code at each session start.** The hook now creates missing indexes
  and checks source changes even after a recent scan. Refresh runs in the
  background and uses the existing incremental indexer. The in-process fallback
  (`MDKB_NO_DAEMON`) does not refresh, because it would hold the hook past the
  host timeout; it prints the manual `code index` command. Literal-search text
  reports whether the session refresh is running and explains that unchanged
  files keep their original index timestamp. Found by the maintainer
  (story 041-e6ac).

- **Keep hook registrations in place during setup.** Reinstalling Codex or
  Claude hooks replaces the first mdkb group at its existing position and removes
  later duplicates. Other groups keep their order. An unchanged binary path
  leaves repeated setup output byte-identical; a new path changes the command
  text without moving the group. Found by the maintainer (story 040-3d67).

## 3.14.0 (2026-11-04)

First public release since 3.12.1. It publishes the changes of 3.13.0 and
3.13.1 below, which were not released separately.

## 3.13.1 (2026-11-02)

### Added

- **Search current source and name every corpus.** New search scopes:
  `source` reads current eligible files (identifiers and comments included,
  `-e` for several patterns), `literals` searches indexed AST values,
  `knowledge` searches documents and memory, and `semantic-code` replaces the
  old `code` scope name. CLI `--search-contract v2` (with `--format json`) and
  MCP `contract="v2"` return one envelope with a global limit and a coverage
  status per root, so a partial scan or an index of unknown freshness never
  reads as a clean no-match. Requests that do not name a contract keep their
  old output. Requested by the maintainer (story 037-7237).

### Changed

- **License mdkb under Apache 2.0.** `LICENSE`, `NOTICE`, `Cargo.toml` and the
  README now name the Apache License 2.0 instead of MIT, as in TUICommander and
  ego (story 037-7237).

- **Register ego through generic lifecycle hooks.** `mdkb setup hooks ego`
  merges six hooks and exact execution allowances, removes the obsolete
  `mdkb_prompt_command` key, and preserves unrelated TOML and config symlinks.
  `mdkb setup remove hooks ego` removes the generated entries. Version-1 hook
  output uses supported context events or lifecycle feedback. Requested by the
  maintainer after ego removed its vendor-specific bridge (story 034-3190).

### Fixed

- **Name the Codex hooks that mdkb writes.** `mdkb setup hooks codex` now sets
  `statusMessage` on each handler, so Codex `/hooks` lists `mdkb session-start`
  and the other five events instead of "Unnamed hook". A reinstall relabels an
  older install without duplicate entries. Codex then marks the changed hooks as
  modified: trust them once in `/hooks`. Found by the maintainer in the Codex
  0.166 hook browser (story 036-3921).

- **Stop retrying session paths as repository documents.** Exclude session-source
  collections from document watches. Discard out-of-root watcher paths before
  retrying a failed batch, while indexing valid siblings and retaining transient
  failures. Found by the maintainer after periodic multi-core daemon bursts
  (story 035-8400).

- **Wait for setup recovery in the watcher artifact-burst test.** Observe the
  document phase completing before sampling reindex counters, instead of
  assuming watcher readiness and a fixed delay drain native setup events.
  Use a fresh watcher for the artifact burst so setup recovery cannot mask
  overflow, and pause its consumer while native callbacks deliver the burst.
  Found by the native batch gate (story 023-5c63).

- **Keep scoped CLI search usable when the daemon repo list times out.** Use
  the persisted `repos.json` map when the daemon query fails, with one stderr
  note that the list can be stale. A daemon reply still takes precedence, and
  an unreadable persisted map remains an error. Found by the maintainer during
  a loaded-machine search (story 033-e2da).

## 3.13.0 (2026-10-28)

### Added

- **Find UI labels and literal values in source.** Index bounded AST strings,
  JSX text, and JSON values with file:line and enclosing-symbol context. Include
  them in default CLI search, or select `--scope text` for fixed-string matching
  and `--ignore-case` for Unicode lowercase matching. Report index age and use
  the code index's existing ignore rules and refresh lifecycle. Requested by
  the maintainer after a JSX label was absent from symbol search (story 031-2b1d).

- **Index external documents without a filesystem mirror.** Owners push content
  through `external.upsert`, `external.delete`, and `external.list` on the daemon
  JSON-RPC socket. Keep monotonic revisions and deletion tombstones per root,
  source, and owner ID. Search and get expose owner content as read-only, and
  filesystem updates preserve it. Requested by the maintainer (story 030-9ce2).

- **Expire inactive repository map entries.** Healthy, unpinned roots leave
  the map after 30 days without an open. Set `repo_expiry_days` in `daemon.toml`
  to change the limit, or `0` to turn it off. Keep configured roots,
  hand-written scopes, unreadable stores, and all files on disk. Record activity
  once per UTC day and show its date in CLI and MCP repo listings. CLI JSON
  and daemon RPC repo rows include `last_opened_at` (UTC Unix seconds).
  Reconcile newer activity from other live processes before expiry or writes;
  the critic found a stale daemon could otherwise forget a recently opened repo.
  Requested by
  the maintainer (story 027-7177).

- **Index Objective-C, shell, Ruby, SQL, and cgo definitions.** Discover `.m`,
  `.sh`, `.bash`, `.rb`, and `.sql` sources. Detect Objective-C declarations in
  `.h` files and preserve full method selectors. Keep embedded cgo definitions
  at their original Go source lines. Use a SQLite grammar for SQL schema objects;
  accept interpreter flags in script shebangs. Found when the maintainer could not find
  McpMacControl overlay definitions in code search (story 025-6f46).

- **CLI help guides agents through configuration.** The root and setup help
  explain how to find settings, command flags, and full online references.
  Requested by the maintainer (story 024-0773).

### Changed

- **`mdkb setup hooks ego` says ego needs an exec allow rule.** ego runs the
  registered command under its permission policy; without a rule such as
  `--allow "exec(<mdkb> hook *)"` recall is silently absent. Setup now prints
  that hint and `docs/hooks.md` documents it. Found while verifying story
  020-bd65 against ego 0.1.2.

### Fixed

- **Hook logs are opt-in.** `hook-events.jsonl` and `hook-slow.jsonl` were
  written by every hook run in every repo with no way to disable them. Measured
  over 77 stores: 210,099 rows, 79% a pre/post tool hook that did nothing at a
  median of 0 ms. They now need `[telemetry] hook_events = true` in the global
  `~/.mdkb/daemon.toml` (or `MDKB_HOOK_TELEMETRY=1`); a repo's `config.toml`
  cannot turn them on. A tool hook that did nothing is never logged, so its
  `skipped` rows no longer count in `mdkb stats` invocations. `mdkb stats`
  says "telemetry off" instead of showing zero counts, and its JSON gains
  `hooks.telemetry_enabled`. Found by the maintainer when an agent UI showed a
  diff of the file on every tool call (story 032-2a2a).

- **Restore the Rust 1.99 Clippy gate.** Mark parser debug output as partial,
  remove a redundant loop continuation, and use value-reporting emptiness
  assertions in tests. Found by the rb lint gate (story 029-3231).

- **Resolve repository paths in `--root`.** Select the nearest existing store
  or known repo containing `.`, an explicit relative path (`./`, `../`, or `~/`),
  or an absolute path. Bare names stay names even when a local directory matches.
  Linked worktree paths select the main repository's store. Apply the same
  rule to MCP root selectors, relative to the declared workspace. Report paths
  with neither a store nor a known repo. Keep initialized stores outside Git
  usable without registration; the full crate gate caught that regression.
  Found when the maintainer used `--root .` (story 028-4844).

- **Do not retry an absent collection forever after watcher recovery.** Report
  the missing path once for the consumed recovery and keep processing valid
  collections. Preserve registration and stored rows; delivered document events
  resume indexing when the path returns. Found in maintainer daemon logs
  (story 021-e01c).

- **Check installed ego compatibility before registering prompt context.** Refuse
  missing, incompatible or indeterminate startup parsers before changing user
  configuration, including with `--force`. Found during maintainer installation
  of 3.12.0 (story 020-bd65).

- **Prevent recursive recall in prior-distiller children.** Set
  `MDKB_DISTILLER_ACTIVE=1` on distiller subprocesses. This keeps
  automatic context out of the background distillation prompt. Found during
  maintainer investigation of recursive context injection (story 014-70ca).

## 3.12.1 (2026-10-22)

### Fixed

- **CI warning capture and Windows hook setup.** Keep quarantine warnings
  observable when another test first emits them without a subscriber. Compare
  Windows home directory aliases by resolved path so scratch-directory hooks
  do not borrow the global home store. Setup tests now check valid TOML values
  and executable identity instead of quote style or Windows short-path spelling.
  Found by the Linux and Windows CI jobs after release 3.12.0.

## 3.12.0 (2026-10-21)

### Added

- **`mdkb setup hooks ego` registers installed prompt context.** Set
  `mdkb_prompt_command` in ego's user TOML without registering a temporary build
  binary or changing unrelated settings/comments. Keep a different registration
  unless `--force` is given; `--dry-run` previews without writing. Requested by
  the maintainer (story 013-33a8).

- **Stop hooks accept bounded inline episodes.** Hosts such as ego can send
  `session_id` and `episode_jsonl` without an ephemeral transcript file. Inline
  input uses the existing prior and recall settlement and mining paths. Reject
  malformed input or more than 800 records or 256 KiB with a logged reason,
  without blocking the host. Requested by the maintainer while integrating
  ego's session observations (story 014-70ca).

### Changed

- **Breaking: automatic recall reranking is opt-in by prompt language.** The default
  `hooks.recall_rerank_languages = []` keeps MiniLM-only recall without fetching
  or loading the cross-encoder. Select `it` or `en` explicitly, with finite
  per-language floors in `hooks.recall_rerank_min_scores` (fitted defaults:
  `it = -1.05`, `en = -1.95`). Reject unsupported languages, missing floors,
  and removed `recall_rerank_it/en` switches or scalar floor keys with a message
  naming the replacement. Daemon admission, MCP startup, hooks and document
  watcher updates refuse removed keys rather than reset unrelated settings to
  defaults; hooks skip the event and exit 0. Other malformed files keep the
  existing logged fallback, and malformed daemon hot-reloads keep the last good
  config. Diagnostic commands can still
  report the error. Requested by the maintainer (story 018-90b0); refusal gap
  found by the maintainer's release review.

- **Repository-focused documentation.** Replace product comparisons with mdkb's
  repository-memory scope, keep evaluation guidance independent of other tools,
  and use a fictional person in the frontmatter relation example.

- **Close the configurable-embedder experiment after the failed gate.** The
  paired Italian injection-recall comparison did not show a significant e5-small
  gain, and the measured Mac pipeline p95 exceeded 700 ms. Keep MiniLM as the
  retriever; do not ship configurable embeddings from this experiment. Record
  native latency/RSS evidence and distinguish retrieval from injection.
  Maintainer evaluation (story 005-a632).

### Fixed

- **Repeated repository discovery and listing avoid redundant I/O.** Coalesce
  discovery per root set, prune ignored/generated/worktree subtrees, and preserve
  explicit roots below pruned ancestors. Cache unchanged repository rows against
  database/WAL and Git signatures for at most 60 seconds without migrating
  stores. Found by the maintainer investigating daemon CPU use (story 016-ebdd).

- **Older stores migrate before prior reclustering reads the misfire counter.**
  Add the column before the v27 data pass, so a search of a candidate-bearing
  pre-v27 store no longer fails with `no such column: misfired_count` and rolls
  back its migration. Found by the maintainer on the gh-metrics and
  engineering-blog indexes (story 017-9dac).

- **No-project lifecycle hooks consume their input before exiting.** Drain the
  host payload even when no project can hold a store, so a successful no-op
  does not close the pipe during the host's write. Found by the full rb test
  gate and reproduced across all five lifecycle events (story 014-70ca).

- **Daemon watchers reject build and store churn before queue admission.**
  Match document collection globs and exclusions instead of accepting every
  descendant of a root collection. Keep database and Git internals out of the
  queue, index only delivered document paths on ordinary edits, bound pending
  paths, and coalesce recovery per repository with a 30-second cooldown. Apply
  common Git excludes in worktrees without losing standalone `.gitignore`
  support. Vanished paths delete stored rows by exact path or slash prefix;
  existing directories and ignore-policy events reconcile membership. Failed
  document batches retain their paths and retry after 30 seconds, with per-file
  errors logged against the repository root. The shared admission exclusion union
  can suppress documents covered by custom code exclusions; force-included files
  below excluded directories require a manual update. Found by the maintainer
  in daemon CPU/overflow logs (story 015-88aa) and release review.

- **Inline episode refusals do not echo malformed prompt values into logs.**
  Report the record index, JSON error class, position and byte length instead.
  No-project lifecycle hooks drain piped input, not an interactive terminal.
  Found by the maintainer's release review.

## 3.11.3 (2026-10-08)

### Fixed

- **`mdkb stats` labels the real hook-log window.** When rotation leaves the
  oldest `hook-events.jsonl` row newer than 7 days, the Recall docs line and the
  mining outcomes read `since <date> UTC` instead of `7d` (story 281-16ef).

- **Hook RPCs refuse empty and relative repository roots.** Reject invalid roots
  before worktree resolution or store admission; registry entry points also
  refuse empty paths instead of selecting the daemon's current worktree.
  Found by the maintainer's review of story 279-4438 (story 280-7bbe).

- **Blank repository-map roots cannot select the caller's worktree.** Leave an
  empty root absent before worktree resolution, which otherwise reads `.git`
  from the current directory. The regression uses real Git fixtures, and the
  live/mutation-lock regression probes OS contention without a timing deadline.
  Found by the maintainer's full Mac test gate (story 279-4438).

- **Recall deadline logs retain the interrupted phase.** Account for open search
  waits, preparation and intervals between phases, with an explicit residual and
  the phase active at cancellation. Found by the maintainer in deployed hook
  ledgers with about 900 ms absent from completed phases (story 278-5890).

- **Document recall excludes the unrelated gate queue on recall-watch prompts.**
  Raise the default document cosine floor from 0.55 to 0.57, above the measured
  false positive (0.561861) and below the lowest measured positive (0.585).
  Explicitly configured floors and quoted-document admission remain unchanged.
  Found by the maintainer’s deployed recall watch (story 277-f9cf).

- **Go code indexing preserves local declarations and relationship identities.**
  Visit function and method bodies once and update duplicate symbol rows in place,
  preserving relationships and stored embedding IDs. A failed code reindex now
  fails `mdkb update`; doctor reports an empty code index when supported source
  files exist. Update help clarifies that `--force` applies to documents, and
  repository staleness names its local HEAD comparison. Found by the maintainer
  on gate-os and devstracker (story 276-18eb).

- **Writer-queue boundary regressions await drain completion.** Join the actual
  drain before asserting exact row counts, order and 64-row admission boundaries,
  instead of imposing a 10-second filesystem throughput budget. Found by two
  full-suite rb runs; isolated runs passed. Story 275-bb30.

- **Automatic recall checks embedded lexical hits outside the vector pool.**
  Use their stored-vector distance before admission, so unrelated entries cannot
  pass as pending embeddings. Pending memories keep lexical fallback and explicit
  recall keeps its existing admission. Found by the maintainer's deployed recall
  watch: `test-janitor-aws-only` injected at cosine 0.318912 with a 0.50 floor.
  Story 274-b9a8.

- **Strict Clippy accepts the current stable Rust baseline.** Apply behavior-neutral
  lint fixes while retaining hook lock guards and exact test assertions. Found by
  the maintainer's strict Clippy gate on Rust 1.98.1. Story 269-8e28.

- **One-shot prompt hooks bound their telemetry settlement by the existing
  prompt deadline.** Writer admission yields while another process holds the
  store, so runtime shutdown cannot wait indefinitely. Prompt call counts share
  the recall ledger queue and persist before an uncontended exit. Found by the
  maintainer's review of the one-shot exit path. Story 266-e5c5.

- **Recall ledger writes no longer block prompt answers on a foreign writer.**
  Queue ledger telemetry even when the local store slot is free; Stop settlement
  drains pending rows before reading them. Found by the recall watch and reproduced
  with a held writer lock: 1211 ms despite a 100 ms hook deadline. Story 215-ef2e.

- **Four release-gate regressions use deterministic test synchronization.**
  Keep salvage log capture on one persistent subscriber, control IPC test time
  independently of OS scheduling, and check watcher filtering at bounded
  admission. Found by the repeated library release gate on 2026-10-03.
  Stories 255-41a0, 256-9401, 257-3163, and 258-896f.

- **Automatic memory recall enforces its semantic floor.** Incidental rare-term
  overlap cannot bypass the cosine gate when an embedding is available. The
  default remains 0.50, preserving the calibrated positive recall; explicit
  recall and lexical
  fallback for memories without vector evidence keep their admission behavior,
  including pending memories in partially embedded stores (regression found by
  the round-2 critic, story 273-87ae). Found by the maintainer’s recall watch: two unrelated memories repeatedly injected despite
  cosine 0.493 and 0.319, with no access-recency bonus. Story 260-9f26.

- **Recall-options evaluation example builds on Windows.** Same platform guard
  for its Unix resource usage; CPU/RSS fields are JSON null elsewhere. Found by
  `Test Windows` CI (run 37159661208). Story 267-36db.
- **Multilingual evaluation example builds on Windows.** Keep Unix resource
  usage behind a platform guard and report unavailable CPU/RSS fields as JSON
  null on other platforms. Found by `Test Windows` CI (run 37149269328), which
  failed to compile the Unix-only libc calls before running tests. Story 267-36db.

## 3.11.2 (2026-10-03)

### Added

- **`repos` MCP tool.** Lists the known repos with the rows `mdkb repos list`
  prints (name, kind, counts, freshness, health), from the same listing and
  renderer, so a client that carries MCP only (AI Chat over ACP) has the CLI's
  answer. MCP tools: 12 to 13. Story 220-711b.

- **Automatic recall reranks MiniLM's top five with jina-reranker-v2 (int8).**
  The cosine gate rejects an Italian prompt over an English store; a
  cross-encoder on MiniLM's top five recovers a third of those. Entries whose
  reranker score reaches the prompt language's floor
  (`hooks.recall_rerank_min_score_it` -1.05, `..._en` -1.95) are injected.
  The model loads once per daemon on a background thread, has its own deadline
  (`hooks.recall_rerank_deadline_ms`, 700, clamped to what is left of the hook
  budget) and on timeout, load failure or missing weights the hook keeps the
  MiniLM result and logs `phases.rerank` plus `rerank_outcome` in
  `hook-events.jsonl`. `hooks.recall_rerank_it` (default on) and `hooks.recall_rerank_en` (default off: its floor is unfit) switch it per language. `mdkb embed`
  fetches the weights (280 MB, revision pinned); the daemon holds about 1 GB
  more resident once loaded, and the first prompt after a daemon start falls
  back while it loads. Sigil prompts are not reranked. Story 202-4c67.

- **UserPromptSubmit has a hard deadline.** `[hooks] user_prompt_submit_deadline_ms`
  (default 1000 since story 203-353e, was 1500; `0` disables) stops recall that has not finished, answers with
  nothing and logs `outcome = "deadline"`; `mdkb stats` reports the deadline
  hits and the hook rows carry per-phase timings. The default comes from the
  2026-09-30 hook logs: warm rows sit at 5 ms – 1.25 s, rows taken at host load
  23–28 at 2 s – 33 s. Found by the recall watch on 2026-09-30 (tuicommander
  prompts averaged 3.3 s, max 32.7 s), no external reporter.

- **SessionStart tells the model what is broken.** The quarantine and
  projection-drift banners are replaced by one `## mdkb doctor` block from
  the cheap doctor checks. Each error or warning is one line with its fix
  command, capped at 5 lines plus a pointer to `mdkb doctor`. Healthy stores
  add nothing, and `info` findings stay on the CLI. Found by the maintainer
  on 2026-09-29: shadow recall, a missing `PostToolUseFailure` hook and an
  ignored config edit all failed without the model being told.

- **`mdkb stats --format json` includes the cheap doctor findings** as a
  `doctor` array. `stats` always exits 0, so a consumer that discards the
  output of a failing command still sees error findings. TUICommander's
  plugin runner does exactly that, and `mdkb doctor` exits 1 on errors. The
  mdkb dashboard plugin (1.3.0) shows the findings and the recall bands.

- **Durable memories can surface on explicit triggers.** Decisions, topics and
  problems accept alternative tool, path, command or prompt matchers through
  `memory_write`, `memory_write_batch` and repeatable `mdkb memory add --trigger`
  JSON. Hooks inject a matching entry once per session, while Markdown
  projection preserves its triggers across sync. Found by the maintainer's
  2026-09-23 audit of rules that never surfaced.

- **Injected priors can receive an explicit model verdict.** Hook context now
  includes the cluster ID and session. `memory_confirm` accepts `confirmed`
  when the lesson is true and relevant, `refuted` when it is wrong, and
  `misfired` when a true lesson was triggered out of context. Each cluster can
  receive at most one verdict per session. Found by the maintainer's
  2026-09-23 prior audit.

- **Recall records every candidate it was offered.** Each prompt that runs
  memory recall (`*`, automatic or shadow) writes one row to a new recall
  ledger, and one row per memory entry scoring at least 0.40, whether or not
  it was injected: cosine, type, age, identifier overlap with the prompt, and
  whether it was shown. For shadow prompts, "injected" means that automatic
  recall would have shown it. The ledger holds no prompt text, and old rows
  are pruned after `telemetry.retention_days`. A second query at the lower
  floor feeds it, so what gets injected is unchanged. Found by the
  maintainer on 2026-09-29: shadow recall kept only the top cosine above
  0.50, so false negatives could not be measured.

- **Stop labels recall candidates from what the session did with them.**
  Settlement reads the transcript window it already reads for priors:
  - a `get` of an injected entry labels it `used`;
  - a `get` or a later memory search that reaches an entry recall did not
    inject labels it `missed`;
  - `memory_confirm` labels it `confirmed` or `refuted`;
  - a user correction sharing two distinctive words with an injected
    entry's title labels it `corrected`.

  Each event is credited to the latest prompt before it. A candidate with no
  signal stays unlabelled; it is never counted as a negative.

- **`hooks.recall_holdout_rate` (default `0.0`).** It injects, on that
  fraction of automatic-recall prompts, one extra candidate that recall did
  not select, and tags it `holdout` in the recall ledger. A false negative
  can then be observed as used rather than only as missed. It never applies
  to `*` prompts or to shadow mode.

- **`mdkb stats` reports recall by cosine band.** A new Recall section (and a
  `recall` object in `--format json`) shows the prompts recorded per mode,
  and a table per band (`0.40-0.45` … `0.65+`, `fts`) and entry type:
  offered, injected, labelled, positive, negative, missed and precision.
  Precision is withheld until 30 candidates are labelled. Holdout rows are
  reported in their own table.

- **Cross-repository search on the CLI and MCP.** `mdkb search --root`
  accepts a path, repository name or set of roots. `root=*` searches the
  caller's HOME/WORK scope and leaves session stores out; `root=*:all`
  includes them. Symbol search also fans out. Results report coverage and
  rank repositories on shared evidence. Stories 179-e4ac, 218-78c8,
  222-596a and 223-cad1.

- **`mdkb repos refresh --only outdated`.** Migrate older stores to schema
  v34 after making and verifying a backup. Repository listings report schema
  freshness and health, and `mdkb daemon status` asks the running daemon for
  its repositories. Stories 210-b83b, 219-9d67 and 220-711b.

- **Prior curation and migration review.** `mdkb memory curate-priors` merges
  reviewed equivalent clusters into the oldest cluster. `mdkb memory propose`
  lists conservative migration proposals for user-authored priors without a
  cluster, without changing them. Stories 170-1d2f and 177-ac4b.

- **`mdkb doctor` checks hooks, config, index health and recall settings.**
  Findings include severity and a remedy; errors return a non-zero exit.
  Hook repair commands target the scope that contains the hooks.
  Stories 186-446e and 191-6b10.

### Changed

- **Automatic recall is the default.** `[hooks] user_prompt_submit_require_sigil`
  now defaults to `false`: a prompt without `*` is searched and injected when a
  candidate clears `hooks.recall_auto_min_cosine` (0.50); `*` still selects the
  lower 0.40 floor. Set `user_prompt_submit_require_sigil = true` to restore
  sigil-only recall. The floors are unchanged, `mdkb init` writes the new
  default in its commented template, and `mdkb doctor` no longer reports
  `recall.sigil_only` for a default config. Decided by the maintainer on
  2026-09-30 without a shadow week.

- **Working priors stay fresh through use.** Injection scoring now considers
  the latest injection that was not refuted as well as the last observed
  failure, and a new session renews the prior projection's expiry. A negative
  majority still suppresses injection; misfires lower reach without refuting
  the lesson. Found by the maintainer's 2026-09-23 prior audit.

- **Document recall requires a stronger match.** The default document
  cosine floor is 0.55. A prompt that names a file stem can admit it at 0.50;
  documents from a sibling project are excluded when the prompt names another
  project. Missing files, directories and broken paths are left out of direct
  and graph recall. Maintainer recall audits and critic regressions found
  these cases. Stories 193-33f0, 197-3801, 217-11bc and 226-d09e.

- **Repository discovery skips scratch directories and respects an ignore
  list.** `daemon.toml` ignore rules apply to discovery and explicit opens;
  invalid rules and unknown settings produce warnings. Repository names can
  resolve by path suffix. Found during the maintainer's discovery audit.
  Stories 196-7e19 and 221-8fb6.

- **Linux arm64 builds use a generic CPU baseline.** Release binaries no
  longer inherit the build host's CPU features. The maintainer's CPU
  compatibility check found this issue. Story 190-d11e.

### Fixed

- **One-shot hooks finish their call telemetry before exit.** A call count
  queued behind a warm store open now joins the fallback CLI's existing
  background-task collection after the response is emitted. Daemon hooks
  keep their asynchronous response path. Full-crate validation on Linux
  and the local release gate found the missing reserved hooks session.
  Story 261-95fe.

- **One-shot `UserPromptSubmit` keeps its query event.** With telemetry
  opted in, a recall that read through the bypass while the store was still
  opening queued its query event on a detached task, and the fallback CLI
  exited before it ran. The one-shot caller now joins that queue through the
  same background-task collection. The critic's full release run found
  `stats_hooks::query_events_on_records_hash_but_never_text` failing under
  load, on the previous commit too. Story 265-0caa.

- **Reranker downloads respect `HF_ENDPOINT`.** A configured endpoint now
  applies to the reranker as well as the embedding model. The local release
  CI regression found that an offline test contacted Hugging Face instead
  and unexpectedly succeeded. Story 263-f5be.

- **Linux release compatibility with Ubuntu 22.04.** Build x64 and arm64 on
  Ubuntu 22.04 and reject binaries that import GLIBC symbols newer than 2.35
  before packaging. CI applies the same check. The maintainer found that
  v3.11.1 required GLIBC_2.39 and could not start on mac-mint. Story 262-1329.

- **Queued hook telemetry recovers after runtime shutdown.** The queue now
  retains its store slot and detects a terminated waiter even when it was
  cancelled before its first poll. Later telemetry restarts the drain in
  insertion order instead of joining an abandoned queue. Empty cancelled queues
  release their store, and a panicking write leaves subsequent rows intact.
  Each drain batch shares one writer admission instead of syncing lock metadata
  for every row (400 admissions took 31.9 s under parallel test load), limited
  to 64 rows before releasing admission for other writers. Enqueue on a runtime
  already shut down returns without deadlocking queue cleanup. Found by
  critic r4–r6's runtime-shutdown, panic and admission regressions.
  Story 259-ecda.

- **`mdkb update` prunes the collection of a deleted directory.** An
  auto-detected collection (`docs`, `archive`) whose directory is gone was only
  reported as a missing path, so its documents stayed searchable and recall kept
  injecting them. It is now unregistered and its documents removed; the
  collection returns, re-indexed, when the directory does. A hand-registered or
  hand-repointed collection (`collection update --path` now marks it manual)
  keeps the path error. When a store has several convention collections and all
  would go in one run, none is pruned and the update says so (likely an
  unmounted volume; `mdkb collection remove <name>` for a deliberate deletion).
  With a single convention collection the deleted directory is pruned: the data
  is derived index data, rebuilt when the directory returns; evolution rows
  cascade. Story 214-1b93.

- **The UserPromptSubmit deadline is reachable on the daemon path.** The hook
  client gave up after a fixed 1 s, so a daemon answer between 1 s and the
  1500 ms deadline was dropped and the host got no recall. The client now waits
  `user_prompt_submit_deadline_ms` plus a 250 ms margin, and the default
  deadline drops to 1000 ms so the interactive prompt latency stays at the
  former 1 s. Raise `[hooks] user_prompt_submit_deadline_ms` to trade latency
  for the 1.0 – 1.25 s warm rows; the client wait follows. The rerank budget
  clamps to the same deadline (`0` still stops at the default). Story 203-353e.

- **A `config.toml` edit now applies on the next request.** The daemon read
  a repository's config once, when it opened the repository, and ignored
  every later edit until LRU eviction or a restart. It now checks the file's
  size and modification time on each access and reloads over the same open
  store. A file that does not parse keeps the previous config and reports the
  error; it does not reset the repository to defaults. Found by the
  maintainer on 2026-09-29: with shadow recall turned on after the handle
  opened, three prompts over 12 seconds were all logged as `skipped`.

- **Daemon socket E2E readiness tolerates delayed startup.** The fixture waits
  up to 15 seconds for both sockets, reports an exited daemon immediately with
  its stderr, and records startup timing. The CI failure on 2026-09-25 occurred
  under high CPU contention; a deterministic delayed-socket test reproduces
  the old five-second deadline.

- **Error lessons now fire on the failed tool result.** Distilled error lessons
  use a `post_tool` trigger with an `error_contains` selector. Claude's
  `PostToolUseFailure` hook supplies the error text; successful commands and
  unrelated failures do not match. Mining rejects a model answer that turns an
  observed tool error into a before-call rule, and semantic clustering cannot
  make an error-matched lesson inherit a broader trigger. The maintainer's
  prior audit found an `index.lock` lesson attached to every Git command
  (1,557 recorded injections in the TUICommander store). Its broad cluster
  and memory projection were archived after an online backup; run
  `mdkb setup hooks claude` to register
  the new failure hook before new error lessons can fire.

- **Prior mining ignores hook-generated corrections.** Stop-hook feedback and
  system reminders no longer become user-correction candidates; gated episodes
  record the reason, and prompt matchers targeting synthetic hook text are
  rejected. Found by the maintainer's 2026-09-23 prior audit.

- **Recall graph caps now keep the most relevant neighbors.** Eligible memory
  and document neighbors are scored against the prompt embedding before the
  cap; cold-model recall keeps deterministic newest-edge order. A read-only
  2026-09-27 census found 19 TUICommander documents with more than three
  eligible frontmatter neighbors, exposing the old truncation order.

- **Hooks can answer while another operation holds the store.** A private
  read snapshot lets recall proceed, and an empty store slot opens in the
  background. Telemetry queues wait for startup reindexing instead of losing
  rows. Repository listings read stores in parallel; store-holder logs name
  the repository. Found by the maintainer's hook latency watch and critic
  regressions. Stories 209-bc4b, 210-b83b and 215-ef2e.

- **Recall deadlines also bound blocking search and telemetry.** These tasks
  run off the async runtime thread. A cut recall does not mark entries as
  delivered, and a later prompt can still recall them. Long prompts use a
  bounded BM25 expression; hook injections stay within 2048 bytes without
  crediting trimmed entries as delivered. Handoffs and notification turns
  skip automatic recall. Found by the maintainer's latency watch and critic
  regressions. Stories 194-f82f, 195-f9c0, 198-59a5, 199-77a9, 200-9f07
  and 207-c0bd.

- **Integrity checks no longer hold the store mutex after a daemon write.**
  Post-write checks run after release, account for competing writers and
  close only the context they probed. Reopening a previously checked file
  avoids a repeated full scan. Found by the maintainer's latency watch and
  critic regressions. Story 201-481e.

- **Repository scope survives an unreadable or partially edited map.**
  Readers leave `repos.json` untouched; the daemon keeps its last good policy
  and retries a skipped persist. Scope rules for temporarily missing stores
  are retained, without returning a missing root as searchable. Found by
  critic regressions. Story 222-596a.

- **Schema migration checks the version inside its transaction.** A waiting
  older binary refuses a store migrated by a newer binary, and refresh moves
  pre-migration changes into the same transaction. Found by critic migration
  regressions. Story 219-9d67.

- **Code pruning removes deleted files' vectors in one rewrite.** A failed
  file deletion retains its vectors. Found by the maintainer's indexing
  audit and critic regressions. Story 211-f651.

- **Corruption diagnosis names tables from multi-line SQLite output.**
  All lines in a `quick_check` row are inspected, so damaged tables are
  reported rather than lost after the first line. Found by mutation
  validation and a damaged-index regression. Stories 251-c2c4 and 253-c927.

## 3.11.1 (2026-09-27)

### Added

- **Hook telemetry now records the bytes sent to the host and the blocks that
  produced them.** `hook-events.jsonl` records the size of the actual
  `additionalContext` and attributes bytes to SessionStart, search redirects,
  code hits, priors, memory and document recall, related documents, and call
  graph hints. `mdkb stats` aggregates these totals over its seven-day hook
  window. The log contains sizes and block names, never the prompt or lesson
  text. Measured need from the maintainer's 2026-09-23 hook audit.

### Changed

- **PreToolUse and PostToolUse hooks now register for every tool.** A prior
  naming Edit, Agent, Bash, or an MCP tool can reach the handler that already
  checks its trigger; an unmatched call remains silent. Existing Claude hook
  registrations keep their old matcher until setup is run again with the
  original scope, for example `mdkb setup hooks claude --scope local`. The
  isolated warm-daemon baseline for unmatched calls was 17.171 ms p95 before
  dispatch and under 1 ms at the daemon handler's log resolution. Found by the
  maintainer's 2026-09-23 hook audit.

### Fixed

- **Expired, successfully salvaged quarantines with older report names are
  retired again.** A report naming `index.sqlite` authorizes only its matching
  unsuffixed quarantine copy; same-timestamp collision copies still require
  their own successful reports. Found by the full test suite after the
  exact-copy retention fix.

## 3.11.0 (2026-09-22)

### Changed

- **A `root`-less call to a tool that cannot fan out now means the declared
  workspace.** A rootless call means the workspace and every store nested
  under it, which `search` fans out over and a single-target tool cannot use —
  so `get`, `graph` and `memory_write` refused with a count, on every turn, in
  any workspace holding more than one store. When the declared path is itself
  a store it is now the answer, and the nested stores stay reachable only
  through `search` or an explicit `root`, so a write never lands in a
  sub-store nobody named. A workspace that anchors no store of its own still
  names no repository, and still says so with the count and a sample. The
  selector policy moved out of the MCP server into `resolve_single_root`, so
  every single-target tool agrees on what `root` means. Found by the
  maintainer's 2026-09-21 fleet audit.

### Fixed

- **An archived neighbour no longer hides a real near-duplicate.** The
  duplicate check asked the vector index for three neighbours and then dropped
  the ones that were not active — but archiving, superseding and pruning only
  flip `status`, so the vector stays in the index. Three retired entries nearer
  than the genuine duplicate meant the genuine one was never inspected and the
  write went through. The index is now asked for five times as many, the way
  the typed search arm beside it already does. Found by the maintainer's
  2026-09-21 fleet audit.

- **Confirming a prior no longer shortens a TTL somebody set on purpose.** The
  renewal that keeps a confirmed promotion injectable was written as an
  assignment, and `memory add --ttl` reaches the same column — so a prior given
  a year became a thirty-day prior the moment a person vouched for it, which is
  the opposite of what a confirmation means. The renewal now takes the later of
  the two. Found by the maintainer's 2026-09-21 fleet audit.

- **A file whose name is outside ASCII is no longer invisible to the drift
  signal.** `git log` escapes every non-ASCII byte in a pathname and wraps the
  result in quotes, so `src/caffè.rs` came back as `"src/caff\303\250.rs"` —
  a key nothing looks up. Those files reported no drift and the pass read as
  clean, which is the same false all-clear the `--relative` fix removed for a
  different reason. `core.quotePath=false` is now set on the invocation. Found
  by the maintainer's 2026-09-21 fleet audit.

- **A `root`-less search with a per-repository scope anchors instead of
  refusing.** `search` chose the fan-out whenever the selector resolved to
  more than one repository, before looking at the scope — and a `root`-less
  call from a workspace holding nested stores resolves to all of them. So
  `scope="code"` was answered with "Specify a root", to a caller who had named
  no root and whose declared workspace was itself a store that `get` would
  have anchored to from the same position. Only `docs` and `memory` have a
  cross-repository answer; the others now take the single-target path. An
  explicit `*` or a named list with such a scope is still refused, because
  that contradiction is the caller's. Found by the maintainer's 2026-09-21
  fleet audit.

- **A cross-repository search with no `scope` searches memory again.** `scope`
  is documented as "omit to search docs+memory", and a search against one
  repository has always done both. The fan-out read an omitted scope as
  "documents", so a cross-repository call returned documents only and said
  nothing about the half it had skipped — the same parameter meaning two
  different things on two code paths. Found by a second opinion on an
  unrelated concurrency question, not by the review.

- **The cross-repository fan-out runs off the runtime, and opens one store at
  a time.** Each repo's search was an `async` block containing no `.await`, so
  `join_all` polled every one of them to completion in order: the repos were
  searched serially, synchronously, on the runtime worker that also serves the
  hook socket against a 200 ms budget. The whole loop now runs inside one
  `spawn_blocking`. The eager batch open went with it — a store is opened
  immediately before its own search and dropped immediately after, so a
  selector naming a hundred repos costs one live SQLite connection instead of
  a hundred held for the length of the fan-out. The `futures` dependency is
  gone; it existed only for that `join_all`. Found by the maintainer's
  2026-09-21 fleet audit, and by a second opinion that established rayon was
  not an option here — the global pool is deliberately capped to one thread to
  keep ONNX from oversubscribing. Concurrency across repos remains unshipped
  on purpose: it needs measurement, not the assumption that a wide fan-out is
  faster.

- **SessionStart no longer waits on the lock the backfill it just spawned is
  holding.** The undetected-relation-keys read took `handle.ctx` *after*
  `spawn_embedding_backfill` had fired, and that task holds the same mutex
  across the ONNX model load plus every pending embed — so a repository with
  pending embeddings could make a 200 ms hook return seconds later, with the
  time charged to `code_check` because that was the next phase mark. The read
  now happens before the spawn, and the time it costs is charged to a new
  `relations` phase. Found by the maintainer's 2026-09-21 fleet audit.

- **The cross-repository coverage footer states the truth, and is bounded.**
  The denominator was the number of roots the selector resolved, so
  `root="alpha,beta"` on a daemon knowing thirty stores reported `Searched 2
  of 2 discoverable repos` — read literally, complete coverage, which is the
  false confidence the footer exists to destroy. It now reports what exists
  and words the sentence from the selector: `N of M known repos` for `*`, `N
  of M repos named (K known)` for a list, `N of M repos in this workspace (K
  known)` for a rootless call. Both path lists stop at five names and then say
  how many they left out, and a `scope="memory"` search no longer probes the
  document collection registry nor advises `mdkb update` about a corpus it did
  not ask about. Found by the maintainer's 2026-09-21 fleet audit.

- **The nested-store walk is paid once per minute, not once per call.**
  Discovery walked every directory under every known root and under the
  declared workspace, uncached, on every `Default`, `*` and name resolution —
  and the size of that walk follows from the operator's choice of root, not
  from mdkb: a directory that merely holds repositories measured 265,946
  directories after the `.git`/`target`/`node_modules` prunes. The result is
  now cached, keyed by the directories it covered, so a changed root set
  misses and a repository the daemon itself opens is discoverable on the next
  call with no second mechanism. `discovery_cache_secs` in `daemon.toml`
  (default 60, `0` disables) bounds the only case the key cannot catch: a
  store created by another process. Found by the maintainer's 2026-09-21 fleet
  audit.

- **Empty collection registries are no longer reported as ordinary empty
  results.** `search`, `graph`, and `stats` now name the condition and point to
  `mdkb update`; cross-repository search names every affected root separately.
  Found by the maintainer's 2026-09-21 fleet audit.

- **Cross-repository search now discovers nested stores below known roots.**
  Discovery reads only directory entries and opens each discovered store
  read-only: it does not register, migrate, or mount the store. `daemon status`
  lists known and discoverable roots separately, so coverage no longer depends
  on which child repositories a client happened to open. Found by the
  maintainer's 2026-09-21 fleet audit.

## 3.10.0 (2026-09-21)

### Added

- **A second recall floor, and a shadow mode to decide the first one on.** The
  `*` sigil switched per-prompt recall on and off, which made "should it be on
  by default" a question with no middle answer. It now selects a **threshold**:
  a sigil prompt is admitted at `search.memory.min_recall_cosine` (0.40), and a
  prompt without one — once `user_prompt_submit_require_sigil` is `false` — at
  the stricter `hooks.recall_auto_min_cosine` (0.50). Same retrieval, same
  query, same store; only what a candidate must score to be injected differs,
  because an injection nobody asked for is charged on every turn after it while
  a miss on a sigil prompt costs one search. Nothing clears the floor, nothing
  is injected.

  0.50 is read off the same precision-recall curve as 0.40, by a second rule.
  Precision cannot pick it: every floor from 0.40 up admits none of the 40
  labelled negatives, so they all score 1.000. The rule is the recall plateau —
  0.40→0.45 costs 0.139 recall@5, 0.45→0.50 costs 0.027, 0.50→0.55 costs 0.111,
  so 0.50 is the cheapest extra margin the curve offers. The eval test asserts
  that property rather than the number, so a fixture change reopens it.

  **`user_prompt_submit_require_sigil` is unchanged at `true`.** This repo
  logged 1716 UserPromptSubmit calls over 72 days and injected on 8 of them
  (0.47%); flipping the default turns the other 1708 into retrieval attempts,
  and the fixture cannot say how many are worth the turn. So
  `hooks.user_prompt_submit_shadow` (default `false`) runs the always-on path
  on exactly those skipped prompts, records what it *would* have injected in
  `.mdkb/hook-events.jsonl`, and injects nothing. Turn it on for a week and
  decide on four counters together — injection rate, precision (the row names
  the entry ids, because a count cannot be judged after the fact), repetition
  rate, and P95 latency — not on fixture precision alone. The README names each
  and says how to read it.

  Shadow mode does not write to the per-session dedup map or the
  behavioural-prior injection counters. Either write would change what a later
  real injection does, and so would corrupt the counters it exists to produce.

- **`mdkb memory audit` — which stored entries deserve a fresh look, and no
  opinion about any of them.** Nothing ever asked whether a stored decision was
  still true. Confidence decay is purely time-based and computed at read,
  `archive_expired` only runs inside `mdkb update`, and confirm/refute is
  something a human types. Nothing recorded WHEN an entry was last
  re-evaluated either, so a re-read could not tell a fresh judgement from an
  ancient one.

  **The shape this deliberately is not: an AI sweep.** A model has no ground
  truth to check a stored entry against, so it would stamp confident "still
  valid" on entries nobody verified — the failure story 092 already ruled out
  under another name (a prior does not gain confidence from silence). So the
  audit SELECTS from signals the store already holds and decides nothing:

  * a path an entry cites that is no longer in the working tree **but that git
    has heard of**. A path git has never seen is prose that happened to look
    like one, and reporting it would fill the audit with noise;
  * a commit under a cited path made after the entry was last written, for
    entries older than `memory.audit.stale_after_days`;
  * two active entries the embedding cannot tell apart — the write path's own
    `find_duplicate` rule applied to pairs that never met, because they were
    written far enough apart — or two joined by an unresolved `contradicts`
    edge;
  * expired entries, and lifecycle records past `memory.audit.aged_lifecycle_days`.

  **The one write is a new `last_audited_at` column (schema v28).** Not
  `last_confirmed_at`, which is the decay reference: writing that would refresh
  the confidence of every entry a sweep merely looked at. Not `last_refuted_at`
  either, which would claim the opposite lie. An audit that changes nothing
  writes no memory revision, does not move `updated_at`, and so never rewrites
  a git-tracked entry file. `--dry-run` skips the stamp too.

  On demand only — no scheduler, no daemon sweep. `smoke_memory_audit_runs_on_
  demand_only_and_reports_json_without_prose` proves it by running an index
  pass and a SessionStart hook and asserting the stamp is still unset.

  **Upgrading is one-way for the store.** v28 is an additive `ALTER TABLE`, but
  `refuse_future_schema` stops an older binary opening a store a newer one has
  migrated. Install the new binary and `mdkb daemon restart` before opening a
  store with it. This release does not stop at v28: the relation work below
  carries the store to **v30**, and the same one-way rule covers the whole jump.

- **The knowledge graph decides its own relation keys, and says what it
  measured.** `graph.frontmatter_relations` was a hand-written allowlist, so a
  repository whose documents relate through `org:` or `attendees:` got no edges
  from them until somebody noticed and typed the key in. The keys are now
  derived from the corpus on every index run: a frontmatter key is a relation
  when its values name things the index can resolve, which is a property of the
  documents and not of anybody's memory of them.

  **`graph.relations` picks who decides**, and none of the three rewrites the
  config file:

  * `auto` (default) — derive on every run and union with the allowlist. It
    follows the repository instead of freezing a snapshot of it.
  * `semi` — extract the allowlist only, and report what derivation found.
    SessionStart names the keys nothing is extracting, so the finding reaches
    somebody who can act on it.
  * `manual` — extract the allowlist only, and report nothing.

  `mdkb graph relations` shows which keys name real documents, with the counts
  behind each; `--apply` writes the ones you accept into the config.

  **A reference now resolves to the document that declared it.** `person:alice`
  is a name, not a path, so it resolves only because some document claims it.
  `graph.identity_keys` (`id`, `aliases`) are the keys that count as that claim,
  indexing records them, and reference resolution falls back to them after the
  path forms miss. A key cannot be both an identity and a relation without the
  document pointing at itself, and a key that only points at its own document is
  not reported as a relation.

  **Editing the allowlist no longer needs `mdkb update --force`.** An allowlist
  change reaches documents nothing else touched, which is the only way a widened
  key is anything other than a promise about future edits.

  **Schema v29 and v30.** v29 adds `document_aliases` and backfills the
  identities documents already declared; v30 adds a table for what the detector
  measured, left empty on purpose — nothing is inferred at migration time, and a
  hook reading an empty table says nothing, which is the correct answer until a
  detection has actually happened.

- **Cross-repository search: one daemon answers about every repository it
  knows.** A search, a graph query or a memory read used to mean the one store
  the client happened to be anchored to. The daemon now keeps a map of known
  roots in `repos.json`, seeded from `[[repos]]` in `daemon.toml` and extended
  by every store it opens, and that map survives a restart.

  **The `root` parameter is the grammar for saying which.** An absolute path is
  itself; a bare name is resolved against the known roots by last component, and
  an ambiguous one is refused by naming the candidates rather than picking one;
  a comma-separated list means those repositories; `*` means all of them and is
  accepted only by `search`, because fanning out a read is meaningful and
  fanning out a write is not. A call with no `root` means the workspace the
  client declared and the stores nested beneath it.

  **Coverage is always stated.** A fan-out reports what it read, out of what is
  known, and what it skipped and why — a repository that could not be opened is
  not an empty repository, and the footer is what stops the two reading the
  same. `daemon status` lists known and discoverable roots separately, and
  `max_active_repos` (default 5) bounds how many stores are held open at once.

- **`search.embed_nice` — embedding takes the idle cores and yields the busy
  ones.** Default 15. `mdkb embed` lowers its own scheduling priority so a
  backfill over a large corpus stops competing with the editor and the hooks
  running beside it. Unix only, and one-way: measured, an unprivileged process
  may lower its own priority and may not raise it back, which is why the call is
  made by a process whose whole job is to embed and then exit, and never by the
  daemon.

### Changed

- **A quarantined index copy is retired after 15 days instead of by hand.** The
  autoheal path left two artifacts beside the store — the corrupt database copy
  and its `.report.json` sidecar — and nothing ever removed either. A copy from
  2026-09-12 was still on disk a week later at 56 MB, with the stats banner and
  the SessionStart warmup still warning about a quarantine that had fully
  recovered: 623 documents re-indexed, `damaged_tables` empty, no entry lost.
  A warning that cannot clear itself teaches the operator to skip corruption
  warnings, which is the opposite of the point.

  `store::heal::sweep_expired_quarantines` now deletes a `*.corrupt-*` copy
  (with its `-wal`/`-shm` siblings) once it is older than
  `QUARANTINE_RETENTION`, on the existing `Context::open` path — no scheduler,
  no daemon timer — and after the salvage, so a copy can never be removed
  before its memory entries have been read out of it. Age comes from the
  `.corrupt-<unix_secs>` suffix, not the mtime: a quarantine renames the file,
  so its mtime is the last write to the *healthy* generation.

  **The `.report.json` survives the deletion.** `heal.rs` already records that
  a quarantined file on its own has never answered how the corruption happened;
  the forensics are the 1.4 KB report, not the 56 MB copy.

  Both banners now say when the copy goes rather than printing an `rm`.

- **An accepted duplication cluster stays accepted when its membership
  changes.** The ignore-list was keyed on a digest of the whole membership, so
  deleting one copy produced a different key, the decision stopped matching, and
  a finding somebody had already dismissed came back as new. The entry now
  records the membership that was reviewed, and a cluster is accepted while its
  members are a **subset** of that: a removal keeps the decision, and a cluster
  splitting in two leaves both halves accepted. Gaining a member resurfaces it —
  nobody looked at the new copy — but labelled `Changed since accepted`, with
  only the new members marked `**NEW**`, so the review that did happen is not
  repeated.

  The member key was `(module_path, name)`, which two overloads share and which
  names a different symbol after a file rename. It is now the repo-relative
  path, the language, the qualified path, the kind, the name and the signature.
  A collision here is not cosmetic: it silently suppresses somebody else's
  finding.

  The stored identity goes from 8 hex characters to the full 64. 32 bits is a
  coin flip across a few tens of thousands of clusters. Reports print a 12-hex
  prefix, the JSON surface carries both, and any unambiguous prefix is accepted
  as an id — two prefixes that both fit suppress nothing, because a lost finding
  is silent and an extra one is a line.

  **No existing ignore entry is rewritten.** The old digest cannot be un-hashed,
  so the membership it stood for is not recoverable and there is nothing to
  convert. An old entry is left alone, its cluster is reported again, and
  accepting it once more from a fresh `mdkb dup` run writes the membership down.
  That re-run is the whole migration.

- **A SessionStart telemetry row says where the time went.** The row carried
  `elapsed_ms` and nothing else, so a hook averaging 476 ms against a 200 ms
  budget — 66% of 1372 recorded runs over budget — named no phase, and
  answering from outside meant reprofiling against the store that produced it.
  Rows now carry a `phases` object splitting the total across `context`,
  `warmup`, `handoff`, `stale_deps` and `code_check`, in the order they run and
  summing to the whole.

  The split settles it: **measured 2026-09-17 on a 615-document store, the
  first SessionStart against a daemon that has not opened the repo costs 494 ms
  — 360 ms `warmup`, 132 ms `context` — and every run after it costs 1 ms
  (P50 1, P95 1 over 20 runs).** The budget is exceeded by first-touch cost,
  not by the hook's work, so an average over recorded runs mostly measures how
  often the daemon was cold.

  `latency_budget_ms` documented itself as truncating hook output when
  exceeded. It never did — it only decides which rows are copied to
  `hook-slow.jsonl`. The doc comment and both hook documents now say so.
  Truncating on a stopwatch stays rejected rather than implemented: the output
  is already bounded by `warmup_limit` and `warmup_token_budget`, and cutting a
  block mid-way because a machine was busy makes the injection
  non-deterministic.

- **Candidates that carry the same lesson are one cluster.** Clustering keyed on
  the trigger first and the lesson second, so it counted spellings rather than
  lessons. The distiller is non-deterministic: one rule comes back as six
  different triggers, lands in six clusters, and not one of them reaches the two
  distinct sessions that gate promotion — the rule is observed six times and
  promoted never, while a weak trigger promotes because its key happened to
  repeat. On the live store, 11 candidates carrying one budget-limit lesson sat
  in 9 clusters. Clustering now compares the lesson embedding first and falls
  back to the trigger key only when there is no embedding.

  The merge threshold moves from 0.85 to **0.70**, and 0.85 was a guess that the
  data refuted: on 69 real clusters it merged nothing at all, and the six budget
  candidates — the exact case it existed to catch — have a real pairwise cosine
  of min 0.427 / median 0.691 / max 0.794, so 0 of their 36 pairs reached it. A
  sweep over the same store puts the first threshold that collapses them at
  0.70, with **no** group mixing that lesson with a foreign one at any value
  down to 0.60, so 0.70 keeps a 0.10 margin.

  Matching is also against a group's nearest member rather than its first: a
  lesson's paraphrases spread out, no single point is close to all of them, and
  seed-only matching still left the budget candidates in 4 groups at 0.70. A
  candidate that reaches two groups folds them together, so the result does not
  depend on the order rows come off disk.

  Schema v27 re-runs the clustering over the candidates already stored — the
  episodes that produced them are gone, so re-mining is not available. Replayed
  against a copy of a real store the pass takes 69 clusters to 38 and the budget
  lesson from 9 groups to 1, moving 39 candidates. Clusters left empty are
  reported, not deleted: a promoted one still owns a live memory entry.

- **A prior's trigger is named selectors, not one guessed string.** The matcher
  took a single `pattern` and tried it against three different things in turn —
  the tool name, a path glob, then a command substring — stopping at whichever
  hit first. One spelling, three meanings: the distiller prompt could not say
  which was wanted and a reader of the stored row could not tell which had been
  written. Replayed over 5124 recorded tool calls, the 56 stored tool-kind
  candidates produced 308 matches of which **285 came from the bare tool-name
  arm** (`{"pattern":"Edit"}` firing on every edit), while **50 of the 56
  patterns matched nothing at all**. The one that matched for a real reason,
  `*| grep*`, hit 7 of 4802 commands — written as a glob, matched as a
  substring, so it only fired on a command containing the asterisks. The same
  lesson as `{"command_contains":"| grep"}` matches 1201.

  The trigger is now `tool`, `path_glob`, `command_contains` and
  `prompt_contains`: at least one required, all present ones ANDed, each with a
  documented case sensitivity, and a selector the context cannot supply fails
  rather than falling away. No regex — the pattern is untrusted model output,
  and `a|b` is three literal characters. `parse_distilled` refuses the old
  untyped shape with an error naming the replacement, and the distill prompt
  documents exactly this schema.

  Schema v26 **archives** existing clusters whose trigger is the untyped shape
  rather than reinterpreting them: there is no safe reading to migrate to, which
  is the defect itself. Their evidence and old matcher stay on the row, so the
  lesson can be re-expressed by hand with a named selector.

- **`mdkb update` corrects a collection pattern mdkb itself wrote.** `_root`
  was `*.md`, which indexed the files beside the README and silently ignored
  every subdirectory (issue #8). The fix to `**/*.md` could never reach a store
  that had already materialised the old value, because convention detection
  skips by collection NAME. An update now rewrites a superseded pattern and
  prints what it changed, because widening a pattern can multiply a store's
  index — one measured store went from 49 to 690 documents.

  Only a collection mdkb wrote is eligible. mdkb may correct its own past
  output; it may not overrule somebody who deliberately narrowed a collection,
  and `source` is the record of which is which.

- **A READ command that migrates the store says so.** The migration is not a
  schema bump alone — v21 deletes memory entries with unreadable ids, v23 and
  v26 archive prior clusters, v27 moves prior candidates — so a fleet survey
  run with a reporting command rewrites every store it reads. The read path
  announces it on stderr, naming the version it came from and warning that the
  migration rewrites memory entries and prior clusters.

  **The write path does not, and this entry used to say it did.** The fix for
  it was withdrawn before release: announcing on the write path meant opening
  the store read-only first, which creates the `-shm` file a WAL database
  requires and breaks the invariant that a routed mutation leaves no sidecar
  behind. A routed mutation therefore still migrates in silence. The defect is
  open, and the next attempt needs a way to read the stored version without
  opening a connection.

- **`mdkb memory audit --format json` gained `unchecked` and
  `near_duplicate_checked`.** A store with no embeddings for any active entry
  used to report the same "nothing found" a real check produces. The two fields
  say which signals could not run, so a clean report reads as a clean report.

### Fixed

- **`mdkb mcp` no longer dies in a directory that holds repositories.** The
  anchoring guard refused to start in a folder that is not itself a project,
  which is exactly what a container of repositories is; it returned `-32000`
  where it should have served every repository beneath it.

- **A frontmatter block the parser refuses is reported, not swallowed.** It used
  to be written as the JSON string `null`, which the v29 identity backfill and
  `graph relations` both skip without a word — so a document with a quoting
  mistake in its frontmatter was silently absent from the graph.

- **Nine further fixes, each small and each user-visible.** `stats` reads the
  context's config path rather than a rebuilt one; the HTTPS transport drains on
  the return path and matches the socket's error codes; hook background work
  outlives the hook that spawned it; confirming a promoted prior cluster renews
  the entry it projects; an inactive neighbour neither blocks a memory write nor
  gets pruned; `mdkb memory add --dry-run` answers the write the store would
  actually make; `mdkb cheatsheet` stops emitting a machine-specific path;
  quarantine salvage copies by column name rather than by position; and an
  unknown subcommand names the ones that exist instead of only refusing.

- **A `config.toml` that cannot be parsed now says why.** `load_or_default` was
  `load(path).unwrap_or_default()`. A TOML syntax error, an unknown enum value
  or a wrong type discarded the whole file — not the one bad field, every
  setting the user had written — while `load` had already produced a precise
  message naming the key and the values it accepts. Nothing logged it and
  nothing returned it, so the user read a config they had edited and a program
  that ignored all of it. Found while adding `graph.relations`: serde correctly
  rejects `relations = "sometimes"` and names the three valid values, and the
  fallback threw that message away and yielded `auto`.

  `Config::load_or_report` returns the defaults **and** that message.
  `load_or_default` keeps its infallible signature and logs it through
  `tracing`; `mdkb update` and `mdkb stats` print it on stderr — where a
  diagnostic belongs, and the only place it can appear under `--format json`
  without changing a shape the TUICommander dashboard plugin parses. The
  whole-file fallback stays, now as a decision rather than an accident: a store
  must open when its config does not, and serde aborts the entire
  deserialisation on the first bad value, so there is no half-config to keep.

- **A lifecycle hook outside a project ends quietly instead of refusing.** The
  store-anchoring guard sits at the top of `run_cli` and covered every command
  but `init`, so the five events the harness fires unconditionally —
  `session-start`, `user-prompt-submit`, `pre-tool-use`, `post-tool-use`,
  `stop` — reported `refusing to anchor a store at …: it holds git repositories
  (or is your home directory)` every time a session started outside a repo.
  Twice per event, in fact: the installed hook line is
  `if ! mdkb hook X; then MDKB_NO_DAEMON=1 mdkb hook X; fi`, so a failure ran
  the whole thing again.

  The guard is unchanged and still correct — a store at a repo container or at
  `$HOME` would index every repository underneath it. What changed is who hears
  about it. An event nobody asked for, with no store to record into and no
  human reading its stderr, now exits 0 in silence. Everything invoked on
  purpose still fails loudly, `mdkb hook search`, `reindex`, `memory-write`,
  `memory-confirm` and `status` included: silence there would hide the miss
  from the caller that meant to read or write something.

- **The distiller spawn tests run on Windows instead of assuming a Unix shell.**
  Thirteen unit tests drove the distiller with `sh -c` stubs — `cat` to echo the
  prompt back, `printf` to emit a distilled prior. Neither program exists on
  Windows, so all thirteen failed there with `program not found`, and they were
  newer than the last CI run that reached the lib suite: the spawn path had
  never executed on the platform whose process model differs most.

  They now build a stub the spawn path really executes — an `sh` script on Unix,
  a PowerShell script on Windows — with the canned stdout and stderr in files
  beside it. Nothing the test feeds the parser travels on the command line,
  because `cmd.exe` does not undo the MSVCRT-style quote escaping Rust applies
  to arguments and the distilled JSON would arrive mangled; `powershell -File`
  also carries a multi-line prompt into argv intact, which a batch stub cannot
  promise. Coverage is kept rather than gated off: Windows `--lib` goes from
  1953 passed / 13 failed to 1955 passed / 0 failed, and the whole suite is
  green on the host — 48 integration targets, 442 passed, 0 failed.

- **The store's own paths stop being two different spellings on Windows.**
  `Context::open` canonicalizes the store directory, deliberately: locks are
  keyed on that path as a string, and two spellings of one directory give two
  lock domains over a single database. On Windows `std::fs::canonicalize`
  returns the extended-length form `\\?\C:\Users\…`, so every path derived from
  it — `memory_dir()`, `db_path` — carried the prefix while `ctx.root()`, which
  is stored as the caller passed it, did not.

  `Path::strip_prefix` between those two returns `None`, and both callers in
  memory git-sync treat that as "git cannot answer". So on Windows
  `committed_deletions` reported no committed history and `gitignore_shadow`
  reported no shadowing — **without running git at all**. A colleague's
  committed `git rm` of twelve entries read as unexplained loss and the
  deletion cap archived none of them, and a parent `.gitignore` excluding
  `.mdkb/` wholesale was never reported. Both are the failure the code exists
  to prevent, and both were silent, because a `None` here is indistinguishable
  from "not a git repository".

  `domain::canonicalize_plain` now does the canonicalizing and drops the
  prefix, at all three `Context` open paths. The identity guarantee is
  unchanged — one deterministic spelling per store — and the prefix loses
  nothing, because it only ever precedes an already-absolute path. Unix is
  untouched. This is the third time this prefix has cost something here: it
  also made SQLite's `ATTACH` fail during a heal, which reported "salvaged 0
  memory entries" over a file that still held them, and it made `git clone`
  answer "hostname contains invalid characters". The rule has one owner now.

  *(Found by running the suite on a Windows host. Worth recording that the
  first diagnosis — git treating `\` in a pathspec as a glob escape — was
  reasoned out from the source and was wrong; git for Windows accepts either
  separator. Only instrumenting the real machine showed git was never being
  invoked.)*

- **The `Test Windows` job runs the suite instead of stopping at a compile
  error.** `tests/e2e_daemon_singleton.rs` imported `mdkb::daemon::singleton`
  unconditionally, but `daemon::singleton`, `ipc_server` and `spawn` are all
  `#[cfg(unix)]` — the daemon is a Unix-socket design end to end. On Windows the
  import resolved to nothing and the job stopped there, before running a single
  test, which is why every Windows defect below it was invisible rather than
  failing. The file now carries `#![cfg(unix)]`, as four sibling daemon E2E
  files already did; no coverage is lost, because the code under test does not
  exist on Windows. Separately, `two_clones_converge_without_a_manual_import`
  passed `git clone` a path straight from `std::fs::canonicalize`, which on
  Windows is the extended-length form `\\?\C:\Users\…`; git reads the leading
  `\\` as the start of a UNC share and answered "hostname contains invalid
  characters". The suite strips that prefix now. With both gone the job compiles
  and runs 1926 unit tests, and it immediately found the git-sync pathspec
  defect above. *(Diagnosed by Steve Muchow (@smuchow1962) in #12 / #13, whose
  Windows-parity series is what made this job worth having.)*

- **A change the watcher dropped can no longer sit unrecovered.** The watcher
  drops events when its 100-slot channel fills and sets a flag that schedules a
  full rescan — measured on 2026-09-17, a 500-file burst produced 793 failed
  `try_send` calls, and the rescan did cover every file. But the flag was only
  read in the flush arm, which runs only when a batch, a doc update or a memory
  sync is already pending. A burst whose delivered events all route nowhere —
  the shape of a `cargo build`: hundreds of artifacts, not one of them a source
  file — left the loop blocked with the flag set and nothing scheduled to read
  it, so an edit dropped in that same burst stayed out of the index until some
  later routed change happened to arrive. The flag is now read on every
  delivered event, and a drop alone is enough to arm the flush. Separately, the
  recovery rescan used to do nothing at all, and say nothing, when a corrupt
  database had closed the index connection — the flag that scheduled it was
  already spent, so that gap was permanent. It reopens the index first.

  Related, and worth knowing before diagnosing this again: `code.sqlite` is in
  WAL mode, so under a daemon that holds the connection open its mtime sits at
  the last checkpoint. `ls -l` on it can read days old over a perfectly current
  index. `mdkb stats` reports the real state.

- **`code impact` no longer walks through a call it could not place.** An
  arrival at tier 7 means the caller wrote this name and no rule could say it
  meant this symbol. The walk expanded it anyway, so everything behind a bare
  name match was reported as impacted — for a common name, most of the index.
  Reported and expandable are now two states: every arrival is reported, only
  placed ones are walked through, and a symbol first reached ambiguously is
  still expanded if a placed call reaches it later (with the budget of the path
  that qualified it, not of the one that named it). The answer splits into the
  actionable radius and an ambiguous frontier, and carries a coverage note
  saying how many arrivals the walk stopped at — a truncated radius used to
  read as exhaustive. `mdkb code impact --format json` is one document with
  `targets`, `ambiguous` and `stopped_arrivals`.

- **A behavioural prior stops being injected when its lesson is gone or
  contradicted.** The 30-day TTL lives on the memory entry, never on the
  cluster, and the injection path read `prior_clusters` alone: a prior whose
  entry had lapsed, been archived or been deleted kept firing a lesson that no
  `mdkb memory` command would serve any more — the reader could not even look
  it up. The promoted list now joins the entry and applies the same liveness
  rule as every other read, so an expired prior leaves the injection path the
  moment `mdkb update` archives it, and comes back if the entry does.
  Separately, the `refuted` state the schema always named and nothing ever
  wrote is now written: after at least three settlements, a cluster the errors
  contradict more often than a person confirms is demoted out of injection, and
  a human verdict on the projection is what brings it back.

- **Every memory write path runs the same duplicate check.** The near-duplicate
  gate lived inside `memory add` and the MCP write, and it only ran when the
  caller happened to supply an embedding. Every import — a directory of files,
  a single file restore, a JSON bundle, and the git sync — went straight to the
  insert, so a file could restore an entry the interactive path would have
  refused, and the same memory could sit in a store twice under two ids. The
  check is now one function with one named threshold
  (`NEAR_DUPLICATE_DISTANCE`), and a write that brought no vector gets one.
  It has two arms: an identical title, which needs no model and so still works
  on a cold store, and meaning, which catches a reworded restatement
  (measured: cosine 0.99 refused, 0.917 not — the bar is near-verbatim). A git
  sync never fails the whole pass on one repeated file; it reports
  `duplicates_skipped` and leaves the file alone.

- **`--entry-type` narrows memory search instead of replacing it.** Asking
  `search --scope memory --entry-type decision` dropped to a token-AND
  full-text query with no vector leg, so a paraphrase the same search recalled
  perfectly without the flag returned nothing with it. The filter now runs
  inside both legs of the one hybrid search, and it applies to the memory half
  of an unscoped search too, where it used to be discarded in silence.
  Not-yet-due reminders are hidden from a typed search, as they already were
  from every other search and listing.
- **`search --format json` emits one JSON document.** Searching the default
  scope printed two arrays under `## Documents` and `## Memory Entries`
  markdown headings, so `mdkb search q --format json | jq` failed on the first
  line and every caller fell back to parsing prose. The combined scope now
  prints a single object with `documents` and `memory` keys. `--format csv`
  no longer carries markdown headings either; its two tables stay told apart
  by their header rows.
- **`get` accepts the paths `graph` accepts and the one `search` prints.**
  `search` displays a hit as `collection:path`, and pasting that back into
  `get` failed, as did `stories/archive/x.md` and a path without `.md` — while
  `graph links` resolved all of them. Both commands now share one resolver, so
  a path is a path whichever command reads it.
- **`graph dangling -c <collection>` scopes the report.** On a store that
  indexes session transcripts alongside documents, the real gaps in one
  collection were buried under another's noise. The filter applies to the
  edge's source document.

The eleven entries below landed in `ec6381d`, which carried no changelog of its
own. They are recorded here after the fact, from the stories and re-verified
against the code.

- **Recall is gated on an absolute score, not a relative one.** Fusion scores
  are max-normalized, so the best match to any prompt scored 1.0 and the floor
  could not reject it — a question the store had no answer to still injected
  the store's best guess. Admission is now a cosine floor measured against the
  query embedding (`search.memory.min_recall_cosine`, 0.40) **or** a strong
  lexical match — an identifier, an exact phrase, several rare terms — because
  embeddings are weak on identifiers and BM25 set membership is not evidence
  when the query is OR-expanded. Confidence left the admission decision
  entirely and orders results only: a well-confirmed unrelated entry is still
  unrelated. 0.40 is read off a precision-recall curve over 36 held-out queries
  and 40 labelled in-domain negatives, by the rule "the lowest floor admitting
  no negative"; the test asserts the rule, so a fixture change reopens the
  number. Cost recorded honestly: hybrid recall@5 fell from 1.000 to 0.583.
  `mdkb eval recall` gained `--min-precision`, because lowering the gate
  *raises* recall and a recall floor alone cannot catch its removal.

- **One memory search on every surface.** The CLI ran a token-AND full-text
  query with no vector leg while the MCP tool and the recall hook ran hybrid,
  so the same question answered differently depending on where it was asked.
  All three now build the same OR-expanded expression
  (`store::search::build_recall_query`) and call the same engine
  (`search_entries_recall` → `search_entries_hybrid_fts`) with the same
  absolute floor; the token-AND variant is deleted. The CLI gained the vector
  leg it never had. OR-expansion is only safe because admission became
  absolute: the expression generates candidates, it does not decide relevance.

- **The vector leg of document search honours `--collection`.** The BM25 leg
  filtered by collection and the vector leg did not, so a scoped search
  returned documents from outside its scope whenever the semantic half found
  them. Both legs feed one aggregation that is now filtered once, after
  aggregation.

- **Following an edge is not a read.** Recall's one-hop expansion and
  `memory link` went through a resolver that bumped `access_count` and stamped
  `last_accessed`, so a machine walking the graph inflated the popularity
  ranking that decides what SessionStart warms up. There is one resolver now
  and it never tracks; the tracking variant is deleted rather than left in the
  codebase as a trap.

- **A refutation writes `corrections` and is weighted heavier than a
  confirmation.** `memory confirm --outcome refuted` had no column to write to,
  so the staleness graph could not see it. `corrections` and `last_refuted_at`
  are now first-class, belief is `(1+c)/(2+c+3r)` — twenty confirmations and
  one authoritative refutation used to still score 0.913 — and an entry whose
  last signal was a refutation is **disputed**: never injected unasked until it
  is reconfirmed or replaced, while an explicit `search` still returns it. A
  refutation never touches `last_confirmed_at`. Disputed is derived, not a new
  status: `status` is projected to the git-tracked markdown, and a machine-local
  refutation must not rewrite a tracked file.

- **`memory rm` and `prune` are atomic with the disk archive.** Both flipped
  the row and left the file, and the next git sync read the file and revived
  the entry — a delete that undid itself one sync later. Both paths go through
  one `archive_then_remove`.

- **Redaction covers home paths and usernames.** Evidence sent to the distiller
  carried `/Users/<name>` and `C:\Users\<name>` verbatim. Only the user segment
  is rewritten (`~`, `%USERPROFILE%`), so `/etc/hosts` and an already-tilde
  path are untouched.

- **The distiller prompt derives the trigger kinds from the schema.** The
  prompt listed them as a literal, so adding a kind to `VALID_TRIGGER_KINDS`
  left the model being asked for the old set. It interpolates the constant now,
  closing the third side of a triangle already pinned between the constant and
  the matcher. `setup check` covers a schema-blind model.

- **`coupling` says which edge kind suppresses a pair.** The module doc listed
  four kinds; the code has only ever suppressed on `Calls` at tiers 1–2. A pair
  connected only by, say, `Implements` is reported, and the doc now says so
  with the reason — a trait and its impl make no claim to change together.
  Widening `resolved_edges` stays out of scope until a co-change pair connected
  by another kind is measured as a false positive.

- **`code_graph` discloses that receiver-type inference is Rust-only.** A
  TypeScript method call resolves on its written name, which reads identically
  to a fully inferred Rust answer. The note is emitted only when the weakness is
  actually present — a non-Rust file with an unresolved or bare-name arrival —
  because a non-Rust symbol whose calls all placed at tiers 1–2 is as
  trustworthy as a Rust one, and every MCP token is charged on every turn.

- **`code_index_hits` ordering is deterministic and says what it hid.** Six
  definitions of one name came back in whatever order SQLite produced, and the
  block silently kept the first five — so the same query gave a different answer
  between runs, and `find_symbol_by_name` took `.next()` off the same unordered
  result. The order is in the shared SQL constant, by `(file_path, line_start)`,
  so every caller gets it, and the block states how many definitions it hid.

## 3.9.0 (2026-09-14)

Two questions the index could not answer before: *what does this repository say
twice?* and *what changes together without any edge saying why?*

Read the duplication report knowing what it is worth. Measured on this
repository, 66% of the lines it claims sit at exactly the threshold, and a
hand-classified sample of that bucket was 5 false positives out of 8. The
trustworthy core is the clusters at 0–3 bits apart. The numbers are under *The
structural threshold* below, because a reader who does not have them will
over-trust the headline.

This release also resolves the concrete defects tracked in issues #5–#11 and
adds the missing collection update command. CI now includes a native
`windows-latest` test job instead of relying only on cross-compilation and
portable unit tests.

### Added

- **Session start advertises the power features it can activate.** Every
  initialized repository receives one compact instruction for `* <prompt>`
  recall and `mdkb cheatsheet`, even before the memory index has entries. The
  cheatsheet now includes collection updates and the developer telemetry
  commands that were previously absent.
- **Privacy-minimized developer telemetry profile.** `mdkb setup developer`
  enables repository-local recall measurements with bounded retention (30 days
  by default), preserves unrelated config and comments, and creates a private
  256-bit key at `.mdkb/telemetry.key`. Query correlation now uses keyed
  HMAC-SHA-256 instead of an unsalted digest; prompt text is still never stored.
  `mdkb metrics status` exposes activation, retention, key presence, and event
  count without exposing the key, while `mdkb metrics purge --yes` routes
  deletion through the daemon's single-writer protocol. End-user defaults and
  the prompt-recall sigil remain unchanged.

- **Native lifecycle hooks over HTTP and HTTPS.** Both network transports now
  expose `POST /hook/{method}` through the same dispatcher, repository registry,
  and shutdown work gate as Unix hook IPC. Claude Code setup accepts
  `--http-url`; UserPromptSubmit, PreToolUse, PostToolUse, and Stop become native
  HTTP handlers with bearer authentication, while SessionStart remains a
  command hook because that event does not support HTTP handlers.
- **Complete MCP tool annotations.** All 12 advertised tools declare read-only,
  destructive, idempotent, and open-world hints so an agent can reason about
  side effects before calling them.
- **`mdkb dup` reports duplicated code**, and `search scope="duplicates"` asks
  the same question over MCP. One handler serves both surfaces, so the CLI and
  the MCP server cannot disagree about the same repository, and there is no
  thirteenth MCP tool: the audit is a scope on the search tool that already
  exists. `--file` scopes the sweep, `--min-nodes` sets how big a body must be
  to be worth comparing, `--threshold` overrides the semantic floor.
- **Review mode: `mdkb dup --since <ref>`**, and `since` on the MCP search.
  The whole-repository sweep is the audit; the daily question is narrower —
  *what did **this change** duplicate against code that already existed?* The
  distinction that makes it work is where the narrowing happens. `--file`
  narrows the **candidates**, deciding what gets fingerprinted at all. Review
  mode must not, because the code your change duplicated is by definition code
  your change did not touch, so narrowing the candidates first deletes the very
  symbols the answer is made of. The whole index is fingerprinted and clustered
  as always, and only the **report** is narrowed, to clusters with at least one
  member among the changed files. On this repository a sweep of 690 clusters
  came back as 230 against an uncommitted working tree, and the unchanged twin
  is still named in each one — which is the finding. (The exact pair moves with
  the tree; what does not is that the twin survives the narrowing.) Note that a
  worktree shares its main worktree's store by design, so `--since` compares
  the tree the store is anchored to, not the checkout you typed the command in.
  Two behaviours a test pins: an unresolvable ref is an
  error and never an empty report, because an empty report reads as "your change
  duplicated nothing"; and untracked files count, because `git diff --name-only`
  lists tracked work only while a brand-new file duplicating existing code is
  the archetypal finding.
- **`mdkb coupling` reports files that change together with no edge between
  them.** Two files with shared commits in git history and no
  `Calls`/`Uses`/`Expands`/`Implements` edge in the code graph — an implicit
  contract, a config kept in two places, a test that knows the implementation.
  No new column and no new table: `git log --name-only` joined against the index
  that already exists. Defaults are 5 shared commits over 12 months; `--ref`,
  `--since` and `--min-cochanges` override them. Two filters decide whether the
  output is a report or noise, both added because the unfiltered run produced
  noise: only files the index parsed are paired, since a path with no symbols
  can carry no edge by construction (without it, 51 of 61 pairs here were
  `Cargo.lock` ↔ `Cargo.toml` and friends); and commits touching over 100 files
  are dropped whole rather than truncated, because a repo-wide sweep is one
  event and not evidence about any two of its files — it is also where the O(n²)
  pair expansion would go, a 500-file commit alone contributing ~124,750 pairs.
  15 pairs on this repository, in 0.11s of CPU after the index is open. CLI
  only; there is no MCP scope for it yet.

- **Store namespaces, so a consumer's test suite cannot pollute the store its
  sessions warm up from.** `MDKB_NAMESPACE=<name>` points a process at
  `.mdkb/namespaces/<name>/` — its own index, projection and locks — which no
  read of the default store can see and the store-level `.gitignore` never
  commits. A process carrying a test runner's marker (`NODE_TEST_CONTEXT`,
  `VITEST`, `JEST_WORKER_ID`, `PYTEST_CURRENT_TEST`) is routed to the `test`
  namespace without asking; `MDKB_NAMESPACE=default` opts back out. Namespaced
  processes never use the daemon, and the daemon refuses to start in one. The
  file watcher reconciles the projection of the store it opened, namespaced or
  not. Motivated by three `wiz-bridge-test-<timestamp>` entries and a `retest-001`
  found active in a live store.

- **Warmup eligibility is an allow-list.** The pool admits topics, problems,
  decisions and priors (the last only for the reserved confidence-gated slot).
  Handoffs, reminders and net-refuted entries (`corrections > confirmations`)
  never compete for a slot; the newest handoff and due reminders still arrive
  through their own queries.

- **`mdkb collection update <name> [--path P] [--pattern G]`** changes a
  collection in place. Changing a pattern used to mean `collection remove` +
  `collection add`, which drops every indexed document and forces a full
  re-embed of files whose content never changed. The update keeps `created_at`
  and `source`, validates the new path and pattern before writing, and refuses
  a call that names neither. The saving applies to `--pattern`: a document is
  keyed by its path relative to the collection's base, so `--path` moves the
  base out from under the existing rows and the new one is indexed — and
  embedded — from scratch. *(#11, reported by Stefano Straus (@sstraus))*

- **[docs/graph.md](docs/graph.md)** — how graph edges are created, how a
  reference resolves (and what is tried before it is called dangling), what each
  query answers, and when to reach for the graph instead of search.

### Changed

- **Prompt recall is gated by the final hybrid score.** Memory recall now returns
  its BM25/vector relevance fused with confidence, and `min_recall_score`
  filters that result instead of filtering on age-derived confidence alone.
  Topics, problems, and decisions no longer decay merely because they are old;
  reminders, priors, and handoffs retain lifecycle decay.
- **Call resolution understands receiver types.** Method calls retain their
  written qualifier and an inferred receiver type; the resolution cascade and
  coupling audit share that evidence instead of treating every same-named
  symbol as connected.
- **rmcp upgraded from 0.14 to 3.3.** The HTTP/HTTPS MCP surface keeps the same
  12-tool semantic contract while adopting current JSON Schema conventions.
  Bearer auth and constant-time token checks protect both MCP and HTTP hook
  routes; MCP additionally validates the Host header against an allow-list.
  RUSTSEC-2026-0189 is no longer present.
- **Duplication clusters use complete linkage.** Similarity is not transitive.
  Union-find closed it transitively anyway, and on this repository that produced
  one component of 3209 symbols across 241 modules whose widest pair sat 47 bits
  apart against a threshold of 12 — half the report was noise. A member now
  joins a group only if it is admissible with **every** member already in it, so
  the group's diameter is bounded by the threshold by construction rather than
  by hope. Seeding is ordered by simhash and not by row id, so editing a file
  above a symbol cannot renumber the groups an ignore-list is keyed on. 21
  clusters became 758; the widest pair went from 47 bits to 12; the largest
  cluster from 3209 members to 26. 19 of the 21 pre-existing cluster hashes were
  unchanged, so accepted-duplication decisions survived the fix — the two that
  moved are the two that were out of contract.
- **The structural threshold is 6 bits, was 12.** The clustering fix bounded the
  groups but not the cut. At 12 bits, 497 of 706 clusters sat at exactly 12 and
  another 105 at 11 — 85% of the mass pressed against the boundary. A threshold
  that finds real duplication has its mass near 0; one whose mass sits on its
  own cut is reporting whatever fits. Two competing explanations were tested and
  one was ruled out: the share at the cut held at every body size (70% for
  bodies over 100 AST nodes, 63% over 200), so it was the threshold and not an
  entropy floor on small bodies. Reported lines halve, 38931 to 19200.

  The distribution did **not** come off the boundary. One sweep of this
  repository, 690 clusters claiming 22727 lines, broken out by the distance
  that admitted each one (`mdkb dup --format json` is where these come from):

  | bits apart | clusters | lines claimed | share of lines |
  |---:|---:|---:|---:|
  | 0 | 40 | 922 | 4.1% |
  | 1–3 | 38 | 854 | 3.8% |
  | 4 | 57 | 1397 | 6.1% |
  | 5 | 124 | 3619 | 15.9% |
  | **6 (the cut)** | **371** | **15034** | **66.2%** |
  | semantic (cosine, no distance) | 60 | 901 | 4.0% |

  Halving the threshold moved the cliff; it did not remove it. The shape belongs
  to simhash over shingles, not to the number 12, so 6 is an improvement and not
  a settled answer. Hand-classifying a random sample says the same: 8 clusters
  from the 6-bit bucket gave 1 clearly worth extracting, 2 true but marginal and
  5 false positives, while 6 drawn from the 0-bit bucket were 6 for 6 genuine.
  Treat the ≤3-bit clusters as the report's core.
- **`mdkb dup` reports by bucket, not as one number, and ranks bucket-first.**
  The table above was one sweep, printed once, in this file. Every run now
  prints its own: after the headline, a table of clusters and duplicated
  lines per bucket — `0`, `1-3`, `4`, `5`, `at cut`, `cosine` — so a reader
  calibrates without re-deriving the table by hand. `--format json` carries
  the same `buckets` summary next to `evidence.hamming`; CSV is unchanged,
  since it is already one row per member and a repeated bucket column would
  not read as a table there. `rank()` used to order by module spread, which
  put the noisiest cut-band clusters on top — the ones the hand sample called
  wrong two times in three. It orders by bucket first now, then the same
  spread-before-reach tie-breakers, so a single-module 0-bit finding outranks
  a twelve-module 6-bit one instead of losing to it.
- **The semantic pass is opt-in: `mdkb dup --semantic`.** `dup` runs a
  structural pass over fingerprints and a semantic pass that embeds every
  body. On this repository the second one took **817 s of an 818 s run** to
  add 69 of 767 clusters — 4% of the findings for 99.8% of the time. It is now
  off unless asked for: `--semantic` or any `--threshold` override turns it on
  for one run, and `semantic = true` under `[code.duplication]` is the standing
  opt-in (the key was `enabled` earlier in this cycle, and never shipped under
  that name). Over MCP there is no new field — passing `threshold` to
  `search(scope="duplicates")` is the opt-in, which is what the parameter's
  schema now says. A default `dup` never constructs the embedder at all, so a
  machine with no model on disk and no network gets the structural report in
  seconds instead of a download; a model that is configured but will not load
  still degrades the run rather than failing it.
- **The semantic pass costs a third and survives a Ctrl-C.** Measured on 2323
  bodies, cold cache, release build: **479 s and 13.3 GB peak before, 168 s and
  4.6 GB after** — 2.85× less wall time, 2.9× less memory. Three changes, none
  of which touch the structural half:
  - Input is cut at 256 tokens rather than fastembed's 512. Attention is
    quadratic in sequence length, so the bodies long enough to be truncated are
    exactly the expensive ones.
  - Bodies are sorted by length before batching. fastembed pads every batch to
    its longest text, and candidates used to arrive in file order, so each short
    body paid the token cost of its longest neighbour.
  - Vectors are written every 256 bodies instead of once at the end. A pass
    interrupted at minute 12 used to lose all twelve minutes; it now loses the
    current chunk. This is also what caps the memory: the old code held every
    vector until the last body was embedded.

  `dup.sqlite` gains a `meta` table recording `model:dimensions:max_tokens`. A
  vector is only comparable with vectors computed the same way, and nothing else
  would notice a change — the key is the body hash and the body did not change.
  A mismatch drops the embeddings and keeps the simhashes, which cost no model.
  The first run after this release drops the whole embedding cache, because what
  produced it was never recorded.

  Structural cluster hashes are byte-identical before and after, on both corpora
  measured. The `cosine` bucket is not: 53 of 59 clusters survive, 6 drop and 8
  appear, all fourteen scoring between 0.7019 and 0.8140 against a 0.70 floor.
  That is threshold-boundary churn rather than a loss — several are the same
  finding with different membership — and it lands in the bucket the report
  already ranks last.
- **A semantic sweep from the CLI runs at background priority.** It still costs
  the same CPU-seconds; it stops taking a core away from the editor and the
  build that are running next to it. macOS gets `PRIO_DARWIN_BG`, which throttles
  disk I/O along with CPU — right for a sweep that reads the index once and then
  sits in ONNX for minutes; other unix gets nice 19. Never the daemon: it answers
  interactive searches from a long-lived process, and backgrounding that would
  make every search pay for an audit nobody asked it to run.
- **Thirteen language parsers share one parse-and-collect helper, and their
  walks are data.** `mdkb dup` found the same four lines — parse, bail quietly
  on unreadable source, allocate, hand over the root — written out 50 times.
  They are now `CachingParser::collect`. Exactly 13 sites keep the old shape and
  they are all `parse_symbols`, whose walk is a `&mut self` call that cannot be
  made while `self.parser` is borrowed by `collect`: a real borrow conflict, one
  per language. That alone reduced no duplication — 606 clusters before, 606
  after — because the 13 `find_calls_impl` methods got shorter, not fewer.
  `LanguageParser` now takes the walk as data instead: a plain `fn` pointer
  returned by `calls_walk`, `uses_walk`, `defines_walk` and three siblings, with
  the six `find_*` methods sharing one body in the trait. The trait stays object
  safe, which it must, since it is used as `Box<dyn LanguageParser>`.
  Duplication in `src/code/parsing` went from 7143 lines to 7051 at an unchanged
  113 clusters, and the three clusters the work was started for are gone. It
  shrank rather than vanished: a `calls_walk` cluster now stands where
  `find_calls_impl` stood, over the same 11 modules, at 50 duplicated lines
  against 80. Thirteen trait implementations must exist; what a refactor can
  remove is how much each one has to say.

### Fixed

- **Windows test coverage follows the current architecture.** The native CI
  suite keeps Unix-socket-only writer tests on Unix while retaining portable
  singleton coverage on Windows, exercises directory aliases when Developer
  Mode permits them, and compares native paths by component so separators and
  spaces in executable paths do not create false failures. HTTP/HTTPS hook
  dispatch and in-flight work draining now live outside the Unix-socket module,
  so the portable servers compile and run on Windows too.
- **Every memory-writing surface uses one mutation pipeline.** CLI, MCP, batch,
  import, and hook-driven writes now share duplicate admission, embeddings,
  edges, revisions, and Markdown projection behavior.
- **Shutdown and configuration are explicit.** HTTP/HTTPS accept loops stop
  before in-flight work drains, detached daemon stderr goes to its log file,
  and dead configuration knobs have been removed so unknown keys are reported
  by dotted path instead of pretending to work.
- **`mdkb dup` and `mdkb coupling` honour `--format`.** The flag is declared
  `global = true`, so both commands advertised `json`, `csv` and `markdown` in
  their own `--help` — and printed the prose report whatever was asked for. A
  flag a program accepts and then ignores is worse than one it rejects. Both now
  render the findings they already ranked: JSON carries `evidence.hamming`,
  which the prose only spells out in a sentence, so a caller can bucket the
  findings by distance — the thing the section above says a reader has to do.
  CSV writes one row per member under a repeated cluster key, and quotes any
  field holding a comma. `text` and `markdown` stay one surface, because the
  prose report is markdown already. One deliberate exception: a repository with
  no code index prints its prose in *every* format, since
  `{"clusters": 0, "findings": []}` is indistinguishable from "nothing is
  duplicated here" — the one answer an unindexed repository must not be able to
  give.
- **`mdkb init` no longer freezes its defaults into the config it writes.**
  `Config` and all 20 of its sections are `#[serde(default)]`, so an absent key
  takes the value in the code — but `init` was writing every default out as live
  TOML, and a **present** key beats the code. Every store ever created was
  pinned to whatever the defaults were on its creation date, which is why
  lowering the duplication threshold reached nobody until this was found. `init`
  now writes the same defaults commented out: the options stay discoverable, the
  code stays the single place a default lives, and uncommenting a line is what
  it looks like — a deliberate override.

- **An MCP `memory_write` projects its entry to disk, like `mdkb memory add`
  always did.** The MCP path wrote the row and stopped; the `.md` appeared only
  when the daemon's watcher, `mdkb update` or `mdkb memory sync` next ran, so
  the git-tracked projection silently diverged from the index after every MCP
  write. `memory_delete` had the mirror defect: the file stayed in `entries/`
  and the next reconciliation re-imported the deleted entry. Both doors now
  share the CLI's post-write and post-delete steps. The watcher recognises the
  store's own projections by their recorded hash and skips the reconciliation
  pass for them, so a write no longer costs a whole-directory scan.

- **Hook telemetry and the quarantine banner follow the store the process
  opened.** A namespaced hook appended `hook-events.jsonl` to the default
  `.mdkb/`, and a namespaced session reported the default store's quarantine
  markers instead of its own. Nothing escapes a namespace now, telemetry
  included; the code index stays deliberately shared, with the reasoning
  recorded at the site.

- **`mdkb memory prune` no longer archives durable knowledge for want of a
  signal nothing writes.** It selected every active entry whose
  `last_accessed` was older than `--days`, or NULL with an old `created_at`.
  `search` — the dominant read path — deliberately records no access, so
  `last_accessed` was NULL for 41 of 41 entries in a live store, and
  `prune --days 90` would have archived every topic, problem and decision older
  than 90 days regardless of how often it was consulted. Topics, problems and
  decisions are now retired only by an explicit `--ttl`; age applies to
  reminders, priors and handoffs alone, sparing the newest handoff (the next
  session's thread) and reminders not yet due. `--dry-run` lists exactly the
  set a real run archives. Help text and the cheatsheet now describe what the
  command does rather than a guarantee it could not keep.

- **A live-connection lock probe no longer mistakes contention for a real I/O
  error.** The probe keyed on `ErrorKind::WouldBlock`, which is what a
  contended `flock` produces on Unix. Windows returns
  `ERROR_LOCK_VIOLATION` (os error 33), and Rust does not map it to
  `WouldBlock` — so a store that was merely busy read as broken, and heal,
  quarantine and salvage ran against a database nothing was wrong with. The
  check now asks the platform (`fs4::lock_contended_error()`) rather than one
  error kind, and the daemon singleton uses the same predicate so both agree on
  what "already held" means. *(#5, reported by Steve Muchow (@smuchow1962))*

- **`mdkb schema` no longer overflows the main-thread stack in debug builds.**
  Windows gives the main thread 1 MiB, against 8 MiB on Linux and macOS, and a
  debug build of the clap command tree does not fit. All CLI work now runs on a
  thread this program sizes itself (8 MiB), so the stack no longer depends on
  which platform started the process. The report blamed the recursive
  `command_to_json` serializer; measuring it on macOS aarch64 showed
  `Cli::command()` alone needs between 768 and 896 KiB and the serializer adds
  nothing measurable — making the serializer iterative would have fixed nothing.
  *(#6, reported by Steve Muchow (@smuchow1962))*

- **`mdkb hook` runs on platforms without a daemon instead of exiting 1.** Host
  hooks are contractually exit-zero, and the whole hook client was compiled out
  where unix sockets do not exist, so every lifecycle event failed loudly and
  Claude Code surfaced the noise. Only the socket transport is unix-specific
  now: elsewhere the same commands take the in-process route
  `MDKB_NO_DAEMON=1` already selected. `hooks.daemon_required = true` still
  refuses, with a message that says the platform has no daemon rather than
  blaming an environment variable the user did not set. *(#7, reported by Steve
  Muchow (@smuchow1962))*

- **`mdkb init` indexes the whole tree, not just its top level.** The implicit
  `_root` collection was created with the non-recursive pattern `*.md`, so a
  repository whose documentation lives in subdirectories was indexed as almost
  empty. It is `**/*.md` now. Because that pattern overlaps every collection
  below it, a document is claimed by the collection with the most specific path
  — adding `docs/` to a store no longer leaves its files indexed twice, and
  removing it hands them back to `_root`. The single-file update path applies
  the same rule as the full walk, so incremental and full indexing cannot
  disagree about who owns a file. Two notes for an existing store: it keeps the
  `_root` pattern it was created with — nothing rewrites a collection behind the
  operator's back — so fix it with `mdkb collection update _root -p '**/*.md'`;
  and the ownership rule applies to *every* overlapping pair on the next
  `update`, so a document currently indexed under both an outer and an inner
  collection loses its row (and embedding) in the outer one. That is the
  intended de-duplication, but it is a data change, not just a query change.
  *(#8, reported by Stefano Straus (@sstraus))*

- **An empty or whitespace-only query returns no rows instead of an FTS5 parser
  error.** FTS5 answers an empty `MATCH` with `fts5: syntax error near ""`,
  which reached the caller verbatim through search, memory search, bm25 and the
  hybrid paths. All of them share one guard now. The hybrid path stops before
  the vector half too: ranking a corpus against the embedding of an empty string
  returns arbitrary neighbours, which is worse than returning nothing. The MCP
  hint on an empty result set now names the empty query instead of advising the
  caller to reach for Grep over a query it never supplied. *(#9, reported by
  Stefano Straus (@sstraus))*

- **A long `update` on the daemon is no longer cut off five seconds into
  shutdown.** In-flight requests were drained under the grace period meant for
  idle sockets — five seconds, against the hour the CLI itself budgets for a
  mutation. On any shutdown (a signal, or the 30-second watcher that retires the
  daemon when its executable is replaced by `cargo install`) the client saw
  `io: early eof` or `Connection reset by peer` while the daemon went on to
  finish the write as its runtime drained the blocking pool: a failure reported
  for work that succeeded. Requests that have started executing are now drained
  on their own budget before the socket-level grace. A second signal exits the
  process outright: tokio keeps its handler installed after the first one, so
  the operator's second Ctrl-C would otherwise go nowhere — and merely
  abandoning the wait would not end it either, because dropping the runtime
  waits for the very blocking write being interrupted. SQLite's WAL recovers an
  interrupted writer on the next open, exactly as after the SIGKILL this
  replaces. *(#10, reported by Stefano Straus (@sstraus))*

### Removed

- **21 configuration keys nothing read.** They parsed, some were validated,
  four were round-trip-tested, and no code path looked at the value:
  `[indexing]` `default_pattern`, `debounce_ms`, `parse_frontmatter`,
  `parse_wikilinks`, `index_headings`; `[search]` `default_limit`, `min_score`,
  `rrf_k`, `bm25_weight`, `vector_weight`; `[memory]` `enabled`, `directory`,
  `title_max_chars`, `order_by`, `track_access`; the whole `[models]` table;
  `[mcp] include_token_count`; `[code] index_path`; `[code.indexing]
  parallelism`; `[code.semantic_search] model`; `[hooks]
  recall_half_life_secs`. The worst was `[code] index_path`: the index has
  always lived at `.mdkb/code.sqlite`, a path resolved in over a hundred
  places, so a user who set the key believed the index had moved when nothing
  had. The `MDKB_SEARCH_DEFAULT_LIMIT`, `MDKB_INDEXING_DEBOUNCE_MS` and
  `MDKB_MEMORY_WARMUP_LIMIT` environment overrides go with them: the function
  that read them had no caller. In their place, `mdkb update` warns once per
  key it does not know, naming the key by its dotted path — which also covers
  the two `[models]` embedding keys that had a warning of their own before.


## 3.8.0 (2026-08-29)

Seventy-two commits, most of them in the code index. 3.7.18 was prepared but
never tagged, so its entry below ships here too.

Two things change behaviour on upgrade, both described under *Changed*: the
schema migrates 21→22, and `mdkb update` now archives entries whose TTL has
lapsed.

### Changed

- **`mdkb update` reclaims entries past their `expires_at`.** Expiry had always
  filtered reads — an expired entry was never served to warmup, handoff, search
  or list — but nothing reclaimed the row, so it stayed `active` and kept its
  projected file for as long as the store lived. The only thing that archived
  was `mdkb memory prune`, a command a human types. The sweep's scope is exactly
  the scope of the filter that was already hiding them: `expires_at IS NOT NULL
  AND expires_at < now`. NULL means permanent, so no `decision`, `problem` or
  `topic` can be reached by it. Archived, not deleted — the row keeps its
  content and the file is renamed into `memory/archive/`. The newest handoff is
  spared whatever its age, because the session it was written for can start
  after the TTL.
- **A mined prior now ages out like a written one.** Written through the MCP
  tool a prior got 30 days; mined from a session it got none, and was re-read by
  every warmup for as long as the database lived. Both writers read one
  constant now. Schema 21→22 dates the priors already written undated, from
  `created_at` rather than from now, so one mined two months ago reads as
  expired immediately. Priors a human stated are left alone.
- **Macro invocations are `Expands` edges, not calls.** Counted as calls,
  `assert!` and `println!` were 4 921 edges of this repository's own index
  pointing at functions that do not exist.
- **An unresolved call says what it is.** `CallTarget` distinguishes a call
  placed in the index, one naming a module the index does not contain
  (`std::fs::write`), and a bare name with no candidate. 31 503 of this
  repository's 44 202 `Calls` edges used to answer "no callers", which reads as
  "nothing calls this" and was wrong for nearly all of them.

### Added

- **Every symbol has an address, and calls resolve by scope.** Call sites keep
  their qualifier, and `code_graph` reports how many callers arrived on a bare
  name rather than folding them into the resolved count.
- **Imports collected by the parsers are stored.**
- **Construction is a call edge** in Java, C#, C++ and PHP.
- **Inheritance and type usage** are recorded in GDScript, PHP and Lua.
- **Wider symbol coverage across the parsers**: unions, macros, enum members,
  namespaces and aliases in C and C++; unions, trait associated items and extern
  declarations in Rust; records, annotation types and enum bodies in Java;
  events, delegates, indexers, operators and local functions in C#; protocol
  requirements, enum cases and unnamed members in Swift.
- **`code_graph` answers the hook socket with resolved symbols**, not only prose.
  `result.symbols` carries the same row shape as `symbols_in_file` for the
  callers/calls/impact set, alongside the unchanged `result.text`. "No callers"
  is `symbols: []`, never an absent field, so a client can tell an empty result
  from a daemon too old to carry it. *(prepared as 3.7.18)*

### Fixed

- **An unreadable vector store is no longer read as an empty one.** The
  incremental embedder adds what it just embedded to what it read back and
  writes the sum as the whole store, so one unreadable store turned a one-file
  update into a delete of every other symbol's vector.
- **Visibility is read as each language declares it**: Rust and C as written, Go
  unexported names at package level, Java package-private and C# file scope on
  their own levels, Swift `package` and C# composite levels distinct, and a C#
  top-level type defaulting to its assembly rather than to private.
- **Doc comments are recovered** where they were being dropped: above a wrapped
  C or C++ declaration, on a decorated TypeScript method, on a TypeScript
  namespace, on every GDScript declaration that has one, and the way Go writes
  one.
- **Members are reached through their declarators** in C and C++ rather than
  through fields the grammar does not always provide, and types declared inside
  a C++ class body are walked.
- **Names no longer recurse without bound.** A qualified name or receiver chain
  deeper than the AST limit aborted the process with a stack overflow; both
  walks are iterative now, as is the PHP type walk.
- **Language-specific corrections**: Swift extensions no longer emit a phantom
  type symbol and actors are not reported as classes; GDScript signals are not
  reported as variables and dotted calls are recorded; Kotlin companion objects
  get a symbol and extensions their receiver; PHP enum cases, promoted
  properties, `readonly` and namespaces are recorded; Python's three underscore
  conventions read as three, and class members are named through their class;
  Go embedded fields are indexed under the name they are reached by, and types
  come from the grammar rather than a hand-written list; Lua assignment targets
  each get their own value and `local` reads as visibility; a C# record reports
  whether it is a struct or a class, an enum member has the reach of its enum,
  and a qualified call stores its bare member name; Java records and enums
  delegate to their own constructors; TypeScript typed declarations get their
  symbols and a literal stays unnamed.
- **Stored paths are keyed from the project root**, not from the argument given
  to the indexer.
- **A qualifier's suffix is matched without `LIKE`'s wildcards**, so a name
  containing `%` or `_` no longer matches more than itself.
- **An index run reports every number it collected**, and a migration says how
  many files it marked rather than only how many changed.
- **The daemon publishes its IPC sockets already at 0600** and never hangs on a
  bind failure.

### Performance

- **One impact hop is one query** instead of one per candidate.
- **Embeddings are carried across a reparse** rather than regenerated, and old
  indexes migrate to the form that allows it.
- **The vector store is swept without materialising it.** Deciding which entries
  to keep no longer turns every one of them into its own `Vec<f32>` first. The
  saving is proportional to the fraction dropped; there is no wall-clock
  difference on a 2.3 GB store, where the run is bound by reading the file.
- **Orphaned vectors are swept** when the symbols behind them go.

### Removed

- Three parser capabilities nothing ever called, and `CallTarget::resolved`.


## 3.7.18 (2026-08-26)

### Added

- **`code_graph` now answers the hook socket with resolved symbols, not only
  prose.** `result.symbols` carries the same row shape as `symbols_in_file`
  (`name`, `kind`, `file_path`, `line_start`, …) for the callers/calls/impact set,
  alongside the unchanged `result.text`. The prose is written for agents to read
  and has never been JSON, so a programmatic client — an editor's "find
  references" — had no way to get locations except to scrape it. Both halves come
  out of one traversal; the MCP tool still returns `text` alone, so nothing an
  agent sees changes. "No callers" is `symbols: []`, never an absent field, so a
  client can tell an empty result from a daemon too old to carry it.

### Testing

- The hook socket's code-intelligence methods now have their **response shapes**
  pinned end to end, against a real daemon and a real code index — not just
  "the call succeeded". The three shapes differ on purpose (`symbols_in_file` a
  bare array, `code_find` a `{total, showing, symbols}` envelope, `code_graph`
  prose plus `symbols`) and a client that assumes one shape for all of them
  deserializes another into an empty list without erroring, on both ends. The
  0-based range convention — the opposite of `symbol_at_position`'s 1-based
  `line` *input* — is pinned in the same place.

## 3.7.17 (2026-08-19)

### Fixed

- **Outside a git repo, a store is no longer CREATED on a directory whose store
  would be refused.** The 3.7.16 guard rejected *adopting* a container's
  `.mdkb/`, but the fallback that picks the anchor when there is nothing to adopt
  was never checked. The two disagree exactly when it matters: a session started
  with `cwd = ~/Gits`, which holds every repo and is not one. No store existed
  yet, so there was nothing to refuse; the walk returned nothing, no
  `CLAUDE_PROJECT_DIR` was set, and `cwd` was handed back verbatim — anchoring a
  brand-new store on the very directory adoption rejects. `code.sqlite` reached
  2.9 GB in nine minutes and the daemon held ten of fourteen cores at 100% for
  24 hours, silent (no log line after the first minutes), with the watcher
  looping on `File watcher channel full — scheduling a full rescan to recover`.
  The over-anchoring test now gates every anchor outside a repo — discovered,
  hinted, or `cwd` — and `resolve_project_root` returns `Option`, so a refusal is
  a refusal rather than a fallback: the CLI errors and names the directory, hooks
  and MCP roots are skipped. `mdkb init` still bypasses resolution entirely, so a
  store on a container remains possible when it is what you actually want.

  The guard is deliberately absent from the git branch: inside a repo the anchor
  is already bounded by the repo root, and `holds_git_repos` cannot distinguish a
  container of projects from one repo that vendors submodules.

## 3.7.16 (2026-08-18)

### Fixed

- **On Windows, `mdkb mcp` now serves MCP in-process instead of exiting.** The
  daemon is a unix-socket singleton, so `mdkb mcp` — the entry `mdkb setup mcp`
  writes into the MCP client config — exited with `Daemon proxy requires Unix`.
  MCP clients surface that as an opaque `CONNECTION_CLOSED` at session start,
  with no cause, which made mdkb unusable on Windows out of the box. Every other
  Windows path already runs in-process, so the default now falls back to the same
  in-process global stdio server `MDKB_NO_DAEMON=1` selects. An explicit
  `--socket` on a platform without the daemon still refuses and names the flag:
  ignoring a typed flag would hide a misconfiguration. Unix behavior is
  unchanged. Reported and fixed by Steve Muchow (@smuchow1962).

- **Outside a git repo, project root resolution no longer adopts a container
  directory's store.** `resolve_project_root` bounded its upward search by the
  git root, but only on the branch that found one. A cwd that is not inside a
  repo — a directory that merely holds repos, such as `~/Gits`, `~/Gits/LS`, or a
  worktree container like `~/Gits/LS/agent2__wt` — still walked up unbounded and
  adopted the nearest stray `.mdkb/`. The daemon then anchored the whole
  container tree and indexed every sibling repo, `target/` and `node_modules/`:
  3.99 GB of `code.sqlite` in 15 minutes, followed by an embedding run that held
  every core at 100% for 20 minutes and did not answer SIGTERM. The upward search
  is kept — a non-git project must still find its own store from a sub-path — but
  it now refuses a store that would anchor far more than a project: a directory
  holding git repositories among its children, or `$HOME` and above. This
  completes the fix shipped earlier for the same failure inside a git repo, whose
  acceptance criterion covered only that branch.

- **Embedding no longer nests two per-core thread pools.** fastembed parallelises
  batches with `par_chunks` on rayon's global pool, while every ONNX session it
  builds sets `with_intra_threads(available_parallelism())` — a knob `InitOptions`
  does not expose. On an N-core host that is N rayon workers issuing concurrent
  `Session::run()` into a single N-thread ORT pool; ORT's pool spin-waits, so the
  contention burned every core instead of blocking. The rayon global pool is now
  capped to one worker before the model is created, leaving parallelism to ORT,
  which parallelises a single inference. This does not cause runaway indexing on
  its own — it decides whether an accidental one costs a slow minute or an
  unusable machine.

### Added

- **A unit test now pins that `--socket` overrides the default daemon socket
  path.** The behavior already worked: when the daemon proxy runs, a typed
  `--socket` path wins over `socket_path` in `~/.mdkb/daemon.toml` and the
  `~/.mdkb/daemon.sock` fallback. But the mode resolver reduced the flag to a
  boolean, so no test could see whether the path survived resolution. The
  resolver now carries the path in `McpRunMode::DaemonProxy`, and a test
  asserts the typed path comes back intact. Explicit testing of
  already-working behavior, added to prevent future drift.

## 3.7.12 (2026-08-09)

### Fixed

- **On Unix, every CLI store mutation now executes in the daemon.** A single internal
  typed `cli.mutate` protocol covers the complete mutating command surface and
  returns structured results for CLI-side formatting. `init` remains the local
  bootstrap operation; `MDKB_NO_DAEMON=1` remains the explicit direct-write
  escape hatch. The old partial `routing_gap()` and its misleading proof were
  removed. Windows, where the Unix-socket daemon is unavailable, keeps the
  direct path; the same project writer-admission lock serializes it with MCP,
  watcher, telemetry, and schema writers.

- **Corruption detection now releases the daemon context and actually triggers
  recovery.** Memory/document reads, hook telemetry, persistent call telemetry,
  watcher mutations, and daemon mutations close their long-lived `Context` as
  soon as SQLite reports corruption, allowing the next open to quarantine,
  salvage, and rebuild. Successful markers are no longer trusted when the DB or
  WAL is newer, and post-write checks use a fresh connection rather than the
  daemon pager cache. Hook and MCP telemetry use the same universal writer lock
  as direct CLI commands instead of remaining an uncoordinated hot writer.

- **The `memory_write` tool schema now advertises the valid relation values.**
  `relates[].relation` and `relates[].target_kind` were plain strings in the
  JSON Schema, with the accepted values mentioned only in prose, so MCP clients
  guessed relations outside the closed set and had the whole write rejected at
  runtime. Both fields now emit a JSON Schema `enum` generated from the domain
  enums themselves, so the advertised vocabulary cannot drift from the one the
  server enforces. Server-side validation and its error message are unchanged.

- **Commands classified as reads are now actually read-only.** Search, stats,
  collection and memory reads, metrics, experiment inspection, and code-index
  queries no longer initialize schemas, update access telemetry, run repairs,
  create a missing index, or open SQLite read-write. Regression coverage checks
  that neither `index.sqlite` nor `code.sqlite` gains WAL/SHM sidecars. Direct
  CLI reads therefore no longer increment memory `access_count` or
  `last_accessed`; those per-clone signals now move only on daemon-owned paths.

- **The repository's own memory projection is no longer shadowed by its root
  `.gitignore`.** `.mdkb/memory/entries/*.md` can now be committed as designed,
  while databases, locks, WAL files, caches, and archives remain ignored. The
  README now documents the bidirectional `memory sync` workflow introduced by
  schema v19 instead of the superseded external export directory.

- **A routed mutation no longer becomes the second writer it was meant to
  remove.** The routing gave the daemon 30 seconds and then ran the mutation
  in-process regardless — so a `mdkb update` the daemon was still working on had
  the CLI open its own write connection alongside it, on the longest write in the
  program. The client now classifies by *execution evidence*, not by symptom: the
  only question is whether the daemon can have started writing. A request that
  never arrived, one cut short mid-frame, or one the daemon refused before
  dispatch (unknown method, missing `root`, a repo outside its whitelist) is
  proof that nothing ran, and the CLI finishes the job itself. Anything after the
  last request byte — silence, a dropped connection, a failure from inside a
  dispatched method — leaves the outcome unknown, and the CLI fails loudly
  naming the daemon rather than guessing (invariant I3). The boundary is a
  contract, not an inference: `daemon::ipc_server::DISPATCHED_ERROR_CODE` is the
  single code emitted post-dispatch, and a daemon-side test fails if any
  admission refusal starts wearing it. Mutations also stopped borrowing the hook
  deadline, which is sized so an editor keystroke never stalls; a write gets an
  hour, because a full `update` walks the tree, embeds and reindexes the code
  graph.

- **Routed `update` kept its arguments.** Over the daemon, `--force` was dropped
  and `--files` reindexed the whole tree: the RPC carried neither, so a targeted
  update silently became a full one and a forced update silently became a no-op.
  Both now travel with the request, and the daemon returns counts rather than
  printed text, so `--format` is honoured on the routed path the same way it is
  in-process. A targeted in-process update whose code phase fails now says so on
  stderr instead of only tracing it.

### Added

- **Store mutations route through one typed daemon protocol on Unix.** `mdkb mcp` and `mdkb hook`
  already did; the plain CLI never adopted the pattern, so every `mdkb memory
  add` was an independent writer process — its own connection, its own migration
  run, its own virtual-table init — racing the long-lived daemon on one file.
  Commands are now classified as mutation, read or local, with no wildcard: a new
  command that nobody classified fails to *compile* rather than defaulting to a
  direct write. Every mutation is represented by the exhaustive `cli.mutate`
  request and result enums and goes over the hook socket;
  an unreachable daemon falls back to writing in-process, because a routing layer
  that turns a daemon outage into a broken CLI is worse than no routing.
  `MDKB_NO_DAEMON=1` remains the explicit Unix escape hatch. Windows continues
  to use the direct path because the daemon transport is Unix-only, protected
  by the same cross-surface writer-admission lock as MCP and watcher activity.

- **A read-only store path, so a read stops being a write.** Opening the store
  ran migrations, created the FTS and vector virtual tables and initialized the
  stats schema — on *every* open, including the ones that only wanted to answer a
  query. Every one-shot CLI read was therefore another writer process against the
  file the long-lived daemon is also writing. `mdkb get`, `mget`, `graph`,
  `history`, `current` and `superseded-by` now open with `SQLITE_OPEN_READ_ONLY`
  and skip initialization entirely: they cannot even create a `-wal`/`-shm` pair
  on a store that had none, because creating those files is itself a write. A
  schema mismatch in either direction is an error naming both versions and the
  remedy, rather than a migration — migrating on a read would put the writer
  straight back. `mdkb stats` and `mdkb metrics` deliberately keep a write
  connection: they record telemetry, so they are writers by design until that
  telemetry routes through the daemon.
- **`mdkb surface` maps each MCP tool to its CLI equivalent.** The two surfaces
  expose overlapping capability under different names — the MCP tool is
  `memory_write`, the command is `mdkb memory add`, and `mdkb memory-write` does
  not exist at all — and nothing said so. The inventory is checked rather than
  trusted: the tool names come from the MCP server's own generated router and the
  command paths from clap's own parser, so a tool added on one side and forgotten
  on the other fails the test suite, and a tool with no CLI equivalent must carry
  a reason. The map also ships in the MCP server instructions, so an agent
  holding a tool name can find the command without leaving MCP.

### Changed

- **The shared application layer moved out of `cli::handlers` into `core`.** The
  MCP layer and the daemon reached into the command-line adapter for the work
  they do, which made the CLI the de-facto core of the program and inverted the
  dependency direction of every layer above it. `cli::handlers` is now 57 lines
  of re-exports; the logic lives in `core::indexing`, `core::memory`,
  `core::memory_sync`, `core::search`, `core::sessions`, `core::graph`,
  `core::code` and `core::ops`, each with a header stating why it cannot live
  behind a command-line entry point. A test fails if anything under `src/mcp` or
  `src/daemon` names `cli::handlers` again. No behaviour changed.


### Added

- **`mdkb memory import <file>.md` restores a single entry, timeline intact.**
  `mdkb memory add` stamps `created_at`/`updated_at` with now() and has no flag
  to preserve them, so restoring a corpus of entry files flattened months of
  history into one day and destroyed recency ranking. The only alternative was a
  raw `sqlite3 INSERT` against `index.sqlite` — which skips the connection
  pragmas the store depends on (`busy_timeout`, WAL, `synchronous = NORMAL`) and
  the `.mutation.lock` protocol. Doing exactly that against a live store
  corrupted `memory_fts_data` (`Rowid out of order`, `2nd reference to page
  12862`). The restore runs on the ordinary `Context` connection, so the
  pragmas, the lock and the FTS/embedding triggers all apply. A directory or a
  `.json` file keeps the existing bulk semantics. An existing id is an explicit
  conflict, never a silent overwrite; a frontmatter id disagreeing with the
  filename is refused with both spellings named. Restore preserves the file's
  counters, where a git sync deliberately resets them — the same file means
  different things depending on whose history it records.

### Fixed

- **The daemon hook fallback was decorative and is now real.** The generated
  wiring was `if ! mdkb hook <event>; then MDKB_NO_DAEMON=1 mdkb hook <event>;
  fi`, live in both global settings files. It could never fire: the hook client
  returns success on every failure by contract, because the host hook must exit
  0, so the `if !` branch was unreachable and a dead daemon meant hooks silently
  did nothing while the settings file advertised a rail that did not exist. The
  fallback now runs **in-process** when the daemon cannot answer, and the shell
  conditional is gone from the generated wiring, so the settings file describes
  what actually happens. The exit-0 contract is unchanged. New `MDKB_NO_SPAWN=1`
  reports the daemon unreachable immediately instead of waiting out the spawn
  backoff — for sandboxes and CI runners that must not leave a background
  process behind. Distinct from `MDKB_NO_DAEMON`, which bypasses the daemon
  entirely.
- **A binary refuses to open a store newer than it understands, and a daemon
  retires when its executable is replaced.** Measured on one machine: a daemon up
  for two days while `target/release/mdkb` was rebuilt underneath it, with two
  schema versions landing in between — so one-shot CLI writers and the daemon
  were different builds writing one file. Opening a store recorded newer than the
  running binary used to fall through and carry on: no migration runs, but the
  binary then reads and writes tables whose shape it does not know, and
  `SCHEMA_SQL` has already re-run by that point, leaving anything the newer
  version redefined as whichever definition the older binary carries. Both
  versions are now named in the refusal. Separately, the daemon polls the
  executable it was launched from and stands down gracefully when it changes, so
  the next call spawns a matching build.
- **The v11 → v12 prior purge no longer leaves its markdown behind (schema
  v20).** The migration deletes legacy behavioural priors and the delete cascades
  through triggers, but nothing touched `.mdkb/memory/entries/<id>.md` — 113
  files on one store, all with `status: active` frontmatter and no row. Since
  bidirectional sync that is not litter but a correctness bug: a file with no row
  is imported, so the purge would undo itself on the next `mdkb update`. Disposal
  is now one shared rule (`mdkb memory rm` already had it; the migration did not,
  and that duplication *was* the bug). Two halves, because they reach different
  stores: the v12 purge disposes at source, and a new v20 sweep archives every
  orphaned legacy prior projection — the heal for files already on disk. Files
  are archived, never deleted.
- **A quarantine no longer wipes collection registrations — this was the cause
  of the "collection vanished" reports.** Autoheal rebuilds a corrupt index empty
  and salvaged `memory_entries` and `memory_edges` out of the old file, and
  nothing else. `collections` went with it, so the next `mdkb update` found no
  collection registered, indexed only the repo root, printed a success line and
  exited 0. On one store that turned 2046 indexed documents into 3; it was blamed
  on an unrelated `.mdkb/config.toml` edit and found by accident several runs
  later, when a spot-check query failed. The rule now applied is whether a table
  can be re-derived from files still on disk: `documents`, `content` and `edges`
  can, so a reindex rebuilds them; `collections` records the *decision* that a
  directory is a collection and exists nowhere else. Also salvaged:
  `memory_revisions` (edit history, and since v19 the losing side of every
  file/DB conflict) and the mined behavioural priors. `evolution` is deliberately
  excluded — its foreign keys point at `documents`, which the rebuild wipes.
- **`mdkb update` reports per-collection counts and names a collection that
  disappeared.** The old single total could not distinguish a healthy re-index
  from one collection dropping to zero while another grew. A collection that held
  documents on a previous run and is no longer registered is now named in the
  output *and* pushed into `errors`, so a caller that only checks `errors` — every
  hook, and the MCP layer — stops treating the run as clean. A store with no
  collection registered at all says so instead of printing "Docs: 0 indexed".
  Detection uses a `.mdkb/collections.snapshot.json` sidecar, because neither
  in-database trace works: `documents.collection` cascades on delete, so
  unregistering erases the evidence in the same statement, and a quarantine wipes
  both tables together.

### Added

- **Projection drift is reported by the standing health check, not only by the
  run that caused it.** On one store, 387 entry files drifted away from the
  database — 265 of them carrying unique decision/problem knowledge — and were
  found by accident months later, because the only place the number ever
  appeared was the output of an `mdkb update` nobody re-read. `mdkb stats` now
  reports two counts, each shown only when non-zero so the line is never
  wallpaper: entry files reconciliation refuses to absorb (merge markers, bad
  frontmatter, id/filename mismatch, failed validation — these are inert and do
  not self-heal), and non-archived entries with no file on disk. Session start
  carries a cheaper version: one `read_dir` and one `COUNT(*)`, no file
  contents read, because that is a hook path against a corpus of thousands. It
  is a smoke signal by design and points at `mdkb stats` for the breakdown.
  A bulk import — more than ten files with no database row — announces itself
  but is **not** capped: the largest import there is, a fresh clone of the whole
  corpus, is the reason the projection is tracked at all, and blocking it would
  put a flag on the one command a new checkout must run unattended. Archiving
  keeps its cap, because archiving is destructive and importing is additive.

### Fixed

- **Enum-valued CLI flags now publish their accepted values.** `--entry-type`,
  `--source-type` and `mdkb memory link`'s `<RELATION>` named a closed set
  without listing it, so the only way to learn the values was to read the source
  — and a wrong guess failed at runtime with a Rust debug payload
  (`Error { kind: InvalidQuery("Invalid entry type: pattern"), .. }`) that named
  neither the flag nor the alternatives. They are now derived from `EntryType`,
  `SourceType` and `MemoryRelation`, so `--help` prints
  `[possible values: ...]` and a bad value fails as a clap usage error listing
  the set. Two drifted help strings went with it: `mdkb hook memory-write`
  advertised `pattern`, which has never been a variant, and `mdkb search
  --entry-type` omitted `handoff`. A test asserts no help text hand-lists a
  closed set, so the copy cannot drift from the enum again.

### Changed

- **Reading a memory entry no longer rewrites the full-text index (schema v18).**
  `get_entry` bumps `access_count` and `last_accessed` on every read, and the
  `memory_au` trigger was an unscoped `AFTER UPDATE` — so each read deleted and
  reinserted the entry's FTS5 segments, making *reads* the store's single
  heaviest writer against the blob-heavy `memory_fts_data` shadow table, one of
  the three tables recurring field corruption keeps damaging. The trigger is now
  scoped to the columns the index actually stores (`id`, `title`, `content`,
  `tags`). **This changes behaviour on every existing store**: the v17 → v18
  migration drops and recreates `memory_au` in place. No reindex is needed and
  no index content changes — only the write amplification disappears.
- **Quarantine reports now record the damage, not just the loss.** Every previous
  post-mortem stalled at "the index is malformed" with no record of *how*. A
  `.report.json` sidecar now also carries the `PRAGMA quick_check` rows, the
  tables owning the damaged b-trees (resolved through `sqlite_master.rootpage`),
  the database and WAL sizes at quarantine time, and the pid and version of the
  process that *detected* the corruption — which is explicitly not a claim about
  what caused it. All of it is read through `immutable=1`, best-effort: a file
  too damaged to answer a question contributes nothing rather than failing the
  quarantine. Nothing is collected on a healthy store.
- **A store is refused under a second spelling of its own path.** Every
  cross-process guarantee is keyed on the database path as a *string* — the
  `.mutation.lock` and `.live.lock` sidecars, and the `-wal`/`-shm` files SQLite
  derives itself — so two spellings that reach one inode give two lock domains
  and two WAL indexes over a single database: writers that cannot see each other,
  allocating the same pages twice, which is the `2nd reference to page N` damage
  seen in the field. `Context::open` already canonicalized, ruling out case
  folding on APFS, symlinks and `..`; it cannot rule out aliases canonicalization
  does not resolve, such as macOS firmlinks. The first process to open a store now
  records the spelling it used, and a later process arriving with a different
  spelling for the same inode is refused with both paths named. A store that was
  moved or copied is adopted, not refused.

### Added

- **Memory entries are git-tracked markdown, reconciled in both directions
  (schema v19 `projected_hash`).** `.mdkb/` was excluded from git wholesale, so a
  project's memory died with the machine: it could not be shared, reviewed, or
  restored. The markdown projection existed but ran one way — the sync loop
  iterated DB rows, so a file arriving from `git pull` was structurally invisible
  and an edited file was ignored outright.
  - **`mdkb init` writes `.mdkb/.gitignore`**, an allow-list (`*` then
    re-includes) rather than an enumeration, so a sidecar added later cannot leak
    into git. Only `.gitignore` and `memory/entries/*.md` are tracked; the sqlite
    indexes and their `-wal`/`-shm`/lock/integrity sidecars, `vectors.bin`, hook
    telemetry, backups, quarantined corrupt databases, the regenerated warm-up
    index and the per-machine archive stay out.
  - **Frontmatter is split into durable and local.** The file carries `id`,
    `title`, `entry_type`, `source_type`, `status`, `tags`, `created_at`,
    `updated_at`, `source_path`, `superseded_by`, `expires_at`, `due_at`.
    `access_count`, `last_accessed`, `confirmations` and `last_confirmed_at` stay
    in the DB: they move on every read, so projecting them meant a diff per
    lookup and a merge conflict per pull. Consequence worth knowing —
    **confidence is now per-clone**, since all of its inputs are local.
  - **File → DB reconciliation.** A file with no DB row is imported; a file whose
    bytes changed updates its entry. Change detection compares content hashes on
    both sides, never mtime: git stamps every file it writes during a checkout
    with the checkout time, so mtime would report the whole directory as
    hand-edited after any pull.
  - **Conflict rule.** When both sides moved, the newer `updated_at` wins (ties to
    the file, which just arrived from a merge) and the loser is preserved as a
    full markdown snapshot in `memory_revisions` — deliberately not through
    `save_revision`, which stores nothing at all for `auto_extracted` entries and
    records only a content diff, losing a title or tag change entirely.
  - **The bulk-loss circuit breaker now asks git.** A colleague's committed
    deletion of twenty entries and a broken checkout are identical on the
    filesystem. A deletion recorded in reachable history is intent and archives
    however large; a file HEAD still lists, or one history never saw deleted,
    keeps the cap of 10. Outside a git repo the behaviour is unchanged. A file
    that reappears revives its archived entry.
  - **Unsafe files are never absorbed.** Unresolved merge markers, unparseable
    frontmatter, or an `id` disagreeing with the filename leave the entry
    untouched and are reported, not guessed at.
  - **`mdkb memory sync`** runs the reconciliation without reindexing documents;
    `mdkb update` still runs it and now reports imports, adoptions, conflicts,
    revivals and quarantines.
  - **The daemon watcher reconciles automatically.** A change under
    `.mdkb/memory/entries/` is a third watcher route, so a `git pull` is picked up
    without anyone remembering to run `mdkb update`. The watcher event is only a
    *trigger*: the debounced flush re-reads the whole directory, because the
    bulk-loss breaker and the git deletion discriminator are set-level decisions
    that twelve per-file events would defeat. Reconciliation writing into the
    directory it watches costs exactly one extra no-op pass, since the recorded
    hashes then already match.

### Fixed

- **The daemon watched nothing when code indexing was disabled.**
  `watcher.watch(&root)` is the only call that registers the repo root and it sat
  behind `if code_enabled`, so with `[code] enabled = false` no code, no
  documents — and none of the new memory routing — were ever seen, while every
  log line still reported a running watcher. Registering the root is what makes
  routing possible and no longer depends on any single sink; whether a change is
  acted on remains a per-sink decision.
  - **A parent `.gitignore` excluding `.mdkb/` is detected and reported.** Git
    never descends into an excluded directory, so such a rule makes
    `.mdkb/.gitignore` inert silently. mdkb names the offending rule and the fix;
    it never rewrites a `.gitignore` it does not own.
  - **Migration.** Existing projections have telemetry frontmatter and no recorded
    hash. The first run re-projects them once — a single mechanical commit
    stripping the local fields — and explicitly does not read the unknown bytes as
    a conflict. Nothing is lost: those values live in `memory_entries`.

## 3.7.11 (2026-08-03)

### Fixed

- **Daemon-backed memory mutations now participate in index recovery.** MCP
  memory write, batch, delete, and confirm operations previously wrote directly
  through the long-lived repository context. They neither held the
  cross-process mutation lock nor invalidated and rechecked the integrity
  marker, so a corrupt connection could retain its live lock and block the
  quarantine intended to repair it. These operations are now serialized,
  verified through a fresh SQLite connection, and release the repository
  context immediately on corruption so the next call can quarantine, salvage,
  and rebuild. Salvage also reports rows skipped by `INSERT OR IGNORE` instead
  of presenting its inserted-row count as complete recovery.

- **The daemon ping identifies the running mdkb version.** Integrators can now
  detect a detached daemon left behind by a binary upgrade instead of silently
  sending work to an older process. The local-release script terminates every
  matching MCP proxy and detached daemon before starting the rebuilt daemon,
  rather than relying on one PID-file owner to represent all stale runtimes.

## 3.7.10 (2026-08-02)

### Changed

- **Session-start warmup is scoped to the project the session works in.** One
  `.mdkb` store routinely anchors a family of sibling projects, and warmup was
  project-blind: `get_warmup_entries` ranked purely by access count, and
  `take_newest_handoff_body` picked the newest handoff in the whole store —
  whose full body is injected verbatim and exempt from the token budget. A
  session was warmed with unrelated projects' entries and handed another
  project's session state as its anchor. The missing signal was the session
  cwd, which already rides the hook wire and was simply never consumed:
  `hook_session_cwd` accepts `params.cwd` only when absolute and, canonicalized,
  under the store root (it is client-supplied, so it is validated rather than
  trusted), and `project_scope_token` takes the first path segment below the
  root only when a collection of that name is registered — collections are
  created one per subproject, so they are the store's own statement of what a
  project is. The handoff selector now takes the newest handoff *in scope* and
  injects nothing when there is none, because another project's session state is
  worse than no anchor. Scope affinity is a leading term in the existing ranking
  comparator, constant 0 when unscoped, so it is a bias and not a filter:
  out-of-scope entries still reach every project while budget remains, and there
  is no second code path to drift.

### Fixed

- **Index recovery is serialized across processes, and a corrupt in-use index no
  longer hands back a usable connection.** `Context::open` treated
  `Heal::CorruptInUse` as a warning and continued, so a read command became
  another holder of a database already known to be corrupt — `open` initializes
  schemas and ordinary reads update access statistics, so it both wrote into the
  malformed generation and extended the live-lock veto that blocks recovery. It
  now returns the typed `ErrorKind::IndexCorruptInUse`, which
  `is_index_corrupt` recognises alongside `IndexCorrupt`, so the daemon's
  close-on-corruption path catches it too. Two adjacent holes are closed with
  it: `Context::init` canonicalizes the store directory and takes the mutation
  lock before creating config and virtual tables, so the several hook/MCP
  processes that can enter auto-init at once no longer race; and `Store::open`
  — public, and used as a low-level disk-backed opener — takes the same shared
  live lock as `Context`, so it can no longer keep an invisible connection alive
  while autoheal renames and recreates the database underneath it.

- **`mdkb update` drops files deleted from disk.** The code index kept the
  symbols and relationships of deleted files forever: `update` walks the tree
  and hands the result to `reindex_files`, which computes deletions by testing
  the paths it was given for existence — and a file removed from disk never
  appears in a walk, so the deleted branch was unreachable on that path. Stale
  symbols kept answering `search`, `callers` and `calls` until someone ran a
  full `--force` reindex (agent2 was carrying four such files). `update` now
  prunes every indexed path absent from its walk before diffing, and reports the
  count as `Files removed`. The prune deliberately does NOT live in
  `reindex_files` or `index_directory`: both are also called with a subset of
  the tree (the watcher's changed paths, `mdkb code index <subdir>`), where
  "indexed but not in this batch" is the normal case, not a deletion.

- **A corrupt index is now released by the process that detects it, instead of
  being retried forever.** `verify_and_mark` runs after every index-wide
  mutation, but its failure was only logged. A one-shot CLI recovers anyway (it
  reopens, and the open path quarantines), while the daemon does not: it holds
  the `Context` — and with it the `.live.lock` that stops autoheal renaming the
  file — for the life of the repo handle, so every reopen found the file *in
  use* and declined to quarantine. The daemon was the holder blocking its own
  heal. `~/.mdkb/logs/daemon.log` records the result: `failed PRAGMA quick_check
  after mutation` 17153 times across four stores over 13 days (tuicommander from
  07-11, itview from 07-17), each retry writing into a malformed database. That
  is where tuicommander's 673 lost memory entries went — memory lives only in
  this database, and by the time a daemon restart finally allowed the
  quarantine, only what survived in the torn file could be salvaged.
  `verify_and_mark` now returns a typed `ErrorKind::IndexCorrupt` (and
  `Error::is_index_corrupt` also recognises SQLite's own `DatabaseCorrupt` /
  `NotADatabase`), and the daemon's four mutation sites run through
  `handlers::run_mutation`, which closes the context on that signal. The next
  open then quarantines, salvages memory, and schedules the rebuild — machinery
  that already existed and was simply unreachable while the handle stayed open.
  `tests/e2e_corrupt_recovery.rs` reproduces both halves against a real torn
  database: with the handle held nothing is ever quarantined, and with the
  release the reopen heals and the memory entry survives.

- **`code.sqlite` is probed after index-wide mutations too, on a throwaway
  connection.** It was checked only at open, so a daemon that opens once and
  runs for days could never notice damage — and the obvious fix, probing the
  caller's own connection, does not work: `quick_check` goes through the pager,
  so a long-lived connection answers out of its page cache and reports a file
  torn underneath it as sound. (The reproduction test caught exactly that: with
  the probe on the working connection the mutation reported success over a
  deliberately corrupted database.) `IndexFacade::{update, index_directory,
  reindex_files}` now call `heal::verify_and_mark_throttled`, which opens a fresh
  connection and is bounded to one scan per `CHECK_INTERVAL` (6h) by the same
  marker the open path uses — the watcher fires this constantly, and a code index
  can reach gigabytes. The daemon's three code-index mutation sites run through
  `indexing::run_code_mutation`, which closes the facade on corruption so the
  next open quarantines and rebuilds from source.

### Diagnosis notes

- **No store has gone corrupt since 2026-07-18, and the original cause remains
  unproven.** Onset dates from the daemon log are tuicommander 07-11, automa
  07-16, itview 07-17, agent2 07-18 — all before the 3.7.6/3.7.7/3.7.8 lock work,
  and agent2's four quarantines (07-22 → 07-28) are re-corruptions of a store
  already stuck in the loop. Everything logged after 3.7.9 shipped (2026-07-29
  07:43) is aftermath on already-corrupt stores, not a new onset: itview's
  07-30 23:40 write is a failed write into a file corrupt since 07-17, not the
  moment of damage. Post-mortem cannot go further — a quarantined file records
  no writer identity — but the two releases above change what a recurrence looks
  like: detection within one `CHECK_INTERVAL` instead of never, a quarantine
  timestamp that dates the damage rather than the discovery, and no window in
  which memory is written into a file that is already lost.

## 3.7.9 (2026-07-29)

### Fixed

- **A distiller that never reads its prompt is no longer an error.**
  `run_distiller_cli` propagated `EPIPE` from writing the prompt to the agent
  CLI's stdin, so a distiller that exited before reading it failed the call.
  Whether the write lands before the child exits is a scheduling race, which
  made the outcome platform-dependent — the same non-zero-exit stub returned
  `Ok` on macOS and `Err` on Linux, so 3.7.8's CI went red on a test that is
  green locally. A closed pipe means the child did not want the input; its
  stdout still decides the outcome, so `EPIPE` is swallowed while every other
  write error still propagates. The regression test writes 4 MiB to a child
  that never reads, making `EPIPE` a certainty rather than a coin flip.

## 3.7.8 (2026-07-28)

### Fixed

- **`mdkb stats` and `mdkb compact` no longer open `code.sqlite` without
  announcing themselves.** 3.7.6 closed the corruption loop by making every
  connection hold a shared `*.live.lock` so a quarantine can never rename the
  database out from under an open handle — but three `code.sqlite` opens
  bypassed it. Two of them write: `mdkb compact` runs `VACUUM`, and `mdkb
  stats` runs `run_repairs`, which issues `DELETE`s. A quarantine concurrent
  with either one recycled the path onto a fresh database, and SQLite derives
  `-wal`/`-shm` from the path, so those frames landed in the replacement's
  WAL — the same mechanism 3.7.6 set out to close. Both now take the live lock
  before opening. The third site (the hook staleness probe) is read-only and
  injects no frames, so it is left as is.

- **The quarantine banner no longer truncates its own remediation.** Every
  line of `⚠ INDEX QUARANTINED` exceeded the 72-column frame, so the only
  actionable part — how to clear the warning — was ellipsized away, leaving a
  healthy store nagging about a weeks-old file with no visible way out. The
  banner now prints one field per line and states the cleanup command
  (`rm .mdkb/*.corrupt-*`, matching the scan predicate, so it also clears a
  quarantined `code.sqlite`) once per store instead of once per file.

- **`Context::open` canonicalizes the store before deriving any lock.** Every
  cross-process identity was built from the caller's spelling of the path as a
  string: the `.mutation.lock` and `.live.lock` sidecars, and the `-wal`/`-shm`
  files SQLite names itself. Two spellings of one store therefore yielded two
  lock domains over a single inode — neither the open guard nor the live lock
  excluded the other writer, which produces exactly the doubly-referenced pages
  and freelist mismatch seen after each incident. On a case-insensitive volume
  (the APFS default) `Gits` and `GITS` are such a pair, resolving to the same
  file. Callers were expected to canonicalize and `main.rs` did, but with a
  silent `unwrap_or` fallback to the raw spelling; the invariant now lives
  where the locks are named, and a store whose path cannot be resolved is
  refused instead of opened.

### Known issues

- **One `index.sqlite` corruption remains unexplained.** A repo whose index
  passed `PRAGMA integrity_check` was found corrupt roughly an hour later, with
  the signature above. Three candidate mechanisms were ruled out by direct
  measurement: the live lock *was* held (probed with a non-blocking exclusive
  `flock` on the sidecar) and no rename had occurred; `auto_vacuum` reads
  `NONE`; no `mmap_size` is set anywhere and there is no `incremental_vacuum`
  caller. Path aliasing — closed above — was the fourth candidate and cannot be
  confirmed as the cause of *that* incident either, since `Path::canonicalize`
  does normalize case on APFS and the CLI already applied it. Distinguishing the
  remaining possibilities needs write-level tracing while corruption happens,
  which a post-mortem file cannot supply. Recovery, verified: memory is a 1:1
  markdown mirror in `.mdkb/memory/entries`, so stop the daemon in a poll loop
  until an exclusive `flock` on `index.sqlite.live.lock` succeeds, move the
  corrupt file aside, then `mdkb memory import .mdkb/memory/entries && mdkb
  update`.

## 3.7.7 (2026-07-28)

### Added

- **`*`-prefixed prompts now search documents, not just memory.** The
  UserPromptSubmit recall gained a documents leg backed by the same hybrid
  engine as `mdkb search --scope docs`, emitted as a `## mdkb: matching docs`
  block. It reuses the recall query and the embedding already computed for the
  memory leg, so the added cost is one BM25 pass plus one vector probe — no
  second inference, and no lock held across it. Tune with
  `[hooks] recall_docs_limit` (default `3`, `0` restores memory-only recall).
  A document reachable both by search and by the frontmatter graph is emitted
  once, under `## mdkb: related docs`, which carries the relation label.

### Fixed

- **A quarantine no longer seeds the next corruption.** Autoheal renamed
  `index.sqlite` (and `code.sqlite`) plus their `-wal`/`-shm` sidecars while
  other processes still had the database open — the daemon keeps per-repo
  handles alive for days. SQLite ties a connection to the inode but derives
  `-wal`/`-shm` from the *path*, so once the path was recycled onto a fresh
  database a surviving connection could land its frames in the replacement's
  WAL, which produces exactly the doubly-referenced pages seen after each
  heal. Every connection now holds a shared `*.live.lock` for its lifetime and
  quarantine only renames when it can take that lock exclusively; otherwise the
  corrupt file is left in place and reported (`Heal::CorruptInUse`,
  `Context::corrupt_in_use`) so the operator can close the daemon and let the
  next open rebuild it. The lock is a separate sidecar from the mutation lock,
  so a live connection never blocks an index-wide write.

## 3.7.6 (2026-07-22)

### Changed

- **Rust lint and API hardening.** Apply project-wide Clippy cleanups across
  parsers, storage, daemon, MCP, and tests, including explicit conversion,
  result-use, async-lock, and floating-point assertion handling. No runtime
  behavior changes are intended.

### Fixed

- **Quarantine artifacts are collision-safe and transactional.** Preserve every
  forensic copy when multiple recoveries share a timestamp, move WAL/SHM
  sidecars with the database, and roll back partial moves on filesystem errors.

## 3.7.5 (2026-07-22)

### Fixed

- **Lifecycle hooks no longer leak context across repositories.** Prefer the
  host-provided event working directory over the hook subprocess directory, so
  a SessionStart in one repository cannot surface another repository's warmup
  or quarantine banner.
- **Corrupt code indexes recover automatically.** Validate `code.sqlite` before
  opening it, retain malformed databases and WAL sidecars under
  `.mdkb/quarantine/`, and rebuild the reproducible code index from source.
- **MCP stdio survives daemon restarts.** Keep the client transport open after
  a daemon socket disconnect, fail only requests that were in flight, and
  reconnect by replaying the initialization handshake before the next request.
  The proxy no longer leaves detached stdin tasks and zombie processes behind.
- **Hook memory writes accept documented comma-separated tags.** Normalize the
  CLI string into the JSON array required by the daemon instead of returning an
  `invalid type: string, expected a sequence` protocol error.

## 3.7.4 (2026-07-21)

### Fixed

- **Recurring SQLite corruption under concurrent daemon/CLI writes.** Upgrade
  bundled SQLite from 3.46.0 to 3.51.3, which contains the upstream fix for the
  WAL-reset corruption race affecting concurrent writers and checkpointers.
- **Codex `PreToolUse` context injection no longer fails validation.** Context-only
  hook responses now omit `permissionDecision`; Codex reserves `"allow"` for
  responses that also rewrite the tool call through `updatedInput`.

## 3.7.3 (2026-07-11)

Graph navigation & DX (stories 075–082) plus a P1 autoheal data-safety fix (083).

### Fixed

- **Autoheal no longer silently loses memory.** `memory_entries`/`memory_edges`
  live only in `index.sqlite`; on quarantine they are now salvaged into the fresh
  database via `ATTACH ... immutable=1` (a table that cannot be read logs the row
  count lost). The event is surfaced loudly and never silently: an enriched stderr
  warning at heal time, a persistent banner in `mdkb stats` while a `*.corrupt-*`
  file remains, and a SessionStart warmup line (even when the rebuilt store is
  empty). Post-heal now triggers a full docs + sessions + code rebuild, not just
  code. `search`/`get` on an empty store append an actionable "run `mdkb update`"
  hint so a blank result no longer reads as "nothing matched".
- **Graph output no longer leaks numeric doc ids.** `links`/`backlinks` render the
  source document's path (`people/x --owner--> repos/mdkb`) across CLI
  (text/json/csv/markdown) and MCP, resolved in one batched query.
- **`mdkb update` reports honest doc counts.** Output leads with
  `Docs: N indexed (X new, Y changed, Z removed)` so an unchanged re-run reads as
  `N indexed`, not the misleading code-index `Files discovered: 0`.

### Added

- **`neighbors` carries relation labels.** Each neighbor is annotated with the
  `via` relation(s) it was reached through — you see WHY nodes connect, not just
  THAT they do. No extra queries (labels come from the adjacency rows).
- **Collection-prefixed graph refs.** `graph links map/people/x.md` resolves like
  `people/x`; an unresolved ref enumerates the forms it tried.
- **`mdkb collection list`** — name, path, pattern, and document count per
  collection (`--format json` stable).
- **`mdkb graph dangling`** — references that resolve to no indexed document
  (with source doc + relation). Full-table scan, explicit command only.
- **`mdkb graph hubs [--relation R] [--limit N]`** — entities ranked by degree
  centrality with a per-relation breakdown. Full-table scan, explicit command only.

### Changed

- **Recall expansion caps are configurable.** `[graph] expand_seeds`,
  `expand_neighbors`, and `doc_neighbor_cap` move from hardcoded constants into
  `GraphConfig`, with defaults (2/3/3) that keep existing behavior byte-identical.

## 3.7.2 (2026-07-07)

### Fixed

- **`index.sqlite` pointer-map corruption.** Dropped the `mmap` + `auto_vacuum`
  combination that could corrupt the SQLite pointer map on the code index, and
  added an autoheal path that detects and rebuilds a corrupted index on open
  instead of failing the session.

## 3.7.1 (2026-07-07)

Full-codebase audit remediation (stories 055–070) plus warmup/handoff and parser
hardening. No schema break; existing DBs gain the new index on next open.

### Security

- **Daemon root whitelist is now default-deny in global mode.** An empty
  `whitelist_dirs` in `~/.mdkb/daemon.toml` no longer means allow-all; it now
  confines the daemon to the user's home directory. A client can no longer point
  the `--global` daemon at an arbitrary path to force `.mdkb/` creation, indexing,
  or a file watcher. Set `whitelist_dirs` to widen or narrow the allowed roots.
  Single-repo (non-global) local usage is unaffected — it never consults the
  whitelist.
- **MCP `source_file` confined to the repo root** and **HTTP transport now
  enforces authentication**, closing a path-traversal / unauthenticated-read gap
  on the MCP boundary.

### Performance

- **Query embeddings computed off the context lock.** The per-turn semantic
  search no longer holds the context mutex while running ONNX — the single
  highest-impact per-turn latency fix.
- **`idx_files_rel_path` kills O(n²) indexing.** `insert_file` runs a legacy
  cleanup `DELETE ... WHERE rel_path = ?` per file; with `rel_path` unindexed
  each was a full table scan, making a full reindex O(n²). The new index makes it
  a lookup. Added via `CREATE INDEX IF NOT EXISTS`, so existing DBs gain it on
  open. Also speeds `run_repairs`.
- **Incremental reindex re-embeds only changed symbols** instead of the whole
  file's symbol set.
- **Frontmatter regexes cached** (compiled once) and single-chunk doc embedding
  batched.

### Fixed

- **Honest code-index errors.** A failed update/reindex no longer silently wipes
  the index; worker threads are joined, and parser failures are logged instead of
  swallowed.
- **`busy_timeout` + WAL set in the production `Context::open` path**, removing
  the most common `SQLITE_BUSY` that previously triggered the silent wipe.
- **RAII reindex guard** so a panic mid-reindex can no longer wedge the MCP
  handle.
- **Bounded daemon memory** — stale `hook_dedup` sessions are evicted (TTL + LRU).
- **Watcher backpressure visibility + graceful shutdown drain** on the daemon.
- **`get_document_status` errors surfaced**, and the recall stale-dependency check
  batched.
- **CLI `get`** returns a correct exit code, scans the collection once, and runs
  on a one-shot current-thread runtime.
- **Warmup handoff injection.** mdkb now owns handoff injection: the newest
  handoff body is injected and handoffs are excluded from the compact list, with
  a cap on warmup handoffs and noise tags filtered from warmup lines.

### Changed

- **Recursion-depth guards threaded through all recursive parser walks** (31
  walks across the tree-sitter language backends) via shared helpers
  (`node_range`, visibility extraction, doc-comment strip), removing the last
  unbounded-recursion paths in parsing. Deleted the dead `domain/traits.rs`.



## 3.7.0 (2026-07-06)

### Changed

- **UserPromptSubmit recall is now opt-in by default.**
  `[hooks] user_prompt_submit_require_sigil` now defaults to `true`: mdkb injects
  context (recall, related docs, priors, call-graph hint) only for prompts that
  begin with `*`. The `*` is stripped before recall and stopwords are already
  dropped from the FTS query, so suggestions key off the meaningful prompt terms.
  Set `user_prompt_submit_require_sigil = false` to restore the always-on behavior.

### Added

- **Non-aggressive auto-indexing & embedding backfill.** mdkb now self-heals its
  memory embeddings and stops umbrella stores from re-scanning sub-repos, without
  the user running `mdkb update` by hand:
  - **Automatic embedding backfill.** Pending memory embeddings left by a
    cold-model `memory_write` now drain in the background on the next
    session-start and stop hooks (`spawn_embedding_backfill`) — single-flight per
    repo, gated on a cheap count, ONNX off the async runtime. The "N pending
    embeddings — run `mdkb update`" warning clears on its own.
  - **Nested-`.mdkb` boundary.** The index walk (both code and doc/collection
    scanning) no longer descends into a subdirectory that owns its own `.mdkb`
    store — a sub-repo indexes its own files, so an umbrella/parent store stops
    re-walking every child. An explicitly configured collection rooted in a
    sub-repo is still scanned (the walk root is exempt).
  - **Config-driven watcher tunables.** `[code.indexing] debounce_ms` (default
    raised 100→300) and `batch_idle_ms` (default 30000, unchanged — each flush
    re-embeds changed code, so it stays coalesced) are now settable in
    `.mdkb/config.toml`; the hardcoded literals are gone.

- **mdkb×wiz synergy audit — self-learning loop revived, token economy, retention
  (schema v16/v17).** Fixes the audit findings where the self-learning loop was
  effectively dead and search silently degraded to BM25:
  - **Embeddings on every write path.** CLI/bridge `memory add` and both import
    paths now embed like the MCP path; `mdkb update` backfills any entry missing
    an embedding. `mdkb update` also auto-embeds changed documents (`[search]
    auto_embed_docs`, default on; `claude_sessions` excluded unless
    `auto_embed_sessions`). `mdkb embed --collection <name>` embeds one collection
    explicitly. Pending-embedding counts surface in `mdkb stats`.
  - **`memory add --source-type`** (`official_docs|user_statement|inference|
    auto_extracted`, default `user_statement`, preserved on re-write) so
    synthesized entries stop being over-trusted. `update_entry` now persists
    `source_type`.
  - **Daemon-less `mdkb memory confirm <id> --outcome confirmed|refuted`** — the
    confirm loop is reachable on every transport; the UPS recall nudge points at
    this command.
  - **Warmup token economy.** SessionStart warmup strips YAML frontmatter from
    recall snippets, suppresses empty auto-handoffs (keeps the newest), applies a
    confidence floor (`warmup_min_confidence` 0.25) and a ~300-token budget
    (`warmup_token_budget`); `warmup_limit` 50→10.
  - **`claude_sessions` retention.** `mdkb update` archives transcripts whose
    source jsonl is gone (still searchable via `--collection claude_sessions`);
    `mdkb compact --prune-sessions --older-than <dur> [--export <dir>]`
    hard-deletes only archived transcripts, exporting markdown first.
  - **Hook-call telemetry.** Hook invocations are counted under a reserved
    `hooks` pseudo-session (schema v16 `sessions.agent`); opt-in `[telemetry]
    query_events` records per-recall metrics and NEVER the query text.
  - **Memory storage reconciliation (schema v17 `projected_at`).** `mdkb update`
    projects every DB entry to a markdown file (DB is the source of truth); a
    manually deleted, previously-projected file archives its entry.
  - **Setup drift detection & prior-mining visibility in `mdkb stats`** — warns on
    duplicated / missing (Stop) hook registrations; shows mining enabled/disabled
    with reason using the effective merged (daemon.toml < repo) priors.
  - **Housekeeping & log rotation.** `mdkb update` removes vestigial artifacts
    (0-byte `mdkb.sqlite`, legacy `code-index/`, writer-less `reindex-queue.jsonl`)
    and warns on dead `[models]` embedding keys (now removed); `hook-events.jsonl`
    / `hook-slow.jsonl` are halved (newest kept) past 1 MiB.

- **Memory graph — typed edges between memory entries (schema v14).** A new
  `memory_edges` table records typed relations (`supports`, `contradicts`,
  `supersedes`, `derived_from`, `relates_to`) from a memory entry to another
  memory or a document. Targets are dangling-tolerant and resolved at query time,
  mirroring the document graph.
  - `memory_write` accepts `relates=[{relation, target, target_kind}]` (max 10) —
    entry and edges are written in one transaction. A `supersedes` memory edge
    keeps the `superseded_by` scalar and `superseded` status in lockstep (single
    write path).
  - `graph(entity, direction="links"|"backlinks", scope="memory")` traverses the
    memory graph. CLI: `mdkb memory link <id> <relation> <target> [--doc]
    [--agent <name>]`; invalid relations are rejected listing the closed set.
  - `memory_write(on_conflict="contradicts")` records a near-duplicate conflict as
    a `contradicts` edge to the similar entry instead of rejecting the write
    (default behavior unchanged when omitted).
  - **Authorship provenance** — `memory_write` records the authoring session and
    optional `agent`; both surface in `get(id)`.
- **Post-recall 1-hop expansion.** A recalled entry's active memory neighbors are
  surfaced (≤2 seeds, ≤3 neighbors), annotated `(via <relation>)`;
  superseded/expired/dangling neighbors are excluded.
- **`[STALE-DEP]` marker.** At injection time (warmup + recall), an entry whose
  `derived_from`/`supports` dependency is superseded or net-refuted is prefixed
  `[STALE-DEP]`. Read-only — it never mutates stored confidence.
- **AI-distilled behavioral priors (schema v13).** Replaces the mechanical
  tool-chain "prior" miner with a recurrence-gated, trigger-matched subsystem
  owned by mdkb. New `prior_candidates`/`prior_clusters` tables; a write-time gate
  rejects mechanical tool-chain priors.
  - **Mining (opt-in, kill-switched).** A new `Stop` hook feeds the end-of-episode
    transcript to a cheap no-LLM candidate detector (error→fix→clean, or explicit
    user correction). Only flagged episodes are distilled — by an external agent
    CLI (`[priors].distiller_program`, prompt piped on stdin, run off the hook
    budget in a detached task) into strict JSON (falsifiable ≤160-char lesson,
    machine-matchable trigger, scope, evidence). Untrusted transcript evidence is
    secret-redacted before it leaves the process. Off by default
    (`[priors].mining_enabled=false`, and inert without a configured distiller).
  - **Recurrence gate + promotion.** A distilled prior is clustered by canonical
    trigger key; a cluster promotes to a `memory_entries` prior only after
    recurring across ≥2 distinct sessions. Injection scoring
    (`recurrence × freshness × belief`) is decoupled from per-entry source
    authority, so an honestly-tagged AI prior can finally surface.
  - **Trigger-matched injection.** Promoted priors surface at PreToolUse
    (tool / path-glob / command match) and UserPromptSubmit (prompt match) — never
    unconditionally at SessionStart. `[priors].injection_enabled` (on) and
    `max_injected_per_hook` (1) bound the per-turn cost; the PreToolUse path reads
    only an already-warm context so it never opens a DB on the hot path.

### Fixed

- **Data-safety guards on auto-run paths** (from the 2026-07-06 multi-agent
  review + GPT-5.5 triage — none of these had shipped):
  - **Bulk-archive circuit breaker.** `mdkb update`'s memory→file sync refuses to
    archive when more than 10 previously-projected entry files vanish in one pass
    (a `git checkout`/`stash`/`clean` or backup restore, not deliberate deletion),
    warning loudly instead of silently retiring the corpus. `mdkb update` now also
    prints archived / archive-skipped counts in its default output.
  - **Nested-store validation.** The `.mdkb` walker boundary requires an
    *initialized* store (`.mdkb/index.sqlite`); a bare or half-created `.mdkb`
    directory no longer makes the parent hard-delete every previously-indexed doc
    under it.
  - **`compact --prune-sessions --export` never loses the only copy.** A transcript
    whose content body is missing is skipped (not deleted), and export filenames
    are collision-proof (`{stem}-{id}-{hash8}.md`) so two sessions can't overwrite
    each other's export.
  - **Overflow-checked retention.** `--older-than` parsing and the prune cutoff use
    checked arithmetic, so an oversized value is rejected rather than wrapping to a
    cutoff that over-deletes.
  - **Backfill no longer stalls on a poison row.** A single un-embeddable memory
    entry is skipped; only a cold model pauses the batch (previously one bad row
    starved every later entry).
- **`[search] auto_embed_memory`** (default on) — kill switch for embed-on-write on
  `memory add` / `memory import`; off leaves entries pending for `mdkb update`.
- **Performance.** Auto-embed / memory backfill / session indexing run off the
  async runtime via `spawn_blocking` (no longer holding the repo lock across ONNX
  work); the doc-embed pass replaces a per-document `has_embedding` query with one
  set lookup; new partial index `idx_sessions_agent` for the per-hook session
  lookup.

## 3.4.0 (2026-06-09)

### Added

- **Knowledge graph — typed edges from frontmatter + wikilinks.** A new `edges`
  table (schema v11) records typed relations from a document to entity slugs,
  derived during indexing from allowlisted frontmatter keys (strong) and body
  `[[wikilinks]]` (soft). Targets are stored verbatim and resolved to documents
  at query time, so cross-document links survive regardless of indexing order
  (dangling edges resolve once their target is indexed). Re-indexing replaces a
  document's outgoing edges idempotently.
  - CLI: `mdkb graph links <entity> [--relation T]` (outgoing),
    `mdkb graph backlinks <entity> [--relation T]` (incoming),
    `mdkb graph neighbors <entity> [--relation T] [--depth N]` (adjacent,
    undirected), and `mdkb graph path <a> <b> [--max-hops N]` (shortest path) —
    all honoring `--format json|text|csv|markdown`.
  - MCP: a single consolidated `graph` tool with
    `direction=links|backlinks|neighbors|path` (mirrors `code_graph`), keeping
    the always-on tool surface minimal.
  - Config: a `[graph]` section (`enabled`, `frontmatter_relations`,
    `include_wikilinks`) written into the default template by `init`.
- **`mdkb update --force`** reindexes every file regardless of modification time.
  Without it, `update` is mtime-incremental, so config changes (e.g.
  `graph.frontmatter_relations` or `include_wikilinks`) only reach documents
  that are subsequently edited; `--force` reapplies them to the whole index.

### Fixed

- **CLI memory-write upserts instead of failing** — `mdkb memory add` (and the
  bridge `memory-write` path) now updates an existing entry in place — saving a
  revision — rather than crashing with `UNIQUE constraint failed:
  memory_entries.id`. Matches the MCP `memory_write` behavior.
- **`setup hooks` replaces legacy untagged entries** — re-running hook setup
  removes prior `mdkb hook <event>` entries that predate the `_managedBy: mdkb`
  tag, instead of leaving a duplicate that fires mdkb twice.
- **`setup mcp claude` heals stale registrations** — it now removes an existing
  registration at the target scope before adding, so a legacy `mdkb serve`
  command is replaced by the `mdkb mcp` proxy instead of being reported as
  "already registered" and left untouched.

## 3.3.0 (2026-06-07)

### Added

- **PreToolUse redirects Bash `grep`/`rg` to mdkb** — the hook now intercepts
  `Bash` commands, not just the rarely-used `Grep` tool. Agents search code
  through `Bash` far more than the `Grep` tool, so this is where the redirect
  actually reaches them. The shell command is parsed quote-aware; only the
  source stage of a pipeline is considered (a `… | grep x` stdout filter is
  left alone), and bare `grep PATTERN` (stdin), single-file greps, and
  regex/alternation patterns are left to grep. `sh|bash|zsh -lc "…"` wrappers
  (used by Codex) are unwrapped first.
- **Redirect conversion telemetry** — a new `mdkb_invocation` hook outcome
  records when a `Bash` command actually runs mdkb. `mdkb stats` shows a `Conv`
  column per hook event so the PreToolUse redirect's hit rate is measurable.

### Changed

- **Slimmed MCP server instructions** — dropped the code-search syntax table
  that duplicated the tool JSON Schema. Kept the semantic-vs-literal routing,
  memory guidance, and reminder protocol. Fewer always-injected tokens per
  session.

## 3.2.0 (2026-06-03)

### Added

- **Automatic incremental `auto_vacuum` reclaim** — the maintenance pass now
  runs incremental `auto_vacuum` so `index.sqlite` releases freed pages instead
  of growing unbounded after deletes/reindexes.
- **Git worktrees share the main repo's `.mdkb/`** — secondary worktrees no
  longer get an isolated database; memory and index written in one worktree are
  visible from the others.
- **`symbols_in_file` and `symbol_at_position` MCP tools** — list the symbols
  defined in a file, or resolve the symbol at a `line:col` position.

### Changed

- **MCP registration routes through the daemon proxy** — `mdkb setup` now
  registers the server via the daemon proxy command instead of a direct binary
  invocation.
- **Instructions clarify mdkb is semantic search, not literal matching** — the
  server instructions and tool text state that exact strings, substrings, and
  regex belong to Grep, not mdkb.

### Fixed

- **Watcher bootstraps code index on startup** — in daemon/global mode, the
  file watcher now runs a full `index_directory` when `code.sqlite` is empty
  (file_count == 0). Previously, repos opened via the daemon had 0 symbols
  until a file change triggered the incremental watcher. Mirrors the standalone
  startup task behavior.
- **Standalone startup respects `code.enabled`** — the background code reindex
  task now checks `code.enabled` before indexing. Previously it always ran,
  ignoring the config flag that the CLI `init` path honored.
- **Watcher receives `respect_gitignore` config** — the file watcher now
  creates its `PipelineConfig` with the correct `respect_gitignore` setting
  from `code.indexing.respect_gitignore`, instead of relying on the default.
- **Hidden directories excluded from code index** — directories starting with
  `.` (`.git/`, `.vscode/`, `.idea/`, etc.) are now skipped by the file walker.
  Previously `hidden(false)` let the walker enter hidden directories, relying
  on `.gitignore` to filter them — which failed when `respect_gitignore` was
  false. Use `# mdkb:index` in `.gitignore` to force-include files inside
  hidden directories.
- **`_root` collection no longer recursively duplicates docs** — indexing the
  repo root stopped re-adding the same documents on each pass.
- **Duplicate `rel_path` entries prevented in the code index** — plus
  previously-silent repair failures are now surfaced.
- **Race between `ensure_context` and the `doc_reindex_active` flag eliminated.**

## 3.1.0 (2026-05-01)

### Added

- **Automatic code.sqlite repair on open** — idempotent integrity checks run
  every time the code index is opened. Detects and fixes: NULL kind rows,
  orphaned symbols (missing file), orphaned relationships (missing file or
  symbol), and desynced FTS5 index. Fixes are reported to stderr; clean
  databases have zero overhead beyond the integrity check queries.
  New module: `code::storage::repair`.

### Changed

- **Stats report opens code.sqlite read-write** — enables autofix on
  `mdkb stats` instead of silently logging a WARN nobody reads. Falls back
  to read-only if write access is unavailable.

## 3.0.3 (2026-04-26)

### Added

- **`handoff` entry type** — session handover entries for agent context
  transfer. No default TTL (use `--ttl` to set one). Handoffs are project
  history — confidence decay handles relevance naturally.
- **`--file <path>` on `memory add`** — reads content from a file instead
  of `--content` or stdin. Saves token overhead when agents write handoffs
  to the filesystem and want to register them in mdkb. Mutually exclusive
  with `--content`.
- **`source_file` on MCP `memory_write` / `memory_write_batch`** — server-side
  file read. The model passes only the path; mdkb reads the content. Mutually
  exclusive with `content`.
- **Source path metadata** — the file path is persisted in `source_path` and
  displayed in `memory show` (text and markdown formats).
- **Memory subcommand aliases** — hidden aliases for commands models commonly
  guess: `write`/`create` → `add`, `get` → `show`, `delete` → `rm`.

## 3.0.2 (2026-04-26)

### Fixed

- **`setup mcp claude/codex` registers `mdkb mcp` instead of `mdkb serve`** —
  the old registration spawned standalone server processes per Claude session,
  bypassing the singleton daemon. Now correctly proxies through the daemon.

## 3.0.0 (2026-04-25)

### Breaking Changes

- **Hook dispatch via daemon IPC** — all hook events (`session-start`,
  `user-prompt-submit`, `pre-tool-use`, `post-tool-use`) now dispatch
  through the daemon's Unix socket instead of running in-process. The CLI
  `mdkb hook <event>` connects to the daemon, auto-spawning it if needed,
  with exponential backoff. Falls back to in-process (`MDKB_NO_DAEMON=1`)
  if the daemon is unreachable.
- **`reindex-queue.jsonl` removed** — `PostToolUse` no longer appends to a
  file. Edited paths are sent directly to the daemon's watcher channel via
  `reindex_tx`, triggering immediate reindex. Any tooling that read or
  monitored `reindex-queue.jsonl` must be updated.
- **`hooks.rs` deleted** — the monolithic hook handler is replaced by
  `hook_logic.rs` (pure functions) + `hook_client.rs` (IPC client) +
  `dispatch.rs` (4 hook methods in the daemon dispatch layer).

### Added

- **Hook event logging** — every hook invocation is logged to
  `.mdkb/hook-events.jsonl` with event name, outcome (ok/empty/error),
  elapsed time, and latency budget. Replaces the old `hook-slow.jsonl`
  which only logged overruns.
- **Per-event configurable thresholds** — `latency_budget_ms` can now be
  set per event type in `[hooks]` config.
- **`mdkb hook` one-shot IPC client** — `mdkb hook <event>` reads stdin,
  sends a JSON-RPC call to the daemon socket, and prints the response. No
  in-process DB access on the primary path.

### Changed

- **`spawn_blocking` for CPU-bound hook work** — FTS tokenization and
  pattern classification moved to `tokio::task::spawn_blocking` to avoid
  blocking the async runtime.
- **Safe JSON serialization** — hook responses use checked serialization
  with fallback to `{}` on failure, preventing malformed output.

## 2.2.1 (2026-04-21)

### Changed

- **Silent hooks** — hooks that have nothing to report now produce no stdout
  output instead of an empty JSON object. Reduces noise for the host CLI.
- **`emit_response` graceful error handling** — serialization failures are
  logged to stderr instead of emitting a fallback `{}`.
- **File watcher ready signal** — `run_file_watcher_inner` accepts an optional
  `Notify` to signal readiness, replacing sleep-based synchronization in tests.
- **Watcher test determinism** — `e2e_daemon_watcher` uses `Notify`-based
  readiness instead of `sleep(500ms)`, eliminating flaky timing.

## 2.2.0 (2026-04-20)

### Added

- **`prior` entry type** — behavioral pattern entries for external analyzers
  (e.g., HUD stop hooks). 30-day default TTL. Excluded from all default
  searches; query with `--entry-type prior` or `search(scope="memory",
  entry_type="prior")` via MCP.
- **`mdkb cheatsheet`** — AI-friendly compact command reference with full
  binary paths via `current_exe()`. Eliminates trial-and-error CLI discovery.
- **`--entry-type` filter on `mdkb search`** — filter memory searches by
  entry type (topic, problem, decision, reminder, prior).
- **PreToolUse Grep interceptor suggests CLI commands** — works without MCP.
  Classifies Grep patterns (pure identifiers, definition searches, callsite
  patterns) and suggests `mdkb search`/`mdkb code` via Bash.
- **`mdkb setup remove`** — CLI removal of MCP and hook registrations.
  `setup remove mcp claude|codex`, `setup remove hooks claude|codex`,
  `setup remove claude --scope local|user` (MCP + hooks in one shot).

### Changed

- **Hook suggestions use CLI instead of MCP tool names** — `current_exe()`
  resolves the binary path dynamically. No daemon socket check required.
- **Optimized injected text** — ~185 fewer tokens per turn across
  BASE_INSTRUCTIONS, PreToolUse messages, and SessionStart tip.
- **SessionStart tip points to `mdkb cheatsheet`** instead of inline syntax.
- **Removed duplicated entry_type/ttl docs from BASE_INSTRUCTIONS** — already
  in JSON Schema `/// doc` comments.

## 2.0.0 (2026-04-18)

### Breaking Changes

- **`mdkb status` removed** — use `mdkb stats` instead. The old command
  prints an "unknown command" error from clap. No alias is provided.
- **`mdkb stats` signature changed** — `--sessions` / `--aggregate` flags
  removed. The command now accepts `--no-color` and `--format json|text`.

### Added

- **`mdkb memory export`** — dumps all memory entries to a folder of
  per-entry `.md` files with YAML frontmatter. Options: `--dir`,
  `--include-expired`, `--overwrite`, `--dry-run`. Default directory:
  `.mdkb/memory/entries/`.
- **`mdkb memory import` (directory mode)** — auto-detects whether the
  path argument is a directory; if so, scans `*.md` files and imports
  via the new `memory_file` YAML parser. JSON file path unchanged.
- **`mdkb stats` unified ASCII dashboard** — replaces both `mdkb status`
  and the old session-only `mdkb stats`. Sections: index health
  (document/memory counts, free-page ratio), collections table, memory
  bar-by-type with reminder due/upcoming counts, code symbols per language
  (when code.sqlite is present), session totals with top-tools bar chart,
  hooks slow events and reindex-queue pending count. Uses box-drawing
  characters and block-element bar charts. `--format json` serializes
  the full `StatsReport` struct.

### Internals

- `src/cli/memory_file.rs` — hand-written YAML frontmatter serializer
  and `gray_matter`-based parser for `MemoryEntry`. Round-trip preserves
  all authored fields; derived counters (`access_count`, `last_accessed`,
  `confirmations`) are reset on import.
- `src/cli/stats_render.rs` — `bar`, `sparkline`, `frame` ASCII primitives
  and a hand-rolled ANSI `style` module (no `owo-colors` dependency).
- `src/cli/stats_report.rs` — `collect_report` aggregator.
- `src/cli/stats_render_report.rs` — ASCII renderer for `StatsReport`.
- `src/store/memory.rs` — added `list_entries_all` (no expiry filter,
  used by export to include expired entries when requested).

## 1.5.0 (2026-04-18)

### Added

- **Lifecycle hook dispatcher** — `mdkb hook <event>` handles `session-start`, `user-prompt-submit`, and `post-tool-use`. SessionStart injects a `## mdkb memory warmup` block; UserPromptSubmit injects `## mdkb: relevant context` via an FTS5 OR query over the prompt tokens; PostToolUse appends edited paths to `.mdkb/reindex-queue.jsonl` so the next `mdkb update` pass picks them up. See `docs/hooks.md`.
- **Hook registration commands** — `mdkb setup hooks claude --scope local|user [--disable …] [--dry-run]` writes `.claude/settings.local.json` or `~/.claude/settings.json`; `mdkb setup hooks codex` writes `~/.codex/hooks.json`. Idempotent re-runs; preserves unrelated settings.
- **`mdkb setup mcp codex`** — registers mdkb in `~/.codex/config.toml` under `[mcp_servers.mdkb]` using `toml_edit` to preserve comments and formatting. Dry-run prints the merged config without writing. (#023)
- **`.mdkbignore-hooks` opt-out marker** — empty file at repo root suppresses all three hooks; ancestor lookup stops at `$HOME`.
- **`[hooks]` config section** — per-event enable toggles, `recall_limit`, `latency_budget_ms`, `min_recall_score`. Slow hooks log to `.mdkb/hook-slow.jsonl`.
- **`usage` MCP tool** — reports per-tool call counts and recent activity for the current session. (#019)
- **Memory confidence & access counters** — search ranks memories by `access_count × recency` as a third RRF signal (weight configurable via `[search.memory] access_recency_weight`); `get` is the only writer of `access_count` so `search` stays SELECT-idempotent. (#025–#027)
- **File token estimates in code index** — `files.token_count` populated from `cl100k_base`; surfaced via `search(scope="symbols")` and `get`. (#020)
- **Auto-optimize on drift** — startup VACUUM when free-page ratio > threshold, runtime `PRAGMA optimize` every `db.optimize_interval_calls` tool calls. (#028)

### Changed

- **E2E hook contract covered** — `tests/e2e_hooks.rs` spawns the real binary and verifies SessionStart warmup, UserPromptSubmit recall, PostToolUse queue, and `.mdkbignore-hooks` suppression. (#021-0ad9)

## 1.4.0 (2026-04-17)

### Added

- **Reminder entry type** — `memory_write(entry_type="reminder", due_in=<seconds>)` creates a time-bound memory entry. Future reminders (`due_at > now`) are hidden from `memory_list`, `search(scope="memory")`, and active-count stats. Once `due_at <= now`, the reminder surfaces in the warmup index with a `[reminder:DUE] {id}: {title}` prefix so the MCP client sees it on the next turn.
- **Reminder confirmation protocol in BASE_INSTRUCTIONS** — CC is instructed to ask the user before deleting a due reminder and to re-ask on ambiguous replies, preventing accidental deletion from incidental topic mentions.
- **Schema migration v9 → v10** — adds `due_at INTEGER NULL` column; non-destructive on existing DBs.
- **CLI support** — `mdkb memory add <id> --entry-type reminder --due-in <seconds> --title "..." --content "..."`.
- **Input hardening** — memory titles and tags now reject newlines and control characters to prevent prompt-injection via instruction-surface fields.

### Changed

- **BASE_INSTRUCTIONS rewritten** — tighter wording (token budget < 600 for empty-index), English-only affirmatives section, documented `memory_write` signature inline, `code_graph` direction values listed, Reminders protocol added as a numbered 4-step flow.

## 1.2.0 (2026-04-08)

### Fixed

- **Code index: duplicate symbols crash** — `UNIQUE constraint failed` on JS/TS files with same-line redeclarations (e.g., minified code, `var` re-declarations). Changed `INSERT` to `INSERT OR REPLACE` in symbol storage.
- **Startup reindex silent failure** — the above crash was logged but silently ignored, leaving the code index stale after server restart.

### Added

- **Shebang language detection** — extensionless scripts with shebangs (`#!/usr/bin/env node`, `#!/usr/bin/python3`, etc.) are now detected and indexed as their respective languages.
- **Semantic code search enabled by default** — `code.semantic_search.enabled` defaults to `true`. Embedding-based code search (`scope="code"`) works out of the box.

### Changed

- **MCP instructions rewritten** — removed "always use mdkb search before Grep" rule. New instructions clarify when to use mdkb (semantic queries, code_graph, memory) vs Grep (exact pattern matching). `code_graph` promoted to a primary workflow step.

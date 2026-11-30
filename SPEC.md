# Developer Telemetry Profile

## Goal

Give mdkb developers enough local evidence to evaluate real recall behavior without
persisting prompt text or making telemetry the default for end users.

## Requirements

- `mdkb setup developer` enables per-query telemetry for the current initialized
  repository and defaults retention to 30 days.
- Setup edits only the managed `[telemetry]` keys in `.mdkb/config.toml`, preserving
  unrelated settings and comments, and is idempotent.
- Query text is never persisted or exported, except when the debug flag below is on.
- Debug telemetry is a machine-wide local opt-in for the mdkb developer
  machine: `[telemetry] debug_events = true` in `~/.mdkb/daemon.toml`, or
  `MDKB_DEBUG_TELEMETRY=1`/`0` for one process. It is off by default and read on
  every call, like `hook_events`. When on, every mdkb call appends one JSON line
  to `~/.mdkb/debug-events/<UTC day>.jsonl`: each CLI command (servers and hook
  processes excepted), each MCP tool call, and each daemon RPC (hooks, routed
  CLI writes, apps) except the per-tool-call `pre_tool_use`/`post_tool_use`
  hooks, which `hook-events.jsonl` covers. A line holds the time, the origin
  (`cli`, `mcp`, `rpc`), the operation, the full arguments (query text
  included), the root or working directory, the agent session (the first of
  `CLAUDE_CODE_SESSION_ID`, `CODEX_SESSION_ID`, `TUIC_SESSION`, `SESSION_ID`, or
  the MCP client name and version), the latency, success or the error text, and
  the result count and output size when the call reports them. Nothing leaves
  the machine and nothing is written into a store. Starting a new day's file
  deletes the files older than `[telemetry] retention_days` (default 30). Processes
  that `cargo` starts ignore the `daemon.toml` key, so the test suite never writes
  into the developer's log.
- Query correlation uses HMAC-SHA-256 with a random, repository-local 256-bit key,
  not an unsalted digest.
- The key is stored at `.mdkb/telemetry.key`, outside Git, with owner-only Unix
  permissions. A missing key is generated lazily so existing explicit
  `query_events = true` configurations remain functional.
- Every telemetry write removes events beyond the configured retention window.
- `mdkb status` reports whether collection is enabled, whether debug events are
  on, retention, key presence, and stored event count without exposing the key.
- `mdkb metrics purge --yes` deletes query events. Without `--yes`, it refuses
  before mutation.
- The developer profile does not enable always-on prompt recall or change hook
  behavior. That is a separate product decision.
- Default configuration remains telemetry-off for end users.

## Approach

- Keep `telemetry.query_events` as the activation flag and add
  `telemetry.retention_days` with a 30-day default.
- Add a small telemetry privacy module backed by `ring` for key generation and
  HMAC-SHA-256.
- Record debug events at the three shared entry points, so a new command or
  tool is covered without per-command code: `run()` in `main.rs` for the CLI,
  `ServerHandler::call_tool` for MCP, and `dispatch_call` for daemon RPC. The
  log is a plain append-only file outside the store, so it needs no writer
  admission and cannot block a call.
- Route setup through a TOML-preserving editor and atomic same-directory write.
- Apply retention in the existing guarded telemetry write so daemon writer
  serialization remains the single mutation path.

## Trade-offs

- Per-repository keys prevent comparing identical prompts across repositories.
  This is intentional: cross-project correlation is unnecessary for aggregate
  quality metrics and would enlarge the privacy boundary.
- Retention cleanup adds one indexed delete to each recorded recall. Query volume
  is low and bounded; this is simpler and more reliable than a background job.
- HMAC protects predictable prompts against offline dictionary matching as long as
  the local key remains private. A process with repository filesystem access can
  still read both the key and database; filesystem isolation remains required.
- Debug capture stores query text in plain form. It is acceptable only as an
  explicit local opt-in on a developer machine, bounded by retention; it is never
  a default and `mdkb status` makes it visible.
- Per-phase latency, top score and index freshness are not in the debug line:
  they exist only inside individual commands. Hooks keep their per-phase timings
  in `hook-events.jsonl`.

## Validation

- Unit tests cover normalization, HMAC determinism/key separation, retention, and
  destructive-command refusal.
- CLI integration tests cover setup creation, preservation, idempotency, status,
  and purge.
- Existing hook telemetry tests prove no prompt text is persisted while debug is off.
- Debug tests prove that a CLI search, a code query and an MCP tool call each
  record query text, call type and latency when debug is on, that the default
  configuration records nothing, and that retention deletes only expired days.
- Formatting, linting, targeted tests, full test suite, and release build must pass.

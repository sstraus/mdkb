<p align="center">
  <img src="https://raw.githubusercontent.com/sstraus/mdkb/main/assets/mdkb.png" alt="mdkb logo" width="420">
</p>

# mdkb

**Repository memory for coding agents.**

mdkb gives Claude Code, Codex, Grok, Antigravity, ego and other MCP clients one local retrieval layer
for the repository: durable project memory, Markdown documentation, source
symbols, and call relationships.

It combines hybrid search, knowledge graphs, code intelligence, and lifecycle
hooks so an agent can recover what the team decided, find what the docs say, and
trace what the code does without loading the repository into every prompt.

Storage and inference stay local. mdkb uses SQLite, FTS5, tree-sitter, and a
local ONNX embedding model; no memory API, hosted vector database, or LLM
extraction service is required. The embedding model is downloaded on its first
use and then runs on-device.

## Why mdkb

- **Repository-first, not conversation-first** — docs, decisions, solved
  problems, symbols, and dependencies are searchable as one project context.
- **Memory designed to age well** — durable topics, problems, and decisions stay
  valid until explicitly superseded, refuted, or expired; lifecycle records
  (reminders, priors, and handoffs) still decay with age. Typed entries also
  carry provenance, revisions, confirmation signals, and explicit relations.
- **Recall is not dependent on a lucky tool call** — hooks inject a compact
  session warmup, recall matching memory on every prompt (a leading `*` selects
  a lower floor; `user_prompt_submit_require_sigil = true` restores sigil-only
  recall), redirect code searches to indexed symbols, and reindex after edits.
- **It learns from its own sessions** — an opt-in Stop hook distils the
  episode that just ended into a behavioral prior, promotes lessons that recur
  across sessions, injects them where their trigger fires, and settles each
  injection as confirmed or refuted at the next Stop.
- **Code intelligence is structural** — tree-sitter indexes 14 languages and
  persists symbols and call relationships, so callers, callees, and transitive
  impact do not require repeated multi-file grep.
- **Local and inspectable** — queries, indexes, and embeddings stay on the
  machine. Durable authored memory is projected to reviewable Markdown for Git,
  while machine-local counters and SQLite state stay untracked.
- **Low operational weight** — one Rust binary owns CLI, MCP, hooks, watching,
  and repair. On Unix, an auto-started local daemon shares indexes and serializes
  writes; there is no separate LLM, vector, or graph service to provision.

## Repository memory

mdkb uses the repository as the memory boundary. It retrieves curated engineering
knowledge alongside documentation and source code, including symbols and call
relationships.

Durable memory has a typed lifecycle and stays reviewable in Markdown. Search,
indexing, and project relations run locally in one binary. Choose mdkb when
source-code impact and project knowledge belong in the same recall workflow.

## What it does

Five capabilities, each with its own section below.

### 1. Recall that reaches the agent without a tool call

Lifecycle hooks for Claude Code, Codex, Antigravity and ego inject context at the
moments it is useful (Grok runs only the tool hooks, see [docs/hooks.md](docs/hooks.md#grok-and-antigravity)): a ranked **session warmup** with the latest handoff and due reminders at
SessionStart; **prompt recall** that ranks memory and documents against the
prompt with the same hybrid BM25-plus-vector score as search, expands one hop
through typed memory edges, and flags entries whose supporting memory was
superseded; **code-index hits** that replace a `grep` for a definition with the
real `file:line`; and **post-edit reindexing** so the index follows the edit.
The same dispatcher serves command hooks, a Unix socket, and native HTTP. See
[Hooks](#hooks-optional-recommended) and [docs/hooks.md](docs/hooks.md).

### 2. Memory that ages by evidence, not by the calendar

`topic`, `problem` and `decision` entries stay valid until superseded, refuted
or expired; `reminder`, `prior` and `handoff` entries decay. Every entry carries
provenance, a source-authority weight, a Bayesian confirmation signal
(`memory_confirm`), up to three revision diffs, and typed edges (`supports`,
`contradicts`, `supersedes`, `derived_from`, `relates_to`). Near-duplicates are
rejected at write time, or linked as a contradiction on request. Durable
entries are projected to `.mdkb/memory/entries/*.md` for review in Git; local
usage counters never are. See [Memory](#memory).

### 3. A self-learning loop over the agent's own sessions

At Stop, mdkb reads the episode that just ended, detects an error that was
fixed or a user correction, and asks a configured local or remote CLI
(`codex`, `claude`, `ollama`, `grok`) to distil one falsifiable lesson with a
machine-matchable trigger. Lessons that recur across sessions are promoted to
**priors** and injected exactly where their trigger fires: before a tool call,
after one, or on a matching prompt. Each injection is settled at the next Stop
as confirmed or refuted, and `mdkb status` shows what mining did. Off by
default. See [Priors](#priors).

### 4. Structural code intelligence, with audits built on it

tree-sitter indexes 14 languages into persistent symbols and typed edges
(`Calls`, `Uses`, `Implements`, `Expands`, `Defines`). Calls are resolved
through a tiered cascade that keeps the written qualifier and the inferred
receiver type, so `store.write()` and `cache.write()` are different edges and
an unresolved call says so instead of inventing one. Two audits read the same
index: `mdkb code dup` reports what the repository says twice, bucketed by how
trustworthy each finding is, and `mdkb code coupling` reports files that change
together in Git with no confidently resolved `Calls` edge between them. See
[Code Intelligence](#code-intelligence).

### 5. Retrieval you can measure

> **Real prompts, blind-judged: the multilingual encoder finds the right memory.**
> On 80 real developer prompts (mostly Italian) over a 4,000-entry memory store,
> `granite107m` ranked a relevant memory first twice as often as the English
> default and had one in its top five for every answerable prompt. Its automatic
> floor stays strict on purpose: on a second, held-out set of 100 prompts every
> lower floor injected more wrong memories than right ones.
> [How we measured it](docs/embedding-real-prompts-eval.md).

`mdkb eval` scores memory search against a held-out fixture and fails CI below
a floor; `mdkb status` reports hook activation, hit rate, latency and mining
outcomes; the opt-in developer telemetry profile records recall quality without
storing prompt text. Numbers in this README and in `CHANGES.md` come from those
commands, run on this repository. See [Retrieval eval](#retrieval-eval),
[Stats](#stats) and [Developer Telemetry Profile](#developer-telemetry-profile).

Also included: two knowledge graphs (frontmatter and wikilink relations for
docs, typed relations for memory), 13 annotated MCP tools with a CLI twin for
each (`mdkb cheatsheet` prints the map), self-maintaining indexes with integrity checks and
repair, and store namespaces so a consumer's test suite cannot pollute its own
memory.

See [CHANGES.md](CHANGES.md) for release history.

## Installation

### Homebrew (macOS/Linux)

```bash
brew install sstraus/tap/mdkb
```

### From source

```bash
cargo install --path .
```

### Pre-built binaries

Download from [Releases](https://github.com/sstraus/mdkb/releases) — macOS (arm64/x64), Linux (arm64/x64), Windows (x64).

## Quick Start

```bash
cd your-project
mdkb init
mdkb collection add docs ./docs
mdkb update
```

### Connect to Claude Code

```bash
# Project-scoped (recommended)
mdkb setup mcp claude --scope local

# Or user-scoped (global)
mdkb setup mcp claude --scope user

# Codex CLI (writes ~/.codex/config.toml; --dry-run prints the merged file)
mdkb setup mcp codex

# Grok CLI (writes [mcp_servers.mdkb] in ~/.grok/config.toml)
mdkb setup mcp grok

# Antigravity CLI (writes ~/.gemini/config/mcp_config.json)
mdkb setup mcp agy
```

Restart Claude Code after setup. The MCP server auto-indexes on startup and watches for file changes.

### Hooks (optional, recommended)

MCP gives the assistant tools; hooks make it use them. Hooks also work standalone without MCP — the `PreToolUse` Grep interceptor suggests CLI commands via `current_exe()`, and `SessionStart` points to `mdkb cheatsheet` for the full command reference.

Register the lifecycle dispatcher so Claude gets a memory warmup at session
start, prompt recall when requested, and Grep-to-mdkb suggestions — without
having to call `search` first:

```bash
# Claude Code, project-scoped (writes .claude/settings.local.json)
mdkb setup hooks claude --scope local

# Claude Code, user-scoped / global (writes ~/.claude/settings.json)
mdkb setup hooks claude --scope user

# Another Claude Code profile. Without --profile-dir, user scope writes to
# $CLAUDE_CONFIG_DIR when it is set, else ~/.claude. The same flag works on
# `setup remove hooks claude`.
mdkb setup hooks claude --scope user --profile-dir ~/.claude-private

# Terminal 1: serve native HTTP hooks (SessionStart remains a command hook)
export MDKB_TOKEN='replace-with-a-secret'
export MDKB_HOOK_TOKEN="$MDKB_TOKEN"
mdkb serve --http --bind 127.0.0.1:8080 --token "$MDKB_TOKEN"

# Terminal 2: write the matching Claude registration
mdkb setup hooks claude --scope local --http-url http://127.0.0.1:8080

# Codex CLI (writes ~/.codex/hooks.json)
mdkb setup hooks codex

# ego prompt context (writes $EGO_HOME/config.toml or ~/.ego/config.toml)
mdkb setup hooks ego

# Antigravity CLI (adds an mdkb group to ~/.gemini/config/hooks.json)
mdkb setup hooks agy

# Grok CLI tool hooks (writes ~/.grok/hooks/mdkb.json; see docs/hooks.md)
mdkb setup hooks grok

# Preview the merged settings JSON without writing
mdkb setup hooks claude --scope local --dry-run

# Disable specific events at install time
mdkb setup hooks claude --disable post-tool-use
mdkb setup hooks claude --disable user-prompt-submit,post-tool-use
```

Restart the host CLI after setup. Re-running is idempotent: existing hook
entries are replaced and unrelated settings are preserved. Events:
`session-start`, `user-prompt-submit`, `pre-tool-use` (Grep/Bash interceptor),
`post-tool-use`, and `stop`. Full command and HTTP contracts, configuration,
and opt-out behavior are in [docs/hooks.md](docs/hooks.md).

Session start includes a compact power-feature reminder and points to
`mdkb cheatsheet`. Per-prompt recall is automatic: every prompt is searched and
matching memory, documents, and graph hints are injected when they clear the
`0.50` floor. Prefix a prompt with `*` to search at the lower `0.40` floor. MDKB
removes the asterisk before search and before telemetry; it is not part of the
query. Set `user_prompt_submit_require_sigil = true` under `[hooks]` to opt out:
a prompt without `*` then passes through unchanged. Session warmup and the
other enabled hooks do not require the sigil.

ego setup registers the installed binary as `mdkb_prompt_command`; it preserves
a different existing value unless `--force` is given. Use `--dry-run` to preview
the TOML. Hosts without transcript files can send bounded inline Stop episodes
for settlement. See [ego setup and event contracts](docs/hooks.md#ego-generic-lifecycle-hooks).
Lifecycle commands outside a project consume their input and exit successfully
without creating a store.

#### The two recall floors

The sigil selects a **threshold**, not a feature. Both settings run the same
retrieval over the same text; they differ in what a candidate has to score to be
injected, because an injection nobody asked for is charged on every turn after
it while a miss on a sigil prompt costs one search.

| `[hooks]` / `[search.memory]` key | Default | What it gates |
| --- | --- | --- |
| `search.memory.min_recall_cosine` | MiniLM `0.40`; Granite `0.70` | Memory relevance gate for `*` recall and explicit memory search; a strong lexical match can also admit a result. Granite's default is provisional, selected on an English fixture, not a general rejection guarantee. |
| `hooks.recall_auto_min_cosine` | MiniLM `0.50`; Granite `0.782` | The semantic floor for automatic memory recall when vector evidence is available. See [docs/retrieval-eval.md](docs/retrieval-eval.md) for the MiniLM curve. |
| `hooks.user_prompt_submit_require_sigil` | `false` | Automatic recall uses the selected model's automatic floor. Set `true` to opt out, so a prompt without `*` retrieves nothing at all. |
| `hooks.user_prompt_submit_shadow` | `false` | Runs the always-on path on the skipped prompts, records the result, injects nothing. |

Choose the embedding model in each store's `.mdkb/config.toml`:

```toml
[embedding]
model = "minilm" # English default; "granite107m" for multilingual retrieval
```

To use one model on every repository of the machine, set it once in
`~/.mdkb/daemon.toml`; a repository's own `[embedding] model` still wins:

```toml
[embedding]
model = "granite107m"
```

**A store with content or questions in any language other than English needs
`granite107m`.** MiniLM is an English model. It does not place a translation
near its source, so a question in one language does not reliably find memory or
documents written in another, and recall can inject the English and the
translated copy of one entry as two items. Granite places a translation pair
closer together than two distinct entries, so cross-language search works and
recall injects one copy.

`granite107m` uses the pinned Granite107M FP32 model with CLS pooling and L2
normalization. Each store keeps its own selection; searching another repository
uses that repository's encoder. Serving requests load cached model files only;
a separate migration worker can fetch missing weights without blocking the
request. `mdkb update` can also fetch missing weights explicitly.

Changing the selection makes existing document, chunk, memory and code vectors
stale, even though both models produce 384 dimensions. When the daemon encounters
an incompatible writable store, it schedules a full rebuild in the background.
The user does not need to discover or run a recovery command. Heavy migrations
are serialized within the process, and repeated encounters do not start duplicate
work for the same store. Read-only discovery does not start a migration.
Automatic full migration requires the long-lived daemon; a short-lived in-process
hook or direct CLI route does not own a background rebuild. For those routes,
use `mdkb update --reembed` explicitly or encounter the store through the daemon.

Regeneration retains source content and records a durable pending state until
every corpus is complete. Lexical retrieval remains available; incompatible or
partial vectors are not served. After a failed attempt, an encounter can retry
after 30 seconds; a configuration change makes a retry eligible immediately.
The rebuild holds writer admission while it regenerates vectors. Required
mutations can wait and may reach a client's timeout; lexical reads stay available.
`mdkb update --reembed` remains available for an explicit rebuild or retry;
it cannot be restricted to one collection. `stats` and `doctor` report selected,
current and pending identity, including the code archive. Proven legacy MiniLM
stores are recognized without a full rebuild; mixed or unknown legacy identities
also need safe regeneration.

MiniLM's recall floors stay unchanged. Granite defaults to `0.782` for automatic
memory admission, an initial proxy rounded above the largest
calibration-negative threshold in the existing four-corpus comparison. On real
prompts it is the best floor tested: every lower floor serves more prompts but
adds more wrong entries than relevant ones (see the table below). Granite's
document floor is
`0.77`, measured on labelled Italian, English, German, French and Spanish
questions. Granite's provisional memory
floor is `0.70` for sigil recall and explicit memory search. The floor trades
recall for rejection and does not eliminate false admissions. Explicit owner
floors are preserved independently, even if their ordering differs from the
defaults. Code thresholds retain their existing meanings. Granite
semantic duplicate rejection and merge are disabled pending calibration;
explicit title/key operations remain available.

**Measured on real prompts, not a synthetic fixture.** Same store, same 3,997
memories, real prompts sent through the production `UserPromptSubmit` hook,
every injected memory judged blind. Ranking without any floor, on 80 prompts:
Granite places a relevant memory in the top five for 18 of 18 answerable prompts
(MiniLM 12) and at rank one for 10 (MiniLM 5).

Granite floor sweep, on the 80-prompt set and on a held-out set of 100 prompts:

| Automatic floor | Served, first set | Wrong, first set | Served, held-out | Wrong, held-out |
|---|---:|---:|---:|---:|
| **`0.782` (default)** | **4 of 18** | **1 of 10** | **1 of 27** | **3 of 9** |
| `0.76` | 6 of 18 | 1 of 18 | 5 of 27 | 12 of 30 |
| `0.74` | 8 of 18 | 20 of 48 | 9 of 27 | 42 of 73 |
| `0.70` | 12 of 18 | 74 of 136 | 15 of 27 | 100 of 179 |

Lower floors serve more prompts but inject more wrong memories than right ones on
the held-out set, so the default stays. Automatic recall serves few interactive
prompts: cosine alone does not separate a relevant memory from an unrelated one
in the same area, and neither a lexical condition, a relative gate nor the
previous turn fixed that on held-out prompts. Counts at `0.782` are small (9-10
injections), so its wrong rate is not yet known to better than tens of points.
Method, limits and the full breakdown are in
[docs/embedding-real-prompts-eval.md](docs/embedding-real-prompts-eval.md).

Production no longer downloads, loads or invokes a reranker. Remove all
`hooks.recall_rerank_*` keys; they are rejected with migration guidance.
Historical evaluation reports and benchmark adapters remain available.

**`require_sigil` defaults to `false`: automatic recall is on.** The maintainer
chose it on 2026-09-30 without a shadow week. The measurement that would have
gated it is still available: this repo logged 1716 UserPromptSubmit calls over
72 days before the flip and injected on 8 of them (0.47%), and the eval fixture
cannot say how many of the newly searched prompts are worth the turn — it
scores precision 1.000 at every floor from 0.40 up, so it cannot rank them.

To measure the always-on path while keeping sigil-only recall, set
`user_prompt_submit_require_sigil = true` and `user_prompt_submit_shadow = true`,
leave it for a week, then read
`.mdkb/hook-events.jsonl`. Shadow rows carry `"outcome": "shadow"` and a
`shadow` object:

```json
{"ts":1789659256,"event":"user_prompt_submit","outcome":"shadow","elapsed_ms":41,
 "shadow":{"session":"…","entries":["writer-recovery-protocol"],"docs":1,
           "related":0,"top_cosine":0.62,"floor":0.5}}
```

The counters to decide on, all four together — no one of them is the release
criterion on its own:

- **injection rate** — shadow rows with a non-empty `entries`/`docs`/`related`, over all `user_prompt_submit` rows. How noisy always-on would be.
- **precision** — read the `entries` ids and judge them. This is why the row names entries instead of counting them, and why fixture precision cannot stand in.
- **repetition rate** — the same entry id recurring across rows of one `session`. An entry injected on every turn is worse than one never injected.
- **P95 `elapsed_ms`** — shadow runs the full retrieval, so its latency is the real cost of the always-on path.

Shadow mode deliberately does **not** touch the per-session dedup map or the
behavioural-prior injection counters: writing to either would change what a
later real injection does and corrupt the counters above.

SessionStart keeps discovery compact and operational:

- restores the latest project-scoped handoff;
- surfaces due reminders and ranked memory;
- lists what `mdkb doctor` finds broken (hooks, config, quarantine,
  projection drift, silent shadow recall), one line per problem with its
  fix, and nothing when the store is healthy;
- emits `* query = recall` and the executable `mdkb cheatsheet` command even
  when the memory index is empty.

The cheatsheet is the complete AI-facing command map: hybrid search and batch
reads, durable memory and provenance, code callers/calls/impact, knowledge
graph navigation, duplication and hidden-coupling audits, collection updates,
developer telemetry, maintenance, daemon control, and machine-readable schema.

### Binary path caveat

`mdkb setup mcp …` and `mdkb setup hooks …` hard-code the absolute path of the binary that ran the setup. If you later move or rebuild the binary, the recorded command breaks. For stable global installs, first run `cargo install --path .` (binary lands in `~/.cargo/bin/mdkb`), then run setup from that binary.

For local development builds that back active MCP/hooks, prefer:

```bash
scripts/local-release.sh
```

It builds `target/release/mdkb`, installs a stable copy at `~/.local/bin/mdkb`, stops stale `mdkb mcp` processes, restarts the daemon, and reports which process holds the installed binary. Register MCP and hooks from the stable copy: a managed `target/` view can disappear after a build.

### Uninstalling

```bash
# Remove all Claude Code registrations (MCP + hooks)
mdkb setup remove claude --scope local   # per-project
mdkb setup remove claude --scope user    # global

# Remove individually
mdkb setup remove mcp claude --scope local
mdkb setup remove mcp codex
mdkb setup remove mcp grok
mdkb setup remove mcp agy
mdkb setup remove hooks claude --scope local
mdkb setup remove hooks codex
mdkb setup remove hooks grok
mdkb setup remove hooks agy
```

Soft alternatives before uninstalling: create an empty `.mdkbignore-hooks` marker at the repo root to silence hooks for that working tree, or toggle `session_start_enabled` / `user_prompt_submit_enabled` / `post_tool_use_enabled` in `.mdkb/config.toml`.

### Manual MCP Setup

Add to your Claude Code MCP config (`.claude/mcp.json` or `~/.claude/mcp.json`):

```json
{
  "mcpServers": {
    "mdkb": {
      "type": "stdio",
      "command": "/path/to/mdkb",
      "args": ["mcp"]
    }
  }
}
```

The `mcp` subcommand connects to the daemon via unix socket (auto-spawning it
if needed). Each Claude Code session runs a lightweight proxy instead of a
full in-process server, sharing one daemon for file watching and indexing.
`mdkb mcp --socket <path>` connects the proxy to another socket (Unix only). It
is an error when MCP runs in-process, because the flag would have no effect.

### Network transport (`mdkb serve`)

`mdkb serve --http|--https` serves MCP, native HTTP hooks and `/health` over
the network with a bearer token. Flags, TLS certificate and the daemon mode:
[docs/daemon.md](docs/daemon.md#network-transport-mdkb-serve).

## MCP Tools (13)

| Tool | Description |
|------|-------------|
| `search` | Hybrid search across docs+memory (default), or scoped to `docs`, `memory`, `code`, `symbols`, `duplicates`. Only `docs` and `memory` fan out across repositories; a `root`-less search with one of the others anchors to the declared workspace. `scope="memory"` accepts `min_confidence` to filter decayed entries; `scope="duplicates"` accepts `since` for review mode |
| `get` | Retrieve by ID, path, memory slug, glob pattern, or comma-separated list |
| `code_graph` | Call graph queries: `calls`, `callers`, or `impact` (transitive) |
| `graph` | Knowledge-graph queries over frontmatter + wikilink edges: `links` (outgoing), `backlinks` (incoming), `neighbors` (adjacent, each annotated with the `via` relation), or `path` (shortest path to `to`). Edge endpoints render as document paths, never numeric ids |
| `status` | Index health, collections, and code index stats |
| `update` | Differential reindex of all collections and source code |
| `memory_write` | Create or update a memory entry (supports `ttl`, `due_in` for reminders, near-duplicate rejection) |
| `memory_write_batch` | Create or update multiple memory entries at once (max 20) |
| `memory_confirm` | Atomic Bayesian signal without rewriting content — `outcome="confirmed"` bumps `confirmations` and `last_confirmed_at`; `"refuted"` bumps `corrections`, stamps `last_refuted_at`, and stops the entry being injected unasked until it is reconfirmed |
| `memory_delete` | Delete a memory entry |
| `memory_list` | List memory entries sorted by recency, popularity, or creation date |
| `repos` | Known repos, one row each: name, kind, doc/memory/symbol counts, index freshness, health. Same rows as `mdkb repos list` |
| `usage` | Session and lifetime token ledger (per-tool call counts, token totals, truncation stats) |

Write tools accept `dry_run` (`memory_write`, `memory_write_batch`, `memory_delete`); each tool's JSON Schema lists every parameter. Every advertised tool includes MCP annotations for read-only, destructive,
idempotent, and open-world behavior. These hints describe effects; server-side
validation and write admission remain authoritative.

### Search Scopes

| Scope | What it searches |
|-------|-----------------|
| `source` | Current eligible source lines, including identifiers and comments; report partial scans rather than claiming absence |
| `literals` | Indexed AST values, not identifiers or all source text |
| `symbols` | Indexed symbol-name search for uncertain spellings; use `mdkb code search NAME --exact` for an exact definition |
| `semantic-code` | Semantic search across indexed symbols, not exhaustive textual matches |
| `docs` | Hybrid BM25 + semantic search over indexed documents |
| `memory` | Hybrid BM25 + semantic search over memory entries. CLI `--entry-type` and MCP `kind` narrow this corpus |
| `knowledge` | Indexed documents and memory; does not include source or literals |
| `duplicates` | Audit of near-identical bodies, not a retrieval query; `since="<ref>"` narrows it to clusters touched by a change |

Name a scope explicitly for agent searches. MCP searches docs and memory when no scope is given. The CLI has one command per scope:

| MCP scope | CLI command |
|-----------|-------------|
| `docs` | `mdkb search QUERY --docs` |
| `memory` | `mdkb memory search QUERY` |
| `knowledge` | `mdkb search QUERY` |
| `symbols` | `mdkb code search NAME` |
| `code`, `semantic-code` | `mdkb code search QUERY --semantic` |
| `source` | `mdkb code grep PATTERN` |
| `literals` | `mdkb code grep VALUE --literals` |
| `duplicates` | `mdkb code dup` |

Existing `symbols`, `docs`, and `memory` MCP JSON shapes remain unchanged unless MCP `contract="v2"` requests a coverage envelope. An indexed no-match does not prove current working-tree absence when freshness is unknown.

### Memory

Persistent AI knowledge that survives across sessions — decisions, patterns, solved problems:

- **Confidence scoring** — topics, problems, and decisions do not lose trust
  merely because they are old; reminders, priors, and handoffs decay using age,
  access count, and source authority. Explicit TTL, supersession, and refutation
  still retire durable knowledge.
- **Duplicate detection** — near-duplicate entries are rejected before writing
- **Revision tracking** — manual entries track up to 3 revision diffs
- **TTL (time-to-live)** — pass `ttl` (seconds) to `memory_write` for auto-expiring entries. Expired entries are filtered from searches and listings but remain accessible via `get(id)` with an `[EXPIRED]` marker, so they can be inspected or renewed. `mdkb update` then archives them and moves their file to `memory/archive/` — archived, never deleted, so a renewal is always possible. Only entries given a TTL are ever reached: omit `ttl` and the entry is permanent, which is what `topic`, `problem` and `decision` are by default.
- **Provenance** — `memory_write` records the authoring session and (optional) `agent`; both surface in `get(id)` and via `mdkb memory link ... --agent <name>`.

Entry types: `topic` (concepts), `problem` (solutions), `decision` (architectural choices), `reminder` (time-bound — see below), `prior` (behavioral patterns — 30-day TTL default, excluded from default searches), `handoff` (session handover — no default TTL).

#### Memory graph (typed edges)

Memory entries are graph nodes: a `memory_edges` table (schema v14) records typed relations between memories, or from a memory to a document. Relations are a closed set — `supports`, `contradicts`, `supersedes`, `derived_from`, `relates_to` — and unknown values are rejected with the valid set listed.

- **Create edges at write time** — pass `relates` to `memory_write`: `relates=[{relation, target, target_kind}]` (up to 10, `target_kind` is `memory` (default) or `doc`). The entry and its edges are written in one transaction. Or link an existing entry from the CLI: `mdkb memory link <id> <relation> <target> [--doc] [--agent <name>]`.
- **`supersedes`** keeps the scalar `superseded_by` and `superseded` status in lockstep with the edge (single write path).
- **Traverse** — `graph(entity, direction="links"|"backlinks", scope="memory")` (MCP) walks the memory graph; targets are dangling-tolerant and resolved at query time, mirroring the document graph.
- **`on_conflict="contradicts"`** — when a `memory_write` hits the near-duplicate gate, instead of rejecting it writes the new entry and links it to the similar one with a `contradicts` edge (returning both ids). Omitting `on_conflict` keeps the default rejection.
- **Recall expansion** — a recalled entry's active 1-hop neighbors are surfaced (capped), annotated `(via <relation>)`.
- **`[STALE-DEP]` marker** — at injection time, an entry whose `derived_from`/`supports` target is superseded or net-refuted is prefixed `[STALE-DEP]` in warmup and recall. This is a read-only flag — it never mutates stored confidence.

#### Graph introspection & gardening (CLI)

- **`mdkb graph dangling`** — lists references (with source doc + relation) that resolve to no indexed document. Full-table scan, explicit command only (never runs in hooks).
- **`mdkb graph hubs [--relation R] [--limit N]`** — entities ranked by degree centrality (in/out-degree) with a per-relation breakdown. Full-table scan, explicit command only.
- **`mdkb collection list`** — name, path, pattern, and document count per collection (`--format json` for stable output).
- Graph refs accept collection-prefixed paths (`map/people/x.md` resolves like `people/x`); an unresolved ref lists the forms it tried.

#### Reminders

Create with `memory_write(id, title, content, entry_type="reminder", due_in=<seconds>)` (or `mdkb memory add --entry-type reminder --due-in N`). While `due_at > now` the reminder is hidden from searches and listings. Once due, it appears in the session warmup index prefixed `[reminder:DUE] {id}: {title}` so the MCP client sees it on the next turn. The AI is instructed to ask for confirmation before deleting and to snooze via `memory_write` with a new `due_in` (same `id` updates the record).

#### Priors

A prior is a behavioral lesson mined from the agent's own sessions: *do not edit
generated files, change the generator*. mdkb mines, promotes, injects and
settles them itself; the loop is off until a distiller is configured.

1. **Mine.** At Stop, with `[priors] mining_enabled = true` and a
   `distiller_program`, the hook reads the tail of the transcript, looks for an
   error that was fixed or a user correction, and sends tool names, the
   redacted error signature and the correction to the configured CLI. The CLI
   must answer with one JSON object: a falsifiable lesson (160 characters, no
   hedging), a trigger kind (`prompt`, `pre_tool`, `post_tool`) with a
   machine-matchable pattern, a scope, and the failure/fix evidence. Anything
   else is rejected. `mdkb doctor --full` runs the configured CLI once and prints
   the prior or the failure; four tested configurations are in
   [docs/hooks.md](docs/hooks.md).
2. **Cluster and promote.** Candidates with the same trigger, or a lesson within
   0.85 cosine of an existing cluster, merge. A cluster seen in two distinct
   sessions is promoted to a `prior` memory entry with a 30-day TTL.
3. **Inject.** A promoted prior is injected only where its trigger fires: a
   `pre_tool` lesson before the matching tool call, a `post_tool` lesson after
   it, a `prompt` lesson when the prompt contains its pattern. At most one per
   hook by default (`max_injected_per_hook`). Priors also take one reserved slot
   in the session warmup when their confidence clears 0.7.
4. **Settle.** At the next Stop, every prior injected in the session is marked
   confirmed if its error signature did not recur, refuted if it did.
   `mdkb memory confirm <id> --outcome confirmed|refuted` records a human
   verdict on the same counters. The belief score gates future injection.

`mdkb status` shows mining outcomes for the last seven days (gated, distilled,
promoted, rejected, failed, with the last reason). Priors are excluded from
default searches and listings; query them with `--entry-type prior`. A prior
can also be written by hand with `entry_type="prior"`, and receives the same
30-day TTL.

#### Handoffs

Session context transfer entries. Create with `memory_write(id, title, content, entry_type="handoff")` or `mdkb memory add <id> --entry-type handoff`. Use `--file <path>` (CLI) or `source_file` (MCP) to read content from a file — saves tokens when agents write handoffs to the filesystem. The file path is persisted as `source_path` metadata. Handoffs have no default TTL; confidence decay handles relevance naturally. If a caller gives one an explicit `ttl`, the newest handoff is still never archived by the expiry sweep — the session it was written for can start after the TTL runs out.

Source types control confidence weighting:

| Source Type | Multiplier | Use Case |
|-------------|-----------|----------|
| `official_docs` | 1.0 | Verified documentation |
| `user_statement` | 0.85 | Human-stated facts (default) |
| `auto_extracted` | 0.70 | Automated knowledge capture |
| `inference` | 0.65 | AI-inferred knowledge |

## Code Intelligence

Tree-sitter parsing for **18 languages**: Rust, Go, TypeScript, JavaScript, Python, Java, Kotlin, C, C++, C#, PHP, Swift, Lua, GDScript, Objective-C, shell, Ruby, and SQL.

Objective-C `.m` files and Objective-C declarations in `.h` files include methods, C functions, and file-level static definitions. Go cgo preambles contribute C and Objective-C definitions at their original Go source locations. Shell and Ruby support named definitions; SQL uses a SQLite grammar to index table, view, index, and trigger definitions; other SQL dialects can produce partial results marked with parse errors. These new parsers do not infer dynamic calls or types.

- **Substring search** — find symbols by partial name (FTS5 trigram, works from 3 characters)
- **Semantic code search** — find conceptually similar code using embeddings
- **Persistent call graph** — function calls, callers, and transitive impact radius survive restarts
- **Scope-resolved calls** — every symbol carries an address, and a call site keeps the qualifier it was written with, so `Store::write` and `Cache::write` are not the same edge
- **Receiver-type inference** — Rust method receivers are reduced through local
  bindings, parameters, constructors, `Self`, and return values before the call
  cascade resolves the target. Ambiguous bare-name matches remain candidates,
  not invented edges. **This pass is Rust-only.** In the other 13 languages a
  method call carries no receiver type, so it resolves on its written name
  alone — the unplaced tier, or no candidate at all. `code_graph` says so in
  the answer instead of letting a TypeScript result read as authoritative as a
  Rust one.
- **A call the index cannot place says so** — the graph distinguishes a call resolved inside the index, one naming a module the index does not contain (`std::fs::write`), and a bare name with no candidate. None of the three is reported as "no callers"
- **Macro invocations are their own edge kind** — `assert!` and `println!` are expansions, not calls to functions that do not exist
- **Imports, inheritance, type usage and construction** are recorded as edges, not only definitions

Hidden directories (`.git/`, `.vscode/`, etc.) are excluded by default.
To force-index files inside a hidden directory, annotate your `.gitignore`:

```gitignore
# mdkb:index
.generated/**/*.rs
```

Generate semantic embeddings (downloads ~30MB ONNX model on first run):

```bash
mdkb update
```

`mdkb update` lowers its own scheduling priority by `search.embed_nice` (default
15) so a backfill over a large corpus yields to the editor and the hooks running
beside it. Unix only, and one-way — an unprivileged process may lower its own
priority and may not raise it back, which is why only this command does it and
never the daemon. Set it to `0` to leave the priority alone.

### Audits: duplication and hidden coupling

Two audits read the same index. `dup` reports what the repository says twice;
`coupling` reports files that change together in git history with no confidently
resolved `Calls` edge between them. It uses the same callable-kind and
resolution-tier cascade as the call graph, so a coincidental bare name cannot
hide coupling. `Calls` at tiers 1–2 is the only edge that suppresses a pair: a
pair joined solely by `Uses`, `Implements`, `Expands` or `Defines` is still
reported, because those kinds say the two files are related, not that they must
change together.

```bash
mdkb code dup                          # sweep the repository
mdkb code dup --file src/code/parsing  # scope the candidates
mdkb code dup --since HEAD             # review mode: only clusters your change touched
mdkb code dup --semantic               # add the embedding pass (minutes, not seconds)
mdkb code coupling                     # 5+ shared commits over the last year
mdkb code coupling --since 6.months --min-cochanges 3
mdkb graph coupling              # document <-> source pairs; "drifted" = source changed after the doc
mdkb code coupling --ref origin/main   # walk another revision instead of the current branch
mdkb code dup --format json               # findings with their distance, for bucketing
```

`dup` runs two passes. The structural one compares fingerprints, needs no
model, and finishes in seconds. The semantic one embeds every body and is
**off by default**: measured on this repository it took 817 s of an 818 s run
to add 69 of 767 clusters. Turn it on for a single run with `--semantic` or
any `--threshold` override, or standing with `semantic = true` under
`[code.duplication]` in `.mdkb/config.toml`. Over MCP, passing `threshold` to
`search(scope="duplicates")` is the opt-in. A model that will not load
degrades the run to the structural pass rather than failing it.

Read `dup` knowing where its signal is: the report says so itself. After the
headline, a bucket table breaks the clusters down by structural distance
(`0`, `1-3`, `4`, `5`, `at cut`) and the semantic pass (`cosine`) — the
clusters at 0–3 bits are the trustworthy core, the ones at the cut are mostly
false positives. Clusters are ranked bucket-first, so a trustworthy finding
outranks a noisy one regardless of how far it spreads. `--format json` carries
the same `buckets` summary alongside `evidence.hamming` per cluster. See
`CHANGES.md` for the measured distribution.

## CLI Reference

Run `mdkb cheatsheet` for the task-to-command table, and `mdkb <command> --help` for flags. A wrong
command prints one line, `error: <what is wrong>. Run: <command that works>`, and exits 2. Under
`--format json` the same error is `{"error": "...", "run": "..."}` on stderr.

### Search

One command per thing you look for. Unquoted words are one query.

```bash
mdkb search recall latency budget           # docs and memory, two groups, each with its own --limit
mdkb search handler --docs -c guides        # documents only, one collection
mdkb search handler --memory                # memory only; same as `mdkb memory search handler`
mdkb search handler --entry-type decision   # memory entries of one type (implies --memory)
mdkb code search handler -k function        # symbols by name, fuzzy, exact matches first
mdkb code search handler --exact --path src # only symbols named exactly this, under a path prefix
mdkb code search "auth handler" --semantic  # symbols by meaning
mdkb code grep "handler" --path src/        # live source lines
mdkb code grep -e 'first phrase' -e 'second phrase' -i
mdkb code grep "Fork from here" --literals  # indexed AST literal values (JSX text, i18n strings)
```

`search --format json` prints `{"documents": [...], "memory": [...]}`; a group you did not ask for is
an empty list. `code search --format json` prints an array of symbols; `code grep --format json` prints
`{hits, status, coverage, truncated}`. When `search` finds nothing, or the query looks like a code name,
it prints the `code search` command on stderr.

### Collections

```bash
mdkb collection add <name> <path> [--pattern <glob>]
mdkb collection rm <name>
mdkb collection rename <old> <new>
```

### Document Retrieval

```bash
mdkb get <id|path|slug>
mdkb get 42 --lines 10:50
mdkb get "docs/*.md"
```

### Document Evolution

Record that one document replaces or changes another. A document accepts the
same reference forms as `get`.

```bash
mdkb evolve link docs/adr-2.md supersedes docs/adr-1.md --reason "queue moved to SQS"
mdkb evolve link NEW updates  OLD --reason R   # partial change, OLD stays current
mdkb evolve link NEW corrects OLD --reason R   # error fix, OLD stays current
mdkb evolve link NEW extends  OLD --reason R   # added content, OLD stays current
mdkb evolve link NEW retracts OLD --reason R   # withdrawal, OLD becomes retracted
mdkb evolve history docs/adr-1.md           # edges with their #N ids
mdkb evolve current docs/adr-1.md           # follow the chain to the current version
mdkb evolve superseded-by docs/adr-1.md
mdkb evolve unlink 3                        # delete edge #3 from `history` (alias: rm)
```

`supersedes` and `retracts` take the old document out of default search and
recall; `search --include-superseded` brings it back. A cycle is refused.
After `evolve unlink`, the old document is current again unless another
`supersedes` or `retracts` edge still hides it.

### Code Commands

```bash
mdkb update --code            # index source code only (creates .mdkb/code.sqlite)
mdkb update --code --force    # rebuild the code index from scratch
mdkb code search "handler" --kind function
mdkb code calls main
mdkb code callers handle_get
mdkb code impact init --depth 5
```

### Developer Telemetry Profile

Use the developer profile on repositories where mdkb itself is being evaluated.
It enables local per-recall measurements while the shipped default remains off
for end users:

```bash
mdkb setup developer                       # 30-day retention
mdkb setup developer --retention-days 14
mdkb status
mdkb metrics show --period 7
mdkb metrics latency --period 7
mdkb metrics quality --period 7
mdkb metrics export --period 30 --format csv  # raw query events (json, csv, text)
mdkb metrics purge --yes                   # delete every query event
```

Prompt text is never stored. Repeated queries are correlated with HMAC-SHA-256
using a random 256-bit key unique to the repository at
`.mdkb/telemetry.key`; the key is outside Git and owner-readable only on Unix.
Every recorded recall deletes events older than the configured retention window.
`setup developer` preserves unrelated TOML settings and comments and supports
`--dry-run`. Restart the daemon after enabling the profile so its cached
repository configuration is reloaded. This profile does not make prompt recall
always-on: recall is already automatic by default, and the `*` sigil only selects
the lower floor.

The two reports answer different questions:

- `mdkb metrics quality/latency` measures recalls:
  result count, score bands, repeated-query rate, and latency.
- `mdkb status` measures engagement. In the Hooks table, `user_prompt_submit`
  `Calls` is the denominator, `Fired` is successful activation, and `Hit%` is
  the activation rate. A low Hit% indicates that the opt-in instruction may be
  missed; it does not by itself mean retrieval quality is poor.

Score bands are ranking diagnostics, not human relevance labels. A high score
can still be unhelpful, especially when the prompt language differs from the
indexed corpus. The current profile proves activation, performance, result
shape, and repeated use; it does not infer helpfulness without explicit user
feedback.

### Knowledge Graph

Typed edges are extracted during indexing from allowlisted frontmatter keys
(strong) and body `[[wikilinks]]` (soft). Configure via the `[graph]` section.
Repository authors and agents define relationships; MDKB maintains them. A
re-index replaces one document's extracted edges atomically, so removing a link
removes the edge and repeated updates do not duplicate it. Memory edges are
written transactionally with `memory_write` or explicitly with `memory link`.
MDKB never invents a taxonomy or rewrites documents from graph analysis.

#### Why you no longer have to declare `frontmatter_relations`

Frontmatter holds identity, metadata and relations in one map, and a relation
target is any string, or any list of strings — that is the whole rule. In this
node, six keys carry a value of that shape and only two of them are relations:

```yaml
id: person:jane-doe                 # identity
type: person                        # metadata
name: Jane Doe                      # metadata
aliases: ["@janedoe", jane.doe@example.com]
role: Data Scientist (@acme/cloud)
org: ["org:acme"]                   # relation
```

Nothing about the *value* separates them. What separates them is whether the
value names something the index knows, and that is a measurement MDKB can make:
the share of a key's values that resolve to a document, by path or by the
identity that document declares. Free text can never score, so metadata cannot
enter the graph. Measured on a 404-document corpus, 17 relation keys scored
1.0 and 23 metadata keys — `type`, `name`, `date`, `role`, `status`, `github`,
`slug`, `horizon`, `source` and the rest — scored 0.0, with no middle band.

This is why naive auto-detection was the wrong answer and measured detection is
the right one. Guessing from shape alone would have made `type: person` an edge:
one node with degree 29 in a repository with 29 people, outranking every real
entity in `graph hubs`, with `source: slack`, every `date:` and every free-text
`role:` becoming nodes beside it.

`graph.relations` defaults to `"auto"`: the detected keys are unioned with
`frontmatter_relations` on every index, and **your `config.toml` is never
written to**. Derivation re-reads the corpus, so it follows the repository
instead of freezing a snapshot you then maintain by hand.

```bash
mdkb graph relations            # every key with hits, total and score
mdkb graph relations --apply    # write them into the allowlist (semi/manual)
```

Set `relations = "semi"` to keep extracting only what you declared while
SessionStart names, in one line, the keys it is not extracting. Set
`"manual"` to hear nothing.

The stakes for getting this wrong are quiet: a repository writing keys outside
the allowlist gets a partial graph and nothing reports it, because edges that
were never extracted cannot appear in `graph dangling` or `graph hubs`.
Measured on a 62-node operational graph, the four default keys extracted 56
edges; the twelve keys the repository actually wrote took it to 182 over the
same files. Nothing was missing from the documents — the reader was configured
for someone else's vocabulary. That is the failure `auto` removes.

`supersedes`, `updates`, `corrects`, `extends` and `retracts` belong to the
evolution subsystem. They are never derived and config validation rejects them
in the allowlist.

Editing the allowlist by hand still works and no longer needs `--force`: edges
are rebuilt as a pass over the store after indexing, so the change reaches
documents no file touched.

```bash
mdkb graph links project.md                 # outgoing edges (owner, themes, links_to, ...)
mdkb graph links project.md --relation owner # filter by relation
mdkb graph backlinks alice                   # who points at this entity (works on dangling slugs)
mdkb graph neighbors project.md --depth 2    # adjacent entities, undirected
mdkb graph path project.md guide.md          # shortest path between two entities
mdkb graph dangling                          # broken references / missing pages
mdkb graph hubs --relation owner             # central nodes for one relation
```

Use search to discover relevant content; use the graph after finding an entity
to inspect impact, dependencies, ownership, and paths. Graph neighbors also
enrich prompt recall within strict caps. `supersedes` retires old memory in the
same transaction, while `[STALE-DEP]` marks recalled knowledge whose supporting
memory was superseded or refuted. `dangling` and `hubs` are read-only gardening
reports: they identify reorganization work but never mutate the repository.

**[docs/graph.md](docs/graph.md)** — how edges are created, how references
resolve, what each query is for, and when to reach for the graph instead of
search.

**[docs/cross-folder-flows.html](docs/cross-folder-flows.html)** — every
cross-folder flow in one page: how a store is chosen for a working directory,
how a directory that merely holds repositories is served rather than refused,
how collections scope folders inside one store, and how cross-repo search fans
out and states its coverage.

### Daemon Control

`mdkb status|stop|restart` and `~/.mdkb/daemon.toml`:
[docs/daemon.md](docs/daemon.md).

### Cross-repository search

One daemon answers about every repository it knows. The map of known roots
lives in `repos.json`, is seeded from `[[repos]]` in `daemon.toml`, is extended
by every store the daemon opens, and survives a restart. `mdkb status`
asks the running daemon for that list over its socket, so it answers at once
and never walks the disk; with no daemon running it says so and lists nothing.

Unpinned roots not opened for more than 30 days leave this map, not the disk,
whether the directory is present, gone, or no longer holds a store. Set
`repo_expiry_days` in `daemon.toml` to another number of days, or `0` to turn
expiry off. Explicit `[[repos]]` entries and hand-written repo scopes do not
expire; unreadable stores stay on the map. Expiry runs at map load and when
the daemon lists known roots. The limit is measured from the last successful
access, not from the first failed probe; startup also drops absent roots
immediately. Opening a forgotten or moved store records its current path again.
Activity is persisted on the first successful access per UTC day, including
access to an already-open handle; later accesses that day do not rewrite the
file. Thus activity has less than one day of precision. Existing entries without
activity dates receive a one-time 30-day grace period (or the configured limit).
`mdkb repos list` and the MCP `repos` tool include `opened@YYYY-MM-DD`.
CLI JSON and daemon RPC repo rows include `last_opened_at` (UTC Unix seconds,
null when no activity is known). The RPC keeps its existing `roots` list and
adds `rows` with the same metadata. Listings read activity outside the store-row
cache so another process's successful open is visible without a cache delay.
Map format v2 keeps the existing root/scope fields: old binaries read its entries
but leave the newer file untouched.

The MCP `root` parameter says which repositories a call means:

| `root` | Means |
| --- | --- |
| omitted | the workspace the client declared, and every store nested beneath it |
| `/abs/path` | that repository |
| `mdkb` | the known root with that last path component; an ambiguous name is refused by naming the candidates |
| `a,b` | those repositories |
| `*` | every known repository — accepted by `search` only |

A `root`-less call means the workspace and the stores under it for `search`,
which fans out. A tool that reads or writes one repository cannot use a set, so
it takes the declared workspace itself when that path is a store — the stores
nested under it answer only to `search` or to an explicit `root`, so a
`memory_write` never lands in a sub-store nobody named. A workspace that
anchors no store of its own, such as a directory that merely holds
repositories, names no single repository either: the call is refused with the
count and a sample of the paths, because choosing one of them is the caller's
decision.

A client that declares no roots, or answers `roots/list` with an empty list,
has the directory `mdkb mcp` was launched in as its workspace. Through the
daemon, the proxy passes that directory in the `initialize` `_meta` key
`dev.mdkb/launchDir`. Roots that the client declares later replace it.

`*` is search-only on purpose: fanning out a read is meaningful, fanning out a
write is not. A fan-out always states its coverage — what it read, out of what
is known, and what it skipped and why — because a repository that could not be
opened is not an empty repository. `max_active_repos` in `daemon.toml`
(default 5) bounds how many stores are held open at once.

Nested discovery prunes Git/store internals, `target`, `node_modules`, `.tmp`,
`build`, `dist`, `coverage`, `__pycache__`, directories ending in `__wt`, local
ignore rules, and configured ignored paths. Explicit known roots below a pruned
ancestor remain reachable and are walked independently. Discovery does not
follow directory symlinks. Register or explicitly name a repository under a
pruned generated/worktree tree rather than expecting an ancestor scan to find it.
A repository under a configured ignored path (`ignore = ["~/Gits/.tmp"]` in
`daemon.toml`) is served while it is open but is never recorded in the
registry, so scratch repositories leave no `repos list` row.

The daemon caches discovery per covered root set and coalesces simultaneous
misses, so repeated clients do not repeat the same walk. A repository the daemon
opens is known immediately. `discovery_cache_secs` in `daemon.toml` (default 60,
`0` disables this cache) bounds discovery of a store created by another process.
Repository listing rows also reuse unchanged filesystem signatures for at most
60 seconds, avoiding repeated database opens and Git subprocesses. Database/WAL
or Git metadata changes invalidate those rows; this separate row cache is not
controlled by `discovery_cache_secs`. Listings remain read-only and do not
migrate stores.

### Memory

```bash
mdkb memory add auth-patterns -t "OAuth2 PKCE Flow" -T topic --tags auth,security \
  -c "Always use PKCE for public clients..."
mdkb memory add pay-bill -t "Pay electricity bill" -T reminder --due-in 86400 \
  -c "Monthly utility payment"
mdkb memory add scratch-note -t "Scratch" -T topic -c "..." --ttl 3600   # expires after one hour
mdkb memory list
mdkb memory rm scratch-note   # also deletes .mdkb/memory/entries/scratch-note.md
mdkb memory search "authentication"   # same as `mdkb search "authentication" --memory`
mdkb memory history auth-patterns
mdkb memory curate-priors <cluster-id> <cluster-id>...  # merge reviewed prior clusters

# Which stored entries deserve a fresh look. Selects from signals the store
# already holds and decides nothing; --dry-run does not even stamp them.
mdkb memory audit
mdkb memory audit --format json

# Export all entries to .mdkb/memory/entries/ (one .md file per entry)
mdkb memory export
mdkb memory export --dir ./memories --include-expired --overwrite

# Import from a markdown folder (auto-detected) or legacy JSON file
mdkb memory import .mdkb/memory/entries --skip-duplicates
mdkb memory import entries.json --dry-run --skip-duplicates
```

#### Triggered rules

`memory add --trigger '{"tool":"Bash","command_contains":"cargo"}'` makes the
hooks inject an entry where it applies, once per session. Selectors and rules:
[docs/hooks.md](docs/hooks.md#triggered-memory-rules).

#### Team sync (git)

`mdkb init` keeps the SQLite indexes and machine-local state ignored while
allowing `.mdkb/memory/entries/*.md` into Git. Memory writes update that durable
projection, and `mdkb memory sync` reconciles changes arriving from a pull:

```bash
# Reconcile and commit the tracked projection
mdkb memory sync
git add .mdkb/.gitignore .mdkb/memory/entries/
git commit -m "chore(memory): sync team knowledge"

# Teammate, after pulling:
mdkb memory sync
```

Automate both ends with git hooks so nobody has to remember the manual steps:

```bash
# .git/hooks/pre-commit — reconcile before every commit
#!/bin/sh
mdkb memory sync
git add .mdkb/memory/entries/

# .git/hooks/post-merge and post-checkout — pick up teammates' entries after a pull
#!/bin/sh
mdkb memory sync
```

Only `entries/*.md` is meant for version control. `index.json` and `archive/`
under `.mdkb/memory/` are regenerable caches — never commit those. Derived
counters (`access_count`, `last_accessed`, `confirmations`) reset to zero on
import; they track local usage, not authored knowledge, so they don't need
to round-trip.

### Retrieval eval

```bash
# recall@5 / MRR of memory search over a held-out fixture, one line per mode
# (bm25, embedding, hybrid); model modes are skipped when the ONNX model is not cached
mdkb eval recall
mdkb eval judge
mdkb eval recall --mode hybrid --min-recall 0.9   # exit 1 below the floor
```

Baseline numbers, the fixture authoring rule and what CI enforces: [docs/retrieval-eval.md](docs/retrieval-eval.md).

For a full local acceptance run, use `bash scripts/local-e2e.sh` (Rust toolchain,
Python 3, and network access for the first ONNX model download). The workflow
runs the regular test suite, normally ignored model-backed tests, and retrieval
quality checks. It fails if the model is unavailable instead of treating a
skipped vector eval as a pass. `tests/e2e_local_workflow.rs` also verifies that
CLI updates refresh document and code search and delete obsolete vectors.


The [recall-options experiment](docs/recall-options-eval.md#mac-prompt-path-cost-2026-10-21)
separates ungated retrieval from actual injected recall and records native Mac
pipeline latency/RSS. Its configurable-embedder gate failed: e5-small did not
show a significant paired Italian injection-recall gain and exceeded the 700 ms
p95 limit. MiniLM remains the retriever; this experiment adds no model-selection
configuration.

### Stats

`mdkb status` is the one-page diagnostic dashboard. It replaces `mdkb stats`, `mdkb code info`, `mdkb daemon status` and `mdkb metrics status`; those names were removed and fail with the command to run instead. Every line that is not healthy ends with the command that fixes it.

```bash
# Unified ASCII diagnostic dashboard
mdkb status

# Machine-readable JSON output (safe for pipes and scripts)
mdkb status --format json

# Plain text (no ANSI color, no Unicode box-drawing)
mdkb status --no-color
```

The report is stacked: problems (from `mdkb doctor`, each with its fix) → header (repo, version, db size, last update) → index health → collections → memory (by entry type, reminders DUE / upcoming 7d) → code (by language, top files by tokens) → sessions (totals, top tools) → hooks (invocations, hit rate, latency, prior mining, registration drift) → daemon (running, pid, uptime, repos held) → developer telemetry (enabled, retention, stored events). Output auto-detects whether stdout is a TTY; `--format json` prints one object: every key of the former `stats` report at the same path, plus `daemon` and `telemetry`. Outside a repository it prints only `daemon`, `error` and `run`.

#### Sessions

The sessions row comes from Claude Code session JSONL files under
`~/.claude/projects`, indexed per project for token usage and tool-call counts:

```bash
mdkb update --sessions
mdkb update --sessions --sessions-path /path/to/sessions --project-root /path/to/project
```

The same data backs the `usage` MCP tool: `usage(session_only=true)` for the
current session, `usage(session_only=false)` for lifetime aggregates.

## Configuration

Configuration lives in `.mdkb/config.toml`:

```toml
[indexing]
# When true, the doc/collection walker honors .gitignore.
# When false (default), it reads .mdkbignore instead.
respect_gitignore = false

[code.indexing]
# When true (default), the code walker honors .gitignore.
# When false, it reads .mdkbignore instead.
respect_gitignore = true

[mcp]
max_response_tokens = 50000
max_document_tokens = 10000

[search]
# Scheduling priority `mdkb update` gives up while it works. 0 disables it.
embed_nice = 15

[graph]
# How the extracted relation-key set is decided:
#   auto   — derive it from the corpus on every run, unioned with the allowlist
#   semi   — allowlist only, and report what derivation found
#   manual — allowlist only, and report nothing
relations = "auto"
# Frontmatter keys that declare what a document IS, not what it points at.
identity_keys = ["id", "aliases"]
```

`mdkb init` writes every setting with its default, commented out. A key mdkb does not read is ignored on load; `mdkb update` warns and names it by its dotted path. Keys not covered here: [docs/configuration.md](docs/configuration.md).

### Daemon configuration (`~/.mdkb/daemon.toml`)

Machine-wide daemon settings (whitelist, open-store limit, discovery,
expiry, scopes, telemetry): [docs/daemon.md](docs/daemon.md#daemon-configuration-mdkbdaemontoml).

### Controlling what gets indexed

Both the document walker (`mdkb update`) and the code walker (`mdkb update --code`) share a unified ignore system:

| Mode                       | Files honored                                  | Use when                                                               |
| -------------------------- | ----------------------------------------------- | ---------------------------------------------------------------------- |
| `respect_gitignore = true` | `.gitignore` (+ `# mdkb:index` force-include)  | Your ignore rules are already correct for indexing.                    |
| `respect_gitignore = false`| `.mdkbignore` only                              | You want to index content that `.gitignore` excludes (e.g. `stories/`, generated sources), or you need a different ignore scope from git. |

**Defaults:**
- Code indexing: `respect_gitignore = true` — source trees usually want `.gitignore` honored (skip `target/`, `node_modules/`, etc.).
- Document indexing: `respect_gitignore = false` — project knowledge often lives in gitignored folders (plans, stories, drafts).

**`# mdkb:index` annotation** (only active when `respect_gitignore = true`):

Force-include a gitignored path by prefixing it with a `# mdkb:index` comment line in `.gitignore`:

```gitignore
# mdkb:index
generated/
# mdkb:index
docs/api/*.md
```

Blank lines between the annotation and the pattern are tolerated. The annotation is case-insensitive.

**`.mdkbignore`** (only active when `respect_gitignore = false`):

Uses the same syntax as `.gitignore`, including `!pattern` for re-inclusion. Place one at the repo root.

### Background indexing

Ordinary watcher edits index only delivered document paths. Vanished files or
subtrees delete stored rows by path prefix, without discovering unrelated files.
Existing-directory and relevant ignore-policy events still reconcile membership.
Admission applies collection globs and Git/ignore-file rules, including common
Git excludes in linked worktrees. It also applies a shared exclusion union of
code patterns, document defaults and `.tmp` to all routes: custom code exclusions
can therefore suppress document updates, and force-included documents below
excluded directories need a manual `mdkb update`. Build, Git and database churn
is rejected before queue admission. Failed document batches retain their paths
and retry after a 30-second cooldown; targeted edits do not wait for an unrelated
full-recovery cooldown. Pending paths and overflow recovery are bounded per repository. See
[watcher recovery and troubleshooting](docs/hooks.md#edited-files-not-reindexing).

## Storage

### Older-store migration

Normal CLI access to an older store can announce and perform a schema migration;
strict read-only access and repository listings do not migrate it. Candidate-bearing
pre-v27 stores now receive the prior misfire column before reclustering, avoiding
`no such column: misfired_count` during an upgrade. This corrects migration order,
not the current schema version. No manual column edit or index deletion is needed
for that defect. Use `mdkb repos refresh --only outdated` for a deliberate upgrade
of known older stores with verified backups.

To remove repositories that no longer exist from the registry, run
`mdkb repos prune --dry-run`, then `mdkb repos prune [PATH...]`. The running
daemon removes only roots whose directory is gone (Gone) or whose `.mdkb` is
missing, empty or holds only lock files (NoStore). With no PATH it removes every such root and
skips all others without a mention. With PATHs (as `mdkb repos list` prints
them), healthy, unreadable and unknown paths are refused and reported, the
removable paths of the same selection are still removed,
and the exit status is non-zero; `--format json` reports `removed` and `refused`.
Nothing but the registry entry is removed. With no daemon, or one that predates
the command, nothing changes; after a timeout, check `mdkb repos list` before
retrying.

Project state stays local in `.mdkb/`:

```
.mdkb/
├── config.toml
├── index.sqlite      # FTS5 + document metadata
├── code.sqlite       # Source code symbols + call graph
└── memory/           # Memory entries (markdown mirror + index.json cache)
```

The embedding model (AllMiniLML6V2, ~30MB ONNX, English; Granite107M for multilingual stores, see the `[embedding]` section above) is downloaded on first use and cached in the platform's user cache directory.

`MDKB_NAMESPACE=<name>` points a process at `.mdkb/namespaces/<name>/` instead:
its own index, memory projection and locks, invisible to `memory list`, search
and the SessionStart warmup of the default store, and never committed. A process
under a test runner (`node --test`, vitest, jest, pytest) gets the `test`
namespace without asking, so a consumer's test suite cannot pollute the store
its sessions warm up from. `MDKB_NAMESPACE=default` opts back out. Namespaced
processes never use the daemon.

Keep `.mdkb/*` ignored at the repository root, then re-include
`.mdkb/.gitignore` and `.mdkb/memory/`. The generated store-level ignore file
allows only `memory/entries/*.md` to be tracked; indexes and machine-local state
remain ignored. See [Team sync (git)](#team-sync-git).

## Community & support

Join [TUICommander & Co on Discord](https://discord.gg/4DQ7Ah6hSh). In the
**mdkb** category, use **#support** for questions and **#ideas** for suggestions.
The server is checked once a day. Report reproducible bugs through
[GitHub issues](https://github.com/sstraus/mdkb/issues).

## License

[Apache License 2.0](LICENSE) — Copyright 2026 Stefano Straus. See [NOTICE](NOTICE).

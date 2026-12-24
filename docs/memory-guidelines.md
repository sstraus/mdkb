# mdkb Memory Guidelines

Guidelines for AI assistants on when and how to use the mdkb memory system for knowledge persistence.

## When to Write Memories

Use `memory_write` in these scenarios:

### 1. After Solving a Problem (type: `problem`)

**Trigger**: You just fixed a bug, resolved an error, or solved a technical challenge.

**Title format**: Describe the **symptom**, not the solution.
- Good: "Null email panic in notifications"
- Bad: "Fixed null check in send_email()"

**Content structure**:
```markdown
## Symptoms
What was observed (error message, behavior)

## Investigation
Steps taken to diagnose

## Root Cause
Why it happened

## Solution
What fixed it (with code snippets)

## Prevention
How to avoid in future
```

**Example**:
```
memory_write(
  id: "bug-null-email-panic",
  title: "Null email panic in notifications",
  entry_type: "problem",
  tags: ["bug", "notifications", "null-safety"],
  content: "## Symptoms\nPanic at send_email() when user has no email...\n\n## Root Cause\n..."
)
```

### 2. After Making an Architectural Decision (type: `decision`)

**Trigger**: You evaluated options and chose an approach with trade-offs.

**Title format**: Describe the **choice made**, not the winner.
- Good: "sqlx vs diesel for database access"
- Bad: "We're using sqlx"

**Content structure**:
```markdown
## Context
Why this decision was needed

## Options Considered
1. Option A - pros/cons
2. Option B - pros/cons

## Decision
What was chosen and why

## Consequences
Trade-offs accepted, future implications
```

**Example**:
```
memory_write(
  id: "decision-sqlx-vs-diesel",
  title: "sqlx vs diesel for database access",
  entry_type: "decision",
  tags: ["database", "architecture", "rust"],
  content: "## Context\nNeed async database access for MCP server...\n\n## Decision\nChose sqlx because..."
)
```

### 3. After Learning a Pattern or Concept (type: `topic`)

**Trigger**: You understood something complex that will be useful again.

**Title format**: Name the **concept or pattern**.
- Good: "Error handling patterns in this codebase"
- Bad: "How we handle errors"

**Content structure**:
```markdown
## Overview
What this pattern/concept is

## Implementation
How it works in this codebase (with examples)

## When to Use
Appropriate scenarios

## Related
Links to docs, other memories
```

**Example**:
```
memory_write(
  id: "topic-error-handling-patterns",
  title: "Error handling patterns in this codebase",
  entry_type: "topic",
  tags: ["patterns", "error-handling", "rust"],
  content: "## Overview\nThis codebase uses thiserror with...\n\n## Implementation\n..."
)
```

## Title Conventions

- **Maximum 50 characters** (enforced)
- Write like a **newspaper headline** - informative but not spoiling
- Focus on **what** (symptom, choice, concept), not **how** (solution)
- Use **lowercase with hyphens** for IDs: `auth-oauth2-pkce`, `bug-null-email`

## Decision Tree: Should I Write This?

```
Did you just...
├─ Fix a bug or error?
│  └─ YES → Write as "problem"
├─ Make a choice between options?
│  └─ YES → Write as "decision"
├─ Learn something complex about this codebase?
│  └─ YES → Write as "topic"
└─ Complete routine work?
   └─ NO → Don't write
```

**Don't write memories for**:
- Trivial fixes (typos, obvious bugs)
- Routine operations (running tests, formatting)
- Information already in docs/README
- Temporary debugging notes

## When to Update vs Create New

**Update existing** (`memory_write` with same ID):
- Adding detail to existing entry
- Correcting information
- Entry is still fundamentally about the same thing

**Create new with supersedes**:
- Complete rethink of the topic
- Previous approach was wrong, not just incomplete
- Significantly different solution

To supersede, use a new ID and update the old entry's status:
1. Create new entry with comprehensive content
2. Old entry can be archived via `mdkb memory prune`

## Tags Best Practices

Use 2-5 tags per entry:

- **Domain tags**: `auth`, `database`, `api`, `ui`
- **Type tags**: `bug`, `performance`, `security`
- **Technology tags**: `rust`, `sqlite`, `tokio`
- **Severity tags**: `critical`, `minor` (for problems)

## Source Types

Control how much weight a memory entry gets in confidence scoring:

| Source Type | Multiplier | When to Use |
|-------------|-----------|-------------|
| `official_docs` | 1.0 | Verified documentation, official sources |
| `user_statement` | 0.85 | Human-stated facts (default) |
| `auto_extracted` | 0.70 | Automated capture from worklogs, CI, tooling |
| `inference` | 0.65 | AI-inferred knowledge, uncertain conclusions |

Set via the `source_type` parameter on `memory_write`.

## Revision History

Manual entries (`user_statement`, `official_docs`) automatically track up to 3 revision diffs. Automated entries (`auto_extracted`, `inference`) do not track revisions.

When viewing an entry with `get(id)`, the output includes a history line if revisions exist:
```
History: 2 revisions (2026-03-15, 2026-03-20)
```

To view the actual diffs, use `get(id, format="history")`. This returns compact unified diffs — use it to understand how knowledge evolved over time.

CLI equivalent: `mdkb memory history <id>`

## TTL (Time-to-Live)

Memory entries can auto-expire. Pass `ttl` (in seconds) to `memory_write` or `memory_write_batch`:

```
memory_write(
  id: "investigation-flaky-test-ci",
  title: "Flaky test investigation notes",
  entry_type: "topic",
  content: "...",
  ttl: 604800  // 7 days
)
```

**Behavior:**
- Expired entries are **filtered out** of `memory_list`, `search(scope="memory")`, and the warmup index.
- Expired entries **remain accessible** via `get(id)` — the output is prefixed with `[EXPIRED]` so you can inspect or renew them.
- Expiry is **soft**: the row remains stored; `mdkb memory prune` can archive it. `memory_write` on the same `id` without `ttl` renews it as permanent; with a new `ttl` resets the expiry window.
- `prune` archives expired entries, plus reminders, priors and handoffs unread for `--days`. Topics, problems and decisions are never archived for age: `search` records no access, so absence of one is not a signal.

**When to use TTL:**
- Short-lived investigation notes (flaky test runs, one-off debugging context)
- Time-boxed decisions ("use workaround X until library Y ships v2.0")
- Session or sprint-scoped context that shouldn't pollute long-term memory

**When NOT to use TTL:**
- Architectural decisions — these belong in permanent memory
- Solved problems worth preserving — no TTL
- If in doubt, omit `ttl`; durable topics, problems, and decisions remain active
  until explicitly superseded, refuted, or expired

## Memory Search vs Memory Index

- **Warmup index**: Up to 10 project-affine entries, bounded by an approximate
  300-token budget and a confidence floor. Due reminders and the newest handoff
  have dedicated slots instead of competing with durable knowledge.
- **Search** (`search(query, scope="memory")`): Hybrid BM25+vector search for
  specific entries. Every surface runs the same engine; admission is decided
  absolutely, before ranking, by `search.memory.min_recall_cosine` plus a strong
  lexical match (story 083), so confidence only orders what was admitted.
- **Confidence**: Topics, problems, and decisions do not decay with age; their
  truth changes through TTL, supersession, or refutation. Reminders, priors, and
  handoffs are lifecycle records, so their confidence does decay over time.
- **Refutation**: `memory confirm <id> --outcome refuted` counts against the
  entry three times as heavily as a confirmation counts for it, and it does not
  cancel a confirmation that really happened. Until the entry is reconfirmed it
  is not injected at all — not in warmup, not in recall — however high its
  confidence still is. An explicit `search` still returns it, because the point
  of recording a dispute is that the next reader sees it.
- **Relations**: Active one-hop memory neighbors can expand recall, while a
  superseded or net-refuted dependency marks the entry `[STALE-DEP]` without
  mutating stored confidence.

The warmup index auto-loads at session start. Use `get(id)` to retrieve full content.

## Integration with Claude Code

Add to your project's `CLAUDE.md`:

```markdown
## Memory Persistence

This project uses mdkb for memory persistence. At session start, you'll receive a memory index.

- Use `get(id)` to retrieve full content
- Use `memory_write(...)` after solving problems, making decisions, or learning patterns
- Follow memory guidelines in docs/memory-guidelines.md
```

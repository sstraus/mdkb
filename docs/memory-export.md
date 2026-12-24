# Memory Export & Import

Export memory entries to markdown files and re-import them — useful for backups, version control, migration, or hand-editing entries.

## Export

```bash
# Export all entries to .mdkb/memory/entries/ (default)
mdkb memory export

# Custom output directory
mdkb memory export --dir ./memories

# Include expired entries (omitted by default)
mdkb memory export --include-expired

# Overwrite existing files
mdkb memory export --overwrite

# Preview without writing
mdkb memory export --dry-run
```

Each entry is written as a separate `.md` file named `<id>.md` with YAML frontmatter:

```markdown
---
id: auth-patterns
title: OAuth2 PKCE Flow
entry_type: topic
tags: [auth, security]
source_type: user_statement
status: active
created_at: 1775037600
updated_at: 1775037600
---

Always use PKCE for public clients...
```

Optional frontmatter fields: `triggers`, `source_path`, `superseded_by`, and
`due_at`. Timestamps are Unix seconds.

The projection contains authored knowledge, not the full database state. It
does not write confidence, TTL/expiry, access counters, confirmations, or
refutations. These are machine-local lifecycle and usage data. Legacy counter
fields can still be read, but a normal directory import resets them.

## Import

```bash
# Import from a directory of .md files (auto-detected)
mdkb memory import .mdkb/memory/entries

# Skip entries that already exist
mdkb memory import .mdkb/memory/entries --skip-duplicates

# Preview without writing
mdkb memory import .mdkb/memory/entries --dry-run

# Legacy: import from a JSON batch file
mdkb memory import entries.json
```

Auto-detection: if the path argument is a directory, all `*.md` files are scanned; if it's a file, it is treated as legacy JSON batch format.

## Round-Trip

Export followed by import recreates entry text and metadata, not usage history:

```bash
mdkb memory export --dir /tmp/backup
# ... modify or migrate ...
mdkb memory import /tmp/backup --skip-duplicates
```

Fields preserved: `id`, `title`, `entry_type`, `tags`, `source_type`, `status`,
`created_at`, `updated_at`, `source_path`, `superseded_by`, `due_at`, and the
entry body.

A normal directory import clears triggers, access counters, and confirmation
history. TTL/expiry and refutation history are not exported. For team edits
to the tracked projection, use `mdkb memory sync`; it reconciles authored
changes while keeping this machine's lifecycle and counters.

## Use Cases

- **Version control** — commit `.mdkb/memory/entries/` to track knowledge over time
- **Hand-editing** — edit the tracked `.md` files, then run `mdkb memory sync`
- **Migration** — move entries between projects or machines
- **Backup** — snapshot before `mdkb memory rm` operations

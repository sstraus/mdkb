# Portable project snapshots

Use a snapshot to give an ephemeral worker the document index and memory for
one project. The worker does not need the original root or a running daemon.
A snapshot is a versioned JSON file. It uses the existing collection, document,
and memory models, not a second database format.

## Export and relocate

```sh
# In the project's archive checkout:
mdkb snapshot export project.json

# Import into an existing worker repository directory, even without .mdkb/:
mdkb snapshot import project.json --root /work/project

# Search the imported index without re-reading the original source files:
mdkb search "deployment decisions" --root /work/project
```

Full-text search on the relocated root works immediately after import, even
before source files are present. For semantic search, rebuild machine-local
vectors at that root with `mdkb update --reembed --root /work/project` if needed.

The file argument is relative to the invocation directory, including when
`--root` selects another directory. Export creates a new file and refuses to
overwrite an existing archive. Copy or remove the old file explicitly before
exporting to the same name again.

Collection base paths and document paths in the file are relative to the
project root and collection, respectively. Import binds collection bases to the
new root. Memory source paths within the root become root-relative; source
paths outside the root are omitted. Import does not copy or write source files.
Document bodies, titles, metadata, status, timestamps, and memory text remain
searchable from the index. Arbitrary paths quoted inside text or metadata are
not rewritten.

## Worker handback

```sh
# In the worker checkout, after adding knowledge or updating its index:
mdkb snapshot export handback.json

# At the archive root, after copying handback.json back:
mdkb snapshot import handback.json --merge
```

Without `--merge`, import requires an index with no documents or memory.
With `--merge`, import is additive: a missing record in the incoming file never
deletes an archive record. All database changes in an import commit together.
Malformed files, unsupported versions, absolute paths and parent traversal are
rejected before records are changed. Writes use the normal daemon mutation
route and writer admission; `MDKB_NO_DAEMON=1` retains its existing meaning.

### Conflict rule

- A document is identified by its collection and relative path. Compare
  `file_modified_at`, not the time it was indexed on the worker.
- A memory entry is identified by its id. Compare `updated_at`.
- **The newer entry wins by timestamp. Both versions are kept on equal time**
  when their authored content or metadata differs. Equal-time identical records
  are not duplicated. Memory access and belief counters do not create conflicts.
- For an equal-time conflict, the archive keeps its original key. The incoming
  version receives a deterministic `-snapshot-<digest>` suffix. A memory id is
  shortened if necessary to remain within the existing id length limit.
  A document conflict path is an indexed archive identity, not a new source file.
  Reimporting the same handback does not create another copy.
- A collection name with a different base directory is refused rather than
  silently moving the archive's existing documents. Rename that collection
  before merging. Existing collection metadata with a later timestamp is kept.

The CLI reports `collections`, `documents`, `memory` and `conflicts` counts.
Import counts records written, not the total archive size. Use `--format json`
for the same four named numeric fields, or `--format csv` for a header and row.

## Scope

Snapshots transfer root-local file-backed document collections, indexed bodies
and memory entries, including expired memory. Other owners' external ingest
collections and collections outside the root (such as home-directory sessions)
are excluded. The format is a knowledge interchange, not a complete `.mdkb/`
backup: it does not transfer configuration, daemon state, telemetry, document
or memory relationship tables, revision history, embedding vectors, or the
separate source-code index. A cloned worker can rebuild source-code intelligence
with `mdkb update --code`; embeddings can be rebuilt with `mdkb update --reembed`.
Snapshot search works immediately through the imported full-text index.

Do not run an ordinary document refresh against an empty worker filesystem:
normal indexing treats missing source files as deletions. Give the worker its
repository checkout as well as the snapshot if it needs to refresh the index.

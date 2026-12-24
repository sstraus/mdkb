//! Watcher inference never borrows the repository connection. Missing rows in
//! `embeddings` are the work list, including after an interrupted pass.
use crate::config::Config;
use crate::core::{Context, run_mutation};
use crate::error::{Error, Result};
use crate::store::{chunks, mutation_lock, vectors};
use tokio::sync::Mutex;

struct Input {
    id: i64,
    hash: String,
    body: String,
    path: String,
}

// Keyset pagination bounds the snapshot and prevents an obsolete row from
// being retried forever while the same flush is still running.
fn pending(ctx: &Context, after: i64, sessions: bool) -> Result<Vec<Input>> {
    let mut stmt = ctx.conn.prepare(
        "SELECT d.id, d.hash, c.body, d.relative_path FROM documents d JOIN content c ON c.hash=d.hash
         WHERE d.id > ?1 AND (?2 OR d.collection != ?3)
         AND NOT EXISTS (SELECT 1 FROM embeddings e WHERE e.document_id=d.id)
         ORDER BY d.id LIMIT 64",
    )?;
    let rows = stmt.query_map(
        rusqlite::params![after, sessions, crate::domain::COLLECTION_CLAUDE_SESSIONS],
        |row| {
            Ok(Input {
                id: row.get(0)?,
                hash: row.get(1)?,
                body: row.get(2)?,
                path: row.get(3)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

struct Encoded {
    id: i64,
    hash: String,
    chunks: Vec<chunks::Chunk>,
    values: Vec<Vec<f32>>,
}

fn encode(inputs: Vec<Input>, config: &Config, dir: &std::path::Path) -> Result<Vec<Encoded>> {
    let service = crate::llm::service_for(config.embedding.model, false)?;
    let mut singles = Vec::new();
    let mut encoded = Vec::new();
    for input in inputs {
        let chunks = chunks::split(&input.body, &config.chunking);
        if chunks.len() <= 1 {
            singles.push(input);
            continue;
        }
        let start = std::time::Instant::now();
        let texts: Vec<_> = chunks.iter().map(|chunk| chunk.content.as_str()).collect();
        let values = match service.embed_documents(&texts) {
            Ok(values) => values,
            Err(error) => {
                tracing::warn!(%error, "watcher chunk inference failed");
                continue;
            }
        };
        let elapsed = start.elapsed().as_millis() as u64;
        if elapsed > super::ops::EMBED_SLOW_MS {
            super::ops::log_slow_embed(dir, &input.path, elapsed);
        }
        encoded.push(Encoded {
            id: input.id,
            hash: input.hash,
            chunks,
            values,
        });
    }
    let texts: Vec<_> = singles.iter().map(|input| input.body.as_str()).collect();
    let values = match service.embed_documents(&texts) {
        Ok(values) => values,
        Err(error) => {
            tracing::warn!(%error, "watcher batch inference failed");
            return Ok(encoded);
        }
    };
    if values.len() != singles.len() {
        return Err(Error::other("Incomplete watcher embedding batch"));
    }
    encoded.extend(
        singles
            .into_iter()
            .zip(values)
            .map(|(input, value)| Encoded {
                id: input.id,
                hash: input.hash,
                chunks: Vec::new(),
                values: vec![value],
            }),
    );
    Ok(encoded)
}

fn publish(
    ctx: &Context,
    generation: u64,
    config: &Config,
    batch: &[Encoded],
) -> Result<Option<usize>> {
    if ctx.generation != generation {
        return Ok(None);
    }
    let _mutation = mutation_lock::acquire(&ctx.db_path, "watcher vectors")?;
    let live = Config::load_for_repo(&ctx.config_path)?;
    if !live.search.auto_embed_docs
        || live.embedding.model != config.embedding.model
        || live.chunking != config.chunking
        || live.search.auto_embed_sessions != config.search.auto_embed_sessions
    {
        return Ok(None);
    }
    let model = config.embedding.model.identity();
    vectors::require_model(&ctx.conn, model, false)?;
    let mut current = ctx.conn.prepare(
        "SELECT EXISTS(SELECT 1 FROM documents d WHERE d.id=?1 AND d.hash=?2
         AND (?3 OR d.collection != ?4)
         AND NOT EXISTS (SELECT 1 FROM embeddings e WHERE e.document_id=d.id))",
    )?;
    let mut count = 0;
    for doc in batch {
        let valid: bool = current.query_row(
            rusqlite::params![
                doc.id,
                doc.hash,
                live.search.auto_embed_sessions,
                crate::domain::COLLECTION_CLAUDE_SESSIONS
            ],
            |row| row.get(0),
        )?;
        if !valid {
            continue;
        }
        if doc.chunks.is_empty() {
            vectors::store_embedding(&ctx.conn, doc.id, &doc.values[0], model)?;
        } else {
            vectors::store_chunk_embeddings(&ctx.conn, doc.id, &doc.chunks, &doc.values, model)?;
        }
        count += doc.values.len();
    }
    Ok(Some(count))
}

pub(crate) fn backfill(slot: &Mutex<Option<Context>>, generation: u64) -> Result<usize> {
    let mut total = 0;
    let mut after = 0;
    loop {
        let (config, inputs, dir) = {
            let guard = slot.blocking_lock();
            let Some(ctx) = guard.as_ref().filter(|ctx| ctx.generation == generation) else {
                break;
            };
            let config = Config::load_for_repo(&ctx.config_path)?;
            if !config.search.auto_embed_docs {
                break;
            }
            let inputs = pending(ctx, after, config.search.auto_embed_sessions)?;
            if inputs.is_empty() {
                break;
            }
            vectors::require_model(&ctx.conn, config.embedding.model.identity(), false)?;
            (config, inputs, ctx.db_path.parent().unwrap().to_owned())
        };
        after = inputs.last().unwrap().id;
        let batch = encode(inputs, &config, &dir)?;
        if batch.is_empty() {
            continue;
        }
        let Some(count) = run_mutation(slot, "watcher vectors", |ctx| {
            publish(ctx, generation, &config, &batch)
        })
        .transpose()?
        .flatten() else {
            break;
        };
        total += count;
    }
    Ok(total)
}

#[cfg(test)]
mod tests;

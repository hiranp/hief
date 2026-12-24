//! Code indexing: AST-aware chunking, file walking, and FTS5 search.

pub mod chunker;
pub mod memory;
pub mod search;
pub mod structural;
pub mod vectors;
pub mod walker;

pub use crate::router::route_query;

use std::collections::HashMap;
use std::path::Path;
use tracing::{debug, info};

use crate::config::IndexConfig;
use crate::db::Database;
use crate::errors::Result;

use schemars::JsonSchema;

use self::chunker::{Chunk, Chunker};
use self::search::{SearchQuery, SearchResult};
use self::walker::{FileEntry, FileWalker};

/// Statistics about the current index state.
#[derive(Debug, Clone, serde::Serialize, JsonSchema)]
pub struct IndexStats {
    pub total_files: usize,
    pub total_chunks: usize,
    pub languages: HashMap<String, usize>,
    pub last_indexed: Option<i64>,
    pub db_size_bytes: u64,
}

/// Result of an incremental index build.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BuildReport {
    pub files_new: usize,
    pub files_updated: usize,
    pub files_removed: usize,
    pub total_chunks: usize,
    pub duration_ms: u64,
}

/// Build or update the code index incrementally.
///
/// Every reader of the index calls this first, so it is cheap when nothing
/// changed and safe to run concurrently, both within and across processes.
pub async fn build(
    db: &Database,
    project_root: &Path,
    config: &IndexConfig,
    vector_config: &vectors::VectorConfig,
) -> Result<BuildReport> {
    let start = std::time::Instant::now();
    let mut files_new = 0usize;
    let mut files_updated = 0usize;
    let mut total_chunks = 0usize;

    let (_guard, db) = db.lock_for_indexing().await;
    let db = &db;

    // A freshly created vector table is empty: embed every file, not just changed ones.
    let reembed_all = vectors::init(db, vector_config).await?;

    // Load what is indexed before walking. Whatever is left in this map at the
    // end is gone from disk; a file another process indexes meanwhile is not in
    // it, so it can't be pruned by mistake.
    let mut indexed = load_file_meta(db).await?;

    let chunker = Chunker::new(config.max_chunk_tokens);
    for file in &FileWalker::new(project_root).walk()? {
        // An unreadable file stays in `indexed` and is pruned: its old chunks
        // no longer describe it.
        let content = match std::fs::read_to_string(&file.abs_path) {
            Ok(c) => c,
            Err(e) => {
                debug!("Skipping {}: {}", file.rel_path, e);
                continue;
            }
        };

        let previous = indexed.remove(&file.rel_path);
        if let Some((hash, chunk_count)) = &previous
            && !reembed_all
            && *hash == content_hash(&content)
        {
            total_chunks += chunk_count;
            continue;
        }

        total_chunks += in_transaction(
            db,
            index_file(db, file, &chunker, vector_config, reembed_all),
        )
        .await?;
        if previous.is_some() {
            files_updated += 1;
        } else {
            files_new += 1;
        }
    }

    // Prune files no longer on disk
    let files_removed = indexed.len();
    if files_removed > 0 {
        let deleted: Vec<String> = indexed.into_keys().collect();
        in_transaction(db, remove_files(db, &deleted, vector_config)).await?;
    }

    let report = BuildReport {
        files_new,
        files_updated,
        files_removed,
        total_chunks,
        duration_ms: start.elapsed().as_millis() as u64,
    };

    if files_new + files_updated + files_removed > 0 {
        info!(
            "Indexed {} files ({} new, {} updated, {} removed), {} chunks, {}ms",
            files_new + files_updated,
            files_new,
            files_updated,
            files_removed,
            total_chunks,
            report.duration_ms,
        );
    }

    Ok(report)
}

/// Run a search query against the index.
pub async fn search(db: &Database, query: &SearchQuery) -> Result<Vec<SearchResult>> {
    search::search(db, query).await
}

/// Get index statistics.
pub async fn status(db: &Database, project_root: &Path) -> Result<IndexStats> {
    let conn = db.conn();

    let mut rows = conn
        .query("SELECT COUNT(*) FROM chunks", ())
        .await
        .map_err(crate::errors::HiefError::Database)?;
    let total_chunks: usize = if let Some(row) = rows
        .next()
        .await
        .map_err(crate::errors::HiefError::Database)?
    {
        row.get::<i64>(0)
            .map_err(crate::errors::HiefError::Database)? as usize
    } else {
        0
    };

    let mut rows = conn
        .query("SELECT COUNT(*) FROM file_meta", ())
        .await
        .map_err(crate::errors::HiefError::Database)?;
    let total_files: usize = if let Some(row) = rows
        .next()
        .await
        .map_err(crate::errors::HiefError::Database)?
    {
        row.get::<i64>(0)
            .map_err(crate::errors::HiefError::Database)? as usize
    } else {
        0
    };

    let mut languages = HashMap::new();
    let mut rows = conn
        .query(
            "SELECT language, COUNT(*) as cnt FROM file_meta GROUP BY language",
            (),
        )
        .await
        .map_err(crate::errors::HiefError::Database)?;
    while let Some(row) = rows
        .next()
        .await
        .map_err(crate::errors::HiefError::Database)?
    {
        let lang: String = row.get(0).map_err(crate::errors::HiefError::Database)?;
        let count: i64 = row.get(1).map_err(crate::errors::HiefError::Database)?;
        languages.insert(lang, count as usize);
    }

    let mut rows = conn
        .query("SELECT MAX(indexed_at) FROM file_meta", ())
        .await
        .map_err(crate::errors::HiefError::Database)?;
    let last_indexed: Option<i64> = if let Some(row) = rows
        .next()
        .await
        .map_err(crate::errors::HiefError::Database)?
    {
        row.get(0).ok()
    } else {
        None
    };

    // Get DB file size
    let db_path = crate::config::Config::db_path(project_root);
    let db_size_bytes = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);

    Ok(IndexStats {
        total_files,
        total_chunks,
        languages,
        last_indexed,
        db_size_bytes,
    })
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn content_hash(content: &str) -> String {
    blake3::hash(content.as_bytes()).to_hex().to_string()
}

/// Run `work` in a write transaction on `db`: all of it lands, or none.
async fn in_transaction<T>(db: &Database, work: impl Future<Output = Result<T>>) -> Result<T> {
    // IMMEDIATE takes the write lock now, so `work` reads the latest committed state.
    db.conn().execute("BEGIN IMMEDIATE", ()).await?;
    let result = match work.await {
        Ok(value) => match db.conn().execute("COMMIT", ()).await {
            Ok(_) => Ok(value),
            Err(e) => Err(e.into()),
        },
        Err(e) => Err(e),
    };
    if result.is_err() {
        let _ = db.conn().execute("ROLLBACK", ()).await;
    }
    result
}

/// Re-index one file and return its chunk count. Call inside a transaction.
async fn index_file(
    db: &Database,
    file: &FileEntry,
    chunker: &Chunker,
    vector_config: &vectors::VectorConfig,
    force: bool,
) -> Result<usize> {
    let path = file.rel_path.as_str();
    // Read again under the write lock. Another process may be indexing the same
    // file, and whoever writes last must also have read last.
    let content = match std::fs::read_to_string(&file.abs_path) {
        Ok(c) => c,
        Err(e) => {
            debug!("Removing {} from the index: {}", path, e);
            remove_files(db, std::slice::from_ref(&file.rel_path), vector_config).await?;
            return Ok(0);
        }
    };
    let hash = content_hash(&content);
    if !force
        && let Some((indexed_hash, chunk_count)) = get_file_meta(db, path).await?
        && indexed_hash == hash
    {
        return Ok(chunk_count);
    }

    remove_files(db, std::slice::from_ref(&file.rel_path), vector_config).await?;

    let language = file.language.as_deref().unwrap_or_default();
    let chunks = chunker.chunk(&content, language, path);
    for chunk in &chunks {
        insert_chunk(db, chunk).await?;
    }
    if vector_config.enabled && !chunks.is_empty() {
        let embedded_chunks = vectors::embed_chunks(&chunks, vector_config.dimensions)?;
        vectors::store_embeddings(db, &embedded_chunks, vector_config).await?;
    }
    upsert_file_meta(db, path, &hash, chunks.len(), language).await?;
    Ok(chunks.len())
}

/// Drop everything indexed for `paths`. Call inside a transaction.
async fn remove_files(
    db: &Database,
    paths: &[String],
    vector_config: &vectors::VectorConfig,
) -> Result<()> {
    for path in paths {
        delete_file_chunks(db, path).await?;
        db.conn()
            .execute(
                "DELETE FROM file_meta WHERE file_path = ?1",
                [path.as_str()],
            )
            .await?;
    }
    vectors::prune_deleted(db, paths, vector_config).await?;
    vectors::clear_cache(db).await
}

/// Content hash and chunk count of every indexed file, by path.
async fn load_file_meta(db: &Database) -> Result<HashMap<String, (String, usize)>> {
    let mut rows = db
        .conn()
        .query(
            "SELECT file_path, content_hash, chunk_count FROM file_meta",
            (),
        )
        .await?;
    let mut meta = HashMap::new();
    while let Some(row) = rows.next().await? {
        meta.insert(row.get(0)?, (row.get(1)?, row.get::<i64>(2)? as usize));
    }
    Ok(meta)
}

async fn get_file_meta(db: &Database, file_path: &str) -> Result<Option<(String, usize)>> {
    let mut rows = db
        .conn()
        .query(
            "SELECT content_hash, chunk_count FROM file_meta WHERE file_path = ?1",
            [file_path],
        )
        .await?;
    match rows.next().await? {
        Some(row) => Ok(Some((row.get(0)?, row.get::<i64>(1)? as usize))),
        None => Ok(None),
    }
}

async fn delete_file_chunks(db: &Database, file_path: &str) -> Result<()> {
    db.conn()
        .execute("DELETE FROM chunks WHERE file_path = ?1", [file_path])
        .await
        .map_err(crate::errors::HiefError::Database)?;
    Ok(())
}

async fn insert_chunk(db: &Database, chunk: &Chunk) -> Result<()> {
    db.conn()
        .execute(
            "INSERT INTO chunks (file_path, symbol_name, symbol_kind, parent_scope, language, content, start_line, end_line, content_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            libsql::params![
                chunk.file_path.as_str(),
                chunk.symbol_name.as_deref().unwrap_or(""),
                chunk.symbol_kind.as_deref().unwrap_or(""),
                chunk.parent_scope.as_deref().unwrap_or(""),
                chunk.language.as_str(),
                chunk.content.as_str(),
                chunk.start_line as i64,
                chunk.end_line as i64,
                chunk.content_hash.as_str(),
            ],
        )
        .await
        .map_err(crate::errors::HiefError::Database)?;
    Ok(())
}

async fn upsert_file_meta(
    db: &Database,
    file_path: &str,
    content_hash: &str,
    chunk_count: usize,
    language: &str,
) -> Result<()> {
    db.conn()
        .execute(
            "INSERT OR REPLACE INTO file_meta (file_path, content_hash, chunk_count, language)
             VALUES (?1, ?2, ?3, ?4)",
            libsql::params![file_path, content_hash, chunk_count as i64, language],
        )
        .await
        .map_err(crate::errors::HiefError::Database)?;
    Ok(())
}

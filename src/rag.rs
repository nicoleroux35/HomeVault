/* =============================================================================
 * File          : rag.rs
 * Author        : Nicolas Le Roux
 * Created       : 28/09/2026
 * Last modified : 10/10/2026 by Nicolas Le Roux
 * Version       : 1.0.0
 *
 * Description:
 *   RAG knowledge base core: document chunking, embeddings generated via
 *   the local Ollama service, vector storage in SQLite, and
 *   cosine-similarity search with context building — grounding the chat
 *   assistant's answers in indexed project documents.
 *
 * Dependencies:
 *   - sqlx (>= 0.9), serde (>= 1.0)
 *
 * Usage:
 *   handlers/rag.rs (API), handlers/chat.rs (prompt grounding),
 *   rag_indexers.rs (document sources); see docs/guides/rag.md.
 * =============================================================================
 */

//! RAG (Retrieval-Augmented Generation) knowledge base.
//!
//! Provides document chunking, embedding via Ollama, storage in SQLite, and
//! cosine-similarity search to enrich chat prompts with relevant context.
//!
//! Architecture:
//! 1. Documents are split into ~500-token chunks with overlap
//! 2. Each chunk is embedded via Ollama's `/api/embed` endpoint
//! 3. Embeddings are stored as f32 BLOBs in SQLite
//! 4. Query embedding → cosine similarity → top-K chunks → inject into system prompt

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;

// ── Constants ────────────────────────────────────────────────────────

/// Base URL of the Ollama daemon.
///
/// `HOMEVAULT_OLLAMA_URL` exists so the offline path can be **tested
/// deterministically**: `tests/rag_integration.rs` asserted "an embedding
/// failure is reported as an error, never as an empty result" by assuming no
/// Ollama was running, which stopped being true the moment the host had the
/// assistant installed — the test then failed *because the product worked*.
/// Pointing it at an unreachable port proves the same thing on any machine.
/// Production leaves it unset: Chat talks to the local daemon only.
pub fn ollama_base() -> String {
    std::env::var("HOMEVAULT_OLLAMA_URL")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "http://localhost:11434".to_string())
}

const EMBEDDING_MODEL: &str = "nomic-embed-text";
const CHUNK_SIZE: usize = 400; // approximate tokens per chunk
const CHUNK_OVERLAP: usize = 80;
/// Total size of the context block appended to the system prompt.
///
/// The default `num_ctx` of Ollama is 4096 tokens (~16 000 characters) and it
/// already carries the system prompt and the conversation history, so the
/// retrieved block stays a small fraction of it. Raised from 3000 on
/// 2026-11-29: chunks of a real index average ~2 400 characters, so 3000 only
/// fitted **one or two** of the five passages `search_similar` returns — the
/// retrieval did its job and the prompt then threw the work away. Each entry is
/// trimmed instead (see [`MAX_ENTRY_CHARS`]), so several documents reach the
/// model rather than one long one.
const MAX_CONTEXT_CHARS: usize = 8000;

/// Longest single passage copied into the context.
///
/// A guide chunk can reach ~4 800 characters; letting one of them own half the
/// budget reintroduces the single-document problem the per-document cap in
/// `search_similar` exists to solve. 1 400 characters is roughly one screen of
/// guide prose, and five of them plus their headers fit the 8 000-character
/// budget. Truncation happens on a character boundary and ends with `…`, so the
/// model is never handed half an HTML entity or a lonely pair of backticks that
/// would unbalance its answer.
const MAX_ENTRY_CHARS: usize = 1400;

// ── Types ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct RagDocument {
    pub id: String,
    pub source: String,
    pub source_id: String,
    pub title: String,
    pub content: String,
    pub language: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct RagChunk {
    pub id: String,
    pub document_id: String,
    pub chunk_index: i32,
    pub content: String,
    pub token_count: i32,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RagIndexStatus {
    pub last_indexed_at: Option<String>,
    pub total_documents: i32,
    pub total_chunks: i32,
    pub embedding_model: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchResult {
    pub chunk_id: String,
    pub document_id: String,
    pub title: String,
    pub content: String,
    pub score: f32,
}

// ── Ollama embedding request/response ────────────────────────────────

#[derive(Debug, Serialize)]
struct OllamaEmbedRequest {
    model: String,
    input: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct OllamaEmbedResponse {
    embeddings: Vec<Vec<f32>>,
}

// ── Chunking ─────────────────────────────────────────────────────────

/// Split text into overlapping chunks by word boundary.
/// Returns (chunk_text, chunk_index) pairs.
pub fn chunk_text(text: &str) -> Vec<(String, usize)> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        return vec![];
    }

    let mut chunks = Vec::new();
    let mut start = 0;
    let mut chunk_idx = 0;

    while start < words.len() {
        let end = (start + CHUNK_SIZE).min(words.len());
        let chunk_words = &words[start..end];
        let chunk = chunk_words.join(" ");
        chunks.push((chunk, chunk_idx));
        chunk_idx += 1;

        if end >= words.len() {
            break;
        }
        start += CHUNK_SIZE - CHUNK_OVERLAP;
    }

    chunks
}

/// Rough token count (word-based approximation, ~1.3 tokens per word).
pub fn estimate_tokens(text: &str) -> usize {
    (text.split_whitespace().count() * 13) / 10
}

// ── Embedding via Ollama ─────────────────────────────────────────────

/// Generate embeddings for a batch of texts via Ollama's /api/embed endpoint.
/// Returns a vector of f32 embedding vectors, one per input text.
pub async fn generate_embeddings(texts: &[String]) -> Result<Vec<Vec<f32>>, String> {
    if texts.is_empty() {
        return Ok(vec![]);
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| e.to_string())?;

    let req = OllamaEmbedRequest {
        model: EMBEDDING_MODEL.to_string(),
        input: texts.to_vec(),
    };

    let response = client
        .post(format!("{}/api/embed", ollama_base()))
        .json(&req)
        .send()
        .await
        .map_err(|e| format!("Cannot reach Ollama for embeddings: {}", e))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(format!("Ollama embed returned {}: {}", status, body));
    }

    let resp: OllamaEmbedResponse = response
        .json()
        .await
        .map_err(|e| format!("Failed to parse Ollama embed response: {}", e))?;

    Ok(resp.embeddings)
}

// ── Embedding provider ───────────────────────────────────────────────

/// The boxed future an [`EmbeddingProvider`] returns, factored out so the
/// trait signatures stay readable and implementors (production, tests) do not
/// repeat a long type.
pub type EmbedFuture<'a> = Pin<Box<dyn Future<Output = Result<Vec<Vec<f32>>, String>> + Send + 'a>>;

/// Async source of embeddings for a batch of text chunks.
///
/// The indexers depend on this trait instead of calling
/// [`generate_embeddings`] directly, so the reconciliation contract and the
/// "an embedding failure fails the run" rule can be tested in-process, with no
/// live Ollama (`OllamaEmbedder` is the production implementation; the tests
/// inject a deterministic fake).
pub trait EmbeddingProvider: Send + Sync {
    fn embed<'a>(&'a self, texts: &'a [String]) -> EmbedFuture<'a>;
}

/// The production provider: one HTTP round-trip to the local Ollama
/// `/api/embed` endpoint.
pub struct OllamaEmbedder;

impl EmbeddingProvider for OllamaEmbedder {
    fn embed<'a>(&'a self, texts: &'a [String]) -> EmbedFuture<'a> {
        Box::pin(generate_embeddings(texts))
    }
}

// ── Vector math ──────────────────────────────────────────────────────

/// Cosine similarity between two f32 vectors.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a * norm_b)
}

/// Serialize f32 vector to bytes for BLOB storage.
pub fn embedding_to_bytes(embedding: &[f32]) -> Vec<u8> {
    embedding.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// Deserialize f32 vector from BLOB bytes.
pub fn bytes_to_embedding(bytes: &[u8]) -> Vec<f32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

// ── Database operations ──────────────────────────────────────────────

/// Upsert a document and its chunks with embeddings.
///
/// Chunks are embedded **before** anything is written: an embedding failure
/// aborts the call and leaves the index untouched (the document keeps its
/// previous chunks, or stays absent). Before 2026-10-22 a failure was logged
/// and the chunks were stored with a `NULL` embedding — present in the table,
/// invisible to search, so the run looked successful while that document had
/// become unanswerable.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_document_with_chunks<P: EmbeddingProvider>(
    pool: &SqlitePool,
    doc_id: &str,
    source: &str,
    source_id: &str,
    title: &str,
    content: &str,
    language: &str,
    provider: &P,
) -> Result<usize, String> {
    let chunks = chunk_text(content);
    if chunks.is_empty() {
        return Ok(0);
    }

    // Embed first so a failure cannot leave a half-written document behind.
    let chunk_texts: Vec<String> = chunks.iter().map(|(text, _)| text.clone()).collect();
    let embeddings = provider
        .embed(&chunk_texts)
        .await
        .map_err(|e| format!("embedding failed for '{}': {}", title, e))?;
    if embeddings.len() != chunks.len() {
        return Err(format!(
            "embedding count mismatch for '{}': {} chunks, {} embeddings",
            title,
            chunks.len(),
            embeddings.len()
        ));
    }

    // Upsert the document
    sqlx::query(
        "INSERT INTO rag_documents (id, source, source_id, title, content, language, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, datetime('now'))
         ON CONFLICT(id) DO UPDATE SET title=excluded.title, content=excluded.content,
         language=excluded.language, updated_at=datetime('now')",
    )
    .bind(doc_id)
    .bind(source)
    .bind(source_id)
    .bind(title)
    .bind(content)
    .bind(language)
    .execute(pool)
    .await
    .map_err(|e| format!("DB error upserting document: {}", e))?;

    // Delete old chunks for this document
    sqlx::query("DELETE FROM rag_chunks WHERE document_id = ?")
        .bind(doc_id)
        .execute(pool)
        .await
        .map_err(|e| format!("DB error deleting old chunks: {}", e))?;

    // Insert chunks with their embeddings
    let mut inserted = 0;
    for (i, (text, _)) in chunks.iter().enumerate() {
        let chunk_id = format!("{}:{}", doc_id, i);
        let embedding_bytes = embedding_to_bytes(&embeddings[i]);
        let tokens = estimate_tokens(text) as i32;

        sqlx::query(
            "INSERT INTO rag_chunks (id, document_id, chunk_index, content, embedding, token_count)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&chunk_id)
        .bind(doc_id)
        .bind(i as i32)
        .bind(text)
        .bind(embedding_bytes.as_slice())
        .bind(tokens)
        .execute(pool)
        .await
        .map_err(|e| format!("DB error inserting chunk: {}", e))?;

        inserted += 1;
    }

    Ok(inserted)
}

/// Delete every document of `source` (and its chunks). The degenerate case of
/// [`prune_source`] with an empty keep set; returns the number removed.
pub async fn clear_source(pool: &SqlitePool, source: &str) -> Result<usize, String> {
    prune_source(pool, source, &[]).await
}

/// Delete every document of `source` whose id is **not** in `keep_ids`, plus
/// its chunks. Returns how many documents were removed.
///
/// This is the reconciliation half of a reindex. `index_all` only upserts, so
/// without this a deleted or renamed guide, app or i18n section stays in the
/// index — and in every chat answer — forever. `clear_source` had zero callers
/// until 2026-10-22, which is exactly how that happened.
pub async fn prune_source(
    pool: &SqlitePool,
    source: &str,
    keep_ids: &[String],
) -> Result<usize, String> {
    let existing: Vec<(String,)> = sqlx::query_as("SELECT id FROM rag_documents WHERE source = ?")
        .bind(source)
        .fetch_all(pool)
        .await
        .map_err(|e| format!("DB error listing documents of '{source}': {e}"))?;

    let keep: HashSet<&str> = keep_ids.iter().map(String::as_str).collect();
    let mut removed = 0usize;

    for (doc_id,) in &existing {
        if keep.contains(doc_id.as_str()) {
            continue;
        }
        sqlx::query("DELETE FROM rag_chunks WHERE document_id = ?")
            .bind(doc_id)
            .execute(pool)
            .await
            .map_err(|e| format!("DB error deleting chunks of '{doc_id}': {e}"))?;
        sqlx::query("DELETE FROM rag_documents WHERE id = ?")
            .bind(doc_id)
            .execute(pool)
            .await
            .map_err(|e| format!("DB error deleting document '{doc_id}': {e}"))?;
        removed += 1;
    }

    Ok(removed)
}

/// Minimum cosine similarity a chunk needs to be a candidate at all.
const MIN_SEARCH_SCORE: f32 = 0.1;

/// How many chunks one document may contribute to a single result set.
///
/// **One.** `top_k` is the number of *distinct documents* handed to the model:
/// the best-scoring chunk of each document already carries its most relevant
/// passage, and a second chunk of the same guide says the same thing in other
/// words. Before 2026-11-29 the cap was 2 while the context builder kept 1, so
/// `top_k = 5` delivered four entries — a fifth of the retrieved work was
/// thrown away between the two layers.
const MAX_CHUNKS_PER_DOCUMENT: usize = 1;

/// Documentation tier of a document, best answer first (lower is better).
///
/// The three sources answer very different questions, and a raw cosine score
/// cannot separate them across languages:
///
/// | Tier | Source | What it holds |
/// |------|--------|---------------|
/// | 0 | `feature:` | how a HomeVault screen works — the only source that answers "how do I…" |
/// | 1 | `catalog:` | an app the operator may install (one paragraph, mostly metadata) |
/// | 2 | `i18n:` | raw translation keys (UI labels, no procedure) |
///
/// Measured on a real host (2026-11-29) for *"Comment créer un partage SMB dans
/// HomeVault ?"*: `i18n:fr:shares` scored **0.71**, `catalog:baikal` **0.53**,
/// and `feature:shares` — the guide that actually describes the screen — **0.46**
/// because it is written in English while the question is French. Any
/// score-only ranking hid the guide entirely, and the assistant then
/// **invented** the procedure. The tiers are therefore the primary sort key;
/// within a tier, the cosine score decides. The returned `score` stays raw.
fn source_tier(document_id: &str) -> u8 {
    if document_id.starts_with("i18n:") {
        2
    } else if document_id.starts_with("catalog:") {
        1
    } else {
        0
    }
}

/// Scores every embedded chunk against `query_embedding`, dropping anything
/// below [`MIN_SEARCH_SCORE`]. Pure apart from its input rows.
fn score_chunks(
    rows: &[(String, String, String, String, Vec<u8>)],
    query_embedding: &[f32],
) -> Vec<SearchResult> {
    let mut candidates = Vec::new();
    for (chunk_id, doc_id, title, content, emb_bytes) in rows {
        let emb = bytes_to_embedding(emb_bytes);
        let score = cosine_similarity(query_embedding, &emb);
        if score <= MIN_SEARCH_SCORE {
            continue;
        }
        candidates.push(SearchResult {
            chunk_id: chunk_id.clone(),
            document_id: doc_id.clone(),
            title: title.clone(),
            content: content.clone(),
            score,
        });
    }
    candidates
}

/// The screen name a `i18n:<lang>:<section>` document belongs to, which is also
/// the id of that screen's `feature:` guide (`i18n:fr:shares` → `shares`).
fn document_section(document_id: &str) -> &str {
    document_id.rsplit(':').next().unwrap_or(document_id)
}

/// Best-scoring chunk of one document, if that document is indexed.
///
/// Deliberately **not** filtered by [`MIN_SEARCH_SCORE`]: the caller reached
/// this document through a translation-key hit that already proved relevance,
/// and a guide written in another language can score arbitrarily low against
/// the query on its own.
async fn best_chunk_of(
    pool: &SqlitePool,
    document_id: &str,
    query_embedding: &[f32],
) -> Result<Option<SearchResult>, String> {
    let rows: Vec<(String, String, String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT rc.id, rc.document_id, rd.title, rc.content, rc.embedding
         FROM rag_chunks rc
         JOIN rag_documents rd ON rc.document_id = rd.id
         WHERE rc.embedding IS NOT NULL AND rc.document_id = ?",
    )
    .bind(document_id)
    .fetch_all(pool)
    .await
    .map_err(|e| format!("DB error searching chunks of '{document_id}': {e}"))?;

    Ok(rows
        .into_iter()
        .map(|(chunk_id, doc_id, title, content, emb_bytes)| {
            let emb = bytes_to_embedding(&emb_bytes);
            SearchResult {
                chunk_id,
                document_id: doc_id,
                title,
                content,
                score: cosine_similarity(query_embedding, &emb),
            }
        })
        .max_by(|a, b| {
            a.score
                .partial_cmp(&b.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        }))
}

/// Cosine similarity search across all chunks.
/// Results are ordered by [`source_tier`] first, then by cosine similarity
/// within each tier, with at most [`MAX_CHUNKS_PER_DOCUMENT`] chunks per
/// document. See [`source_tier`] for why the tier outranks the score.
///
/// **The documentation guides are also attached to their translation-key
/// hits.** A non-English question embeds close to the `i18n<sep><lang>`
/// section of the screen it asks about and far from the English guide, so on
/// its own the tier ordering returned five *unrelated* guides: measured on a
/// real host (2026-11-29), *"Comment créer un partage SMB ?"* ranked
/// `feature:settings`, `feature:server-control`, `feature:backup-target`,
/// `feature:ups-server`… and never `feature:shares`. The key dump names the
/// screen (`i18n:fr:shares`), and that section id *is* the guide id, so each
/// translation-key hit pulls its own guide in as a candidate. The tier then
/// puts those guides ahead, and the model reads the procedure instead of a
/// translation table.
pub async fn search_similar(
    pool: &SqlitePool,
    query_embedding: &[f32],
    top_k: usize,
) -> Result<Vec<SearchResult>, String> {
    // Fetch all chunks with embeddings
    let rows: Vec<(String, String, String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT rc.id, rc.document_id, rd.title, rc.content, rc.embedding
         FROM rag_chunks rc
         JOIN rag_documents rd ON rc.document_id = rd.id
         WHERE rc.embedding IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| format!("DB error searching chunks: {}", e))?;

    let mut candidates: Vec<SearchResult> = score_chunks(&rows, query_embedding);

    // Cross-language bridge: a translation-key hit names the screen it belongs
    // to (`i18n<sep>fr<sep>shares` → the guide `feature<sep>shares`).
    //
    // Two deterministic rules, no score heuristic (measured margins between the
    // top key dumps are 0.006–0.04 — far too small to separate a right section
    // from a wrong one):
    //
    // 1. **Only the single best** key hit is considered. Bridging every key
    //    above the threshold promoted five unrelated guides and pushed out the
    //    guide that had scored best on its own.
    // 2. **The section must name a real guide.** A question about Restic leads
    //    the `restic` key section, which has no `feature:restic` guide (the
    //    guide is `backup`); requiring the guide to exist keeps `feature:backup`
    //    on its own (correct) score instead of forcing a wrong screen.
    //
    // When it does fire, the guide **inherits the key's score**: the key hit is
    // the evidence that this screen is the one being asked about, and the
    // English guide scores far lower against a French question (measured:
    // `feature:shares` 0.46 against `i18n:fr:shares` 0.65), which ranked it
    // behind every unrelated English guide — the failure the bridge prevents.
    if let Some(best_key) = candidates
        .iter()
        .filter(|hit| hit.document_id.starts_with("i18n:"))
        .max_by(|a, b| {
            a.score
                .partial_cmp(&b.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    {
        let guide_id = format!("feature:{}", document_section(&best_key.document_id));
        let key_title = best_key.title.clone();
        let key_score = best_key.score;
        // `None` when this section has no guide of its own — rule 2.
        if let Some(mut best) = best_chunk_of(pool, &guide_id, query_embedding).await? {
            if let Some(existing) = candidates
                .iter_mut()
                .find(|hit| hit.document_id == guide_id)
            {
                existing.score = existing.score.max(key_score);
            } else {
                tracing::debug!(
                    "RAG: {guide_id} retrieved through its translation keys ({key_title})"
                );
                best.score = best.score.max(key_score);
                candidates.push(best);
            }
        }
    }

    // Tier first (documentation > catalog > translation keys), then cosine
    // similarity inside the tier.
    candidates.sort_by(|a, b| {
        source_tier(&a.document_id)
            .cmp(&source_tier(&b.document_id))
            .then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    // Greedy fill, one document never repeating itself.
    let mut per_document: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut results: Vec<SearchResult> = Vec::with_capacity(top_k);
    for hit in candidates {
        if results.len() >= top_k {
            break;
        }
        let taken = per_document.entry(hit.document_id.clone()).or_insert(0);
        if *taken >= MAX_CHUNKS_PER_DOCUMENT {
            continue;
        }
        *taken += 1;
        results.push(hit);
    }

    Ok(results)
}

/// Raw `rag_index_status` row: `(last_indexed_at, total_documents, total_chunks, embedding_model, status)`.
type RagStatusRow = (Option<String>, i32, i32, Option<String>, Option<String>);

/// Get index status.
pub async fn get_index_status(pool: &SqlitePool) -> Result<RagIndexStatus, String> {
    let row: Option<RagStatusRow> = sqlx::query_as(
        "SELECT last_indexed_at, total_documents, total_chunks, embedding_model, status
             FROM rag_index_status WHERE id = 1",
    )
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;

    // `embedding_model` is always the model the indexer is compiled to use,
    // not the (possibly empty) value stored on the last run: the UI needs the
    // required model name to tell whether it is installed, even before the
    // first index.
    match row {
        Some((at, docs, chunks, _model, status)) => Ok(RagIndexStatus {
            last_indexed_at: at,
            total_documents: docs,
            total_chunks: chunks,
            embedding_model: EMBEDDING_MODEL.to_string(),
            status: status.unwrap_or_else(|| "idle".to_string()),
        }),
        None => Ok(RagIndexStatus {
            last_indexed_at: None,
            total_documents: 0,
            total_chunks: 0,
            embedding_model: EMBEDDING_MODEL.to_string(),
            status: "idle".to_string(),
        }),
    }
}

/// Update index status after a full reindex.
pub async fn update_index_status(
    pool: &SqlitePool,
    status: &str,
    docs: i32,
    chunks: i32,
) -> Result<(), String> {
    // `last_indexed_at` only advances on a completed run, and the counts are
    // only replaced by that run's result. Stamping the timestamp on every
    // transition made a *failed* reindex report "last indexed: now" with zero
    // documents, while a running one blanked the counts of the index that was
    // still serving answers (documents are embedded before they are written,
    // so a failure leaves the previous index intact).
    if status == "idle" {
        sqlx::query(
            "INSERT INTO rag_index_status (id, last_indexed_at, total_documents, total_chunks, embedding_model, status)
             VALUES (1, datetime('now'), ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
               last_indexed_at=datetime('now'),
               total_documents=excluded.total_documents,
               total_chunks=excluded.total_chunks,
               embedding_model=excluded.embedding_model,
               status=excluded.status",
        )
        .bind(docs)
        .bind(chunks)
        .bind(EMBEDDING_MODEL)
        .bind(status)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    } else {
        sqlx::query(
            "INSERT INTO rag_index_status (id, last_indexed_at, total_documents, total_chunks, embedding_model, status)
             VALUES (1, NULL, ?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
               embedding_model=excluded.embedding_model,
               status=excluded.status",
        )
        .bind(docs)
        .bind(chunks)
        .bind(EMBEDDING_MODEL)
        .bind(status)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    }

    Ok(())
}

/// Builds the context block appended to the system prompt.
///
/// `search_similar` already ordered the passages (documentation, then catalog,
/// then translation keys — see [`source_tier`]); this keeps that order and adds
/// the rules the block needs on its own:
///
/// - **at most one chunk per document** — a long i18n section is split into
///   many overlapping chunks and a second copy adds nothing;
/// - **each passage trimmed to [`MAX_ENTRY_CHARS`]** — one 4 800-character guide
///   chunk must not take half the budget;
/// - **a length check per entry, never a total that overshoots** — before
///   2026-11-29 the budget was 3000 characters against an index whose chunks
///   average 2 400, so a five-passage retrieval reached the model as two
///   entries.
pub fn build_rag_context(results: &[SearchResult]) -> String {
    if results.is_empty() {
        return String::new();
    }

    let mut context = String::from("\n\n--- Relevant knowledge base context ---\n");
    let mut total_chars = 0;
    let mut seen_documents: HashSet<String> = HashSet::new();

    for r in results {
        if !seen_documents.insert(r.document_id.clone()) {
            continue;
        }
        let content = truncate_chars(&r.content, MAX_ENTRY_CHARS);
        let entry = format!(
            "\n[{}] Source: {} | Title: {}\n{}\n",
            seen_documents.len(),
            r.document_id.split(':').next().unwrap_or("unknown"),
            r.title,
            content,
        );
        // Count the entry only when it fits: the previous code pushed nothing
        // over the limit but still counted it, so it never tried a shorter
        // later entry.
        if total_chars + entry.len() > MAX_CONTEXT_CHARS {
            continue;
        }
        total_chars += entry.len();
        context.push_str(&entry);
    }

    context.push_str("\n--- End of context ---\n");
    context
}

/// Truncates `text` to at most `max` **characters** (not bytes), ending with an
/// ellipsis when it cut something. Multi-byte text (French, German, emoji) must
/// never be split mid-codepoint.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chunk_text_basic() {
        let text = "word ".repeat(1000);
        let chunks = chunk_text(text.trim());
        assert!(chunks.len() > 1, "should produce multiple chunks");
        // All chunks should have sequential indices
        for (i, (_, idx)) in chunks.iter().enumerate() {
            assert_eq!(*idx, i);
        }
    }

    #[test]
    fn test_chunk_text_empty() {
        assert!(chunk_text("").is_empty());
        assert!(chunk_text("   ").is_empty());
    }

    #[test]
    fn test_chunk_text_short_text() {
        let text = "Hello world, this is a short text.";
        let chunks = chunk_text(text);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].0, text);
    }

    #[test]
    fn test_cosine_similarity_identical() {
        let a = vec![1.0, 0.0, 0.0];
        let b = vec![1.0, 0.0, 0.0];
        assert!((cosine_similarity(&a, &b) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn test_cosine_similarity_orthogonal() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        assert!((cosine_similarity(&a, &b) - 0.0).abs() < 1e-6);
    }

    #[test]
    fn test_cosine_similarity_empty() {
        assert_eq!(cosine_similarity(&[], &[]), 0.0);
        assert_eq!(cosine_similarity(&[1.0], &[1.0, 2.0]), 0.0);
    }

    #[test]
    fn test_embedding_roundtrip() {
        let original = vec![1.5, -2.3, 0.0, 42.7];
        let bytes = embedding_to_bytes(&original);
        let recovered = bytes_to_embedding(&bytes);
        assert_eq!(original.len(), recovered.len());
        for (a, b) in original.iter().zip(recovered.iter()) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    #[test]
    fn test_estimate_tokens() {
        assert!(estimate_tokens("hello world") >= 2);
        assert!(estimate_tokens("") == 0);
    }

    #[test]
    fn test_build_rag_context_empty() {
        assert!(build_rag_context(&[]).is_empty());
    }

    #[test]
    fn test_build_rag_context_includes_results() {
        let results = vec![SearchResult {
            chunk_id: "c1".into(),
            document_id: "catalog:jellyfin".into(),
            title: "Jellyfin".into(),
            content: "Free media server".into(),
            score: 0.95,
        }];
        let ctx = build_rag_context(&results);
        assert!(ctx.contains("Jellyfin"));
        assert!(ctx.contains("Free media server"));
    }

    fn hit(document_id: &str, content: &str, score: f32) -> SearchResult {
        SearchResult {
            chunk_id: format!("{document_id}:0"),
            document_id: document_id.into(),
            title: document_id.into(),
            content: content.into(),
            score,
        }
    }

    /// Translation-key dumps score above the prose on a short question, so the
    /// prose must be reserved a place in the budget regardless of rank — this
    /// is the fix for a live answer that described an invented SMB-share form.
    #[test]
    fn test_build_rag_context_keeps_the_order_it_was_given() {
        // The ranker owns the ordering (`source_tier` in `search_similar`); the
        // context builder must not re-sort, or the two rules would diverge.
        let results = vec![
            hit(
                "feature:shares",
                "Les partages SMB s'activent depuis Partages.",
                0.46,
            ),
            hit("i18n:fr:shares", "clé: valeur", 0.71),
        ];
        let ctx = build_rag_context(&results);
        let prose_at = ctx.find("feature").expect("the prose was dropped");
        let key_at = ctx.find("i18n").expect("keys are still included");
        assert!(prose_at < key_at, "the given order must be preserved");
        assert!(ctx.contains("s'activent depuis Partages"));
    }

    /// Two chunks of the same document say the same thing; a second copy only
    /// costs budget.
    #[test]
    fn test_build_rag_context_keeps_one_chunk_per_document() {
        let results = vec![
            hit("i18n:fr:shares", "premier fragment", 0.71),
            hit("i18n:fr:shares", "deuxieme fragment", 0.66),
            hit("feature:shares", "la prose utile", 0.46),
        ];
        let ctx = build_rag_context(&results);
        assert!(ctx.contains("premier fragment"));
        assert!(
            !ctx.contains("deuxieme fragment"),
            "a second chunk of the same document must not be repeated"
        );
        assert!(ctx.contains("la prose utile"));
    }

    /// A long passage must leave room for the others: chunks of a real index
    /// average ~2 400 characters, and before 2026-11-29 the 3000-character
    /// budget delivered two of the five retrieved passages to the model.
    #[test]
    fn test_build_rag_context_fits_several_long_passages() {
        let long = "x".repeat(4_800);
        let results = vec![
            hit("feature:shares", &long, 0.64),
            hit("feature:backup", &long, 0.60),
            hit("feature:explorer", &long, 0.58),
            hit("feature:groups", &long, 0.55),
            hit("feature:storage", &long, 0.52),
        ];
        let ctx = build_rag_context(&results);
        assert!(
            ctx.len() <= MAX_CONTEXT_CHARS + 100,
            "the block must stay inside its budget, got {}",
            ctx.len()
        );
        assert_eq!(
            ctx.matches("Source:").count(),
            5,
            "every retrieved document deserves a place"
        );
        // Each entry is trimmed rather than dropped.
        assert!(ctx.contains('…'));
    }

    #[test]
    fn test_truncate_chars_never_splits_a_codepoint() {
        // 3-byte 'é' and a 4-byte emoji: slicing bytes would panic.
        let text = "ééé😀";
        assert_eq!(truncate_chars(text, 10), text);
        let cut = truncate_chars(text, 2);
        assert_eq!(cut, "éé…");
        assert_eq!(truncate_chars(text, 0), "…");
    }

    // ── Reconciliation + fail-loud embedding ─────────────────────────────

    /// Deterministic, offline stand-in for Ollama. `fail` makes every batch
    /// embedding fail, which is how the "an embedding failure fails the run"
    /// contract is asserted without a model server.
    struct FakeEmbedder {
        dim: usize,
        fail: bool,
    }

    impl EmbeddingProvider for FakeEmbedder {
        fn embed<'a>(&'a self, texts: &'a [String]) -> EmbedFuture<'a> {
            let fail = self.fail;
            let dim = self.dim;
            let n = texts.len();
            Box::pin(async move {
                if fail {
                    return Err("embedding backend unavailable".to_string());
                }
                Ok(vec![vec![0.25f32; dim]; n])
            })
        }
    }

    async fn memory_pool() -> std::sync::Arc<SqlitePool> {
        let db = crate::storage::Database::new("sqlite::memory:")
            .await
            .expect("in-memory db");
        db.run_migrations().await.expect("migrations");
        db.pool()
    }

    async fn seed_doc(pool: &SqlitePool, id: &str, source: &str) {
        sqlx::query(
            "INSERT INTO rag_documents (id, source, source_id, title, content, language)
             VALUES (?, ?, ?, 't', 'body', 'en')",
        )
        .bind(id)
        .bind(source)
        .bind(id)
        .execute(pool)
        .await
        .expect("seed document");
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(pool)
            .await
            .expect("count")
    }

    #[tokio::test]
    async fn test_upsert_fails_loudly_and_writes_nothing_on_embedding_error() {
        let pool = memory_pool().await;
        let err = upsert_document_with_chunks(
            pool.as_ref(),
            "catalog:demo",
            "catalog",
            "demo",
            "Demo",
            "some reasonably long indexable content for this document",
            "en",
            &FakeEmbedder { dim: 4, fail: true },
        )
        .await
        .expect_err("an embedding failure must abort the upsert");
        assert!(err.contains("embedding failed"), "unexpected error: {err}");

        // Nothing half-written: no document, no chunk, no NULL embedding.
        assert_eq!(
            count(pool.as_ref(), "SELECT COUNT(*) FROM rag_documents").await,
            0
        );
        assert_eq!(
            count(pool.as_ref(), "SELECT COUNT(*) FROM rag_chunks").await,
            0
        );
    }

    #[tokio::test]
    async fn test_upsert_stores_chunks_with_a_real_embedding() {
        let pool = memory_pool().await;
        let inserted = upsert_document_with_chunks(
            pool.as_ref(),
            "catalog:demo",
            "catalog",
            "demo",
            "Demo",
            "some reasonably long indexable content for this document",
            "en",
            &FakeEmbedder {
                dim: 4,
                fail: false,
            },
        )
        .await
        .expect("upsert");
        assert!(inserted >= 1);
        assert_eq!(
            count(
                pool.as_ref(),
                "SELECT COUNT(*) FROM rag_chunks WHERE embedding IS NULL"
            )
            .await,
            0,
            "no chunk may be stored without an embedding"
        );
    }

    #[tokio::test]
    async fn test_update_index_status_only_stamps_last_indexed_on_success() {
        let pool = memory_pool().await;

        update_index_status(pool.as_ref(), "idle", 12, 34)
            .await
            .expect("idle status");
        let done = get_index_status(pool.as_ref()).await.expect("status");
        assert!(done.last_indexed_at.is_some());
        let stamped = done.last_indexed_at.clone();

        // A running reindex keeps the counts of the index that still serves
        // answers — and does not move the timestamp.
        update_index_status(pool.as_ref(), "indexing", 0, 0)
            .await
            .expect("indexing status");
        let running = get_index_status(pool.as_ref()).await.expect("status");
        assert_eq!(running.status, "indexing");
        assert_eq!(running.total_documents, 12);
        assert_eq!(running.total_chunks, 34);
        assert_eq!(running.last_indexed_at, stamped);

        // A failed run must not claim a fresh index.
        update_index_status(pool.as_ref(), "error", 0, 0)
            .await
            .expect("error status");
        let failed = get_index_status(pool.as_ref()).await.expect("status");
        assert_eq!(failed.status, "error");
        assert_eq!(failed.total_documents, 12);
        assert_eq!(failed.last_indexed_at, stamped);
    }

    #[tokio::test]
    async fn test_prune_source_removes_only_the_documents_it_no_longer_produces() {
        let pool = memory_pool().await;
        seed_doc(pool.as_ref(), "catalog:keep", "catalog").await;
        seed_doc(pool.as_ref(), "catalog:gone", "catalog").await;
        seed_doc(pool.as_ref(), "feature:untouched", "feature").await;

        let removed = prune_source(pool.as_ref(), "catalog", &["catalog:keep".to_string()])
            .await
            .expect("prune");
        assert_eq!(removed, 1);

        assert_eq!(
            count(
                pool.as_ref(),
                "SELECT COUNT(*) FROM rag_documents WHERE id = 'catalog:keep'"
            )
            .await,
            1
        );
        assert_eq!(
            count(
                pool.as_ref(),
                "SELECT COUNT(*) FROM rag_documents WHERE id = 'catalog:gone'"
            )
            .await,
            0
        );
        // A different source is never touched by a catalog prune.
        assert_eq!(
            count(
                pool.as_ref(),
                "SELECT COUNT(*) FROM rag_documents WHERE id = 'feature:untouched'"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn test_clear_source_removes_every_document_of_the_source() {
        let pool = memory_pool().await;
        seed_doc(pool.as_ref(), "catalog:a", "catalog").await;
        seed_doc(pool.as_ref(), "catalog:b", "catalog").await;

        let removed = clear_source(pool.as_ref(), "catalog").await.expect("clear");
        assert_eq!(removed, 2);
        assert_eq!(
            count(pool.as_ref(), "SELECT COUNT(*) FROM rag_documents").await,
            0
        );
    }

    // ── Search ranking: prose wins over translation keys ──────────────────

    /// Inserts one chunk with an explicit embedding so the ranking can be
    /// driven directly, without an embedder or a similarity coincidence.
    async fn seed_chunk(pool: &SqlitePool, doc_id: &str, index: usize, embedding: &[f32]) {
        // Idempotent on the document: several chunks share one document.
        sqlx::query(
            "INSERT OR IGNORE INTO rag_documents (id, source, source_id, title, content, language)
             VALUES (?, ?, ?, 't', 'body', 'en')",
        )
        .bind(doc_id)
        .bind(doc_id.split(':').next().unwrap_or("feature"))
        .bind(doc_id)
        .execute(pool)
        .await
        .expect("seed document");
        sqlx::query(
            "INSERT INTO rag_chunks (id, document_id, chunk_index, content, embedding, token_count)
             VALUES (?, ?, ?, 'chunk body', ?, 2)",
        )
        .bind(format!("{doc_id}:{index}"))
        .bind(doc_id)
        .bind(index as i32)
        .bind(embedding_to_bytes(embedding).as_slice())
        .execute(pool)
        .await
        .expect("seed chunk");
    }

    /// The regression that made the assistant invent an SMB-share procedure on
    /// a real host: five near-identical i18n chunks beat the feature doc, and
    /// the prose that answers the question scored far lower because it is
    /// English while the question was French.
    #[tokio::test]
    async fn test_search_ranks_the_feature_doc_above_translation_keys() {
        let pool = memory_pool().await;
        let query = [1.0f32, 0.0, 0.0];

        // Translation keys scoring 0.95 each — the winning scores on the real
        // French question.
        for i in 0..5 {
            seed_chunk(pool.as_ref(), "i18n:fr:shares", i, &[0.95, 0.1, 0.0]).await;
        }
        // The prose that actually answers it scored 0.46: still the answer.
        seed_chunk(pool.as_ref(), "feature:shares", 0, &[0.46, 0.9, 0.0]).await;

        let hits = search_similar(pool.as_ref(), &query, 5)
            .await
            .expect("search");
        assert_eq!(
            hits.first().map(|h| h.document_id.as_str()),
            Some("feature:shares"),
            "the guide must reach the model even when a translation-key dump \
             scores much higher, got {:?}",
            hits.iter()
                .map(|h| (h.document_id.as_str(), h.score))
                .collect::<Vec<_>>()
        );
    }

    /// Translation keys still answer a question no guide covers, highest score
    /// first, and one document never repeats itself.
    #[tokio::test]
    async fn test_search_still_returns_translation_keys_when_no_prose_matches() {
        let pool = memory_pool().await;
        seed_chunk(pool.as_ref(), "i18n:de:shares", 0, &[0.8, 0.1, 0.0]).await;
        seed_chunk(pool.as_ref(), "i18n:de:shares", 1, &[0.7, 0.1, 0.0]).await;
        seed_chunk(pool.as_ref(), "i18n:de:tasks", 0, &[0.6, 0.1, 0.0]).await;

        let hits = search_similar(pool.as_ref(), &[1.0f32, 0.0, 0.0], 5)
            .await
            .expect("search");
        assert_eq!(hits.len(), 2, "one passage per document");
        assert_eq!(hits[0].document_id, "i18n:de:shares");
        assert_eq!(hits[1].document_id, "i18n:de:tasks");
        // Highest score first within a source.
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn test_source_tier_orders_documentation_before_catalog_before_keys() {
        assert_eq!(source_tier("feature:shares"), 0);
        assert_eq!(source_tier("catalog:baikal"), 1);
        assert_eq!(source_tier("i18n:fr:shares"), 2);
    }

    /// The bridge key: a section id *is* the guide id.
    #[test]
    fn test_document_section_names_the_screen() {
        assert_eq!(document_section("i18n:fr:shares"), "shares");
        assert_eq!(document_section("i18n:en:backup"), "backup");
        assert_eq!(document_section("feature:shares"), "shares");
        assert_eq!(document_section("bare"), "bare");
    }

    /// A non-English question embeds near the translation keys of the screen
    /// and far from the English guide, so the guide must be pulled in through
    /// its keys. Measured on a real host (2026-11-29): without this bridge a
    /// French SMB-share question returned five unrelated guides and never
    /// `feature:shares`.
    #[tokio::test]
    async fn test_search_retrieves_the_guide_named_by_a_translation_key() {
        let pool = memory_pool().await;
        // The question matches the French key dump strongly…
        seed_chunk(pool.as_ref(), "i18n:fr:shares", 0, &[0.95, 0.1, 0.0]).await;
        // …and some unrelated guides scored higher than the right one, which
        // is present but far behind (the real host: 0.46 against 0.51).
        seed_chunk(pool.as_ref(), "feature:settings", 0, &[0.60, 0.7, 0.0]).await;
        seed_chunk(
            pool.as_ref(),
            "feature:server-control",
            0,
            &[0.58, 0.75, 0.0],
        )
        .await;
        seed_chunk(pool.as_ref(), "feature:shares", 0, &[0.30, 0.95, 0.0]).await;

        let hits = search_similar(pool.as_ref(), &[1.0f32, 0.0, 0.0], 5)
            .await
            .expect("search");
        assert_eq!(
            hits.first().map(|h| h.document_id.as_str()),
            Some("feature:shares"),
            "the guide named by the matching translation keys must lead, got {:?}",
            hits.iter()
                .map(|h| (h.document_id.as_str(), h.score))
                .collect::<Vec<_>>()
        );
    }

    /// Same bridge, but the guide is absent from the index entirely: it must
    /// not be invented.
    #[tokio::test]
    async fn test_search_bridge_does_not_invent_an_unindexed_guide() {
        let pool = memory_pool().await;
        seed_chunk(pool.as_ref(), "i18n:fr:common", 0, &[0.95, 0.1, 0.0]).await;
        seed_chunk(pool.as_ref(), "feature:other", 0, &[0.4, 0.5, 0.0]).await;

        let hits = search_similar(pool.as_ref(), &[1.0f32, 0.0, 0.0], 5)
            .await
            .expect("search");
        assert!(
            hits.iter().all(|h| h.document_id != "feature:common"),
            "an unindexed guide must not appear"
        );
    }

    /// The guide must beat an app card too: on the real host `catalog:baikal`
    /// (0.53) outscored `feature:shares` (0.46) for an SMB-share question, and
    /// the assistant was handed the description of an unrelated app.
    #[tokio::test]
    async fn test_search_ranks_the_guide_above_an_unrelated_app_card() {
        let pool = memory_pool().await;
        seed_chunk(pool.as_ref(), "catalog:baikal", 0, &[0.53, 0.85, 0.0]).await;
        seed_chunk(
            pool.as_ref(),
            "catalog:home-assistant",
            0,
            &[0.51, 0.86, 0.0],
        )
        .await;
        seed_chunk(pool.as_ref(), "feature:shares", 0, &[0.46, 0.9, 0.0]).await;

        let hits = search_similar(pool.as_ref(), &[1.0f32, 0.0, 0.0], 5)
            .await
            .expect("search");
        assert_eq!(
            hits.first().map(|h| h.document_id.as_str()),
            Some("feature:shares")
        );
        // The app cards keep their own score order below it.
        assert_eq!(hits[1].document_id, "catalog:baikal");
        assert_eq!(hits[2].document_id, "catalog:home-assistant");
    }

    /// One long document must not consume the whole result set: `top_k` is the
    /// number of passages the model sees, so five chunks of the same document
    /// must not take all five slots.
    #[tokio::test]
    async fn test_search_caps_chunks_per_document() {
        let pool = memory_pool().await;
        let query = [1.0f32, 0.0, 0.0];

        for i in 0..6 {
            seed_chunk(pool.as_ref(), "feature:shares", i, &[0.95, 0.1, 0.0]).await;
        }
        seed_chunk(pool.as_ref(), "feature:storage", 0, &[0.50, 0.1, 0.0]).await;
        seed_chunk(pool.as_ref(), "feature:explorer", 0, &[0.40, 0.1, 0.0]).await;
        seed_chunk(pool.as_ref(), "feature:backup", 0, &[0.30, 0.1, 0.0]).await;

        let hits = search_similar(pool.as_ref(), &query, 5)
            .await
            .expect("search");
        let from_shares = hits
            .iter()
            .filter(|h| h.document_id == "feature:shares")
            .count();
        assert_eq!(
            from_shares, MAX_CHUNKS_PER_DOCUMENT,
            "one document must not exceed its cap"
        );
        // The freed slots went to other documents instead of being dropped.
        assert_eq!(hits.len(), 4, "four distinct documents were available");
        assert_eq!(hits[0].document_id, "feature:shares");
    }

    #[tokio::test]
    async fn test_search_still_drops_chunks_below_the_threshold() {
        let pool = memory_pool().await;
        // Orthogonal to the query — 0.0 similarity.
        seed_chunk(pool.as_ref(), "feature:unrelated", 0, &[0.0, 1.0, 0.0]).await;

        let hits = search_similar(pool.as_ref(), &[1.0f32, 0.0, 0.0], 5)
            .await
            .expect("search");
        assert!(hits.is_empty(), "an unrelated chunk is not a result");
    }
}

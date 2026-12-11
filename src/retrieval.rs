use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::workspace::Workspace;

#[cfg(not(unix))]
use crate::document::atomic_write;

const MAX_INDEX_FILES: usize = 2_000;
const MAX_CHUNK_CHARS: usize = 1_200;

#[derive(Clone, Debug)]
pub struct RetrievalConfig {
    pub host: String,
    pub model: String,
}

impl Default for RetrievalConfig {
    fn default() -> Self {
        Self {
            host: std::env::var("OLLAMA_HOST")
                .unwrap_or_else(|_| "http://127.0.0.1:11434".to_owned()),
            model: std::env::var("FORGE_EMBED_MODEL")
                .unwrap_or_else(|_| "nomic-embed-text".to_owned()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CodeChunk {
    pub path: PathBuf,
    pub relative_path: String,
    pub start_line: usize,
    pub end_line: usize,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct RankedChunk {
    pub chunk: CodeChunk,
    pub score: f32,
    pub exact: bool,
}

#[derive(Clone, Debug)]
pub struct SearchOutcome {
    pub results: Vec<RankedChunk>,
    pub model: String,
    pub indexed_files: usize,
    pub total_chunks: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredChunk {
    start_line: usize,
    end_line: usize,
    text: String,
    embedding: Vec<f32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredFile {
    path: String,
    hash: String,
    chunks: Vec<StoredChunk>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct IndexManifest {
    format_version: u32,
    workspace: PathBuf,
    model: String,
    files: Vec<StoredFile>,
}

pub fn chunk_text(relative_path: &str, text: &str) -> Vec<CodeChunk> {
    let lines: Vec<&str> = text.lines().collect();
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut current = String::new();

    let push_current = |end_exclusive: usize, chunks: &mut Vec<CodeChunk>, current: &mut String, start: &mut usize| {
        if !current.trim().is_empty() {
            chunks.push(CodeChunk {
                path: PathBuf::from(relative_path),
                relative_path: relative_path.to_owned(),
                start_line: *start + 1,
                end_line: end_exclusive,
                text: current.trim().to_owned(),
            });
        }
        current.clear();
        *start = end_exclusive;
    };

    for (index, line) in lines.iter().enumerate() {
        let declaration = is_declaration(line);
        if declaration && !current.trim().is_empty() {
            push_current(index, &mut chunks, &mut current, &mut start);
        }
        current.push_str(line);
        current.push('\n');
        if current.chars().count() >= MAX_CHUNK_CHARS {
            push_current(index + 1, &mut chunks, &mut current, &mut start);
        }
    }
    push_current(lines.len(), &mut chunks, &mut current, &mut start);
    chunks
}

pub(crate) fn is_declaration(line: &str) -> bool {
    let trimmed = line.trim_start();
    let mut words = trimmed.split(|character: char| !character.is_alphanumeric() && character != '_');
    let mut tokens = Vec::new();
    for _ in 0..4 {
        match words.next() {
            Some(word) if !word.is_empty() => tokens.push(word),
            _ => break,
        }
    }
    tokens.iter().any(|token| {
        matches!(
            *token,
            "fn"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "mod"
                | "type"
                | "const"
                | "static"
                | "class"
                | "def"
                | "function"
                | "interface"
                | "async"
        )
    }) && (trimmed.contains('(') || trimmed.contains('{') || trimmed.contains('='))
}

pub fn cosine(left: &[f32], right: &[f32]) -> f32 {
    if left.len() != right.len() || left.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut left_norm = 0.0f32;
    let mut right_norm = 0.0f32;
    for (a, b) in left.iter().zip(right) {
        dot += a * b;
        left_norm += a * a;
        right_norm += b * b;
    }
    if left_norm <= 0.0 || right_norm <= 0.0 {
        0.0
    } else {
        dot / (left_norm.sqrt() * right_norm.sqrt())
    }
}

fn tokenize(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn rank_chunks(
    query: &str,
    query_embedding: &[f32],
    chunks: Vec<(CodeChunk, Vec<f32>)>,
    limit: usize,
) -> Vec<RankedChunk> {
    let tokens = tokenize(query);
    let query_lower = query.trim().to_lowercase();
    let mut ranked: Vec<RankedChunk> = chunks
        .into_iter()
        .map(|(chunk, embedding)| {
            let semantic = cosine(query_embedding, &embedding);
            let lower = chunk.text.to_lowercase();
            let exact_terms = tokens
                .iter()
                .filter(|token| lower.contains(token.as_str()))
                .count();
            let lexical = if tokens.is_empty() {
                0.0
            } else {
                exact_terms as f32 / tokens.len() as f32
            };
            let phrase = !query_lower.is_empty() && lower.contains(&query_lower);
            let score = semantic + 0.45 * lexical + if phrase { 0.35 } else { 0.0 };
            RankedChunk {
                exact: exact_terms > 0 || phrase,
                chunk,
                score,
            }
        })
        .collect();
    ranked.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.chunk.relative_path.cmp(&right.chunk.relative_path))
            .then_with(|| left.chunk.start_line.cmp(&right.chunk.start_line))
    });
    ranked.truncate(limit.clamp(1, 50));
    ranked
}

pub fn search_codebase(workspace: &Workspace, query: &str, limit: usize) -> Result<SearchOutcome, String> {
    let root = default_store_root().ok_or_else(|| "no local retrieval storage directory is available".to_owned())?;
    search_codebase_with_store(workspace, query, limit, &root)
}

pub fn search_codebase_with_store(
    workspace: &Workspace,
    query: &str,
    limit: usize,
    store_root: &Path,
) -> Result<SearchOutcome, String> {
    if query.trim().is_empty() {
        return Err("query cannot be empty".to_owned());
    }
    let config = RetrievalConfig::default();
    let root = workspace
        .root()
        .canonicalize()
        .map_err(|error| format!("cannot resolve workspace: {error}"))?;
    let mut manifest = load_manifest(store_root, &root)
        .filter(|manifest| manifest.model == config.model && manifest.workspace == root)
        .unwrap_or(IndexManifest {
            format_version: 1,
            workspace: root.clone(),
            model: config.model.clone(),
            files: Vec::new(),
        });
    let mut stored_by_path: BTreeMap<String, StoredFile> = manifest
        .files
        .drain(..)
        .map(|file| (file.path.clone(), file))
        .collect();

    let files = workspace.list_all_files(MAX_INDEX_FILES)?;
    let mut changed: Vec<(String, Vec<CodeChunk>)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut dirty = manifest.model != config.model;

    for path in files {
        let relative = workspace.display_path(&path);
        seen.insert(relative.clone());
        let Ok(content) = workspace.read_file(&path) else {
            continue;
        };
        let hash = content_hash(&content);
        if let Some(stored) = stored_by_path.get(&relative) {
            if stored.hash == hash {
                continue;
            }
        }
        dirty = true;
        changed.push((relative.clone(), chunk_text(&relative, &content)));
        stored_by_path.insert(
            relative.clone(),
            StoredFile {
                path: relative,
                hash,
                chunks: Vec::new(),
            },
        );
    }
    if stored_by_path.keys().any(|path| !seen.contains(path)) {
        dirty = true;
        stored_by_path.retain(|path, _| seen.contains(path));
    }

    if !changed.is_empty() {
        let mut texts = Vec::new();
        let mut spans = Vec::new();
        for (relative, chunks) in &changed {
            let start = texts.len();
            texts.extend(chunks.iter().map(|chunk| chunk.text.clone()));
            spans.push((relative.clone(), start, texts.len()));
        }
        let embeddings = embed_texts(&config, &texts)?;
        for ((relative, chunks), (_, start, end)) in changed.iter().zip(spans) {
            let stored = stored_by_path
                .get_mut(relative)
                .ok_or_else(|| "internal index update lost a file".to_owned())?;
            stored.chunks = chunks
                .iter()
                .zip(&embeddings[start..end])
                .map(|(chunk, embedding)| StoredChunk {
                    start_line: chunk.start_line,
                    end_line: chunk.end_line,
                    text: chunk.text.clone(),
                    embedding: embedding.clone(),
                })
                .collect();
        }
    }

    manifest.files = stored_by_path.values().cloned().collect();
    manifest.files.sort_by(|left, right| left.path.cmp(&right.path));
    if dirty {
        save_manifest(store_root, &root, &manifest)?;
    }

    let total_chunks: usize = manifest.files.iter().map(|file| file.chunks.len()).sum();
    let indexed_files = manifest.files.len();
    let mut candidates = Vec::with_capacity(total_chunks);
    for file in &manifest.files {
        for stored in &file.chunks {
            candidates.push((
                CodeChunk {
                    path: root.join(&file.path),
                    relative_path: file.path.clone(),
                    start_line: stored.start_line,
                    end_line: stored.end_line,
                    text: stored.text.clone(),
                },
                stored.embedding.clone(),
            ));
        }
    }
    let query_embedding = embed_texts(&config, &[query.to_owned()])?
        .into_iter()
        .next()
        .ok_or_else(|| "embedding model returned no query vector".to_owned())?;
    let results = rank_chunks(query, &query_embedding, candidates, limit);
    Ok(SearchOutcome {
        results,
        model: config.model,
        indexed_files,
        total_chunks,
    })
}

fn embed_texts(config: &RetrievalConfig, inputs: &[String]) -> Result<Vec<Vec<f32>>, String> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|error| format!("failed to build embedding client: {error}"))?;
    let mut output = Vec::with_capacity(inputs.len());
    for batch in inputs.chunks(32) {
        let payload = serde_json::json!({"model": config.model, "input": batch});
        let response = client
            .post(embed_url(&config.host))
            .json(&payload)
            .send()
            .map_err(|error| format!("could not reach embeddings at {}: {error}", config.host))?;
        let status = response.status();
        let body = response
            .text()
            .map_err(|error| format!("failed to read embedding response: {error}"))?;
        if !status.is_success() {
            return Err(format!("embedding model returned HTTP {status}: {}", body.trim()));
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&body).map_err(|error| format!("invalid embedding JSON: {error}"))?;
        let embeddings = parsed["embeddings"]
            .as_array()
            .ok_or_else(|| "embedding response has no embeddings array".to_owned())?;
        if embeddings.len() != batch.len() {
            return Err("embedding model returned the wrong number of vectors".to_owned());
        }
        for embedding in embeddings {
            let vector = embedding
                .as_array()
                .ok_or_else(|| "embedding vector is not an array".to_owned())?
                .iter()
                .map(|value| {
                    value
                        .as_f64()
                        .map(|number| number as f32)
                        .ok_or_else(|| "embedding value is not numeric".to_owned())
                })
                .collect::<Result<Vec<f32>, String>>()?;
            output.push(vector);
        }
    }
    Ok(output)
}

fn embed_url(host: &str) -> String {
    let host = host.trim().trim_end_matches('/');
    if host.ends_with("/api") {
        format!("{host}/embed")
    } else {
        format!("{host}/api/embed")
    }
}

fn content_hash(content: &str) -> String {
    Sha256::digest(content.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn default_store_root() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("FORGE_DATA_DIR") {
        return Some(PathBuf::from(root).join("retrieval"));
    }
    ProjectDirs::from("dev", "Forge", "Forge")
        .map(|directories| directories.data_local_dir().join("retrieval"))
}

fn workspace_dir(store_root: &Path, workspace: &Path, create: bool) -> Result<PathBuf, String> {
    if create {
        ensure_private_dir(store_root)?;
    }
    let canonical_root = store_root
        .canonicalize()
        .map_err(|error| format!("failed to resolve retrieval directory: {error}"))?;
    let directory = canonical_root.join(workspace_key(workspace));
    if create {
        ensure_private_dir(&directory)?;
    } else if !directory.is_dir() {
        return Err("retrieval directory does not exist".to_owned());
    }
    if fs::symlink_metadata(&directory)
        .map_err(|error| error.to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("retrieval workspace directory is a symbolic link".to_owned());
    }
    let canonical = directory
        .canonicalize()
        .map_err(|error| format!("failed to resolve retrieval directory: {error}"))?;
    if canonical.parent() != Some(canonical_root.as_path()) {
        return Err("retrieval directory escapes the retrieval store".to_owned());
    }
    Ok(canonical)
}

fn load_manifest(store_root: &Path, workspace: &Path) -> Option<IndexManifest> {
    let directory = workspace_dir(store_root, workspace, false).ok()?;
    let path = directory.join("index.json");
    if fs::symlink_metadata(&path).ok()?.file_type().is_symlink() {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn save_manifest(store_root: &Path, workspace: &Path, manifest: &IndexManifest) -> Result<(), String> {
    let directory = workspace_dir(store_root, workspace, true)?;
    let path = directory.join("index.json");
    let text = serde_json::to_string_pretty(manifest)
        .map_err(|error| format!("failed to encode retrieval index: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|error| format!("failed to write retrieval index: {error}"))?;
        file.write_all(text.as_bytes())
            .map_err(|error| format!("failed to write retrieval index: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("failed to sync retrieval index: {error}"))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        atomic_write(&path, &text).map_err(|error| error.to_string())
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path)
        .map_err(|error| format!("failed to create retrieval directory: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("failed to restrict retrieval directory: {error}"))?;
    }
    Ok(())
}

fn workspace_key(workspace: &Path) -> String {
    Sha256::digest(workspace.to_string_lossy().as_bytes())[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(relative: &str, text: &str, embedding: Vec<f32>) -> (CodeChunk, Vec<f32>) {
        (
            CodeChunk {
                path: PathBuf::from(relative),
                relative_path: relative.to_owned(),
                start_line: 1,
                end_line: 1,
                text: text.to_owned(),
            },
            embedding,
        )
    }

    #[test]
    fn chunking_splits_declarations_and_caps_long_chunks() {
        let text = "fn one() {}\n\nfn two() {\nordinary\n}\n".repeat(2);
        let chunks = chunk_text("src/main.rs", &text);
        assert!(chunks.len() >= 4);
        assert!(chunks.iter().all(|chunk| chunk.text.chars().count() <= MAX_CHUNK_CHARS + 100));
        assert!(chunks.iter().any(|chunk| chunk.text.contains("fn one")));
    }

    #[test]
    fn ranking_combines_semantics_and_exact_terms() {
        let ranked = rank_chunks(
            "validate session token",
            &[1.0, 0.0],
            vec![
                chunk("src/billing.rs", "pub fn charge_card() {}", vec![0.0, 1.0]),
                chunk("src/auth.rs", "pub fn verify_session_token() {}", vec![0.9, 0.1]),
                chunk("src/cache.rs", "pub fn get_cached_token() {}", vec![1.0, 0.0]),
            ],
            3,
        );
        assert_eq!(ranked[0].chunk.relative_path, "src/auth.rs");
        assert!(ranked[0].exact);
    }

    #[test]
    fn cosine_handles_empty_and_dimension_mismatch() {
        assert_eq!(cosine(&[], &[]), 0.0);
        assert_eq!(cosine(&[1.0], &[1.0, 0.0]), 0.0);
        assert!((cosine(&[1.0, 0.0], &[1.0, 0.0]) - 1.0).abs() < 0.0001);
    }
}

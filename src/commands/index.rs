use crate::commands::catalog::{
    catalog_json_path, load_or_build_catalog, CatalogDocument, CatalogEntry, CatalogKind,
};
use crate::fs_utils::format_bytes;
use crate::registry::{atomic_write, RuntimeContext};
use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const INDEX_BIN_FILENAME: &str = "search_index.dcui";
pub const THIRD_PARTY_JSON_FILENAME: &str = "third_party.json";
pub const HOSTS_DIR_NAME: &str = "hosts";

const INDEX_MAGIC: &[u8; 4] = b"DCUI";
const INDEX_VERSION: u32 = 1;
const DEFAULT_VEC_DIM: usize = 256;
const MAX_VEC_DIM: usize = 8192;
const EMBED_MODE_LOCAL: &str = "local-hybrid-v1";
const EMBED_MODE_OPENAI: &str = "openai-compat";
const MAX_DOC_READ_BYTES: usize = 32 * 1024;
const MAX_SNIPPET_CHARS: usize = 240;
const FIXED_HEADER_BYTES: usize = 96;
const BM25_K1: f32 = 1.5;
const BM25_B: f32 = 0.75;
const RRF_K: f32 = 60.0;
const OPENAI_BATCH_SIZE: usize = 32;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP_IO_TIMEOUT: Duration = Duration::from_secs(30);

const CONCEPT_GROUPS: &[(&str, &[&str])] = &[
    (
        "c:model",
        &[
            "model",
            "models",
            "weight",
            "weights",
            "checkpoint",
            "checkpoints",
            "safetensors",
            "gguf",
            "llm",
            "slm",
            "diffusion",
            "lora",
            "vae",
            "모델",
            "가중치",
            "체크포인트",
        ],
    ),
    (
        "c:quant",
        &[
            "quantization",
            "quantize",
            "quantized",
            "quant",
            "bf16",
            "fp16",
            "fp8",
            "nvfp4",
            "fitq",
            "gguf",
            "awq",
            "int8",
            "int4",
            "양자화",
            "경량화",
        ],
    ),
    (
        "c:dataset",
        &[
            "dataset",
            "datasets",
            "corpus",
            "benchmark",
            "data",
            "parquet",
            "데이터셋",
            "데이터",
            "코퍼스",
        ],
    ),
    (
        "c:avatar",
        &[
            "avatar",
            "character",
            "humanoid",
            "persona",
            "face",
            "body",
            "아바타",
            "캐릭터",
        ],
    ),
    (
        "c:video",
        &[
            "video",
            "render",
            "keyframe",
            "animation",
            "ffmpeg",
            "media",
            "비디오",
            "영상",
            "렌더",
        ],
    ),
    (
        "c:audio",
        &[
            "audio",
            "speech",
            "voice",
            "stt",
            "tts",
            "sound",
            "음성",
            "오디오",
        ],
    ),
    (
        "c:vision",
        &[
            "vision",
            "image",
            "segmentation",
            "tracking",
            "camera",
            "ocular",
            "pupil",
            "비전",
            "이미지",
        ],
    ),
    (
        "c:code",
        &[
            "code",
            "project",
            "repo",
            "repository",
            "source",
            "git",
            "rust",
            "typescript",
            "코드",
            "저장소",
            "프로젝트",
        ],
    ),
    (
        "c:component",
        &[
            "component",
            "components",
            "library",
            "module",
            "crate",
            "sdk",
            "컴포넌트",
            "모듈",
            "라이브러리",
        ],
    ),
    (
        "c:archive",
        &[
            "archive",
            "archives",
            "backup",
            "cold",
            "snapshot",
            "아카이브",
            "백업",
        ],
    ),
    (
        "c:third_party",
        &[
            "third_party",
            "thirdparty",
            "vendor",
            "vendored",
            "external",
            "paper",
            "concept",
            "서드파티",
            "외부",
            "논문",
        ],
    ),
    (
        "c:runtime",
        &[
            "runtime",
            "worker",
            "daemon",
            "broker",
            "server",
            "agent",
            "런타임",
            "서버",
            "워커",
            "에이전트",
        ],
    ),
    (
        "c:search",
        &[
            "search",
            "index",
            "vector",
            "embedding",
            "bm25",
            "hybrid",
            "fulltext",
            "검색",
            "인덱스",
            "벡터",
            "임베딩",
        ],
    ),
    (
        "c:gpu",
        &[
            "gpu",
            "cuda",
            "vram",
            "inference",
            "training",
            "추론",
            "학습",
        ],
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ValueEnum, Default)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    #[default]
    Hybrid,
    Fulltext,
    Vector,
}

impl SearchMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SearchMode::Hybrid => "hybrid",
            SearchMode::Fulltext => "fulltext",
            SearchMode::Vector => "vector",
        }
    }
}

impl fmt::Display for SearchMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedDoc {
    pub id: String,
    pub kind: String,
    pub domain: String,
    pub category: String,
    pub name: String,
    pub host: String,
    pub tier: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    pub primary_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle_status: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub used_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub snippet: String,
}

#[derive(Debug, Clone, Default)]
pub struct IndexBuildOptions {
    pub apply: bool,
    pub embed_url: Option<String>,
    pub embed_model: Option<String>,
    pub vec_dim: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexBuildReport {
    pub applied: bool,
    pub index_path: PathBuf,
    pub doc_count: usize,
    pub vocab_count: usize,
    pub vec_dim: usize,
    pub embed_mode: String,
    pub catalog_sha256: String,
    pub created_at_epoch: u64,
    pub index_bytes: u64,
    pub elapsed_ms: u64,
    pub third_party_count: usize,
    pub federated_hosts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexStatusReport {
    pub index_path: PathBuf,
    pub exists: bool,
    pub valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub version: u32,
    pub doc_count: usize,
    pub vocab_count: usize,
    pub vec_dim: usize,
    pub embed_mode: String,
    pub catalog_sha256: String,
    pub created_at_epoch: u64,
    pub index_bytes: u64,
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexPathReport {
    pub index_path: PathBuf,
    pub catalog_path: PathBuf,
    pub third_party_path: PathBuf,
    pub hosts_dir: PathBuf,
    pub exists: bool,
    pub index_bytes: u64,
}

fn default_top_k() -> usize {
    15
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchOptions {
    pub query: String,
    #[serde(default)]
    pub mode: SearchMode,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub domain: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub quantization: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default = "default_top_k")]
    pub top_k: usize,
    #[serde(default)]
    pub embed_url: Option<String>,
    #[serde(default)]
    pub embed_model: Option<String>,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            query: String::new(),
            mode: SearchMode::Hybrid,
            kind: None,
            domain: None,
            host: None,
            tier: None,
            quantization: None,
            category: None,
            top_k: default_top_k(),
            embed_url: None,
            embed_model: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub rank: usize,
    pub score: f32,
    pub bm25_score: f32,
    pub vector_score: f32,
    pub exact_boost: f32,
    pub doc: IndexedDoc,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub query: String,
    pub mode: SearchMode,
    pub loaded_from_index: bool,
    pub embed_mode: String,
    pub total_docs: usize,
    pub matched_docs: usize,
    pub elapsed_ms: u64,
    pub hits: Vec<SearchHit>,
}

#[derive(Debug, Clone)]
struct IndexHeader {
    version: u32,
    doc_count: usize,
    vocab_count: usize,
    vec_dim: usize,
    created_at_epoch: u64,
    avgdl: f32,
    section1_offset: usize,
    section2_offset: usize,
    section3_offset: usize,
    file_len: usize,
    payload_sha256: [u8; 32],
    embed_mode: String,
    catalog_sha256: String,
}

#[derive(Debug, Clone)]
struct DocFastHeader {
    kind_idx: u32,
    domain_idx: u32,
    host_idx: u32,
    tier_idx: u32,
    quant_idx: u32,
    category_idx: u32,
    name_lower: String,
    id_lower: String,
    json_offset: usize,
    json_len: usize,
}

/// Low-RSS offset-indexed binary reader for `search_index.dcui`.
/// Holds the validated binary payload in a single buffer and parses only the
/// compact filter directory on load; postings and quantized vectors are read
/// directly from byte slices, and full `IndexedDoc` JSON is decoded only for
/// the final top-K hits.
#[derive(Debug, Clone)]
pub struct LoadedSearchIndex {
    bytes: Vec<u8>,
    header: IndexHeader,
    source_path: Option<PathBuf>,
    source_mtime: Option<SystemTime>,
    doc_lens_offset: usize,
    vocab_offsets_start: usize,
    vocab_blob_start: usize,
    docs_json_blob_start: usize,
    string_pool: Vec<String>,
    string_lookup: HashMap<String, u32>,
    doc_headers: Vec<DocFastHeader>,
}

impl LoadedSearchIndex {
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let meta = fs::metadata(path)
            .with_context(|| format!("failed to stat search index {}", path.display()))?;
        let mtime = meta.modified().ok();
        let bytes = fs::read(path)
            .with_context(|| format!("failed to read search index {}", path.display()))?;
        let mut idx = Self::load_from_bytes(bytes)
            .with_context(|| format!("invalid or corrupted search index {}", path.display()))?;
        idx.source_path = Some(path.to_path_buf());
        idx.source_mtime = mtime;
        Ok(idx)
    }

    pub fn load_from_bytes(bytes: Vec<u8>) -> Result<Self> {
        let header = parse_and_validate_header(&bytes)?;

        // Verify SHA-256 over the entire payload (Sections 1..=3)
        let mut hasher = Sha256::new();
        hasher.update(&bytes[header.section1_offset..header.file_len]);
        let actual_hash = hasher.finalize();
        if actual_hash.as_slice() != header.payload_sha256 {
            bail!("search index payload SHA-256 mismatch (corrupted file)");
        }

        // Validate Section 1 (BM25 Inverted Index)
        let doc_lens_offset = header.section1_offset;
        let doc_lens_bytes = header
            .doc_count
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("doc_lens size overflow"))?;
        let vocab_offsets_start = doc_lens_offset
            .checked_add(doc_lens_bytes)
            .ok_or_else(|| anyhow::anyhow!("vocab_offsets_start overflow"))?;
        let vocab_offsets_bytes = header
            .vocab_count
            .checked_mul(4)
            .ok_or_else(|| anyhow::anyhow!("vocab_offsets size overflow"))?;
        let vocab_blob_start = vocab_offsets_start
            .checked_add(vocab_offsets_bytes)
            .ok_or_else(|| anyhow::anyhow!("vocab_blob_start overflow"))?;
        if vocab_blob_start > header.section2_offset {
            bail!("section 1 exceeds section 2 boundary");
        }

        // Spot-validate vocab offset boundaries
        let vocab_blob_len = header.section2_offset - vocab_blob_start;
        let mut prev_off: Option<usize> = None;
        for i in 0..header.vocab_count {
            let off = read_u32_le(&bytes, vocab_offsets_start + i * 4)? as usize;
            if off >= vocab_blob_len {
                bail!("vocab offset {} out of bounds", i);
            }
            if let Some(p) = prev_off {
                if off <= p {
                    bail!("vocab offsets are not strictly increasing at {}", i);
                }
            }
            let rec_pos = vocab_blob_start + off;
            let term_len = read_u16_le(&bytes, rec_pos)? as usize;
            let term_end = rec_pos + 2 + term_len;
            if term_end + 4 > header.section2_offset {
                bail!("vocab term record {} truncated", i);
            }
            let posting_count = read_u32_le(&bytes, term_end)? as usize;
            let postings_bytes = posting_count
                .checked_mul(6)
                .ok_or_else(|| anyhow::anyhow!("postings size overflow"))?;
            if term_end + 4 + postings_bytes > header.section2_offset {
                bail!("vocab postings {} exceed section 1 boundary", i);
            }
            prev_off = Some(off);
        }

        // Validate Section 2 (Quantized i8 Dense Vector Shard)
        let stride = 4usize
            .checked_add(header.vec_dim)
            .ok_or_else(|| anyhow::anyhow!("vector stride overflow"))?;
        let expected_sec2_bytes = header
            .doc_count
            .checked_mul(stride)
            .ok_or_else(|| anyhow::anyhow!("section 2 size overflow"))?;
        let actual_sec2_bytes = header.section3_offset - header.section2_offset;
        if actual_sec2_bytes != expected_sec2_bytes {
            bail!(
                "section 2 byte length mismatch: expected {}, found {}",
                expected_sec2_bytes,
                actual_sec2_bytes
            );
        }

        // Parse and validate Section 3 (String Pool + Doc Fast Headers + JSON Blob)
        let mut cursor = header.section3_offset;
        let pool_count = read_u32_le(&bytes, cursor)? as usize;
        cursor += 4;

        let mut string_pool = Vec::with_capacity(pool_count);
        let mut string_lookup = HashMap::with_capacity(pool_count);
        for i in 0..pool_count {
            let slen = read_u16_le(&bytes, cursor)? as usize;
            cursor += 2;
            if cursor + slen > header.file_len {
                bail!("string pool entry {} truncated", i);
            }
            let s = std::str::from_utf8(&bytes[cursor..cursor + slen])
                .with_context(|| format!("invalid UTF-8 in string pool entry {}", i))?
                .to_string();
            cursor += slen;
            string_lookup.insert(s.clone(), i as u32);
            string_pool.push(s);
        }

        let mut doc_headers = Vec::with_capacity(header.doc_count);
        for d in 0..header.doc_count {
            if cursor + 24 > header.file_len {
                bail!("doc header {} truncated", d);
            }
            let kind_idx = read_u32_le(&bytes, cursor)?;
            let domain_idx = read_u32_le(&bytes, cursor + 4)?;
            let host_idx = read_u32_le(&bytes, cursor + 8)?;
            let tier_idx = read_u32_le(&bytes, cursor + 12)?;
            let quant_idx = read_u32_le(&bytes, cursor + 16)?;
            let category_idx = read_u32_le(&bytes, cursor + 20)?;
            cursor += 24;

            for &(label, idx_val) in &[
                ("kind", kind_idx),
                ("domain", domain_idx),
                ("host", host_idx),
                ("tier", tier_idx),
                ("category", category_idx),
            ] {
                if (idx_val as usize) >= pool_count {
                    bail!("doc {} {} pool index out of range", d, label);
                }
            }
            if quant_idx != u32::MAX && (quant_idx as usize) >= pool_count {
                bail!("doc {} quantization pool index out of range", d);
            }

            let name_len = read_u16_le(&bytes, cursor)? as usize;
            cursor += 2;
            if cursor + name_len > header.file_len {
                bail!("doc {} name_lower truncated", d);
            }
            let name_lower = std::str::from_utf8(&bytes[cursor..cursor + name_len])
                .with_context(|| format!("invalid UTF-8 in doc {} name_lower", d))?
                .to_string();
            cursor += name_len;

            let id_len = read_u16_le(&bytes, cursor)? as usize;
            cursor += 2;
            if cursor + id_len + 8 > header.file_len {
                bail!("doc {} id_lower/json_span truncated", d);
            }
            let id_lower = std::str::from_utf8(&bytes[cursor..cursor + id_len])
                .with_context(|| format!("invalid UTF-8 in doc {} id_lower", d))?
                .to_string();
            cursor += id_len;

            let json_offset = read_u32_le(&bytes, cursor)? as usize;
            let json_len = read_u32_le(&bytes, cursor + 4)? as usize;
            cursor += 8;

            doc_headers.push(DocFastHeader {
                kind_idx,
                domain_idx,
                host_idx,
                tier_idx,
                quant_idx,
                category_idx,
                name_lower,
                id_lower,
                json_offset,
                json_len,
            });
        }

        let docs_json_blob_start = cursor;
        let docs_json_blob_len = header.file_len - docs_json_blob_start;
        for (d, dh) in doc_headers.iter().enumerate() {
            let end = dh
                .json_offset
                .checked_add(dh.json_len)
                .ok_or_else(|| anyhow::anyhow!("doc {} json span overflow", d))?;
            if end > docs_json_blob_len {
                bail!("doc {} json span exceeds file boundary", d);
            }
        }

        Ok(Self {
            bytes,
            header,
            source_path: None,
            source_mtime: None,
            doc_lens_offset,
            vocab_offsets_start,
            vocab_blob_start,
            docs_json_blob_start,
            string_pool,
            string_lookup,
            doc_headers,
        })
    }

    pub fn version(&self) -> u32 {
        self.header.version
    }

    pub fn doc_count(&self) -> usize {
        self.header.doc_count
    }

    pub fn vocab_count(&self) -> usize {
        self.header.vocab_count
    }

    pub fn vec_dim(&self) -> usize {
        self.header.vec_dim
    }

    pub fn embed_mode(&self) -> &str {
        &self.header.embed_mode
    }

    pub fn catalog_sha256(&self) -> &str {
        &self.header.catalog_sha256
    }

    pub fn created_at_epoch(&self) -> u64 {
        self.header.created_at_epoch
    }

    pub fn byte_len(&self) -> usize {
        self.bytes.len()
    }

    pub fn source_mtime(&self) -> Option<SystemTime> {
        self.source_mtime
    }

    pub fn is_fresh_on_disk(&self) -> bool {
        let Some(ref path) = self.source_path else {
            return false;
        };
        let Ok(meta) = fs::metadata(path) else {
            return false;
        };
        meta.modified().ok() == self.source_mtime
    }

    pub fn decode_doc(&self, doc_idx: usize) -> Result<IndexedDoc> {
        let dh = self
            .doc_headers
            .get(doc_idx)
            .ok_or_else(|| anyhow::anyhow!("doc_idx {} out of range", doc_idx))?;
        let start = self.docs_json_blob_start + dh.json_offset;
        let end = start + dh.json_len;
        serde_json::from_slice(&self.bytes[start..end])
            .with_context(|| format!("failed to decode IndexedDoc {}", doc_idx))
    }

    pub fn search(&self, opts: &SearchOptions) -> Result<SearchResponse> {
        let started = Instant::now();
        let top_k = if opts.top_k == 0 {
            default_top_k()
        } else {
            opts.top_k
        };

        let eligible = self.build_eligibility_mask(opts);
        let query_trimmed = opts.query.trim();
        let query_lc = query_trimmed.to_lowercase();

        if query_trimmed.is_empty() {
            let mut indices: Vec<usize> = eligible
                .iter()
                .enumerate()
                .filter_map(|(i, &ok)| ok.then_some(i))
                .collect();
            let matched_docs = indices.len();
            indices.truncate(top_k);
            let mut hits = Vec::with_capacity(indices.len());
            for (pos, doc_idx) in indices.into_iter().enumerate() {
                hits.push(SearchHit {
                    rank: pos + 1,
                    score: 1.0,
                    bm25_score: 0.0,
                    vector_score: 0.0,
                    exact_boost: 0.0,
                    doc: self.decode_doc(doc_idx)?,
                });
            }
            return Ok(SearchResponse {
                query: opts.query.clone(),
                mode: opts.mode,
                loaded_from_index: self.source_path.is_some(),
                embed_mode: self.header.embed_mode.clone(),
                total_docs: self.header.doc_count,
                matched_docs,
                elapsed_ms: started.elapsed().as_millis() as u64,
                hits,
            });
        }

        let n = self.header.doc_count;
        let mut exact_boosts = vec![0.0_f32; n];
        for (i, dh) in self.doc_headers.iter().enumerate() {
            if !eligible[i] {
                continue;
            }
            exact_boosts[i] = compute_exact_boost(&query_lc, &dh.name_lower, &dh.id_lower);
        }

        let mut bm25_scores = vec![0.0_f32; n];
        if matches!(opts.mode, SearchMode::Hybrid | SearchMode::Fulltext) {
            self.score_bm25(query_trimmed, &eligible, &mut bm25_scores)?;
        }

        let mut vec_scores = vec![0.0_f32; n];
        if matches!(opts.mode, SearchMode::Hybrid | SearchMode::Vector) && n > 0 {
            if let Some(qvec) = self.embed_query_vector(query_trimmed, opts)? {
                self.score_vectors(&qvec, &eligible, &mut vec_scores);
            }
        }

        let mut ranked: Vec<(usize, f32)> = Vec::new();
        match opts.mode {
            SearchMode::Fulltext => {
                for i in 0..n {
                    if !eligible[i] {
                        continue;
                    }
                    if bm25_scores[i] > 0.0 || exact_boosts[i] > 0.0 {
                        let s = bm25_scores[i] + exact_boosts[i] * 10.0;
                        ranked.push((i, s));
                    }
                }
                ranked.sort_by(|&(ia, sa), &(ib, sb)| {
                    sb.total_cmp(&sa)
                        .then_with(|| self.doc_headers[ia].id_lower.cmp(&self.doc_headers[ib].id_lower))
                });
            }
            SearchMode::Vector => {
                for i in 0..n {
                    if !eligible[i] {
                        continue;
                    }
                    if vec_scores[i] > 0.05 || exact_boosts[i] > 0.0 {
                        let s = vec_scores[i] + exact_boosts[i] * 0.25;
                        ranked.push((i, s));
                    }
                }
                ranked.sort_by(|&(ia, sa), &(ib, sb)| {
                    sb.total_cmp(&sa)
                        .then_with(|| self.doc_headers[ia].id_lower.cmp(&self.doc_headers[ib].id_lower))
                });
            }
            SearchMode::Hybrid => {
                let mut bm25_order: Vec<usize> = (0..n)
                    .filter(|&i| eligible[i] && bm25_scores[i] > 0.0)
                    .collect();
                bm25_order.sort_by(|&ia, &ib| {
                    bm25_scores[ib]
                        .total_cmp(&bm25_scores[ia])
                        .then_with(|| self.doc_headers[ia].id_lower.cmp(&self.doc_headers[ib].id_lower))
                });

                let mut vec_order: Vec<usize> = (0..n)
                    .filter(|&i| eligible[i] && vec_scores[i] > 0.05)
                    .collect();
                vec_order.sort_by(|&ia, &ib| {
                    vec_scores[ib]
                        .total_cmp(&vec_scores[ia])
                        .then_with(|| self.doc_headers[ia].id_lower.cmp(&self.doc_headers[ib].id_lower))
                });

                let mut bm25_rank = vec![0usize; n];
                for (pos, &doc_idx) in bm25_order.iter().enumerate() {
                    bm25_rank[doc_idx] = pos + 1;
                }
                let mut vec_rank = vec![0usize; n];
                for (pos, &doc_idx) in vec_order.iter().enumerate() {
                    vec_rank[doc_idx] = pos + 1;
                }

                for i in 0..n {
                    if !eligible[i] {
                        continue;
                    }
                    let rb = bm25_rank[i];
                    let rv = vec_rank[i];
                    if rb == 0 && rv == 0 && exact_boosts[i] == 0.0 {
                        continue;
                    }
                    let mut rrf = 0.0_f32;
                    if rb > 0 {
                        rrf += 1.0 / (RRF_K + rb as f32);
                    }
                    if rv > 0 {
                        rrf += 1.0 / (RRF_K + rv as f32);
                    }
                    rrf += exact_boosts[i] * 0.02;
                    ranked.push((i, rrf));
                }
                ranked.sort_by(|&(ia, sa), &(ib, sb)| {
                    sb.total_cmp(&sa)
                        .then_with(|| bm25_scores[ib].total_cmp(&bm25_scores[ia]))
                        .then_with(|| vec_scores[ib].total_cmp(&vec_scores[ia]))
                        .then_with(|| self.doc_headers[ia].id_lower.cmp(&self.doc_headers[ib].id_lower))
                });
            }
        }

        let matched_docs = ranked.len();
        ranked.truncate(top_k);

        let mut hits = Vec::with_capacity(ranked.len());
        for (pos, (doc_idx, score)) in ranked.into_iter().enumerate() {
            hits.push(SearchHit {
                rank: pos + 1,
                score,
                bm25_score: bm25_scores[doc_idx],
                vector_score: vec_scores[doc_idx],
                exact_boost: exact_boosts[doc_idx],
                doc: self.decode_doc(doc_idx)?,
            });
        }

        Ok(SearchResponse {
            query: opts.query.clone(),
            mode: opts.mode,
            loaded_from_index: self.source_path.is_some(),
            embed_mode: self.header.embed_mode.clone(),
            total_docs: self.header.doc_count,
            matched_docs,
            elapsed_ms: started.elapsed().as_millis() as u64,
            hits,
        })
    }

    fn resolve_filter_pool_id(&self, filter: Option<&str>) -> FilterMatch {
        let Some(raw) = filter.map(str::trim).filter(|s| !s.is_empty()) else {
            return FilterMatch::Any;
        };
        let lc = raw.to_ascii_lowercase();
        match self.string_lookup.get(&lc) {
            Some(&id) => FilterMatch::Exact(id),
            None => FilterMatch::Impossible,
        }
    }

    fn build_eligibility_mask(&self, opts: &SearchOptions) -> Vec<bool> {
        let f_kind = self.resolve_filter_pool_id(opts.kind.as_deref());
        let f_domain = self.resolve_filter_pool_id(opts.domain.as_deref());
        let f_host = self.resolve_filter_pool_id(opts.host.as_deref());
        let f_tier = self.resolve_filter_pool_id(opts.tier.as_deref());
        let f_quant = self.resolve_filter_pool_id(opts.quantization.as_deref());
        let f_cat = self.resolve_filter_pool_id(opts.category.as_deref());

        if matches!(f_kind, FilterMatch::Impossible)
            || matches!(f_domain, FilterMatch::Impossible)
            || matches!(f_host, FilterMatch::Impossible)
            || matches!(f_tier, FilterMatch::Impossible)
            || matches!(f_quant, FilterMatch::Impossible)
            || matches!(f_cat, FilterMatch::Impossible)
        {
            return vec![false; self.header.doc_count];
        }

        self.doc_headers
            .iter()
            .map(|dh| {
                f_kind.matches(dh.kind_idx)
                    && f_domain.matches(dh.domain_idx)
                    && f_host.matches(dh.host_idx)
                    && f_tier.matches(dh.tier_idx)
                    && f_quant.matches(dh.quant_idx)
                    && f_cat.matches(dh.category_idx)
            })
            .collect()
    }

    fn score_bm25(&self, query: &str, eligible: &[bool], out_scores: &mut [f32]) -> Result<()> {
        if self.header.doc_count == 0 || self.header.vocab_count == 0 {
            return Ok(());
        }
        let tokens = tokenize(query);
        if tokens.is_empty() {
            return Ok(());
        }
        let mut unique_tokens: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for tok in tokens {
            if seen.insert(tok.clone()) {
                unique_tokens.push(tok);
            }
        }

        let n_docs = self.header.doc_count as f32;
        let avgdl = if self.header.avgdl > 0.0 {
            self.header.avgdl
        } else {
            1.0
        };

        for tok in &unique_tokens {
            let Some((postings_start, posting_count)) = self.find_term_postings(tok.as_bytes())?
            else {
                continue;
            };
            let df = posting_count as f32;
            let idf = (((n_docs - df + 0.5) / (df + 0.5)) + 1.0).ln();
            for p in 0..posting_count {
                let off = postings_start + p * 6;
                let doc_idx = read_u32_le(&self.bytes, off)? as usize;
                if doc_idx >= self.header.doc_count || !eligible[doc_idx] {
                    continue;
                }
                let tf = read_u16_le(&self.bytes, off + 4)? as f32;
                let dl = read_u32_le(&self.bytes, self.doc_lens_offset + doc_idx * 4)? as f32;
                let denom = tf + BM25_K1 * (1.0 - BM25_B + BM25_B * (dl / avgdl));
                if denom > 0.0 {
                    out_scores[doc_idx] += idf * (tf * (BM25_K1 + 1.0)) / denom;
                }
            }
        }
        Ok(())
    }

    fn find_term_postings(&self, needle: &[u8]) -> Result<Option<(usize, usize)>> {
        let mut lo = 0usize;
        let mut hi = self.header.vocab_count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let rel_off = read_u32_le(&self.bytes, self.vocab_offsets_start + mid * 4)? as usize;
            let pos = self.vocab_blob_start + rel_off;
            let term_len = read_u16_le(&self.bytes, pos)? as usize;
            let term_bytes = &self.bytes[pos + 2..pos + 2 + term_len];
            match term_bytes.cmp(needle) {
                std::cmp::Ordering::Equal => {
                    let count = read_u32_le(&self.bytes, pos + 2 + term_len)? as usize;
                    return Ok(Some((pos + 2 + term_len + 4, count)));
                }
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
            }
        }
        Ok(None)
    }

    fn embed_query_vector(
        &self,
        query: &str,
        opts: &SearchOptions,
    ) -> Result<Option<Vec<f32>>> {
        if self.header.embed_mode == EMBED_MODE_OPENAI {
            let Some(ref url) = opts.embed_url else {
                return Ok(None);
            };
            let model = opts
                .embed_model
                .as_deref()
                .unwrap_or("text-embedding-3-small");
            let mut vecs = fetch_openai_embeddings(url, model, &[query.to_string()])?;
            let qv = vecs
                .pop()
                .ok_or_else(|| anyhow::anyhow!("embedding endpoint returned empty vector"))?;
            if qv.len() != self.header.vec_dim {
                bail!(
                    "query embedding dim {} does not match index dim {}",
                    qv.len(),
                    self.header.vec_dim
                );
            }
            Ok(Some(l2_normalize(qv)))
        } else {
            Ok(Some(embed_local_hybrid_query(query, self.header.vec_dim)))
        }
    }

    fn score_vectors(&self, qvec: &[f32], eligible: &[bool], out_scores: &mut [f32]) {
        let dim = self.header.vec_dim;
        let stride = 4 + dim;
        for (doc_idx, &is_ok) in eligible.iter().enumerate() {
            if !is_ok {
                continue;
            }
            let base = self.header.section2_offset + doc_idx * stride;
            let scale = f32::from_le_bytes([
                self.bytes[base],
                self.bytes[base + 1],
                self.bytes[base + 2],
                self.bytes[base + 3],
            ]);
            if scale == 0.0 {
                continue;
            }
            let qbytes = &self.bytes[base + 4..base + 4 + dim];
            let mut dot = 0.0_f32;
            for (&qf, &db) in qvec.iter().zip(qbytes.iter()) {
                dot += qf * ((db as i8) as f32);
            }
            out_scores[doc_idx] = dot * scale;
        }
    }

    pub fn string_pool_len(&self) -> usize {
        self.string_pool.len()
    }
}

#[derive(Debug, Clone, Copy)]
enum FilterMatch {
    Any,
    Exact(u32),
    Impossible,
}

impl FilterMatch {
    fn matches(self, value: u32) -> bool {
        match self {
            FilterMatch::Any => true,
            FilterMatch::Exact(target) => value == target,
            FilterMatch::Impossible => false,
        }
    }
}

pub fn search_index_path(ctx: &RuntimeContext) -> PathBuf {
    ctx.registry_dir.join(INDEX_BIN_FILENAME)
}

pub fn third_party_registry_path(ctx: &RuntimeContext) -> PathBuf {
    ctx.registry_dir.join(THIRD_PARTY_JSON_FILENAME)
}

pub fn hosts_registry_dir(ctx: &RuntimeContext) -> PathBuf {
    ctx.registry_dir.join(HOSTS_DIR_NAME)
}

/// Auto-detects canonical model quantization tags from name, path, or tags.
/// Distinct quantizations (`BF16`, `FP8`, `NVFP4`, `FITQ`, `GGUF`, `AWQ`, `INT8`, `INT4`, `FP16`)
/// are treated as distinct model entries.
pub fn detect_quantization(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    let tokens = split_ascii_quant_tokens(text);
    const RULES: &[(&str, &str)] = &[
        ("nvfp4", "NVFP4"),
        ("fitq", "FITQ"),
        ("gguf", "GGUF"),
        ("awq", "AWQ"),
        ("bf16", "BF16"),
        ("bfloat16", "BF16"),
        ("fp8", "FP8"),
        ("fp16", "FP16"),
        ("float16", "FP16"),
        ("int8", "INT8"),
        ("int4", "INT4"),
    ];
    for &(prefix, canonical) in RULES {
        for tok in &tokens {
            if tok == prefix || tok.starts_with(prefix) {
                return Some(canonical.to_string());
            }
        }
    }
    None
}

fn split_ascii_quant_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            push_camel_and_whole(&cur, &mut out);
            cur.clear();
        }
    }
    if !cur.is_empty() {
        push_camel_and_whole(&cur, &mut out);
    }
    out
}

fn push_camel_and_whole(seg: &str, out: &mut Vec<String>) {
    let parts = split_camel_case(seg);
    let whole = seg.to_ascii_lowercase();
    if parts.len() > 1 {
        for p in parts {
            out.push(p);
        }
    }
    out.push(whole);
}

/// UTF-8 tokenizer splitting ASCII words, snake_case, camelCase, path segments,
/// and Korean/CJK 2-gram shingles (plus full short runs for exact match boost).
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut ascii_buf = String::new();
    let mut cjk_buf: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        let parts = split_camel_case(buf);
        let whole = buf.to_ascii_lowercase();
        if parts.len() > 1 {
            for p in &parts {
                if !p.is_empty() && p.len() <= 64 {
                    out.push(p.clone());
                }
            }
        }
        if !whole.is_empty() && whole.len() <= 64 {
            out.push(whole);
        }
        buf.clear();
    };

    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<String>| {
        if buf.is_empty() {
            return;
        }
        if buf.len() == 1 {
            out.push(buf[0].to_string());
        } else {
            if buf.len() <= 16 {
                let full: String = buf.iter().collect();
                out.push(full);
            }
            for win in buf.windows(2) {
                let mut s = String::with_capacity(6);
                s.push(win[0]);
                s.push(win[1]);
                out.push(s);
            }
        }
        buf.clear();
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_buf, &mut tokens);
            ascii_buf.push(ch);
        } else if is_cjk_or_hangul(ch) {
            flush_ascii(&mut ascii_buf, &mut tokens);
            cjk_buf.push(ch);
        } else if ch.is_alphabetic() {
            // Non-ASCII, non-CJK scripts (e.g., accented Latin, Cyrillic)
            flush_cjk(&mut cjk_buf, &mut tokens);
            for lc in ch.to_lowercase() {
                ascii_buf.push(lc);
            }
        } else {
            flush_ascii(&mut ascii_buf, &mut tokens);
            flush_cjk(&mut cjk_buf, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_buf, &mut tokens);
    flush_cjk(&mut cjk_buf, &mut tokens);

    tokens
}

fn split_camel_case(seg: &str) -> Vec<String> {
    let chars: Vec<char> = seg.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut cur = String::new();
    for i in 0..chars.len() {
        let c = chars[i];
        if i > 0 {
            let prev = chars[i - 1];
            let next = chars.get(i + 1).copied();
            let boundary = (prev.is_ascii_lowercase() && c.is_ascii_uppercase())
                || (prev.is_ascii_digit() && c.is_ascii_uppercase())
                || (prev.is_ascii_uppercase()
                    && c.is_ascii_uppercase()
                    && next.is_some_and(|n| n.is_ascii_lowercase()));
            if boundary && !cur.is_empty() {
                parts.push(cur.to_ascii_lowercase());
                cur.clear();
            }
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        parts.push(cur.to_ascii_lowercase());
    }
    parts
}

fn is_cjk_or_hangul(ch: char) -> bool {
    matches!(
        ch,
        '\u{AC00}'..='\u{D7A3}'
            | '\u{1100}'..='\u{11FF}'
            | '\u{3130}'..='\u{318F}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3040}'..='\u{30FF}'
    )
}

pub fn run_index_build(
    ctx: &RuntimeContext,
    opts: &IndexBuildOptions,
) -> Result<IndexBuildReport> {
    let started = Instant::now();
    let built = build_index_artifacts(ctx, opts)?;
    let index_path = search_index_path(ctx);

    if opts.apply {
        atomic_write(&index_path, &built.bytes)?;
    }

    Ok(IndexBuildReport {
        applied: opts.apply,
        index_path,
        doc_count: built.doc_count,
        vocab_count: built.vocab_count,
        vec_dim: built.vec_dim,
        embed_mode: built.embed_mode,
        catalog_sha256: built.catalog_sha256,
        created_at_epoch: built.created_at_epoch,
        index_bytes: built.bytes.len() as u64,
        elapsed_ms: started.elapsed().as_millis() as u64,
        third_party_count: built.third_party_count,
        federated_hosts: built.federated_hosts,
    })
}

pub fn run_index_status(ctx: &RuntimeContext) -> Result<IndexStatusReport> {
    let index_path = search_index_path(ctx);
    if !index_path.exists() {
        return Ok(IndexStatusReport {
            index_path,
            exists: false,
            valid: false,
            error: None,
            version: 0,
            doc_count: 0,
            vocab_count: 0,
            vec_dim: 0,
            embed_mode: String::new(),
            catalog_sha256: String::new(),
            created_at_epoch: 0,
            index_bytes: 0,
            stale: true,
        });
    }

    let index_bytes = fs::metadata(&index_path).map(|m| m.len()).unwrap_or(0);
    match LoadedSearchIndex::load_from_file(&index_path) {
        Ok(loaded) => {
            let current_sha = compute_current_source_sha256(ctx).unwrap_or_default();
            let stale = !current_sha.is_empty() && current_sha != loaded.catalog_sha256();
            Ok(IndexStatusReport {
                index_path,
                exists: true,
                valid: true,
                error: None,
                version: loaded.version(),
                doc_count: loaded.doc_count(),
                vocab_count: loaded.vocab_count(),
                vec_dim: loaded.vec_dim(),
                embed_mode: loaded.embed_mode().to_string(),
                catalog_sha256: loaded.catalog_sha256().to_string(),
                created_at_epoch: loaded.created_at_epoch(),
                index_bytes,
                stale,
            })
        }
        Err(err) => Ok(IndexStatusReport {
            index_path,
            exists: true,
            valid: false,
            error: Some(err.to_string()),
            version: 0,
            doc_count: 0,
            vocab_count: 0,
            vec_dim: 0,
            embed_mode: String::new(),
            catalog_sha256: String::new(),
            created_at_epoch: 0,
            index_bytes,
            stale: true,
        }),
    }
}

pub fn run_index_path(ctx: &RuntimeContext) -> Result<IndexPathReport> {
    let index_path = search_index_path(ctx);
    let catalog_path = catalog_json_path(ctx);
    let third_party_path = third_party_registry_path(ctx);
    let hosts_dir = hosts_registry_dir(ctx);
    let (exists, index_bytes) = match fs::metadata(&index_path) {
        Ok(m) if m.is_file() => (true, m.len()),
        _ => (false, 0),
    };
    Ok(IndexPathReport {
        index_path,
        catalog_path,
        third_party_path,
        hosts_dir,
        exists,
        index_bytes,
    })
}

pub fn run_search(ctx: &RuntimeContext, opts: &SearchOptions) -> Result<SearchResponse> {
    let path = search_index_path(ctx);
    if path.exists() {
        let loaded = LoadedSearchIndex::load_from_file(&path)?;
        return loaded.search(opts);
    }

    let build_opts = IndexBuildOptions {
        apply: false,
        embed_url: opts.embed_url.clone(),
        embed_model: opts.embed_model.clone(),
        vec_dim: None,
    };
    let built = build_index_artifacts(ctx, &build_opts)?;
    let loaded = LoadedSearchIndex::load_from_bytes(built.bytes)?;
    let mut resp = loaded.search(opts)?;
    resp.loaded_from_index = false;
    Ok(resp)
}

pub fn print_index_build_report(report: &IndexBuildReport, json_output: bool) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!(
        "=== dcue index build ({}) ===",
        if report.applied { "APPLIED" } else { "DRY-RUN" }
    );
    println!(
        "Docs: {} | Vocab: {} | Dim: {} | Mode: {} | Size: {} | Time: {} ms",
        report.doc_count,
        report.vocab_count,
        report.vec_dim,
        report.embed_mode,
        format_bytes(report.index_bytes),
        report.elapsed_ms
    );
    if report.third_party_count > 0 || !report.federated_hosts.is_empty() {
        println!(
            "Ingested: third_party={} | federated_hosts=[{}]",
            report.third_party_count,
            report.federated_hosts.join(", ")
        );
    }
    if report.applied {
        println!("Wrote index: {}", report.index_path.display());
    } else {
        println!(
            "Dry-run only. Re-run with `--apply` to write {}",
            report.index_path.display()
        );
    }
    Ok(())
}

pub fn print_index_status_report(report: &IndexStatusReport, json_output: bool) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!("=== dcue index status ===");
    println!("Path: {}", report.index_path.display());
    if !report.exists {
        println!("Status: MISSING (run `dcue index build --apply` to create)");
        return Ok(());
    }
    if !report.valid {
        println!(
            "Status: CORRUPTED ({})",
            report.error.as_deref().unwrap_or("unknown error")
        );
        return Ok(());
    }
    println!(
        "Status: OK (v{}, stale={}) | Docs: {} | Vocab: {} | Dim: {} | Mode: {} | Size: {}",
        report.version,
        report.stale,
        report.doc_count,
        report.vocab_count,
        report.vec_dim,
        report.embed_mode,
        format_bytes(report.index_bytes)
    );
    println!("Catalog SHA-256: {}", report.catalog_sha256);
    Ok(())
}

pub fn print_index_path_report(report: &IndexPathReport, json_output: bool) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!("index_path\t{}", report.index_path.display());
    println!("catalog_path\t{}", report.catalog_path.display());
    println!("third_party_path\t{}", report.third_party_path.display());
    println!("hosts_dir\t{}", report.hosts_dir.display());
    println!("exists\t{}", report.exists);
    println!("index_bytes\t{}", report.index_bytes);
    Ok(())
}

pub fn print_search_response(resp: &SearchResponse, json_output: bool) -> Result<()> {
    if json_output {
        println!("{}", serde_json::to_string_pretty(resp)?);
        return Ok(());
    }
    if resp.hits.is_empty() {
        println!(
            "No search matches for '{}' (mode={}, total_docs={}, {} ms)",
            resp.query, resp.mode, resp.total_docs, resp.elapsed_ms
        );
        return Ok(());
    }
    let src = if resp.loaded_from_index {
        INDEX_BIN_FILENAME
    } else {
        "in-memory"
    };
    println!(
        "=== dcue search '{}' ({} shown / {} matched / {} total, mode={}, source={}, {} ms) ===",
        resp.query,
        resp.hits.len(),
        resp.matched_docs,
        resp.total_docs,
        resp.mode,
        src,
        resp.elapsed_ms
    );
    println!("RANK\tSCORE\tHOST\tKIND\tTIER\tQUANT\tNAME\tPATH\tSNIPPET");
    for hit in &resp.hits {
        let d = &hit.doc;
        println!(
            "{}\t{:.4}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            hit.rank,
            hit.score,
            d.host,
            d.kind,
            d.tier,
            d.quantization.as_deref().unwrap_or("-"),
            d.name,
            d.primary_path,
            d.snippet
        );
    }
    Ok(())
}

struct BuiltIndexArtifacts {
    bytes: Vec<u8>,
    doc_count: usize,
    vocab_count: usize,
    vec_dim: usize,
    embed_mode: String,
    catalog_sha256: String,
    created_at_epoch: u64,
    third_party_count: usize,
    federated_hosts: Vec<String>,
}

struct CorpusItem {
    doc: IndexedDoc,
    body_text: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ThirdPartyFile {
    #[serde(default)]
    entries: Vec<ThirdPartyRecord>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct ThirdPartyRecord {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    domain: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    git_origin_url: Option<String>,
    #[serde(default)]
    lifecycle_status: Option<String>,
    #[serde(default)]
    used_by: Vec<String>,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    tags: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct FederatedHostFile {
    #[serde(default)]
    entries: Vec<FederatedEntryRecord>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct FederatedEntryRecord {
    #[serde(default)]
    id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    domain: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    tier: Option<String>,
    #[serde(default)]
    quantization: Option<String>,
    #[serde(default)]
    size_bytes: Option<u64>,
    #[serde(default, alias = "path")]
    primary_path: String,
    #[serde(default)]
    hot_path: Option<String>,
    #[serde(default)]
    warm_path: Option<String>,
    #[serde(default)]
    code_path: Option<String>,
    #[serde(default, alias = "git_origin_url")]
    origin_url: Option<String>,
    #[serde(default)]
    lifecycle_status: Option<String>,
    #[serde(default)]
    used_by: Vec<String>,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    snippet: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
}

struct RestrictedGuard {
    prefixes: Vec<PathBuf>,
    sensitivities: Vec<String>,
}

impl RestrictedGuard {
    fn from_ctx(ctx: &RuntimeContext) -> Self {
        let mut prefixes = Vec::new();
        for spec in &ctx.policy.catalog.restricted_dataset_dirs {
            if !spec.path.trim().is_empty() {
                let p = ctx.resolve_warm_path(&spec.path);
                if let Ok(canon) = p.canonicalize() {
                    prefixes.push(canon);
                }
                prefixes.push(p);
            }
        }
        for zone in &ctx.policy.catalog.archive_zones {
            if zone.metadata_only && !zone.zone.trim().is_empty() {
                let p = ctx.warm_root.join("archive").join(zone.zone.trim());
                if let Ok(canon) = p.canonicalize() {
                    prefixes.push(canon);
                }
                prefixes.push(p);
            }
        }
        for default_rel in ["shared/datasets/restricted"] {
            for root in [&ctx.warm_root, &ctx.hot_root] {
                let p = root.join(default_rel);
                if let Ok(canon) = p.canonicalize() {
                    prefixes.push(canon);
                }
                prefixes.push(p);
            }
        }

        let mut sensitivities: Vec<String> = ctx
            .policy
            .catalog
            .restricted_sensitivities
            .iter()
            .map(|s| s.to_ascii_lowercase())
            .collect();
        for built_in in ["restricted", "confidential"] {
            if !sensitivities.iter().any(|s| s == built_in) {
                sensitivities.push(built_in.to_string());
            }
        }

        Self {
            prefixes,
            sensitivities,
        }
    }

    fn is_restricted_meta(&self, category: &str, tags: &[String]) -> bool {
        let cat_lc = category.to_ascii_lowercase();
        if self.sensitivities.iter().any(|s| s == &cat_lc) {
            return true;
        }
        tags.iter().any(|t| {
            let t_lc = t.to_ascii_lowercase();
            self.sensitivities.iter().any(|s| s == &t_lc)
        })
    }

    fn is_restricted_path(&self, path: &Path) -> bool {
        for comp in path.components() {
            if let Some(seg) = comp.as_os_str().to_str() {
                let seg_lc = seg.to_ascii_lowercase();
                if self.sensitivities.iter().any(|s| s == &seg_lc) {
                    return true;
                }
            }
        }
        if self.prefixes.iter().any(|p| path.starts_with(p)) {
            return true;
        }
        if let Ok(canon) = path.canonicalize() {
            if self.prefixes.iter().any(|p| canon.starts_with(p)) {
                return true;
            }
        }
        false
    }
}

fn build_index_artifacts(
    ctx: &RuntimeContext,
    opts: &IndexBuildOptions,
) -> Result<BuiltIndexArtifacts> {
    let (catalog, _) = load_or_build_catalog(ctx)?;
    let guard = RestrictedGuard::from_ctx(ctx);
    let mut items: Vec<CorpusItem> = Vec::with_capacity(catalog.entries.len() + 32);

    // 1. Ingest local catalog.json entries
    for entry in &catalog.entries {
        items.push(corpus_item_from_catalog_entry(ctx, entry, &guard));
    }

    // 2. Ingest optional <registry_dir>/third_party.json
    let mut third_party_count = 0usize;
    let tp_path = third_party_registry_path(ctx);
    if tp_path.is_file() {
        let raw = fs::read_to_string(&tp_path)
            .with_context(|| format!("failed to read {}", tp_path.display()))?;
        let parsed: ThirdPartyFile = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", tp_path.display()))?;
        for rec in parsed.entries {
            third_party_count += 1;
            items.push(corpus_item_from_third_party(ctx, rec, &guard));
        }
    }

    // 3. Ingest optional federated remote host catalogs under <registry_dir>/hosts/*.json
    let mut federated_hosts = Vec::new();
    let hosts_dir = hosts_registry_dir(ctx);
    if hosts_dir.is_dir() {
        let mut host_files: Vec<PathBuf> = fs::read_dir(&hosts_dir)
            .with_context(|| format!("failed to read {}", hosts_dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            })
            .collect();
        host_files.sort();

        for hpath in host_files {
            let Some(alias) = hpath
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let raw = fs::read_to_string(&hpath)
                .with_context(|| format!("failed to read {}", hpath.display()))?;
            let parsed: FederatedHostFile = serde_json::from_str(&raw)
                .with_context(|| format!("failed to parse {}", hpath.display()))?;
            federated_hosts.push(alias.to_string());
            for rec in parsed.entries {
                items.push(corpus_item_from_federated(alias, rec));
            }
        }
    }

    let catalog_sha256 = compute_source_sha256(ctx, &catalog)?;

    // Build BM25 inverted index (Section 1)
    let doc_count = items.len();
    let mut doc_lens: Vec<u32> = Vec::with_capacity(doc_count);
    let mut postings_map: BTreeMap<String, Vec<(u32, u16)>> = BTreeMap::new();
    let mut total_dl: u64 = 0;

    for (doc_idx, item) in items.iter().enumerate() {
        let tf_map = build_weighted_tf_map(&item.doc, &item.body_text);
        let mut dl: u32 = 0;
        for (term, tf) in tf_map {
            dl = dl.saturating_add(tf as u32);
            postings_map
                .entry(term)
                .or_default()
                .push((doc_idx as u32, tf));
        }
        total_dl = total_dl.saturating_add(dl as u64);
        doc_lens.push(dl);
    }

    let avgdl = if doc_count > 0 {
        (total_dl as f64 / doc_count as f64) as f32
    } else {
        0.0
    };

    // Build Dense Vectors (Section 2)
    let dense = build_dense_vectors(&items, opts)?;

    let created_at_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs();

    let vocab_count = postings_map.len();
    let bytes = encode_dcui_binary(EncodeParams {
        items: &items,
        doc_lens: &doc_lens,
        avgdl,
        postings_map: &postings_map,
        vec_dim: dense.vec_dim,
        quantized_vecs: &dense.quantized_vecs,
        embed_mode: &dense.embed_mode,
        catalog_sha256: &catalog_sha256,
        created_at_epoch,
    })?;

    Ok(BuiltIndexArtifacts {
        bytes,
        doc_count,
        vocab_count,
        vec_dim: dense.vec_dim,
        embed_mode: dense.embed_mode,
        catalog_sha256,
        created_at_epoch,
        third_party_count,
        federated_hosts,
    })
}

fn corpus_item_from_catalog_entry(
    ctx: &RuntimeContext,
    entry: &CatalogEntry,
    guard: &RestrictedGuard,
) -> CorpusItem {
    let kind_str = entry.kind.as_str().to_string();
    let primary_path = normalize_display_path(&entry.primary_path);
    let hot_path = entry.hot_path.as_deref().map(normalize_display_path);
    let warm_path = entry.warm_path.as_deref().map(normalize_display_path);
    let code_path = entry.code_path.as_deref().map(normalize_display_path);

    let tier = infer_local_tier(ctx, entry.kind, &entry.primary_path, &hot_path, &warm_path);

    let quantization = detect_quantization_for_fields(
        &entry.name,
        &entry.primary_path,
        entry.hot_path.as_deref(),
        entry.warm_path.as_deref(),
        &entry.tags,
        &entry.summary,
    );

    let size_bytes = fast_file_size_bytes(&[
        entry.hot_path.as_deref(),
        entry.warm_path.as_deref(),
        Some(entry.primary_path.as_str()),
    ]);

    let summary = sanitize_text(&entry.summary);
    let tags: Vec<String> = entry.tags.iter().map(|t| sanitize_text(t)).collect();

    let mut body_text = String::new();
    let mut readme_prose = String::new();

    let is_readable_kind = matches!(
        entry.kind,
        CatalogKind::Code | CatalogKind::Workspace | CatalogKind::Component | CatalogKind::Repo
    );
    if is_readable_kind && !guard.is_restricted_meta(&entry.category, &tags) {
        let dir_candidate = entry
            .code_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&entry.primary_path);
        let dir_path = Path::new(dir_candidate);
        if dir_path.is_dir() && !guard.is_restricted_path(dir_path) {
            let (doc_body, prose) = read_project_doc_corpus(dir_path, guard);
            body_text = doc_body;
            readme_prose = prose;
        }
    }

    let snippet = build_snippet(&summary, &readme_prose);

    CorpusItem {
        doc: IndexedDoc {
            id: sanitize_text(&entry.id),
            kind: kind_str,
            domain: sanitize_text(&entry.domain),
            category: sanitize_text(&entry.category),
            name: sanitize_text(&entry.name),
            host: "local".to_string(),
            tier,
            quantization,
            size_bytes,
            primary_path,
            hot_path,
            warm_path,
            code_path,
            origin_url: None,
            lifecycle_status: None,
            used_by: Vec::new(),
            tags,
            summary,
            snippet,
        },
        body_text,
    }
}

fn corpus_item_from_third_party(
    ctx: &RuntimeContext,
    rec: ThirdPartyRecord,
    guard: &RestrictedGuard,
) -> CorpusItem {
    let raw_path = rec.path.clone();
    let primary_path = normalize_display_path(&raw_path);
    let name = if rec.name.trim().is_empty() {
        Path::new(&raw_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("third_party_item")
            .to_string()
    } else {
        rec.name.clone()
    };
    let id = if rec.id.trim().is_empty() {
        format!("third_party/{}", name)
    } else {
        rec.id.clone()
    };
    let sub_kind = sanitize_text(&rec.kind);
    let category = if rec.category.trim().is_empty() {
        if sub_kind.is_empty() {
            "other".to_string()
        } else {
            sub_kind.clone()
        }
    } else {
        sanitize_text(&rec.category)
    };
    let domain = if rec.domain.trim().is_empty() {
        "shared".to_string()
    } else {
        sanitize_text(&rec.domain)
    };

    let mut tags: Vec<String> = rec.tags.iter().map(|t| sanitize_text(t)).collect();
    if !sub_kind.is_empty() && !tags.iter().any(|t| t.eq_ignore_ascii_case(&sub_kind)) {
        tags.push(sub_kind);
    }

    let summary = sanitize_text(&rec.summary);
    let quantization =
        detect_quantization_for_fields(&name, &raw_path, None, None, &tags, &summary);
    let size_bytes = fast_file_size_bytes(&[Some(raw_path.as_str())]);

    let tier = if !raw_path.is_empty() && Path::new(&raw_path).starts_with(&ctx.hot_root) {
        "hot".to_string()
    } else {
        "code".to_string()
    };

    let mut body_text = String::new();
    let mut prose = String::new();
    if !raw_path.is_empty() && !guard.is_restricted_meta(&category, &tags) {
        let p = Path::new(&raw_path);
        if !guard.is_restricted_path(p) {
            if p.is_dir() {
                let (b, pr) = read_project_doc_corpus(p, guard);
                body_text = b;
                prose = pr;
            } else if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("md"))
            {
                if let Some(text) = read_capped_utf8(p, MAX_DOC_READ_BYTES) {
                    prose = first_prose_line(&text);
                    body_text = text;
                }
            }
        }
    }

    let snippet = build_snippet(&summary, &prose);

    CorpusItem {
        doc: IndexedDoc {
            id: sanitize_text(&id),
            kind: "third_party".to_string(),
            domain,
            category,
            name: sanitize_text(&name),
            host: "local".to_string(),
            tier,
            quantization,
            size_bytes,
            primary_path,
            hot_path: None,
            warm_path: None,
            code_path: Some(normalize_display_path(&raw_path)),
            origin_url: rec.git_origin_url.map(|u| sanitize_text(&u)),
            lifecycle_status: rec.lifecycle_status.map(|s| sanitize_text(&s)),
            used_by: rec.used_by.into_iter().map(|u| sanitize_text(&u)).collect(),
            tags,
            summary,
            snippet,
        },
        body_text,
    }
}

fn corpus_item_from_federated(host_alias: &str, rec: FederatedEntryRecord) -> CorpusItem {
    let primary_path = normalize_display_path(&rec.primary_path);
    let hot_path = rec.hot_path.as_deref().map(normalize_display_path);
    let warm_path = rec.warm_path.as_deref().map(normalize_display_path);
    let code_path = rec.code_path.as_deref().map(normalize_display_path);

    let name = if rec.name.trim().is_empty() {
        Path::new(&rec.primary_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("remote_item")
            .to_string()
    } else {
        rec.name.clone()
    };
    let kind = if rec.kind.trim().is_empty() {
        "asset".to_string()
    } else {
        sanitize_text(&rec.kind).to_ascii_lowercase()
    };
    let id = if rec.id.trim().is_empty() {
        format!("{}/{}/{}", host_alias, kind, name)
    } else {
        rec.id.clone()
    };
    let domain = if rec.domain.trim().is_empty() {
        "shared".to_string()
    } else {
        sanitize_text(&rec.domain)
    };
    let category = if rec.category.trim().is_empty() {
        kind.clone()
    } else {
        sanitize_text(&rec.category)
    };
    let tier = rec
        .tier
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| sanitize_text(s).to_ascii_lowercase())
        .unwrap_or_else(|| "remote".to_string());

    let tags: Vec<String> = rec.tags.iter().map(|t| sanitize_text(t)).collect();
    let summary = sanitize_text(&rec.summary);
    let quantization = rec
        .quantization
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_uppercase())
        .or_else(|| {
            detect_quantization_for_fields(
                &name,
                &rec.primary_path,
                rec.hot_path.as_deref(),
                rec.warm_path.as_deref(),
                &tags,
                &summary,
            )
        });
    let snippet = rec
        .snippet
        .as_deref()
        .map(sanitize_text)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| build_snippet(&summary, ""));

    CorpusItem {
        doc: IndexedDoc {
            id: sanitize_text(&id),
            kind,
            domain,
            category,
            name: sanitize_text(&name),
            host: sanitize_text(host_alias),
            tier,
            quantization,
            size_bytes: rec.size_bytes,
            primary_path,
            hot_path,
            warm_path,
            code_path,
            origin_url: rec.origin_url.map(|u| sanitize_text(&u)),
            lifecycle_status: rec.lifecycle_status.map(|s| sanitize_text(&s)),
            used_by: rec.used_by.into_iter().map(|u| sanitize_text(&u)).collect(),
            tags,
            summary,
            snippet,
        },
        body_text: String::new(),
    }
}

fn infer_local_tier(
    ctx: &RuntimeContext,
    kind: CatalogKind,
    primary_raw: &str,
    hot_path: &Option<String>,
    warm_path: &Option<String>,
) -> String {
    match kind {
        CatalogKind::Code | CatalogKind::Component | CatalogKind::Repo => "code".to_string(),
        _ => {
            if hot_path.is_some() {
                "hot".to_string()
            } else if warm_path.is_some() {
                "warm".to_string()
            } else if !primary_raw.is_empty() && Path::new(primary_raw).starts_with(&ctx.hot_root) {
                "hot".to_string()
            } else {
                "warm".to_string()
            }
        }
    }
}

fn detect_quantization_for_fields(
    name: &str,
    primary_path: &str,
    hot_path: Option<&str>,
    warm_path: Option<&str>,
    tags: &[String],
    summary: &str,
) -> Option<String> {
    if let Some(q) = detect_quantization(name) {
        return Some(q);
    }
    if let Some(q) = detect_quantization(primary_path) {
        return Some(q);
    }
    if let Some(hp) = hot_path {
        if let Some(q) = detect_quantization(hp) {
            return Some(q);
        }
    }
    if let Some(wp) = warm_path {
        if let Some(q) = detect_quantization(wp) {
            return Some(q);
        }
    }
    for t in tags {
        if let Some(q) = detect_quantization(t) {
            return Some(q);
        }
    }
    detect_quantization(summary)
}

fn fast_file_size_bytes(candidates: &[Option<&str>]) -> Option<u64> {
    for raw in candidates.iter().flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p = Path::new(trimmed);
        if let Ok(meta) = fs::symlink_metadata(p) {
            if meta.is_file() {
                return Some(meta.len());
            }
            if meta.file_type().is_symlink() {
                if let Ok(target_meta) = fs::metadata(p) {
                    if target_meta.is_file() {
                        return Some(target_meta.len());
                    }
                }
            }
        }
    }
    None
}

fn read_project_doc_corpus(dir: &Path, guard: &RestrictedGuard) -> (String, String) {
    let mut remaining = MAX_DOC_READ_BYTES;
    let mut combined = String::new();
    let mut prose = String::new();

    for readme_name in ["README.md", "readme.md", "README.MD"] {
        let rp = dir.join(readme_name);
        if rp.is_file() && !guard.is_restricted_path(&rp) {
            if let Some(text) = read_capped_utf8(&rp, remaining) {
                remaining = remaining.saturating_sub(text.len());
                prose = first_prose_line(&text);
                combined.push_str(&text);
                combined.push('\n');
            }
            break;
        }
    }

    for doc_dir_name in ["doc", "docs"] {
        if remaining == 0 {
            break;
        }
        let doc_dir = dir.join(doc_dir_name);
        if !doc_dir.is_dir() || guard.is_restricted_path(&doc_dir) {
            continue;
        }
        let Ok(rd) = fs::read_dir(&doc_dir) else {
            continue;
        };
        let mut md_files: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            })
            .collect();
        md_files.sort();
        md_files.truncate(16);

        for mf in md_files {
            if remaining == 0 {
                break;
            }
            if guard.is_restricted_path(&mf) {
                continue;
            }
            let budget = remaining.min(4096);
            if let Some(raw) = read_capped_utf8(&mf, budget) {
                let headings = extract_markdown_headings(&raw);
                if !headings.is_empty() {
                    let take = headings.len().min(remaining);
                    let safe_end = floor_char_boundary(&headings, take);
                    combined.push_str(&headings[..safe_end]);
                    combined.push('\n');
                    remaining = remaining.saturating_sub(safe_end);
                }
            }
        }
    }

    (sanitize_text(&combined), sanitize_text(&prose))
}

fn read_capped_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(max_bytes.min(8192));
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn extract_markdown_headings(md: &str) -> String {
    let mut out = String::new();
    for line in md.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') {
            let cleaned = trimmed.trim_start_matches('#').trim();
            if !cleaned.is_empty() {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(cleaned);
            }
        }
    }
    out
}

fn first_prose_line(md: &str) -> String {
    for line in md.lines() {
        let t = line.trim();
        if t.is_empty()
            || t.starts_with('#')
            || t.starts_with("```")
            || t.starts_with("![")
            || t.starts_with("[![")
            || t.starts_with("---")
            || t.starts_with('|')
        {
            continue;
        }
        let stripped = t.trim_start_matches(['>', '-', '*', ' ']).trim();
        if !stripped.is_empty() {
            return stripped.to_string();
        }
    }
    String::new()
}

fn build_snippet(summary: &str, prose: &str) -> String {
    let base = if !summary.is_empty() {
        summary
    } else if !prose.is_empty() {
        prose
    } else {
        ""
    };
    let clean = sanitize_text(base);
    truncate_chars(&clean, MAX_SNIPPET_CHARS)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn sanitize_text(raw: &str) -> String {
    let replaced = raw.replace('\u{00B7}', "/");
    let mut out = String::with_capacity(replaced.len());
    let mut last_ws = true;
    for ch in replaced.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !last_ws {
                out.push(' ');
                last_ws = true;
            }
        } else {
            out.push(ch);
            last_ws = false;
        }
    }
    out.trim().to_string()
}

fn normalize_display_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let is_unc = trimmed.starts_with("\\\\");
    let mut s = if is_unc {
        format!("//{}", trimmed.trim_start_matches('\\').replace('\\', "/"))
    } else {
        trimmed.replace('\\', "/")
    };
    while s.len() > 1 && s.ends_with('/') {
        // Keep drive root like "C:/"
        if s.len() == 3 && s.as_bytes()[1] == b':' {
            break;
        }
        s.pop();
    }
    s
}

fn build_weighted_tf_map(doc: &IndexedDoc, body_text: &str) -> HashMap<String, u16> {
    let mut tf: HashMap<String, u16> = HashMap::new();
    let add_field = |text: &str, weight: u16, map: &mut HashMap<String, u16>| {
        for tok in tokenize(text) {
            let entry = map.entry(tok).or_insert(0);
            *entry = entry.saturating_add(weight);
        }
    };

    // Field weights: name/id 4x, tags/category/quantization 3x, summary 2x, body 1x
    add_field(&doc.name, 4, &mut tf);
    add_field(&doc.id, 4, &mut tf);

    for tag in &doc.tags {
        add_field(tag, 3, &mut tf);
    }
    add_field(&doc.category, 3, &mut tf);
    if let Some(ref q) = doc.quantization {
        add_field(q, 3, &mut tf);
    }

    add_field(&doc.summary, 2, &mut tf);

    add_field(&doc.kind, 1, &mut tf);
    add_field(&doc.domain, 1, &mut tf);
    add_field(&doc.host, 1, &mut tf);
    add_field(&doc.tier, 1, &mut tf);
    add_field(&doc.primary_path, 1, &mut tf);
    if let Some(ref u) = doc.origin_url {
        add_field(u, 1, &mut tf);
    }
    if let Some(ref st) = doc.lifecycle_status {
        add_field(st, 1, &mut tf);
    }
    for ub in &doc.used_by {
        add_field(ub, 1, &mut tf);
    }
    add_field(body_text, 1, &mut tf);

    tf
}

struct QuantizedVec {
    scale: f32,
    values: Vec<i8>,
}

struct DenseVectorBuild {
    embed_mode: String,
    vec_dim: usize,
    quantized_vecs: Vec<QuantizedVec>,
}

fn build_dense_vectors(
    items: &[CorpusItem],
    opts: &IndexBuildOptions,
) -> Result<DenseVectorBuild> {
    if let Some(ref url) = opts.embed_url {
        let model = opts
            .embed_model
            .as_deref()
            .unwrap_or("text-embedding-3-small");
        let texts: Vec<String> = items
            .iter()
            .map(|it| format_doc_for_external_embed(&it.doc, &it.body_text))
            .collect();
        if texts.is_empty() {
            let dim = opts.vec_dim.unwrap_or(DEFAULT_VEC_DIM).clamp(16, MAX_VEC_DIM);
            return Ok(DenseVectorBuild {
                embed_mode: EMBED_MODE_OPENAI.to_string(),
                vec_dim: dim,
                quantized_vecs: Vec::new(),
            });
        }
        let mut all_vecs: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
        let mut detected_dim: Option<usize> = None;
        for chunk in texts.chunks(OPENAI_BATCH_SIZE) {
            let batch_vecs = fetch_openai_embeddings(url, model, chunk)?;
            for v in batch_vecs {
                if v.is_empty() || v.len() > MAX_VEC_DIM {
                    bail!(
                        "external embedder returned unsupported vector dimension {}",
                        v.len()
                    );
                }
                match detected_dim {
                    None => detected_dim = Some(v.len()),
                    Some(d) if d != v.len() => {
                        bail!(
                            "external embedder returned inconsistent vector dimensions ({} vs {})",
                            d,
                            v.len()
                        );
                    }
                    _ => {}
                }
                all_vecs.push(l2_normalize(v));
            }
        }
        let dim = detected_dim.unwrap_or(DEFAULT_VEC_DIM);
        let quantized = all_vecs.iter().map(|v| quantize_i8(v)).collect();
        return Ok(DenseVectorBuild {
            embed_mode: EMBED_MODE_OPENAI.to_string(),
            vec_dim: dim,
            quantized_vecs: quantized,
        });
    }

    let dim = opts
        .vec_dim
        .unwrap_or(DEFAULT_VEC_DIM)
        .clamp(16, MAX_VEC_DIM);
    let mut quantized = Vec::with_capacity(items.len());
    for item in items {
        let vec_f32 = embed_local_hybrid_doc(&item.doc, &item.body_text, dim);
        quantized.push(quantize_i8(&vec_f32));
    }
    Ok(DenseVectorBuild {
        embed_mode: EMBED_MODE_LOCAL.to_string(),
        vec_dim: dim,
        quantized_vecs: quantized,
    })
}

fn format_doc_for_external_embed(doc: &IndexedDoc, body_text: &str) -> String {
    let mut out = format!(
        "{} | {} | {} | {} | {}",
        doc.name, doc.kind, doc.domain, doc.category, doc.summary
    );
    if let Some(ref q) = doc.quantization {
        out.push_str(" | ");
        out.push_str(q);
    }
    if !doc.tags.is_empty() {
        out.push_str(" | ");
        out.push_str(&doc.tags.join(" "));
    }
    if !body_text.is_empty() {
        out.push_str(" | ");
        out.push_str(&truncate_chars(body_text, 1024));
    }
    out
}

fn embed_local_hybrid_doc(doc: &IndexedDoc, body_text: &str, dim: usize) -> Vec<f32> {
    let mut acc = vec![0.0_f32; dim];

    project_text_features(&doc.name, 3.0, &mut acc);
    project_text_features(&doc.id, 2.5, &mut acc);
    for tag in &doc.tags {
        project_text_features(tag, 2.0, &mut acc);
    }
    project_text_features(&doc.category, 2.0, &mut acc);
    if let Some(ref q) = doc.quantization {
        project_text_features(q, 2.5, &mut acc);
    }
    project_text_features(&doc.summary, 1.5, &mut acc);
    project_text_features(&doc.kind, 1.0, &mut acc);
    project_text_features(&doc.domain, 1.0, &mut acc);
    project_text_features(&doc.host, 0.8, &mut acc);
    project_text_features(&doc.tier, 0.8, &mut acc);
    if !body_text.is_empty() {
        let cap_body = truncate_chars(body_text, 2048);
        project_text_features(&cap_body, 0.8, &mut acc);
    }

    l2_normalize(acc)
}

fn embed_local_hybrid_query(query: &str, dim: usize) -> Vec<f32> {
    let mut acc = vec![0.0_f32; dim];
    project_text_features(query, 2.0, &mut acc);
    l2_normalize(acc)
}

fn project_text_features(text: &str, base_weight: f32, acc: &mut [f32]) {
    let tokens = tokenize(text);
    if tokens.is_empty() {
        return;
    }
    let mut tf: HashMap<String, u32> = HashMap::new();
    for t in tokens {
        *tf.entry(t).or_insert(0) += 1;
    }

    let mut matched_concepts: HashSet<&'static str> = HashSet::new();
    for (tok, count) in &tf {
        let w = base_weight * (1.0 + (*count as f32).ln());
        // 1. Word-level feature
        project_signed_hash(b"w:", tok.as_bytes(), w, acc);

        // 2. Character 3-gram and 4-gram features for morphological/subword similarity
        let chars: Vec<char> = tok.chars().collect();
        if chars.len() >= 3 {
            let mut bounded = Vec::with_capacity(chars.len() + 2);
            bounded.push('^');
            bounded.extend_from_slice(&chars);
            bounded.push('$');
            for win in bounded.windows(3) {
                let s: String = win.iter().collect();
                project_signed_hash(b"c3:", s.as_bytes(), w * 0.45, acc);
            }
            if bounded.len() >= 4 {
                for win in bounded.windows(4) {
                    let s: String = win.iter().collect();
                    project_signed_hash(b"c4:", s.as_bytes(), w * 0.35, acc);
                }
            }
        }

        // 3. Cross-lingual / domain concept projection
        for &(concept_id, terms) in CONCEPT_GROUPS {
            if terms.contains(&tok.as_str()) {
                matched_concepts.insert(concept_id);
            }
        }
    }

    for concept_id in matched_concepts {
        project_signed_hash(b"k:", concept_id.as_bytes(), base_weight * 1.8, acc);
    }
}

fn project_signed_hash(prefix: &[u8], key: &[u8], weight: f32, acc: &mut [f32]) {
    let dim = acc.len();
    if dim == 0 {
        return;
    }
    // 64-bit FNV-1a seed + 4 SplitMix64 sparse projections
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in prefix {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    for &b in key {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }

    let mut state = h;
    for _ in 0..4 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let idx = (z as usize) % dim;
        let sign = if (z >> 63) == 0 { 1.0_f32 } else { -1.0_f32 };
        acc[idx] += sign * weight;
    }
}

fn l2_normalize(mut v: Vec<f32>) -> Vec<f32> {
    let norm_sq: f32 = v.iter().map(|&x| x * x).sum();
    if norm_sq > 0.0 && norm_sq.is_finite() {
        let inv = 1.0 / norm_sq.sqrt();
        for x in &mut v {
            *x *= inv;
        }
    }
    v
}

fn quantize_i8(v: &[f32]) -> QuantizedVec {
    let max_abs = v.iter().fold(0.0_f32, |m, &x| m.max(x.abs()));
    if max_abs == 0.0 || !max_abs.is_finite() {
        return QuantizedVec {
            scale: 0.0,
            values: vec![0i8; v.len()],
        };
    }
    let scale = max_abs / 127.0_f32;
    let inv_scale = 127.0_f32 / max_abs;
    let values: Vec<i8> = v
        .iter()
        .map(|&x| (x * inv_scale).round().clamp(-127.0, 127.0) as i8)
        .collect();
    QuantizedVec { scale, values }
}

fn compute_exact_boost(query_lc: &str, name_lower: &str, id_lower: &str) -> f32 {
    if query_lc.is_empty() {
        return 0.0;
    }
    if name_lower == query_lc || id_lower == query_lc {
        1.0
    } else if name_lower.starts_with(query_lc) || id_lower.starts_with(query_lc) {
        0.5
    } else if name_lower.contains(query_lc) || id_lower.contains(query_lc) {
        0.2
    } else {
        0.0
    }
}

struct EncodeParams<'a> {
    items: &'a [CorpusItem],
    doc_lens: &'a [u32],
    avgdl: f32,
    postings_map: &'a BTreeMap<String, Vec<(u32, u16)>>,
    vec_dim: usize,
    quantized_vecs: &'a [QuantizedVec],
    embed_mode: &'a str,
    catalog_sha256: &'a str,
    created_at_epoch: u64,
}

fn encode_dcui_binary(p: EncodeParams<'_>) -> Result<Vec<u8>> {
    let doc_count = u32::try_from(p.items.len()).context("doc_count exceeds u32")?;
    let vocab_count = u32::try_from(p.postings_map.len()).context("vocab_count exceeds u32")?;
    let vec_dim_u16 = u16::try_from(p.vec_dim).context("vec_dim exceeds u16")?;
    let embed_mode_bytes = p.embed_mode.as_bytes();
    let catalog_sha_bytes = p.catalog_sha256.as_bytes();
    let embed_mode_len = u16::try_from(embed_mode_bytes.len()).context("embed_mode too long")?;
    let catalog_sha_len =
        u16::try_from(catalog_sha_bytes.len()).context("catalog_sha256 too long")?;

    // Section 1: BM25 Inverted Index
    let mut sec1 = Vec::new();
    for &dl in p.doc_lens {
        sec1.extend_from_slice(&dl.to_le_bytes());
    }
    let mut vocab_offsets: Vec<u32> = Vec::with_capacity(p.postings_map.len());
    let mut vocab_blob = Vec::new();
    for (term, postings) in p.postings_map {
        let rel_off = u32::try_from(vocab_blob.len()).context("vocab blob exceeds u32")?;
        vocab_offsets.push(rel_off);
        let tbytes = term.as_bytes();
        let tlen = u16::try_from(tbytes.len()).context("term exceeds u16")?;
        vocab_blob.extend_from_slice(&tlen.to_le_bytes());
        vocab_blob.extend_from_slice(tbytes);
        let pcount = u32::try_from(postings.len()).context("posting count exceeds u32")?;
        vocab_blob.extend_from_slice(&pcount.to_le_bytes());
        for &(doc_idx, tf) in postings {
            vocab_blob.extend_from_slice(&doc_idx.to_le_bytes());
            vocab_blob.extend_from_slice(&tf.to_le_bytes());
        }
    }
    for off in vocab_offsets {
        sec1.extend_from_slice(&off.to_le_bytes());
    }
    sec1.extend_from_slice(&vocab_blob);

    // Section 2: Quantized i8 Dense Vector Shard
    let mut sec2 = Vec::with_capacity(p.items.len() * (4 + p.vec_dim));
    for qv in p.quantized_vecs {
        sec2.extend_from_slice(&qv.scale.to_le_bytes());
        for &val in &qv.values {
            sec2.push(val as u8);
        }
    }

    // Section 3: String Pool + Doc Fast Headers + Compact JSON Blob
    let mut pool: Vec<String> = Vec::new();
    let mut pool_map: HashMap<String, u32> = HashMap::new();
    let mut intern = |raw: &str| -> u32 {
        let key = raw.to_ascii_lowercase();
        if let Some(&idx) = pool_map.get(&key) {
            return idx;
        }
        let idx = pool.len() as u32;
        pool.push(key.clone());
        pool_map.insert(key, idx);
        idx
    };

    let mut header_records: Vec<Vec<u8>> = Vec::with_capacity(p.items.len());
    let mut docs_json_blob = Vec::new();

    for item in p.items {
        let d = &item.doc;
        let kind_idx = intern(&d.kind);
        let domain_idx = intern(&d.domain);
        let host_idx = intern(&d.host);
        let tier_idx = intern(&d.tier);
        let quant_idx = match d.quantization.as_deref() {
            Some(q) if !q.is_empty() => intern(q),
            _ => u32::MAX,
        };
        let category_idx = intern(&d.category);

        let json_bytes = serde_json::to_vec(d).context("failed to serialize IndexedDoc")?;
        let json_offset =
            u32::try_from(docs_json_blob.len()).context("docs_json_blob exceeds u32")?;
        let json_len = u32::try_from(json_bytes.len()).context("IndexedDoc JSON exceeds u32")?;
        docs_json_blob.extend_from_slice(&json_bytes);

        let name_lower = d.name.to_lowercase();
        let id_lower = d.id.to_lowercase();
        let name_bytes = name_lower.as_bytes();
        let id_bytes = id_lower.as_bytes();
        let name_len = u16::try_from(name_bytes.len()).context("name_lower exceeds u16")?;
        let id_len = u16::try_from(id_bytes.len()).context("id_lower exceeds u16")?;

        let mut rec = Vec::with_capacity(36 + name_bytes.len() + id_bytes.len());
        rec.extend_from_slice(&kind_idx.to_le_bytes());
        rec.extend_from_slice(&domain_idx.to_le_bytes());
        rec.extend_from_slice(&host_idx.to_le_bytes());
        rec.extend_from_slice(&tier_idx.to_le_bytes());
        rec.extend_from_slice(&quant_idx.to_le_bytes());
        rec.extend_from_slice(&category_idx.to_le_bytes());
        rec.extend_from_slice(&name_len.to_le_bytes());
        rec.extend_from_slice(name_bytes);
        rec.extend_from_slice(&id_len.to_le_bytes());
        rec.extend_from_slice(id_bytes);
        rec.extend_from_slice(&json_offset.to_le_bytes());
        rec.extend_from_slice(&json_len.to_le_bytes());
        header_records.push(rec);
    }

    let mut sec3 = Vec::new();
    let pool_count = u32::try_from(pool.len()).context("string pool exceeds u32")?;
    sec3.extend_from_slice(&pool_count.to_le_bytes());
    for s in &pool {
        let sb = s.as_bytes();
        let slen = u16::try_from(sb.len()).context("pool string exceeds u16")?;
        sec3.extend_from_slice(&slen.to_le_bytes());
        sec3.extend_from_slice(sb);
    }
    for rec in header_records {
        sec3.extend_from_slice(&rec);
    }
    sec3.extend_from_slice(&docs_json_blob);

    // Compute payload SHA-256 over sec1 + sec2 + sec3
    let mut hasher = Sha256::new();
    hasher.update(&sec1);
    hasher.update(&sec2);
    hasher.update(&sec3);
    let payload_hash = hasher.finalize();

    let header_len = FIXED_HEADER_BYTES + 2 + embed_mode_bytes.len() + 2 + catalog_sha_bytes.len();
    let sec1_offset = header_len as u64;
    let sec2_offset = sec1_offset + sec1.len() as u64;
    let sec3_offset = sec2_offset + sec2.len() as u64;
    let total_len = sec3_offset + sec3.len() as u64;

    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(INDEX_MAGIC);
    out.extend_from_slice(&INDEX_VERSION.to_le_bytes());
    out.extend_from_slice(&doc_count.to_le_bytes());
    out.extend_from_slice(&vocab_count.to_le_bytes());
    out.extend_from_slice(&vec_dim_u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&p.created_at_epoch.to_le_bytes());
    out.extend_from_slice(&p.avgdl.to_le_bytes());
    out.extend_from_slice(&sec1_offset.to_le_bytes());
    out.extend_from_slice(&sec2_offset.to_le_bytes());
    out.extend_from_slice(&sec3_offset.to_le_bytes());
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(payload_hash.as_slice());
    debug_assert_eq!(out.len(), FIXED_HEADER_BYTES);

    out.extend_from_slice(&embed_mode_len.to_le_bytes());
    out.extend_from_slice(embed_mode_bytes);
    out.extend_from_slice(&catalog_sha_len.to_le_bytes());
    out.extend_from_slice(catalog_sha_bytes);

    out.extend_from_slice(&sec1);
    out.extend_from_slice(&sec2);
    out.extend_from_slice(&sec3);
    debug_assert_eq!(out.len() as u64, total_len);

    Ok(out)
}

fn parse_and_validate_header(bytes: &[u8]) -> Result<IndexHeader> {
    if bytes.len() < FIXED_HEADER_BYTES + 4 {
        bail!(
            "search index too short ({} bytes < minimum header)",
            bytes.len()
        );
    }
    if &bytes[0..4] != INDEX_MAGIC {
        bail!("invalid search index magic (expected DCUI)");
    }
    let version = read_u32_le(bytes, 4)?;
    if version != INDEX_VERSION {
        bail!(
            "unsupported search index version {} (expected {})",
            version,
            INDEX_VERSION
        );
    }
    let doc_count = read_u32_le(bytes, 8)? as usize;
    let vocab_count = read_u32_le(bytes, 12)? as usize;
    let vec_dim = read_u16_le(bytes, 16)? as usize;
    if vec_dim == 0 || vec_dim > MAX_VEC_DIM {
        bail!("invalid vector dimension {} in search index", vec_dim);
    }
    let flags = read_u16_le(bytes, 18)?;
    if flags != 0 {
        bail!("unsupported search index header flags {}", flags);
    }
    let created_at_epoch = read_u64_le(bytes, 20)?;
    let avgdl = f32::from_le_bytes([bytes[28], bytes[29], bytes[30], bytes[31]]);
    if !avgdl.is_finite() || avgdl < 0.0 {
        bail!("invalid avgdl value in search index header");
    }
    let section1_offset = usize::try_from(read_u64_le(bytes, 32)?)
        .context("section1_offset exceeds platform usize")?;
    let section2_offset = usize::try_from(read_u64_le(bytes, 40)?)
        .context("section2_offset exceeds platform usize")?;
    let section3_offset = usize::try_from(read_u64_le(bytes, 48)?)
        .context("section3_offset exceeds platform usize")?;
    let file_len =
        usize::try_from(read_u64_le(bytes, 56)?).context("file_len exceeds platform usize")?;

    if file_len != bytes.len() {
        bail!(
            "search index file length mismatch: header declares {}, actual {} bytes",
            file_len,
            bytes.len()
        );
    }

    let mut payload_sha256 = [0u8; 32];
    payload_sha256.copy_from_slice(&bytes[64..96]);

    let mut cursor = FIXED_HEADER_BYTES;
    let embed_mode_len = read_u16_le(bytes, cursor)? as usize;
    cursor += 2;
    if cursor + embed_mode_len + 2 > bytes.len() {
        bail!("search index header truncated in embed_mode");
    }
    let embed_mode = std::str::from_utf8(&bytes[cursor..cursor + embed_mode_len])
        .context("invalid UTF-8 in embed_mode")?
        .to_string();
    cursor += embed_mode_len;

    let catalog_sha_len = read_u16_le(bytes, cursor)? as usize;
    cursor += 2;
    if cursor + catalog_sha_len > bytes.len() {
        bail!("search index header truncated in catalog_sha256");
    }
    let catalog_sha256 = std::str::from_utf8(&bytes[cursor..cursor + catalog_sha_len])
        .context("invalid UTF-8 in catalog_sha256")?
        .to_string();
    cursor += catalog_sha_len;

    if section1_offset != cursor {
        bail!(
            "section1_offset mismatch: expected {}, got {}",
            cursor,
            section1_offset
        );
    }
    if section1_offset > section2_offset
        || section2_offset > section3_offset
        || section3_offset > file_len
    {
        bail!("invalid section offsets in search index header");
    }

    Ok(IndexHeader {
        version,
        doc_count,
        vocab_count,
        vec_dim,
        created_at_epoch,
        avgdl,
        section1_offset,
        section2_offset,
        section3_offset,
        file_len,
        payload_sha256,
        embed_mode,
        catalog_sha256,
    })
}

fn read_u16_le(bytes: &[u8], off: usize) -> Result<u16> {
    if off + 2 > bytes.len() {
        bail!("unexpected EOF reading u16 at offset {}", off);
    }
    Ok(u16::from_le_bytes([bytes[off], bytes[off + 1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Result<u32> {
    if off + 4 > bytes.len() {
        bail!("unexpected EOF reading u32 at offset {}", off);
    }
    Ok(u32::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
    ]))
}

fn read_u64_le(bytes: &[u8], off: usize) -> Result<u64> {
    if off + 8 > bytes.len() {
        bail!("unexpected EOF reading u64 at offset {}", off);
    }
    Ok(u64::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
        bytes[off + 4],
        bytes[off + 5],
        bytes[off + 6],
        bytes[off + 7],
    ]))
}

fn compute_source_sha256(ctx: &RuntimeContext, catalog: &CatalogDocument) -> Result<String> {
    let mut hasher = Sha256::new();
    let cat_path = catalog_json_path(ctx);
    if cat_path.is_file() {
        let bytes = fs::read(&cat_path)
            .with_context(|| format!("failed to read {}", cat_path.display()))?;
        hasher.update(b"catalog:");
        hasher.update(&bytes);
    } else {
        let bytes = serde_json::to_vec(catalog).context("failed to serialize catalog")?;
        hasher.update(b"catalog:");
        hasher.update(&bytes);
    }
    hash_optional_sources(ctx, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn compute_current_source_sha256(ctx: &RuntimeContext) -> Result<String> {
    let cat_path = catalog_json_path(ctx);
    if !cat_path.is_file() {
        return Ok(String::new());
    }
    let mut hasher = Sha256::new();
    let bytes =
        fs::read(&cat_path).with_context(|| format!("failed to read {}", cat_path.display()))?;
    hasher.update(b"catalog:");
    hasher.update(&bytes);
    hash_optional_sources(ctx, &mut hasher)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn hash_optional_sources(ctx: &RuntimeContext, hasher: &mut Sha256) -> Result<()> {
    let tp_path = third_party_registry_path(ctx);
    if tp_path.is_file() {
        let bytes = fs::read(&tp_path)
            .with_context(|| format!("failed to read {}", tp_path.display()))?;
        hasher.update(b"third_party:");
        hasher.update(&bytes);
    }
    let hosts_dir = hosts_registry_dir(ctx);
    if hosts_dir.is_dir() {
        let mut files: Vec<PathBuf> = fs::read_dir(&hosts_dir)
            .with_context(|| format!("failed to read {}", hosts_dir.display()))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
            })
            .collect();
        files.sort();
        for f in files {
            let name = f.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let bytes = fs::read(&f).with_context(|| format!("failed to read {}", f.display()))?;
            hasher.update(b"host:");
            hasher.update(name.as_bytes());
            hasher.update(b":");
            hasher.update(&bytes);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Pure-Rust std::net::TcpStream OpenAI-compatible HTTP/1.1 Embeddings Client
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct OpenAiEmbedRequest<'a> {
    model: &'a str,
    input: &'a [String],
}

#[derive(Deserialize)]
struct OpenAiEmbedResponse {
    data: Vec<OpenAiEmbedItem>,
}

#[derive(Deserialize)]
struct OpenAiEmbedItem {
    #[serde(default)]
    index: Option<usize>,
    embedding: Vec<f32>,
}

struct ParsedHttpUrl {
    host: String,
    port: u16,
    host_header: String,
    path: String,
}

fn parse_http_url(raw: &str) -> Result<ParsedHttpUrl> {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://") {
        bail!("unsupported HTTPS embed URL '{}': only plain http:// endpoints are supported without external TLS crates", trimmed);
    }
    let Some(rest) = trimmed.strip_prefix("http://") else {
        bail!("embed URL '{}' must start with http://", trimmed);
    };
    let (authority, path) = match rest.find('/') {
        Some(pos) => (&rest[..pos], &rest[pos..]),
        None => (rest, "/v1/embeddings"),
    };
    if authority.is_empty() {
        bail!("missing host in embed URL '{}'", trimmed);
    }
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some(end_bracket) = after_bracket.find(']') else {
            bail!("malformed IPv6 host in embed URL '{}'", trimmed);
        };
        let host_part = &after_bracket[..end_bracket];
        let port_part = &after_bracket[end_bracket + 1..];
        let port = if let Some(p) = port_part.strip_prefix(':') {
            p.parse::<u16>()
                .with_context(|| format!("invalid port in embed URL '{}'", trimmed))?
        } else if port_part.is_empty() {
            80
        } else {
            bail!("malformed authority in embed URL '{}'", trimmed);
        };
        (host_part.to_string(), port)
    } else if let Some(colon) = authority.rfind(':') {
        let host_part = &authority[..colon];
        let port = authority[colon + 1..]
            .parse::<u16>()
            .with_context(|| format!("invalid port in embed URL '{}'", trimmed))?;
        (host_part.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };
    if host.is_empty() {
        bail!("empty host in embed URL '{}'", trimmed);
    }
    Ok(ParsedHttpUrl {
        host,
        port,
        host_header: authority.to_string(),
        path: path.to_string(),
    })
}

fn fetch_openai_embeddings(
    embed_url: &str,
    model: &str,
    inputs: &[String],
) -> Result<Vec<Vec<f32>>> {
    let url = parse_http_url(embed_url)?;
    let addrs: Vec<_> = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .with_context(|| format!("failed to resolve embed host {}:{}", url.host, url.port))?
        .collect();
    let Some(&addr) = addrs.first() else {
        bail!("no socket addresses resolved for {}:{}", url.host, url.port);
    };

    let mut stream = TcpStream::connect_timeout(&addr, HTTP_CONNECT_TIMEOUT)
        .with_context(|| format!("failed to connect to embed endpoint {}", embed_url))?;
    stream.set_read_timeout(Some(HTTP_IO_TIMEOUT)).ok();
    stream.set_write_timeout(Some(HTTP_IO_TIMEOUT)).ok();

    let payload = serde_json::to_vec(&OpenAiEmbedRequest {
        model,
        input: inputs,
    })
    .context("failed to serialize embeddings request")?;

    let req_head = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        url.path,
        url.host_header,
        payload.len()
    );
    stream
        .write_all(req_head.as_bytes())
        .context("failed writing HTTP request headers")?;
    stream
        .write_all(&payload)
        .context("failed writing HTTP request body")?;
    stream.flush().ok();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .context("failed reading HTTP response status line")?;
    let status_code = parse_http_status_code(&status_line)?;

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .context("failed reading HTTP response header")?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key_lc = k.trim().to_ascii_lowercase();
            let val_trim = v.trim();
            if key_lc == "content-length" {
                if let Ok(cl) = val_trim.parse::<usize>() {
                    content_length = Some(cl);
                }
            } else if key_lc == "transfer-encoding"
                && val_trim.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }

    let body_bytes = if is_chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(cl) = content_length {
        let mut buf = vec![0u8; cl];
        reader
            .read_exact(&mut buf)
            .context("failed reading HTTP response body")?;
        buf
    } else {
        let mut buf = Vec::new();
        reader
            .read_to_end(&mut buf)
            .context("failed reading HTTP response body until EOF")?;
        buf
    };

    if !(200..300).contains(&status_code) {
        let preview = truncate_chars(&String::from_utf8_lossy(&body_bytes), 200);
        bail!(
            "embed endpoint {} returned HTTP {}: {}",
            embed_url,
            status_code,
            sanitize_text(&preview)
        );
    }

    let mut parsed: OpenAiEmbedResponse = serde_json::from_slice(&body_bytes)
        .with_context(|| format!("failed to parse embeddings JSON from {}", embed_url))?;
    if parsed.data.len() != inputs.len() {
        bail!(
            "embed endpoint {} returned {} embeddings for {} inputs",
            embed_url,
            parsed.data.len(),
            inputs.len()
        );
    }
    if parsed.data.iter().all(|it| it.index.is_some()) {
        parsed.data.sort_by_key(|it| it.index.unwrap_or(0));
    }
    Ok(parsed.data.into_iter().map(|it| it.embedding).collect())
}

fn parse_http_status_code(status_line: &str) -> Result<u16> {
    let mut parts = status_line.split_whitespace();
    let _http = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("empty HTTP status line"))?;
    let code_str = parts
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing HTTP status code in '{}'", status_line.trim()))?;
    code_str
        .parse::<u16>()
        .with_context(|| format!("invalid HTTP status code '{}'", code_str))
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader
            .read_line(&mut size_line)
            .context("failed reading HTTP chunk size")?;
        if n == 0 {
            break;
        }
        let hex_part = size_line
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        if hex_part.is_empty() {
            continue;
        }
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .with_context(|| format!("invalid HTTP chunk size '{}'", hex_part))?;
        if chunk_size == 0 {
            break;
        }
        let mut chunk = vec![0u8; chunk_size];
        reader
            .read_exact(&mut chunk)
            .context("failed reading HTTP chunk payload")?;
        out.extend_from_slice(&chunk);
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf);
    }
    Ok(out)
}

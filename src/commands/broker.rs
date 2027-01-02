//! Fast Access Broker (`catalog.sock` / Windows Named Pipe) and Multi-Host SW Query Contract.
//!
//! Provides a lightweight NDJSON v1 IPC daemon and transparent direct-fallback client:
//! - Unix: 100% safe Rust `UnixListener` / `UnixStream` (`0700` parent dir, `0600` socket, stale cleanup).
//! - Windows: isolated minimal Win32 Named Pipe FFI inside `#[cfg(windows)] mod win_pipe`.
//! - Low-RSS mtime-validated in-memory cache over `catalog.json`, `third_party.json`, and
//!   federated `<registry_dir>/hosts/*.json` snapshots.
//! - Pluggable `SearchBackend` hook for hybrid fulltext/vector search integration.

use crate::commands::catalog::{
    catalog_json_path, load_or_build_catalog, CatalogDocument, CatalogEntry, CatalogKind,
};
use crate::commands::index::{LoadedSearchIndex, SearchMode, SearchOptions};
use crate::fs_utils::format_bytes;
use crate::registry::RuntimeContext;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::SystemTime;

#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::time::Duration;

pub const BROKER_PROTOCOL_VERSION: u32 = 1;
pub const BROKER_MAX_REQUEST_BYTES: usize = 64 * 1024;
pub const BROKER_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const BROKER_INDEX_FILENAME: &str = "search_index.dcui";
pub const BROKER_THIRD_PARTY_FILENAME: &str = "third_party.json";
pub const BROKER_HOSTS_DIRNAME: &str = "hosts";
pub const LOCAL_HOST_ID: &str = "local";

/// Pluggable external search backend hook (e.g. hybrid BM25 + vector index).
pub type SearchBackend = fn(&RuntimeContext, &BrokerSearchParams) -> Result<Value>;

/// Parameters forwarded to either an external `SearchBackend` or the built-in lexical search.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerSearchParams {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    pub top_k: usize,
}

/// Canonical broker path & transport metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerPathInfo {
    pub endpoint: String,
    pub transport: String,
    pub catalog_path: String,
    pub index_path: String,
    pub third_party_path: String,
    pub index_exists: bool,
    pub index_bytes: u64,
    pub broker_running: bool,
}

/// NDJSON Protocol v1 request envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum BrokerRequest {
    Status,
    IndexPath,
    List {
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        domain: Option<String>,
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Find {
        query: String,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        domain: Option<String>,
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        tier: Option<String>,
        #[serde(default)]
        quantization: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Search {
        query: String,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        domain: Option<String>,
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        tier: Option<String>,
        #[serde(default)]
        quantization: Option<String>,
        #[serde(default)]
        top_k: Option<usize>,
    },
    Models {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        quantization: Option<String>,
        #[serde(default)]
        category: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    Datasets {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        domain: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    ThirdParty {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        kind: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        duplicates_only: bool,
        #[serde(default)]
        limit: Option<usize>,
    },
    Shutdown,
}

/// Options for running the foreground broker server.
#[derive(Clone, Default)]
pub struct BrokerServeOptions {
    pub endpoint: Option<String>,
    pub search_backend: Option<SearchBackend>,
    pub max_requests: Option<usize>,
}

/// Report returned when the foreground broker server exits cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerServeReport {
    pub endpoint: String,
    pub transport: String,
    pub requests_handled: usize,
    pub shutdown_requested: bool,
}

/// Options for querying the broker (with transparent direct-evaluation fallback).
#[derive(Clone)]
pub struct BrokerQueryOptions {
    pub endpoint: Option<String>,
    pub allow_direct_fallback: bool,
    pub search_backend: Option<SearchBackend>,
    pub timeout_ms: u64,
}

impl Default for BrokerQueryOptions {
    fn default() -> Self {
        Self {
            endpoint: None,
            allow_direct_fallback: true,
            search_backend: None,
            timeout_ms: 2_000,
        }
    }
}

/// Normalized catalog item returned by `list` and `find`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerCatalogItem {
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
    pub is_git: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Specialized projection returned by `models`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerModelProjection {
    pub id: String,
    pub name: String,
    pub host: String,
    pub tier: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    pub category: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    pub primary_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm_path: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Specialized projection returned by `datasets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerDatasetProjection {
    pub id: String,
    pub name: String,
    pub host: String,
    pub domain: String,
    pub tier: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    pub primary_path: String,
    pub restricted: bool,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Entry schema matching `<registry_dir>/third_party.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerThirdPartyEntry {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub is_symlink: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symlink_target: Option<String>,
    #[serde(default)]
    pub symlink_broken: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_origin_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_head: Option<String>,
    #[serde(default)]
    pub lifecycle_status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub used_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_group: Option<String>,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Built-in lexical search hit returned when no external `SearchBackend` is attached.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerSearchHit {
    pub id: String,
    pub kind: String,
    pub domain: String,
    pub category: String,
    pub name: String,
    pub host: String,
    pub tier: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantization: Option<String>,
    pub primary_path: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub score: f64,
}

#[derive(Debug, Default, Deserialize)]
struct ThirdPartyDocFile {
    #[serde(default)]
    entries: Vec<BrokerThirdPartyEntry>,
}

#[derive(Debug, Default, Deserialize)]
struct FederatedHostFile {
    #[serde(default)]
    entries: Vec<CatalogEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSignature {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    ino: u64,
}

#[derive(Debug, Clone)]
struct EnrichedEntry {
    entry: CatalogEntry,
    host: String,
    tier: String,
    quantization: Option<String>,
    size_bytes: Option<u64>,
    restricted: bool,
}

#[derive(Debug, Clone)]
struct CachedCatalog {
    generated_at: String,
    entries: Vec<EnrichedEntry>,
}

enum ReadLineOutcome {
    Eof,
    Line(String),
    TooLarge,
    InvalidUtf8,
}

/// Low-RSS, mtime-validated in-memory state used by both the broker daemon and direct fallback.
pub struct BrokerState {
    ctx: RuntimeContext,
    endpoint: String,
    search_backend: Option<SearchBackend>,
    local_catalog_sig: Option<FileSignature>,
    local_catalog: Option<CachedCatalog>,
    third_party_loaded: bool,
    third_party_present: bool,
    third_party_sig: Option<FileSignature>,
    third_party_entries: Vec<BrokerThirdPartyEntry>,
    hosts_dir_sig: Option<Vec<(String, FileSignature)>>,
    federated_hosts: BTreeMap<String, Vec<EnrichedEntry>>,
    search_index_sig: Option<FileSignature>,
    search_index: Option<LoadedSearchIndex>,
}

impl BrokerState {
    pub fn new(ctx: RuntimeContext, endpoint: String) -> Self {
        Self {
            ctx,
            endpoint,
            search_backend: None,
            local_catalog_sig: None,
            local_catalog: None,
            third_party_loaded: false,
            third_party_present: false,
            third_party_sig: None,
            third_party_entries: Vec::new(),
            hosts_dir_sig: None,
            federated_hosts: BTreeMap::new(),
            search_index_sig: None,
            search_index: None,
        }
    }

    pub fn with_search_backend(mut self, backend: SearchBackend) -> Self {
        self.search_backend = Some(backend);
        self
    }

    pub fn set_search_backend(&mut self, backend: Option<SearchBackend>) {
        self.search_backend = backend;
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Parses and handles a single raw NDJSON request line, returning `(response_json, should_shutdown)`.
    pub fn handle_raw_line(&mut self, raw_line: &str) -> (Value, bool) {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return (
                json!({
                    "ok": false,
                    "code": "invalid_request",
                    "error": "empty request line"
                }),
                false,
            );
        }
        let req: BrokerRequest = match serde_json::from_str(trimmed) {
            Ok(req) => req,
            Err(err) => {
                return (
                    json!({
                        "ok": false,
                        "code": "invalid_request",
                        "error": format!("malformed JSON request: {}", err)
                    }),
                    false,
                );
            }
        };
        match self.handle_request(&req) {
            Ok(res) => res,
            Err(err) => (
                json!({
                    "ok": false,
                    "code": "internal_error",
                    "error": format!("{:#}", err)
                }),
                false,
            ),
        }
    }

    /// Evaluates a parsed `BrokerRequest` against mtime-validated caches.
    pub fn handle_request(&mut self, req: &BrokerRequest) -> Result<(Value, bool)> {
        match req {
            BrokerRequest::Status => {
                self.refresh_all()?;
                let index_path = broker_index_path(&self.ctx);
                let (index_exists, index_bytes) = file_exists_and_len(&index_path);
                let mut catalog_entries = 0usize;
                let mut model_count = 0usize;
                let mut dataset_count = 0usize;
                for item in self.iter_all_entries() {
                    catalog_entries += 1;
                    match item.entry.kind {
                        CatalogKind::Model => model_count += 1,
                        CatalogKind::Dataset => dataset_count += 1,
                        _ => {}
                    }
                }
                let federated_hosts: Vec<String> = self.federated_hosts.keys().cloned().collect();
                let generated_at = self
                    .local_catalog
                    .as_ref()
                    .map(|c| c.generated_at.clone())
                    .unwrap_or_default();

                Ok((
                    json!({
                        "ok": true,
                        "version": env!("CARGO_PKG_VERSION"),
                        "protocol_version": BROKER_PROTOCOL_VERSION,
                        "role": "sw",
                        "host": LOCAL_HOST_ID,
                        "endpoint": self.endpoint,
                        "transport": broker_transport_name(),
                        "broker_running": true,
                        "catalog_path": catalog_json_path(&self.ctx).display().to_string(),
                        "index_path": index_path.display().to_string(),
                        "third_party_path": broker_third_party_path(&self.ctx).display().to_string(),
                        "index_exists": index_exists,
                        "index_bytes": index_bytes,
                        "catalog_entries": catalog_entries,
                        "model_count": model_count,
                        "dataset_count": dataset_count,
                        "third_party_count": self.third_party_entries.len(),
                        "federated_hosts": federated_hosts,
                        "generated_at": generated_at,
                    }),
                    false,
                ))
            }
            BrokerRequest::IndexPath => {
                let index_path = broker_index_path(&self.ctx);
                let (index_exists, index_bytes) = file_exists_and_len(&index_path);
                Ok((
                    json!({
                        "ok": true,
                        "catalog_path": catalog_json_path(&self.ctx).display().to_string(),
                        "index_path": index_path.display().to_string(),
                        "third_party_path": broker_third_party_path(&self.ctx).display().to_string(),
                        "endpoint": self.endpoint,
                        "transport": broker_transport_name(),
                        "index_exists": index_exists,
                        "index_bytes": index_bytes,
                    }),
                    false,
                ))
            }
            BrokerRequest::List {
                kind,
                domain,
                host,
                limit,
            } => {
                self.refresh_catalog_and_hosts()?;
                let mut items: Vec<BrokerCatalogItem> = self
                    .iter_all_entries()
                    .filter(|item| matches_kind_filter(item.entry.kind.as_str(), kind.as_deref()))
                    .filter(|item| matches_eq_ci(&item.entry.domain, domain.as_deref()))
                    .filter(|item| matches_host_filter(&item.host, host.as_deref()))
                    .map(enriched_to_catalog_item)
                    .collect();
                let total = items.len();
                if let Some(lim) = limit {
                    items.truncate(*lim);
                }
                Ok((
                    json!({
                        "ok": true,
                        "op": "list",
                        "total": total,
                        "count": items.len(),
                        "entries": items,
                    }),
                    false,
                ))
            }
            BrokerRequest::Find {
                query,
                kind,
                domain,
                host,
                tier,
                quantization,
                limit,
            } => {
                self.refresh_catalog_and_hosts()?;
                let tokens = tokenize_query(query);
                let mut scored: Vec<(u8, &EnrichedEntry)> = Vec::new();
                for item in self.iter_all_entries() {
                    if !matches_kind_filter(item.entry.kind.as_str(), kind.as_deref()) {
                        continue;
                    }
                    if !matches_eq_ci(&item.entry.domain, domain.as_deref()) {
                        continue;
                    }
                    if !matches_host_filter(&item.host, host.as_deref()) {
                        continue;
                    }
                    if !matches_tier_filter(&item.tier, tier.as_deref()) {
                        continue;
                    }
                    if !matches_quant_filter(item.quantization.as_deref(), quantization.as_deref())
                    {
                        continue;
                    }
                    if tokens.is_empty() {
                        scored.push((0, item));
                    } else if let Some(rank) = score_enriched_entry(item, &tokens) {
                        scored.push((rank, item));
                    }
                }
                scored.sort_by(|(ra, a), (rb, b)| {
                    ra.cmp(rb)
                        .then_with(|| (a.host != LOCAL_HOST_ID).cmp(&(b.host != LOCAL_HOST_ID)))
                        .then_with(|| a.host.cmp(&b.host))
                        .then_with(|| a.entry.kind.cmp(&b.entry.kind))
                        .then_with(|| a.entry.id.cmp(&b.entry.id))
                });
                let total = scored.len();
                let mut matches: Vec<BrokerCatalogItem> = scored
                    .into_iter()
                    .map(|(_, item)| enriched_to_catalog_item(item))
                    .collect();
                if let Some(lim) = limit {
                    matches.truncate(*lim);
                }
                Ok((
                    json!({
                        "ok": true,
                        "op": "find",
                        "query": query,
                        "total": total,
                        "count": matches.len(),
                        "matches": matches,
                    }),
                    false,
                ))
            }
            BrokerRequest::Search {
                query,
                mode,
                kind,
                domain,
                host,
                tier,
                quantization,
                top_k,
            } => {
                let params = BrokerSearchParams {
                    query: query.clone(),
                    mode: mode.clone(),
                    kind: kind.clone(),
                    domain: domain.clone(),
                    host: host.clone(),
                    tier: tier.clone(),
                    quantization: quantization.clone(),
                    top_k: top_k.unwrap_or(15).max(1),
                };
                if let Some(backend) = self.search_backend {
                    let mut val = backend(&self.ctx, &params)?;
                    if let Some(obj) = val.as_object_mut() {
                        obj.entry("ok".to_string()).or_insert_with(|| json!(true));
                        obj.entry("op".to_string())
                            .or_insert_with(|| json!("search"));
                    }
                    return Ok((val, false));
                }
                if let Some(val) = self.try_cached_dcui_search(&params)? {
                    return Ok((val, false));
                }
                let val = self.builtin_lexical_search(&params)?;
                Ok((val, false))
            }
            BrokerRequest::Models {
                query,
                host,
                quantization,
                category,
                limit,
            } => {
                self.refresh_catalog_and_hosts()?;
                let tokens = query.as_deref().map(tokenize_query).unwrap_or_default();
                let mut scored: Vec<(u8, &EnrichedEntry)> = Vec::new();
                for item in self.iter_all_entries() {
                    if item.entry.kind != CatalogKind::Model {
                        continue;
                    }
                    if !matches_host_filter(&item.host, host.as_deref()) {
                        continue;
                    }
                    if !matches_quant_filter(item.quantization.as_deref(), quantization.as_deref())
                    {
                        continue;
                    }
                    if !matches_category_filter(&item.entry.category, category.as_deref()) {
                        continue;
                    }
                    if tokens.is_empty() {
                        scored.push((0, item));
                    } else if let Some(rank) = score_enriched_entry(item, &tokens) {
                        scored.push((rank, item));
                    }
                }
                scored.sort_by(|(ra, a), (rb, b)| {
                    ra.cmp(rb)
                        .then_with(|| (a.host != LOCAL_HOST_ID).cmp(&(b.host != LOCAL_HOST_ID)))
                        .then_with(|| a.host.cmp(&b.host))
                        .then_with(|| a.entry.id.cmp(&b.entry.id))
                });
                let total = scored.len();
                let mut models: Vec<BrokerModelProjection> = scored
                    .into_iter()
                    .map(|(_, item)| BrokerModelProjection {
                        id: item.entry.id.clone(),
                        name: item.entry.name.clone(),
                        host: item.host.clone(),
                        tier: item.tier.clone(),
                        quantization: item.quantization.clone(),
                        category: item.entry.category.clone(),
                        size_bytes: item.size_bytes,
                        primary_path: item.entry.primary_path.clone(),
                        hot_path: item.entry.hot_path.clone(),
                        warm_path: item.entry.warm_path.clone(),
                        summary: item.entry.summary.clone(),
                        tags: item.entry.tags.clone(),
                    })
                    .collect();
                if let Some(lim) = limit {
                    models.truncate(*lim);
                }
                Ok((
                    json!({
                        "ok": true,
                        "op": "models",
                        "total": total,
                        "count": models.len(),
                        "models": models,
                    }),
                    false,
                ))
            }
            BrokerRequest::Datasets {
                query,
                host,
                domain,
                limit,
            } => {
                self.refresh_catalog_and_hosts()?;
                let tokens = query.as_deref().map(tokenize_query).unwrap_or_default();
                let mut scored: Vec<(u8, &EnrichedEntry)> = Vec::new();
                for item in self.iter_all_entries() {
                    if item.entry.kind != CatalogKind::Dataset {
                        continue;
                    }
                    if !matches_host_filter(&item.host, host.as_deref()) {
                        continue;
                    }
                    if !matches_eq_ci(&item.entry.domain, domain.as_deref()) {
                        continue;
                    }
                    if tokens.is_empty() {
                        scored.push((0, item));
                    } else if let Some(rank) = score_enriched_entry(item, &tokens) {
                        scored.push((rank, item));
                    }
                }
                scored.sort_by(|(ra, a), (rb, b)| {
                    ra.cmp(rb)
                        .then_with(|| (a.host != LOCAL_HOST_ID).cmp(&(b.host != LOCAL_HOST_ID)))
                        .then_with(|| a.host.cmp(&b.host))
                        .then_with(|| a.entry.id.cmp(&b.entry.id))
                });
                let total = scored.len();
                let mut datasets: Vec<BrokerDatasetProjection> = scored
                    .into_iter()
                    .map(|(_, item)| BrokerDatasetProjection {
                        id: item.entry.id.clone(),
                        name: item.entry.name.clone(),
                        host: item.host.clone(),
                        domain: item.entry.domain.clone(),
                        tier: item.tier.clone(),
                        size_bytes: item.size_bytes,
                        primary_path: item.entry.primary_path.clone(),
                        restricted: item.restricted,
                        summary: item.entry.summary.clone(),
                        tags: item.entry.tags.clone(),
                    })
                    .collect();
                if let Some(lim) = limit {
                    datasets.truncate(*lim);
                }
                Ok((
                    json!({
                        "ok": true,
                        "op": "datasets",
                        "total": total,
                        "count": datasets.len(),
                        "datasets": datasets,
                    }),
                    false,
                ))
            }
            BrokerRequest::ThirdParty {
                query,
                kind,
                status,
                duplicates_only,
                limit,
            } => {
                self.refresh_third_party()?;
                let tokens = query.as_deref().map(tokenize_query).unwrap_or_default();
                let mut scored: Vec<(u8, &BrokerThirdPartyEntry)> = Vec::new();
                for entry in &self.third_party_entries {
                    if !matches_eq_ci(&entry.kind, kind.as_deref()) {
                        continue;
                    }
                    if !matches_eq_ci(&entry.lifecycle_status, status.as_deref()) {
                        continue;
                    }
                    if *duplicates_only && entry.duplicate_group.is_none() {
                        continue;
                    }
                    if tokens.is_empty() {
                        scored.push((0, entry));
                    } else if let Some(rank) = score_third_party_entry(entry, &tokens) {
                        scored.push((rank, entry));
                    }
                }
                scored.sort_by(|(ra, a), (rb, b)| ra.cmp(rb).then_with(|| a.id.cmp(&b.id)));
                let total = scored.len();
                let mut entries: Vec<BrokerThirdPartyEntry> =
                    scored.into_iter().map(|(_, e)| e.clone()).collect();
                if let Some(lim) = limit {
                    entries.truncate(*lim);
                }
                Ok((
                    json!({
                        "ok": true,
                        "op": "third_party",
                        "present": self.third_party_present,
                        "total": total,
                        "count": entries.len(),
                        "entries": entries,
                    }),
                    false,
                ))
            }
            BrokerRequest::Shutdown => Ok((
                json!({
                    "ok": true,
                    "shutting_down": true,
                }),
                true,
            )),
        }
    }

    fn builtin_lexical_search(&mut self, params: &BrokerSearchParams) -> Result<Value> {
        self.refresh_all()?;
        let tokens = tokenize_query(&params.query);
        let mut hits: Vec<BrokerSearchHit> = Vec::new();

        for item in self.iter_all_entries() {
            if !matches_kind_filter(item.entry.kind.as_str(), params.kind.as_deref()) {
                continue;
            }
            if !matches_eq_ci(&item.entry.domain, params.domain.as_deref()) {
                continue;
            }
            if !matches_host_filter(&item.host, params.host.as_deref()) {
                continue;
            }
            if !matches_tier_filter(&item.tier, params.tier.as_deref()) {
                continue;
            }
            if !matches_quant_filter(
                item.quantization.as_deref(),
                params.quantization.as_deref(),
            ) {
                continue;
            }
            let rank = if tokens.is_empty() {
                0
            } else {
                match score_enriched_entry(item, &tokens) {
                    Some(r) => r,
                    None => continue,
                }
            };
            let score = rank_to_score(rank);
            hits.push(BrokerSearchHit {
                id: item.entry.id.clone(),
                kind: item.entry.kind.as_str().to_string(),
                domain: item.entry.domain.clone(),
                category: item.entry.category.clone(),
                name: item.entry.name.clone(),
                host: item.host.clone(),
                tier: item.tier.clone(),
                quantization: item.quantization.clone(),
                primary_path: item.entry.primary_path.clone(),
                summary: item.entry.summary.clone(),
                tags: item.entry.tags.clone(),
                score,
            });
        }

        // Also search third_party.json entries unless excluded by kind/host/tier/quantization filters.
        let include_tp = params
            .kind
            .as_deref()
            .is_none_or(|k| k.eq_ignore_ascii_case("third_party") || k.eq_ignore_ascii_case("all"))
            && matches_host_filter(LOCAL_HOST_ID, params.host.as_deref())
            && matches_tier_filter("code", params.tier.as_deref())
            && params.quantization.is_none();

        if include_tp {
            for tp in &self.third_party_entries {
                if !matches_eq_ci(&tp.domain, params.domain.as_deref()) {
                    continue;
                }
                let rank = if tokens.is_empty() {
                    1
                } else {
                    match score_third_party_entry(tp, &tokens) {
                        Some(r) => r,
                        None => continue,
                    }
                };
                hits.push(BrokerSearchHit {
                    id: tp.id.clone(),
                    kind: "third_party".to_string(),
                    domain: tp.domain.clone(),
                    category: tp.category.clone(),
                    name: tp.name.clone(),
                    host: LOCAL_HOST_ID.to_string(),
                    tier: "code".to_string(),
                    quantization: None,
                    primary_path: tp.path.clone(),
                    summary: tp.summary.clone(),
                    tags: tp.tags.clone(),
                    score: rank_to_score(rank),
                });
            }
        }

        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| (a.host != LOCAL_HOST_ID).cmp(&(b.host != LOCAL_HOST_ID)))
                .then_with(|| a.host.cmp(&b.host))
                .then_with(|| a.id.cmp(&b.id))
        });

        let total = hits.len();
        hits.truncate(params.top_k);
        Ok(json!({
            "ok": true,
            "op": "search",
            "query": params.query,
            "mode": params.mode.as_deref().unwrap_or("lexical"),
            "backend": "builtin_lexical",
            "total": total,
            "count": hits.len(),
            "hits": hits,
        }))
    }

    fn refresh_all(&mut self) -> Result<()> {
        self.refresh_catalog_and_hosts()?;
        self.refresh_third_party()?;
        Ok(())
    }

    fn try_cached_dcui_search(&mut self, params: &BrokerSearchParams) -> Result<Option<Value>> {
        let index_path = broker_index_path(&self.ctx);
        let sig = file_signature(&index_path);
        if sig.is_none() {
            self.search_index_sig = None;
            self.search_index = None;
            return Ok(None);
        }
        if self.search_index_sig != sig || self.search_index.is_none() {
            match LoadedSearchIndex::load_from_file(&index_path) {
                Ok(loaded) => {
                    self.search_index_sig = sig;
                    self.search_index = Some(loaded);
                }
                Err(_) => {
                    self.search_index_sig = None;
                    self.search_index = None;
                    return Ok(None);
                }
            }
        }
        let Some(idx) = self.search_index.as_ref() else {
            return Ok(None);
        };
        let mode = match params
            .mode
            .as_deref()
            .unwrap_or("hybrid")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "fulltext" => SearchMode::Fulltext,
            "vector" => SearchMode::Vector,
            _ => SearchMode::Hybrid,
        };
        let resp = idx.search(&SearchOptions {
            query: params.query.clone(),
            mode,
            kind: params.kind.clone(),
            domain: params.domain.clone(),
            host: params.host.clone(),
            tier: params.tier.clone(),
            quantization: params.quantization.clone(),
            category: None,
            top_k: params.top_k.max(1),
            embed_url: None,
            embed_model: None,
        })?;
        let mut val = serde_json::to_value(&resp)?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("ok".to_string(), json!(true));
            obj.insert("op".to_string(), json!("search"));
            obj.insert("backend".to_string(), json!("dcui_hybrid"));
            obj.insert("count".to_string(), json!(resp.hits.len()));
        }
        Ok(Some(val))
    }

    fn refresh_catalog_and_hosts(&mut self) -> Result<()> {
        self.refresh_local_catalog()?;
        self.refresh_federated_hosts()?;
        Ok(())
    }

    fn refresh_local_catalog(&mut self) -> Result<()> {
        let path = catalog_json_path(&self.ctx);
        let current_sig = file_signature(&path);
        match current_sig {
            Some(sig) => {
                if self.local_catalog.is_some() && self.local_catalog_sig.as_ref() == Some(&sig) {
                    return Ok(());
                }
                let raw = fs::read_to_string(&path)
                    .with_context(|| format!("failed to read {}", path.display()))?;
                let doc: CatalogDocument = serde_json::from_str(&raw)
                    .with_context(|| format!("failed to parse {}", path.display()))?;
                let enriched = doc
                    .entries
                    .into_iter()
                    .map(|entry| enrich_entry(&self.ctx, entry, LOCAL_HOST_ID))
                    .collect();
                self.local_catalog = Some(CachedCatalog {
                    generated_at: doc.generated_at,
                    entries: enriched,
                });
                self.local_catalog_sig = Some(sig);
            }
            None => {
                if self.local_catalog.is_some() && self.local_catalog_sig.is_none() {
                    return Ok(());
                }
                let (doc, _) = load_or_build_catalog(&self.ctx)?;
                let enriched = doc
                    .entries
                    .into_iter()
                    .map(|entry| enrich_entry(&self.ctx, entry, LOCAL_HOST_ID))
                    .collect();
                self.local_catalog = Some(CachedCatalog {
                    generated_at: doc.generated_at,
                    entries: enriched,
                });
                self.local_catalog_sig = None;
            }
        }
        Ok(())
    }

    fn refresh_third_party(&mut self) -> Result<()> {
        let path = broker_third_party_path(&self.ctx);
        let current_sig = file_signature(&path);
        match current_sig {
            Some(sig) => {
                if self.third_party_loaded && self.third_party_sig.as_ref() == Some(&sig) {
                    return Ok(());
                }
                let raw = fs::read_to_string(&path)
                    .with_context(|| format!("failed to read {}", path.display()))?;
                let entries: Vec<BrokerThirdPartyEntry> =
                    if let Ok(doc) = serde_json::from_str::<ThirdPartyDocFile>(&raw) {
                        doc.entries
                    } else if let Ok(list) = serde_json::from_str::<Vec<BrokerThirdPartyEntry>>(&raw)
                    {
                        list
                    } else {
                        bail!("failed to parse {}", path.display());
                    };
                self.third_party_entries = entries;
                self.third_party_present = true;
                self.third_party_sig = Some(sig);
                self.third_party_loaded = true;
            }
            None => {
                self.third_party_entries.clear();
                self.third_party_present = false;
                self.third_party_sig = None;
                self.third_party_loaded = true;
            }
        }
        Ok(())
    }

    fn refresh_federated_hosts(&mut self) -> Result<()> {
        let hosts_dir = broker_hosts_dir(&self.ctx);
        if !hosts_dir.is_dir() {
            if !self.federated_hosts.is_empty() || self.hosts_dir_sig.is_some() {
                self.federated_hosts.clear();
                self.hosts_dir_sig = None;
            }
            return Ok(());
        }

        let mut sigs: Vec<(String, FileSignature)> = Vec::new();
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        let rd = fs::read_dir(&hosts_dir)
            .with_context(|| format!("failed to read {}", hosts_dir.display()))?;
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let alias = stem.trim();
            if alias.is_empty() || alias.eq_ignore_ascii_case(LOCAL_HOST_ID) {
                continue;
            }
            if let Some(sig) = file_signature(&path) {
                sigs.push((alias.to_string(), sig));
                files.push((alias.to_string(), path));
            }
        }
        sigs.sort_by(|a, b| a.0.cmp(&b.0));
        files.sort_by(|a, b| a.0.cmp(&b.0));

        if self.hosts_dir_sig.as_ref() == Some(&sigs) {
            return Ok(());
        }

        let mut loaded: BTreeMap<String, Vec<EnrichedEntry>> = BTreeMap::new();
        for (alias, path) in files {
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let raw_entries: Vec<CatalogEntry> =
                if let Ok(doc) = serde_json::from_str::<FederatedHostFile>(&raw) {
                    doc.entries
                } else if let Ok(list) = serde_json::from_str::<Vec<CatalogEntry>>(&raw) {
                    list
                } else {
                    continue;
                };
            let enriched = raw_entries
                .into_iter()
                .map(|entry| enrich_entry(&self.ctx, entry, &alias))
                .collect();
            loaded.insert(alias, enriched);
        }

        self.federated_hosts = loaded;
        self.hosts_dir_sig = Some(sigs);
        Ok(())
    }

    fn iter_all_entries(&self) -> impl Iterator<Item = &EnrichedEntry> {
        let local_iter = self
            .local_catalog
            .as_ref()
            .into_iter()
            .flat_map(|c| c.entries.iter());
        let fed_iter = self.federated_hosts.values().flat_map(|v| v.iter());
        local_iter.chain(fed_iter)
    }
}

/// Returns the canonical platform transport identifier (`"unix_socket"` or `"windows_named_pipe"`).
pub fn broker_transport_name() -> &'static str {
    #[cfg(windows)]
    {
        "windows_named_pipe"
    }
    #[cfg(not(windows))]
    {
        "unix_socket"
    }
}

/// Sanitizes a username into a safe lowercase ASCII slug for Windows Named Pipe names.
pub fn sanitize_pipe_user(raw: &str) -> String {
    let sanitized: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .map(|c| c.to_ascii_lowercase())
        .take(48)
        .collect();
    if sanitized.is_empty() {
        "user".to_string()
    } else {
        sanitized
    }
}

/// Resolves the default broker endpoint for the current platform:
/// - Unix: `$DCUE_BROKER_SOCK` -> `$XDG_RUNTIME_DIR/dcue/catalog.sock` -> `<temp_dir>/dcue-broker/catalog.sock`
/// - Windows: `$DCUE_BROKER_PIPE` -> `\\.\pipe\dcue-catalog-<sanitized_user>`
pub fn default_broker_endpoint() -> String {
    #[cfg(windows)]
    {
        if let Some(pipe) = env::var("DCUE_BROKER_PIPE")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            return pipe;
        }
        let raw_user = env::var("USERNAME")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| env::var("USER").ok().filter(|v| !v.trim().is_empty()))
            .unwrap_or_else(|| "user".to_string());
        format!(r"\\.\pipe\dcue-catalog-{}", sanitize_pipe_user(&raw_user))
    }
    #[cfg(not(windows))]
    {
        if let Some(sock) = env::var("DCUE_BROKER_SOCK")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
        {
            return sock;
        }
        if let Some(xdg) = env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            return PathBuf::from(xdg)
                .join("dcue")
                .join("catalog.sock")
                .display()
                .to_string();
        }
        env::temp_dir()
            .join("dcue-broker")
            .join("catalog.sock")
            .display()
            .to_string()
    }
}

pub fn broker_index_path(ctx: &RuntimeContext) -> PathBuf {
    ctx.registry_dir.join(BROKER_INDEX_FILENAME)
}

pub fn broker_third_party_path(ctx: &RuntimeContext) -> PathBuf {
    ctx.registry_dir.join(BROKER_THIRD_PARTY_FILENAME)
}

pub fn broker_hosts_dir(ctx: &RuntimeContext) -> PathBuf {
    ctx.registry_dir.join(BROKER_HOSTS_DIRNAME)
}

/// Detects canonical quantization tags (`BF16`, `FP8`, `NVFP4`, `FITQ`, `GGUF`, `AWQ`, `INT8`, `INT4`, `FP16`).
pub fn detect_quantization_tag(text: &str) -> Option<String> {
    let upper = text.to_ascii_uppercase();
    for (needle, canonical) in [
        ("NVFP4", "NVFP4"),
        ("BF16", "BF16"),
        ("FP16", "FP16"),
        ("FP8", "FP8"),
        ("FITQ", "FITQ"),
        ("GGUF", "GGUF"),
        ("AWQ", "AWQ"),
        ("INT8", "INT8"),
        ("INT4", "INT4"),
    ] {
        if upper.contains(needle) {
            return Some(canonical.to_string());
        }
    }
    None
}

/// Runs the foreground NDJSON broker server on the configured Unix socket or Windows Named Pipe.
pub fn run_broker_serve(
    ctx: &RuntimeContext,
    opts: &BrokerServeOptions,
) -> Result<BrokerServeReport> {
    run_broker_serve_with_ready(ctx, opts, None)
}

/// Foreground broker server entrypoint with an optional readiness channel notified as soon as the
/// socket or Named Pipe is bound and accepting connections.
pub fn run_broker_serve_with_ready(
    ctx: &RuntimeContext,
    opts: &BrokerServeOptions,
    ready: Option<mpsc::Sender<String>>,
) -> Result<BrokerServeReport> {
    let endpoint = opts
        .endpoint
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_broker_endpoint);

    let mut state = BrokerState::new(ctx.clone(), endpoint.clone());
    state.set_search_backend(opts.search_backend);

    // Warm the cache once before accepting so the first query is already sub-millisecond.
    let _ = state.refresh_all();

    #[cfg(unix)]
    {
        serve_unix(&endpoint, &mut state, opts.max_requests, ready)
    }
    #[cfg(windows)]
    {
        serve_windows(&endpoint, &mut state, opts.max_requests, ready)
    }
}

/// Sends a query to the running broker daemon, or transparently falls back to direct in-process
/// `BrokerState` evaluation (`fallback_direct: true`) when no daemon is running.
pub fn run_broker_query(
    ctx: &RuntimeContext,
    req: &BrokerRequest,
    opts: &BrokerQueryOptions,
) -> Result<Value> {
    let endpoint = opts
        .endpoint
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_broker_endpoint);

    let payload = serde_json::to_string(req).context("failed to serialize broker request")?;
    if payload.len() > BROKER_MAX_REQUEST_BYTES {
        bail!(
            "broker request exceeds {} byte limit ({} bytes)",
            BROKER_MAX_REQUEST_BYTES,
            payload.len()
        );
    }

    if let Some(raw_response) = try_query_endpoint(&endpoint, &payload, opts.timeout_ms)? {
        let mut val: Value = serde_json::from_str(raw_response.trim())
            .with_context(|| format!("invalid JSON response from broker {}", endpoint))?;
        if let Some(obj) = val.as_object_mut() {
            obj.entry("fallback_direct".to_string())
                .or_insert_with(|| json!(false));
        }
        return Ok(val);
    }

    if !opts.allow_direct_fallback {
        bail!("broker is not running on {}", endpoint);
    }

    if matches!(req, BrokerRequest::Shutdown) {
        return Ok(json!({
            "ok": true,
            "shutting_down": false,
            "broker_running": false,
            "fallback_direct": true,
            "endpoint": endpoint,
        }));
    }

    let mut state = BrokerState::new(ctx.clone(), endpoint);
    state.set_search_backend(opts.search_backend);
    let (mut val, _) = state.handle_request(req)?;
    if let Some(obj) = val.as_object_mut() {
        obj.insert("fallback_direct".to_string(), json!(true));
        if matches!(req, BrokerRequest::Status) {
            obj.insert("broker_running".to_string(), json!(false));
        }
    }
    Ok(val)
}

/// Queries broker status (live daemon if running, else direct fallback with `broker_running: false`).
pub fn run_broker_status(ctx: &RuntimeContext, opts: &BrokerQueryOptions) -> Result<Value> {
    run_broker_query(ctx, &BrokerRequest::Status, opts)
}

/// Returns canonical broker endpoint, transport, catalog/index/third-party paths, and liveness.
pub fn run_broker_path(ctx: &RuntimeContext, opts: &BrokerQueryOptions) -> Result<BrokerPathInfo> {
    let endpoint = opts
        .endpoint
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(default_broker_endpoint);
    let index_path = broker_index_path(ctx);
    let (index_exists, index_bytes) = file_exists_and_len(&index_path);
    let broker_running = probe_broker_running(&endpoint);

    Ok(BrokerPathInfo {
        endpoint,
        transport: broker_transport_name().to_string(),
        catalog_path: catalog_json_path(ctx).display().to_string(),
        index_path: index_path.display().to_string(),
        third_party_path: broker_third_party_path(ctx).display().to_string(),
        index_exists,
        index_bytes,
        broker_running,
    })
}

/// Prints canonical broker path metadata in JSON or concise human-readable form.
pub fn print_broker_path(info: &BrokerPathInfo, json_out: bool) {
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(info).unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }
    println!("endpoint: {}", info.endpoint);
    println!("transport: {}", info.transport);
    println!("broker_running: {}", info.broker_running);
    println!("catalog_path: {}", info.catalog_path);
    println!("index_path: {}", info.index_path);
    println!(
        "index_status: {} ({})",
        if info.index_exists { "present" } else { "missing" },
        format_bytes(info.index_bytes)
    );
    println!("third_party_path: {}", info.third_party_path);
}

/// Prints any broker JSON response in JSON or concise human-readable tabular form.
pub fn print_broker_response(resp: &Value, json_out: bool) {
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(resp).unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }

    if resp.get("ok").and_then(Value::as_bool) == Some(false) {
        let code = resp
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("error");
        let msg = resp
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown broker error");
        println!("ERROR [{}]: {}", code, msg);
        return;
    }

    if resp.get("shutting_down").is_some() {
        let stopping = resp
            .get("shutting_down")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        println!(
            "broker shutdown: {}",
            if stopping { "accepted" } else { "not running" }
        );
        return;
    }

    if resp.get("role").and_then(Value::as_str) == Some("sw") {
        let running = resp
            .get("broker_running")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let fallback = resp
            .get("fallback_direct")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        println!(
            "dcue broker v{} (role=sw, running={}, fallback_direct={})",
            resp.get("version").and_then(Value::as_str).unwrap_or("?"),
            running,
            fallback
        );
        println!(
            "endpoint: {} ({})",
            resp.get("endpoint").and_then(Value::as_str).unwrap_or(""),
            resp.get("transport").and_then(Value::as_str).unwrap_or("")
        );
        println!(
            "counts: entries={} models={} datasets={} third_party={}",
            resp.get("catalog_entries")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            resp.get("model_count").and_then(Value::as_u64).unwrap_or(0),
            resp.get("dataset_count")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            resp.get("third_party_count")
                .and_then(Value::as_u64)
                .unwrap_or(0)
        );
        if let Some(hosts) = resp.get("federated_hosts").and_then(Value::as_array) {
            let names: Vec<&str> = hosts.iter().filter_map(Value::as_str).collect();
            if !names.is_empty() {
                println!("federated_hosts: {}", names.join(", "));
            }
        }
        return;
    }

    if let Some(models) = resp.get("models").and_then(Value::as_array) {
        println!(
            "models: {} / {}",
            models.len(),
            resp.get("total").and_then(Value::as_u64).unwrap_or(0)
        );
        for m in models {
            println!(
                "  [{} | {} | {}] {} -> {}",
                m.get("host").and_then(Value::as_str).unwrap_or("local"),
                m.get("tier").and_then(Value::as_str).unwrap_or("-"),
                m.get("quantization")
                    .and_then(Value::as_str)
                    .unwrap_or("-"),
                m.get("name").and_then(Value::as_str).unwrap_or(""),
                m.get("primary_path").and_then(Value::as_str).unwrap_or("")
            );
        }
        return;
    }

    if let Some(datasets) = resp.get("datasets").and_then(Value::as_array) {
        println!(
            "datasets: {} / {}",
            datasets.len(),
            resp.get("total").and_then(Value::as_u64).unwrap_or(0)
        );
        for ds in datasets {
            let restricted = ds
                .get("restricted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            println!(
                "  [{} | {} | restricted={}] {} -> {}",
                ds.get("host").and_then(Value::as_str).unwrap_or("local"),
                ds.get("domain").and_then(Value::as_str).unwrap_or("-"),
                restricted,
                ds.get("name").and_then(Value::as_str).unwrap_or(""),
                ds.get("primary_path").and_then(Value::as_str).unwrap_or("")
            );
        }
        return;
    }

    for list_key in ["matches", "hits", "entries"] {
        if let Some(rows) = resp.get(list_key).and_then(Value::as_array) {
            println!(
                "{}: {} / {}",
                list_key,
                rows.len(),
                resp.get("total").and_then(Value::as_u64).unwrap_or(0)
            );
            for row in rows {
                let kind = row.get("kind").and_then(Value::as_str).unwrap_or("-");
                let host = row.get("host").and_then(Value::as_str).unwrap_or("local");
                let name = row.get("name").and_then(Value::as_str).unwrap_or("");
                let path = row
                    .get("primary_path")
                    .or_else(|| row.get("path"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                println!("  [{} | {}] {} -> {}", host, kind, name, path);
            }
            return;
        }
    }

    println!(
        "{}",
        serde_json::to_string_pretty(resp).unwrap_or_else(|_| "{}".to_string())
    );
}

/// Probes whether a broker daemon is actively listening on `endpoint`.
pub fn probe_broker_running(endpoint: &str) -> bool {
    #[cfg(unix)]
    {
        UnixStream::connect(endpoint).is_ok()
    }
    #[cfg(windows)]
    {
        win_pipe::probe_named_pipe(endpoint)
    }
}

fn dispatch_read_outcome(state: &mut BrokerState, outcome: ReadLineOutcome) -> Option<(String, bool)> {
    let (resp, should_shutdown) = match outcome {
        ReadLineOutcome::Eof => return None,
        ReadLineOutcome::TooLarge => (
            json!({
                "ok": false,
                "code": "payload_too_large",
                "error": format!(
                    "request exceeds maximum size of {} bytes",
                    BROKER_MAX_REQUEST_BYTES
                )
            }),
            false,
        ),
        ReadLineOutcome::InvalidUtf8 => (
            json!({
                "ok": false,
                "code": "invalid_utf8",
                "error": "request line is not valid UTF-8"
            }),
            false,
        ),
        ReadLineOutcome::Line(line) => state.handle_raw_line(&line),
    };
    let encoded = serde_json::to_string(&resp)
        .unwrap_or_else(|_| r#"{"ok":false,"code":"encode_error","error":"failed to encode response"}"#.to_string());
    Some((encoded, should_shutdown))
}

#[cfg(unix)]
struct UnixSocketGuard(PathBuf);

#[cfg(unix)]
impl Drop for UnixSocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
fn serve_unix(
    endpoint: &str,
    state: &mut BrokerState,
    max_requests: Option<usize>,
    ready: Option<mpsc::Sender<String>>,
) -> Result<BrokerServeReport> {
    let sock_path = PathBuf::from(endpoint);
    if let Some(parent) = sock_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create socket parent dir {}", parent.display()))?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to chmod 0700 {}", parent.display()))?;
    }

    if let Ok(meta) = fs::symlink_metadata(&sock_path) {
        if UnixStream::connect(&sock_path).is_ok() {
            bail!(
                "another broker daemon is already listening on {}",
                sock_path.display()
            );
        }
        if !meta.file_type().is_socket() {
            bail!(
                "refusing to unlink non-socket path at {}",
                sock_path.display()
            );
        }
        fs::remove_file(&sock_path)
            .with_context(|| format!("failed to remove stale socket {}", sock_path.display()))?;
    }

    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("failed to bind Unix socket {}", sock_path.display()))?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to chmod 0600 {}", sock_path.display()))?;
    let _guard = UnixSocketGuard(sock_path);

    if let Some(tx) = ready {
        let _ = tx.send(endpoint.to_string());
    }

    let mut requests_handled = 0usize;
    let mut shutdown_requested = false;

    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(_) => continue,
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let outcome = {
            let mut reader = BufReader::new(&stream);
            match read_line_bounded(&mut reader, BROKER_MAX_REQUEST_BYTES) {
                Ok(o) => o,
                Err(_) => continue,
            }
        };

        let Some((encoded, should_shutdown)) = dispatch_read_outcome(state, outcome) else {
            continue;
        };

        let mut writer = &stream;
        let _ = writer.write_all(encoded.as_bytes());
        let _ = writer.write_all(b"\n");
        let _ = writer.flush();

        requests_handled += 1;
        if should_shutdown {
            shutdown_requested = true;
            break;
        }
        if let Some(max_req) = max_requests {
            if requests_handled >= max_req {
                break;
            }
        }
    }

    Ok(BrokerServeReport {
        endpoint: endpoint.to_string(),
        transport: broker_transport_name().to_string(),
        requests_handled,
        shutdown_requested,
    })
}

#[cfg(unix)]
fn try_query_endpoint(endpoint: &str, payload: &str, timeout_ms: u64) -> Result<Option<String>> {
    let mut stream = match UnixStream::connect(endpoint) {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    let timeout = Duration::from_millis(timeout_ms.max(100));
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    stream
        .write_all(payload.as_bytes())
        .with_context(|| format!("failed to write broker request to {}", endpoint))?;
    stream
        .write_all(b"\n")
        .with_context(|| format!("failed to terminate broker request to {}", endpoint))?;
    stream
        .flush()
        .with_context(|| format!("failed to flush broker request to {}", endpoint))?;

    let mut reader = BufReader::new(stream);
    match read_line_bounded(&mut reader, BROKER_MAX_RESPONSE_BYTES)? {
        ReadLineOutcome::Line(line) => Ok(Some(line)),
        ReadLineOutcome::Eof => bail!("broker {} closed connection without a response", endpoint),
        ReadLineOutcome::TooLarge => bail!(
            "broker {} response exceeded {} byte limit",
            endpoint,
            BROKER_MAX_RESPONSE_BYTES
        ),
        ReadLineOutcome::InvalidUtf8 => {
            bail!("broker {} returned non-UTF-8 response", endpoint)
        }
    }
}

#[cfg(unix)]
fn read_line_bounded<R: BufRead>(reader: &mut R, max_bytes: usize) -> Result<ReadLineOutcome> {
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            if out.is_empty() {
                return Ok(ReadLineOutcome::Eof);
            }
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if out.len().saturating_add(pos) > max_bytes {
                reader.consume(pos + 1);
                return Ok(ReadLineOutcome::TooLarge);
            }
            out.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let avail = buf.len();
        if out.len().saturating_add(avail) > max_bytes {
            reader.consume(avail);
            return Ok(ReadLineOutcome::TooLarge);
        }
        out.extend_from_slice(buf);
        reader.consume(avail);
    }
    if out.last() == Some(&b'\r') {
        out.pop();
    }
    match String::from_utf8(out) {
        Ok(s) => Ok(ReadLineOutcome::Line(s)),
        Err(_) => Ok(ReadLineOutcome::InvalidUtf8),
    }
}

#[cfg(windows)]
fn serve_windows(
    endpoint: &str,
    state: &mut BrokerState,
    max_requests: Option<usize>,
    ready: Option<mpsc::Sender<String>>,
) -> Result<BrokerServeReport> {
    let (requests_handled, shutdown_requested) = win_pipe::serve_named_pipe(
        endpoint,
        BROKER_MAX_REQUEST_BYTES,
        max_requests,
        ready,
        |outcome| dispatch_read_outcome(state, outcome),
    )?;
    Ok(BrokerServeReport {
        endpoint: endpoint.to_string(),
        transport: broker_transport_name().to_string(),
        requests_handled,
        shutdown_requested,
    })
}

#[cfg(windows)]
fn try_query_endpoint(endpoint: &str, payload: &str, timeout_ms: u64) -> Result<Option<String>> {
    let clamped = timeout_ms.clamp(100, u32::MAX as u64) as u32;
    win_pipe::query_named_pipe(endpoint, payload, clamped, BROKER_MAX_RESPONSE_BYTES)
}

#[cfg(windows)]
mod win_pipe {
    use super::ReadLineOutcome;
    use anyhow::{bail, Result};
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::mpsc;

    type Handle = *mut c_void;
    type Bool = i32;
    type Dword = u32;

    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const PIPE_ACCESS_DUPLEX: Dword = 0x0000_0003;
    const PIPE_TYPE_BYTE: Dword = 0x0000_0000;
    const PIPE_READMODE_BYTE: Dword = 0x0000_0000;
    const PIPE_WAIT: Dword = 0x0000_0000;
    const PIPE_UNLIMITED_INSTANCES: Dword = 255;
    const PIPE_BUFFER_SIZE: Dword = 65_536;
    const GENERIC_READ: Dword = 0x8000_0000;
    const GENERIC_WRITE: Dword = 0x4000_0000;
    const OPEN_EXISTING: Dword = 3;
    const ERROR_BROKEN_PIPE: Dword = 109;
    const ERROR_SEM_TIMEOUT: Dword = 121;
    const ERROR_PIPE_BUSY: Dword = 231;
    const ERROR_PIPE_CONNECTED: Dword = 535;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: Dword,
            pipe_mode: Dword,
            max_instances: Dword,
            out_buffer_size: Dword,
            in_buffer_size: Dword,
            default_timeout: Dword,
            security_attributes: *mut c_void,
        ) -> Handle;
        fn ConnectNamedPipe(pipe: Handle, overlapped: *mut c_void) -> Bool;
        fn DisconnectNamedPipe(pipe: Handle) -> Bool;
        fn FlushFileBuffers(file: Handle) -> Bool;
        fn CreateFileW(
            file_name: *const u16,
            desired_access: Dword,
            share_mode: Dword,
            security_attributes: *mut c_void,
            creation_disposition: Dword,
            flags_and_attributes: Dword,
            template_file: Handle,
        ) -> Handle;
        fn WaitNamedPipeW(pipe_name: *const u16, timeout_ms: Dword) -> Bool;
        fn ReadFile(
            file: Handle,
            buffer: *mut c_void,
            bytes_to_read: Dword,
            bytes_read: *mut Dword,
            overlapped: *mut c_void,
        ) -> Bool;
        fn WriteFile(
            file: Handle,
            buffer: *const c_void,
            bytes_to_write: Dword,
            bytes_written: *mut Dword,
            overlapped: *mut c_void,
        ) -> Bool;
        fn CloseHandle(handle: Handle) -> Bool;
        fn GetLastError() -> Dword;
    }

    struct PipeHandle(Handle);

    impl Drop for PipeHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn probe_named_pipe(pipe_name: &str) -> bool {
        if !pipe_name.starts_with(r"\\.\pipe\") {
            return false;
        }
        let wide = to_wide_null(pipe_name);
        let ok = unsafe { WaitNamedPipeW(wide.as_ptr(), 50) };
        if ok != 0 {
            return true;
        }
        let err = unsafe { GetLastError() };
        err == ERROR_SEM_TIMEOUT
    }

    pub(super) fn serve_named_pipe<F>(
        pipe_name: &str,
        max_request_bytes: usize,
        max_requests: Option<usize>,
        ready: Option<mpsc::Sender<String>>,
        mut on_request: F,
    ) -> Result<(usize, bool)>
    where
        F: FnMut(ReadLineOutcome) -> Option<(String, bool)>,
    {
        if !pipe_name.starts_with(r"\\.\pipe\") {
            bail!(
                "invalid Windows named pipe endpoint '{}': must start with \\\\.\\pipe\\",
                pipe_name
            );
        }
        if probe_named_pipe(pipe_name) {
            bail!(
                "another broker daemon is already listening on {}",
                pipe_name
            );
        }

        let wide = to_wide_null(pipe_name);
        let raw_handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUFFER_SIZE,
                PIPE_BUFFER_SIZE,
                2_000,
                ptr::null_mut(),
            )
        };
        if raw_handle == INVALID_HANDLE_VALUE || raw_handle.is_null() {
            let err = unsafe { GetLastError() };
            bail!(
                "CreateNamedPipeW failed for {} (Win32 error {})",
                pipe_name,
                err
            );
        }
        let pipe = PipeHandle(raw_handle);

        if let Some(tx) = ready {
            let _ = tx.send(pipe_name.to_string());
        }

        let mut requests_handled = 0usize;
        let mut shutdown_requested = false;

        loop {
            let connected = unsafe { ConnectNamedPipe(pipe.0, ptr::null_mut()) };
            if connected == 0 {
                let err = unsafe { GetLastError() };
                if err != ERROR_PIPE_CONNECTED {
                    bail!("ConnectNamedPipe failed (Win32 error {})", err);
                }
            }

            let outcome = read_line_pipe(pipe.0, max_request_bytes)?;
            if let Some((encoded, should_shutdown)) = on_request(outcome) {
                let mut line_bytes = encoded.into_bytes();
                line_bytes.push(b'\n');
                let _ = write_all_pipe(pipe.0, &line_bytes);
                unsafe {
                    FlushFileBuffers(pipe.0);
                }
                requests_handled += 1;
                if should_shutdown {
                    shutdown_requested = true;
                }
            }

            unsafe {
                DisconnectNamedPipe(pipe.0);
            }

            if shutdown_requested {
                break;
            }
            if let Some(max_req) = max_requests {
                if requests_handled >= max_req {
                    break;
                }
            }
        }

        Ok((requests_handled, shutdown_requested))
    }

    pub(super) fn query_named_pipe(
        pipe_name: &str,
        payload: &str,
        timeout_ms: u32,
        max_response_bytes: usize,
    ) -> Result<Option<String>> {
        if !pipe_name.starts_with(r"\\.\pipe\") {
            return Ok(None);
        }
        let wide = to_wide_null(pipe_name);
        let mut handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null_mut(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = unsafe { GetLastError() };
            if err == ERROR_PIPE_BUSY {
                let waited = unsafe { WaitNamedPipeW(wide.as_ptr(), timeout_ms) };
                if waited != 0 {
                    handle = unsafe {
                        CreateFileW(
                            wide.as_ptr(),
                            GENERIC_READ | GENERIC_WRITE,
                            0,
                            ptr::null_mut(),
                            OPEN_EXISTING,
                            0,
                            ptr::null_mut(),
                        )
                    };
                }
            }
        }
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Ok(None);
        }
        let pipe = PipeHandle(handle);

        let mut req_bytes = payload.as_bytes().to_vec();
        req_bytes.push(b'\n');
        write_all_pipe(pipe.0, &req_bytes)?;
        unsafe {
            FlushFileBuffers(pipe.0);
        }

        match read_line_pipe(pipe.0, max_response_bytes)? {
            ReadLineOutcome::Line(line) => Ok(Some(line)),
            ReadLineOutcome::Eof => bail!("named pipe {} closed without response", pipe_name),
            ReadLineOutcome::TooLarge => bail!(
                "named pipe {} response exceeded {} bytes",
                pipe_name,
                max_response_bytes
            ),
            ReadLineOutcome::InvalidUtf8 => {
                bail!("named pipe {} returned invalid UTF-8", pipe_name)
            }
        }
    }

    fn read_line_pipe(handle: Handle, max_bytes: usize) -> Result<ReadLineOutcome> {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];

        loop {
            let mut bytes_read: Dword = 0;
            let ok = unsafe {
                ReadFile(
                    handle,
                    chunk.as_mut_ptr() as *mut c_void,
                    chunk.len() as Dword,
                    &mut bytes_read,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_BROKEN_PIPE {
                    break;
                }
                bail!("ReadFile failed on named pipe (Win32 error {})", err);
            }
            if bytes_read == 0 {
                break;
            }
            let slice = &chunk[..bytes_read as usize];
            if let Some(pos) = slice.iter().position(|&b| b == b'\n') {
                if out.len().saturating_add(pos) > max_bytes {
                    return Ok(ReadLineOutcome::TooLarge);
                }
                out.extend_from_slice(&slice[..pos]);
                break;
            }
            if out.len().saturating_add(slice.len()) > max_bytes {
                return Ok(ReadLineOutcome::TooLarge);
            }
            out.extend_from_slice(slice);
        }

        if out.is_empty() {
            return Ok(ReadLineOutcome::Eof);
        }
        if out.last() == Some(&b'\r') {
            out.pop();
        }
        match String::from_utf8(out) {
            Ok(s) => Ok(ReadLineOutcome::Line(s)),
            Err(_) => Ok(ReadLineOutcome::InvalidUtf8),
        }
    }

    fn write_all_pipe(handle: Handle, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let mut written: Dword = 0;
            let chunk_len = data.len().min(u32::MAX as usize) as Dword;
            let ok = unsafe {
                WriteFile(
                    handle,
                    data.as_ptr() as *const c_void,
                    chunk_len,
                    &mut written,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                bail!("WriteFile failed on named pipe (Win32 error {})", err);
            }
            if written == 0 {
                bail!("WriteFile wrote 0 bytes on named pipe");
            }
            data = &data[written as usize..];
        }
        Ok(())
    }
}

fn file_signature(path: &Path) -> Option<FileSignature> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(FileSignature {
        modified: meta.modified().ok(),
        len: meta.len(),
        #[cfg(unix)]
        ino: meta.ino(),
    })
}

fn file_exists_and_len(path: &Path) -> (bool, u64) {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => (true, meta.len()),
        _ => (false, 0),
    }
}

fn enrich_entry(ctx: &RuntimeContext, entry: CatalogEntry, host: &str) -> EnrichedEntry {
    let tier = infer_entry_tier(&entry, host);
    let quantization = detect_entry_quantization(&entry);
    let size_bytes = if host == LOCAL_HOST_ID {
        fast_entry_size_bytes(&entry)
    } else {
        None
    };
    let restricted = is_entry_restricted(ctx, &entry);
    EnrichedEntry {
        entry,
        host: host.to_string(),
        tier,
        quantization,
        size_bytes,
        restricted,
    }
}

fn infer_entry_tier(entry: &CatalogEntry, host: &str) -> String {
    match (&entry.hot_path, &entry.warm_path) {
        (Some(_), Some(_)) => "hot+warm".to_string(),
        (Some(_), None) => "hot".to_string(),
        (None, Some(_)) => "warm".to_string(),
        (None, None) => {
            if host != LOCAL_HOST_ID {
                "remote".to_string()
            } else if entry.code_path.is_some()
                || matches!(
                    entry.kind,
                    CatalogKind::Code | CatalogKind::Component | CatalogKind::Repo
                )
            {
                "code".to_string()
            } else {
                "warm".to_string()
            }
        }
    }
}

fn detect_entry_quantization(entry: &CatalogEntry) -> Option<String> {
    if let Some(q) = detect_quantization_tag(&entry.name) {
        return Some(q);
    }
    for tag in &entry.tags {
        if let Some(q) = detect_quantization_tag(tag) {
            return Some(q);
        }
    }
    detect_quantization_tag(&entry.primary_path)
}

fn fast_entry_size_bytes(entry: &CatalogEntry) -> Option<u64> {
    if entry.primary_path.is_empty() {
        return None;
    }
    let meta = fs::metadata(&entry.primary_path).ok()?;
    if meta.is_file() {
        Some(meta.len())
    } else {
        None
    }
}

fn is_entry_restricted(ctx: &RuntimeContext, entry: &CatalogEntry) -> bool {
    let mut restricted_labels: Vec<String> = vec!["restricted".to_string()];
    for s in &ctx.policy.catalog.restricted_sensitivities {
        if !restricted_labels
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(s))
        {
            restricted_labels.push(s.to_ascii_lowercase());
        }
    }

    if restricted_labels
        .iter()
        .any(|lbl| entry.category.eq_ignore_ascii_case(lbl))
    {
        return true;
    }

    for tag in &entry.tags {
        if tag.eq_ignore_ascii_case("metadata-only")
            || restricted_labels
                .iter()
                .any(|lbl| tag.eq_ignore_ascii_case(lbl))
        {
            return true;
        }
    }

    let primary_norm = entry.primary_path.replace('\\', "/").to_ascii_lowercase();
    if primary_norm.contains("/restricted/") {
        return true;
    }

    for spec in &ctx.policy.catalog.restricted_dataset_dirs {
        if spec.path.trim().is_empty() {
            continue;
        }
        let dir = ctx
            .resolve_warm_path(&spec.path)
            .display()
            .to_string()
            .replace('\\', "/")
            .to_ascii_lowercase();
        if !dir.is_empty() && primary_norm.starts_with(&dir) {
            return true;
        }
    }

    false
}

fn enriched_to_catalog_item(item: &EnrichedEntry) -> BrokerCatalogItem {
    BrokerCatalogItem {
        id: item.entry.id.clone(),
        kind: item.entry.kind.as_str().to_string(),
        domain: item.entry.domain.clone(),
        category: item.entry.category.clone(),
        name: item.entry.name.clone(),
        host: item.host.clone(),
        tier: item.tier.clone(),
        quantization: item.quantization.clone(),
        size_bytes: item.size_bytes,
        primary_path: item.entry.primary_path.clone(),
        hot_path: item.entry.hot_path.clone(),
        warm_path: item.entry.warm_path.clone(),
        code_path: item.entry.code_path.clone(),
        is_git: item.entry.is_git,
        summary: item.entry.summary.clone(),
        tags: item.entry.tags.clone(),
    }
}

fn tokenize_query(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

fn matches_eq_ci(value: &str, filter: Option<&str>) -> bool {
    match filter.map(str::trim).filter(|f| !f.is_empty()) {
        None => true,
        Some(f) if f.eq_ignore_ascii_case("all") || f == "*" => true,
        Some(f) => value.eq_ignore_ascii_case(f),
    }
}

fn matches_kind_filter(value: &str, filter: Option<&str>) -> bool {
    matches_eq_ci(value, filter)
}

fn matches_host_filter(host: &str, filter: Option<&str>) -> bool {
    matches_eq_ci(host, filter)
}

fn matches_quant_filter(quant: Option<&str>, filter: Option<&str>) -> bool {
    let Some(f) = filter.map(str::trim).filter(|f| !f.is_empty()) else {
        return true;
    };
    if f.eq_ignore_ascii_case("all") || f == "*" {
        return true;
    }
    let normalized = detect_quantization_tag(f).unwrap_or_else(|| f.to_ascii_uppercase());
    quant.is_some_and(|q| q.eq_ignore_ascii_case(&normalized) || q.eq_ignore_ascii_case(f))
}

fn matches_category_filter(category: &str, filter: Option<&str>) -> bool {
    let Some(f) = filter.map(str::trim).filter(|f| !f.is_empty()) else {
        return true;
    };
    let cat_lc = category.to_ascii_lowercase();
    let f_lc = f.to_ascii_lowercase();
    cat_lc == f_lc || cat_lc.contains(&f_lc)
}

fn matches_tier_filter(tier: &str, filter: Option<&str>) -> bool {
    let Some(f) = filter.map(str::trim).filter(|f| !f.is_empty()) else {
        return true;
    };
    if f.eq_ignore_ascii_case("all") || f == "*" {
        return true;
    }
    let t_lc = tier.to_ascii_lowercase();
    let f_lc = f.to_ascii_lowercase();
    match f_lc.as_str() {
        "hot" => t_lc == "hot" || t_lc == "hot+warm" || t_lc == "hot-only",
        "warm" => t_lc == "warm" || t_lc == "hot+warm" || t_lc == "warm-only",
        "both" => t_lc == "hot+warm" || t_lc == "both",
        _ => t_lc == f_lc,
    }
}

fn score_enriched_entry(item: &EnrichedEntry, tokens: &[String]) -> Option<u8> {
    let e = &item.entry;
    let name_lc = e.name.to_ascii_lowercase();
    let id_lc = e.id.to_ascii_lowercase();
    let domain_lc = e.domain.to_ascii_lowercase();
    let cat_lc = e.category.to_ascii_lowercase();
    let kind_lc = e.kind.as_str();
    let host_lc = item.host.to_ascii_lowercase();
    let tier_lc = item.tier.to_ascii_lowercase();
    let quant_lc = item
        .quantization
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let primary_lc = e.primary_path.to_ascii_lowercase();
    let hot_lc = e.hot_path.as_deref().unwrap_or("").to_ascii_lowercase();
    let warm_lc = e.warm_path.as_deref().unwrap_or("").to_ascii_lowercase();
    let code_lc = e.code_path.as_deref().unwrap_or("").to_ascii_lowercase();
    let summary_lc = e.summary.to_ascii_lowercase();
    let tags_lc = e.tags.join(" ").to_ascii_lowercase();

    let mut worst_rank: u8 = 0;
    for tok in tokens {
        let rank = if name_lc == *tok || id_lc == *tok {
            0
        } else if name_lc.starts_with(tok) || id_lc.starts_with(tok) {
            1
        } else if name_lc.contains(tok) || id_lc.contains(tok) {
            2
        } else if primary_lc.contains(tok)
            || hot_lc.contains(tok)
            || warm_lc.contains(tok)
            || code_lc.contains(tok)
            || domain_lc.contains(tok)
            || cat_lc.contains(tok)
            || kind_lc.contains(tok)
            || host_lc.contains(tok)
            || tier_lc.contains(tok)
            || quant_lc.contains(tok)
            || tags_lc.contains(tok)
        {
            3
        } else if summary_lc.contains(tok) {
            4
        } else {
            return None;
        };
        if rank > worst_rank {
            worst_rank = rank;
        }
    }
    Some(worst_rank)
}

fn score_third_party_entry(entry: &BrokerThirdPartyEntry, tokens: &[String]) -> Option<u8> {
    let name_lc = entry.name.to_ascii_lowercase();
    let id_lc = entry.id.to_ascii_lowercase();
    let kind_lc = entry.kind.to_ascii_lowercase();
    let domain_lc = entry.domain.to_ascii_lowercase();
    let cat_lc = entry.category.to_ascii_lowercase();
    let path_lc = entry.path.to_ascii_lowercase();
    let url_lc = entry
        .git_origin_url
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    let status_lc = entry.lifecycle_status.to_ascii_lowercase();
    let used_lc = entry.used_by.join(" ").to_ascii_lowercase();
    let tags_lc = entry.tags.join(" ").to_ascii_lowercase();
    let summary_lc = entry.summary.to_ascii_lowercase();

    let mut worst_rank: u8 = 0;
    for tok in tokens {
        let rank = if name_lc == *tok || id_lc == *tok {
            0
        } else if name_lc.starts_with(tok) || id_lc.starts_with(tok) {
            1
        } else if name_lc.contains(tok) || id_lc.contains(tok) {
            2
        } else if path_lc.contains(tok)
            || url_lc.contains(tok)
            || kind_lc.contains(tok)
            || domain_lc.contains(tok)
            || cat_lc.contains(tok)
            || status_lc.contains(tok)
            || used_lc.contains(tok)
            || tags_lc.contains(tok)
        {
            3
        } else if summary_lc.contains(tok) {
            4
        } else {
            return None;
        };
        if rank > worst_rank {
            worst_rank = rank;
        }
    }
    Some(worst_rank)
}

fn rank_to_score(rank: u8) -> f64 {
    match rank {
        0 => 1.0,
        1 => 0.85,
        2 => 0.70,
        3 => 0.50,
        _ => 0.30,
    }
}

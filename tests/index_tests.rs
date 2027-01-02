use dcue::commands::catalog::{run_catalog_build, CatalogBuildOptions};
use dcue::commands::index::{
    detect_quantization, run_index_build, run_index_path, run_index_status, run_search,
    search_index_path, tokenize, IndexBuildOptions, LoadedSearchIndex, SearchMode, SearchOptions,
};
use dcue::registry::{save_domain_registry, RuntimeContext};
use dcue::schema::{
    ArchiveZoneSpec, CodeTreeSpec, Domain, DomainRegistry, ModelRootSpec, PolicyConfig,
    ProjectEntry, ProjectStatus, RestrictedDatasetDirSpec, Sensitivity, SharedDataset,
    SharedRegistry, Tier, SCHEMA_VERSION,
};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;
use tempfile::TempDir;

struct IndexTestEnv {
    _tmp: TempDir,
    warm: PathBuf,
    registry: PathBuf,
    ctx: RuntimeContext,
}

impl IndexTestEnv {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let hot = tmp.path().join("hot");
        let warm = tmp.path().join("warm");
        let registry = warm.join("shared/registry");

        for rel in [
            "work/acme/vision_ws",
            "work/personal/avatar_studio",
            "work/acme/secret_ws",
            "shared/models/external/comfyui/diffusion_models",
        ] {
            fs::create_dir_all(hot.join(rel)).unwrap();
        }

        for rel in [
            "code/acme/projects/vision_tracker/.git",
            "code/acme/projects/vision_tracker/doc",
            "code/personal/projects/avatar_pipeline/.git",
            "code/personal/projects/avatar_pipeline/docs",
            "code/personal/projects/quant_bench/.git",
            "shared/datasets/public/speech_korpora",
            "shared/datasets/restricted/intake/batch_01",
            "shared/registry",
            "archive/confidential/vault_01",
            "archive/personal/books",
            "third_party_local/concept_notes",
        ] {
            fs::create_dir_all(warm.join(rel)).unwrap();
        }

        // Non-restricted project READMEs & doc headings (includes U+00B7 to verify sanitization)
        fs::write(
            warm.join("code/acme/projects/vision_tracker/README.md"),
            "# Vision Tracker\n\nHigh-speed ocular pupil tracking \u{00B7} segmentation engine in Rust.\n",
        )
        .unwrap();
        fs::write(
            warm.join("code/acme/projects/vision_tracker/doc/architecture.md"),
            "# Architecture Overview\n\n## Kalman Pupil Filter\n\nDetails omitted.\n\n### Subpixel Edge Kernel\n",
        )
        .unwrap();

        fs::write(
            warm.join("code/personal/projects/avatar_pipeline/README.md"),
            "# 아바타 파이프라인\n\n실사 아바타 생성 및 데이터셋 전처리 워크플로우.\n",
        )
        .unwrap();
        fs::write(
            warm.join("code/personal/projects/avatar_pipeline/docs/quant_guide.md"),
            "# 양자화 가이드\n\n## 모델 추론 최적화\n",
        )
        .unwrap();

        fs::write(
            warm.join("code/personal/projects/quant_bench/README.md"),
            "# Quant Bench\n\nLatency benchmark harness for quantized diffusion and language weights.\n",
        )
        .unwrap();

        // Restricted sentinels that MUST NEVER be read or indexed
        fs::write(
            warm.join("shared/datasets/restricted/intake/batch_01/README.md"),
            "# XYZZY_FORBIDDEN_PAYLOAD_9911\n",
        )
        .unwrap();
        fs::write(
            warm.join("archive/confidential/vault_01/README.md"),
            "# XYZZY_FORBIDDEN_PAYLOAD_8822\n",
        )
        .unwrap();
        fs::write(
            hot.join("work/acme/secret_ws/README.md"),
            "# XYZZY_FORBIDDEN_PAYLOAD_7733\n",
        )
        .unwrap();

        // Distinct quantizations of the same base model (must remain distinct entries)
        fs::write(
            hot.join("shared/models/external/comfyui/diffusion_models/qwen_image_edit_2511_fp8mixed.safetensors"),
            vec![0u8; 4096],
        )
        .unwrap();
        fs::write(
            hot.join("shared/models/external/comfyui/diffusion_models/qwen_image_edit_2511_bf16.safetensors"),
            vec![0u8; 8192],
        )
        .unwrap();
        fs::write(
            hot.join("shared/models/external/comfyui/diffusion_models/minimax_h3_int4.safetensors"),
            vec![0u8; 2048],
        )
        .unwrap();

        // Third-party concept markdown file
        fs::write(
            warm.join("third_party_local/concept_notes/hybrid_rrf.md"),
            "# Hybrid RRF Concept\n\nReciprocal Rank Fusion combines BM25 and vector embeddings.\n",
        )
        .unwrap();

        let mut policy = PolicyConfig {
            domains: vec!["acme".to_string(), "personal".to_string()],
            ..PolicyConfig::default()
        };
        policy.roots.hot = hot.to_string_lossy().to_string();
        policy.roots.warm = warm.to_string_lossy().to_string();
        policy.roots.registry = registry.to_string_lossy().to_string();
        policy.catalog.code_trees = vec![
            CodeTreeSpec {
                path: "code/acme/projects".to_string(),
                domain: "acme".to_string(),
                category: "development".to_string(),
                single_entry: false,
                name: None,
            },
            CodeTreeSpec {
                path: "code/personal/projects".to_string(),
                domain: "personal".to_string(),
                category: "milestone".to_string(),
                single_entry: false,
                name: None,
            },
        ];
        policy.catalog.archive_zones = vec![
            ArchiveZoneSpec {
                zone: "confidential".to_string(),
                domain: "acme".to_string(),
                metadata_only: true,
                tags: vec!["restricted".to_string()],
                summary: Some("Restricted archive".to_string()),
            },
            ArchiveZoneSpec {
                zone: "personal".to_string(),
                domain: "personal".to_string(),
                metadata_only: false,
                tags: Vec::new(),
                summary: None,
            },
        ];
        policy.catalog.restricted_dataset_dirs = vec![RestrictedDatasetDirSpec {
            path: "shared/datasets/restricted/intake".to_string(),
            domain: "acme".to_string(),
            category: "restricted".to_string(),
            tags: vec!["restricted".to_string()],
            summary: Some("Restricted intake".to_string()),
        }];
        policy.catalog.model_roots = vec![ModelRootSpec {
            group: "comfyui".to_string(),
            tier: "hot".to_string(),
            path: "shared/models/external/comfyui".to_string(),
            domain: "shared".to_string(),
            max_depth: 3,
        }];

        fs::write(
            registry.join("policy.toml"),
            toml::to_string_pretty(&policy).unwrap(),
        )
        .unwrap();

        let shared = SharedRegistry {
            schema_version: SCHEMA_VERSION,
            datasets: vec![SharedDataset {
                id: "speech_korpora".to_string(),
                zone: "public".to_string(),
                warm_path: warm
                    .join("shared/datasets/public/speech_korpora")
                    .to_string_lossy()
                    .to_string(),
                hot_path: None,
                card_ref: None,
                source_url: None,
                license: Some("MIT".to_string()),
                notes: Some("Korean speech benchmark corpus 데이터셋".to_string()),
            }],
            assets: Vec::new(),
        };
        fs::write(
            registry.join("shared.toml"),
            toml::to_string_pretty(&shared).unwrap(),
        )
        .unwrap();

        // Domain registry with a restricted workspace (whose README must NEVER be read)
        let mut acme_reg = DomainRegistry::new(Domain::parse("acme").unwrap());
        acme_reg.projects.push(ProjectEntry {
            id: "secret_ws".to_string(),
            domain: Domain::parse("acme").unwrap(),
            status: ProjectStatus::Active,
            tier: Tier::Hot,
            hot_path: Some(hot.join("work/acme/secret_ws").to_string_lossy().to_string()),
            warm_path: None,
            code_repo: None,
            compat_symlink: None,
            dataset_refs: Vec::new(),
            archive_target: None,
            sensitivity: Some(Sensitivity::parse("restricted").unwrap()),
            layout: None,
            archive_slot: None,
            permissions: None,
            permanent_retention: None,
            auto_delete: None,
            retention_cap: None,
            external_upload: None,
            created_at: "2027-01-01T00:00:00Z".to_string(),
            updated_at: "2027-01-01T00:00:00Z".to_string(),
            notes: Some("Restricted metadata-only workspace".to_string()),
        });
        save_domain_registry(&registry, &acme_reg).unwrap();

        let ctx = RuntimeContext::load(Some(&registry), Some(&hot), Some(&warm), Some(2))
            .expect("load runtime ctx");
        run_catalog_build(&ctx, &CatalogBuildOptions { apply: true }).expect("build catalog");

        Self {
            _tmp: tmp,
            warm,
            registry,
            ctx,
        }
    }

    fn write_third_party_json(&self) {
        let concept_path = self
            .warm
            .join("third_party_local/concept_notes/hybrid_rrf.md")
            .to_string_lossy()
            .to_string();
        let tp = serde_json::json!({
            "schema_version": 1,
            "generated_at": "2027-01-02T00:00:00Z",
            "entries": [
                {
                    "id": "third_party/concept/hybrid_rrf",
                    "name": "hybrid_rrf_paper",
                    "kind": "concept_doc",
                    "domain": "shared",
                    "category": "concepts",
                    "path": concept_path,
                    "git_origin_url": "https://github.com/example/hybrid-rrf",
                    "lifecycle_status": "adopted",
                    "used_by": ["vision_tracker", "dcue"],
                    "summary": "Hybrid RRF ranking architecture note for search engines",
                    "tags": ["retrieval", "rrf"]
                }
            ]
        });
        fs::write(
            self.registry.join("third_party.json"),
            serde_json::to_string_pretty(&tp).unwrap(),
        )
        .unwrap();
    }

    fn write_federated_host_json(&self) {
        let hosts_dir = self.registry.join("hosts");
        fs::create_dir_all(&hosts_dir).unwrap();
        let remote = serde_json::json!({
            "schema_version": 1,
            "generated_at": "2027-01-02T00:00:00Z",
            "entries": [
                {
                    "id": "model/remote/flux_pro_nvfp4",
                    "kind": "model",
                    "domain": "shared",
                    "category": "diffusion",
                    "name": "flux_pro_nvfp4.safetensors",
                    "primary_path": "/srv/models/diffusion/flux_pro_nvfp4.safetensors",
                    "size_bytes": 12345678,
                    "summary": "Remote GPU node NVFP4 diffusion checkpoint",
                    "tags": ["diffusion", "nvfp4"]
                },
                {
                    "id": "dataset/remote/motion_capture_v2",
                    "kind": "dataset",
                    "domain": "personal",
                    "category": "motion",
                    "name": "motion_capture_v2",
                    "primary_path": "/srv/datasets/motion_capture_v2",
                    "summary": "3D humanoid motion capture archive on gpu-node",
                    "tags": ["avatar", "motion"]
                }
            ]
        });
        fs::write(
            hosts_dir.join("gpu-node.json"),
            serde_json::to_string_pretty(&remote).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn test_tokenizer_ascii_camel_snake_paths_and_korean() {
    let t_snake = tokenize("vision_pupil_tracker");
    assert!(t_snake.contains(&"vision".to_string()));
    assert!(t_snake.contains(&"pupil".to_string()));
    assert!(t_snake.contains(&"tracker".to_string()));

    let t_camel = tokenize("camelCaseHTMLParser");
    assert!(t_camel.contains(&"camel".to_string()));
    assert!(t_camel.contains(&"case".to_string()));
    assert!(t_camel.contains(&"html".to_string()));
    assert!(t_camel.contains(&"parser".to_string()));
    assert!(t_camel.contains(&"camelcasehtmlparser".to_string()));

    let t_paths = tokenize(r"C:\Users\dev\myProject/src/commands/index.rs");
    assert!(t_paths.contains(&"my".to_string()));
    assert!(t_paths.contains(&"project".to_string()));
    assert!(t_paths.contains(&"commands".to_string()));
    assert!(t_paths.contains(&"index".to_string()));

    let t_ko = tokenize("아바타 양자화 데이터셋");
    for expected in [
        "아바타",
        "아바",
        "바타",
        "양자화",
        "양자",
        "자화",
        "데이터셋",
        "데이",
        "이터",
        "터셋",
    ] {
        assert!(
            t_ko.contains(&expected.to_string()),
            "missing Korean token '{}' in {:?}",
            expected,
            t_ko
        );
    }
}

#[test]
fn test_detect_quantization_all_canonical_tags_and_no_false_positives() {
    let cases = [
        ("qwen_image_edit_2511_fp8mixed.safetensors", Some("FP8")),
        ("flux_dev_bf16.safetensors", Some("BF16")),
        ("video_gen_NVFP4_v2.safetensors", Some("NVFP4")),
        ("codec_fitq_weights.bin", Some("FITQ")),
        ("llama3-8b-Q4_K_M.gguf", Some("GGUF")),
        ("qwen-72b-awq", Some("AWQ")),
        ("encoder_int8_convrot.safetensors", Some("INT8")),
        ("minimax-h3-ref2va-int4.safetensors", Some("INT4")),
        ("sdxl_base_fp16.safetensors", Some("FP16")),
        ("ModelFp8Mixed", Some("FP8")),
        ("sprint4_roadmap.md", None),
        ("checkpoint_v1_clean.safetensors", None),
    ];
    for (input, expected) in cases {
        assert_eq!(
            detect_quantization(input).as_deref(),
            expected,
            "mismatch for '{}'",
            input
        );
    }
}

#[test]
fn test_binary_dcui_roundtrip_status_path_and_distinct_quantizations() {
    let env = IndexTestEnv::new();

    // Before building: path reports exists=false, status reports exists=false, search falls back to in-memory
    let path_before = run_index_path(&env.ctx).unwrap();
    assert!(!path_before.exists);
    let status_before = run_index_status(&env.ctx).unwrap();
    assert!(!status_before.exists);
    assert!(status_before.stale);

    let fallback_resp = run_search(
        &env.ctx,
        &SearchOptions {
            query: "vision_tracker".to_string(),
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(!fallback_resp.loaded_from_index);
    assert!(!fallback_resp.hits.is_empty());
    assert_eq!(fallback_resp.hits[0].doc.name, "vision_tracker");

    // Dry-run does not create file
    let dry = run_index_build(&env.ctx, &IndexBuildOptions::default()).unwrap();
    assert!(!dry.applied);
    assert!(!search_index_path(&env.ctx).exists());
    assert!(dry.doc_count >= 5);
    assert_eq!(dry.vec_dim, 256);

    // Apply writes compact DCUI binary atomically
    let built = run_index_build(
        &env.ctx,
        &IndexBuildOptions {
            apply: true,
            ..IndexBuildOptions::default()
        },
    )
    .unwrap();
    assert!(built.applied);
    assert!(built.index_path.is_file());
    let raw = fs::read(&built.index_path).unwrap();
    assert_eq!(&raw[0..4], b"DCUI");
    assert_eq!(u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]), 1);

    // Status reports valid & not stale
    let status = run_index_status(&env.ctx).unwrap();
    assert!(status.exists);
    assert!(status.valid);
    assert!(!status.stale);
    assert_eq!(status.doc_count, built.doc_count);
    assert_eq!(status.vocab_count, built.vocab_count);
    assert_eq!(status.vec_dim, 256);
    assert_eq!(status.embed_mode, "local-hybrid-v1");

    // Reusable LoadedSearchIndex verifies mtime freshness and distinct quantizations
    let loaded = LoadedSearchIndex::load_from_file(&built.index_path).unwrap();
    assert!(loaded.is_fresh_on_disk());
    assert_eq!(loaded.doc_count(), built.doc_count);

    let fp8_hits = loaded
        .search(&SearchOptions {
            query: "qwen_image_edit".to_string(),
            kind: Some("model".to_string()),
            quantization: Some("FP8".to_string()),
            ..SearchOptions::default()
        })
        .unwrap();
    assert_eq!(fp8_hits.hits.len(), 1);
    assert_eq!(fp8_hits.hits[0].doc.quantization.as_deref(), Some("FP8"));
    assert_eq!(fp8_hits.hits[0].doc.size_bytes, Some(4096));

    let bf16_hits = loaded
        .search(&SearchOptions {
            query: "qwen_image_edit".to_string(),
            kind: Some("model".to_string()),
            quantization: Some("BF16".to_string()),
            ..SearchOptions::default()
        })
        .unwrap();
    assert_eq!(bf16_hits.hits.len(), 1);
    assert_eq!(bf16_hits.hits[0].doc.quantization.as_deref(), Some("BF16"));
    assert_eq!(bf16_hits.hits[0].doc.size_bytes, Some(8192));

    // Verify U+00B7 in vision_tracker README was sanitized to '/'
    let vision = loaded
        .search(&SearchOptions {
            query: "Kalman Pupil Filter".to_string(),
            mode: SearchMode::Fulltext,
            ..SearchOptions::default()
        })
        .unwrap();
    assert!(!vision.hits.is_empty());
    assert_eq!(vision.hits[0].doc.name, "vision_tracker");
    assert!(!vision.hits[0].doc.snippet.contains('\u{00B7}'));
    assert!(!vision.hits[0].doc.summary.contains('\u{00B7}'));
}

#[test]
fn test_bm25_vs_vector_vs_hybrid_rrf_and_korean_queries() {
    let env = IndexTestEnv::new();
    run_index_build(
        &env.ctx,
        &IndexBuildOptions {
            apply: true,
            ..IndexBuildOptions::default()
        },
    )
    .unwrap();

    // Korean fulltext query matches README & doc headings
    let ko_avatar = run_search(
        &env.ctx,
        &SearchOptions {
            query: "아바타".to_string(),
            mode: SearchMode::Fulltext,
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(ko_avatar.loaded_from_index);
    assert!(!ko_avatar.hits.is_empty());
    assert_eq!(ko_avatar.hits[0].doc.name, "avatar_pipeline");

    // Korean dataset query matches speech_korpora summary
    let ko_ds = run_search(
        &env.ctx,
        &SearchOptions {
            query: "데이터셋".to_string(),
            mode: SearchMode::Hybrid,
            kind: Some("dataset".to_string()),
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(!ko_ds.hits.is_empty());
    assert_eq!(ko_ds.hits[0].doc.name, "speech_korpora");

    // Cross-lingual Vector search: Korean "양자화 모델" finds English-only model entries via vector concepts!
    let vec_quant = run_search(
        &env.ctx,
        &SearchOptions {
            query: "양자화 모델".to_string(),
            mode: SearchMode::Vector,
            kind: Some("model".to_string()),
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(
        !vec_quant.hits.is_empty(),
        "vector search should match English quantized models for Korean concept query"
    );
    assert!(vec_quant.hits[0].vector_score > 0.1);
    assert_eq!(vec_quant.hits[0].bm25_score, 0.0);

    // Pure Fulltext on Korean "양자화 모델" does not match English-only model filenames
    let bm25_quant_models = run_search(
        &env.ctx,
        &SearchOptions {
            query: "양자화 모델".to_string(),
            mode: SearchMode::Fulltext,
            kind: Some("model".to_string()),
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(bm25_quant_models.hits.is_empty());

    // Hybrid RRF recovers those models via vector leg AND ranks exact/BM25+vector hits highest
    let hybrid_quant_models = run_search(
        &env.ctx,
        &SearchOptions {
            query: "양자화 모델".to_string(),
            mode: SearchMode::Hybrid,
            kind: Some("model".to_string()),
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(!hybrid_quant_models.hits.is_empty());
    assert!(hybrid_quant_models.hits[0].score > 0.0);
}

#[test]
fn test_restricted_dirs_and_sensitivity_are_never_indexed() {
    let env = IndexTestEnv::new();
    let built = run_index_build(
        &env.ctx,
        &IndexBuildOptions {
            apply: true,
            ..IndexBuildOptions::default()
        },
    )
    .unwrap();

    // Verify raw binary index file itself contains ZERO restricted sentinel bytes
    let raw_bytes = fs::read(&built.index_path).unwrap();
    let raw_lossy = String::from_utf8_lossy(&raw_bytes);
    for sentinel in [
        "XYZZY_FORBIDDEN_PAYLOAD_9911",
        "XYZZY_FORBIDDEN_PAYLOAD_8822",
        "XYZZY_FORBIDDEN_PAYLOAD_7733",
    ] {
        assert!(
            !raw_lossy.contains(sentinel),
            "restricted sentinel '{}' leaked into search_index.dcui!",
            sentinel
        );
        let resp = run_search(
            &env.ctx,
            &SearchOptions {
                query: sentinel.to_string(),
                mode: SearchMode::Fulltext,
                ..SearchOptions::default()
            },
        )
        .unwrap();
        assert!(
            resp.hits.is_empty(),
            "restricted sentinel '{}' matched search!",
            sentinel
        );
    }
}

#[test]
fn test_third_party_and_federated_hosts_ingestion() {
    let env = IndexTestEnv::new();
    env.write_third_party_json();
    env.write_federated_host_json();

    let built = run_index_build(
        &env.ctx,
        &IndexBuildOptions {
            apply: true,
            ..IndexBuildOptions::default()
        },
    )
    .unwrap();
    assert_eq!(built.third_party_count, 1);
    assert_eq!(built.federated_hosts, vec!["gpu-node".to_string()]);

    // Search third_party entry
    let tp_resp = run_search(
        &env.ctx,
        &SearchOptions {
            query: "Reciprocal Rank Fusion".to_string(),
            kind: Some("third_party".to_string()),
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert_eq!(tp_resp.hits.len(), 1);
    let tp_doc = &tp_resp.hits[0].doc;
    assert_eq!(tp_doc.name, "hybrid_rrf_paper");
    assert_eq!(
        tp_doc.origin_url.as_deref(),
        Some("https://github.com/example/hybrid-rrf")
    );
    assert_eq!(tp_doc.lifecycle_status.as_deref(), Some("adopted"));
    assert_eq!(tp_doc.used_by, vec!["vision_tracker", "dcue"]);

    // Search federated host entry with host + tier + quantization filters
    let remote_resp = run_search(
        &env.ctx,
        &SearchOptions {
            query: "flux diffusion".to_string(),
            host: Some("gpu-node".to_string()),
            tier: Some("remote".to_string()),
            quantization: Some("NVFP4".to_string()),
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert_eq!(remote_resp.hits.len(), 1);
    let rdoc = &remote_resp.hits[0].doc;
    assert_eq!(rdoc.host, "gpu-node");
    assert_eq!(rdoc.tier, "remote");
    assert_eq!(rdoc.quantization.as_deref(), Some("NVFP4"));
    assert_eq!(rdoc.size_bytes, Some(12345678));

    // Updating third_party.json marks existing index stale
    fs::write(
        env.registry.join("third_party.json"),
        r#"{"schema_version":1,"entries":[]}"#,
    )
    .unwrap();
    let status = run_index_status(&env.ctx).unwrap();
    assert!(status.valid);
    assert!(status.stale);
}

#[test]
fn test_openai_compat_tcp_mock_embeddings_and_error_handling() {
    let env = IndexTestEnv::new();

    // Start local ephemeral HTTP/1.1 mock embeddings server
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);

    let handle = thread::spawn(move || {
        listener.set_nonblocking(false).ok();
        while !stop_srv.load(Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if stop_srv.load(Ordering::Relaxed) {
                break;
            }
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut content_len = 0usize;
            loop {
                let mut h = String::new();
                if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
            }
            let mut body = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body);

            if req_line.contains("/fail") {
                let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 9\r\nConnection: close\r\n\r\nboom-fail";
                let _ = stream.write_all(resp.as_bytes());
                continue;
            }

            let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let inputs = parsed["input"]
                .as_array()
                .cloned()
                .unwrap_or_default();

            let mut data = Vec::new();
            for (idx, item) in inputs.iter().enumerate() {
                let text = item.as_str().unwrap_or("").to_ascii_lowercase();
                let mut vec32 = vec![0.01_f32; 32];
                if text.contains("vision") || text.contains("pupil") || text.contains("ocular") {
                    vec32[0] = 1.0;
                    vec32[1] = 0.8;
                } else if text.contains("avatar") || text.contains("아바타") {
                    vec32[2] = 1.0;
                    vec32[3] = 0.8;
                } else {
                    vec32[(idx % 24) + 4] = 1.0;
                }
                data.push(serde_json::json!({
                    "index": idx,
                    "embedding": vec32
                }));
            }
            let resp_body = serde_json::to_string(&serde_json::json!({ "data": data })).unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let ok_url = format!("http://{}/v1/embeddings", addr);
    let built = run_index_build(
        &env.ctx,
        &IndexBuildOptions {
            apply: true,
            embed_url: Some(ok_url.clone()),
            embed_model: Some("mock-embed-32".to_string()),
            vec_dim: None,
        },
    )
    .unwrap();
    assert_eq!(built.embed_mode, "openai-compat");
    assert_eq!(built.vec_dim, 32);

    let resp = run_search(
        &env.ctx,
        &SearchOptions {
            query: "ocular pupil".to_string(),
            mode: SearchMode::Vector,
            embed_url: Some(ok_url),
            embed_model: Some("mock-embed-32".to_string()),
            ..SearchOptions::default()
        },
    )
    .unwrap();
    assert!(resp.loaded_from_index);
    assert_eq!(resp.embed_mode, "openai-compat");
    assert!(!resp.hits.is_empty());
    assert_eq!(resp.hits[0].doc.name, "vision_tracker");
    assert!(resp.hits[0].vector_score > 0.9);

    // HTTP 500 fails cleanly
    let fail_url = format!("http://{}/fail", addr);
    let err = run_index_build(
        &env.ctx,
        &IndexBuildOptions {
            apply: false,
            embed_url: Some(fail_url),
            embed_model: Some("mock-embed-32".to_string()),
            vec_dim: None,
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("500"));

    // HTTPS URL fails cleanly without panicking
    let https_err = run_index_build(
        &env.ctx,
        &IndexBuildOptions {
            apply: false,
            embed_url: Some("https://127.0.0.1:9999/v1/embeddings".to_string()),
            embed_model: None,
            vec_dim: None,
        },
    )
    .unwrap_err();
    assert!(https_err.to_string().contains("https://"));

    stop.store(true, Ordering::Relaxed);
    let _ = std::net::TcpStream::connect(addr);
    let _ = handle.join();
}

#[test]
fn test_corrupted_index_fails_closed() {
    let env = IndexTestEnv::new();
    let built = run_index_build(
        &env.ctx,
        &IndexBuildOptions {
            apply: true,
            ..IndexBuildOptions::default()
        },
    )
    .unwrap();
    let valid_bytes = fs::read(&built.index_path).unwrap();

    // 1. Bad magic
    let mut bad_magic = valid_bytes.clone();
    bad_magic[0] = b'X';
    assert!(LoadedSearchIndex::load_from_bytes(bad_magic).is_err());

    // 2. Truncated file
    let truncated = valid_bytes[..valid_bytes.len() / 2].to_vec();
    assert!(LoadedSearchIndex::load_from_bytes(truncated).is_err());

    // 3. Unsupported version
    let mut bad_ver = valid_bytes.clone();
    bad_ver[4..8].copy_from_slice(&99u32.to_le_bytes());
    assert!(LoadedSearchIndex::load_from_bytes(bad_ver).is_err());

    // 4. Single-bit flip in payload (caught by payload SHA-256)
    let mut flipped = valid_bytes.clone();
    let last_idx = flipped.len() - 5;
    flipped[last_idx] ^= 0x01;
    fs::write(&built.index_path, &flipped).unwrap();

    assert!(LoadedSearchIndex::load_from_file(&built.index_path).is_err());
    assert!(run_search(
        &env.ctx,
        &SearchOptions {
            query: "vision".to_string(),
            ..SearchOptions::default()
        }
    )
    .is_err());

    let status = run_index_status(&env.ctx).unwrap();
    assert!(status.exists);
    assert!(!status.valid);
    assert!(status.error.is_some());
}

#[test]
fn test_1000_doc_scale_build_and_warm_query_timing() {
    let tmp = TempDir::new().expect("create tempdir");
    let hot = tmp.path().join("hot");
    let warm = tmp.path().join("warm");
    let registry = warm.join("shared/registry");
    fs::create_dir_all(&hot).unwrap();
    fs::create_dir_all(&registry).unwrap();

    // Create a 1,000-entry catalog.json directly to measure pure indexing & query throughput
    let mut entries = Vec::with_capacity(1000);
    for i in 0..1000usize {
        let quant = match i % 5 {
            0 => "fp8",
            1 => "bf16",
            2 => "nvfp4",
            3 => "int8",
            _ => "gguf",
        };
        entries.push(serde_json::json!({
            "id": format!("model/shared/synth_model_{:04}_{}", i, quant),
            "kind": "model",
            "domain": "shared",
            "category": if i % 2 == 0 { "diffusion" } else { "llm" },
            "name": format!("synth_model_{:04}_{}.safetensors", i, quant),
            "primary_path": format!("/srv/models/synth_model_{:04}_{}.safetensors", i, quant),
            "hot_path": if i % 3 == 0 { Some(format!("/hot/models/synth_model_{:04}_{}.safetensors", i, quant)) } else { None },
            "warm_path": Some(format!("/srv/models/synth_model_{:04}_{}.safetensors", i, quant)),
            "code_path": null,
            "is_git": false,
            "summary": format!("Synthetic {} checkpoint #{} for hybrid search benchmark 양자화 모델", quant, i),
            "tags": [quant, "benchmark"]
        }));
    }
    let catalog_doc = serde_json::json!({
        "schema_version": 1,
        "generated_at": "2027-01-02T00:00:00Z",
        "warm_root": warm.to_string_lossy(),
        "hot_root": hot.to_string_lossy(),
        "registry_dir": registry.to_string_lossy(),
        "counts": {
            "total": 1000,
            "code": 0,
            "workspace": 0,
            "dataset": 0,
            "model": 1000,
            "archive": 0,
            "asset": 0,
            "component": 0,
            "repo": 0,
            "runtime": 0,
            "installer": 0
        },
        "storage_slots": [],
        "entries": entries
    });
    fs::write(
        registry.join("catalog.json"),
        serde_json::to_string(&catalog_doc).unwrap(),
    )
    .unwrap();

    let ctx = RuntimeContext::load(Some(&registry), Some(&hot), Some(&warm), Some(2)).unwrap();

    let build_start = Instant::now();
    let built = run_index_build(
        &ctx,
        &IndexBuildOptions {
            apply: true,
            ..IndexBuildOptions::default()
        },
    )
    .unwrap();
    let build_ms = build_start.elapsed().as_millis();
    assert_eq!(built.doc_count, 1000);
    assert!(
        build_ms < 5000,
        "1000-doc build took too long: {} ms",
        build_ms
    );

    let loaded = LoadedSearchIndex::load_from_file(&built.index_path).unwrap();
    let q_start = Instant::now();
    let iters = 20u32;
    for _ in 0..iters {
        let resp = loaded
            .search(&SearchOptions {
                query: "synth_model_0777 nvfp4 양자화".to_string(),
                mode: SearchMode::Hybrid,
                quantization: Some("NVFP4".to_string()),
                top_k: 10,
                ..SearchOptions::default()
            })
            .unwrap();
        assert!(!resp.hits.is_empty());
        assert_eq!(resp.hits[0].doc.name, "synth_model_0777_nvfp4.safetensors");
    }
    let avg_us = q_start.elapsed().as_micros() / iters as u128;
    // Even under unoptimized debug builds, warm query on 1,000 docs should stay well under 25 ms
    assert!(
        avg_us < 25_000,
        "warm 1000-doc hybrid query averaged {} us",
        avg_us
    );
}

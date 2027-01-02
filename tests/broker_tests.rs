use dcue::commands::broker::{
    broker_hosts_dir, broker_index_path, broker_third_party_path, detect_quantization_tag,
    run_broker_path, run_broker_query, run_broker_status, sanitize_pipe_user, BrokerQueryOptions,
    BrokerRequest,
};
use dcue::commands::catalog::{
    run_catalog_build, CatalogBuildOptions, CatalogEntry, CatalogKind,
};
use dcue::registry::{atomic_write, save_policy, RuntimeContext};
use dcue::schema::{
    PolicyConfig, RestrictedDatasetDirSpec, RootsPolicy, SharedDataset, SharedRegistry,
};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

#[cfg(unix)]
use dcue::commands::broker::{
    run_broker_serve_with_ready, BrokerSearchParams, BrokerServeOptions, BROKER_MAX_REQUEST_BYTES,
};
#[cfg(unix)]
use dcue::commands::catalog::{catalog_json_path, CatalogDocument};
#[cfg(unix)]
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::sync::mpsc;
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

struct BrokerTestEnv {
    _tmp: TempDir,
    #[cfg(unix)]
    warm: PathBuf,
    sock_path: PathBuf,
    ctx: RuntimeContext,
}

impl BrokerTestEnv {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let hot = tmp.path().join("hot");
        let warm = tmp.path().join("warm");
        let registry = warm.join("shared/registry");
        let sock_path = tmp.path().join("run/catalog.sock");

        for rel in [
            "shared/models/external/comfyui/diffusion_models",
            "shared/models/external/slm/gguf",
        ] {
            fs::create_dir_all(hot.join(rel)).unwrap();
        }
        for rel in [
            "code/acme/vision_engine/.git",
            "shared/datasets/public/open_corpus",
            "shared/datasets/restricted/intake_batch_01",
            "shared/models/external/comfyui/diffusion_models",
            "shared/registry",
        ] {
            fs::create_dir_all(warm.join(rel)).unwrap();
        }

        // Write model weights with distinct quantization tags
        fs::write(
            hot.join("shared/models/external/comfyui/diffusion_models/flux_edit_fp8mixed.safetensors"),
            vec![1u8; 4096],
        )
        .unwrap();
        fs::write(
            warm.join("shared/models/external/comfyui/diffusion_models/flux_edit_fp8mixed.safetensors"),
            vec![1u8; 4096],
        )
        .unwrap();
        fs::write(
            warm.join("shared/models/external/comfyui/diffusion_models/video_gen_int4.safetensors"),
            vec![2u8; 2048],
        )
        .unwrap();
        fs::write(
            hot.join("shared/models/external/slm/gguf/assistant_q4.gguf"),
            vec![3u8; 1024],
        )
        .unwrap();

        fs::write(
            warm.join("code/acme/vision_engine/README.md"),
            "# Vision Engine\n\nRealtime segmentation and tracking runtime.\n",
        )
        .unwrap();

        let policy = PolicyConfig {
            roots: RootsPolicy {
                hot: hot.display().to_string(),
                warm: warm.display().to_string(),
                registry: registry.display().to_string(),
            },
            catalog: dcue::schema::CatalogPolicy {
                restricted_dataset_dirs: vec![RestrictedDatasetDirSpec {
                    path: "shared/datasets/restricted".to_string(),
                    domain: "acme".to_string(),
                    category: "restricted".to_string(),
                    tags: vec!["restricted".to_string(), "metadata-only".to_string()],
                    summary: Some("Restricted metadata-only intake dataset".to_string()),
                }],
                ..Default::default()
            },
            ..Default::default()
        };
        save_policy(&registry.join("policy.toml"), &policy).unwrap();

        let shared = SharedRegistry {
            datasets: vec![SharedDataset {
                id: "open_corpus".to_string(),
                zone: "public".to_string(),
                warm_path: warm
                    .join("shared/datasets/public/open_corpus")
                    .display()
                    .to_string(),
                hot_path: None,
                card_ref: None,
                source_url: None,
                license: Some("MIT".to_string()),
                notes: Some("Public benchmark corpus".to_string()),
            }],
            assets: Vec::new(),
            ..Default::default()
        };
        fs::write(
            registry.join("shared.toml"),
            toml::to_string_pretty(&shared).unwrap(),
        )
        .unwrap();

        let ctx = RuntimeContext::load(
            Some(&registry),
            Some(&hot),
            Some(&warm),
            Some(2),
        )
        .expect("load RuntimeContext");

        run_catalog_build(&ctx, &CatalogBuildOptions { apply: true }).expect("build catalog.json");

        // Write a dummy search_index.dcui file so index_exists/index_bytes are verified
        fs::write(broker_index_path(&ctx), b"DCUI\x01\x00\x00\x00dummy-index").unwrap();

        Self {
            _tmp: tmp,
            #[cfg(unix)]
            warm,
            sock_path,
            ctx,
        }
    }

    fn endpoint(&self) -> String {
        self.sock_path.display().to_string()
    }

    fn query_opts(&self) -> BrokerQueryOptions {
        BrokerQueryOptions {
            endpoint: Some(self.endpoint()),
            allow_direct_fallback: true,
            search_backend: None,
            timeout_ms: 2_000,
        }
    }

    fn write_third_party(&self, entries: Value) {
        let doc = json!({
            "schema_version": 1,
            "generated_at": "2027-01-02T00:00:00Z",
            "entries": entries
        });
        atomic_write(
            &broker_third_party_path(&self.ctx),
            serde_json::to_string_pretty(&doc).unwrap().as_bytes(),
        )
        .unwrap();
    }

    fn write_federated_host(&self, alias: &str, entries: Vec<CatalogEntry>) {
        let dir = broker_hosts_dir(&self.ctx);
        fs::create_dir_all(&dir).unwrap();
        let doc = json!({
            "schema_version": 1,
            "generated_at": "2027-01-02T00:00:00Z",
            "entries": entries
        });
        atomic_write(
            &dir.join(format!("{}.json", alias)),
            serde_json::to_string_pretty(&doc).unwrap().as_bytes(),
        )
        .unwrap();
    }

    #[cfg(unix)]
    fn spawn_server(
        &self,
        search_backend: Option<dcue::commands::broker::SearchBackend>,
    ) -> thread::JoinHandle<anyhow::Result<dcue::commands::broker::BrokerServeReport>> {
        let ctx = self.ctx.clone();
        let opts = BrokerServeOptions {
            endpoint: Some(self.endpoint()),
            search_backend,
            max_requests: None,
        };
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || run_broker_serve_with_ready(&ctx, &opts, Some(tx)));
        let bound = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("broker server did not become ready in time");
        assert_eq!(bound, self.endpoint());
        handle
    }
}

#[test]
fn detect_quantization_tag_covers_all_canonical_formats() {
    assert_eq!(
        detect_quantization_tag("model_bf16.safetensors").as_deref(),
        Some("BF16")
    );
    assert_eq!(
        detect_quantization_tag("qwen_image_edit_fp8mixed.safetensors").as_deref(),
        Some("FP8")
    );
    assert_eq!(
        detect_quantization_tag("llama_nvfp4.safetensors").as_deref(),
        Some("NVFP4")
    );
    assert_eq!(
        detect_quantization_tag("audio_fitq_v1.safetensors").as_deref(),
        Some("FITQ")
    );
    assert_eq!(
        detect_quantization_tag("small_model.gguf").as_deref(),
        Some("GGUF")
    );
    assert_eq!(
        detect_quantization_tag("chat_7b_awq").as_deref(),
        Some("AWQ")
    );
    assert_eq!(
        detect_quantization_tag("encoder_int8.onnx").as_deref(),
        Some("INT8")
    );
    assert_eq!(
        detect_quantization_tag("video_int4.safetensors").as_deref(),
        Some("INT4")
    );
    assert_eq!(
        detect_quantization_tag("decoder_fp16.safetensors").as_deref(),
        Some("FP16")
    );
    assert_eq!(detect_quantization_tag("plain_readme.md"), None);
}

#[test]
fn sanitize_pipe_user_normalizes_unsafe_chars() {
    assert_eq!(sanitize_pipe_user("Alice.Dev@Host"), "alicedevhost");
    assert_eq!(sanitize_pipe_user("  worker_01-a  "), "worker_01-a");
    assert_eq!(sanitize_pipe_user("///"), "user");
}

#[test]
fn direct_fallback_works_when_no_broker_daemon_running() {
    let env = BrokerTestEnv::new();
    let opts = env.query_opts();

    let path_info = run_broker_path(&env.ctx, &opts).expect("broker path");
    assert!(!path_info.broker_running);
    assert!(path_info.index_exists);
    assert!(path_info.index_bytes > 0);
    assert_eq!(path_info.endpoint, env.endpoint());

    let status = run_broker_status(&env.ctx, &opts).expect("direct status fallback");
    assert_eq!(status["ok"], true);
    assert_eq!(status["role"], "sw");
    assert_eq!(status["host"], "local");
    assert_eq!(status["fallback_direct"], true);
    assert_eq!(status["broker_running"], false);
    assert!(status["model_count"].as_u64().unwrap() >= 3);
    assert!(status["dataset_count"].as_u64().unwrap() >= 2);
    assert_eq!(status["third_party_count"], 0);

    // Third-party gracefully returns empty list when third_party.json is absent
    let tp = run_broker_query(
        &env.ctx,
        &BrokerRequest::ThirdParty {
            query: None,
            kind: None,
            status: None,
            duplicates_only: false,
            limit: None,
        },
        &opts,
    )
    .expect("third_party absent fallback");
    assert_eq!(tp["ok"], true);
    assert_eq!(tp["present"], false);
    assert_eq!(tp["count"], 0);
    assert_eq!(tp["fallback_direct"], true);

    // Disabling fallback fails closed when no daemon is running
    let strict_opts = BrokerQueryOptions {
        allow_direct_fallback: false,
        ..opts.clone()
    };
    let err = run_broker_status(&env.ctx, &strict_opts).unwrap_err();
    assert!(err.to_string().contains("not running"));

    // Direct fallback also reads third_party.json and federated hosts/*.json cleanly on all OSes
    env.write_third_party(json!([
        {
            "id": "tp/concept_doc/portable_note",
            "name": "portable_note",
            "kind": "concept_doc",
            "domain": "acme",
            "category": "concepts",
            "path": "/opt/docs/portable_note.md",
            "lifecycle_status": "study",
            "summary": "Cross-platform fallback verification",
            "tags": ["portable"]
        }
    ]));
    env.write_federated_host(
        "remote-a",
        vec![CatalogEntry {
            id: "model/remote/portable_bf16.safetensors".to_string(),
            kind: CatalogKind::Model,
            domain: "shared".to_string(),
            category: "slm".to_string(),
            name: "portable_bf16.safetensors".to_string(),
            primary_path: "/mnt/models/portable_bf16.safetensors".to_string(),
            hot_path: None,
            warm_path: Some("/mnt/models/portable_bf16.safetensors".to_string()),
            code_path: None,
            is_git: false,
            summary: "Remote BF16 checkpoint".to_string(),
            tags: vec!["bf16".to_string()],
        }],
    );

    let tp_loaded = run_broker_query(
        &env.ctx,
        &BrokerRequest::ThirdParty {
            query: Some("portable_note".to_string()),
            kind: None,
            status: None,
            duplicates_only: false,
            limit: None,
        },
        &opts,
    )
    .expect("third_party direct fallback");
    assert_eq!(tp_loaded["present"], true);
    assert_eq!(tp_loaded["count"], 1);

    let remote_models = run_broker_query(
        &env.ctx,
        &BrokerRequest::Models {
            query: None,
            host: Some("remote-a".to_string()),
            quantization: Some("BF16".to_string()),
            category: None,
            limit: None,
        },
        &opts,
    )
    .expect("federated models direct fallback");
    assert_eq!(remote_models["count"], 1);
    assert_eq!(remote_models["models"][0]["host"], "remote-a");
}

#[cfg(unix)]
#[test]
fn live_unix_broker_e2e_all_operations_and_permissions() {
    let env = BrokerTestEnv::new();
    env.write_third_party(json!([
        {
            "id": "tp/git_repo/fast_renderer",
            "name": "fast_renderer",
            "kind": "git_repo",
            "domain": "acme",
            "category": "codes",
            "path": "/opt/repos/fast_renderer",
            "is_symlink": true,
            "symlink_target": "/opt/repos/fast_renderer",
            "symlink_broken": false,
            "git_origin_url": "https://example.invalid/fast_renderer.git",
            "lifecycle_status": "adopted",
            "used_by": ["vision_engine"],
            "duplicate_group": null,
            "summary": "Adopted fast mesh renderer",
            "tags": ["rendering", "rust"]
        },
        {
            "id": "tp/vendored_source/json_helper",
            "name": "json_helper",
            "kind": "vendored_source",
            "domain": "acme",
            "category": "codes",
            "path": "/opt/work/proj_a/src/third_party/json_helper",
            "is_symlink": false,
            "symlink_broken": false,
            "lifecycle_status": "untracked",
            "used_by": ["proj_a"],
            "duplicate_group": "dup:json_helper",
            "summary": "Duplicate vendored helper copy",
            "tags": ["json"]
        }
    ]));

    let server = env.spawn_server(None);
    let opts = env.query_opts();

    // Verify Unix parent dir 0700 and socket 0600 permissions
    let parent_mode = fs::metadata(env.sock_path.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let sock_mode = fs::metadata(&env.sock_path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(parent_mode, 0o700);
    assert_eq!(sock_mode, 0o600);

    // Second server on same live socket must fail without unlinking active socket
    let dup_err = run_broker_serve_with_ready(
        &env.ctx,
        &BrokerServeOptions {
            endpoint: Some(env.endpoint()),
            ..Default::default()
        },
        None,
    )
    .unwrap_err();
    assert!(dup_err.to_string().contains("already listening"));

    // 1. broker path reports running
    let path_info = run_broker_path(&env.ctx, &opts).unwrap();
    assert!(path_info.broker_running);
    assert_eq!(path_info.transport, "unix_socket");

    // 2. status
    let status = run_broker_status(&env.ctx, &opts).unwrap();
    assert_eq!(status["ok"], true);
    assert_eq!(status["role"], "sw");
    assert_eq!(status["host"], "local");
    assert_eq!(status["broker_running"], true);
    assert_eq!(status["fallback_direct"], false);
    assert_eq!(status["index_exists"], true);
    assert!(status["index_bytes"].as_u64().unwrap() > 0);
    assert_eq!(status["third_party_count"], 2);
    assert_eq!(status["federated_hosts"].as_array().unwrap().len(), 0);
    assert!(!status["generated_at"].as_str().unwrap().is_empty());

    // 3. index_path
    let idx = run_broker_query(&env.ctx, &BrokerRequest::IndexPath, &opts).unwrap();
    assert_eq!(idx["ok"], true);
    assert_eq!(idx["transport"], "unix_socket");
    assert_eq!(idx["index_exists"], true);
    assert!(idx["index_path"]
        .as_str()
        .unwrap()
        .ends_with("search_index.dcui"));

    // 4. list
    let listed = run_broker_query(
        &env.ctx,
        &BrokerRequest::List {
            kind: Some("model".to_string()),
            domain: None,
            host: Some("local".to_string()),
            limit: Some(2),
        },
        &opts,
    )
    .unwrap();
    assert_eq!(listed["ok"], true);
    assert_eq!(listed["count"], 2);
    assert!(listed["total"].as_u64().unwrap() >= 3);

    // 5. find with quantization & tier filters
    let found = run_broker_query(
        &env.ctx,
        &BrokerRequest::Find {
            query: "flux".to_string(),
            kind: Some("model".to_string()),
            domain: None,
            host: Some("local".to_string()),
            tier: Some("hot".to_string()),
            quantization: Some("fp8".to_string()),
            limit: Some(10),
        },
        &opts,
    )
    .unwrap();
    assert_eq!(found["ok"], true);
    assert_eq!(found["count"], 1);
    assert_eq!(found["matches"][0]["quantization"], "FP8");
    assert_eq!(found["matches"][0]["tier"], "hot+warm");

    // 6. search (built-in lexical across catalog + third_party)
    let searched = run_broker_query(
        &env.ctx,
        &BrokerRequest::Search {
            query: "fast_renderer".to_string(),
            mode: Some("hybrid".to_string()),
            kind: None,
            domain: None,
            host: None,
            tier: None,
            quantization: None,
            top_k: Some(5),
        },
        &opts,
    )
    .unwrap();
    assert_eq!(searched["ok"], true);
    assert_eq!(searched["backend"], "builtin_lexical");
    assert_eq!(searched["count"], 1);
    assert_eq!(searched["hits"][0]["kind"], "third_party");

    // 7. models projection + quantization filter
    let models_fp8 = run_broker_query(
        &env.ctx,
        &BrokerRequest::Models {
            query: None,
            host: Some("local".to_string()),
            quantization: Some("FP8".to_string()),
            category: Some("diffusion_models".to_string()),
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(models_fp8["ok"], true);
    assert_eq!(models_fp8["count"], 1);
    let m0 = &models_fp8["models"][0];
    assert_eq!(m0["quantization"], "FP8");
    assert_eq!(m0["host"], "local");
    assert_eq!(m0["tier"], "hot+warm");
    assert_eq!(m0["size_bytes"], 4096);
    assert!(m0["hot_path"].as_str().is_some());
    assert!(m0["warm_path"].as_str().is_some());

    let models_int4 = run_broker_query(
        &env.ctx,
        &BrokerRequest::Models {
            query: None,
            host: None,
            quantization: Some("INT4".to_string()),
            category: None,
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(models_int4["count"], 1);
    assert_eq!(models_int4["models"][0]["quantization"], "INT4");
    assert_eq!(models_int4["models"][0]["size_bytes"], 2048);

    // 8. datasets projection with restricted flag verification
    let datasets = run_broker_query(
        &env.ctx,
        &BrokerRequest::Datasets {
            query: None,
            host: Some("local".to_string()),
            domain: None,
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(datasets["ok"], true);
    let ds_list = datasets["datasets"].as_array().unwrap();
    let restricted_ds = ds_list
        .iter()
        .find(|d| d["name"] == "intake_batch_01")
        .expect("restricted dataset present");
    assert_eq!(restricted_ds["restricted"], true);
    let public_ds = ds_list
        .iter()
        .find(|d| d["name"] == "open_corpus")
        .expect("public dataset present");
    assert_eq!(public_ds["restricted"], false);

    // 9. third_party with status & duplicates_only filters
    let tp_dups = run_broker_query(
        &env.ctx,
        &BrokerRequest::ThirdParty {
            query: None,
            kind: None,
            status: Some("untracked".to_string()),
            duplicates_only: true,
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(tp_dups["ok"], true);
    assert_eq!(tp_dups["present"], true);
    assert_eq!(tp_dups["count"], 1);
    assert_eq!(tp_dups["entries"][0]["name"], "json_helper");

    // 10. shutdown cleanly stops server and removes socket file
    let shut = run_broker_query(&env.ctx, &BrokerRequest::Shutdown, &opts).unwrap();
    assert_eq!(shut["ok"], true);
    assert_eq!(shut["shutting_down"], true);

    let report = server.join().expect("server thread panicked").unwrap();
    assert!(report.shutdown_requested);
    assert!(report.requests_handled >= 9);
    assert!(!env.sock_path.exists());
}

#[cfg(unix)]
#[test]
fn latency_50_repeated_unix_socket_queries_average_under_1ms() {
    let env = BrokerTestEnv::new();
    let server = env.spawn_server(None);
    let opts = env.query_opts();

    // Warmup query
    let _ = run_broker_query(
        &env.ctx,
        &BrokerRequest::Models {
            query: None,
            host: None,
            quantization: Some("FP8".to_string()),
            category: None,
            limit: None,
        },
        &opts,
    )
    .unwrap();

    let iterations = 50usize;
    let start = Instant::now();
    for _ in 0..iterations {
        let resp = run_broker_query(
            &env.ctx,
            &BrokerRequest::Models {
                query: None,
                host: Some("local".to_string()),
                quantization: Some("FP8".to_string()),
                category: None,
                limit: Some(10),
            },
            &opts,
        )
        .unwrap();
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["fallback_direct"], false);
        assert_eq!(resp["count"], 1);
    }
    let elapsed = start.elapsed();
    let avg_ms = elapsed.as_secs_f64() * 1000.0 / (iterations as f64);

    let _ = run_broker_query(&env.ctx, &BrokerRequest::Shutdown, &opts).unwrap();
    server.join().unwrap().unwrap();

    assert!(
        avg_ms < 1.0,
        "expected 50 repeated Unix socket queries to average <1.0 ms, got {:.3} ms (total {:.2} ms)",
        avg_ms,
        elapsed.as_secs_f64() * 1000.0
    );
}

#[cfg(unix)]
#[test]
fn live_mtime_cache_invalidation_for_catalog_and_third_party() {
    let env = BrokerTestEnv::new();
    let server = env.spawn_server(None);
    let opts = env.query_opts();

    // Initial check: no model named "omega_bf16" and 0 third_party entries
    let before_models = run_broker_query(
        &env.ctx,
        &BrokerRequest::Models {
            query: Some("omega".to_string()),
            host: None,
            quantization: Some("BF16".to_string()),
            category: None,
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(before_models["count"], 0);

    let before_tp = run_broker_query(
        &env.ctx,
        &BrokerRequest::ThirdParty {
            query: None,
            kind: None,
            status: None,
            duplicates_only: false,
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(before_tp["count"], 0);

    // Mutate catalog.json atomically while server is live
    let cat_path = catalog_json_path(&env.ctx);
    let mut doc: CatalogDocument =
        serde_json::from_str(&fs::read_to_string(&cat_path).unwrap()).unwrap();
    doc.entries.push(CatalogEntry {
        id: "model/custom/omega_bf16.safetensors".to_string(),
        kind: CatalogKind::Model,
        domain: "shared".to_string(),
        category: "custom".to_string(),
        name: "omega_bf16.safetensors".to_string(),
        primary_path: env
            .warm
            .join("shared/models/external/comfyui/diffusion_models/omega_bf16.safetensors")
            .display()
            .to_string(),
        hot_path: None,
        warm_path: Some(
            env.warm
                .join("shared/models/external/comfyui/diffusion_models/omega_bf16.safetensors")
                .display()
                .to_string(),
        ),
        code_path: None,
        is_git: false,
        summary: "hot-reloaded BF16 test weight".to_string(),
        tags: vec!["bf16".to_string()],
    });
    atomic_write(
        &cat_path,
        serde_json::to_string_pretty(&doc).unwrap().as_bytes(),
    )
    .unwrap();

    // Mutate third_party.json atomically while server is live
    env.write_third_party(json!([
        {
            "id": "tp/concept_doc/streaming_ipc",
            "name": "streaming_ipc",
            "kind": "concept_doc",
            "domain": "acme",
            "category": "concepts",
            "path": "/opt/docs/streaming_ipc.md",
            "lifecycle_status": "study",
            "summary": "Live-reloaded concept note",
            "tags": ["ipc"]
        }
    ]));

    // Subsequent queries immediately observe updated catalog.json and third_party.json
    let after_models = run_broker_query(
        &env.ctx,
        &BrokerRequest::Models {
            query: Some("omega".to_string()),
            host: None,
            quantization: Some("BF16".to_string()),
            category: None,
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(after_models["count"], 1);
    assert_eq!(after_models["models"][0]["name"], "omega_bf16.safetensors");
    assert_eq!(after_models["models"][0]["quantization"], "BF16");

    let after_tp = run_broker_query(
        &env.ctx,
        &BrokerRequest::ThirdParty {
            query: Some("streaming_ipc".to_string()),
            kind: None,
            status: None,
            duplicates_only: false,
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(after_tp["present"], true);
    assert_eq!(after_tp["count"], 1);
    assert_eq!(after_tp["entries"][0]["name"], "streaming_ipc");

    let _ = run_broker_query(&env.ctx, &BrokerRequest::Shutdown, &opts).unwrap();
    server.join().unwrap().unwrap();
}

#[cfg(unix)]
#[test]
fn malformed_json_and_oversized_payload_fail_closed() {
    let env = BrokerTestEnv::new();
    let server = env.spawn_server(None);
    let opts = env.query_opts();

    // 1. Malformed JSON line
    {
        let mut stream = UnixStream::connect(&env.sock_path).unwrap();
        stream.write_all(b"{not valid json\n").unwrap();
        stream.flush().unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["code"], "invalid_request");
    }

    // 2. Oversized payload (> 64 KiB)
    {
        let mut stream = UnixStream::connect(&env.sock_path).unwrap();
        let big = "a".repeat(BROKER_MAX_REQUEST_BYTES + 1024);
        let payload = format!(r#"{{"op":"find","query":"{}"}}"#, big);
        let _ = stream.write_all(payload.as_bytes());
        let _ = stream.write_all(b"\n");
        let _ = stream.flush();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["code"], "payload_too_large");
    }

    // 3. Invalid UTF-8 bytes
    {
        let mut stream = UnixStream::connect(&env.sock_path).unwrap();
        stream.write_all(&[0xFF, 0xFE, b'\n']).unwrap();
        stream.flush().unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let resp: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(resp["ok"], false);
        assert_eq!(resp["code"], "invalid_utf8");
    }

    // 4. Server remains healthy and handles valid query + shutdown
    let status = run_broker_status(&env.ctx, &opts).unwrap();
    assert_eq!(status["ok"], true);
    assert_eq!(status["broker_running"], true);

    let _ = run_broker_query(&env.ctx, &BrokerRequest::Shutdown, &opts).unwrap();
    server.join().unwrap().unwrap();
}

#[cfg(unix)]
#[test]
fn federated_hosts_json_filter_and_stale_socket_recovery() {
    let env = BrokerTestEnv::new();

    // Create a stale socket file by binding and immediately dropping a listener
    fs::create_dir_all(env.sock_path.parent().unwrap()).unwrap();
    {
        let _stale = UnixListener::bind(&env.sock_path).unwrap();
    }
    assert!(env.sock_path.exists());

    // Populate federated host catalog at <registry_dir>/hosts/gpu-node.json
    env.write_federated_host(
        "gpu-node",
        vec![
            CatalogEntry {
                id: "model/remote/llama_70b_nvfp4.safetensors".to_string(),
                kind: CatalogKind::Model,
                domain: "shared".to_string(),
                category: "slm/weights".to_string(),
                name: "llama_70b_nvfp4.safetensors".to_string(),
                primary_path: "/mnt/models/llama_70b_nvfp4.safetensors".to_string(),
                hot_path: Some("/mnt/ssd/models/llama_70b_nvfp4.safetensors".to_string()),
                warm_path: Some("/mnt/models/llama_70b_nvfp4.safetensors".to_string()),
                code_path: None,
                is_git: false,
                summary: "NVFP4 quantized 70B checkpoint on gpu-node".to_string(),
                tags: vec!["nvfp4".to_string(), "slm".to_string()],
            },
            CatalogEntry {
                id: "dataset/remote/speech_eval_v2".to_string(),
                kind: CatalogKind::Dataset,
                domain: "acme".to_string(),
                category: "public".to_string(),
                name: "speech_eval_v2".to_string(),
                primary_path: "/mnt/datasets/speech_eval_v2".to_string(),
                hot_path: None,
                warm_path: Some("/mnt/datasets/speech_eval_v2".to_string()),
                code_path: None,
                is_git: false,
                summary: "Remote speech evaluation set".to_string(),
                tags: vec!["speech".to_string()],
            },
        ],
    );

    // Server cleans stale socket and starts cleanly
    let server = env.spawn_server(None);
    let opts = env.query_opts();

    let status = run_broker_status(&env.ctx, &opts).unwrap();
    assert_eq!(status["ok"], true);
    assert_eq!(status["federated_hosts"], json!(["gpu-node"]));

    // Filter models strictly to gpu-node + NVFP4
    let remote_models = run_broker_query(
        &env.ctx,
        &BrokerRequest::Models {
            query: None,
            host: Some("gpu-node".to_string()),
            quantization: Some("NVFP4".to_string()),
            category: None,
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(remote_models["count"], 1);
    assert_eq!(remote_models["models"][0]["host"], "gpu-node");
    assert_eq!(
        remote_models["models"][0]["name"],
        "llama_70b_nvfp4.safetensors"
    );
    assert_eq!(remote_models["models"][0]["quantization"], "NVFP4");

    // Local-only model filter excludes gpu-node entries
    let local_nvfp4 = run_broker_query(
        &env.ctx,
        &BrokerRequest::Models {
            query: None,
            host: Some("local".to_string()),
            quantization: Some("NVFP4".to_string()),
            category: None,
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(local_nvfp4["count"], 0);

    // Host filter on datasets
    let remote_ds = run_broker_query(
        &env.ctx,
        &BrokerRequest::Datasets {
            query: None,
            host: Some("gpu-node".to_string()),
            domain: None,
            limit: None,
        },
        &opts,
    )
    .unwrap();
    assert_eq!(remote_ds["count"], 1);
    assert_eq!(remote_ds["datasets"][0]["name"], "speech_eval_v2");
    assert_eq!(remote_ds["datasets"][0]["host"], "gpu-node");
    assert_eq!(remote_ds["datasets"][0]["restricted"], false);

    let _ = run_broker_query(&env.ctx, &BrokerRequest::Shutdown, &opts).unwrap();
    server.join().unwrap().unwrap();
}

#[cfg(unix)]
#[test]
fn pluggable_search_backend_hook_overrides_builtin_search() {
    fn mock_hybrid_backend(
        _ctx: &RuntimeContext,
        params: &BrokerSearchParams,
    ) -> anyhow::Result<Value> {
        Ok(json!({
            "backend": "mock_hybrid_rrf",
            "query": params.query,
            "mode": params.mode.clone().unwrap_or_else(|| "hybrid".to_string()),
            "top_k": params.top_k,
            "hits": [
                {
                    "id": "custom/hit/1",
                    "name": "hook_result",
                    "score": 0.99
                }
            ]
        }))
    }

    let env = BrokerTestEnv::new();
    let server = env.spawn_server(Some(mock_hybrid_backend));
    let opts = env.query_opts();

    let resp = run_broker_query(
        &env.ctx,
        &BrokerRequest::Search {
            query: "semantic query".to_string(),
            mode: Some("vector".to_string()),
            kind: None,
            domain: None,
            host: None,
            tier: None,
            quantization: None,
            top_k: Some(7),
        },
        &opts,
    )
    .unwrap();
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["op"], "search");
    assert_eq!(resp["backend"], "mock_hybrid_rrf");
    assert_eq!(resp["mode"], "vector");
    assert_eq!(resp["top_k"], 7);
    assert_eq!(resp["hits"][0]["id"], "custom/hit/1");

    let _ = run_broker_query(&env.ctx, &BrokerRequest::Shutdown, &opts).unwrap();
    server.join().unwrap().unwrap();
}

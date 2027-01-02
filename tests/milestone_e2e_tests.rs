use dcue::commands::broker::{
    run_broker_query, run_broker_serve_with_ready, BrokerQueryOptions, BrokerRequest,
    BrokerServeOptions,
};
use dcue::commands::web::{spawn_web_server, WebServerOptions};
use dcue::registry::RuntimeContext;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

struct MilestoneEnv {
    _tmp: TempDir,
    registry: PathBuf,
    warm: PathBuf,
    hot: PathBuf,
    ctx: RuntimeContext,
}

impl MilestoneEnv {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create temp dir");
        let root = tmp.path().to_path_buf();
        let registry = root.join("registry");
        let warm = root.join("warm");
        let hot = root.join("hot");

        fs::create_dir_all(&registry).unwrap();
        for dir in [
            hot.join("work/work"),
            hot.join("work/personal"),
            hot.join("work/sandbox"),
            hot.join("shared/datasets/restricted"),
            hot.join("shared/datasets/public"),
            hot.join("shared/datasets/personal"),
            hot.join("shared/models"),
            hot.join("shared/envs"),
            hot.join("cache/huggingface"),
            hot.join("cache/uv"),
            warm.join("work/work"),
            warm.join("work/personal"),
            warm.join("work/sandbox"),
            warm.join("shared/datasets/restricted"),
            warm.join("shared/datasets/public"),
            warm.join("shared/datasets/personal"),
            warm.join("shared/models"),
            warm.join("shared/envs"),
            warm.join("archive/work"),
            warm.join("archive/personal"),
            warm.join("code/work"),
            warm.join("code/personal"),
        ] {
            fs::create_dir_all(&dir).unwrap();
        }

        // Seed a code project with README and third_party concept + vendored copy
        let proj_a = warm.join("code/personal/vision_studio");
        fs::create_dir_all(proj_a.join("src/third_party/concepts")).unwrap();
        fs::write(
            proj_a.join("README.md"),
            "# Vision Studio\nRealtime volumetric rendering and semantic quantization pipeline.\n",
        )
        .unwrap();
        fs::write(
            proj_a.join("src/third_party/concepts/gaussian_splat_notes.md"),
            "# Gaussian Splatting Reference\nCompact spherical harmonics and tile rasterizer study.\n",
        )
        .unwrap();

        // Seed a quantized model weight under shared/models
        let model_dir = warm.join("shared/models/diffusion_models");
        fs::create_dir_all(&model_dir).unwrap();
        fs::write(model_dir.join("flux_dev_fp8.safetensors"), b"fake-fp8").unwrap();
        fs::write(model_dir.join("flux_dev_nvfp4.safetensors"), b"fake-nvfp4").unwrap();

        // Seed a public dataset
        let ds_dir = warm.join("shared/datasets/public/synthetic_faces");
        fs::create_dir_all(&ds_dir).unwrap();
        fs::write(ds_dir.join("meta.txt"), b"sample").unwrap();

        let code_personal = warm
            .join("code/personal")
            .to_string_lossy()
            .replace('\\', "/");
        let models_root = warm
            .join("shared/models")
            .to_string_lossy()
            .replace('\\', "/");
        let warm_str = warm.to_string_lossy().replace('\\', "/");
        let hot_str = hot.to_string_lossy().replace('\\', "/");

        let policy = format!(
            r#"schema_version = 1
domains = ["work", "personal", "sandbox"]

[roots]
hot = "{hot_str}"
warm = "{warm_str}"

[catalog]
[[catalog.code_trees]]
domain = "personal"
category = "apps"
path = "{code_personal}"
depth = 1

[[catalog.model_roots]]
group = "comfyui"
tier = "warm"
domain = "personal"
path = "{models_root}"
max_depth = 3
"#
        );
        fs::write(registry.join("policy.toml"), policy).unwrap();

        let ctx = RuntimeContext::load(
            Some(registry.as_path()),
            Some(hot.as_path()),
            Some(warm.as_path()),
            Some(1),
        )
        .expect("load RuntimeContext");

        Self {
            _tmp: tmp,
            registry,
            warm,
            hot,
            ctx,
        }
    }

    fn run_cli(&self, args: &[&str]) -> Value {
        let bin = env!("CARGO_BIN_EXE_dcue");
        let out = Command::new(bin)
            .arg("--registry")
            .arg(&self.registry)
            .arg("--hot-root")
            .arg(&self.hot)
            .arg("--warm-root")
            .arg(&self.warm)
            .args(args)
            .output()
            .expect("spawn dcue cli");
        assert!(
            out.status.success(),
            "dcue {:?} failed (status={:?})\nstdout:\n{}\nstderr:\n{}",
            args,
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
        serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("invalid JSON from dcue {:?}: {}\nraw:\n{}", args, e, stdout))
    }
}

fn http_get_json(port: u16, path: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect web server");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        path, port
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").expect("http header/body split");
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("http status code");
    let val: Value = serde_json::from_str(body)
        .unwrap_or_else(|e| panic!("invalid JSON body for {}: {}\n{}", path, e, body));
    (status, val)
}

#[test]
fn cross_milestone_cli_broker_and_web_e2e() {
    let env = MilestoneEnv::new();

    // 1. Build catalog + third_party registry + DCUI hybrid index via real CLI binary
    let cat_rep = env.run_cli(&["catalog", "build", "--apply", "--json"]);
    assert!(cat_rep["counts"]["total"].as_u64().unwrap_or(0) >= 3);

    let tp_rep = env.run_cli(&["third-party", "scan", "--apply", "--json"]);
    assert!(env.registry.join("third_party.json").is_file());
    assert!(tp_rep["counts"]["concept_doc"].as_u64().unwrap_or(0) >= 1);

    let idx_rep = env.run_cli(&["index", "build", "--apply", "--json"]);
    assert!(idx_rep["applied"].as_bool().unwrap_or(false));
    assert!(idx_rep["doc_count"].as_u64().unwrap_or(0) >= 4);
    assert!(idx_rep["third_party_count"].as_u64().unwrap_or(0) >= 1);

    // 2. Hybrid search via real CLI binary finds both third_party concept and quantized model
    let concept_search = env.run_cli(&[
        "search",
        "gaussian",
        "spherical",
        "--mode",
        "hybrid",
        "--json",
    ]);
    assert!(concept_search["loaded_from_index"].as_bool().unwrap_or(false));
    let hits = concept_search["hits"].as_array().expect("hits array");
    assert!(
        hits.iter().any(|h| {
            h["doc"]["name"]
                .as_str()
                .unwrap_or("")
                .contains("gaussian_splat")
        }),
        "expected third_party concept in hybrid search hits: {}",
        concept_search
    );

    let quant_search = env.run_cli(&[
        "search",
        "flux",
        "--quantization",
        "NVFP4",
        "--json",
    ]);
    let q_hits = quant_search["hits"].as_array().expect("q hits array");
    assert_eq!(q_hits.len(), 1, "expected only NVFP4 variant: {}", quant_search);
    assert_eq!(q_hits[0]["doc"]["quantization"].as_str(), Some("NVFP4"));

    // 3. Cross-platform live IPC broker (Unix socket on Linux / Named Pipe on Windows)
    #[cfg(unix)]
    let endpoint = env
        ._tmp
        .path()
        .join("e2e_catalog.sock")
        .to_string_lossy()
        .to_string();
    #[cfg(windows)]
    let endpoint = format!(r"\\.\pipe\dcue-e2e-test-{}", std::process::id());

    let (ready_tx, ready_rx) = mpsc::channel();
    let srv_ctx = env.ctx.clone();
    let srv_ep = endpoint.clone();
    let handle = thread::spawn(move || {
        run_broker_serve_with_ready(
            &srv_ctx,
            &BrokerServeOptions {
                endpoint: Some(srv_ep),
                search_backend: None,
                max_requests: Some(10),
            },
            Some(ready_tx),
        )
    });
    let _bound_ep = ready_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("broker ready");

    let qopts = BrokerQueryOptions {
        endpoint: Some(endpoint.clone()),
        allow_direct_fallback: false,
        search_backend: None,
        timeout_ms: 3_000,
    };

    let st = run_broker_query(&env.ctx, &BrokerRequest::Status, &qopts).expect("broker status");
    assert_eq!(st["ok"].as_bool(), Some(true));
    assert_eq!(st["role"].as_str(), Some("sw"));
    assert_eq!(st["index_exists"].as_bool(), Some(true));

    // Verify broker uses mtime-cached DCUI hybrid backend automatically!
    let b_search = run_broker_query(
        &env.ctx,
        &BrokerRequest::Search {
            query: "gaussian spherical".to_string(),
            mode: Some("hybrid".to_string()),
            kind: None,
            domain: None,
            host: None,
            tier: None,
            quantization: None,
            top_k: Some(5),
        },
        &qopts,
    )
    .expect("broker search");
    assert_eq!(b_search["ok"].as_bool(), Some(true));
    assert_eq!(b_search["backend"].as_str(), Some("dcui_hybrid"));
    assert!(b_search["count"].as_u64().unwrap_or(0) >= 1);

    let b_models = run_broker_query(
        &env.ctx,
        &BrokerRequest::Models {
            query: Some("flux".to_string()),
            host: None,
            quantization: Some("FP8".to_string()),
            category: None,
            limit: Some(10),
        },
        &qopts,
    )
    .expect("broker models");
    assert_eq!(b_models["ok"].as_bool(), Some(true));
    assert_eq!(b_models["count"].as_u64(), Some(1));

    let b_tp = run_broker_query(
        &env.ctx,
        &BrokerRequest::ThirdParty {
            query: Some("gaussian".to_string()),
            kind: None,
            status: None,
            duplicates_only: false,
            limit: Some(10),
        },
        &qopts,
    )
    .expect("broker third_party");
    assert_eq!(b_tp["ok"].as_bool(), Some(true));
    assert!(b_tp["count"].as_u64().unwrap_or(0) >= 1);

    let b_shut = run_broker_query(&env.ctx, &BrokerRequest::Shutdown, &qopts).expect("shutdown");
    assert_eq!(b_shut["shutting_down"].as_bool(), Some(true));
    let serve_rep = handle.join().expect("join server").expect("server clean");
    assert!(serve_rep.shutdown_requested);

    // 4. Web REST API endpoints for search, index status, and third-party
    let web_handle = spawn_web_server(
        env.ctx.clone(),
        &WebServerOptions {
            bind_host: "127.0.0.1".to_string(),
            port: 0,
            open_browser: false,
            auto_probe_ssh: false,
        },
    )
    .expect("start web server");

    let (s1, idx_status) = http_get_json(web_handle.port, "/api/v0/dcue/index/status");
    assert_eq!(s1, 200);
    assert_eq!(idx_status["valid"].as_bool(), Some(true));

    let (s2, web_search) = http_get_json(
        web_handle.port,
        "/api/v0/dcue/search?q=gaussian%20spherical&mode=hybrid",
    );
    assert_eq!(s2, 200);
    assert!(web_search["hits"].as_array().map(|a| !a.is_empty()).unwrap_or(false));

    let (s3, web_tp) = http_get_json(web_handle.port, "/api/v0/dcue/third-party");
    assert_eq!(s3, 200);
    assert!(web_tp["matches"].as_array().map(|a| !a.is_empty()).unwrap_or(false));

    let (s4, web_audit) = http_get_json(web_handle.port, "/api/v0/dcue/third-party/audit");
    assert_eq!(s4, 200);
    assert!(web_audit["total_entries"].as_u64().unwrap_or(0) >= 1);

    web_handle.stop();
}

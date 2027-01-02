use dcue::commands::catalog::{run_catalog_build, CatalogBuildOptions, CatalogKind};
use dcue::commands::gui::{FlatRow, GuiState, Selection};
use dcue::commands::tree::{is_path_restricted, list_dir_lazy, run_tree, TreeOptions};
use dcue::commands::web::{
    render_visualization_html, spawn_web_server, write_static_html, WebServerOptions,
};
use dcue::registry::{save_domain_registry, RuntimeContext};
use dcue::schema::{
    ArchiveZoneSpec, CodeTreeSpec, ComponentRootSpec, Domain, DomainRegistry, PolicyConfig,
    ProjectEntry, ProjectStatus, RestrictedDatasetDirSpec, SharedRegistry, Tier,
};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use tempfile::TempDir;

struct VizFixture {
    _tmp: TempDir,
    ctx: RuntimeContext,
    secret_sentinel: String,
}

impl VizFixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let hot = tmp.path().join("hot");
        let warm = tmp.path().join("warm");
        let registry = warm.join("shared/registry");

        for d in [
            hot.join("work/work/alpha/inputs"),
            hot.join("work/work/alpha/runs"),
            hot.join("work/work/alpha/deliverables"),
            hot.join("work/work/alpha/scratch"),
            hot.join("work/work/alpha/cache"),
            hot.join("work/personal"),
            hot.join("work/sandbox"),
            hot.join("shared/datasets/restricted"),
            hot.join("shared/datasets/public"),
            hot.join("shared/datasets/personal"),
            hot.join("shared/models"),
            hot.join("shared/envs"),
            hot.join("cache/huggingface"),
            hot.join("cache/uv"),
            hot.join("cache/cargo-target"),
            hot.join("cache/docker"),
            warm.join("work/work"),
            warm.join("work/personal"),
            warm.join("work/sandbox"),
            warm.join("shared/datasets/restricted/Intake/wave_01"),
            warm.join("shared/datasets/public"),
            warm.join("shared/datasets/personal"),
            warm.join("shared/models"),
            warm.join("shared/envs"),
            warm.join("archive/restricted/case_01"),
            warm.join("archive/work"),
            warm.join("archive/personal"),
            warm.join("code/work/alpha/.git"),
            warm.join("code/personal/beta/.git"),
            warm.join("shared/components/compute/sample-kernel"),
            warm.join("repos/tools/example__lib/.git"),
            registry.clone(),
        ] {
            fs::create_dir_all(&d).unwrap();
        }

        // Plant a secret sentinel file inside restricted dirs — must NEVER appear in any view/JSON/HTML!
        let secret_sentinel = "TOP_SECRET_RESTRICTED_FILE_TOKEN_9941".to_string();
        fs::write(
            warm.join("shared/datasets/restricted/Intake/wave_01/README.md"),
            format!("# {}\n", secret_sentinel),
        )
        .unwrap();
        fs::write(
            warm.join("archive/restricted/case_01/README.md"),
            format!("# {}\n", secret_sentinel),
        )
        .unwrap();

        fs::write(
            warm.join("code/work/alpha/README.md"),
            "# Alpha Core\nPrimary workspace project.\n",
        )
        .unwrap();
        fs::write(
            warm.join("code/personal/beta/README.md"),
            "# Beta Tool\nPersonal utility project.\n",
        )
        .unwrap();
        fs::write(
            warm.join("shared/components/COMPONENTS.toml"),
            "schema_version = 1\ndomain = \"shared\"\n\n[[components]]\nid = \"compute/sample-kernel\"\ncategory = \"compute\"\nname = \"sample-kernel\"\nlang = \"rust\"\nversion = \"0.0.1\"\n",
        )
        .unwrap();
        fs::write(
            warm.join("repos/INDEX.tsv"),
            format!(
                "key\ttopic\tscope\tname\turl\tpath\thead\tadded\tdepth\tstatus\trefs\n\
                 github.com/example/lib\ttools\twork\texample__lib\thttps://github.com/example/lib\t{}\tabc1234\t2026-12-31\tshallow\tadopted\t{}\n",
                warm.join("repos/tools/example__lib").display(),
                warm.join("code/work/alpha/src/third_party/lib").display(),
            ),
        )
        .unwrap();

        let mut policy = PolicyConfig {
            domains: vec![
                "work".to_string(),
                "personal".to_string(),
                "sandbox".to_string(),
            ],
            ..PolicyConfig::default()
        };
        policy.roots.hot = hot.display().to_string();
        policy.roots.warm = warm.display().to_string();
        policy.roots.registry = registry.display().to_string();
        policy.catalog.code_trees = vec![
            CodeTreeSpec {
                path: "code/work".to_string(),
                domain: "work".to_string(),
                category: "apps".to_string(),
                single_entry: false,
                name: None,
            },
            CodeTreeSpec {
                path: "code/personal".to_string(),
                domain: "personal".to_string(),
                category: "tools".to_string(),
                single_entry: false,
                name: None,
            },
        ];
        policy.catalog.component_roots = vec![ComponentRootSpec {
            domain: "shared".to_string(),
            path: "shared/components".to_string(),
        }];
        policy.catalog.archive_zones = vec![
            ArchiveZoneSpec {
                zone: "restricted".to_string(),
                domain: "work".to_string(),
                metadata_only: true,
                tags: vec!["restricted".to_string(), "chmod700".to_string()],
                summary: Some("Restricted archive (directory-level index only)".to_string()),
            },
            ArchiveZoneSpec {
                zone: "work".to_string(),
                domain: "work".to_string(),
                metadata_only: false,
                tags: Vec::new(),
                summary: None,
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
            path: "shared/datasets/restricted/Intake".to_string(),
            domain: "work".to_string(),
            category: "restricted".to_string(),
            tags: vec!["restricted".to_string(), "chmod700".to_string()],
            summary: Some("Restricted intake (directory-level index only)".to_string()),
        }];
        fs::write(
            registry.join("policy.toml"),
            toml::to_string_pretty(&policy).unwrap(),
        )
        .unwrap();

        let work_dom = Domain::parse("work").unwrap();
        let mut work_reg = DomainRegistry::new(work_dom.clone());
        work_reg.projects.push(ProjectEntry {
            id: "alpha".to_string(),
            domain: work_dom,
            status: ProjectStatus::Active,
            tier: Tier::Hot,
            hot_path: Some(hot.join("work/work/alpha").display().to_string()),
            warm_path: None,
            code_repo: Some(warm.join("code/work/alpha").display().to_string()),
            compat_symlink: None,
            dataset_refs: vec![],
            archive_target: None,
            sensitivity: None,
            layout: None,
            archive_slot: None,
            permissions: None,
            permanent_retention: None,
            auto_delete: None,
            retention_cap: None,
            external_upload: None,
            created_at: "2026-12-31T00:00:00Z".to_string(),
            updated_at: "2026-12-31T00:00:00Z".to_string(),
            notes: Some("Alpha active workspace".to_string()),
        });
        save_domain_registry(&registry, &work_reg).unwrap();
        save_domain_registry(
            &registry,
            &DomainRegistry::new(Domain::parse("personal").unwrap()),
        )
        .unwrap();
        save_domain_registry(
            &registry,
            &DomainRegistry::new(Domain::parse("sandbox").unwrap()),
        )
        .unwrap();
        fs::write(
            registry.join("shared.toml"),
            toml::to_string_pretty(&SharedRegistry::default()).unwrap(),
        )
        .unwrap();

        let ctx = RuntimeContext::load(Some(&registry), Some(&hot), Some(&warm), Some(2)).unwrap();
        run_catalog_build(&ctx, &CatalogBuildOptions { apply: true }).unwrap();

        Self {
            _tmp: tmp,
            ctx,
            secret_sentinel,
        }
    }
}

fn http_request(port: u16, method: &str, path: &str) -> (String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let req = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        method, path, port
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    (head.to_string(), body.to_string())
}

#[test]
fn tree_snapshot_builds_hierarchy_cross_links_and_protects_restricted_contents() {
    let fx = VizFixture::new();
    let snap = run_tree(&fx.ctx, &TreeOptions::default()).unwrap();

    assert_eq!(snap.schema_version, 1);
    assert_eq!(snap.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(snap.catalog_source, "catalog.json");
    assert_eq!(snap.tiers.len(), 2);

    // Verify alpha code project links to both its workspace and its reference repo
    let work_dom = snap.domains.iter().find(|d| d.name == "work").unwrap();
    let alpha_code = work_dom
        .categories
        .iter()
        .flat_map(|c| c.items.iter())
        .find(|i| i.kind == CatalogKind::Code && i.name == "alpha")
        .unwrap();
    assert!(alpha_code.is_git);
    assert_eq!(alpha_code.status.as_deref(), Some("active"));
    assert!(alpha_code.hot_path.is_some());
    assert!(alpha_code
        .linked_workspaces
        .iter()
        .any(|id| id == "workspace/work/alpha"));
    assert!(alpha_code
        .linked_repos
        .iter()
        .any(|id| id == "repo/tools/example__lib"));

    assert!(snap
        .relations
        .iter()
        .any(|e| e.source_id == alpha_code.id && e.relation == "code-to-workspace"));
    assert!(snap
        .relations
        .iter()
        .any(|e| e.source_id == alpha_code.id && e.relation == "uses-repo"));

    // Verify restricted nodes are flagged and NEVER leak inner file contents
    let wave = work_dom
        .categories
        .iter()
        .flat_map(|c| c.items.iter())
        .find(|i| i.name == "wave_01")
        .unwrap();
    assert!(wave.restricted);

    let json = serde_json::to_string(&snap).unwrap();
    assert!(
        !json.contains(&fx.secret_sentinel),
        "restricted inner file contents must NEVER appear in TreeSnapshot JSON"
    );
    assert!(
        !json.contains('\u{00B7}'),
        "TreeSnapshot JSON must not contain middle dot U+00B7"
    );

    // Filter test
    let only_code = run_tree(
        &fx.ctx,
        &TreeOptions {
            domain: Some("personal".to_string()),
            kind: Some(CatalogKind::Code),
            ..TreeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(only_code.domains.len(), 1);
    assert_eq!(only_code.domains[0].name, "personal");
    assert_eq!(only_code.filtered_total, 1);
}

#[test]
fn web_server_serves_ui_health_tree_doctor_and_static_html_safely() {
    let fx = VizFixture::new();
    let srv = spawn_web_server(
        fx.ctx.clone(),
        &WebServerOptions {
            bind_host: "127.0.0.1".to_string(),
            port: 0,
            open_browser: false,
            auto_probe_ssh: false,
        },
    )
    .unwrap();

    // 1. UI HTML
    let (head_ui, body_ui) = http_request(srv.port, "GET", "/");
    assert!(head_ui.starts_with("HTTP/1.1 200 OK"), "{}", head_ui);
    assert!(head_ui.contains("Content-Security-Policy:"));
    assert!(head_ui.contains("frame-ancestors 'self' http://127.0.0.1:*"));
    assert!(body_ui.contains("dcue / Project Tree"));
    assert!(
        !body_ui.contains('\u{00B7}'),
        "HTML UI must not contain middle dot U+00B7"
    );

    // 2. Health endpoint
    let (head_health, body_health) = http_request(srv.port, "GET", "/api/v0/dcue/health");
    assert!(head_health.starts_with("HTTP/1.1 200 OK"));
    let health_json: serde_json::Value = serde_json::from_str(&body_health).unwrap();
    assert_eq!(health_json["status"], "ok");
    assert_eq!(health_json["service"], "dcue");
    assert_eq!(health_json["version"], env!("CARGO_PKG_VERSION"));

    // 3. Tree API (cached + refresh)
    let (head_tree, body_tree) = http_request(srv.port, "GET", "/api/v0/dcue/tree");
    assert!(head_tree.starts_with("HTTP/1.1 200 OK"));
    assert!(!body_tree.contains(&fx.secret_sentinel));
    let tree_json: serde_json::Value = serde_json::from_str(&body_tree).unwrap();
    assert!(tree_json["counts"]["total"].as_u64().unwrap() >= 5);

    let (head_ref, body_ref) = http_request(srv.port, "GET", "/api/v0/dcue/tree?refresh=1");
    assert!(head_ref.starts_with("HTTP/1.1 200 OK"));
    assert!(body_ref.contains("\"catalog_source\":\"live-scan\""));

    // 4. Doctor API
    let (head_doc, body_doc) = http_request(srv.port, "GET", "/api/v0/dcue/doctor");
    assert!(head_doc.starts_with("HTTP/1.1 200 OK"));
    let doc_json: serde_json::Value = serde_json::from_str(&body_doc).unwrap();
    assert!(doc_json["checked_roots"].as_u64().unwrap() > 0);

    // 5. Method & 404 guards
    let (head_405, _) = http_request(srv.port, "POST", "/api/v0/dcue/tree");
    assert!(head_405.starts_with("HTTP/1.1 405"));
    let (head_404, _) = http_request(srv.port, "GET", "/does-not-exist");
    assert!(head_404.starts_with("HTTP/1.1 404"));

    srv.stop();

    // 6. Static HTML export + </script> injection escaping
    let snap = run_tree(&fx.ctx, &TreeOptions::default()).unwrap();
    let html_path = fx._tmp.path().join("export/map.html");
    write_static_html(&snap, &html_path).unwrap();
    let exported = fs::read_to_string(&html_path).unwrap();
    assert!(exported.contains("id=\"dcue-bootstrap\""));
    assert!(!exported.contains(&fx.secret_sentinel));
    assert!(!exported.contains('\u{00B7}'));

    let escaped_check = render_visualization_html(Some("{\"x\":\"</script><img onerror=1>\"}"));
    assert!(escaped_check.contains("<\\/script>"));
}

#[test]
fn lazy_dir_listing_and_gui_state_expand_on_demand_and_block_restricted_paths() {
    let fx = VizFixture::new();
    let alpha_dir = fx.ctx.warm_root.join("code/work/alpha");
    fs::create_dir_all(alpha_dir.join("src/nested")).unwrap();
    fs::write(alpha_dir.join("src/nested/main.rs"), "fn main() {}\n").unwrap();

    // 1. Direct lazy listing works depth-1 without recursion and sorts dirs before files
    let listing = list_dir_lazy(&fx.ctx, &alpha_dir).unwrap();
    assert!(listing.entries.iter().any(|e| e.name == "src" && e.is_dir));
    assert!(listing
        .entries
        .iter()
        .any(|e| e.name == "README.md" && !e.is_dir));
    let nested = list_dir_lazy(&fx.ctx, &alpha_dir.join("src")).unwrap();
    assert!(nested.entries.iter().any(|e| e.name == "nested" && e.is_dir));

    // 2. Restricted directories and out-of-root paths are strictly blocked
    let restricted_wave = fx.ctx.warm_root.join("shared/datasets/restricted/Intake/wave_01");
    assert!(is_path_restricted(&fx.ctx, &restricted_wave));
    let err = list_dir_lazy(&fx.ctx, &restricted_wave).unwrap_err();
    assert!(err.to_string().contains("restricted_path"));

    #[cfg(unix)]
    let outside_path = std::path::Path::new("/etc");
    #[cfg(windows)]
    let outside_path = std::path::Path::new(r"C:\Windows");
    let outside_err = list_dir_lazy(&fx.ctx, outside_path).unwrap_err();
    assert!(outside_err.to_string().contains("forbidden_path"));

    // 3. HTTP /api/v0/dcue/ls enforces the exact same guard
    let srv = spawn_web_server(
        fx.ctx.clone(),
        &WebServerOptions {
            bind_host: "127.0.0.1".to_string(),
            port: 0,
            open_browser: false,
            auto_probe_ssh: false,
        },
    )
    .unwrap();
    let (h_ok, b_ok) = http_request(
        srv.port,
        "GET",
        &format!("/api/v0/dcue/ls?path={}", alpha_dir.display()),
    );
    assert!(h_ok.starts_with("HTTP/1.1 200 OK"), "{}", h_ok);
    assert!(b_ok.contains("\"name\":\"src\""));

    let (h_forb, _) = http_request(
        srv.port,
        "GET",
        &format!("/api/v0/dcue/ls?path={}", restricted_wave.display()),
    );
    assert!(h_forb.starts_with("HTTP/1.1 403"), "{}", h_forb);
    let (h_etc, _) = http_request(
        srv.port,
        "GET",
        &format!("/api/v0/dcue/ls?path={}", outside_path.display()),
    );
    assert!(h_etc.starts_with("HTTP/1.1 403"), "{}", h_etc);
    srv.stop();

    // 4. Native GUI state starts with all top-level domains collapsed and lazily expands on demand
    let mut gui = GuiState::new(fx.ctx.clone()).unwrap();
    assert!(gui
        .rows
        .iter()
        .all(|r| matches!(r, FlatRow::Domain { expanded: false, .. })));

    let work_idx = gui
        .rows
        .iter()
        .position(|r| matches!(r, FlatRow::Domain { name, .. } if name == "work"))
        .unwrap();
    gui.activate_row(work_idx, true);

    let apps_idx = gui
        .rows
        .iter()
        .position(|r| matches!(r, FlatRow::Category { category, .. } if category == "apps"))
        .unwrap();
    gui.activate_row(apps_idx, true);

    let alpha_idx = gui
        .rows
        .iter()
        .position(|r| matches!(r, FlatRow::Item { item_id, .. } if item_id.ends_with("/alpha")))
        .unwrap();
    gui.activate_row(alpha_idx, true);
    assert!(matches!(gui.selection, Selection::Item(_)));
    assert!(gui
        .rows
        .iter()
        .any(|r| matches!(r, FlatRow::FsEntry { entry, .. } if entry.name == "src" && entry.is_dir)));
}

#[test]
fn ssh_discovery_probe_parsing_and_worker_routing_work_for_local_and_remote_lico() {
    use dcue::commands::ssh::{
        parse_df_mounts, parse_probe_output, parse_ssh_config, valid_ssh_host, HostProbeState,
    };
    use dcue::commands::worker::{
        build_worker_mission_prompt, parse_lico_accounts, parse_lico_sessions, pick_lico_provider,
        resolve_worker_route, WorkerRoute,
    };

    // 1. SSH config parsing skips wildcards & git hosts, preserves concrete aliases
    let cfg = r#"
Host *
    ServerAliveInterval 30

Host github.com
    User git

Host gpu-box
    HostName 10.0.0.42
    User researcher
    Port 2222

Host storage-node
    HostName 10.0.0.43
"#;
    let hosts = parse_ssh_config(cfg);
    assert_eq!(hosts.len(), 2);
    assert_eq!(hosts[0].alias, "gpu-box");
    assert_eq!(hosts[0].hostname.as_deref(), Some("10.0.0.42"));
    assert_eq!(hosts[0].user.as_deref(), Some("researcher"));
    assert_eq!(hosts[0].port, Some(2222));
    assert_eq!(hosts[1].alias, "storage-node");
    assert!(valid_ssh_host("gpu-box"));
    assert!(!valid_ssh_host("-oProxyCommand=evil"));
    assert!(!valid_ssh_host("host*"));

    // 2. Unorganized remote host probe with running remote Lico host
    let raw_unorg = "\
HOME=/home/researcher
LICO_INST=1
LICO_RUN=1
DF_BEGIN
Filesystem 1024-blocks Used Available Capacity Mounted on
/dev/nvme0n1p1 1000000000000 400000000000 600000000000 40% /mnt/work
tmpfs 1000000000 1000 999999000 1% /run
DF_END
DIRS_BEGIN
/mnt/work/raw-dump
/mnt/work/old-projects
DIRS_END
";
    let p_unorg = parse_probe_output(&hosts[0], raw_unorg);
    assert_eq!(p_unorg.state, HostProbeState::Unorganized);
    assert!(p_unorg.lico_installed && p_unorg.lico_running);
    assert_eq!(p_unorg.mounts.len(), 1);
    assert_eq!(p_unorg.mounts[0].mount_point, "/mnt/work");
    assert_eq!(p_unorg.top_dirs.len(), 2);

    // 3. Remote host with existing dcue setup produces DcueReady + parsed TreeSnapshot
    let fx = VizFixture::new();
    let sample_snap = run_tree(&fx.ctx, &TreeOptions::default()).unwrap();
    let snap_json = serde_json::to_string(&sample_snap).unwrap();
    let raw_ready = format!(
        "HOME=/home/researcher\nDCUE_VER=dcue 0.0.9\nLICO_INST=0\nLICO_RUN=0\nDF_BEGIN\nDF_END\nTREE_BEGIN\n{snap_json}\nTREE_END\n"
    );
    let p_ready = parse_probe_output(&hosts[1], &raw_ready);
    assert_eq!(p_ready.state, HostProbeState::DcueReady);
    assert_eq!(p_ready.dcue_version.as_deref(), Some("dcue 0.0.9"));
    assert!(p_ready.snapshot.is_some());

    // 4. Worker routing: local -> LocalLicoForLocal, remote Lico -> RemoteLicoOnSsh, else LocalLicoForSsh
    assert_eq!(
        resolve_worker_route(None, false, false),
        WorkerRoute::LocalLicoForLocal
    );
    assert_eq!(
        resolve_worker_route(Some("local"), true, false),
        WorkerRoute::LocalLicoForLocal
    );
    let r_remote = resolve_worker_route(Some("gpu-box"), true, false);
    assert_eq!(
        r_remote,
        WorkerRoute::RemoteLicoOnSsh {
            host: "gpu-box".to_string()
        }
    );
    assert_eq!(r_remote.session_name(), "dcue-worker");

    let r_via_local = resolve_worker_route(Some("gpu-box"), true, true);
    assert_eq!(
        r_via_local,
        WorkerRoute::LocalLicoForSsh {
            host: "gpu-box".to_string()
        }
    );
    assert_eq!(r_via_local.session_name(), "dcue-worker-gpu-box");

    // 5. Mission prompt enforces dry-run reorganize-plan.md + approval card + zero middle dots
    let prompt = build_worker_mission_prompt(
        &r_remote,
        Some("/mnt/work"),
        &p_unorg.mounts,
        &p_unorg.top_dirs,
        false,
        None,
    );
    assert!(prompt.contains("reorganize-plan.md"));
    assert!(prompt.contains("decision ask"));
    assert!(prompt.contains("/mnt/work"));
    assert!(!prompt.contains('\u{00b7}'));

    // 6. Lico session & account JSON parsing
    let sessions = parse_lico_sessions(
        r#"{"sessions":[{"session":"s123456","name":"dcue-worker","state":"running","cwd":"/tmp"}]}"#,
    );
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].name, "dcue-worker");

    let accounts = parse_lico_accounts(
        r#"{"accounts":[{"id":"a1","provider":"claude","default":true},{"id":"a2","provider":"codex","default":false,"ssh_host":"gpu-box"}]}"#,
    );
    assert_eq!(
        pick_lico_provider(None, &accounts, Some("gpu-box")),
        ("codex".to_string(), Some("a2".to_string()))
    );
    assert_eq!(
        pick_lico_provider(None, &accounts, None),
        ("claude".to_string(), Some("a1".to_string()))
    );

    // 7. parse_df_mounts skips pseudo filesystems
    let mounts = parse_df_mounts(
        "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
         /dev/sda1 500000000000 100000000000 400000000000 20% /workspace\n\
         squashfs 200000000 200000000 0 100% /snap/core\n",
    );
    assert_eq!(mounts.len(), 1);
    assert_eq!(mounts[0].mount_point, "/workspace");

    // 8. Web API exposes /api/v0/dcue/hosts (reachable-only by default) and POST /api/v0/dcue/worker/start (dry_run)
    let srv = spawn_web_server(
        fx.ctx.clone(),
        &WebServerOptions {
            bind_host: "127.0.0.1".to_string(),
            port: 0,
            open_browser: false,
            auto_probe_ssh: false,
        },
    )
    .unwrap();
    let (h_hosts, b_hosts) = http_request(srv.port, "GET", "/api/v0/dcue/hosts");
    assert!(h_hosts.starts_with("HTTP/1.1 200 OK"), "{}", h_hosts);
    assert!(b_hosts.contains("\"local\""));
    assert!(b_hosts.contains("\"scanning\""));
    assert!(b_hosts.contains("\"reachable_count\":0"));

    let mut stream = TcpStream::connect(("127.0.0.1", srv.port)).unwrap();
    let payload = r#"{"host":"local","dry_run":true}"#;
    let req = format!(
        "POST /api/v0/dcue/worker/start HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        srv.port,
        payload.len(),
        payload
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw_post = String::new();
    stream.read_to_string(&mut raw_post).unwrap();
    assert!(raw_post.starts_with("HTTP/1.1 200 OK"), "{}", raw_post);
    assert!(raw_post.contains("\"dry_run\":true"));
    assert!(raw_post.contains("reorganize-plan.md"));
    srv.stop();
}

#[test]
fn ssh_filtering_dedups_x11_handles_proxyjump_and_hides_unreachable_hosts() {
    use dcue::commands::gui::GuiState;
    use dcue::commands::ssh::{
        encode_posix_octal, extract_ssh_session, find_dead_jump_hop, parse_df_mounts,
        parse_ssh_config, resolve_active_session_alias, HostProbeState, SshHostEntry, SshHostProbe,
    };
    use std::collections::HashMap;

    let cfg = r#"
Host bastion
    HostName 10.10.0.1
    User ops

Host compute-01 compute-01-alt
    HostName 10.10.1.11
    User ops
    ProxyJump bastion

Host gpu-main
    HostName 10.10.0.50
    User ops

Host gpu-main-x11
    HostName 10.10.0.50
    User ops
    ForwardX11 yes

Host localhost
    HostName 127.0.0.1
"#;
    let hosts = parse_ssh_config(cfg);
    // Deduplicates compute-01-alt & gpu-main-x11, skips localhost
    let aliases: Vec<&str> = hosts.iter().map(|h| h.alias.as_str()).collect();
    assert_eq!(aliases, vec!["bastion", "compute-01", "gpu-main"]);
    assert_eq!(hosts[1].proxy_jump.as_deref(), Some("bastion"));
    assert!(hosts[1].uses_proxy());
    assert!(!hosts[2].uses_proxy());

    // Dead jump host short-circuits ProxyJump children without waiting for timeouts
    let mut direct_map = HashMap::new();
    direct_map.insert("bastion".to_string(), false);
    assert_eq!(
        find_dead_jump_hop(&hosts[1], &direct_map).as_deref(),
        Some("bastion")
    );
    direct_map.insert("bastion".to_string(), true);
    assert_eq!(find_dead_jump_hop(&hosts[1], &direct_map), None);

    // Active SSH client session with `-J bastion ops@10.10.1.11` matches `compute-01`
    let argv: Vec<String> = ["ssh", "-J", "bastion", "ops@10.10.1.11"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let sess = extract_ssh_session(&argv).expect("should extract ssh session");
    assert_eq!(sess.host, "10.10.1.11");
    assert_eq!(sess.jump_host.as_deref(), Some("bastion"));
    assert_eq!(
        resolve_active_session_alias(&sess, &hosts).as_deref(),
        Some("compute-01")
    );

    // Own pooled loop is ignored by active SSH scanner
    let self_argv: Vec<String> = ["ssh", "gpu-main", "sh -c '# DCUE_SSH_POOL_LOOP'"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert!(extract_ssh_session(&self_argv).is_none());

    // Octal encoding safely escapes spaces and special characters for POSIX printf %b
    assert_eq!(encode_posix_octal("/a b"), "\\0057\\0141\\0040\\0142");

    // df -k -P multiplies 1024-blocks to bytes accurately (portable Linux + macOS)
    let mac_df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                  /dev/disk3s1 1048576 524288 524288 50% /\n";
    let parsed_k = parse_df_mounts(mac_df);
    assert_eq!(parsed_k.len(), 1);
    assert_eq!(parsed_k[0].total_bytes, 1048576 * 1024);

    // GUI reachable_ssh_probes hides Unreachable & Unprobed hosts
    let fx = VizFixture::new();
    let mut st = GuiState::new(fx.ctx.clone()).unwrap();
    st.ssh_probes.clear();
    let mut p_ok = SshHostProbe::unprobed(&SshHostEntry::simple("gpu-main", "ssh_config"));
    p_ok.state = HostProbeState::DcueReady;
    p_ok.latency_ms = Some(15);
    let mut p_unorg = SshHostProbe::unprobed(&SshHostEntry::simple("compute-01", "ssh_config"));
    p_unorg.state = HostProbeState::Unorganized;
    p_unorg.latency_ms = Some(200);
    let mut p_dead = SshHostProbe::unprobed(&SshHostEntry::simple("dead-box", "ssh_config"));
    p_dead.state = HostProbeState::Unreachable;
    let p_unprobed = SshHostProbe::unprobed(&SshHostEntry::simple("unprobed-box", "ssh_config"));

    st.ssh_probes.insert(p_ok.alias.clone(), p_ok);
    st.ssh_probes.insert(p_unorg.alias.clone(), p_unorg);
    st.ssh_probes.insert(p_dead.alias.clone(), p_dead);
    st.ssh_probes.insert(p_unprobed.alias.clone(), p_unprobed);

    let visible = st.reachable_ssh_probes();
    let visible_names: Vec<&str> = visible.iter().map(|p| p.alias.as_str()).collect();
    assert_eq!(visible_names, vec!["gpu-main", "compute-01"]);
}

#[test]
fn monitor_selection_opens_on_opposite_monitor_from_caller_xy() {
    use dcue::commands::gui::{
        compute_initial_window_size, parse_caller_xy, parse_lock_metadata, sanitize_display_tag,
        select_target_monitor, ExistingGuiInstance, MonitorRect,
    };

    assert_eq!(parse_caller_xy("1920,540"), Some((1920, 540)));
    assert_eq!(parse_caller_xy(" -300 , 400 "), Some((-300, 400)));
    assert_eq!(parse_caller_xy("bad"), None);

    assert_eq!(sanitize_display_tag(":0.0"), "d0");
    assert_eq!(sanitize_display_tag(":0"), "d0");
    assert_eq!(sanitize_display_tag(":99"), "d99");
    assert_eq!(sanitize_display_tag(""), "default");

    assert_eq!(
        parse_lock_metadata("pid=4242\nwin=123456\n"),
        ExistingGuiInstance {
            pid: 4242,
            win: 123456
        }
    );

    let (w, h) = compute_initial_window_size(1920, 1080);
    assert!((760..=1760).contains(&w));
    assert!((480..=1020).contains(&h));

    let left = MonitorRect {
        x: 0,
        y: 0,
        w: 1920,
        h: 1080,
        primary: true,
    };
    let right = MonitorRect {
        x: 1920,
        y: 0,
        w: 2560,
        h: 1440,
        primary: false,
    };

    assert_eq!(select_target_monitor(&[], Some((100, 100))), None);
    assert_eq!(select_target_monitor(&[left], Some((100, 100))), Some(left));
    // Caller on left monitor -> opens on right monitor
    assert_eq!(
        select_target_monitor(&[left, right], Some((500, 500))),
        Some(right)
    );
    // Caller on right monitor -> opens on left monitor
    assert_eq!(
        select_target_monitor(&[left, right], Some((2500, 700))),
        Some(left)
    );
    // No caller_xy -> opens on non-primary opposite monitor
    assert_eq!(select_target_monitor(&[left, right], None), Some(right));
}

#[cfg(unix)]
#[test]
fn gui_instance_lock_enforces_single_instance_and_releases_on_drop() {
    use dcue::commands::gui::{probe_existing_gui_at, GuiInstanceLock, GuiLockAcquire};

    let tmp = TempDir::new().unwrap();
    let lock_path = tmp.path().join("dcue-test.lock");

    assert_eq!(probe_existing_gui_at(&lock_path), None);

    let mut first = match GuiInstanceLock::try_acquire_at(&lock_path).unwrap() {
        GuiLockAcquire::Acquired(lock) => lock,
        GuiLockAcquire::AlreadyRunning(_) => panic!("expected first lock acquire to succeed"),
    };
    first.record_window(0x2a00_0001);

    let probed = probe_existing_gui_at(&lock_path).expect("active lock should be probed");
    assert_eq!(probed.pid, std::process::id());
    assert_eq!(probed.win, 0x2a00_0001);

    match GuiInstanceLock::try_acquire_at(&lock_path).unwrap() {
        GuiLockAcquire::AlreadyRunning(existing) => {
            assert_eq!(existing.pid, std::process::id());
            assert_eq!(existing.win, 0x2a00_0001);
        }
        GuiLockAcquire::Acquired(_) => panic!("second acquire should see AlreadyRunning"),
    }

    drop(first);
    assert_eq!(probe_existing_gui_at(&lock_path), None);

    match GuiInstanceLock::try_acquire_at(&lock_path).unwrap() {
        GuiLockAcquire::Acquired(_) => {}
        GuiLockAcquire::AlreadyRunning(_) => panic!("re-acquire after drop should succeed"),
    }
}

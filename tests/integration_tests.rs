use dcue::commands::{
    archive::{run_archive, select_archive_route, ArchiveOptions, ArchiveRoute, ArchiveSlot},
    audit::{run_audit, AuditClassification},
    doctor::run_doctor,
    gc::{run_gc, validate_gc_target, GcMode, GcOptions},
    init::{run_init, InitOptions},
    path::resolve_project_path,
    status::{run_status, StatusTierFilter},
    sync::run_sync,
    tier::{run_tier_move, TierMoveOptions},
};
use dcue::fs_utils::{parse_human_size, sha256_file_streaming};
use dcue::registry::{
    load_domain_registry, load_manifest, save_domain_registry, write_receipt, RuntimeContext,
};
#[cfg(unix)]
use dcue::registry::save_manifest;
use dcue::schema::{
    ArchiveReceipt, Domain, DomainRegistry, PolicyConfig, Sensitivity, SharedAsset, SharedDataset,
    SharedRegistry, Slot, Tier, SCHEMA_VERSION, STANDARD_SLOTS,
};
#[cfg(unix)]
use dcue::schema::ProjectStatus;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

fn dom(s: &str) -> Domain {
    Domain::parse(s).unwrap()
}

fn sens(s: &str) -> Sensitivity {
    Sensitivity::parse(s).unwrap()
}

struct TestEnv {
    _tmp: TempDir,
    hot: PathBuf,
    warm: PathBuf,
    registry: PathBuf,
    ctx: RuntimeContext,
}

impl TestEnv {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let hot = tmp.path().join("hot");
        let warm = tmp.path().join("warm");
        let registry = warm.join("shared/registry");

        for rel in [
            "work/work",
            "work/personal",
            "work/sandbox",
            "shared/datasets/restricted",
            "shared/datasets/public",
            "shared/datasets/personal",
            "shared/models",
            "shared/envs",
            "cache/cargo-target",
            "cache/huggingface",
            "cache/uv",
            "cache/docker",
            "cargo-target",
        ] {
            fs::create_dir_all(hot.join(rel)).unwrap();
        }
        for rel in [
            "work/work",
            "work/personal",
            "work/sandbox",
            "shared/datasets/restricted",
            "shared/datasets/public",
            "shared/datasets/personal",
            "shared/models",
            "shared/envs",
            "shared/registry/receipts",
            "archive/work",
            "archive/personal",
        ] {
            fs::create_dir_all(warm.join(rel)).unwrap();
        }

        let mut policy = PolicyConfig::default();
        policy.roots.hot = hot.to_string_lossy().to_string();
        policy.roots.warm = warm.to_string_lossy().to_string();
        policy.roots.registry = registry.to_string_lossy().to_string();
        policy
            .remotes
            .insert("work_restricted".to_string(), "archive-host:/srv/cold".to_string());
        policy
            .remotes
            .insert("work_general".to_string(), "corp-drive:".to_string());
        policy
            .remotes
            .insert("personal".to_string(), "gdrive:".to_string());

        fs::write(
            registry.join("policy.toml"),
            toml::to_string_pretty(&policy).unwrap(),
        )
        .unwrap();

        for d in Domain::default_list() {
            save_domain_registry(&registry, &DomainRegistry::new(d)).unwrap();
        }

        let shared = SharedRegistry {
            schema_version: SCHEMA_VERSION,
            datasets: vec![SharedDataset {
                id: "inhouse-regulated".to_string(),
                zone: "restricted".to_string(),
                warm_path: warm.join("inhouse_data").to_string_lossy().to_string(),
                hot_path: None,
                card_ref: Some("GOV-00006".to_string()),
                source_url: None,
                license: Some("Proprietary".to_string()),
                notes: None,
            }],
            assets: vec![SharedAsset {
                id: "comfyui-models".to_string(),
                kind: "models".to_string(),
                warm_path: warm.join("shared/models").to_string_lossy().to_string(),
                hot_path: Some(hot.join("models").to_string_lossy().to_string()),
                notes: None,
            }],
        };
        fs::write(
            registry.join("shared.toml"),
            toml::to_string_pretty(&shared).unwrap(),
        )
        .unwrap();

        let ctx = RuntimeContext::load(Some(&registry), None, None, Some(2)).unwrap();
        Self {
            _tmp: tmp,
            hot,
            warm,
            registry,
            ctx,
        }
    }
}

fn set_mtime_days_ago(path: &Path, days: u64) {
    let target = SystemTime::now() - Duration::from_secs(days * 86_400 + 3600);
    let f = fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(target).unwrap();
}

#[test]
fn test_init_dry_run_and_apply_with_code_symlinks() {
    let env = TestEnv::new();
    let code_repo = env._tmp.path().join("my-code-repo");
    fs::create_dir_all(&code_repo).unwrap();

    // 1. Dry-run must NOT mutate anything
    let dry = run_init(
        &env.ctx,
        &InitOptions {
            domain: dom("work"),
            project_id: "work-imago".to_string(),
            code_repo: Some(code_repo.clone()),
            tier: Tier::Both,
            sensitivity: Some(sens("restricted")),
            archive_target: None,
            notes: Some("test project".to_string()),
            adopt: None,
            compat_symlink: false,
            apply: false,
        },
    )
    .unwrap();
    assert!(!dry.applied);
    assert!(!env.hot.join("work/work/work-imago").exists());
    assert!(!env.warm.join("work/work/work-imago").exists());
    assert!(!code_repo.join(".cache/data-hot").exists());
    assert!(load_domain_registry(&env.registry, &dom("work"))
        .unwrap()
        .projects
        .is_empty());

    // 2. Apply creates slots, manifests, registry entry, and hidden symlinks
    let applied = run_init(
        &env.ctx,
        &InitOptions {
            domain: dom("work"),
            project_id: "work-imago".to_string(),
            code_repo: Some(code_repo.clone()),
            tier: Tier::Both,
            sensitivity: Some(sens("restricted")),
            archive_target: None,
            notes: Some("test project".to_string()),
            adopt: None,
            compat_symlink: false,
            apply: true,
        },
    )
    .unwrap();
    assert!(applied.applied);

    for tier_root in [&env.hot, &env.warm] {
        let proj_dir = tier_root.join("work/work/work-imago");
        assert!(proj_dir.is_dir());
        assert!(proj_dir.join("manifest.toml").is_file());
        for slot in STANDARD_SLOTS {
            assert!(proj_dir.join(slot).is_dir());
        }
        let manifest = load_manifest(&proj_dir).unwrap();
        assert_eq!(manifest.id, "work-imago");
        assert_eq!(manifest.domain, dom("work"));
        assert_eq!(manifest.sensitivity, Some(sens("restricted")));
    }

    // Verify symlinks inside code repo
    let hot_link = code_repo.join(".cache/data-hot");
    let warm_link = code_repo.join(".cache/data-warm");
    assert!(hot_link.is_symlink());
    assert!(warm_link.is_symlink());
    assert_eq!(
        fs::read_link(&hot_link).unwrap(),
        env.hot.join("work/work/work-imago")
    );
    assert_eq!(
        fs::read_link(&warm_link).unwrap(),
        env.warm.join("work/work/work-imago")
    );

    // Verify path resolution
    let resolved_runs = resolve_project_path(
        &env.ctx,
        "work/work-imago",
        Some(Tier::Hot),
        Some(Slot::Runs),
    )
    .unwrap();
    assert_eq!(
        resolved_runs,
        env.hot
            .join("work/work/work-imago/runs")
            .canonicalize()
            .unwrap()
    );

    let resolved_warm_deliv = resolve_project_path(
        &env.ctx,
        "work/work-imago",
        Some(Tier::Warm),
        Some(Slot::Deliverables),
    )
    .unwrap();
    assert_eq!(
        resolved_warm_deliv,
        env.warm
            .join("work/work/work-imago/deliverables")
            .canonicalize()
            .unwrap()
    );

    // Doctor should report zero issues
    let doc = run_doctor(&env.ctx).unwrap();
    assert_eq!(doc.error_count(), 0, "findings: {:?}", doc.findings);
    assert_eq!(doc.warn_count(), 0, "findings: {:?}", doc.findings);
}

#[test]
fn test_init_rejects_invalid_project_ids() {
    let env = TestEnv::new();
    for bad in ["../escape", "foo/bar", ".hidden", "", "bad space"] {
        let res = run_init(
            &env.ctx,
            &InitOptions {
                domain: dom("sandbox"),
                project_id: bad.to_string(),
                code_repo: None,
                tier: Tier::Hot,
                sensitivity: None,
                archive_target: None,
                notes: None,
                adopt: None,
                compat_symlink: false,
                apply: true,
            },
        );
        assert!(res.is_err(), "expected '{}' to fail validation", bad);
    }
}

#[cfg(unix)]
#[test]
fn test_doctor_and_sync_reconcile_drift() {
    let env = TestEnv::new();
    let code_repo = env._tmp.path().join("personal-repo");
    fs::create_dir_all(&code_repo).unwrap();

    run_init(
        &env.ctx,
        &InitOptions {
            domain: dom("personal"),
            project_id: "pri-avatar".to_string(),
            code_repo: Some(code_repo.clone()),
            tier: Tier::Hot,
            sensitivity: None,
            archive_target: None,
            notes: None,
            adopt: None,
            compat_symlink: false,
            apply: true,
        },
    )
    .unwrap();

    // Introduce manifest drift (newer timestamp + status change on disk)
    let proj_dir = env.hot.join("work/personal/pri-avatar");
    let mut m = load_manifest(&proj_dir).unwrap();
    m.status = ProjectStatus::Paused;
    m.updated_at = "2099-01-01T00:00:00+00:00".to_string();
    save_manifest(&proj_dir, &m).unwrap();

    // Create an unregistered project folder with a manifest.toml
    let unreg_dir = env.hot.join("work/personal/pri-new");
    fs::create_dir_all(&unreg_dir).unwrap();
    let mut unreg_m = m.clone();
    unreg_m.id = "pri-new".to_string();
    unreg_m.hot_path = Some(unreg_dir.to_string_lossy().to_string());
    unreg_m.code_repo = None;
    save_manifest(&unreg_dir, &unreg_m).unwrap();

    // Break code repo symlink
    fs::remove_file(code_repo.join(".cache/data-hot")).unwrap();
    std::os::unix::fs::symlink(
        env._tmp.path().join("nonexistent-target"),
        code_repo.join(".cache/data-hot"),
    )
    .unwrap();

    // Doctor must flag broken symlink, status drift, and unregistered folder
    let doc = run_doctor(&env.ctx).unwrap();
    assert!(doc.error_count() >= 1);
    assert!(doc.findings.iter().any(|f| f.category == "symlink"));
    assert!(doc.findings.iter().any(|f| f.category == "manifest_drift"));
    assert!(doc.findings.iter().any(|f| f.category == "drift"));

    // Sync dry-run detects actions without modifying central registry
    let dry_sync = run_sync(&env.ctx, false).unwrap();
    assert!(!dry_sync.applied);
    assert!(dry_sync.actions.len() >= 2);
    let reg_before = load_domain_registry(&env.registry, &dom("personal")).unwrap();
    assert_eq!(reg_before.projects.len(), 1);
    assert_eq!(reg_before.projects[0].status, ProjectStatus::Active);

    // Sync apply updates central registry with both status change and new project
    let applied_sync = run_sync(&env.ctx, true).unwrap();
    assert!(applied_sync.applied);
    let reg_after = load_domain_registry(&env.registry, &dom("personal")).unwrap();
    assert_eq!(reg_after.projects.len(), 2);
    let avatar = reg_after
        .projects
        .iter()
        .find(|p| p.id == "pri-avatar")
        .unwrap();
    assert_eq!(avatar.status, ProjectStatus::Paused);
    assert!(reg_after.projects.iter().any(|p| p.id == "pri-new"));
}

#[test]
fn test_gc_dry_run_cache_only_scratch_and_safety_boundaries() {
    let env = TestEnv::new();

    run_init(
        &env.ctx,
        &InitOptions {
            domain: dom("work"),
            project_id: "proj-a".to_string(),
            code_repo: None,
            tier: Tier::Hot,
            sensitivity: None,
            archive_target: None,
            notes: None,
            adopt: None,
            compat_symlink: false,
            apply: true,
        },
    )
    .unwrap();

    let proj_root = env.hot.join("work/work/proj-a");
    let old_cache = proj_root.join("cache/old_cache.bin");
    let old_scratch = proj_root.join("scratch/old_tmp.dat");
    let fresh_scratch = proj_root.join("scratch/fresh_tmp.dat");
    let old_runs = proj_root.join("runs/model_ckpt.bin");
    let old_deliv = proj_root.join("deliverables/report.pdf");

    for p in [&old_cache, &old_scratch, &fresh_scratch, &old_runs, &old_deliv] {
        fs::write(p, b"important-test-bytes").unwrap();
    }
    set_mtime_days_ago(&old_cache, 10);
    set_mtime_days_ago(&old_scratch, 20);
    set_mtime_days_ago(&old_runs, 30);
    set_mtime_days_ago(&old_deliv, 30);

    let stale_cargo = env.hot.join("cargo-target/stale_proj");
    let fresh_cargo = env.hot.join("cargo-target/fresh_proj");
    fs::create_dir_all(&stale_cargo).unwrap();
    fs::create_dir_all(&fresh_cargo).unwrap();
    let stale_bin = stale_cargo.join("artifact.rlib");
    let fresh_bin = fresh_cargo.join("artifact.rlib");
    fs::write(&stale_bin, vec![0u8; 4096]).unwrap();
    fs::write(&fresh_bin, vec![0u8; 4096]).unwrap();
    set_mtime_days_ago(&stale_bin, 12);
    let status = std::process::Command::new("touch")
        .args(["-d", "12 days ago"])
        .arg(&stale_cargo)
        .status()
        .unwrap();
    assert!(status.success());

    // 1. Dry-run --cache-only identifies stale cargo & project cache, NEVER scratch/runs/deliverables
    let dry = run_gc(
        &env.ctx,
        &GcOptions {
            mode: GcMode::CacheOnly,
            max_age_days: Some(7),
            cap_gb: Some(250),
            from_du_file: None,
            exclude_today: false,
            apply: false,
            check_docker: false,
        },
    )
    .unwrap();
    assert!(!dry.applied);
    assert!(dry.candidates.iter().any(|c| c.path == stale_cargo));
    assert!(dry.candidates.iter().any(|c| c.path == old_cache));
    assert!(!dry.candidates.iter().any(|c| c.path == fresh_cargo));
    assert!(!dry.candidates.iter().any(|c| c.path == old_scratch));
    assert!(!dry.candidates.iter().any(|c| c.path == old_runs));
    assert!(stale_cargo.exists());
    assert!(old_cache.exists());

    // 2. Apply --cache-only deletes ONLY stale cargo & old_cache
    let applied_cache = run_gc(
        &env.ctx,
        &GcOptions {
            mode: GcMode::CacheOnly,
            max_age_days: Some(7),
            cap_gb: Some(250),
            from_du_file: None,
            exclude_today: false,
            apply: true,
            check_docker: false,
        },
    )
    .unwrap();
    assert!(applied_cache.applied);
    assert!(!stale_cargo.exists());
    assert!(!old_cache.exists());
    assert!(fresh_cargo.exists());
    assert!(old_scratch.exists());
    assert!(fresh_scratch.exists());
    assert!(old_runs.exists());
    assert!(old_deliv.exists());

    // 3. Apply --scratch deletes ONLY old_scratch (>14d)
    let applied_scratch = run_gc(
        &env.ctx,
        &GcOptions {
            mode: GcMode::Scratch,
            max_age_days: Some(14),
            cap_gb: None,
            from_du_file: None,
            exclude_today: false,
            apply: true,
            check_docker: false,
        },
    )
    .unwrap();
    assert!(applied_scratch.applied);
    assert!(!old_scratch.exists());
    assert!(fresh_scratch.exists());
    assert!(old_runs.exists());
    assert!(old_deliv.exists());

    // 4. Hard safety boundary unit tests
    let approved = vec![env.hot.join("cargo-target")];
    assert!(validate_gc_target(&old_runs, &approved, false).is_err());
    assert!(validate_gc_target(&old_deliv, &approved, true).is_err());
    assert!(validate_gc_target(&fresh_scratch, &[proj_root.join("scratch")], false).is_err());
    assert!(validate_gc_target(&env.hot.join("cargo-target"), &approved, false).is_err());
    assert!(validate_gc_target(
        &env.hot.join("cargo-target/../work/work/proj-a"),
        &approved,
        false
    )
    .is_err());
}

#[test]
fn test_tier_move_dry_run_and_apply_verified_rsync() {
    let env = TestEnv::new();
    let code_repo = env._tmp.path().join("move-repo");
    fs::create_dir_all(&code_repo).unwrap();

    run_init(
        &env.ctx,
        &InitOptions {
            domain: dom("personal"),
            project_id: "pri-move".to_string(),
            code_repo: Some(code_repo.clone()),
            tier: Tier::Hot,
            sensitivity: None,
            archive_target: None,
            notes: None,
            adopt: None,
            compat_symlink: false,
            apply: true,
        },
    )
    .unwrap();

    let payload = env.hot.join("work/personal/pri-move/deliverables/out.txt");
    fs::write(&payload, b"verified-tier-move-payload").unwrap();

    let dry = run_tier_move(
        &env.ctx,
        &TierMoveOptions {
            project_ref: "personal/pri-move".to_string(),
            target_tier: Tier::Warm,
            remove_source: false,
            apply: false,
        },
    )
    .unwrap();
    assert!(!dry.applied);
    assert!(dry
        .rsync_command_display
        .contains("nice -n 19 ionice -c 3 rsync -aHAX --bwlimit=80000"));
    assert!(!env.warm.join("work/personal/pri-move").exists());

    let applied = run_tier_move(
        &env.ctx,
        &TierMoveOptions {
            project_ref: "personal/pri-move".to_string(),
            target_tier: Tier::Warm,
            remove_source: true,
            apply: true,
        },
    )
    .unwrap();
    assert!(applied.applied);
    assert!(applied.verified);
    assert!(applied.source_removed);
    assert!(!env.hot.join("work/personal/pri-move").exists());
    assert_eq!(
        fs::read(env.warm.join("work/personal/pri-move/deliverables/out.txt")).unwrap(),
        b"verified-tier-move-payload"
    );
    assert!(code_repo.join(".cache/data-warm").is_symlink());
}

#[test]
fn test_archive_policy_routing_dry_run_and_receipt_schema() {
    let env = TestEnv::new();

    // Verify dynamic policy.toml [remotes] routing
    let (route_res, target_res) = select_archive_route(
        &env.ctx,
        &dom("work"),
        Some(&sens("restricted")),
        ArchiveSlot::Runs,
        1024,
        "res-01",
        None,
    )
    .unwrap();
    assert_eq!(route_res, ArchiveRoute::SshRsync);
    assert!(target_res.starts_with("archive-host:/srv/cold/work/res-01/runs"));

    let (route_gen, target_gen) = select_archive_route(
        &env.ctx,
        &dom("work"),
        Some(&sens("general")),
        ArchiveSlot::Runs,
        1024,
        "gen-01",
        None,
    )
    .unwrap();
    assert_eq!(route_gen, ArchiveRoute::Rclone);
    assert!(target_gen.starts_with("corp-drive:work/gen-01/runs"));

    let (route_deliv, _) = select_archive_route(
        &env.ctx,
        &dom("work"),
        Some(&sens("general")),
        ArchiveSlot::Deliverables,
        1024,
        "gen-01",
        None,
    )
    .unwrap();
    assert_eq!(route_deliv, ArchiveRoute::SshRsync);

    let (route_pers, target_pers) = select_archive_route(
        &env.ctx,
        &dom("personal"),
        Some(&sens("personal")),
        ArchiveSlot::Deliverables,
        1024,
        "p-01",
        None,
    )
    .unwrap();
    assert_eq!(route_pers, ArchiveRoute::Rclone);
    assert!(target_pers.starts_with("gdrive:personal/p-01/deliverables"));

    assert!(select_archive_route(
        &env.ctx,
        &dom("sandbox"),
        Some(&sens("sandbox")),
        ArchiveSlot::Deliverables,
        1024,
        "sbx",
        None,
    )
    .is_err());

    // End-to-end dry-run archive + streaming SHA256 + receipt persistence
    run_init(
        &env.ctx,
        &InitOptions {
            domain: dom("work"),
            project_id: "regulated-study".to_string(),
            code_repo: None,
            tier: Tier::Warm,
            sensitivity: Some(sens("restricted")),
            archive_target: None,
            notes: None,
            adopt: None,
            compat_symlink: false,
            apply: true,
        },
    )
    .unwrap();

    let fpath = env
        .warm
        .join("work/work/regulated-study/deliverables/final_report.csv");
    fs::write(&fpath, b"id,score\n1,0.98\n").unwrap();
    let (expected_sha, expected_bytes) = sha256_file_streaming(&fpath).unwrap();

    let plan = run_archive(
        &env.ctx,
        &ArchiveOptions {
            project_ref: "work/regulated-study".to_string(),
            slot: ArchiveSlot::Deliverables,
            remote_override: None,
            apply: false,
        },
    )
    .unwrap();
    assert!(!plan.applied);
    assert!(plan.receipt_path.is_none());
    assert_eq!(plan.receipt.file_count, 1);
    assert_eq!(plan.receipt.total_bytes, expected_bytes);
    assert_eq!(plan.receipt.files[0].sha256, expected_sha);
    assert_eq!(plan.receipt.transfer_method, "ssh_rsync");

    // Test immutable receipt writing & deserialization roundtrip
    let written = write_receipt(&env.registry, &plan.receipt).unwrap();
    assert!(written.is_file());
    let parsed: ArchiveReceipt =
        serde_json::from_str(&fs::read_to_string(&written).unwrap()).unwrap();
    assert_eq!(parsed, plan.receipt);

    // Must refuse to overwrite existing immutable receipt
    assert!(write_receipt(&env.registry, &plan.receipt).is_err());

    // Status should count the receipt
    let status = run_status(&env.ctx, StatusTierFilter::All).unwrap();
    assert_eq!(status.receipts_count, 1);
    assert_eq!(status.shared_datasets, 1);
    assert_eq!(status.shared_assets, 1);
}

#[test]
fn test_audit_streaming_du_file_and_shallow_mode() {
    let env = TestEnv::new();

    assert_eq!(parse_human_size("4.0K").unwrap(), 4096);
    assert_eq!(parse_human_size("250G").unwrap(), 250 * 1024 * 1024 * 1024);
    assert_eq!(parse_human_size("0").unwrap(), 0);

    let du_file = env._tmp.path().join("mock_du.txt");
    {
        let mut f = File::create(&du_file).unwrap();
        writeln!(f, "12K\t./cargo-target/projA/debug/deps").unwrap();
        writeln!(f, "1.6T\t./cargo-target").unwrap();
        writeln!(f, "268G\t./legacy_recovery").unwrap();
        writeln!(f, "179G\t./models").unwrap();
        writeln!(f, "128G\t./swapfile").unwrap();
        writeln!(f, "4.0K\t./work").unwrap();
        writeln!(f, "3.5T\t.").unwrap();
    }

    let report = run_audit(&env.ctx, &env.hot, Some(&du_file), 10).unwrap();
    assert_eq!(report.lines_scanned, 7);
    assert!(report.total_root_bytes.is_some());
    assert_eq!(report.entries.len(), 5);
    assert_eq!(report.entries[0].name, "cargo-target");
    assert_eq!(
        report.entries[0].classification,
        AuditClassification::Unmanaged
    );
    assert_eq!(report.entries[1].name, "legacy_recovery");
    assert_eq!(
        report.entries[1].classification,
        AuditClassification::Unmanaged
    );
    assert_eq!(report.entries[2].name, "models");
    assert_eq!(report.entries[2].classification, AuditClassification::Shared);
    assert_eq!(report.entries[3].name, "swapfile");
    assert_eq!(report.entries[3].classification, AuditClassification::System);
    assert_eq!(report.entries[4].name, "work");
    assert_eq!(report.entries[4].classification, AuditClassification::Managed);

    fs::create_dir_all(env.hot.join("legacy_unmanaged_dir")).unwrap();
    let live = run_audit(&env.ctx, &env.hot, None, 50).unwrap();
    assert!(live.entries.iter().any(|e| {
        e.name == "legacy_unmanaged_dir" && e.classification == AuditClassification::Unmanaged
    }));
    assert!(live
        .entries
        .iter()
        .any(|e| e.name == "work" && e.classification == AuditClassification::Managed));
}

#[test]
fn test_domain_isolation_violation_rejected() {
    let env = TestEnv::new();
    let bad_toml = r#"
schema_version = 1
domain = "work"

[[projects]]
id = "leaked-personal"
domain = "personal"
status = "active"
tier = "hot"
"#;
    fs::write(env.registry.join("work.toml"), bad_toml).unwrap();
    assert!(load_domain_registry(&env.registry, &dom("work")).is_err());

    let doc = run_doctor(&env.ctx).unwrap();
    assert!(doc.error_count() >= 1);
}

#[test]
fn test_gc_cap_evicts_oldest_active_targets() {
    let env = TestEnv::new();
    let older = env.hot.join("cargo-target/older_active");
    let newer = env.hot.join("cargo-target/newer_active");
    fs::create_dir_all(&older).unwrap();
    fs::create_dir_all(&newer).unwrap();
    fs::write(older.join("a.bin"), vec![1u8; 2048]).unwrap();
    fs::write(newer.join("b.bin"), vec![2u8; 2048]).unwrap();
    set_mtime_days_ago(&older.join("a.bin"), 4);
    let _ = std::process::Command::new("touch")
        .args(["-d", "4 days ago"])
        .arg(&older)
        .status();

    let report = run_gc(
        &env.ctx,
        &GcOptions {
            mode: GcMode::CacheOnly,
            max_age_days: Some(7),
            cap_gb: Some(0),
            from_du_file: None,
            exclude_today: false,
            apply: false,
            check_docker: false,
        },
    )
    .unwrap();
    assert_eq!(report.candidates.len(), 2);
    assert_eq!(report.candidates[0].path, older);
    assert!(report.candidates[0].reason.contains("cap"));
}

#[test]
fn test_gc_depth2_branch_targets_du_file_and_exclude_today() {
    let env = TestEnv::new();

    let app_stale = env.hot.join("cargo-target/app-suite/old-branch");
    let app_mid = env.hot.join("cargo-target/app-suite/mid-branch");
    let app_today = env.hot.join("cargo-target/app-suite/active-today");
    let direct_stale = env.hot.join("cargo-target/direct-crate");

    for leaf in [&app_stale, &app_mid, &app_today, &direct_stale] {
        fs::create_dir_all(leaf.join("debug/.fingerprint")).unwrap();
        fs::write(
            leaf.join("CACHEDIR.TAG"),
            b"Signature: 8a477f597d28d172789f06886806bc55",
        )
        .unwrap();
    }

    let backdate = |dir: &Path, days: &str| {
        for sub in [
            dir.join("debug/.fingerprint"),
            dir.join("debug"),
            dir.join("CACHEDIR.TAG"),
            dir.to_path_buf(),
        ] {
            let st = std::process::Command::new("touch")
                .args(["-d", days])
                .arg(&sub)
                .status()
                .unwrap();
            assert!(st.success());
        }
    };
    backdate(&app_stale, "15 days ago");
    backdate(&app_mid, "3 days ago");
    backdate(&direct_stale, "10 days ago");

    let du_file = env._tmp.path().join("gc_du.txt");
    {
        let mut f = File::create(&du_file).unwrap();
        writeln!(f, "19G\t./cargo-target/app-suite/old-branch").unwrap();
        writeln!(f, "150G\t./cargo-target/app-suite/mid-branch").unwrap();
        writeln!(f, "180G\t./cargo-target/app-suite/active-today").unwrap();
        writeln!(f, "25G\t./cargo-target/direct-crate").unwrap();
        writeln!(f, "374G\t./cargo-target").unwrap();
    }

    let dry = run_gc(
        &env.ctx,
        &GcOptions {
            mode: GcMode::CacheOnly,
            max_age_days: Some(7),
            cap_gb: Some(250),
            from_du_file: Some(du_file.clone()),
            exclude_today: true,
            apply: false,
            check_docker: false,
        },
    )
    .unwrap();

    assert!(dry.used_du_file);
    assert!(dry.exclude_today);
    assert_eq!(dry.protected_today_targets, 1);
    assert_eq!(dry.kept_cargo_targets, 1);
    assert_eq!(dry.candidates.len(), 3);
    assert!(dry.candidates.iter().any(|c| c.path == app_stale
        && !c.size_truncated
        && c.estimated_bytes == 19 * 1024 * 1024 * 1024));
    assert!(dry.candidates.iter().any(|c| c.path == direct_stale
        && !c.size_truncated
        && c.estimated_bytes == 25 * 1024 * 1024 * 1024));
    assert!(dry.candidates.iter().any(|c| c.path == app_mid
        && c.reason.contains("cap")
        && c.estimated_bytes == 150 * 1024 * 1024 * 1024));
    assert!(!dry.candidates.iter().any(|c| c.path == app_today));
    assert_eq!(dry.total_reclaimable_bytes, 194 * 1024 * 1024 * 1024);

    let applied = run_gc(
        &env.ctx,
        &GcOptions {
            mode: GcMode::CacheOnly,
            max_age_days: Some(7),
            cap_gb: Some(250),
            from_du_file: Some(du_file),
            exclude_today: true,
            apply: true,
            check_docker: false,
        },
    )
    .unwrap();
    assert!(applied.applied);
    assert!(!app_stale.exists());
    assert!(!app_mid.exists());
    assert!(!direct_stale.exists());
    assert!(app_today.is_dir());
    assert!(env.hot.join("cargo-target/app-suite").is_dir());
}

#[test]
fn test_init_adopt_in_place_and_with_compat_symlink() {
    let env = TestEnv::new();

    let legacy_inplace = env.hot.join("pri-comfy-worker");
    fs::create_dir_all(&legacy_inplace).unwrap();
    fs::write(legacy_inplace.join("start_worker.sh"), b"#!/bin/bash\necho ok\n").unwrap();

    let dry_inplace = run_init(
        &env.ctx,
        &InitOptions {
            domain: dom("personal"),
            project_id: "pri-comfy-worker".to_string(),
            code_repo: None,
            tier: Tier::Hot,
            sensitivity: None,
            archive_target: None,
            notes: Some("adopted in place".to_string()),
            adopt: Some(legacy_inplace.clone()),
            compat_symlink: false,
            apply: false,
        },
    )
    .unwrap();
    assert!(!dry_inplace.applied);
    assert!(dry_inplace.adopt_move.is_none());
    assert!(!legacy_inplace.join("manifest.toml").exists());

    let app_inplace = run_init(
        &env.ctx,
        &InitOptions {
            domain: dom("personal"),
            project_id: "pri-comfy-worker".to_string(),
            code_repo: None,
            tier: Tier::Hot,
            sensitivity: None,
            archive_target: None,
            notes: Some("adopted in place".to_string()),
            adopt: Some(legacy_inplace.clone()),
            compat_symlink: false,
            apply: true,
        },
    )
    .unwrap();
    assert!(app_inplace.applied);
    assert!(legacy_inplace.join("manifest.toml").is_file());
    assert_eq!(
        fs::read(legacy_inplace.join("start_worker.sh")).unwrap(),
        b"#!/bin/bash\necho ok\n"
    );

    let legacy_reloc = env.hot.join("pri-avatar");
    fs::create_dir_all(&legacy_reloc).unwrap();
    fs::write(legacy_reloc.join("existing_data.bin"), b"precious-avatar-bytes").unwrap();
    let code_repo = env._tmp.path().join("avatar-code");
    fs::create_dir_all(&code_repo).unwrap();

    let dry_reloc = run_init(
        &env.ctx,
        &InitOptions {
            domain: dom("personal"),
            project_id: "01_avatar".to_string(),
            code_repo: Some(code_repo.clone()),
            tier: Tier::Hot,
            sensitivity: None,
            archive_target: None,
            notes: None,
            adopt: Some(legacy_reloc.clone()),
            compat_symlink: true,
            apply: false,
        },
    )
    .unwrap();
    assert!(!dry_reloc.applied);
    assert!(dry_reloc.adopt_move.is_some());
    assert!(legacy_reloc.is_dir() && !legacy_reloc.is_symlink());
    assert!(!env.hot.join("work/personal/01_avatar").exists());

    let app_reloc = run_init(
        &env.ctx,
        &InitOptions {
            domain: dom("personal"),
            project_id: "01_avatar".to_string(),
            code_repo: Some(code_repo.clone()),
            tier: Tier::Hot,
            sensitivity: None,
            archive_target: None,
            notes: None,
            adopt: Some(legacy_reloc.clone()),
            compat_symlink: true,
            apply: true,
        },
    )
    .unwrap();
    assert!(app_reloc.applied);

    let new_root = env.hot.join("work/personal/01_avatar");
    assert!(new_root.is_dir());
    assert!(new_root.join("manifest.toml").is_file());
    assert_eq!(
        fs::read(new_root.join("existing_data.bin")).unwrap(),
        b"precious-avatar-bytes"
    );
    assert!(legacy_reloc.is_symlink());
    assert_eq!(fs::read_link(&legacy_reloc).unwrap(), new_root);
    assert_eq!(
        fs::read(legacy_reloc.join("existing_data.bin")).unwrap(),
        b"precious-avatar-bytes"
    );
    assert!(code_repo.join(".cache/data-hot").is_symlink());

    let reg = load_domain_registry(&env.registry, &dom("personal")).unwrap();
    let entry = reg.projects.iter().find(|p| p.id == "01_avatar").unwrap();
    assert_eq!(
        entry.compat_symlink.as_deref(),
        Some(legacy_reloc.to_string_lossy().as_ref())
    );

    let doc_ok = run_doctor(&env.ctx).unwrap();
    assert_eq!(doc_ok.error_count(), 0, "findings: {:?}", doc_ok.findings);

    #[cfg(unix)]
    {
        fs::remove_file(&legacy_reloc).unwrap();
        std::os::unix::fs::symlink(env._tmp.path().join("missing-target"), &legacy_reloc).unwrap();
        let doc_bad = run_doctor(&env.ctx).unwrap();
        assert!(doc_bad
            .findings
            .iter()
            .any(|f| f.category == "compat_symlink"));
    }
}

#[cfg(unix)]
#[test]
fn test_doctor_env_symlinks_and_shared_models_symlink() {
    let env = TestEnv::new();

    let real_models = env.hot.join("models");
    fs::create_dir_all(&real_models).unwrap();
    fs::remove_dir(env.hot.join("shared/models")).unwrap();
    std::os::unix::fs::symlink(&real_models, env.hot.join("shared/models")).unwrap();

    let uv_env = env.warm.join("uv_env");
    fs::create_dir_all(&uv_env).unwrap();
    let hot_comfy = env.hot.join("shared/envs/comfyui");
    let warm_comfy = env.warm.join("shared/envs/comfyui");
    fs::create_dir_all(&hot_comfy).unwrap();
    fs::create_dir_all(&warm_comfy).unwrap();
    std::os::unix::fs::symlink(&hot_comfy, uv_env.join("comfyui")).unwrap();

    let doc_clean = run_doctor(&env.ctx).unwrap();
    assert_eq!(
        doc_clean.error_count(),
        0,
        "unexpected errors: {:?}",
        doc_clean.findings
    );
    assert_eq!(
        doc_clean.warn_count(),
        0,
        "unexpected warnings: {:?}",
        doc_clean.findings
    );

    let hot_cosy = env.hot.join("shared/envs/cosyvoice3");
    fs::create_dir_all(&hot_cosy).unwrap();
    std::os::unix::fs::symlink(&hot_cosy, uv_env.join("cosyvoice3")).unwrap();
    let doc_nobackup = run_doctor(&env.ctx).unwrap();
    assert_eq!(doc_nobackup.error_count(), 0);
    assert!(doc_nobackup
        .findings
        .iter()
        .any(|f| f.category == "env_backup" && f.message.contains("cosyvoice3")));

    std::os::unix::fs::symlink(
        env.hot.join("shared/envs/does-not-exist"),
        uv_env.join("broken_env"),
    )
    .unwrap();
    fs::remove_file(env.hot.join("shared/models")).unwrap();
    std::os::unix::fs::symlink(
        env.hot.join("missing-models-dir"),
        env.hot.join("shared/models"),
    )
    .unwrap();

    let doc_broken = run_doctor(&env.ctx).unwrap();
    assert!(doc_broken.error_count() >= 2);
    assert!(doc_broken
        .findings
        .iter()
        .any(|f| f.category == "env_symlink" && f.message.contains("broken_env")));
    assert!(doc_broken
        .findings
        .iter()
        .any(|f| f.category == "managed_root" && f.message.contains("shared/models")));
}

#[test]
fn test_doctor_v2_root_exceptions_archive_slot_and_legacy_layout() {
    let env = TestEnv::new();

    fs::remove_dir_all(env.hot.join("cache/cargo-target")).unwrap();
    fs::remove_dir_all(env.hot.join("cache/docker")).unwrap();
    fs::create_dir_all(env.hot.join("docker_data")).unwrap();

    let lico_dir = env.warm.join("work/personal/17_lico");
    fs::create_dir_all(lico_dir.join("archive")).unwrap();
    let lico_manifest = format!(
        r#"schema_version = 1
id = "17_lico"
domain = "personal"
status = "active"
tier = "warm"
warm_path = "{}"
sensitivity = "restricted"
archive_slot = "archive"
permissions = "0700"
permanent_retention = true
auto_delete = false
retention_cap = "none"
external_upload = false
dataset_refs = []
archive_target = "none"
created_at = "2026-12-30T03:58:00+09:00"
updated_at = "2026-12-30T03:58:00+09:00"
notes = "Live transcript archive slot exception"
"#,
        lico_dir.display()
    );
    fs::write(lico_dir.join("manifest.toml"), lico_manifest).unwrap();

    let legacy_dir = env.warm.join("work/work/legacy_store");
    fs::create_dir_all(legacy_dir.join("projects")).unwrap();
    let legacy_manifest = format!(
        r#"schema_version = 1
id = "legacy_store"
domain = "work"
status = "active"
tier = "warm"
warm_path = "{}"
sensitivity = "restricted"
layout = "legacy"
permissions = "0700"
dataset_refs = []
archive_target = "archive-host:/srv/cold"
created_at = "2026-12-30T06:00:00+09:00"
updated_at = "2026-12-30T06:00:00+09:00"
notes = "Migrated legacy layout"
"#,
        legacy_dir.display()
    );
    fs::write(legacy_dir.join("manifest.toml"), legacy_manifest).unwrap();

    let synced = run_sync(&env.ctx, true).unwrap();
    assert_eq!(synced.actions.len(), 2);

    let p_reg = load_domain_registry(&env.registry, &dom("personal")).unwrap();
    let lico_entry = p_reg.projects.iter().find(|p| p.id == "17_lico").unwrap();
    assert_eq!(lico_entry.sensitivity, Some(sens("restricted")));
    assert_eq!(lico_entry.archive_slot.as_deref(), Some("archive"));
    assert_eq!(lico_entry.permanent_retention, Some(true));
    assert_eq!(lico_entry.auto_delete, Some(false));
    assert_eq!(lico_entry.external_upload, Some(false));

    let doc = run_doctor(&env.ctx).unwrap();
    assert_eq!(doc.error_count(), 0, "errors: {:?}", doc.findings);
    assert_eq!(doc.warn_count(), 0, "warnings: {:?}", doc.findings);

    let resync = run_sync(&env.ctx, false).unwrap();
    assert!(
        resync.actions.is_empty(),
        "unexpected drift after sync: {:?}",
        resync.actions
    );
}

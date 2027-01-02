use dcue::commands::doctor::Severity;
use dcue::commands::third_party::{
    collect_third_party_doctor_findings, load_third_party_registry,
    print_third_party_audit_report, print_third_party_list_result,
    print_third_party_promote_report, print_third_party_scan_report, run_third_party_audit,
    run_third_party_audit_cached, run_third_party_list, run_third_party_promote,
    run_third_party_scan, third_party_json_path,
    ThirdPartyAuditSeverity, ThirdPartyKind, ThirdPartyLifecycle, ThirdPartyListFilter,
    ThirdPartyPromoteOptions, ThirdPartyScanOptions, THIRD_PARTY_SCHEMA_VERSION,
};
use dcue::registry::{save_domain_registry, RuntimeContext};
use dcue::schema::{
    CodeTreeSpec, Domain, DomainRegistry, PolicyConfig, ProjectEntry, ProjectStatus,
    RestrictedDatasetDirSpec, Sensitivity, Tier,
};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

#[cfg(unix)]
fn make_symlink(target: &Path, link: &Path) {
    dcue::fs_utils::create_path_symlink(target, link).expect("create unix symlink");
}

#[cfg(windows)]
fn make_symlink(target: &Path, link: &Path) {
    if target.exists() {
        dcue::fs_utils::create_path_symlink(target, link).expect("create windows dir link");
    } else {
        // Unprivileged Windows supports NTFS Directory Junctions (`mklink /J`); to simulate a
        // broken link cleanly without SeCreateSymbolicLinkPrivilege, create a temporary target,
        // link it via junction, then remove the target.
        fs::create_dir_all(target).expect("create temporary target for broken junction");
        dcue::fs_utils::create_path_symlink(target, link).expect("create windows junction");
        let _ = fs::remove_dir(target);
    }
}

struct ThirdPartyTestEnv {
    _tmp: TempDir,
    warm: PathBuf,
    hot: PathBuf,
    ctx: RuntimeContext,
    proj_alpha: PathBuf,
    proj_beta: PathBuf,
    central_repo: PathBuf,
}

impl ThirdPartyTestEnv {
    fn new() -> Self {
        let tmp = tempfile::Builder::new()
            .prefix("dcue-tp-test-")
            .tempdir()
            .expect("create tempdir");
        let warm = tmp.path().join("warm");
        let hot = tmp.path().join("hot");
        let registry = warm.join("shared/registry");

        let proj_alpha = warm.join("code/acme/projects/alpha_app");
        let proj_beta = warm.join("code/personal/projects/beta_app");
        let restricted_dir = warm.join("shared/datasets/restricted/sensitive_pack");
        let central_repo = warm.join("repos/3d-avatar/acme__mesh-engine");

        for dir in [
            &registry,
            &hot,
            &proj_alpha,
            &proj_beta,
            &restricted_dir,
            &central_repo,
        ] {
            fs::create_dir_all(dir).unwrap();
        }

        // 1. Central repo + repos/INDEX.tsv
        write_fake_git_dir(
            &central_repo,
            "https://github.com/acme/mesh-engine.git",
            "111122223333444455556666777788889999aaaa",
        );
        fs::write(
            central_repo.join("README.md"),
            "# Mesh Engine\n\nHigh-speed procedural mesh builder.\n",
        )
        .unwrap();

        fs::write(
            warm.join("repos/INDEX.tsv"),
            format!(
                "key\ttopic\tscope\tname\turl\tpath\thead\tadded\tdepth\tstatus\trefs\n\
                 github.com/acme/mesh-engine\t3d-avatar\tpersonal\tacme__mesh-engine\thttps://github.com/acme/mesh-engine\t{}\t11112222\t2026-12-30\tshallow\tadopted\t{}\n",
                central_repo.display(),
                proj_alpha.display()
            ),
        )
        .unwrap();

        // 2. Categorized src/third_party/{codes,apps,concepts,papers,youtubes} in proj_alpha
        let alpha_tp = proj_alpha.join("src/third_party");
        for bucket in ["codes", "apps", "concepts", "papers", "youtubes"] {
            fs::create_dir_all(alpha_tp.join(bucket)).unwrap();
        }

        // INVENTORY.md table inside alpha_tp
        fs::write(
            alpha_tp.join("INVENTORY.md"),
            "| Name | URL | Status | Notes | Tags |\n\
             |---|---|---|---|---|\n\
             | shader-notes.md | https://example.com/shaders | study | PBR lighting reference | graphics, pbr |\n\
             | vision_paper.pdf | https://arxiv.org/abs/2501.00001 | study | Key CV paper | cv |\n\
             | render-talk | https://youtube.com/watch?v=demo123 | eval | SIGGRAPH walkthrough | talk |\n",
        )
        .unwrap();

        // 2a. Valid symlink into central repos/ under codes/
        make_symlink(&central_repo, &alpha_tp.join("codes/mesh-engine"));

        // 2b. Broken symlink under codes/
        let missing_target = warm.join("repos/tools/missing__ghost-repo");
        make_symlink(&missing_target, &alpha_tp.join("codes/ghost-repo"));

        // 2c. Untracked local .git clone under codes/
        let local_clone = alpha_tp.join("codes/local-git-tool");
        fs::create_dir_all(&local_clone).unwrap();
        write_fake_git_dir(
            &local_clone,
            "https://github.com/example/local-git-tool.git",
            "abcdef0123456789abcdef0123456789abcdef01",
        );
        fs::write(
            local_clone.join("README.md"),
            "# Local Git Tool\n\nLocal untracked clone.\n",
        )
        .unwrap();

        // 2d. Duplicate vendored copy #1 under codes/
        let dup1 = alpha_tp.join("codes/shared-math");
        fs::create_dir_all(dup1.join("src")).unwrap();
        fs::write(dup1.join("Cargo.toml"), "[package]\nname = \"shared-math\"\n").unwrap();
        fs::write(dup1.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n")
            .unwrap();

        // 2e. Prebuilt app under apps/
        let app_dir = alpha_tp.join("apps/mini-viewer");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("mini-viewer.AppImage"), b"\x7fELF\x02\x01\x01\x00").unwrap();

        // 2f. Concept doc under concepts/ (with middle dot U+00B7 to verify sanitization)
        fs::write(
            alpha_tp.join("concepts/shader-notes.md"),
            "# Physically Based Shading\n\nMicrofacet BRDF \u{00B7} energy conservation notes for realtime shaders.\n",
        )
        .unwrap();

        // 2g. Paper PDF under papers/
        fs::write(alpha_tp.join("papers/vision_paper.pdf"), b"%PDF-1.4\n").unwrap();

        // 2h. Video note directory under youtubes/
        let yt_dir = alpha_tp.join("youtubes/render-talk");
        fs::create_dir_all(&yt_dir).unwrap();
        fs::write(
            yt_dir.join("notes.md"),
            "# Render Talk\n\nFrame graph architecture breakdown.\n",
        )
        .unwrap();

        // 2i. Misplaced .gguf model weight inside alpha_tp
        fs::write(alpha_tp.join("tiny-model-q4.gguf"), b"GGUF\x03\x00\x00\x00").unwrap();

        // 3. Second project proj_beta with duplicate vendored copy #2 + flat third_party layout
        let beta_tp = proj_beta.join("third_party");
        let dup2 = beta_tp.join("shared-math");
        fs::create_dir_all(dup2.join("src")).unwrap();
        fs::write(dup2.join("Cargo.toml"), "[package]\nname = \"shared-math\"\n").unwrap();
        fs::write(dup2.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n")
            .unwrap();

        // Also link the SAME central repo in proj_beta to verify two symlinks to one central repo are NOT duplicates!
        make_symlink(&central_repo, &beta_tp.join("mesh-engine"));

        // 4. Restricted directory with a third_party trap that MUST NEVER be scanned
        let restricted_tp = restricted_dir.join("third_party/secret-doc.md");
        fs::create_dir_all(restricted_tp.parent().unwrap()).unwrap();
        fs::write(&restricted_tp, "# SECRET_SHOULD_NEVER_APPEAR\n").unwrap();

        // 5. Policy & Domain Registry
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
                category: "projects".to_string(),
                single_entry: false,
                name: None,
            },
            CodeTreeSpec {
                path: "code/personal/projects".to_string(),
                domain: "personal".to_string(),
                category: "projects".to_string(),
                single_entry: false,
                name: None,
            },
        ];
        policy.catalog.restricted_dataset_dirs = vec![RestrictedDatasetDirSpec {
            path: "shared/datasets/restricted".to_string(),
            domain: "acme".to_string(),
            category: "restricted".to_string(),
            tags: vec![],
            summary: None,
        }];

        // Also register a restricted project in acme.toml to ensure restricted sensitivity is skipped
        let restricted_proj_dir = warm.join("work/acme/secret_proj");
        fs::create_dir_all(restricted_proj_dir.join("third_party")).unwrap();
        fs::write(
            restricted_proj_dir.join("third_party/confidential_note.md"),
            "# CONFIDENTIAL_SKIP_ME\n",
        )
        .unwrap();

        let acme_dom = Domain::parse("acme").unwrap();
        let mut acme_reg = DomainRegistry::new(acme_dom.clone());
        acme_reg.projects.push(ProjectEntry {
            id: "secret_proj".to_string(),
            domain: acme_dom,
            status: ProjectStatus::Active,
            tier: Tier::Warm,
            hot_path: None,
            warm_path: Some(restricted_proj_dir.to_string_lossy().to_string()),
            code_repo: None,
            compat_symlink: None,
            dataset_refs: vec![],
            archive_target: None,
            sensitivity: Some(Sensitivity::parse("restricted").unwrap()),
            layout: None,
            archive_slot: None,
            permissions: None,
            permanent_retention: None,
            auto_delete: None,
            retention_cap: None,
            external_upload: None,
            created_at: "2026-12-30T00:00:00Z".to_string(),
            updated_at: "2026-12-30T00:00:00Z".to_string(),
            notes: None,
        });
        save_domain_registry(&registry, &acme_reg).unwrap();

        let ctx = RuntimeContext {
            registry_dir: registry,
            hot_root: hot.clone(),
            warm_root: warm.clone(),
            policy,
            user_cfg: None,
            jobs: 2,
        };

        Self {
            _tmp: tmp,
            warm,
            hot,
            ctx,
            proj_alpha,
            proj_beta,
            central_repo,
        }
    }
}

fn write_fake_git_dir(repo_dir: &Path, origin_url: &str, head_sha: &str) {
    let git_dir = repo_dir.join(".git");
    fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        git_dir.join("refs/heads/main"),
        format!("{}\n", head_sha),
    )
    .unwrap();
    fs::write(
        git_dir.join("config"),
        format!(
            "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = {}\n",
            origin_url
        ),
    )
    .unwrap();
}

#[test]
fn test_scan_classification_inventory_repos_link_and_persistence() {
    let env = ThirdPartyTestEnv::new();
    let json_path = third_party_json_path(&env.ctx);
    assert!(!json_path.exists());

    // 1. Dry-run scan must NOT write third_party.json
    let dry = run_third_party_scan(&env.ctx, &ThirdPartyScanOptions { apply: false }).unwrap();
    assert!(!dry.applied);
    assert!(!json_path.exists());
    assert_eq!(dry.registry.schema_version, THIRD_PARTY_SCHEMA_VERSION);

    // 2. Apply scan persists third_party.json atomically and reloads identically
    let applied = run_third_party_scan(&env.ctx, &ThirdPartyScanOptions { apply: true }).unwrap();
    assert!(applied.applied);
    assert!(json_path.is_file());

    let reloaded = load_third_party_registry(&env.ctx)
        .unwrap()
        .expect("reloaded third_party.json");
    assert_eq!(reloaded, applied.registry);

    let entries = &reloaded.entries;

    // Restricted files must never appear
    assert!(
        !entries
            .iter()
            .any(|e| e.name.contains("secret") || e.name.contains("confidential")),
        "restricted entries leaked into third_party scan: {:?}",
        entries
    );

    // Check categorized classifications
    let mesh_alpha = entries
        .iter()
        .find(|e| e.name == "mesh-engine" && e.domain == "acme")
        .expect("mesh-engine in alpha");
    assert_eq!(mesh_alpha.kind, ThirdPartyKind::GitRepo);
    assert!(mesh_alpha.is_symlink);
    assert!(!mesh_alpha.symlink_broken);
    assert_eq!(
        mesh_alpha.git_origin_url.as_deref(),
        Some("https://github.com/acme/mesh-engine.git")
    );
    assert_eq!(
        mesh_alpha.git_head.as_deref(),
        Some("111122223333444455556666777788889999aaaa")
    );
    assert_eq!(mesh_alpha.lifecycle_status, ThirdPartyLifecycle::Adopted);
    assert!(mesh_alpha.duplicate_group.is_none());
    assert!(mesh_alpha
        .used_by
        .iter()
        .any(|u| u.contains("alpha_app")));

    // Second symlink to same central repo in beta is also NOT a duplicate
    let mesh_beta = entries
        .iter()
        .find(|e| e.name == "mesh-engine" && e.domain == "personal")
        .expect("mesh-engine in beta");
    assert_eq!(mesh_beta.kind, ThirdPartyKind::GitRepo);
    assert!(mesh_beta.is_symlink);
    assert!(mesh_beta.duplicate_group.is_none());

    // Broken symlink detected
    let ghost = entries
        .iter()
        .find(|e| e.name == "ghost-repo")
        .expect("ghost-repo broken symlink");
    assert!(ghost.is_symlink);
    assert!(ghost.symlink_broken);
    assert_eq!(ghost.kind, ThirdPartyKind::GitRepo);

    // Untracked local .git clone
    let local_git = entries
        .iter()
        .find(|e| e.name == "local-git-tool")
        .expect("local-git-tool");
    assert_eq!(local_git.kind, ThirdPartyKind::GitRepo);
    assert!(!local_git.is_symlink);
    assert_eq!(local_git.lifecycle_status, ThirdPartyLifecycle::Untracked);
    assert_eq!(
        local_git.git_origin_url.as_deref(),
        Some("https://github.com/example/local-git-tool.git")
    );
    assert_eq!(
        local_git.git_head.as_deref(),
        Some("abcdef0123456789abcdef0123456789abcdef01")
    );

    // Duplicate vendored source across alpha and beta
    let shared_maths: Vec<_> = entries
        .iter()
        .filter(|e| e.name == "shared-math")
        .collect();
    assert_eq!(shared_maths.len(), 2);
    for sm in &shared_maths {
        assert_eq!(sm.kind, ThirdPartyKind::VendoredSource);
        assert!(!sm.is_symlink);
        assert_eq!(sm.duplicate_group.as_deref(), Some("code:shared-math"));
    }
    assert_eq!(reloaded.counts.duplicate_groups, 1);

    // Prebuilt app
    let app = entries
        .iter()
        .find(|e| e.name == "mini-viewer")
        .expect("mini-viewer");
    assert_eq!(app.kind, ThirdPartyKind::PrebuiltApp);
    assert_eq!(app.category, "apps");

    // Concept doc with summary extraction + U+00B7 sanitization + INVENTORY.md status
    let concept = entries
        .iter()
        .find(|e| e.name == "shader-notes.md")
        .expect("shader-notes.md");
    assert_eq!(concept.kind, ThirdPartyKind::ConceptDoc);
    assert_eq!(concept.lifecycle_status, ThirdPartyLifecycle::Study);
    assert!(concept.summary.contains("Physically Based Shading"));
    assert!(concept.summary.contains("Microfacet BRDF / energy conservation"));
    assert!(!concept.summary.contains('\u{00B7}'));
    assert!(concept.tags.contains(&"graphics".to_string()));
    assert!(concept.tags.contains(&"inventory".to_string()));

    // Paper
    let paper = entries
        .iter()
        .find(|e| e.name == "vision_paper.pdf")
        .expect("vision_paper.pdf");
    assert_eq!(paper.kind, ThirdPartyKind::Paper);
    assert_eq!(paper.lifecycle_status, ThirdPartyLifecycle::Study);
    assert_eq!(paper.summary, "Key CV paper");

    // Video note
    let video = entries
        .iter()
        .find(|e| e.name == "render-talk")
        .expect("render-talk");
    assert_eq!(video.kind, ThirdPartyKind::VideoNote);
    assert_eq!(video.lifecycle_status, ThirdPartyLifecycle::Eval);

    // Misplaced model weight
    let weight = entries
        .iter()
        .find(|e| e.name == "tiny-model-q4.gguf")
        .expect("tiny-model-q4.gguf");
    assert_eq!(weight.kind, ThirdPartyKind::ModelOrDataset);

    // Sanity check counts
    assert_eq!(reloaded.counts.total, entries.len());
    assert!(reloaded.counts.symlinked >= 3);
    assert!(reloaded.counts.untracked_local >= 3);
    assert_eq!(reloaded.counts.model_or_dataset, 1);
    assert_eq!(reloaded.counts.concept_doc, 1);
    assert_eq!(reloaded.counts.paper, 1);
    assert_eq!(reloaded.counts.video_note, 1);
    assert_eq!(reloaded.counts.prebuilt_app, 1);
}

#[test]
fn test_list_filters_live_and_cached() {
    let env = ThirdPartyTestEnv::new();

    // Live scan before third_party.json exists
    let live = run_third_party_list(
        &env.ctx,
        &ThirdPartyListFilter {
            duplicates_only: true,
            ..ThirdPartyListFilter::default()
        },
    )
    .unwrap();
    assert!(!live.loaded_from_cache);
    assert_eq!(live.matches.len(), 2);
    assert!(live.matches.iter().all(|e| e.name == "shared-math"));

    // Persist third_party.json, then test cached filtering
    run_third_party_scan(&env.ctx, &ThirdPartyScanOptions { apply: true }).unwrap();

    let by_kind = run_third_party_list(
        &env.ctx,
        &ThirdPartyListFilter {
            kind: Some(ThirdPartyKind::ConceptDoc),
            ..ThirdPartyListFilter::default()
        },
    )
    .unwrap();
    assert!(by_kind.loaded_from_cache);
    assert_eq!(by_kind.matches.len(), 1);
    assert_eq!(by_kind.matches[0].name, "shader-notes.md");

    let by_status = run_third_party_list(
        &env.ctx,
        &ThirdPartyListFilter {
            status: Some(ThirdPartyLifecycle::Study),
            ..ThirdPartyListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(by_status.matches.len(), 2);

    let by_domain_and_query = run_third_party_list(
        &env.ctx,
        &ThirdPartyListFilter {
            domain: Some("personal".to_string()),
            query: Some("math".to_string()),
            limit: Some(1),
            ..ThirdPartyListFilter::default()
        },
    )
    .unwrap();
    assert_eq!(by_domain_and_query.matches.len(), 1);
    assert_eq!(by_domain_and_query.matches[0].domain, "personal");
    assert_eq!(by_domain_and_query.matches[0].name, "shared-math");
}

#[test]
fn test_audit_and_doctor_findings() {
    let env = ThirdPartyTestEnv::new();
    let audit = run_third_party_audit(&env.ctx).unwrap();

    assert_eq!(audit.error_count, 1, "expected 1 broken symlink error");
    assert!(audit.warn_count >= 5, "expected multiple hygiene warnings");

    assert!(audit
        .findings
        .iter()
        .any(|f| f.severity == ThirdPartyAuditSeverity::Error && f.code == "broken_symlink"));
    assert!(audit
        .findings
        .iter()
        .any(|f| f.severity == ThirdPartyAuditSeverity::Warn && f.code == "untracked_local"));
    assert!(audit
        .findings
        .iter()
        .any(|f| f.severity == ThirdPartyAuditSeverity::Warn && f.code == "duplicate_copy"));
    assert!(audit.findings.iter().any(|f| {
        f.severity == ThirdPartyAuditSeverity::Warn && f.code == "misplaced_model_or_dataset"
    }));
    assert!(audit
        .findings
        .iter()
        .any(|f| f.severity == ThirdPartyAuditSeverity::Warn && f.code == "missing_metadata"));

    // Doctor helper mirrors audit findings cleanly
    let doc_findings = collect_third_party_doctor_findings(&env.ctx).unwrap();
    assert_eq!(doc_findings.len(), audit.findings.len());
    assert_eq!(
        doc_findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .count(),
        1
    );
    assert!(doc_findings
        .iter()
        .any(|f| f.category == "third_party.broken_symlink"));
    assert!(doc_findings
        .iter()
        .any(|f| f.category == "third_party.duplicate_copy"));
}

#[test]
fn test_promote_dry_run_and_apply_with_centralization_plan() {
    let env = ThirdPartyTestEnv::new();
    let json_path = third_party_json_path(&env.ctx);

    // 1. Dry-run promote of untracked local git repo does NOT write registry or delete files
    let local_git_path = env.proj_alpha.join("src/third_party/codes/local-git-tool");
    let dry = run_third_party_promote(
        &env.ctx,
        &ThirdPartyPromoteOptions {
            target: "local-git-tool".to_string(),
            status: Some(ThirdPartyLifecycle::CherryPick),
            category: Some("tools".to_string()),
            summary: Some("Pinned utility for shader conversion".to_string()),
            tags: vec!["promoted".to_string(), "shader".to_string()],
            topic: Some("tools".to_string()),
            scope: Some("acme".to_string()),
            apply: false,
        },
    )
    .unwrap();

    assert!(!dry.applied);
    assert!(!json_path.exists());
    assert!(local_git_path.is_dir(), "promote must never delete local files");
    assert_eq!(dry.previous_status, ThirdPartyLifecycle::Untracked);
    assert_eq!(dry.entry.lifecycle_status, ThirdPartyLifecycle::CherryPick);
    assert_eq!(dry.entry.category, "tools");
    assert!(!dry.already_centralized);
    assert!(
        dry.recommended_commands
            .iter()
            .any(|c| c.contains("dcue repo add tools https://github.com/example/local-git-tool.git")
                && c.contains("--scope acme")
                && c.contains("--status cherry-pick")),
        "expected dcue repo add migration plan, got: {:?}",
        dry.recommended_commands
    );

    // 2. Apply promote persists to third_party.json and survives subsequent re-scan
    let applied = run_third_party_promote(
        &env.ctx,
        &ThirdPartyPromoteOptions {
            target: local_git_path.to_string_lossy().to_string(),
            status: Some(ThirdPartyLifecycle::CherryPick),
            category: Some("tools".to_string()),
            summary: Some("Pinned utility for shader conversion".to_string()),
            tags: vec!["promoted".to_string()],
            topic: Some("tools".to_string()),
            scope: Some("acme".to_string()),
            apply: true,
        },
    )
    .unwrap();

    assert!(applied.applied);
    assert!(json_path.is_file());
    assert!(local_git_path.is_dir());

    let loaded = load_third_party_registry(&env.ctx).unwrap().unwrap();
    let persisted = loaded
        .entries
        .iter()
        .find(|e| e.name == "local-git-tool")
        .unwrap();
    assert_eq!(persisted.lifecycle_status, ThirdPartyLifecycle::CherryPick);
    assert_eq!(persisted.summary, "Pinned utility for shader conversion");
    assert!(persisted.tags.contains(&"promoted".to_string()));

    // Subsequent scan preserves promoted lifecycle status
    let rescan = run_third_party_scan(&env.ctx, &ThirdPartyScanOptions { apply: true }).unwrap();
    let after_rescan = rescan
        .registry
        .entries
        .iter()
        .find(|e| e.name == "local-git-tool")
        .unwrap();
    assert_eq!(
        after_rescan.lifecycle_status,
        ThirdPartyLifecycle::CherryPick
    );
    assert!(after_rescan.tags.contains(&"promoted".to_string()));

    // 3. Ambiguous name (shared-math exists in both alpha and beta) returns actionable error
    let ambig = run_third_party_promote(
        &env.ctx,
        &ThirdPartyPromoteOptions {
            target: "shared-math".to_string(),
            apply: false,
            ..ThirdPartyPromoteOptions::default()
        },
    );
    assert!(ambig.is_err());
    assert!(ambig.unwrap_err().to_string().contains("ambiguous"));

    // 4. Already centralized symlink reports already_centralized = true with zero repo add commands
    let mesh_alpha_path = env.proj_alpha.join("src/third_party/codes/mesh-engine");
    let centralized = run_third_party_promote(
        &env.ctx,
        &ThirdPartyPromoteOptions {
            target: mesh_alpha_path.to_string_lossy().to_string(),
            status: Some(ThirdPartyLifecycle::Adopted),
            apply: false,
            ..ThirdPartyPromoteOptions::default()
        },
    )
    .unwrap();
    assert!(centralized.already_centralized);
    assert!(centralized.recommended_commands.is_empty());
    assert!(env.central_repo.is_dir());
    assert!(env.proj_beta.is_dir());
    assert!(env.warm.is_dir());
    assert!(env.hot.is_dir());
}

#[test]
fn test_json_contract_symlink_loop_safety_and_git_worktree_file() {
    let env = ThirdPartyTestEnv::new();

    // Add a symlink loop inside proj_beta/third_party to verify bounded non-looping scan
    let loop_dir = env.proj_beta.join("third_party/loop-holder");
    fs::create_dir_all(&loop_dir).unwrap();
    make_symlink(&env.proj_beta.join("third_party"), &loop_dir.join("self_loop"));

    // Add a git worktree-style `.git` file pointing to an external gitdir with packed-refs
    let wt_repo = env.proj_beta.join("third_party/worktree-lib");
    let backing_git = env.warm.join("backing_gitdir");
    fs::create_dir_all(&wt_repo).unwrap();
    fs::create_dir_all(&backing_git).unwrap();
    fs::write(
        wt_repo.join(".git"),
        format!("gitdir: {}\n", backing_git.display()),
    )
    .unwrap();
    fs::write(backing_git.join("HEAD"), "ref: refs/heads/dev\n").unwrap();
    fs::write(
        backing_git.join("packed-refs"),
        "# pack-refs with: peeled\nfedcba9876543210fedcba9876543210fedcba98 refs/heads/dev\n",
    )
    .unwrap();
    fs::write(
        backing_git.join("config"),
        "[remote \"origin\"]\n\turl = git@github.com:example/worktree-lib.git\n",
    )
    .unwrap();

    let scan = run_third_party_scan(&env.ctx, &ThirdPartyScanOptions { apply: true }).unwrap();
    let wt_entry = scan
        .registry
        .entries
        .iter()
        .find(|e| e.name == "worktree-lib")
        .expect("worktree-lib discovered");
    assert_eq!(wt_entry.kind, ThirdPartyKind::GitRepo);
    assert_eq!(
        wt_entry.git_origin_url.as_deref(),
        Some("git@github.com:example/worktree-lib.git")
    );
    assert_eq!(
        wt_entry.git_head.as_deref(),
        Some("fedcba9876543210fedcba9876543210fedcba98")
    );

    // Verify exact JSON field names expected by Milestone 1 (index.rs) & Milestone 3 (broker.rs)
    let raw = fs::read_to_string(third_party_json_path(&env.ctx)).unwrap();
    let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(val["schema_version"], 1);
    assert!(val["generated_at"].is_string());
    assert!(val["counts"]["total"].is_u64());
    assert!(val["counts"]["duplicate_groups"].is_u64());
    let first = &val["entries"][0];
    for key in [
        "id",
        "name",
        "kind",
        "domain",
        "category",
        "path",
        "is_symlink",
        "symlink_target",
        "symlink_broken",
        "git_origin_url",
        "git_head",
        "lifecycle_status",
        "used_by",
        "duplicate_group",
        "summary",
        "tags",
    ] {
        assert!(
            first.get(key).is_some(),
            "missing required JSON key '{}' in third_party.json entry",
            key
        );
    }

    // Exercise all 4 exported printers in both human-readable and JSON modes
    let list_res = run_third_party_list(&env.ctx, &ThirdPartyListFilter::default()).unwrap();
    let audit_res = run_third_party_audit(&env.ctx).unwrap();
    let promote_res = run_third_party_promote(
        &env.ctx,
        &ThirdPartyPromoteOptions {
            target: "local-git-tool".to_string(),
            apply: false,
            ..ThirdPartyPromoteOptions::default()
        },
    )
    .unwrap();
    for json_mode in [false, true] {
        print_third_party_scan_report(&scan, json_mode).unwrap();
        print_third_party_list_result(&list_res, json_mode).unwrap();
        print_third_party_audit_report(&audit_res, json_mode).unwrap();
        print_third_party_promote_report(&promote_res, json_mode).unwrap();
    }
}

#[test]
fn test_doctor_findings_uses_cached_third_party_json() {
    let env = ThirdPartyTestEnv::new();

    // Persist third_party.json snapshot (1 broken symlink error initially)
    let scan = run_third_party_scan(&env.ctx, &ThirdPartyScanOptions { apply: true }).unwrap();
    assert_eq!(scan.registry.counts.symlinked, 3);

    // Add a new broken symlink after third_party.json was written
    let late_missing = env.warm.join("repos/tools/missing__late-ghost");
    let late_link = env.proj_alpha.join("src/third_party/codes/late-ghost");
    make_symlink(&late_missing, &late_link);

    // Fast cached audit / doctor helper reads third_party.json without re-walking disk
    let cached_audit = run_third_party_audit_cached(&env.ctx).unwrap();
    assert_eq!(
        cached_audit.error_count, 1,
        "cached audit must reuse third_party.json without re-scanning new disk entries"
    );
    let doc_findings = collect_third_party_doctor_findings(&env.ctx).unwrap();
    assert_eq!(
        doc_findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .count(),
        1,
        "doctor findings must mirror cached third_party.json"
    );

    // Explicit live audit still walks disk and catches the newly added broken symlink
    let live_audit = run_third_party_audit(&env.ctx).unwrap();
    assert_eq!(
        live_audit.error_count, 2,
        "explicit live audit must detect the newly added broken symlink"
    );
}

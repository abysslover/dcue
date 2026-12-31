use dcue::commands::catalog::{
    catalog_json_path, catalog_md_path, run_catalog_build, run_catalog_list, run_catalog_search,
    CatalogBuildOptions, CatalogFilter, CatalogKind,
};
use dcue::registry::{save_domain_registry, RuntimeContext};
use dcue::schema::{
    ArchiveZoneSpec, CodeTreeSpec, ComponentRootSpec, Domain, DomainRegistry, ModelRootSpec,
    PolicyConfig, ProjectEntry, ProjectStatus, RestrictedDatasetDirSpec, Sensitivity, SharedAsset,
    SharedDataset, SharedRegistry, Tier, SCHEMA_VERSION,
};
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;

struct CatalogTestEnv {
    _tmp: TempDir,
    warm: PathBuf,
    hot: PathBuf,
    registry: PathBuf,
    ctx: RuntimeContext,
}

impl CatalogTestEnv {
    fn new() -> Self {
        let tmp = TempDir::new().expect("create tempdir");
        let hot = tmp.path().join("hot");
        let warm = tmp.path().join("warm");
        let registry = warm.join("shared/registry");

        for rel in [
            "work/acme/slm",
            "work/personal/01_avatar",
            "runtime/comfy-worker",
            "runtime/mcps/ast-grep-mcp",
            "runtime/ue/Linux_Unreal_Engine_5.9.0",
            "shared/models/external/comfyui/diffusion_models",
        ] {
            fs::create_dir_all(hot.join(rel)).unwrap();
        }

        for rel in [
            "code/acme/docs",
            "code/acme/projects/development/SEG_vision_pipeline/.git",
            "code/acme/projects/research/SLM_domain_slm/.git",
            "code/acme/components",
            "code/personal/docs/.git",
            "code/personal/milestones/phase0/17_lico/.git",
            "code/personal/milestones/phase1/01_avatar/.git",
            "code/personal/tools/dcue/.git",
            "code/personal/tools/ComfyUI/models/diffusion_models",
            "code/personal/components",
            "shared/components/media/stt",
            "shared/datasets/public/korpora",
            "shared/datasets/restricted/Intake/wave3_intake_sensitive",
            "shared/models/external/slm/embedding/dashboard_models",
            "shared/models/inhouse/acme/slm/domain_slm_gguf",
            "shared/installers/ffmpeg_compat_20241014",
            "shared/registry",
            "archive/confidential/01_batch",
            "archive/acme/vms",
            "archive/personal/books",
            "runtime/agents/agy",
            "repos/3d-avatar/azakhary__humanoit/.git",
        ] {
            fs::create_dir_all(warm.join(rel)).unwrap();
        }

        // Restricted sentinel files that MUST NEVER be read or indexed into catalog
        fs::write(
            warm.join("archive/confidential/01_batch/README.md"),
            "# SECRET_ARCHIVE_SENTINEL_DO_NOT_INDEX\n",
        )
        .unwrap();
        fs::write(
            warm.join("shared/datasets/restricted/Intake/wave3_intake_sensitive/README.md"),
            "# SECRET_INTAKE_SENTINEL_DO_NOT_INDEX\n",
        )
        .unwrap();

        // Model weights (shared Hot+Warm + Warm-only + sidecar noise .json.json that must be ignored)
        fs::write(
            hot.join("shared/models/external/comfyui/diffusion_models/qwen_image_edit_2511_fp8mixed.safetensors"),
            vec![0u8; 4096],
        )
        .unwrap();
        fs::write(
            hot.join("shared/models/external/comfyui/diffusion_models/qwen_image_edit_2511_fp8mixed.json.json"),
            "{}",
        )
        .unwrap();
        fs::write(
            warm.join("code/personal/tools/ComfyUI/models/diffusion_models/qwen_image_edit_2511_fp8mixed.safetensors"),
            vec![0u8; 4096],
        )
        .unwrap();
        fs::write(
            warm.join("code/personal/tools/ComfyUI/models/diffusion_models/minimax-h3-ref2va-int4.safetensors"),
            vec![0u8; 2048],
        )
        .unwrap();

        // Write sample README with middle dot to ensure sanitization removes U+00B7
        fs::write(
            warm.join("code/acme/projects/development/SEG_vision_pipeline/README.md"),
            "# SEG Vision Pipeline\n\nOcular segmentation \u{00B7} pupil tracking pipeline\n",
        )
        .unwrap();
        fs::write(
            warm.join("code/personal/milestones/phase0/17_lico/README.md"),
            "# Lico\n\nMulti-agent workstation dashboard and session host\n",
        )
        .unwrap();
        fs::write(
            warm.join("shared/installers/ffmpeg_compat_20241014/README.md"),
            "# FFmpeg Compat 20241014\n\nOffline NVENC FFmpeg binaries and pinned sources\n",
        )
        .unwrap();

        // Write COMPONENTS.toml
        fs::write(
            warm.join("shared/components/COMPONENTS.toml"),
            r#"schema_version = 1
domain = "shared"
categories = ["media"]

[[components]]
id = "media/stt"
category = "media"
name = "stt"
lang = "rust"
hot_kernel = false
version = "0.0.1"
"#,
        )
        .unwrap();
        fs::write(
            warm.join("code/acme/components/COMPONENTS.toml"),
            "schema_version = 1\ndomain = \"acme\"\ncategories = []\ncomponents = []\n",
        )
        .unwrap();

        // Write repos/INDEX.tsv
        fs::write(
            warm.join("repos/INDEX.tsv"),
            format!(
                "key\ttopic\tscope\tname\turl\tpath\thead\tadded\tdepth\tstatus\trefs\n\
                 github.com/azakhary/humanoit\t3d-avatar\tpersonal\tazakhary__humanoit\thttps://github.com/azakhary/humanoit\t{}\tab8ca9c\t2026-12-25\tshallow\tadopted\t{}\n",
                warm.join("repos/3d-avatar/azakhary__humanoit").display(),
                warm.join("work/personal/demo_avatar").display()
            ),
        )
        .unwrap();

        // Configure policy.toml purely via CatalogPolicy (zero hardcoded domains or trees in engine)
        let mut policy = PolicyConfig {
            domains: vec![
                "acme".to_string(),
                "personal".to_string(),
                "sandbox".to_string(),
            ],
            ..PolicyConfig::default()
        };
        policy.roots.hot = hot.to_string_lossy().to_string();
        policy.roots.warm = warm.to_string_lossy().to_string();
        policy.roots.registry = registry.to_string_lossy().to_string();
        policy.catalog.code_trees = vec![
            CodeTreeSpec {
                path: "code/acme/docs".to_string(),
                domain: "acme".to_string(),
                category: "docs".to_string(),
                single_entry: true,
                name: Some("docs".to_string()),
            },
            CodeTreeSpec {
                path: "code/acme/projects/development".to_string(),
                domain: "acme".to_string(),
                category: "development".to_string(),
                single_entry: false,
                name: None,
            },
            CodeTreeSpec {
                path: "code/acme/projects/research".to_string(),
                domain: "acme".to_string(),
                category: "research".to_string(),
                single_entry: false,
                name: None,
            },
            CodeTreeSpec {
                path: "code/personal/docs".to_string(),
                domain: "personal".to_string(),
                category: "docs".to_string(),
                single_entry: true,
                name: Some("docs".to_string()),
            },
            CodeTreeSpec {
                path: "code/personal/milestones/phase0".to_string(),
                domain: "personal".to_string(),
                category: "phase0".to_string(),
                single_entry: false,
                name: None,
            },
            CodeTreeSpec {
                path: "code/personal/milestones/phase1".to_string(),
                domain: "personal".to_string(),
                category: "phase1".to_string(),
                single_entry: false,
                name: None,
            },
            CodeTreeSpec {
                path: "code/personal/tools".to_string(),
                domain: "personal".to_string(),
                category: "tools".to_string(),
                single_entry: false,
                name: None,
            },
        ];
        policy.catalog.component_roots = vec![
            ComponentRootSpec {
                domain: "acme".to_string(),
                path: "code/acme/components".to_string(),
            },
            ComponentRootSpec {
                domain: "personal".to_string(),
                path: "code/personal/components".to_string(),
            },
            ComponentRootSpec {
                domain: "shared".to_string(),
                path: "shared/components".to_string(),
            },
        ];
        policy.catalog.archive_zones = vec![
            ArchiveZoneSpec {
                zone: "confidential".to_string(),
                domain: "acme".to_string(),
                metadata_only: true,
                tags: vec!["restricted".to_string(), "chmod700".to_string()],
                summary: Some(
                    "Restricted confidential archive (chmod 700, directory-level index only)"
                        .to_string(),
                ),
            },
            ArchiveZoneSpec {
                zone: "acme".to_string(),
                domain: "acme".to_string(),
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
            domain: "acme".to_string(),
            category: "restricted".to_string(),
            tags: vec![
                "restricted".to_string(),
                "intake".to_string(),
                "chmod700".to_string(),
            ],
            summary: Some(
                "Restricted intake wave (chmod 700, directory-level index only)".to_string(),
            ),
        }];
        policy.catalog.model_roots = vec![ModelRootSpec {
            group: "comfyui".to_string(),
            tier: "warm".to_string(),
            path: "code/personal/tools/ComfyUI/models".to_string(),
            domain: "shared".to_string(),
            max_depth: 3,
        }];

        fs::write(
            registry.join("policy.toml"),
            toml::to_string_pretty(&policy).unwrap(),
        )
        .unwrap();

        let acme_dom = Domain::parse("acme").unwrap();
        let mut acme_reg = DomainRegistry::new(acme_dom.clone());
        acme_reg.projects.push(ProjectEntry {
            id: "slm".to_string(),
            domain: acme_dom,
            status: ProjectStatus::Active,
            tier: Tier::Hot,
            hot_path: Some(hot.join("work/acme/slm").display().to_string()),
            warm_path: None,
            code_repo: Some(
                warm.join("code/acme/projects/research/SLM_domain_slm")
                    .display()
                    .to_string(),
            ),
            compat_symlink: None,
            dataset_refs: vec![],
            archive_target: None,
            sensitivity: Some(Sensitivity::parse("general").unwrap()),
            layout: None,
            archive_slot: None,
            permissions: None,
            permanent_retention: None,
            auto_delete: None,
            retention_cap: None,
            external_upload: None,
            created_at: "2026-12-30T00:00:00Z".to_string(),
            updated_at: "2026-12-30T00:00:00Z".to_string(),
            notes: Some("Domain SLM fine-tuning workspace".to_string()),
        });
        save_domain_registry(&registry, &acme_reg).unwrap();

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

        let shared = SharedRegistry {
            schema_version: SCHEMA_VERSION,
            datasets: vec![SharedDataset {
                id: "restricted-inhouse-data".to_string(),
                zone: "restricted".to_string(),
                warm_path: warm.join("shared/datasets/restricted").display().to_string(),
                hot_path: Some(hot.join("shared/datasets/restricted").display().to_string()),
                card_ref: None,
                license: None,
                source_url: None,
                notes: Some("Regulated data hub".to_string()),
            }],
            assets: vec![SharedAsset {
                id: "shared-models".to_string(),
                kind: "models".to_string(),
                warm_path: warm
                    .join("code/personal/tools/ComfyUI/models")
                    .display()
                    .to_string(),
                hot_path: Some(
                    hot.join("shared/models/external/comfyui")
                        .display()
                        .to_string(),
                ),
                notes: Some("ComfyUI canonical weights".to_string()),
            }],
        };
        fs::write(
            registry.join("shared.toml"),
            toml::to_string_pretty(&shared).unwrap(),
        )
        .unwrap();

        let ctx = RuntimeContext::load(Some(&registry), Some(&hot), Some(&warm), Some(2)).unwrap();
        Self {
            _tmp: tmp,
            warm,
            hot,
            registry,
            ctx,
        }
    }
}

#[test]
fn catalog_build_dry_run_and_apply_generates_json_and_md_without_middle_dots() {
    let env = CatalogTestEnv::new();

    // Dry-run writes nothing
    let dry = run_catalog_build(&env.ctx, &CatalogBuildOptions { apply: false }).unwrap();
    assert!(!dry.applied);
    assert!(!catalog_json_path(&env.ctx).exists());
    assert!(!catalog_md_path(&env.ctx).exists());
    assert!(dry.catalog.counts.code >= 7);
    assert_eq!(dry.catalog.counts.workspace, 1);
    assert_eq!(dry.catalog.counts.dataset, 3); // 1 shared.toml + korpora + wave3_intake_sensitive
    assert_eq!(dry.catalog.counts.model, 4); // merged qwen + minimax-int4 + dashboard_models + domain_slm_gguf
    assert_eq!(dry.catalog.counts.archive, 3); // 01_batch + vms + books
    assert_eq!(dry.catalog.counts.asset, 1);
    assert!(dry.catalog.counts.component >= 3);
    assert_eq!(dry.catalog.counts.repo, 1);
    assert!(dry.catalog.counts.runtime >= 4);
    assert_eq!(dry.catalog.counts.installer, 1);

    // Apply writes catalog.json and CATALOG.md
    let applied = run_catalog_build(&env.ctx, &CatalogBuildOptions { apply: true }).unwrap();
    assert!(applied.applied);
    assert!(catalog_json_path(&env.ctx).exists());
    assert!(catalog_md_path(&env.ctx).exists());

    let md = fs::read_to_string(catalog_md_path(&env.ctx)).unwrap();
    let json_raw = fs::read_to_string(catalog_json_path(&env.ctx)).unwrap();
    assert!(
        !md.contains('\u{00B7}'),
        "CATALOG.md must never contain middle dot U+00B7"
    );
    assert!(
        !md.contains("SECRET_ARCHIVE_SENTINEL_DO_NOT_INDEX")
            && !json_raw.contains("SECRET_ARCHIVE_SENTINEL_DO_NOT_INDEX")
            && !md.contains("SECRET_INTAKE_SENTINEL_DO_NOT_INDEX")
            && !json_raw.contains("SECRET_INTAKE_SENTINEL_DO_NOT_INDEX"),
        "restricted directory contents must never be read or indexed"
    );
    assert!(
        !json_raw.contains(".json.json"),
        "sidecar json.json noise must not be indexed"
    );
    assert!(md.contains("SEG_vision_pipeline"));
    assert!(md.contains("17_lico"));
    assert!(md.contains("ffmpeg_compat_20241014"));
    assert!(md.contains("01_batch"));
    assert!(md.contains("qwen_image_edit_2511_fp8mixed.safetensors"));

    // Verify Hot+Warm model merge
    let qwen = applied
        .catalog
        .entries
        .iter()
        .find(|e| {
            e.kind == CatalogKind::Model && e.name == "qwen_image_edit_2511_fp8mixed.safetensors"
        })
        .expect("merged qwen model present");
    assert!(qwen.hot_path.is_some());
    assert!(qwen.warm_path.is_some());
    assert!(qwen.tags.iter().any(|t| t == "fp8"));
    assert!(qwen.tags.iter().any(|t| t == "hot+warm"));

    // Cross-linking check: SLM_domain_slm code project should inherit hot_path from acme.toml
    let slm_code = applied
        .catalog
        .entries
        .iter()
        .find(|e| e.kind == CatalogKind::Code && e.name == "SLM_domain_slm")
        .expect("SLM_domain_slm code entry present");
    assert_eq!(
        slm_code.hot_path.as_deref(),
        Some(env.hot.join("work/acme/slm").to_string_lossy().as_ref())
    );
    assert!(slm_code.is_git);
    assert_eq!(env.registry, env.ctx.registry_dir);
    assert_eq!(env.warm.display().to_string(), applied.catalog.warm_root);
}

#[test]
fn catalog_search_and_list_rank_and_filter_accurately() {
    let env = CatalogTestEnv::new();
    run_catalog_build(&env.ctx, &CatalogBuildOptions { apply: true }).unwrap();

    // Multi-token search
    let res = run_catalog_search(&env.ctx, "acme seg", &CatalogFilter::default()).unwrap();
    assert!(res.loaded_from_cache);
    assert_eq!(res.matches.len(), 1);
    assert_eq!(res.matches[0].name, "SEG_vision_pipeline");
    assert!(res.matches[0]
        .summary
        .contains("Ocular segmentation / pupil tracking"));

    // Filter by kind and domain
    let comps = run_catalog_list(
        &env.ctx,
        &CatalogFilter {
            kind: Some(CatalogKind::Component),
            domain: Some("shared".to_string()),
            limit: None,
        },
    )
    .unwrap();
    assert!(comps.matches.iter().any(|e| e.name == "stt"));

    // Exact match ranks ahead of substring match
    let lico = run_catalog_search(&env.ctx, "17_lico", &CatalogFilter::default()).unwrap();
    assert!(!lico.matches.is_empty());
    assert_eq!(lico.matches[0].name, "17_lico");

    // Installer search
    let ff = run_catalog_search(&env.ctx, "ffmpeg", &CatalogFilter::default()).unwrap();
    assert_eq!(ff.matches.len(), 1);
    assert_eq!(ff.matches[0].kind, CatalogKind::Installer);

    // Archive, subdataset, and model quantization searches
    let batch = run_catalog_search(&env.ctx, "01_batch", &CatalogFilter::default()).unwrap();
    assert_eq!(batch.matches.len(), 1);
    assert_eq!(batch.matches[0].kind, CatalogKind::Archive);

    let korpora = run_catalog_search(&env.ctx, "korpora", &CatalogFilter::default()).unwrap();
    assert_eq!(korpora.matches.len(), 1);
    assert_eq!(korpora.matches[0].kind, CatalogKind::Dataset);

    let int4 = run_catalog_search(&env.ctx, "minimax int4", &CatalogFilter::default()).unwrap();
    assert_eq!(int4.matches.len(), 1);
    assert_eq!(int4.matches[0].kind, CatalogKind::Model);
    assert!(int4.matches[0].tags.iter().any(|t| t == "int4"));
}

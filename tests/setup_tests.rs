use dcue::commands::catalog::{
    catalog_json_path, catalog_md_path, run_catalog_search, CatalogFilter,
};
use dcue::commands::setup::{run_setup, SetupOptions, LICO_CATALOG_JSON_MAX_BYTES};
use dcue::registry::{load_policy, load_user_config, RuntimeContext};
use std::fs;
use tempfile::TempDir;

#[test]
fn setup_dry_run_and_apply_bootstraps_portable_machine_and_attaches_lico() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let cfg_path = root.join("config/dcue/config.toml");
    let reg_dir = root.join("dcue/registry");
    let warm_root = root.join("dcue");
    let hot_root = root.join("dcue");
    let projects_dir = root.join("my_projects");
    let lico_catalog = root.join("config/lico/catalog.json");

    // Seed two portable user projects (no workstation-specific roots required).
    fs::create_dir_all(projects_dir.join("alpha-app/.git")).unwrap();
    fs::write(
        projects_dir.join("alpha-app/README.md"),
        "# Alpha App\nPortable demo app\n",
    )
    .unwrap();
    fs::create_dir_all(warm_root.join("code/beta-cli")).unwrap();
    fs::write(
        warm_root.join("code/beta-cli/README.md"),
        "# Beta CLI\nGeneric code root project\n",
    )
    .unwrap();

    let base_opts = SetupOptions {
        config_path: Some(cfg_path.clone()),
        registry_dir: Some(reg_dir.clone()),
        warm_root: Some(warm_root.clone()),
        hot_root: Some(hot_root.clone()),
        code_roots: vec![projects_dir.clone()],
        attach_lico: true,
        lico_config_path: Some(lico_catalog.clone()),
        bin_name: "dcue".to_string(),
        skill_name: None,
        force_lico: false,
        skip_catalog_build: false,
        jobs: Some(1),
        apply: false,
    };

    // 1. Dry-run creates nothing on disk.
    let dry = run_setup(&base_opts).unwrap();
    assert!(dry.dry_run);
    assert!(!cfg_path.exists());
    assert!(!reg_dir.exists());
    assert!(!lico_catalog.exists());
    assert!(dry.lico_payload_bytes.unwrap() < 600);
    assert!(dry.lico_payload_bytes.unwrap() <= LICO_CATALOG_JSON_MAX_BYTES);

    // 2. Apply materializes config.toml, policy.toml, CATALOG.md, catalog.json, and lico/catalog.json.
    let mut apply_opts = base_opts.clone();
    apply_opts.apply = true;
    let applied = run_setup(&apply_opts).unwrap();
    assert!(!applied.dry_run);
    assert!(applied.catalog_built);
    assert!(applied.lico_attached);
    assert!(applied.catalog_entries.unwrap() >= 2);
    assert!(cfg_path.is_file());
    assert!(reg_dir.join("policy.toml").is_file());
    assert!(lico_catalog.is_file());

    // Verify 0600 permissions on private config files (Unix).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let cfg_mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        let lico_mode = fs::metadata(&lico_catalog).unwrap().permissions().mode() & 0o777;
        assert_eq!(cfg_mode, 0o600);
        assert_eq!(lico_mode, 0o600);
    }

    // Verify saved config.toml and policy.toml.
    let saved_cfg = load_user_config(&cfg_path).unwrap();
    assert_eq!(
        saved_cfg.registry_dir.as_deref(),
        Some(reg_dir.to_string_lossy().as_ref())
    );
    let saved_policy = load_policy(&reg_dir.join("policy.toml")).unwrap();
    assert_eq!(saved_policy.catalog.code_roots.len(), 1);

    // Verify compact Lico catalog.json payload (no middle dots).
    let lico_raw = fs::read_to_string(&lico_catalog).unwrap();
    assert!(lico_raw.len() < 600);
    assert!(!lico_raw.contains('\u{00B7}'));
    let parsed_lico: serde_json::Value = serde_json::from_str(&lico_raw).unwrap();
    assert!(parsed_lico["search"].as_str().unwrap().starts_with("dcue find"));
    assert!(parsed_lico.get("skill").is_none());

    // Verify catalog search finds both projects cleanly.
    let ctx = RuntimeContext::load(Some(&reg_dir), None, None, Some(1)).unwrap();
    assert!(catalog_json_path(&ctx).is_file());
    assert!(catalog_md_path(&ctx).is_file());

    let alpha = run_catalog_search(&ctx, "alpha", &CatalogFilter::default()).unwrap();
    assert_eq!(alpha.matches.len(), 1);
    assert_eq!(alpha.matches[0].name, "alpha-app");
    assert_eq!(alpha.matches[0].domain, "local");

    let beta = run_catalog_search(&ctx, "beta", &CatalogFilter::default()).unwrap();
    assert_eq!(beta.matches.len(), 1);
    assert_eq!(beta.matches[0].name, "beta-cli");

    // 3. Re-running setup without --force-lico must NOT clobber existing lico/catalog.json.
    fs::write(&lico_catalog, "{\"custom\":true}\n").unwrap();
    let second = run_setup(&apply_opts).unwrap();
    assert!(!second.lico_attached);
    assert!(second.lico_action.starts_with("already_configured"));
    assert_eq!(
        fs::read_to_string(&lico_catalog).unwrap(),
        "{\"custom\":true}\n"
    );

    // 4. With --force-lico, it overwrites cleanly.
    let mut force_opts = apply_opts;
    force_opts.force_lico = true;
    let forced = run_setup(&force_opts).unwrap();
    assert!(forced.lico_attached);
    assert_eq!(forced.lico_action, "overwrite");
    assert!(fs::read_to_string(&lico_catalog).unwrap().contains("dcue find"));
}

#[cfg(unix)]
#[test]
fn setup_refuses_symlink_targets_for_config_and_lico_attachment() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let decoy = root.join("decoy.json");
    fs::write(&decoy, "untouched").unwrap();

    let sym_lico = root.join("lico_link.json");
    symlink(&decoy, &sym_lico).unwrap();

    let err = run_setup(&SetupOptions {
        config_path: Some(root.join("config.toml")),
        registry_dir: Some(root.join("reg")),
        warm_root: Some(root.to_path_buf()),
        hot_root: Some(root.to_path_buf()),
        code_roots: Vec::new(),
        attach_lico: true,
        lico_config_path: Some(sym_lico),
        bin_name: "dcue".to_string(),
        skill_name: None,
        force_lico: true,
        skip_catalog_build: true,
        jobs: Some(1),
        apply: true,
    })
    .unwrap_err();
    assert!(format!("{:#}", err).contains("symlink"));
    assert_eq!(fs::read_to_string(&decoy).unwrap(), "untouched");
}

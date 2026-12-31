use dcue::commands::comp::{
    run_comp_check, run_comp_new, run_comp_trust_check, run_comp_verify, CompDomain, CompLang,
    CompNewOptions, CompTrustCheckOptions, CompVerifyOptions, VerifyReceipt,
};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn new_temp_dir(prefix: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .expect("create isolated test tempdir")
}

fn seed_component_workspace(root: &Path, domain: &str) {
    let cargo_toml = "\
[workspace]
resolver = \"2\"
members = [
]
default-members = [
]

[workspace.lints.rust]
unsafe_code = \"deny\"
warnings = \"deny\"

[workspace.lints.clippy]
all = \"deny\"

[profile.release]
opt-level = \"z\"
lto = \"fat\"
codegen-units = 1
panic = \"abort\"
strip = true
";
    let components_toml = format!(
        "schema_version = 1\ndomain = \"{domain}\"\ncategories = [\n  \"compute\",\n  \"vision\",\n  \"media\",\n  \"io\",\n  \"protocol\",\n  \"storage\",\n  \"ui\",\n  \"runtime\",\n]\ncomponents = []\n"
    );
    fs::write(root.join("Cargo.toml"), cargo_toml).expect("write workspace Cargo.toml");
    fs::write(root.join("COMPONENTS.toml"), components_toml).expect("write COMPONENTS.toml");
}

#[test]
fn comp_new_dry_run_and_apply_rust_updates_workspace_and_index() {
    let temp = new_temp_dir("new-rust-");
    seed_component_workspace(temp.path(), "work");
    let work_dom = CompDomain::parse("work").unwrap();

    // Dry-run must not write any files
    let dry_report = run_comp_new(
        None,
        &CompNewOptions {
            domain: work_dom.clone(),
            category: "compute".to_string(),
            name: "ring-buffer".to_string(),
            lang: CompLang::Rust,
            hot: false,
            root_override: Some(temp.path().to_path_buf()),
            apply: false,
        },
    )
    .expect("dry-run should succeed");
    assert!(!dry_report.apply);
    assert!(!dry_report.component_dir.exists());
    assert!(dry_report.planned_files.len() >= 6);

    // Apply creates 3-split and updates workspace Cargo.toml + COMPONENTS.toml
    let apply_report = run_comp_new(
        None,
        &CompNewOptions {
            domain: work_dom,
            category: "compute".to_string(),
            name: "ring-buffer".to_string(),
            lang: CompLang::Rust,
            hot: false,
            root_override: Some(temp.path().to_path_buf()),
            apply: true,
        },
    )
    .expect("apply should succeed");
    assert!(apply_report.apply);
    assert!(apply_report.component_dir.join("contract/Cargo.toml").is_file());
    assert!(apply_report.component_dir.join("impl/Cargo.toml").is_file());
    assert!(apply_report.component_dir.join("tests/Cargo.toml").is_file());

    // Verify Cargo.toml members has all 3 and default-members excludes tests
    let ws_cargo_str = fs::read_to_string(temp.path().join("Cargo.toml")).unwrap();
    let ws_cargo: toml::Value = ws_cargo_str.parse().expect("valid workspace Cargo.toml");
    let members: Vec<&str> = ws_cargo["workspace"]["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let default_members: Vec<&str> = ws_cargo["workspace"]["default-members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        members,
        vec![
            "compute/ring-buffer/contract",
            "compute/ring-buffer/impl",
            "compute/ring-buffer/tests",
        ]
    );
    assert_eq!(
        default_members,
        vec!["compute/ring-buffer/contract", "compute/ring-buffer/impl"]
    );

    // Verify COMPONENTS.toml is valid TOML with one [[components]] entry
    let idx_str = fs::read_to_string(temp.path().join("COMPONENTS.toml")).unwrap();
    let idx_toml: toml::Value = idx_str.parse().expect("valid COMPONENTS.toml");
    let comps = idx_toml["components"].as_array().unwrap();
    assert_eq!(comps.len(), 1);
    assert_eq!(comps[0]["id"].as_str(), Some("compute/ring-buffer"));

    // G1 static check passes on both single component and workspace root
    let comp_check = run_comp_check(&apply_report.component_dir).unwrap();
    assert!(comp_check.passed(), "violations: {:?}", comp_check.violations);
    let ws_check = run_comp_check(temp.path()).unwrap();
    assert!(ws_check.passed(), "violations: {:?}", ws_check.violations);
    assert_eq!(ws_check.checked_components.len(), 1);
}

#[test]
fn comp_new_validates_category_and_kebab_name() {
    let temp = new_temp_dir("validate-");
    seed_component_workspace(temp.path(), "shared");
    let shared_dom = CompDomain::parse("shared").unwrap();

    let bad_category = run_comp_new(
        None,
        &CompNewOptions {
            domain: shared_dom.clone(),
            category: "unknown-cat".to_string(),
            name: "good-name".to_string(),
            lang: CompLang::Rust,
            hot: false,
            root_override: Some(temp.path().to_path_buf()),
            apply: false,
        },
    );
    assert!(bad_category.is_err());

    for bad_name in [
        "UpperCase",
        "snake_case",
        "trailing-",
        "-leading",
        "double--dash",
        "",
    ] {
        let res = run_comp_new(
            None,
            &CompNewOptions {
                domain: shared_dom.clone(),
                category: "io".to_string(),
                name: bad_name.to_string(),
                lang: CompLang::Rust,
                hot: false,
                root_override: Some(temp.path().to_path_buf()),
                apply: false,
            },
        );
        assert!(res.is_err(), "expected invalid name '{bad_name}' to fail");
    }
}

#[test]
fn comp_new_hot_and_ts_and_hybrid_scaffolds_pass_g1_check() {
    let temp = new_temp_dir("scaffolds-");
    seed_component_workspace(temp.path(), "personal");
    let personal_dom = CompDomain::parse("personal").unwrap();

    let hot_rep = run_comp_new(
        None,
        &CompNewOptions {
            domain: personal_dom.clone(),
            category: "vision".to_string(),
            name: "pupil-roi".to_string(),
            lang: CompLang::Rust,
            hot: true,
            root_override: Some(temp.path().to_path_buf()),
            apply: true,
        },
    )
    .unwrap();
    assert!(hot_rep.component_dir.join("impl/src/kernels/mod.rs").is_file());
    let ws_cargo = fs::read_to_string(temp.path().join("Cargo.toml")).unwrap();
    assert!(ws_cargo.contains("[profile.release.package.pupil-roi-impl]"));

    let ts_rep = run_comp_new(
        None,
        &CompNewOptions {
            domain: personal_dom.clone(),
            category: "ui".to_string(),
            name: "waveform-canvas".to_string(),
            lang: CompLang::Ts,
            hot: false,
            root_override: Some(temp.path().to_path_buf()),
            apply: true,
        },
    )
    .unwrap();
    assert!(ts_rep.component_dir.join("contract/package.json").is_file());
    assert!(ts_rep.component_dir.join("tests/src/contract.test.ts").is_file());

    let hybrid_rep = run_comp_new(
        None,
        &CompNewOptions {
            domain: personal_dom,
            category: "media".to_string(),
            name: "frame-bridge".to_string(),
            lang: CompLang::Hybrid,
            hot: true,
            root_override: Some(temp.path().to_path_buf()),
            apply: true,
        },
    )
    .unwrap();
    assert!(hybrid_rep.component_dir.join("impl/Cargo.toml").is_file());
    assert!(hybrid_rep.component_dir.join("impl/package.json").is_file());

    let ws_check = run_comp_check(temp.path()).unwrap();
    assert!(ws_check.passed(), "violations: {:?}", ws_check.violations);
    assert_eq!(ws_check.checked_components.len(), 3);
}

#[test]
fn comp_check_empty_workspace_passes_check_and_trust_check() {
    let temp = new_temp_dir("empty-ws-");
    seed_component_workspace(temp.path(), "shared");

    let check = run_comp_check(temp.path()).unwrap();
    assert!(check.passed(), "violations: {:?}", check.violations);
    assert!(check.checked_components.is_empty());

    let trust = run_comp_trust_check(&CompTrustCheckOptions {
        repo_path: temp.path().to_path_buf(),
        components: Vec::new(),
    })
    .unwrap();
    assert!(trust.passed());
    assert!(trust.component_results.is_empty());
}

#[test]
fn comp_check_catches_all_six_g1_rules_without_false_positives() {
    let temp = new_temp_dir("g1-rules-");
    seed_component_workspace(temp.path(), "work");

    let created = run_comp_new(
        None,
        &CompNewOptions {
            domain: CompDomain::parse("work").unwrap(),
            category: "compute".to_string(),
            name: "guard-probe".to_string(),
            lang: CompLang::Hybrid,
            hot: true,
            root_override: Some(temp.path().to_path_buf()),
            apply: true,
        },
    )
    .unwrap();
    let comp = &created.component_dir;

    // 1) Comment/string false-positive immunity + allowed kernel unsafe + waived allow
    let safe_impl = r##"pub mod kernels;

// Comments mentioning unsafe, #[cfg(test)], and /opt/local/path must not trigger G1.
pub fn explain_policy() -> &'static str {
    let _raw = r#"unsafe #[cfg(test)] #[allow(unused)]"#;
    "unsafe code belongs in kernels"
}

// WAIVER: ADR-0001 justified for test fixture
#[allow(dead_code)]
fn waived_helper() {}
"##;
    fs::write(comp.join("impl/src/lib.rs"), safe_impl).unwrap();
    fs::write(
        comp.join("impl/src/kernels/mod.rs"),
        "pub fn fast_op(x: u32) -> u32 {\n    unsafe { x.wrapping_add(1) }\n}\n",
    )
    .unwrap();
    fs::write(
        comp.join("impl/src/simd_path.hot.rs"),
        "pub fn hot_op(x: u32) -> u32 {\n    unsafe { x.wrapping_mul(2) }\n}\n",
    )
    .unwrap();
    fs::write(
        comp.join("impl/src/index.ts"),
        "// WAIVER: ADR-0002 external shim\n// @ts-expect-error deliberate fixture\nexport const ok = 1;\n",
    )
    .unwrap();

    let clean_check = run_comp_check(comp).unwrap();
    assert!(
        clean_check.passed(),
        "expected false-positive-free pass, got: {:?}",
        clean_check.violations
    );

    // 2) Inject violations across all 6 rules
    let bad_rust = format!(
        "pub fn bad() {{\n    unsafe {{ let _x = 1; }}\n}}\n#[allow(dead_code)]\nfn unwaived() {{}}\n// bad middle dot: {}\n#[cfg(test)]\nmod inline_tests {{}}\n",
        '\u{00B7}'
    );
    fs::write(comp.join("impl/src/lib.rs"), bad_rust).unwrap();
    fs::write(
        comp.join("impl/src/bad.test.ts"),
        "// @ts-ignore\nexport const x = 1;\n",
    )
    .unwrap();

    // Rule 3 (forbidden Unix + Windows local absolute paths in Cargo.toml and build.rs)
    let bad_cargo = format!(
        "{}\n# /opt/comment-is-fine\n[package.metadata]\nunix_local = \"/mnt/forbidden/path\"\nwin_local = \"C:\\\\Users\\\\alice\\\\secret\"\n",
        fs::read_to_string(comp.join("impl/Cargo.toml")).unwrap()
    );
    fs::write(comp.join("impl/Cargo.toml"), bad_cargo).unwrap();
    fs::write(
        comp.join("impl/build.rs"),
        "fn main() { println!(\"cargo:rustc-link-search=/opt/local/bad\"); }\n",
    )
    .unwrap();

    // Rule 1 (missing tests/ directory)
    fs::remove_dir_all(comp.join("tests")).unwrap();

    let fail_check = run_comp_check(comp).unwrap();
    assert!(!fail_check.passed());

    let rules: Vec<&str> = fail_check.violations.iter().map(|v| v.rule).collect();
    assert!(rules.contains(&"G1-three-split"), "rules={rules:?}");
    assert!(rules.contains(&"G1-no-inline-tests"), "rules={rules:?}");
    assert!(rules.contains(&"G1-no-local-path"), "rules={rules:?}");
    assert!(rules.contains(&"G1-unsafe-scope"), "rules={rules:?}");
    assert!(rules.contains(&"G1-no-middle-dot"), "rules={rules:?}");
    assert!(
        rules.contains(&"G1-no-suppression-without-waiver"),
        "rules={rules:?}"
    );
    let local_path_hits = fail_check
        .violations
        .iter()
        .filter(|v| v.rule == "G1-no-local-path")
        .count();
    assert!(
        local_path_hits >= 3,
        "expected Unix, Windows, and build.rs local path hits, got {local_path_hits}"
    );
}

#[test]
fn comp_verify_end_to_end_and_trust_check_detects_tampering() {
    let temp = new_temp_dir("verify-e2e-");
    let ws_root = temp.path().join("components");
    fs::create_dir_all(&ws_root).unwrap();
    seed_component_workspace(&ws_root, "work");

    let created = run_comp_new(
        None,
        &CompNewOptions {
            domain: CompDomain::parse("work").unwrap(),
            category: "compute".to_string(),
            name: "vec-sum".to_string(),
            lang: CompLang::Rust,
            hot: true,
            root_override: Some(ws_root.clone()),
            apply: true,
        },
    )
    .unwrap();
    let comp_dir = created.component_dir;

    // Dry-run verify does NOT write verify-receipt.json
    let dry_verify = run_comp_verify(&CompVerifyOptions {
        component_path: comp_dir.clone(),
        write_receipt: false,
        waiver_adr: None,
        skip_run: false,
    })
    .expect("dry-run verify should pass");
    assert!(!dry_verify.receipt_written);
    assert!(!comp_dir.join("verify-receipt.json").exists());
    assert_eq!(dry_verify.receipt.checks.static_guard, "pass");
    assert_eq!(dry_verify.receipt.checks.contract_tests.status, "pass");
    assert_eq!(dry_verify.receipt.checks.contract_tests.passed, 2);
    assert_eq!(dry_verify.receipt.checks.contract_tests.failed, 0);
    assert_eq!(dry_verify.receipt.checks.kernel_equivalence.status, "pass");
    assert!(dry_verify.receipt.metrics.non_test_loc > 0);
    assert!(dry_verify.receipt.metrics.binary_bytes > 0);
    assert!(dry_verify.receipt.metrics.peak_rss_bytes > 0);

    // Seal verify-receipt.json
    let sealed = run_comp_verify(&CompVerifyOptions {
        component_path: comp_dir.clone(),
        write_receipt: true,
        waiver_adr: None,
        skip_run: false,
    })
    .expect("sealed verify should pass");
    assert!(sealed.receipt_written);
    assert!(comp_dir.join("verify-receipt.json").is_file());

    // Trust-check passes on component monorepo root
    let trust_ws = run_comp_trust_check(&CompTrustCheckOptions {
        repo_path: ws_root.clone(),
        components: Vec::new(),
    })
    .unwrap();
    assert!(
        trust_ws.passed(),
        "trust errors: {:?}",
        trust_ws.component_results
    );
    assert_eq!(trust_ws.component_results.len(), 1);

    // Trust-check passes on a consumer repository referencing the component via relative path
    let consumer_dir = temp.path().join("product-app");
    fs::create_dir_all(consumer_dir.join("src")).unwrap();
    fs::write(
        consumer_dir.join("Cargo.toml"),
        "[package]\nname = \"product-app\"\nversion = \"0.0.1\"\nedition = \"2024\"\n\n[dependencies]\nvec-sum-contract = { path = \"../components/compute/vec-sum/contract\" }\nvec-sum-impl = { path = \"../components/compute/vec-sum/impl\" }\n",
    )
    .unwrap();
    let trust_consumer = run_comp_trust_check(&CompTrustCheckOptions {
        repo_path: consumer_dir.clone(),
        components: Vec::new(),
    })
    .unwrap();
    assert!(
        trust_consumer.passed(),
        "consumer trust failed: {:?}",
        trust_consumer.component_results
    );
    assert_eq!(trust_consumer.component_results.len(), 1);

    // Tamper 1 byte in impl/src/lib.rs -> trust-check MUST fail with impl_sha256 mismatch
    let impl_lib_path = comp_dir.join("impl/src/lib.rs");
    let orig_impl = fs::read_to_string(&impl_lib_path).unwrap();
    fs::write(&impl_lib_path, format!("{orig_impl}\n// tampered\n")).unwrap();

    let tampered_impl_trust = run_comp_trust_check(&CompTrustCheckOptions {
        repo_path: ws_root.clone(),
        components: Vec::new(),
    })
    .unwrap();
    assert!(!tampered_impl_trust.passed());
    let joined_errs = tampered_impl_trust.component_results[0].errors.join("\n");
    assert!(
        joined_errs.contains("impl_sha256 mismatch"),
        "unexpected error: {joined_errs}"
    );
    fs::write(&impl_lib_path, orig_impl).unwrap();

    // Tamper 1 byte in contract/src/lib.rs -> trust-check MUST fail with contract_sha256 mismatch
    let contract_lib_path = comp_dir.join("contract/src/lib.rs");
    let orig_contract = fs::read_to_string(&contract_lib_path).unwrap();
    fs::write(&contract_lib_path, format!("{orig_contract}\n// tampered\n")).unwrap();

    let tampered_contract_trust = run_comp_trust_check(&CompTrustCheckOptions {
        repo_path: ws_root,
        components: vec![PathBuf::from("compute/vec-sum")],
    })
    .unwrap();
    assert!(!tampered_contract_trust.passed());
    let joined_errs = tampered_contract_trust.component_results[0].errors.join("\n");
    assert!(
        joined_errs.contains("contract_sha256 mismatch"),
        "unexpected error: {joined_errs}"
    );
}

#[test]
fn comp_verify_downward_ratchet_blocks_and_waiver_allows() {
    let temp = new_temp_dir("ratchet-");
    seed_component_workspace(temp.path(), "shared");

    let created = run_comp_new(
        None,
        &CompNewOptions {
            domain: CompDomain::parse("shared").unwrap(),
            category: "io".to_string(),
            name: "buf-slice".to_string(),
            lang: CompLang::Rust,
            hot: false,
            root_override: Some(temp.path().to_path_buf()),
            apply: true,
        },
    )
    .unwrap();
    let comp_dir = created.component_dir;

    // Seed baseline verify-receipt.json via skip-run metrics
    let baseline = run_comp_verify(&CompVerifyOptions {
        component_path: comp_dir.clone(),
        write_receipt: false,
        waiver_adr: None,
        skip_run: true,
    })
    .unwrap();
    // Refusing --write-receipt with --skip-run
    let bad_write = run_comp_verify(&CompVerifyOptions {
        component_path: comp_dir.clone(),
        write_receipt: true,
        waiver_adr: None,
        skip_run: true,
    });
    assert!(bad_write.is_err());

    // Write baseline receipt manually to simulate previously committed receipt
    let receipt_json = serde_json::to_string_pretty(&baseline.receipt).unwrap();
    fs::write(comp_dir.join("verify-receipt.json"), receipt_json).unwrap();

    // Grow non_test_loc by adding new code lines -> ratchet MUST block
    let impl_lib = comp_dir.join("impl/src/lib.rs");
    let orig = fs::read_to_string(&impl_lib).unwrap();
    fs::write(
        &impl_lib,
        format!("{orig}\npub fn extra_growth_fn(v: usize) -> usize {{\n    v + 1\n}}\n"),
    )
    .unwrap();

    let blocked = run_comp_verify(&CompVerifyOptions {
        component_path: comp_dir.clone(),
        write_receipt: false,
        waiver_adr: None,
        skip_run: true,
    });
    assert!(blocked.is_err());
    let err_msg = format!("{:#}", blocked.unwrap_err());
    assert!(
        err_msg.contains("downward ratchet blocked") && err_msg.contains("non_test_loc"),
        "unexpected error: {err_msg}"
    );

    // Supplying --waiver-adr ADR-0042 allows verification and seals waiver_adr
    let waived = run_comp_verify(&CompVerifyOptions {
        component_path: comp_dir,
        write_receipt: false,
        waiver_adr: Some("ADR-0042".to_string()),
        skip_run: true,
    })
    .expect("waiver should allow ratchet regression");
    assert_eq!(waived.receipt.waiver_adr.as_deref(), Some("ADR-0042"));
    assert!(waived
        .ratchet_deltas
        .iter()
        .any(|d| d.metric == "non_test_loc" && d.regressed));

    // Also validate VerifyReceipt roundtrip serialization
    let roundtrip: VerifyReceipt =
        serde_json::from_str(&serde_json::to_string(&waived.receipt).unwrap()).unwrap();
    assert_eq!(roundtrip, waived.receipt);
}

#[test]
fn comp_trust_check_rejects_unix_and_windows_local_paths_in_consumer_manifest() {
    let temp = new_temp_dir("trust-local-path-");
    fs::write(
        temp.path().join("Cargo.toml"),
        "[package]\nname = \"bad-consumer\"\nversion = \"0.0.1\"\nedition = \"2024\"\n\n[dependencies]\nfoo = { path = \"/home/alice/secret/foo\" }\nbar = { path = \"D:/workspace/bar\" }\n",
    )
    .unwrap();

    let report = run_comp_trust_check(&CompTrustCheckOptions {
        repo_path: temp.path().to_path_buf(),
        components: Vec::new(),
    })
    .unwrap();
    assert!(!report.passed());
    assert_eq!(report.manifest_violations.len(), 2);
    assert!(report
        .manifest_violations
        .iter()
        .all(|v| v.rule == "G1-no-local-path"));
}

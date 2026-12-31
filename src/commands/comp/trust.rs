use super::check::check_manifest_local_paths;
use super::common::{
    discover_components, hash_component_part, is_component_dir, should_skip_dir_name,
};
use super::{
    CompTrustCheckOptions, CompTrustCheckReport, CompViolation, ComponentTrustResult, VerifyReceipt,
};
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

pub fn run_comp_trust_check(opts: &CompTrustCheckOptions) -> Result<CompTrustCheckReport> {
    if !opts.repo_path.is_dir() {
        bail!(
            "trust-check target repository directory does not exist: {}",
            opts.repo_path.display()
        );
    }

    // 1. Scan repository manifests (root and nested up to depth 4) for forbidden local absolute paths
    let mut manifest_violations: Vec<CompViolation> = Vec::new();
    for entry in WalkDir::new(&opts.repo_path)
        .min_depth(1)
        .max_depth(4)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.file_type().is_dir() {
                let name = e.file_name().to_str().unwrap_or("");
                return !should_skip_dir_name(name);
            }
            true
        })
    {
        let entry = entry
            .with_context(|| format!("failed walking {}", opts.repo_path.display()))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy();
        if fname == "Cargo.toml" {
            check_manifest_local_paths(entry.path(), true, false, &mut manifest_violations)?;
        } else if fname == "package.json" {
            check_manifest_local_paths(entry.path(), false, false, &mut manifest_violations)?;
        } else if fname == "build.rs" {
            check_manifest_local_paths(entry.path(), false, true, &mut manifest_violations)?;
        }
    }

    // 2. Collect target component directories to trust-verify
    let mut component_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    if !opts.components.is_empty() {
        for comp in &opts.components {
            let resolved = if comp.is_absolute() {
                comp.clone()
            } else {
                opts.repo_path.join(comp)
            };
            component_dirs.insert(resolved);
        }
    } else {
        // Discover components inside a component monorepo
        for comp in discover_components(&opts.repo_path)? {
            component_dirs.insert(comp);
        }
        // Discover relative path-referenced components from Cargo.toml / package.json
        for comp in discover_referenced_components(&opts.repo_path)? {
            component_dirs.insert(comp);
        }
    }

    // 3. Verify each component's verify-receipt.json and live SHA-256 digests
    let mut component_results = Vec::new();
    for comp_dir in component_dirs {
        component_results.push(verify_component_trust(&comp_dir));
    }

    Ok(CompTrustCheckReport {
        repo_path: opts.repo_path.clone(),
        manifest_violations,
        component_results,
    })
}

fn verify_component_trust(component_dir: &Path) -> ComponentTrustResult {
    let receipt_path = component_dir.join("verify-receipt.json");
    let mut errors = Vec::new();

    if !is_component_dir(component_dir) {
        errors.push(format!(
            "not a valid component directory (expected contract/impl/tests): {}",
            component_dir.display()
        ));
        return ComponentTrustResult {
            component_dir: component_dir.to_path_buf(),
            receipt_path,
            passed: false,
            errors,
        };
    }

    if !receipt_path.is_file() {
        errors.push(format!(
            "missing verify-receipt.json (run `dcue comp verify {} --write-receipt`)",
            component_dir.display()
        ));
        return ComponentTrustResult {
            component_dir: component_dir.to_path_buf(),
            receipt_path,
            passed: false,
            errors,
        };
    }

    let raw = match fs::read_to_string(&receipt_path) {
        Ok(text) => text,
        Err(err) => {
            errors.push(format!("failed to read verify-receipt.json: {err}"));
            return ComponentTrustResult {
                component_dir: component_dir.to_path_buf(),
                receipt_path,
                passed: false,
                errors,
            };
        }
    };

    let receipt: VerifyReceipt = match serde_json::from_str(&raw) {
        Ok(parsed) => parsed,
        Err(err) => {
            errors.push(format!("invalid JSON in verify-receipt.json: {err}"));
            return ComponentTrustResult {
                component_dir: component_dir.to_path_buf(),
                receipt_path,
                passed: false,
                errors,
            };
        }
    };

    if receipt.schema_version != 1 {
        errors.push(format!(
            "unsupported verify-receipt.json schema_version={} (expected 1)",
            receipt.schema_version
        ));
    }

    if receipt.checks.static_guard != "pass" {
        errors.push(format!(
            "receipt static_guard status is '{}' (expected 'pass')",
            receipt.checks.static_guard
        ));
    }

    if receipt.checks.contract_tests.status != "pass" || receipt.checks.contract_tests.failed > 0 {
        errors.push(format!(
            "receipt contract_tests did not pass (status={}, failed={})",
            receipt.checks.contract_tests.status, receipt.checks.contract_tests.failed
        ));
    }

    if receipt.checks.kernel_equivalence.status != "pass"
        && receipt.checks.kernel_equivalence.status != "not_applicable"
    {
        errors.push(format!(
            "receipt kernel_equivalence status is '{}' (expected 'pass' or 'not_applicable')",
            receipt.checks.kernel_equivalence.status
        ));
    }

    match hash_component_part(&component_dir.join("contract")) {
        Ok(live_contract_sha256) => {
            if live_contract_sha256 != receipt.contract_sha256 {
                errors.push(format!(
                    "contract_sha256 mismatch (receipt={} live={}); re-run `dcue comp verify {} --write-receipt`",
                    receipt.contract_sha256,
                    live_contract_sha256,
                    component_dir.display()
                ));
            }
        }
        Err(err) => errors.push(format!("failed hashing contract/: {err}")),
    }

    match hash_component_part(&component_dir.join("impl")) {
        Ok(live_impl_sha256) => {
            if live_impl_sha256 != receipt.impl_sha256 {
                errors.push(format!(
                    "impl_sha256 mismatch (receipt={} live={}); re-run `dcue comp verify {} --write-receipt`",
                    receipt.impl_sha256,
                    live_impl_sha256,
                    component_dir.display()
                ));
            }
        }
        Err(err) => errors.push(format!("failed hashing impl/: {err}")),
    }

    ComponentTrustResult {
        component_dir: component_dir.to_path_buf(),
        receipt_path,
        passed: errors.is_empty(),
        errors,
    }
}

fn discover_referenced_components(repo_path: &Path) -> Result<Vec<PathBuf>> {
    let mut discovered = BTreeSet::new();
    let cargo_path = repo_path.join("Cargo.toml");
    if cargo_path.is_file() {
        if let Ok(content) = fs::read_to_string(&cargo_path) {
            if let Ok(parsed) = content.parse::<toml::Value>() {
                collect_cargo_path_deps(repo_path, &parsed, &mut discovered);
            }
        }
    }

    let pkg_json_path = repo_path.join("package.json");
    if pkg_json_path.is_file() {
        if let Ok(content) = fs::read_to_string(&pkg_json_path) {
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&content) {
                collect_pkg_json_file_deps(repo_path, &parsed, &mut discovered);
            }
        }
    }

    Ok(discovered.into_iter().collect())
}

fn collect_cargo_path_deps(
    manifest_dir: &Path,
    value: &toml::Value,
    discovered: &mut BTreeSet<PathBuf>,
) {
    let sections = [
        value.get("dependencies"),
        value.get("workspace").and_then(|w| w.get("dependencies")),
    ];
    for table in sections.into_iter().flatten().filter_map(|v| v.as_table()) {
        for dep_spec in table.values() {
            if let Some(rel_path) = dep_spec.get("path").and_then(|p| p.as_str()) {
                let candidate = manifest_dir.join(rel_path);
                if let Some(comp_root) = normalize_to_component_root(&candidate) {
                    discovered.insert(comp_root);
                }
            }
        }
    }
}

fn collect_pkg_json_file_deps(
    manifest_dir: &Path,
    value: &serde_json::Value,
    discovered: &mut BTreeSet<PathBuf>,
) {
    for section_key in ["dependencies", "optionalDependencies"] {
        if let Some(deps) = value.get(section_key).and_then(|v| v.as_object()) {
            for dep_val in deps.values() {
                if let Some(spec) = dep_val.as_str() {
                    if let Some(rel_path) = spec.strip_prefix("file:") {
                        let candidate = manifest_dir.join(rel_path);
                        if let Some(comp_root) = normalize_to_component_root(&candidate) {
                            discovered.insert(comp_root);
                        }
                    }
                }
            }
        }
    }
}

fn normalize_to_component_root(candidate: &Path) -> Option<PathBuf> {
    let canon = candidate.canonicalize().ok()?;
    let fname = canon.file_name().and_then(|n| n.to_str())?;
    if matches!(fname, "contract" | "impl") {
        let parent = canon.parent()?;
        if parent.join("contract").is_dir() && parent.join("impl").is_dir() {
            return Some(parent.to_path_buf());
        }
    } else if is_component_dir(&canon) {
        return Some(canon);
    }
    None
}

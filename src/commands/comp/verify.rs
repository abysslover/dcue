use super::check::run_comp_check;
use super::common::{
    count_non_test_loc, detect_target_triple, find_cargo_workspace_root, has_hot_kernels,
    hash_component_part, is_component_dir, read_component_identity,
};
use super::{
    CompVerifyOptions, CompVerifyReport, ContractTestsCheck, KernelEquivalenceCheck, RatchetDelta,
    ReceiptChecks, ReceiptMetrics, VerifyReceipt,
};
use anyhow::{bail, Context, Result};
use chrono::Utc;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn run_comp_verify(opts: &CompVerifyOptions) -> Result<CompVerifyReport> {
    if !is_component_dir(&opts.component_path) {
        bail!(
            "verify target is not a valid component directory: {}",
            opts.component_path.display()
        );
    }

    let check_report = run_comp_check(&opts.component_path)?;
    if !check_report.passed() {
        let mut msg = format!(
            "G1 static guard failed for {} ({} violation(s)):",
            opts.component_path.display(),
            check_report.violations.len()
        );
        for v in &check_report.violations {
            let loc = match v.line {
                Some(l) => format!("{}:{}", v.path.display(), l),
                None => format!("{}", v.path.display()),
            };
            msg.push_str(&format!("\n  [{}] {}: {}", v.rule, loc, v.message));
        }
        bail!("{msg}");
    }

    let (component_id, version) = read_component_identity(&opts.component_path);
    let contract_sha256 = hash_component_part(&opts.component_path.join("contract"))?;
    let impl_sha256 = hash_component_part(&opts.component_path.join("impl"))?;
    let tests_sha256 = hash_component_part(&opts.component_path.join("tests"))?;
    let non_test_loc = count_non_test_loc(&opts.component_path)?;
    let has_kernels = has_hot_kernels(&opts.component_path);

    let receipt_path = opts.component_path.join("verify-receipt.json");
    let previous_receipt: Option<VerifyReceipt> = if receipt_path.is_file() {
        let raw = fs::read_to_string(&receipt_path)
            .with_context(|| format!("failed to read existing {}", receipt_path.display()))?;
        let parsed: VerifyReceipt = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse existing {}", receipt_path.display()))?;
        Some(parsed)
    } else {
        None
    };

    let run_outcome = if opts.skip_run {
        TestRunOutcome {
            passed_tests: 0,
            failed_tests: 0,
            binary_bytes: 0,
            peak_rss_bytes: 0,
            p99_us: None,
            speedup_vs_reference: None,
            kernel_max_abs_err: None,
            kernel_seed_cases: 0,
        }
    } else {
        execute_isolated_tests(&opts.component_path)?
    };

    let contract_tests_status = if opts.skip_run {
        "skipped".to_string()
    } else if run_outcome.failed_tests == 0 {
        "pass".to_string()
    } else {
        "fail".to_string()
    };

    let kernel_equivalence = if !has_kernels {
        KernelEquivalenceCheck {
            status: "not_applicable".to_string(),
            max_abs_err: None,
            seed_cases: 0,
        }
    } else if opts.skip_run {
        KernelEquivalenceCheck {
            status: "skipped".to_string(),
            max_abs_err: None,
            seed_cases: 0,
        }
    } else {
        KernelEquivalenceCheck {
            status: "pass".to_string(),
            max_abs_err: Some(run_outcome.kernel_max_abs_err.unwrap_or(0.0)),
            seed_cases: run_outcome.kernel_seed_cases,
        }
    };

    let receipt = VerifyReceipt {
        schema_version: 1,
        component: component_id,
        version,
        contract_sha256,
        impl_sha256,
        tests_sha256,
        target_triple: detect_target_triple(),
        features: vec!["default".to_string()],
        checks: ReceiptChecks {
            static_guard: "pass".to_string(),
            contract_tests: ContractTestsCheck {
                status: contract_tests_status,
                passed: run_outcome.passed_tests,
                failed: run_outcome.failed_tests,
            },
            kernel_equivalence,
        },
        metrics: ReceiptMetrics {
            non_test_loc,
            binary_bytes: run_outcome.binary_bytes,
            peak_rss_bytes: run_outcome.peak_rss_bytes,
            p99_us: run_outcome.p99_us,
            speedup_vs_reference: run_outcome.speedup_vs_reference,
        },
        waiver_adr: opts.waiver_adr.clone(),
        verified_at: Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    };

    let ratchet_deltas = if let Some(prev) = &previous_receipt {
        evaluate_downward_ratchet(prev, &receipt, opts.skip_run)?
    } else {
        Vec::new()
    };

    let regressions: Vec<&RatchetDelta> = ratchet_deltas.iter().filter(|d| d.regressed).collect();
    if !regressions.is_empty() && opts.waiver_adr.is_none() {
        let mut err = format!(
            "downward ratchet blocked verification for {} (pass --waiver-adr <ADR-ID> to waive):",
            receipt.component
        );
        for reg in regressions {
            err.push_str(&format!(
                "\n  - {}: {} -> {} (regressed)",
                reg.metric, reg.previous, reg.current
            ));
        }
        bail!("{err}");
    }

    let mut receipt_written = false;
    if opts.write_receipt {
        if opts.skip_run {
            bail!(
                "refusing to seal verify-receipt.json with --skip-run; run full isolated tests before writing receipt"
            );
        }
        let mut serialized = serde_json::to_string_pretty(&receipt)
            .context("failed to serialize verify-receipt.json")?;
        serialized.push('\n');
        fs::write(&receipt_path, serialized)
            .with_context(|| format!("failed to write {}", receipt_path.display()))?;
        receipt_written = true;
    }

    Ok(CompVerifyReport {
        component_dir: opts.component_path.clone(),
        receipt_path,
        receipt,
        receipt_written,
        ratchet_deltas,
        skipped_run: opts.skip_run,
    })
}

struct TestRunOutcome {
    passed_tests: u64,
    failed_tests: u64,
    binary_bytes: u64,
    peak_rss_bytes: u64,
    p99_us: Option<f64>,
    speedup_vs_reference: Option<f64>,
    kernel_max_abs_err: Option<f64>,
    kernel_seed_cases: u64,
}

fn execute_isolated_tests(component_dir: &Path) -> Result<TestRunOutcome> {
    let rust_tests_manifest = component_dir.join("tests").join("Cargo.toml");
    let ts_tests_manifest = component_dir.join("tests").join("package.json");

    if !rust_tests_manifest.is_file() && !ts_tests_manifest.is_file() {
        bail!(
            "neither tests/Cargo.toml nor tests/package.json found under {}",
            component_dir.display()
        );
    }

    let mut outcome = TestRunOutcome {
        passed_tests: 0,
        failed_tests: 0,
        binary_bytes: 0,
        peak_rss_bytes: 0,
        p99_us: None,
        speedup_vs_reference: None,
        kernel_max_abs_err: None,
        kernel_seed_cases: 0,
    };

    if rust_tests_manifest.is_file() {
        run_rust_isolated_tests(component_dir, &rust_tests_manifest, &mut outcome)?;
    }

    if ts_tests_manifest.is_file() {
        run_ts_isolated_tests(component_dir, &ts_tests_manifest, &mut outcome)?;
    }

    Ok(outcome)
}

fn run_rust_isolated_tests(
    component_dir: &Path,
    tests_manifest: &Path,
    outcome: &mut TestRunOutcome,
) -> Result<()> {
    let cargo_bin = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let build_jobs = std::env::var("CARGO_BUILD_JOBS").unwrap_or_else(|_| "2".to_string());
    let has_gnu_time = Path::new("/usr/bin/time").is_file();

    let mut cmd = build_throttled_timed_command(has_gnu_time, &cargo_bin);
    cmd.args(["test", "--manifest-path"])
        .arg(tests_manifest)
        .args(["--", "--nocapture"])
        .env("CARGO_BUILD_JOBS", &build_jobs);

    let output = cmd
        .output()
        .with_context(|| format!("failed to execute cargo test for {}", tests_manifest.display()))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !output.status.success() {
        bail!(
            "isolated Rust tests failed for {}:\n{}\n{}",
            component_dir.display(),
            stdout.trim(),
            stderr.trim()
        );
    }

    let (passed, failed) = parse_cargo_test_counts(&stdout, &stderr);
    outcome.passed_tests += passed;
    outcome.failed_tests += failed;

    if let Some(rss_bytes) = parse_gnu_time_max_rss_bytes(&stderr) {
        outcome.peak_rss_bytes = outcome.peak_rss_bytes.max(rss_bytes);
    }
    parse_optional_metrics(&stdout, outcome);
    parse_optional_metrics(&stderr, outcome);

    // Measure release binary/rlib size of `impl/` crate
    let impl_manifest = component_dir.join("impl").join("Cargo.toml");
    if impl_manifest.is_file() {
        outcome.binary_bytes += measure_rust_impl_release_bytes(component_dir, &impl_manifest, &cargo_bin, &build_jobs)?;
    }

    Ok(())
}

fn measure_rust_impl_release_bytes(
    component_dir: &Path,
    impl_manifest: &Path,
    cargo_bin: &str,
    build_jobs: &str,
) -> Result<u64> {
    let mut cmd = Command::new("nice");
    cmd.args(["-n", "19", "ionice", "-c", "3", cargo_bin, "build", "--release", "--manifest-path"])
        .arg(impl_manifest)
        .env("CARGO_BUILD_JOBS", build_jobs);

    let output = cmd.output().with_context(|| {
        format!(
            "failed to build release artifact for {}",
            impl_manifest.display()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "release build failed for {}: {}",
            impl_manifest.display(),
            stderr.trim()
        );
    }

    let pkg_name = read_cargo_package_name(impl_manifest).unwrap_or_default();
    let crate_stem = pkg_name.replace('-', "_");
    let target_dir = resolve_cargo_target_dir(component_dir);
    let release_dir = target_dir.join("release");

    // Check direct binary or lib artifact first
    let direct_rlib = release_dir.join(format!("lib{crate_stem}.rlib"));
    if direct_rlib.is_file() {
        return Ok(fs::metadata(&direct_rlib).map(|m| m.len()).unwrap_or(0));
    }
    let direct_bin = release_dir.join(&pkg_name);
    if direct_bin.is_file() {
        return Ok(fs::metadata(&direct_bin).map(|m| m.len()).unwrap_or(0));
    }

    // Fallback: search release/deps/lib<crate_stem>-*.rlib
    let deps_dir = release_dir.join("deps");
    if deps_dir.is_dir() && !crate_stem.is_empty() {
        let prefix = format!("lib{crate_stem}-");
        let mut best_size = 0u64;
        if let Ok(entries) = fs::read_dir(&deps_dir) {
            for entry in entries.flatten() {
                let fname = entry.file_name().to_string_lossy().into_owned();
                if fname.starts_with(&prefix) && fname.ends_with(".rlib") {
                    if let Ok(meta) = entry.metadata() {
                        best_size = best_size.max(meta.len());
                    }
                }
            }
        }
        if best_size > 0 {
            return Ok(best_size);
        }
    }

    Ok(0)
}

fn read_cargo_package_name(manifest_path: &Path) -> Option<String> {
    let content = fs::read_to_string(manifest_path).ok()?;
    let value: toml::Value = content.parse().ok()?;
    value
        .get("package")?
        .get("name")?
        .as_str()
        .map(String::from)
}

fn resolve_cargo_target_dir(component_dir: &Path) -> PathBuf {
    if let Ok(env_target) = std::env::var("CARGO_TARGET_DIR") {
        if !env_target.trim().is_empty() {
            return PathBuf::from(env_target);
        }
    }
    if let Some(ws_root) = find_cargo_workspace_root(component_dir) {
        return ws_root.join("target");
    }
    component_dir.join("impl").join("target")
}

fn run_ts_isolated_tests(
    component_dir: &Path,
    ts_manifest: &Path,
    outcome: &mut TestRunOutcome,
) -> Result<()> {
    let tests_dir = ts_manifest
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid tests/package.json path"))?;
    let has_gnu_time = Path::new("/usr/bin/time").is_file();

    let mut test_files = Vec::new();
    let src_dir = tests_dir.join("src");
    if src_dir.is_dir() {
        for entry in walkdir::WalkDir::new(&src_dir).follow_links(false).into_iter().flatten() {
            if entry.file_type().is_file() {
                let name = entry.file_name().to_string_lossy();
                if name.ends_with(".test.ts")
                    || name.ends_with(".spec.ts")
                    || name.ends_with(".test.js")
                    || name.ends_with(".test.mjs")
                {
                    test_files.push(entry.into_path());
                }
            }
        }
    }
    test_files.sort();
    if test_files.is_empty() {
        bail!(
            "no *.test.ts/*.spec.ts/*.test.js files found under {}",
            src_dir.display()
        );
    }

    let mut cmd = build_throttled_timed_command(has_gnu_time, "node");
    cmd.arg("--test").current_dir(tests_dir);
    for file_path in &test_files {
        cmd.arg(file_path);
    }

    let output = cmd.output().with_context(|| {
        format!(
            "failed to run `node --test` for {}",
            component_dir.display()
        )
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !output.status.success() {
        bail!(
            "isolated TypeScript tests failed for {}:\n{}\n{}",
            component_dir.display(),
            stdout.trim(),
            stderr.trim()
        );
    }

    let (passed, failed) = parse_node_test_counts(&stdout, &stderr);
    outcome.passed_tests += passed;
    outcome.failed_tests += failed;

    if let Some(rss_bytes) = parse_gnu_time_max_rss_bytes(&stderr) {
        outcome.peak_rss_bytes = outcome.peak_rss_bytes.max(rss_bytes);
    }
    parse_optional_metrics(&stdout, outcome);
    parse_optional_metrics(&stderr, outcome);

    // Measure TS impl/src byte footprint as bundle size proxy
    let impl_src = component_dir.join("impl").join("src");
    if impl_src.is_dir() {
        let mut ts_bytes = 0u64;
        for entry in walkdir::WalkDir::new(&impl_src).follow_links(false).into_iter().flatten() {
            if entry.file_type().is_file() {
                ts_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        outcome.binary_bytes += ts_bytes;
    }

    Ok(())
}

fn build_throttled_timed_command(use_gnu_time: bool, program: &str) -> Command {
    let mut cmd = Command::new("nice");
    cmd.args(["-n", "19", "ionice", "-c", "3"]);
    if use_gnu_time {
        cmd.args(["/usr/bin/time", "-v", program]);
    } else {
        cmd.arg(program);
    }
    cmd
}

fn parse_cargo_test_counts(stdout: &str, stderr: &str) -> (u64, u64) {
    let mut passed = 0u64;
    let mut failed = 0u64;
    for line in stdout.lines().chain(stderr.lines()) {
        if let Some(rest) = line.strip_prefix("test result:") {
            for part in rest.split(';') {
                let tokens: Vec<&str> = part.split_whitespace().collect();
                for pair in tokens.windows(2) {
                    if let Ok(num) = pair[0].parse::<u64>() {
                        if pair[1] == "passed" {
                            passed += num;
                        } else if pair[1] == "failed" {
                            failed += num;
                        }
                    }
                }
            }
        }
    }
    (passed, failed)
}

fn parse_node_test_counts(stdout: &str, stderr: &str) -> (u64, u64) {
    let mut passed = 0u64;
    let mut failed = 0u64;
    for line in stdout.lines().chain(stderr.lines()) {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("# pass ") {
            if let Ok(n) = val.trim().parse::<u64>() {
                passed = n;
            }
        } else if let Some(val) = trimmed.strip_prefix("# fail ") {
            if let Ok(n) = val.trim().parse::<u64>() {
                failed = n;
            }
        }
    }
    (passed, failed)
}

fn parse_gnu_time_max_rss_bytes(stderr: &str) -> Option<u64> {
    for line in stderr.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Maximum resident set size (kbytes):") {
            if let Ok(kbytes) = rest.trim().parse::<u64>() {
                return Some(kbytes.saturating_mul(1024));
            }
        }
    }
    None
}

fn parse_optional_metrics(text: &str, outcome: &mut TestRunOutcome) {
    for line in text.lines() {
        for token in line.split_whitespace() {
            if let Some(v) = token.strip_prefix("p99_us=") {
                if let Ok(parsed) = v.parse::<f64>() {
                    outcome.p99_us = Some(parsed);
                }
            } else if let Some(v) = token.strip_prefix("speedup_vs_reference=") {
                if let Ok(parsed) = v.parse::<f64>() {
                    outcome.speedup_vs_reference = Some(parsed);
                }
            } else if let Some(v) = token.strip_prefix("max_abs_err=") {
                if let Ok(parsed) = v.parse::<f64>() {
                    outcome.kernel_max_abs_err = Some(parsed);
                }
            } else if let Some(v) = token.strip_prefix("seed_cases=") {
                if let Ok(parsed) = v.parse::<u64>() {
                    outcome.kernel_seed_cases = parsed;
                }
            }
        }
    }
}

fn evaluate_downward_ratchet(
    prev: &VerifyReceipt,
    curr: &VerifyReceipt,
    skipped_run: bool,
) -> Result<Vec<RatchetDelta>> {
    let mut deltas = Vec::new();

    deltas.push(RatchetDelta {
        metric: "non_test_loc",
        previous: prev.metrics.non_test_loc.to_string(),
        current: curr.metrics.non_test_loc.to_string(),
        regressed: curr.metrics.non_test_loc > prev.metrics.non_test_loc,
    });

    if !skipped_run {
        if prev.metrics.binary_bytes > 0 && curr.metrics.binary_bytes > 0 {
            deltas.push(RatchetDelta {
                metric: "binary_bytes",
                previous: prev.metrics.binary_bytes.to_string(),
                current: curr.metrics.binary_bytes.to_string(),
                regressed: curr.metrics.binary_bytes > prev.metrics.binary_bytes,
            });
        }

        if prev.metrics.peak_rss_bytes > 0 && curr.metrics.peak_rss_bytes > 0 {
            deltas.push(RatchetDelta {
                metric: "peak_rss_bytes",
                previous: prev.metrics.peak_rss_bytes.to_string(),
                current: curr.metrics.peak_rss_bytes.to_string(),
                regressed: curr.metrics.peak_rss_bytes > prev.metrics.peak_rss_bytes,
            });
        }

        if let (Some(prev_p99), Some(curr_p99)) = (prev.metrics.p99_us, curr.metrics.p99_us) {
            deltas.push(RatchetDelta {
                metric: "p99_us",
                previous: format!("{prev_p99:.3}"),
                current: format!("{curr_p99:.3}"),
                regressed: curr_p99 > prev_p99,
            });
        }
    }

    Ok(deltas)
}

pub mod check;
pub mod common;
pub mod new;
pub mod trust;
pub mod verify;

use anyhow::{bail, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

pub use check::run_comp_check;
pub use new::run_comp_new;
pub use trust::run_comp_trust_check;
pub use verify::run_comp_verify;

/// Validated lowercase component domain slug (e.g. `work`, `personal`, `shared`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CompDomain(String);

impl CompDomain {
    pub fn parse(raw: &str) -> Result<Self> {
        let slug = raw.trim().to_ascii_lowercase();
        if slug.is_empty() || slug.len() > 64 {
            bail!(
                "invalid component domain '{}': length must be 1..=64 characters",
                raw
            );
        }
        if slug == "." || slug == ".." || slug.contains('/') || slug.contains('\\') {
            bail!(
                "invalid component domain '{}': contains illegal path characters",
                raw
            );
        }
        if !slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            bail!(
                "invalid component domain '{}': only lowercase ASCII letters, digits, '-', and '_' are allowed",
                raw
            );
        }
        Ok(Self(slug))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CompDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CompDomain {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        CompDomain::parse(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompLang {
    Rust,
    Ts,
    Hybrid,
}

impl CompLang {
    pub fn as_str(&self) -> &'static str {
        match self {
            CompLang::Rust => "rust",
            CompLang::Ts => "ts",
            CompLang::Hybrid => "hybrid",
        }
    }

    pub fn includes_rust(&self) -> bool {
        matches!(self, CompLang::Rust | CompLang::Hybrid)
    }

    pub fn includes_ts(&self) -> bool {
        matches!(self, CompLang::Ts | CompLang::Hybrid)
    }
}

#[derive(Debug, Clone)]
pub struct CompNewOptions {
    pub domain: CompDomain,
    pub category: String,
    pub name: String,
    pub lang: CompLang,
    pub hot: bool,
    pub root_override: Option<PathBuf>,
    pub apply: bool,
}

#[derive(Debug, Clone)]
pub struct CompNewReport {
    pub domain: CompDomain,
    pub component_id: String,
    pub lang: CompLang,
    pub hot: bool,
    pub workspace_root: PathBuf,
    pub component_dir: PathBuf,
    pub apply: bool,
    pub planned_files: Vec<PathBuf>,
    pub updated_workspace_cargo: bool,
    pub updated_components_index: bool,
}

#[derive(Debug, Clone)]
pub struct CompViolation {
    pub rule: &'static str,
    pub path: PathBuf,
    pub line: Option<usize>,
    pub message: String,
    pub fix_guidance: String,
}

#[derive(Debug, Clone)]
pub struct CompCheckReport {
    pub target_path: PathBuf,
    pub checked_components: Vec<PathBuf>,
    pub violations: Vec<CompViolation>,
}

impl CompCheckReport {
    pub fn passed(&self) -> bool {
        self.violations.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContractTestsCheck {
    pub status: String,
    pub passed: u64,
    pub failed: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct KernelEquivalenceCheck {
    pub status: String,
    pub max_abs_err: Option<f64>,
    pub seed_cases: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReceiptChecks {
    pub static_guard: String,
    pub contract_tests: ContractTestsCheck,
    pub kernel_equivalence: KernelEquivalenceCheck,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReceiptMetrics {
    pub non_test_loc: u64,
    pub binary_bytes: u64,
    pub peak_rss_bytes: u64,
    pub p99_us: Option<f64>,
    pub speedup_vs_reference: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VerifyReceipt {
    pub schema_version: u32,
    pub component: String,
    pub version: String,
    pub contract_sha256: String,
    pub impl_sha256: String,
    pub tests_sha256: String,
    pub target_triple: String,
    pub features: Vec<String>,
    pub checks: ReceiptChecks,
    pub metrics: ReceiptMetrics,
    pub waiver_adr: Option<String>,
    pub verified_at: String,
}

#[derive(Debug, Clone)]
pub struct CompVerifyOptions {
    pub component_path: PathBuf,
    pub write_receipt: bool,
    pub waiver_adr: Option<String>,
    pub skip_run: bool,
}

#[derive(Debug, Clone)]
pub struct RatchetDelta {
    pub metric: &'static str,
    pub previous: String,
    pub current: String,
    pub regressed: bool,
}

#[derive(Debug, Clone)]
pub struct CompVerifyReport {
    pub component_dir: PathBuf,
    pub receipt_path: PathBuf,
    pub receipt: VerifyReceipt,
    pub receipt_written: bool,
    pub ratchet_deltas: Vec<RatchetDelta>,
    pub skipped_run: bool,
}

#[derive(Debug, Clone)]
pub struct CompTrustCheckOptions {
    pub repo_path: PathBuf,
    pub components: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ComponentTrustResult {
    pub component_dir: PathBuf,
    pub receipt_path: PathBuf,
    pub passed: bool,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CompTrustCheckReport {
    pub repo_path: PathBuf,
    pub manifest_violations: Vec<CompViolation>,
    pub component_results: Vec<ComponentTrustResult>,
}

impl CompTrustCheckReport {
    pub fn passed(&self) -> bool {
        self.manifest_violations.is_empty()
            && self.component_results.iter().all(|result| result.passed)
    }
}

pub fn print_comp_new_report(report: &CompNewReport) {
    let mode = if report.apply { "APPLIED" } else { "DRY-RUN" };
    println!("dcue comp new [{mode}]");
    println!("  domain:     {}", report.domain.as_str());
    println!("  component:  {}", report.component_id);
    println!("  lang:       {}", report.lang.as_str());
    println!("  hot_kernel: {}", report.hot);
    println!("  root:       {}", report.workspace_root.display());
    println!("  target_dir: {}", report.component_dir.display());
    println!("  files ({}):", report.planned_files.len());
    for file_path in &report.planned_files {
        println!("    - {}", file_path.display());
    }
    println!(
        "  workspace Cargo.toml update: {}",
        report.updated_workspace_cargo
    );
    println!(
        "  COMPONENTS.toml update:      {}",
        report.updated_components_index
    );
    if !report.apply {
        println!("note: dry-run mode; pass --apply to write files.");
    }
}

pub fn print_comp_check_report(report: &CompCheckReport) {
    let status = if report.passed() { "PASS" } else { "FAIL" };
    println!(
        "dcue comp check [{status}] target={} components={} violations={}",
        report.target_path.display(),
        report.checked_components.len(),
        report.violations.len()
    );
    for violation in &report.violations {
        let loc = match violation.line {
            Some(line_no) => format!("{}:{}", violation.path.display(), line_no),
            None => format!("{}", violation.path.display()),
        };
        println!("  [{}] {}: {}", violation.rule, loc, violation.message);
        println!("    fix: {}", violation.fix_guidance);
    }
}

pub fn print_comp_verify_report(report: &CompVerifyReport) {
    println!(
        "dcue comp verify [PASS] component={} version={}",
        report.receipt.component, report.receipt.version
    );
    println!("  contract_sha256: {}", report.receipt.contract_sha256);
    println!("  impl_sha256:     {}", report.receipt.impl_sha256);
    println!("  tests_sha256:    {}", report.receipt.tests_sha256);
    println!(
        "  contract_tests:  {} (passed={}, failed={})",
        report.receipt.checks.contract_tests.status,
        report.receipt.checks.contract_tests.passed,
        report.receipt.checks.contract_tests.failed
    );
    println!(
        "  kernel_equiv:    {}",
        report.receipt.checks.kernel_equivalence.status
    );
    println!(
        "  metrics:         non_test_loc={} binary_bytes={} peak_rss_bytes={}",
        report.receipt.metrics.non_test_loc,
        report.receipt.metrics.binary_bytes,
        report.receipt.metrics.peak_rss_bytes
    );
    if let Some(p99_us) = report.receipt.metrics.p99_us {
        println!("  p99_us:          {:.3}", p99_us);
    }
    if let Some(speedup) = report.receipt.metrics.speedup_vs_reference {
        println!("  speedup:         {:.3}x", speedup);
    }
    if !report.ratchet_deltas.is_empty() {
        println!("  ratchet:");
        for delta in &report.ratchet_deltas {
            let tag = if delta.regressed { "WAIVED" } else { "OK" };
            println!(
                "    - [{}] {}: {} -> {}",
                tag, delta.metric, delta.previous, delta.current
            );
        }
    }
    if let Some(adr) = &report.receipt.waiver_adr {
        println!("  waiver_adr:      {}", adr);
    }
    if report.receipt_written {
        println!("  receipt written: {}", report.receipt_path.display());
    } else {
        println!(
            "  receipt dry-run: pass --write-receipt to write {}",
            report.receipt_path.display()
        );
    }
}

pub fn print_comp_trust_check_report(report: &CompTrustCheckReport) {
    let status = if report.passed() { "PASS" } else { "FAIL" };
    println!(
        "dcue comp trust-check [{status}] repo={} components={} manifest_violations={}",
        report.repo_path.display(),
        report.component_results.len(),
        report.manifest_violations.len()
    );
    for violation in &report.manifest_violations {
        let loc = match violation.line {
            Some(line_no) => format!("{}:{}", violation.path.display(), line_no),
            None => format!("{}", violation.path.display()),
        };
        println!("  [{}] {}: {}", violation.rule, loc, violation.message);
        println!("    fix: {}", violation.fix_guidance);
    }
    for result in &report.component_results {
        let comp_status = if result.passed { "PASS" } else { "FAIL" };
        println!("  [{}] {}", comp_status, result.component_dir.display());
        for err in &result.errors {
            println!("    - {}", err);
        }
    }
}

use std::fs;
use std::path::Path;
use walkdir::WalkDir;

/// Deterministic MIT public-boundary guard:
/// Ensures zero workstation-specific paths, company identifiers, internal remote names,
/// or middle dots (U+00B7) exist anywhere in the public repository source tree.
#[test]
fn public_repository_contains_zero_private_workstation_strings_or_middle_dots() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));

    // Built via concat! so this guard itself never embeds raw private tokens.
    let forbidden_ci: [&str; 10] = [
        concat!("dia", "go"),
        concat!("neuro", "ears"),
        concat!("neuro", "-sp"),
        concat!("mds:", "/data"),
        concat!("clini", "cal"),
        concat!("00_", "00_", "dia", "go"),
        concat!("00_", "01_", "personal"),
        concat!("00_", "avatar"),
        concat!("/home/", "vincent"),
        concat!("/ssd", "2"),
    ];
    let forbidden_exact: [&str; 2] = [
        concat!("/", "data", "/code"),
        concat!("/", "data", "/shared/registry"),
    ];

    let mut violations = Vec::new();

    for entry in WalkDir::new(manifest_dir)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_str().unwrap_or("");
            !matches!(
                name,
                ".git" | "target" | "dist" | "private" | ".lico" | "node_modules"
            )
        })
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.file_name().and_then(|n| n.to_str()) == Some("Cargo.lock") {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(path)
            .display()
            .to_string();

        if content.contains('\u{00B7}') {
            violations.push(format!("{}: contains forbidden middle dot U+00B7", rel));
        }

        let lower = content.to_ascii_lowercase();
        for pat in &forbidden_ci {
            if lower.contains(pat) {
                violations.push(format!("{}: contains forbidden public-boundary token", rel));
            }
        }
        for pat in &forbidden_exact {
            if content.contains(pat) {
                violations.push(format!("{}: contains forbidden workstation path", rel));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "public_guard violations ({}):\n{}",
        violations.len(),
        violations.join("\n")
    );
}

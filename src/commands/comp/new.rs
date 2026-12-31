use super::common::{validate_category, validate_kebab_name};
use super::{CompNewOptions, CompNewReport};
use crate::registry::RuntimeContext;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

pub fn resolve_component_root(ctx: Option<&RuntimeContext>, domain: &str) -> Option<PathBuf> {
    if let Some(ctx) = ctx {
        if let Some(spec) = ctx
            .policy
            .catalog
            .component_roots
            .iter()
            .find(|r| r.domain.eq_ignore_ascii_case(domain))
        {
            return Some(ctx.resolve_warm_path(&spec.path));
        }
        if domain.eq_ignore_ascii_case("shared") {
            return Some(ctx.warm_root.join("shared/components"));
        }
        return Some(ctx.warm_root.join("components").join(domain));
    }
    None
}

pub fn run_comp_new(ctx: Option<&RuntimeContext>, opts: &CompNewOptions) -> Result<CompNewReport> {
    validate_category(&opts.category)?;
    validate_kebab_name(&opts.name)?;

    let workspace_root = match &opts.root_override {
        Some(r) => r.clone(),
        None => resolve_component_root(ctx, opts.domain.as_str()).ok_or_else(|| {
            anyhow::anyhow!(
                "no component root configured for domain '{}'; pass --root <dir> or configure [[catalog.component_roots]] in policy.toml",
                opts.domain
            )
        })?,
    };
    if !workspace_root.is_dir() {
        bail!(
            "component workspace root does not exist: {} (pass --root to override)",
            workspace_root.display()
        );
    }

    let component_id = format!("{}/{}", opts.category, opts.name);
    let component_dir = workspace_root.join(&opts.category).join(&opts.name);
    if component_dir.exists() {
        bail!(
            "component directory already exists: {}",
            component_dir.display()
        );
    }

    let workspace_cargo_path = workspace_root.join("Cargo.toml");
    let workspace_has_lints = workspace_cargo_path
        .is_file()
        .then(|| fs::read_to_string(&workspace_cargo_path).ok())
        .flatten()
        .map(|text| text.contains("[workspace.lints"))
        .unwrap_or(false);

    let files = build_scaffold_files(&component_dir, opts, workspace_has_lints);
    let planned_files: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();

    let updated_workspace_cargo = opts.lang.includes_rust() && workspace_cargo_path.is_file();
    let components_index_path = workspace_root.join("COMPONENTS.toml");
    let updated_components_index = components_index_path.is_file();

    if opts.apply {
        for (path, content) in &files {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create dir {}", parent.display()))?;
            }
            fs::write(path, content)
                .with_context(|| format!("failed to write {}", path.display()))?;
        }

        if updated_workspace_cargo {
            update_workspace_cargo_toml(&workspace_cargo_path, &component_id, &opts.name, opts.hot)?;
        }

        if updated_components_index {
            update_components_index(
                &components_index_path,
                &component_id,
                &opts.category,
                &opts.name,
                opts.lang.as_str(),
                opts.hot,
            )?;
        }
    }

    Ok(CompNewReport {
        domain: opts.domain.clone(),
        component_id,
        lang: opts.lang,
        hot: opts.hot,
        workspace_root,
        component_dir,
        apply: opts.apply,
        planned_files,
        updated_workspace_cargo,
        updated_components_index,
    })
}

fn build_scaffold_files(
    component_dir: &Path,
    opts: &CompNewOptions,
    workspace_has_lints: bool,
) -> Vec<(PathBuf, String)> {
    let mut files = Vec::new();
    let crate_base = opts.name.as_str();
    let rust_ident = opts.name.replace('-', "_");
    let contract_pkg = format!("{crate_base}-contract");
    let impl_pkg = format!("{crate_base}-impl");
    let tests_pkg = format!("{crate_base}-tests");
    let contract_ident = format!("{rust_ident}_contract");
    let impl_ident = format!("{rust_ident}_impl");
    let lints_block = if workspace_has_lints {
        "\n[lints]\nworkspace = true\n"
    } else {
        ""
    };

    if opts.lang.includes_rust() {
        let contract_cargo = format!(
            "[package]\nname = \"{contract_pkg}\"\nversion = \"0.0.1\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\n{lints_block}"
        );
        let contract_lib = "\
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContractError {
    EmptyInput,
}

pub trait ComponentProcessor {
    fn process_bytes(&self, input_bytes: &[u8]) -> Result<usize, ContractError>;
}
"
        .to_string();

        let impl_features = if opts.hot {
            "\n[features]\ndefault = []\nsimd = []\n"
        } else {
            ""
        };
        let impl_cargo = format!(
            "[package]\nname = \"{impl_pkg}\"\nversion = \"0.0.1\"\nedition = \"2024\"\npublish = false\n{impl_features}\n[dependencies]\n{contract_pkg} = {{ path = \"../contract\" }}\n{lints_block}"
        );

        let impl_lib = if opts.hot {
            format!(
                "pub mod kernels;\n\nuse {contract_ident}::{{ComponentProcessor, ContractError}};\n\n#[derive(Debug, Default, Clone, Copy)]\npub struct DefaultProcessor;\n\nimpl DefaultProcessor {{\n    pub fn reference_process_bytes(&self, input_bytes: &[u8]) -> Result<usize, ContractError> {{\n        if input_bytes.is_empty() {{\n            return Err(ContractError::EmptyInput);\n        }}\n        Ok(kernels::reference_checksum_bytes(input_bytes))\n    }}\n}}\n\nimpl ComponentProcessor for DefaultProcessor {{\n    fn process_bytes(&self, input_bytes: &[u8]) -> Result<usize, ContractError> {{\n        if input_bytes.is_empty() {{\n            return Err(ContractError::EmptyInput);\n        }}\n        Ok(kernels::accelerated_checksum_bytes(input_bytes))\n    }}\n}}\n"
            )
        } else {
            format!(
                "use {contract_ident}::{{ComponentProcessor, ContractError}};\n\n#[derive(Debug, Default, Clone, Copy)]\npub struct DefaultProcessor;\n\nimpl ComponentProcessor for DefaultProcessor {{\n    fn process_bytes(&self, input_bytes: &[u8]) -> Result<usize, ContractError> {{\n        if input_bytes.is_empty() {{\n            return Err(ContractError::EmptyInput);\n        }}\n        Ok(input_bytes.len())\n    }}\n}}\n"
            )
        };

        let tests_cargo = format!(
            "[package]\nname = \"{tests_pkg}\"\nversion = \"0.0.1\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\n{contract_pkg} = {{ path = \"../contract\" }}\n{impl_pkg} = {{ path = \"../impl\" }}\n{lints_block}"
        );
        let tests_lib = if opts.hot {
            format!(
                "#[cfg(test)]\nmod contract_tests {{\n    use {contract_ident}::{{ComponentProcessor, ContractError}};\n    use {impl_ident}::DefaultProcessor;\n\n    #[test]\n    fn rejects_empty_input() {{\n        let processor = DefaultProcessor;\n        assert_eq!(processor.process_bytes(&[]), Err(ContractError::EmptyInput));\n    }}\n\n    #[test]\n    fn matches_reference_kernel_across_seeded_cases() {{\n        let processor = DefaultProcessor;\n        for case_len in 1usize..=64 {{\n            let sample: Vec<u8> = (0..case_len).map(|idx| (idx as u8).wrapping_mul(31)).collect();\n            let accel = processor.process_bytes(&sample).expect(\"non-empty input\");\n            let reference = processor\n                .reference_process_bytes(&sample)\n                .expect(\"non-empty input\");\n            assert_eq!(accel, reference);\n        }}\n    }}\n}}\n"
            )
        } else {
            format!(
                "#[cfg(test)]\nmod contract_tests {{\n    use {contract_ident}::{{ComponentProcessor, ContractError}};\n    use {impl_ident}::DefaultProcessor;\n\n    #[test]\n    fn rejects_empty_input() {{\n        let processor = DefaultProcessor;\n        assert_eq!(processor.process_bytes(&[]), Err(ContractError::EmptyInput));\n    }}\n\n    #[test]\n    fn processes_non_empty_payload() {{\n        let processor = DefaultProcessor;\n        assert_eq!(processor.process_bytes(b\"hello\"), Ok(5));\n    }}\n}}\n"
            )
        };

        files.push((component_dir.join("contract/Cargo.toml"), contract_cargo));
        files.push((component_dir.join("contract/src/lib.rs"), contract_lib));
        files.push((component_dir.join("impl/Cargo.toml"), impl_cargo));
        files.push((component_dir.join("impl/src/lib.rs"), impl_lib));
        if opts.hot {
            let kernels_mod = "\
/// Pure-safe scalar reference implementation required by Gate 2.
pub fn reference_checksum_bytes(input_bytes: &[u8]) -> usize {
    input_bytes
        .iter()
        .fold(0usize, |acc, &byte| acc.wrapping_add(usize::from(byte)))
}

/// Accelerated kernel entrypoint (Gate 1: isolated inside `impl/src/kernels/`).
/// Replace body with feature-gated SIMD/ASM/CUDA implementation once benchmarked.
pub fn accelerated_checksum_bytes(input_bytes: &[u8]) -> usize {
    reference_checksum_bytes(input_bytes)
}
"
            .to_string();
            files.push((component_dir.join("impl/src/kernels/mod.rs"), kernels_mod));
        }
        files.push((component_dir.join("tests/Cargo.toml"), tests_cargo));
        files.push((component_dir.join("tests/src/lib.rs"), tests_lib));
    }

    if opts.lang.includes_ts() {
        let scope = format!("@{}", opts.domain.as_str());
        let contract_pkg_json = format!(
            "{{\n  \"name\": \"{scope}/{crate_base}-contract\",\n  \"version\": \"0.0.1\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"exports\": \"./src/index.ts\"\n}}\n"
        );
        let impl_pkg_json = format!(
            "{{\n  \"name\": \"{scope}/{crate_base}-impl\",\n  \"version\": \"0.0.1\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"exports\": \"./src/index.ts\"\n}}\n"
        );
        let tests_pkg_json = format!(
            "{{\n  \"name\": \"{scope}/{crate_base}-tests\",\n  \"version\": \"0.0.1\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"scripts\": {{\n    \"test\": \"node --test ./src/contract.test.ts\"\n  }}\n}}\n"
        );
        let tsconfig = "\
{
  \"compilerOptions\": {
    \"target\": \"ES2023\",
    \"module\": \"NodeNext\",
    \"moduleResolution\": \"NodeNext\",
    \"strict\": true,
    \"noUncheckedIndexedAccess\": true,
    \"erasableSyntaxOnly\": true,
    \"noEmit\": true
  },
  \"include\": [\"src/**/*.ts\"]
}
"
        .to_string();
        let contract_ts = "\
export interface ComponentResult {
  readonly byteCount: number;
}

export interface ComponentProcessor {
  processBytes(inputBytes: Uint8Array): ComponentResult;
}
"
        .to_string();
        let impl_ts = "\
import type { ComponentProcessor, ComponentResult } from \"../../contract/src/index.ts\";

export function createProcessor(): ComponentProcessor {
  return {
    processBytes(inputBytes: Uint8Array): ComponentResult {
      if (inputBytes.byteLength === 0) {
        throw new Error(\"inputBytes must not be empty\");
      }
      return { byteCount: inputBytes.byteLength };
    },
  };
}
"
        .to_string();
        let tests_ts = "\
import assert from \"node:assert/strict\";
import test from \"node:test\";
import { createProcessor } from \"../../impl/src/index.ts\";

test(\"processes non-empty byte payload\", () => {
  const processor = createProcessor();
  const result = processor.processBytes(new Uint8Array([1, 2, 3]));
  assert.equal(result.byteCount, 3);
});

test(\"rejects empty byte payload\", () => {
  const processor = createProcessor();
  assert.throws(() => processor.processBytes(new Uint8Array([])));
});
"
        .to_string();

        files.push((component_dir.join("contract/package.json"), contract_pkg_json));
        files.push((component_dir.join("contract/tsconfig.json"), tsconfig.clone()));
        files.push((component_dir.join("contract/src/index.ts"), contract_ts));
        files.push((component_dir.join("impl/package.json"), impl_pkg_json));
        files.push((component_dir.join("impl/tsconfig.json"), tsconfig.clone()));
        files.push((component_dir.join("impl/src/index.ts"), impl_ts));
        files.push((component_dir.join("tests/package.json"), tests_pkg_json));
        files.push((component_dir.join("tests/tsconfig.json"), tsconfig));
        files.push((component_dir.join("tests/src/contract.test.ts"), tests_ts));
    }

    files
}

fn update_workspace_cargo_toml(
    cargo_toml_path: &Path,
    component_id: &str,
    component_name: &str,
    hot: bool,
) -> Result<()> {
    let original = fs::read_to_string(cargo_toml_path)
        .with_context(|| format!("failed to read {}", cargo_toml_path.display()))?;

    let member_entries = [
        format!("{component_id}/contract"),
        format!("{component_id}/impl"),
        format!("{component_id}/tests"),
    ];
    let default_entries = [
        format!("{component_id}/contract"),
        format!("{component_id}/impl"),
    ];

    let mut updated = insert_toml_array_entries(&original, "members", &member_entries)?;
    if updated.contains("default-members") {
        updated = insert_toml_array_entries(&updated, "default-members", &default_entries)?;
    }

    if hot {
        let pkg_header = format!("[profile.release.package.{component_name}-impl]");
        if !updated.contains(&pkg_header) {
            if !updated.ends_with('\n') {
                updated.push('\n');
            }
            updated.push_str(&format!("\n{pkg_header}\nopt-level = 3\n"));
        }
    }

    fs::write(cargo_toml_path, updated)
        .with_context(|| format!("failed to update {}", cargo_toml_path.display()))?;
    Ok(())
}

fn insert_toml_array_entries(content: &str, key: &str, new_items: &[String]) -> Result<String> {
    let mut lines: Vec<String> = content.lines().map(String::from).collect();
    let had_trailing_newline = content.ends_with('\n');

    let mut key_line_idx = None;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(key) {
            let after_key = rest.trim_start();
            if let Some(after_eq) = after_key.strip_prefix('=') {
                if after_eq.trim_start().starts_with('[') {
                    key_line_idx = Some(idx);
                    break;
                }
            }
        }
    }

    let Some(start_idx) = key_line_idx else {
        bail!("workspace Cargo.toml is missing array key '{}'", key);
    };

    // Single-line array e.g. members = ["xtask"]
    if let Some(close_pos) = lines[start_idx].find(']') {
        let open_pos = lines[start_idx]
            .find('[')
            .ok_or_else(|| anyhow::anyhow!("malformed array for '{}'", key))?;
        let inner = lines[start_idx][open_pos + 1..close_pos].trim();
        let mut existing: Vec<String> = if inner.is_empty() {
            Vec::new()
        } else {
            inner
                .split(',')
                .map(|s| s.trim().trim_matches('"').to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        for item in new_items {
            if !existing.contains(item) {
                existing.push(item.clone());
            }
        }
        let mut replacement = vec![format!("{key} = [")];
        for item in existing {
            replacement.push(format!("  \"{item}\","));
        }
        replacement.push("]".to_string());
        lines.splice(start_idx..=start_idx, replacement);
    } else {
        let mut end_idx = None;
        for (idx, line) in lines.iter().enumerate().skip(start_idx + 1) {
            if line.trim_start().starts_with(']') {
                end_idx = Some(idx);
                break;
            }
        }
        let Some(close_idx) = end_idx else {
            bail!("unterminated array for '{}' in workspace Cargo.toml", key);
        };

        let existing_block = lines[start_idx..close_idx].join("\n");
        let mut to_insert = Vec::new();
        for item in new_items {
            let needle = format!("\"{item}\"");
            if !existing_block.contains(&needle) {
                to_insert.push(format!("  \"{item}\","));
            }
        }
        if !to_insert.is_empty() {
            lines.splice(close_idx..close_idx, to_insert);
        }
    }

    let mut out = lines.join("\n");
    if had_trailing_newline {
        out.push('\n');
    }
    Ok(out)
}

fn update_components_index(
    index_path: &Path,
    component_id: &str,
    category: &str,
    name: &str,
    lang: &str,
    hot: bool,
) -> Result<()> {
    let original = fs::read_to_string(index_path)
        .with_context(|| format!("failed to read {}", index_path.display()))?;

    let id_needle = format!("id = \"{component_id}\"");
    if original.contains(&id_needle) {
        return Ok(());
    }

    // Strip empty placeholder `components = []` before appending `[[components]]`
    let mut filtered_lines: Vec<&str> = original
        .lines()
        .filter(|line| {
            let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            compact != "components=[]"
        })
        .collect();
    while filtered_lines.last().map(|l| l.trim().is_empty()).unwrap_or(false) {
        filtered_lines.pop();
    }

    let mut updated = filtered_lines.join("\n");
    updated.push_str(&format!(
        "\n\n[[components]]\nid = \"{component_id}\"\ncategory = \"{category}\"\nname = \"{name}\"\nlang = \"{lang}\"\nhot_kernel = {hot}\nversion = \"0.0.1\"\n"
    ));

    fs::write(index_path, updated)
        .with_context(|| format!("failed to update {}", index_path.display()))?;
    Ok(())
}

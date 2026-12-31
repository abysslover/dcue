# dcue — Data / Directory / Discipline CUE

`dcue` is a lightweight, pure-Rust CLI providing **opinionated workspace rails** for agentic coding and local workstation data lifecycle management.

Instead of letting coding agents wander through deep `find` scans, scatter temporary files across OS `/tmp`, or drift in project layout, `dcue` gives every machine a clean, deterministic structure out of the box and connects directly to [Lico](https://github.com/abysslover/lico) via `~/.config/lico/catalog.json`.

## Features

- **One-Command Onboarding (`dcue setup`)**: Bootstraps `~/.config/dcue/config.toml`, a portable registry (`policy.toml`), initial `CATALOG.md` / `catalog.json`, and optional compact (`~300B`, `0600`, symlink-safe) Lico plugin wiring via `dcue setup --attach-lico --apply`.
- **Single-Binary Native GUI / CLI / `--web` Visualization**: Running `dcue` with no arguments opens the lightweight zero-dependency native desktop GUI window detached (non-blocking, with a one-line `dcue -h` hint and zero ports exposed), sharing the exact same 3-pane lazy-loading project tree, Hot/Warm storage tier bars, 10-kind filters, and relationship topology diagram as `dcue --web` (`dcue tree --json` and `--html` also available for Lico integration).
- **Sub-10ms Local Catalog (`dcue find` / `dcue catalog`)**: Replaces recursive `find` / broad `ls` with a shallowly indexed catalog across code projects, data workspaces, datasets, models, archives, components, reference repos, and runtimes, keeping restricted/sensitive paths strictly metadata-only.
- **Managed Project Workspaces (`dcue init` / `dcue path` / `dcue status` / `dcue doctor` / `dcue sync`)**: Separates code repos from hot/warm data workspaces (`inputs`, `runs`, `deliverables`, `scratch`, `cache`) with manifest drift detection and repair.
- **Safe Cache GC & Tiering (`dcue gc` / `dcue tier move` / `dcue archive`)**: Dry-run by default; cleans only reproducible caches while protecting active builds and scratch/deliverables.
- **2-Stage Reference Repo Hygiene (`dcue repo`)**: Evaluates external Git repositories in ephemeral scratch before promoting read-only reference clones into a topic-indexed central root.
- **3-Split Component Verification (`dcue comp`)**: Scaffolds `contract` / `impl` / `tests` components, enforces static guardrails, seals SHA-256 verification receipts with downward-only quality ratchets, and verifies consumer hermetic trust.

## Quick Start

```bash
# Build release binary (~1.8 MB)
cargo build --release --bin dcue

# Preview portable setup + Lico integration (dry-run by default)
dcue setup --code-root ~/projects --attach-lico

# Apply setup and build your initial catalog
dcue setup --code-root ~/projects --attach-lico --apply

# Launch default detached native desktop GUI (non-blocking; no port exposed)
dcue

# CLI usage & headless subcommands
dcue -h
dcue find my-project
dcue tree
dcue tree --json
dcue doctor

# Start HTTP web visualization server (explicit URL/port)
dcue --web --port 3847
```

## Configuration

`dcue` resolves its registry in the following order:

1. `--registry <DIR>` CLI flag
2. `DCUE_REGISTRY` (or legacy `DREF_REGISTRY`) environment variable
3. `$XDG_CONFIG_HOME/dcue/config.toml` (`~/.config/dcue/config.toml`)
4. `$XDG_DATA_HOME/dcue/registry` (`~/.local/share/dcue/registry`)

All domains, storage roots, remote archive endpoints, and custom catalog scan trees are configured purely in `policy.toml` inside your registry directory.

## License

MIT — see [LICENSE](LICENSE).

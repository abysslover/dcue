# dcue Guide

Complete reference for `dcue` (Data / Directory / Discipline CUE), companion CLI and native visualizer for [Lico](https://github.com/abysslover/lico), [vcue](https://github.com/abysslover/vcue), and [ncue](https://github.com/abysslover/ncue).

## Install

Download `dcue-linux-x86_64` or `dcue-windows-x86_64.exe` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/abysslover/dcue/releases):

```sh
sha256sum -c SHA256SUMS.txt --ignore-missing
install -m 0755 dcue-linux-x86_64 ~/.local/bin/dcue
```

## Single-Binary Entrypoint Contract

- `dcue` (no arguments): prints a concise one-line `dcue -h` hint (no visible port or URL) and launches the native desktop GUI window detached (`--fg` keeps it attached; headless terminals automatically fall back to `dcue tree`).
- `dcue -h` / `--help`: prints CLI usage and subcommands and exits `0`.
- `dcue <subcommand> [options]`: executes headless CLI commands directly.
- `dcue --web` (or `dcue web` / `dcue serve`): starts the local HTTP visualization server and prints the listening URL and port (`--bind 127.0.0.1 --port 3847`).

## Commands and Shortcuts

### CLI Subcommands

- `dcue setup [--code-root <DIR>] [--attach-lico] [--apply]`: bootstraps `~/.config/dcue/config.toml`, `policy.toml`, initial catalog, and optional Lico integration.
- `dcue find <query>` / `dcue catalog {build,list,search}`: `<10ms` local catalog discovery across code, workspaces, datasets, models, archives, assets, components, repos, runtimes, and installers.
- `dcue index {build,status,path}` / `dcue search <query> [--mode hybrid|fulltext|vector]`: compact binary `search_index.dcui` combining BM25 fulltext + quantized `i8` vector similarity (RRF hybrid ranking, offline `local-hybrid-v1` + optional OpenAI-compatible `/v1/embeddings`, Korean/CJK + ASCII/camelCase/snake_case tokenizer).
- `dcue third-party {scan,list,audit,promote}`: discover, classify, deduplicate, audit, and promote `third_party/` concepts, repos, apps, papers, and notes into `<registry_dir>/third_party.json` and `dcue doctor`.
- `dcue broker {serve,query,status,path}`: low-RSS mtime-validated NDJSON v1 IPC broker over Unix domain socket (`catalog.sock`) or Windows Named Pipe (`\\.\pipe\dcue-catalog-*`) with transparent direct fallback and `host` key alignment for `ncue` + Lico.
- `dcue tree [--domain ...] [--kind ...] [--json] [--html <PATH>]`: hierarchical project tree, storage tier usage, doctor health, and relationship graph.
- `dcue init <domain> <project_id> [--code <DIR>] [--tier hot|warm|both] [--apply]`: initializes managed `inputs/runs/deliverables/scratch/cache` workspaces and manifests.
- `dcue path <domain>/<project_id> [--tier ...] [--slot ...]`: prints canonical path for scripts and AI agents.
- `dcue status` / `dcue doctor` / `dcue sync [--apply]`: checks tier budgets, roots, manifests, and symlink consistency.
- `dcue gc [--cache-only | --scratch] [--apply]`: dry-run by default; cleans only reproducible caches unless `--scratch` is explicitly passed.
- `dcue tier move` / `dcue archive` / `dcue audit`: verified tier moves, checksummed cold archiving, and shallow/streaming directory audits.
- `dcue repo {eval,add,list,find,unlink,remove,prune,shallowize,migrate-topics}`: 2-stage external reference repository hygiene.
- `dcue comp {new,check,verify,trust-check}`: 3-split (`contract` / `impl` / `tests`) component scaffolding, static guards, and SHA-256 verification receipts.

### Native GUI & Web Shortcuts

- `Up` / `Down` / `PgUp` / `PgDn` / Mouse Wheel: navigate the lazy-loading tree.
- `Enter` / `Right` / Click `>`: lazily expand a domain, category, project, or live subdirectory on demand (no depth cap; restricted `LOCK` directories are strictly blocked from expansion).
- `Left`: collapse the selected branch.
- `/`: focus instant search filter (`Esc` clears search).
- `c`: copy selected path to clipboard.
- `r`: refresh live catalog snapshot.
- `q` / `Esc`: close native GUI window.

## Configuration

`dcue` resolves its registry directory in order:

1. `--registry <DIR>` CLI flag
2. `DCUE_REGISTRY` (or legacy `DREF_REGISTRY`) environment variable
3. `$XDG_CONFIG_HOME/dcue/config.toml` (`~/.config/dcue/config.toml`)
4. `$XDG_DATA_HOME/dcue/registry` (`~/.local/share/dcue/registry`)

All domains, roots, budgets, remotes, and custom catalog scan trees (`code_trees`, `component_roots`, `archive_zones`, `restricted_dataset_dirs`, `model_roots`, `frozen_anchors`) live purely in `policy.toml`.

## Lico Integration

- **Compact plugin (`dcue setup --attach-lico --apply`)**: writes `~/.config/lico/catalog.json` (`0600`, symlink-safe) so Lico agents query `dcue find` instead of running slow recursive `find` scans.
- **Native Embedded Tab (`dcue --embed`)**: renders directly inside a Lico tab over LCEM v1 (`stdin` NDJSON / `stdout` XRGB32 frames, Dark/Light theme sync, zero idle CPU when parked).
- **SW Catalog Broker (`dcue broker {serve,query,status,path}` & `dcue index path`)**: exposes sub-millisecond mtime-cached NDJSON v1 queries (`status`, `index_path`, `list`, `find`, `search` over `DCUI` hybrid index, `models` with quantization filtering, `datasets`, `third_party`) on Unix domain socket or Windows Named Pipe for `mcp__lico__catalog` + `ncue` HW/SW join.
- **Structured HTTP API (`dcue tree --json` & `dcue --web`)**: exposes `/api/v0/dcue/{health,tree,doctor,hosts,ls,search,index/status,third-party,third-party/audit}` with `frame-ancestors 'self' http://127.0.0.1:* http://localhost:*` CSP headers and `403` guards for restricted paths.

## Build from Source

```sh
cargo clippy --all-targets -- -D warnings
cargo test -- --test-threads=2
cargo build --release --bin dcue
```

## Support

If `dcue` saves time across your local workspaces, consider supporting development on [GitHub Sponsors](https://github.com/sponsors/abysslover).

# dcue Roadmap

Planned milestones for `dcue` (Data / Directory / Discipline CUE) as the unified project, dataset, model, repository, and `third_party` knowledge catalog paired with [Lico](https://github.com/abysslover/lico) and [ncue](https://github.com/abysslover/ncue).

## Architecture Role Boundary (HW = ncue / SW = dcue / Orchestration = Lico)

- **ncue (HW Layer: HW Spec + Load Balancer)**: owns the hardware layer (per-node CPU, RAM, GPU, VRAM, host availability, and optimal resource routing).
- **dcue (SW Layer: Software Assets, Concepts & Knowledge Catalog)**: owns the software layer end-to-end (projects, workspaces, external repositories, datasets, models and quantization variants, `third_party` concepts/tools, domain components, and hybrid fulltext + vector similarity search).
- **Lico (Orchestration Layer)**: joins `ncue` (available hardware routing) and `dcue` (software asset and knowledge discovery) through low-latency local brokers so agents automatically resolve both *what software assets exist where* (SW / `dcue`) and *where to run* (HW / `ncue`).

---

## Milestone 1: Hybrid Fulltext + Vector DB Similarity Search

Expand `dcue`'s existing `<10ms` local catalog into a pure-Rust embedded hybrid search engine covering the entire workspace ecosystem.

### Scope
- **Unified Corpus Indexing (`dcue index build` / incremental watch)**:
  - Project status and documentation (`README.md`, `doc/`, specs, manifests, package metadata).
  - Datasets and models (kind, category, quantization format such as `BF16` / `FP8` / `NVFP4` / `GGUF` / `AWQ` / `INT8`, size, tier, and host location).
  - External reference repositories (`dcue repo`), domain components (`dcue comp`), and `third_party` concepts.
- **Pure-Rust Embedded Fulltext + Vector Engine**:
  - **Fulltext**: BM25 / inverted index with path, symbol, tag, and summary field weighting.
  - **Vector Similarity**: embedded dense vector store (cosine similarity / ANN index in pure Rust, zero external database daemon required, single-binary distribution).
  - **Pluggable Embeddings**: supports local OpenAI-compatible embedding endpoints and lightweight offline lexical/hash-projected fallback so `dcue` remains usable without network or GPU dependencies.
  - **Hybrid Ranking**: Reciprocal Rank Fusion (RRF) over BM25 + vector cosine scores, returning structured JSON with relevance scores, matched snippets, canonical paths, tier, and host.
- **CLI & UI Surface**:
  - `dcue search <query> [--mode hybrid|fulltext|vector] [--kind ...] [--domain ...] [--host ...] [--top-k N] [--json]`
  - Interactive semantic/hybrid search integration inside native GUI, `--embed` tab, and `--web`.

---

## Milestone 2: Phased `third_party` Concept Integration

Gradually consolidate scattered `third_party/` repositories, tools, vendor copies, and design concepts across projects into `dcue`'s managed catalog and lifecycle hygiene.

### Phases
1. **Discovery & Audit (`dcue third-party scan`)**:
   - Scan configured project trees for `third_party/` directories and classify each entry (external git repo, vendored source snapshot, prebuilt binary/tool, study/concept notes, model/dataset artifact).
   - Detect cross-project duplication and unlinked references.
2. **First-Class Concept & Asset Registry**:
   - Extend `dcue` catalog metadata with `origin_url`, `lifecycle_status` (`eval` / `study` / `adopted` / `archived`), `used_by` project backlinks, and concise concept summaries.
   - Feed `third_party` concepts, notes, and upstream READMEs directly into Milestone 1's Fulltext + Vector index so agents can discover previously evaluated libraries and techniques before re-researching.
3. **Deduplicated Storage & Doctor Enforcement**:
   - Promote repeated `third_party` codebases into centralized `dcue repo` references (or `dcue comp` domain components when internalized) with `dcue doctor` checks guarding against untracked bloat and stale clones.

---

## Milestone 3: Fast Access Contract & Agent Onboarding (Lico + ncue Integration)

Expose fast, memory-efficient query access for Lico host tools (e.g., `mcp__lico__catalog`) and keep agent-facing docs, MCP metadata, and skills synchronized on every milestone release.

### Storage & Latency Balance (No Heavyweight Resident DB Required)
- Prioritize low steady-state RSS alongside fast query latency rather than forcing the entire corpus into a heavyweight always-resident memory DB:
  - **Compact disk-backed / `mmap`-friendly index**: store fulltext postings and quantized (`f16` / `int8`) vector shards in read-only memory-mapped binary files so cold/warm queries finish in milliseconds with minimal RSS overhead.
  - **Index-path discovery (`dcue index path`) + direct query**: expose canonical index paths and metadata so Lico and agents can either call fast `dcue search --json` / `dcue find --json` (`<10ms`) or attach to an optional lightweight Unix socket broker (`$XDG_RUNTIME_DIR/dcue/catalog.sock`, Windows named pipe equivalent) when sub-ms repeated polling is needed.

### Query Contract Operations
- `status`: catalog and index generation timestamp, canonical index file path(s), indexed document/vector counts, federated host freshness.
- `list` / `find`: exact and prefix/tag filtered lookup across `kind`, `domain`, `category`, `host`, `tier`, `quantization`.
- `search`: hybrid fulltext + vector similarity query returning ranked entries, scores, matched snippets, and canonical paths.
- `models` / `datasets` / `third_party`: specialized projections including host location, tier (`hot`/`warm`/`remote`), size, quantization, and access hints.

### Cross-Tool Alignment & Coordinated Agent Onboarding
- **Host Key Alignment**: normalize `host` identifiers to match `ncue` node IDs / SSH aliases so Lico can directly join `dcue` SW asset locality with `ncue` HW availability and load-balancer routing.
- **Multi-Host Background Federation**: refresh local and reachable remote host catalogs asynchronously while serving instant reads from the local index.
- **Synchronized MCP, Docs & Skills**: on each milestone release, co-update `dcue` CLI/docs/skills together with Lico's `mcp__lico__catalog`, system instructions, and built-in skills so every agent discovers the split automatically (HW = `ncue`, SW / projects / datasets / models / `third_party` / hybrid search = `dcue`).

---

## Platform Rollout Order (Linux First -> Windows Parity)

Every milestone follows a two-stage platform delivery sequence synchronized with Lico:

1. **Stage 1 (Linux Reference Implementation & Verification)**: implement, benchmark, and confirm live end-to-end behavior on Linux (CLI, `--embed`, `--web`, index/search, and Lico broker).
2. **Stage 2 (Windows Parity)**: once Linux behavior is confirmed, deliver full Windows (`x86_64-pc-windows-msvc`) parity across all milestone layers:
   - Windows path normalization (drive letters, UNC / backslashes, symlinks / junctions) for catalog, `third_party` scanning, and index storage.
   - Cross-platform `mmap` / read-only file mapping for compact fulltext and quantized vector shards.
   - Windows IPC transport (Named Pipe equivalent of `catalog.sock`) and Win32 `--embed` / Lico host integration, verified via CI and GitHub Release builds (`dcue-windows-x86_64.exe`).

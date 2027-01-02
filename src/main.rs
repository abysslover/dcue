use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use dcue::commands::{
    archive::{print_archive_plan, run_archive, ArchiveOptions, ArchiveSlot},
    audit::{print_audit_report, run_audit},
    broker::{
        print_broker_path, print_broker_response, run_broker_path, run_broker_query,
        run_broker_serve, run_broker_status, BrokerQueryOptions, BrokerRequest, BrokerServeOptions,
    },
    catalog::{
        print_catalog_build_report, print_catalog_query_result, run_catalog_build,
        run_catalog_list, run_catalog_search, CatalogBuildOptions, CatalogFilter, CatalogKind,
    },
    comp::{
        print_comp_check_report, print_comp_new_report, print_comp_trust_check_report,
        print_comp_verify_report, run_comp_check, run_comp_new, run_comp_trust_check,
        run_comp_verify, CompDomain, CompLang, CompNewOptions, CompTrustCheckOptions,
        CompVerifyOptions,
    },
    doctor::{print_doctor_report, run_doctor},
    gc::{print_gc_report, run_gc, GcMode, GcOptions},
    gui::{
        focus_existing_gui_if_running, has_gui_display, run_embed_gui, run_native_gui,
        spawn_detached_gui, EmbedOptions,
    },
    index::{
        print_index_build_report, print_index_path_report, print_index_status_report,
        print_search_response, run_index_build, run_index_path, run_index_status, run_search,
        IndexBuildOptions, SearchMode, SearchOptions,
    },
    init::{print_init_report, run_init, InitOptions},
    path::resolve_project_path,
    repo::{
        print_repo_add_report, print_repo_eval_report, print_repo_migrate_report,
        print_repo_prune_report, print_repo_remove_report, print_repo_rows,
        print_repo_shallowize_report, print_repo_unlink_report, run_repo_add, run_repo_eval,
        run_repo_find, run_repo_list, run_repo_migrate_topics, run_repo_prune, run_repo_remove,
        run_repo_shallowize, run_repo_unlink, EvalAgent, RepoAddOptions, RepoConfig,
        RepoEvalOptions, RepoLayout, RepoListFilter, RepoMigrateOptions, RepoPruneOptions,
        RepoRemoveOptions, RepoScope, RepoShallowizeOptions, RepoStatus,
    },
    setup::{print_setup_report, run_setup, SetupOptions},
    ssh::{
        discover_ssh_hosts, print_ssh_hosts, print_ssh_probe, probe_ssh_host,
        probe_ssh_hosts_parallel, SshHostEntry,
    },
    status::{print_status_report, run_status, StatusTierFilter},
    sync::{print_sync_report, run_sync},
    third_party::{
        print_third_party_audit_report, print_third_party_list_result,
        print_third_party_promote_report, print_third_party_scan_report, run_third_party_audit,
        run_third_party_list, run_third_party_promote, run_third_party_scan, ThirdPartyKind,
        ThirdPartyLifecycle, ThirdPartyListFilter, ThirdPartyPromoteOptions, ThirdPartyScanOptions,
    },
    tier::{print_tier_move_report, run_tier_move, TierMoveOptions},
    tree::{print_tree_snapshot, run_tree, TreeOptions},
    web::{run_web_server_blocking, write_static_html, WebServerOptions},
    worker::{
        dispatch_dcue_worker, inspect_worker_status, print_worker_dispatch, print_worker_status,
        WorkerStartOptions,
    },
};
use dcue::registry::RuntimeContext;
use dcue::schema::{Domain, Sensitivity, Slot, Tier};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "dcue",
    version,
    about = "Lightweight pure-Rust CLI for opinionated workspace rails, local catalog, and data lifecycle management"
)]
struct Cli {
    /// Override registry directory (default: $DCUE_REGISTRY, ~/.config/dcue/config.toml, or XDG data dir)
    #[arg(long, global = true)]
    registry: Option<PathBuf>,

    /// Override hot tier root (default: policy.toml [roots] hot)
    #[arg(long, global = true)]
    hot_root: Option<PathBuf>,

    /// Override warm tier root (default: policy.toml [roots] warm)
    #[arg(long, global = true)]
    warm_root: Option<PathBuf>,

    /// Max parallel worker threads/jobs (default: 2)
    #[arg(long, global = true)]
    jobs: Option<usize>,

    /// Start the interactive HTTP visualization server (alias for `dcue web`)
    #[arg(long, default_value_t = false)]
    web: bool,

    /// Bind address for `--web` mode (default: 127.0.0.1)
    #[arg(long, alias = "host", default_value = "127.0.0.1")]
    bind: String,

    /// Listening port for `--web` mode (default: 3847; 0 for ephemeral)
    #[arg(long, default_value_t = 3847)]
    port: u16,

    /// Open `--web` UI in the default browser
    #[arg(long, default_value_t = false)]
    open: bool,

    /// Keep the default native GUI window attached to the foreground terminal
    #[arg(long, alias = "foreground", default_value_t = false)]
    fg: bool,

    /// Internal flag used by the detached native GUI child process
    #[arg(long, hide = true, default_value_t = false)]
    gui_fg: bool,

    /// Run headless in Lico Embedded Tab Protocol v1 mode (stdin NDJSON / stdout XRGB32 frames)
    #[arg(long, default_value_t = false)]
    embed: bool,

    /// Initial physical framebuffer width for `--embed` mode
    #[arg(long, default_value_t = 1200)]
    width: u32,

    /// Initial physical framebuffer height for `--embed` mode
    #[arg(long, default_value_t = 800)]
    height: u32,

    /// Display scale factor for `--embed` mode
    #[arg(long, default_value_t = 1.0)]
    scale: f64,

    /// Initial color theme (`dark` or `light`) for `--embed` mode
    #[arg(long, default_value = "dark")]
    theme: String,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize a managed project directory structure, manifest, registry entry, and optional .cache symlinks
    Init(InitArgs),

    /// Print canonical resolved path for a project or slot (script & AI-agent friendly)
    Path(PathArgs),

    /// Show mount disk usage, hot-tier budget compliance, and registered project counts
    Status(StatusArgs),

    /// Check consistency between central registry, folder manifests, roots, and symlinks
    Doctor,

    /// Reconcile drift between folder manifest.toml files and central <domain>.toml
    Sync(SyncArgs),

    /// Evaluate/clean approved caches (default --cache-only) or scratch (--scratch); dry-run by default
    Gc(GcArgs),

    /// Manage hot <-> warm tier placement
    Tier(TierArgs),

    /// Archive project deliverables/runs to external cold storage with checksum verification & JSON receipt
    Archive(ArchiveArgs),

    /// Audit a root directory via streaming du-file or shallow depth-1 listing
    Audit(AuditArgs),

    /// Manage centralized external git repositories under <warm_root>/repos
    Repo(RepoArgs),

    /// Manage 3-split reusable components, G1 static guards, verify receipts, and contract trust
    Comp(CompArgs),

    /// Build, list, and search the unified local catalog (replaces recursive `find`)
    Catalog(CatalogArgs),

    /// Fast keyword search across all code projects, workspaces, datasets, models, repos, and runtimes (alias for `dcue catalog search`)
    Find(FindArgs),

    /// Initialize portable dcue user config, registry policy, catalog, and optional Lico catalog.json integration (dry-run by default)
    Setup(SetupArgs),

    /// Show hierarchical project tree, storage tier usage, health, and relationship graph (supports --json and --html export)
    Tree(TreeArgs),

    /// Start the interactive HTTP web visualization server (project tree, storage tiers, SVG topology, JSON API)
    #[command(visible_alias = "serve")]
    Web(WebArgs),

    /// Discover and probe SSH hosts for remote dcue topology, disk mounts, and Lico host availability
    Ssh(SshArgs),

    /// Inspect or launch a dcue-worker Lico agent session to reorganize local or remote SSH disks (dry-run .md plan -> approval)
    Worker(WorkerArgs),

    /// Build, inspect, or locate the hybrid fulltext + quantized vector search index (search_index.dcui)
    Index(IndexArgs),

    /// Hybrid BM25 fulltext + vector similarity search across projects, docs, datasets, models, repos, and third_party concepts
    Search(SearchArgs),

    /// Discover, list, audit, and promote third_party concepts, repos, apps, and docs into dcue
    #[command(name = "third-party")]
    ThirdParty(ThirdPartyArgs),

    /// Serve or query the low-RSS NDJSON IPC broker (Unix catalog.sock / Windows Named Pipe) for Lico and agents
    Broker(BrokerArgs),
}

#[derive(Args)]
struct InitArgs {
    /// Domain slug (e.g. work, personal, sandbox, or any domain in policy.toml)
    domain: Domain,

    /// Project identifier slug (e.g. my-project)
    project_id: String,

    /// Optional code repository path to wire .cache/data-hot / .cache/data-warm symlinks
    #[arg(long)]
    code: Option<PathBuf>,

    /// Target tier(s) to initialize
    #[arg(long, default_value = "hot")]
    tier: Tier,

    /// Data sensitivity classification
    #[arg(long)]
    sensitivity: Option<Sensitivity>,

    /// Optional explicit archive target override
    #[arg(long)]
    archive_target: Option<String>,

    /// Optional notes
    #[arg(long)]
    notes: Option<String>,

    /// Adopt an existing data directory into the registry without overwriting its contents
    #[arg(long)]
    adopt: Option<PathBuf>,

    /// When used with --adopt, relocate to canonical work/<domain>/<project_id> and leave a compat symlink at the old path
    #[arg(long, default_value_t = false)]
    compat_symlink: bool,

    /// Apply mutations (default is dry-run)
    #[arg(long, default_value_t = false)]
    apply: bool,
}

#[derive(Args)]
struct PathArgs {
    /// Project reference as <domain>/<project_id>
    project: String,

    /// Target tier (hot or warm)
    #[arg(long)]
    tier: Option<Tier>,

    /// Optional slot inside the project directory
    #[arg(long)]
    slot: Option<Slot>,
}

#[derive(Args)]
struct StatusArgs {
    /// Which storage tier(s) to display
    #[arg(long, default_value = "all")]
    tier: StatusTierFilter,
}

#[derive(Args)]
struct SyncArgs {
    /// Apply reconciliation changes (default is dry-run)
    #[arg(long, default_value_t = false)]
    apply: bool,
}

#[derive(Args)]
struct GcArgs {
    /// Evaluate only approved caches (cargo-target, project cache/, Docker buildx); default mode
    #[arg(long, conflicts_with = "scratch")]
    cache_only: bool,

    /// Explicitly evaluate project scratch/ directories (NEVER included in --cache-only)
    #[arg(long, conflicts_with = "cache_only")]
    scratch: bool,

    /// Override max age threshold in days (default: 7 for cache, 14 for scratch)
    #[arg(long)]
    max_age_days: Option<u64>,

    /// Override total cargo-target size cap in GiB (default: 250)
    #[arg(long)]
    cap_gb: Option<u64>,

    /// Existing `du -h` file for fast, exact streaming size accounting without deep NVMe walks
    #[arg(long)]
    from_du_file: Option<PathBuf>,

    /// Protect targets modified today (even if cargo-target total exceeds --cap-gb)
    #[arg(long, default_value_t = false)]
    exclude_today: bool,

    /// Skip Docker system df / prune check
    #[arg(long, default_value_t = false)]
    no_docker: bool,

    /// Actually delete eligible items (default is dry-run)
    #[arg(long, default_value_t = false)]
    apply: bool,
}

#[derive(Args)]
struct TierArgs {
    #[command(subcommand)]
    action: TierSubcommand,
}

#[derive(Subcommand)]
enum TierSubcommand {
    /// Move/copy a project between hot and warm tiers via throttled rsync
    Move(TierMoveArgs),
}

#[derive(Args)]
struct TierMoveArgs {
    /// Project reference as <domain>/<project_id>
    project: String,

    /// Destination tier (warm or hot)
    #[arg(long)]
    to: Tier,

    /// Remove verified source directory after checksum verification succeeds
    #[arg(long, default_value_t = false)]
    remove_source: bool,

    /// Apply transfer and metadata updates (default is dry-run)
    #[arg(long, default_value_t = false)]
    apply: bool,
}

#[derive(Args)]
struct ArchiveArgs {
    /// Project reference as <domain>/<project_id>
    project: String,

    /// Slot to archive
    #[arg(long, default_value = "deliverables")]
    slot: ArchiveSlot,

    /// Optional explicit remote target override
    #[arg(long)]
    remote: Option<String>,

    /// Execute transfer, verify checksums, and write immutable JSON receipt (default is dry-run)
    #[arg(long, default_value_t = false)]
    apply: bool,
}

#[derive(Args)]
struct AuditArgs {
    /// Root path to audit (e.g. hot or warm root)
    root: PathBuf,

    /// Existing `du -h` file to parse via streaming I/O (avoids disk walk)
    #[arg(long)]
    from_du_file: Option<PathBuf>,

    /// Maximum number of top entries to display
    #[arg(long, default_value_t = 25)]
    top: usize,
}

#[derive(Args)]
struct RepoArgs {
    /// Override centralized repos root (default: $DCUE_REPOS_ROOT / $REPO_LINK_ROOT or <warm_root>/repos)
    #[arg(long, global = true)]
    repos_root: Option<PathBuf>,

    /// Override ephemeral eval base directory (default: $DCUE_EVAL_BASE / $REPO_EVAL_BASE or <warm_root>/tmp)
    #[arg(long, global = true)]
    eval_base: Option<PathBuf>,

    /// Override repository directory layout (topic-flat, domain-topic, domain-by-topic)
    #[arg(long, global = true)]
    layout: Option<RepoLayout>,

    #[command(subcommand)]
    action: RepoSubcommand,
}

#[derive(Subcommand)]
enum RepoSubcommand {
    /// Shallow-clone an external repo into ephemeral <eval_base>/<agent>/repo-eval/ (never touches <repos_root>)
    Eval {
        /// External Git URL
        url: String,
        /// Agent namespace under eval base (default: agy)
        #[arg(long, default_value = "agy")]
        agent: EvalAgent,
        /// Optional git ref/commit/tag to checkout
        #[arg(long)]
        rev: Option<String>,
    },
    /// Clone (or promote from eval) an external repo into <repos_root> and optionally link it
    Add {
        /// Topic slug (e.g. llm-slm, 3d-avatar, blender, tools)
        topic_or_cat: String,
        /// External Git URL
        url: String,
        /// Scope classification slug (e.g. work, personal, shared)
        #[arg(long)]
        scope: Option<RepoScope>,
        /// Target project directory to create <project>/src/third_party/<name> symlink & update .gitignore
        #[arg(long, conflicts_with = "link_dir")]
        project: Option<PathBuf>,
        /// Direct symlink directory (e.g. <workspace>/third_party/codes)
        #[arg(long, conflicts_with = "project")]
        link_dir: Option<PathBuf>,
        /// Optional symlink basename override
        #[arg(long)]
        name: Option<String>,
        /// Optional git ref/commit/tag to checkout
        #[arg(long)]
        rev: Option<String>,
        /// Perform full-history clone instead of default --depth 1
        #[arg(long, default_value_t = false)]
        full: bool,
        /// Lifecycle status tag
        #[arg(long, default_value = "adopted")]
        status: RepoStatus,
    },
    /// List indexed repositories with optional topic/scope/status filters
    List {
        #[arg(long)]
        topic: Option<String>,
        #[arg(long)]
        scope: Option<RepoScope>,
        #[arg(long)]
        status: Option<RepoStatus>,
    },
    /// Search indexed repositories by substring
    Find {
        query: String,
    },
    /// Remove a symlink reference and update INDEX.tsv refs column
    Unlink {
        /// Repository key, name, or unique substring
        target: String,
        /// Symlink path to remove
        #[arg(long)]
        link: PathBuf,
    },
    /// Remove an indexed repository (dry-run by default; refuses if live refs remain unless --force)
    Remove {
        /// Repository key, name, or unique substring
        target: String,
        /// Unlink remaining live symlinks before removing
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Execute deletion (default is dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
    /// Detect/clean refs=0, status=skip, unindexed orphans, and stale >24h eval clones (dry-run by default)
    Prune {
        /// Max age in hours before eval clones are eligible for pruning (default: 24)
        #[arg(long, default_value_t = 24)]
        eval_max_age_hours: u64,
        /// Execute deletions (default is dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
    /// Convert FULL clones to depth-1 at exact pinned HEAD offline (dry-run by default)
    Shallowize {
        /// Repository key, name, or unique substring
        #[arg(required_unless_present = "all")]
        target: Option<String>,
        /// Process all indexed repositories
        #[arg(long, default_value_t = false)]
        all: bool,
        /// Execute shallowization (default is dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
    /// Migrate <repos_root> layout & upgrade INDEX.tsv to 11-column schema (dry-run by default)
    #[command(name = "migrate-topics")]
    MigrateTopics {
        /// Target layout (overrides --layout / REPO_LINK_LAYOUT)
        #[arg(long)]
        target_layout: Option<RepoLayout>,
        /// Execute directory moves, symlink rewrites, and INDEX.tsv upgrade (default is dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
}

#[derive(Args)]
struct CompArgs {
    #[command(subcommand)]
    action: CompSubcommand,
}

#[derive(Subcommand)]
enum CompSubcommand {
    /// Scaffold a 3-split component (<category>/<name>/{contract,impl,tests}); dry-run by default
    New {
        /// Target domain slug (e.g. work, personal, shared)
        domain: CompDomain,
        /// Function category (compute, vision, media, io, protocol, storage, ui, runtime)
        category: String,
        /// Component name in kebab-case
        name: String,
        /// Language scaffold (rust, ts, hybrid)
        #[arg(long, default_value = "rust")]
        lang: CompLang,
        /// Include isolated hot kernel scaffold (impl/src/kernels/mod.rs + release opt-level=3)
        #[arg(long, default_value_t = false)]
        hot: bool,
        /// Override domain component monorepo root directory
        #[arg(long)]
        root: Option<PathBuf>,
        /// Materialize scaffold files and update workspace manifests (default is dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
    /// Run deterministic G1 static guard checks on a component or component workspace root
    Check {
        /// Component directory or component workspace root
        path: PathBuf,
    },
    /// Verify a component (G1 check, SHA-256 digests, isolated tests, downward ratchet)
    Verify {
        /// Component directory (<category>/<name>)
        component_path: PathBuf,
        /// Write deterministic verify-receipt.json (default is dry-run)
        #[arg(long, default_value_t = false)]
        write_receipt: bool,
        /// Explicit ADR waiver ID allowing a downward-ratchet regression
        #[arg(long)]
        waiver_adr: Option<String>,
        /// Skip executing isolated tests/ (computes static checks, hashes, and LOC only)
        #[arg(long, default_value_t = false)]
        skip_run: bool,
    },
    /// Verify manifest hermeticity (zero local paths) and component verify-receipt.json SHA-256 trust
    #[command(name = "trust-check")]
    TrustCheck {
        /// Repository or component monorepo root path
        repo_path: PathBuf,
        /// Explicit component path(s) to verify (repeatable)
        #[arg(long = "component")]
        components: Vec<PathBuf>,
    },
}

#[derive(Args)]
struct CatalogArgs {
    #[command(subcommand)]
    action: CatalogSubcommand,
}

#[derive(Subcommand)]
enum CatalogSubcommand {
    /// Scan managed warm and hot slots shallowly and build catalog.json + CATALOG.md (dry-run by default)
    Build {
        /// Write catalog.json and CATALOG.md to registry directory (default is dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
        /// Output full catalog JSON to stdout
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// List catalog entries from catalog.json (instant, no disk scan)
    List {
        /// Filter by entry kind
        #[arg(long)]
        kind: Option<CatalogKind>,
        /// Filter by domain slug (e.g. work, personal, shared, sandbox, local)
        #[arg(long)]
        domain: Option<String>,
        /// Max rows to show
        #[arg(long)]
        limit: Option<usize>,
        /// Output matched entries as JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Search catalog entries by case-insensitive keywords (all tokens must match)
    Search {
        /// Search query (one or more keywords)
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        /// Filter by entry kind
        #[arg(long)]
        kind: Option<CatalogKind>,
        /// Filter by domain slug (e.g. work, personal, shared, sandbox, local)
        #[arg(long)]
        domain: Option<String>,
        /// Max rows to show (default: 30)
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// Output matched entries as JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

#[derive(Args)]
struct FindArgs {
    /// Search query (one or more keywords)
    #[arg(required = true, num_args = 1..)]
    query: Vec<String>,
    /// Filter by entry kind
    #[arg(long)]
    kind: Option<CatalogKind>,
    /// Filter by domain slug (e.g. work, personal, shared, sandbox, local)
    #[arg(long)]
    domain: Option<String>,
    /// Max rows to show (default: 30)
    #[arg(long, default_value_t = 30)]
    limit: usize,
    /// Output matched entries as JSON
    #[arg(long, default_value_t = false)]
    json: bool,
}

#[derive(Args)]
struct IndexArgs {
    #[command(subcommand)]
    action: IndexSubcommand,
}

#[derive(Subcommand)]
enum IndexSubcommand {
    /// Build compact binary search_index.dcui (BM25 + quantized i8 vectors) across catalog, docs, third_party, and federated hosts
    Build {
        /// Write search_index.dcui to registry directory (default is dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
        /// Optional OpenAI-compatible HTTP /v1/embeddings endpoint (default: offline local-hybrid-v1)
        #[arg(long)]
        embed_url: Option<String>,
        /// Optional embedding model name when --embed-url is set
        #[arg(long)]
        embed_model: Option<String>,
        /// Vector dimension for local-hybrid-v1 (default: 256)
        #[arg(long)]
        vec_dim: Option<usize>,
        /// Output JSON report
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Show search_index.dcui validity, doc/vocab counts, vector dim, size, and staleness
    Status {
        /// Output JSON status
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Print canonical index, catalog, third_party, and federated hosts paths for agents and Lico
    Path {
        /// Output JSON path metadata
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

#[derive(Args)]
struct SearchArgs {
    /// Search query (one or more keywords or natural-language phrases)
    #[arg(required = true, num_args = 1..)]
    query: Vec<String>,
    /// Retrieval mode: hybrid (BM25 + vector RRF), fulltext, or vector
    #[arg(long, value_enum, default_value_t = SearchMode::Hybrid)]
    mode: SearchMode,
    /// Filter by kind (code, workspace, dataset, model, repo, component, third_party, etc.)
    #[arg(long)]
    kind: Option<String>,
    /// Filter by domain slug
    #[arg(long)]
    domain: Option<String>,
    /// Filter by host identifier (local or SSH host alias matching ncue)
    #[arg(long)]
    host: Option<String>,
    /// Filter by storage tier (hot, warm, remote, code)
    #[arg(long)]
    tier: Option<String>,
    /// Filter by model quantization (BF16, FP8, NVFP4, FITQ, GGUF, AWQ, INT8, INT4, FP16)
    #[arg(long)]
    quantization: Option<String>,
    /// Filter by category
    #[arg(long)]
    category: Option<String>,
    /// Max results to return (default: 15)
    #[arg(long, default_value_t = 15)]
    top_k: usize,
    /// Optional OpenAI-compatible HTTP /v1/embeddings endpoint for query embedding
    #[arg(long)]
    embed_url: Option<String>,
    /// Optional embedding model name for --embed-url
    #[arg(long)]
    embed_model: Option<String>,
    /// Output JSON search response
    #[arg(long, default_value_t = false)]
    json: bool,
}

#[derive(Args)]
struct ThirdPartyArgs {
    #[command(subcommand)]
    action: ThirdPartySubcommand,
}

#[derive(Subcommand)]
enum ThirdPartySubcommand {
    /// Scan managed projects and central third_party trees to classify repos, apps, concepts, papers, and duplicates
    Scan {
        /// Persist <registry_dir>/third_party.json (default is dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
        /// Output JSON scan report
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// List third_party entries from third_party.json (or live scan)
    List {
        /// Filter by kind (git-repo, vendored-source, prebuilt-app, concept-doc, paper, video-note, model-or-dataset, other)
        #[arg(long, value_enum)]
        kind: Option<ThirdPartyKind>,
        /// Filter by lifecycle status (adopted, cherry-pick, study, eval, archived, untracked)
        #[arg(long, value_enum)]
        status: Option<ThirdPartyLifecycle>,
        /// Filter by domain
        #[arg(long)]
        domain: Option<String>,
        /// Optional substring query across name, path, summary, tags, and origin URL
        #[arg(long)]
        query: Option<String>,
        /// Show only cross-project duplicate groups
        #[arg(long, default_value_t = false)]
        duplicates_only: bool,
        /// Max rows to display
        #[arg(long)]
        limit: Option<usize>,
        /// Output JSON result
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Audit third_party hygiene (broken symlinks, untracked local clones, duplicate copies, misplaced weights)
    Audit {
        /// Output JSON audit report
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Plan or apply phased promotion of a third_party entry into managed registry metadata (dry-run by default)
    Promote {
        /// Target entry ID, name, or path
        target: String,
        /// New lifecycle status (default: adopted)
        #[arg(long, value_enum)]
        status: Option<ThirdPartyLifecycle>,
        /// Optional category override
        #[arg(long)]
        category: Option<String>,
        /// Optional concept summary override
        #[arg(long)]
        summary: Option<String>,
        /// Additional concept tag(s) (repeatable)
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// Suggested topic for `dcue repo add` centralization plan
        #[arg(long)]
        topic: Option<String>,
        /// Suggested scope for `dcue repo add` centralization plan
        #[arg(long)]
        scope: Option<String>,
        /// Persist updated metadata to third_party.json (default is dry-run)
        #[arg(long, default_value_t = false)]
        apply: bool,
        /// Output JSON promote report
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

#[derive(Args)]
struct BrokerArgs {
    #[command(subcommand)]
    action: BrokerSubcommand,
}

#[derive(Subcommand)]
enum BrokerSubcommand {
    /// Run the foreground low-RSS NDJSON IPC broker (Unix catalog.sock / Windows Named Pipe)
    Serve {
        /// Override socket path (Unix) or Named Pipe path (Windows)
        #[arg(long, alias = "socket")]
        endpoint: Option<String>,
        /// Optional max request count before clean exit (useful for bounded verification)
        #[arg(long)]
        max_requests: Option<usize>,
        /// Output JSON serve report on exit
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Send a single NDJSON request to the running broker (falls back transparently to direct read unless --no-fallback)
    Query {
        /// Raw JSON request (e.g. `{"op":"status"}` or `{"op":"models","quantization":"FP8"}`) or shorthand op name (`status`, `index_path`, `models`, `datasets`, `third_party`, `shutdown`)
        request: String,
        /// Override socket/pipe endpoint
        #[arg(long, alias = "socket")]
        endpoint: Option<String>,
        /// Fail instead of falling back to direct local read if broker daemon is not running
        #[arg(long, default_value_t = false)]
        no_fallback: bool,
        /// Output compact JSON (default: pretty JSON with --json)
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// Query broker and SW catalog/index status
    Status {
        /// Override socket/pipe endpoint
        #[arg(long, alias = "socket")]
        endpoint: Option<String>,
        /// Output JSON status
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Print canonical broker endpoint, transport, and catalog/index/third_party file paths
    Path {
        /// Override socket/pipe endpoint
        #[arg(long, alias = "socket")]
        endpoint: Option<String>,
        /// Output JSON path metadata
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

#[derive(Args)]
struct SetupArgs {
    /// Override user config path (default: $XDG_CONFIG_HOME/dcue/config.toml)
    #[arg(long)]
    config: Option<PathBuf>,

    /// Additional shallow depth-1 code root(s) to register in policy.toml [catalog] code_roots
    #[arg(long = "code-root")]
    code_roots: Vec<PathBuf>,

    /// Write compact ~/.config/lico/catalog.json integration for Lico (M33-P83 contract, 0600, symlink-safe)
    #[arg(long, default_value_t = false)]
    attach_lico: bool,

    /// Override target path for Lico catalog.json (default: $XDG_CONFIG_HOME/lico/catalog.json)
    #[arg(long)]
    lico_config: Option<PathBuf>,

    /// Binary command name emitted in Lico catalog.json (default: dcue)
    #[arg(long, default_value = "dcue")]
    bin_name: String,

    /// Optional skill name to reference in Lico catalog.json
    #[arg(long)]
    skill: Option<String>,

    /// Overwrite existing Lico catalog.json if already present
    #[arg(long, default_value_t = false)]
    force_lico: bool,

    /// Skip initial catalog build during --apply
    #[arg(long, default_value_t = false)]
    skip_catalog_build: bool,

    /// Apply mutations (default is dry-run)
    #[arg(long, default_value_t = false)]
    apply: bool,

    /// Output setup report as JSON
    #[arg(long, default_value_t = false)]
    json: bool,
}

#[derive(Args)]
struct TreeArgs {
    /// Filter by domain slug
    #[arg(long)]
    domain: Option<String>,

    /// Filter by catalog entry kind
    #[arg(long, value_enum)]
    kind: Option<CatalogKind>,

    /// Rebuild catalog in memory instead of reading cached catalog.json
    #[arg(long, default_value_t = false)]
    refresh: bool,

    /// Output canonical TreeSnapshot JSON (for Lico integration and scripts)
    #[arg(long, default_value_t = false)]
    json: bool,

    /// Emit compact single-line JSON (used with --json)
    #[arg(long, default_value_t = false)]
    compact: bool,

    /// Export a self-contained static HTML visualization file
    #[arg(long)]
    html: Option<PathBuf>,
}

#[derive(Args)]
struct WebArgs {
    /// Bind address (default: 127.0.0.1)
    #[arg(long, alias = "host", default_value = "127.0.0.1")]
    bind: String,

    /// Listening port (default: 3847; 0 for ephemeral)
    #[arg(long, default_value_t = 3847)]
    port: u16,

    /// Open visualization UI in the default browser
    #[arg(long, default_value_t = false)]
    open: bool,
}

#[derive(Args)]
struct SshArgs {
    #[command(subcommand)]
    action: SshSubcommand,
}

#[derive(Subcommand)]
enum SshSubcommand {
    /// List reachable SSH hosts discovered from ~/.ssh/config (hides unreachable hosts by default)
    List {
        /// Actively probe SSH hosts (enabled by default; kept for compatibility)
        #[arg(long, default_value_t = false)]
        probe: bool,

        /// Skip live SSH probing and show deduplicated ~/.ssh/config entries only
        #[arg(long, default_value_t = false)]
        no_probe: bool,

        /// Include unreachable / jump-skipped SSH hosts in output
        #[arg(long, default_value_t = false)]
        all: bool,

        /// Output JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Probe a single SSH host for remote dcue setup, Lico host status, and mounts
    Inspect {
        /// SSH host alias from ~/.ssh/config
        host: String,

        /// Output JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

#[derive(Args)]
struct WorkerArgs {
    #[command(subcommand)]
    action: WorkerSubcommand,
}

#[derive(Subcommand)]
enum WorkerSubcommand {
    /// Inspect how dcue-worker routes (local Lico vs remote Lico on SSH) and whether a session already exists
    Status {
        /// Target host (`local` or SSH alias from ~/.ssh/config)
        #[arg(long)]
        host: Option<String>,

        /// Force routing through local Lico instead of a remote Lico host
        #[arg(long, default_value_t = false)]
        via_local: bool,

        /// Output JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Launch or focus a dcue-worker Lico session to audit disks and propose a dry-run reorganize-plan.md
    Start {
        /// Target host (`local` or SSH alias from ~/.ssh/config)
        #[arg(long)]
        host: Option<String>,

        /// Optional focus root directory to reorganize
        #[arg(long)]
        root: Option<String>,

        /// Explicit Lico provider (`agy`, `claude`, `codex`; auto-detected when omitted)
        #[arg(long)]
        provider: Option<String>,

        /// Force routing through local Lico even when a remote Lico host is running on the SSH target
        #[arg(long, default_value_t = false)]
        via_local: bool,

        /// Preview route, session name, and mission prompt without creating/sending to a Lico session
        #[arg(long, default_value_t = false)]
        dry_run: bool,

        /// Output JSON
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {:#}", e);
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();

    if cli.embed && cli.command.is_none() {
        let ctx = RuntimeContext::load(
            cli.registry.as_deref(),
            cli.hot_root.as_deref(),
            cli.warm_root.as_deref(),
            cli.jobs,
        )?;
        run_embed_gui(
            ctx,
            EmbedOptions {
                width: cli.width,
                height: cli.height,
                scale: cli.scale,
                theme: cli.theme,
            },
        )?;
        return Ok(ExitCode::SUCCESS);
    }

    if cli.web && cli.command.is_none() {
        let ctx = RuntimeContext::load(
            cli.registry.as_deref(),
            cli.hot_root.as_deref(),
            cli.warm_root.as_deref(),
            cli.jobs,
        )?;
        run_web_server_blocking(
            ctx,
            &WebServerOptions {
                bind_host: cli.bind,
                port: cli.port,
                open_browser: cli.open,
                auto_probe_ssh: true,
            },
        )?;
        return Ok(ExitCode::SUCCESS);
    }

    let Some(command) = cli.command else {
        if cli.gui_fg || cli.fg {
            let ctx = RuntimeContext::load(
                cli.registry.as_deref(),
                cli.hot_root.as_deref(),
                cli.warm_root.as_deref(),
                cli.jobs,
            )?;
            if has_gui_display() {
                run_native_gui(ctx)?;
            } else {
                println!(
                    "dcue: no GUI display available; showing project tree (run `dcue -h` for CLI commands)."
                );
                let snap = run_tree(&ctx, &TreeOptions::default())?;
                print_tree_snapshot(&snap, false, false)?;
            }
            return Ok(ExitCode::SUCCESS);
        }

        if has_gui_display() {
            if let Some(existing) = focus_existing_gui_if_running() {
                println!(
                    "dcue: native GUI already running (pid {}); focused existing window. Run `dcue -h` for CLI commands.",
                    existing.pid
                );
                return Ok(ExitCode::SUCCESS);
            }
            let raw_args: Vec<String> = std::env::args().skip(1).collect();
            let mut child = spawn_detached_gui(&raw_args)?;
            let pid = child.id();
            std::thread::sleep(std::time::Duration::from_millis(120));
            if let Ok(Some(status)) = child.try_wait() {
                if !status.success() {
                    eprintln!(
                        "dcue: native GUI exited ({}); run `dcue --fg` for details or `dcue -h` for CLI commands.",
                        status
                    );
                    return Ok(ExitCode::FAILURE);
                }
            }
            println!(
                "dcue: native GUI opened (pid {}). Run `dcue -h` for CLI commands.",
                pid
            );
            return Ok(ExitCode::SUCCESS);
        }

        let ctx = RuntimeContext::load(
            cli.registry.as_deref(),
            cli.hot_root.as_deref(),
            cli.warm_root.as_deref(),
            cli.jobs,
        )?;
        println!(
            "dcue: no GUI display available; showing project tree (run `dcue -h` for CLI commands)."
        );
        let snap = run_tree(&ctx, &TreeOptions::default())?;
        print_tree_snapshot(&snap, false, false)?;
        return Ok(ExitCode::SUCCESS);
    };

    if let Commands::Ssh(args) = command {
        let ctx_opt = RuntimeContext::load(
            cli.registry.as_deref(),
            cli.hot_root.as_deref(),
            cli.warm_root.as_deref(),
            cli.jobs,
        )
        .ok();
        match args.action {
            SshSubcommand::List {
                probe: _,
                no_probe,
                all,
                json,
            } => {
                let entries = discover_ssh_hosts(ctx_opt.as_ref());
                if no_probe {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&entries)?);
                    } else {
                        print_ssh_hosts(&entries, None, all);
                    }
                } else {
                    let jobs = cli.jobs.unwrap_or(6);
                    let probes = probe_ssh_hosts_parallel(&entries, jobs);
                    if json {
                        let visible: Vec<_> = probes
                            .iter()
                            .filter(|p| all || p.is_reachable())
                            .collect();
                        println!("{}", serde_json::to_string_pretty(&visible)?);
                    } else {
                        print_ssh_hosts(&entries, Some(&probes), all);
                    }
                }
            }
            SshSubcommand::Inspect { host, json } => {
                let entries = discover_ssh_hosts(ctx_opt.as_ref());
                let entry = entries
                    .into_iter()
                    .find(|e| e.alias == host)
                    .unwrap_or_else(|| SshHostEntry::simple(&host, "explicit"));
                let probe = probe_ssh_host(&entry);
                if json {
                    println!("{}", serde_json::to_string_pretty(&probe)?);
                } else {
                    print_ssh_probe(&probe);
                }
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    if let Commands::Worker(args) = command {
        let ctx_opt = RuntimeContext::load(
            cli.registry.as_deref(),
            cli.hot_root.as_deref(),
            cli.warm_root.as_deref(),
            cli.jobs,
        )
        .ok();
        match args.action {
            WorkerSubcommand::Status {
                host,
                via_local,
                json,
            } => {
                let report = inspect_worker_status(ctx_opt.as_ref(), host.as_deref(), via_local)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_worker_status(&report);
                }
            }
            WorkerSubcommand::Start {
                host,
                root,
                provider,
                via_local,
                dry_run,
                json,
            } => {
                let report = dispatch_dcue_worker(
                    ctx_opt.as_ref(),
                    &WorkerStartOptions {
                        host,
                        root,
                        provider,
                        via_local,
                        dry_run,
                    },
                    None,
                )?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    print_worker_dispatch(&report);
                }
            }
        }
        return Ok(ExitCode::SUCCESS);
    }

    if let Commands::Setup(args) = command {
        let report = run_setup(&SetupOptions {
            config_path: args.config,
            registry_dir: cli.registry,
            warm_root: cli.warm_root,
            hot_root: cli.hot_root,
            code_roots: args.code_roots,
            attach_lico: args.attach_lico,
            lico_config_path: args.lico_config,
            bin_name: args.bin_name,
            skill_name: args.skill,
            force_lico: args.force_lico,
            skip_catalog_build: args.skip_catalog_build,
            jobs: cli.jobs,
            apply: args.apply,
        })?;
        print_setup_report(&report, args.json)?;
        return Ok(ExitCode::SUCCESS);
    }

    let ctx = RuntimeContext::load(
        cli.registry.as_deref(),
        cli.hot_root.as_deref(),
        cli.warm_root.as_deref(),
        cli.jobs,
    )?;

    match command {
        Commands::Init(args) => {
            let report = run_init(
                &ctx,
                &InitOptions {
                    domain: args.domain,
                    project_id: args.project_id,
                    code_repo: args.code,
                    tier: args.tier,
                    sensitivity: args.sensitivity,
                    archive_target: args.archive_target,
                    notes: args.notes,
                    adopt: args.adopt,
                    compat_symlink: args.compat_symlink,
                    apply: args.apply,
                },
            )?;
            print_init_report(&report);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Path(args) => {
            let resolved = resolve_project_path(&ctx, &args.project, args.tier, args.slot)?;
            println!("{}", resolved.display());
            Ok(ExitCode::SUCCESS)
        }
        Commands::Status(args) => {
            let report = run_status(&ctx, args.tier)?;
            print_status_report(&ctx, &report);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Doctor => {
            let report = run_doctor(&ctx)?;
            print_doctor_report(&ctx, &report);
            if report.error_count() > 0 {
                Ok(ExitCode::from(1))
            } else {
                Ok(ExitCode::SUCCESS)
            }
        }
        Commands::Sync(args) => {
            let report = run_sync(&ctx, args.apply)?;
            print_sync_report(&report);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Gc(args) => {
            let mode = if args.scratch {
                GcMode::Scratch
            } else {
                GcMode::CacheOnly
            };
            let report = run_gc(
                &ctx,
                &GcOptions {
                    mode,
                    max_age_days: args.max_age_days,
                    cap_gb: args.cap_gb,
                    from_du_file: args.from_du_file,
                    exclude_today: args.exclude_today,
                    apply: args.apply,
                    check_docker: !args.no_docker,
                },
            )?;
            print_gc_report(&report);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Tier(args) => match args.action {
            TierSubcommand::Move(m) => {
                let report = run_tier_move(
                    &ctx,
                    &TierMoveOptions {
                        project_ref: m.project,
                        target_tier: m.to,
                        remove_source: m.remove_source,
                        apply: m.apply,
                    },
                )?;
                print_tier_move_report(&report);
                Ok(ExitCode::SUCCESS)
            }
        },
        Commands::Archive(args) => {
            let plan = run_archive(
                &ctx,
                &ArchiveOptions {
                    project_ref: args.project,
                    slot: args.slot,
                    remote_override: args.remote,
                    apply: args.apply,
                },
            )?;
            print_archive_plan(&plan);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Audit(args) => {
            let report = run_audit(&ctx, &args.root, args.from_du_file.as_deref(), args.top)?;
            print_audit_report(&report);
            Ok(ExitCode::SUCCESS)
        }
        Commands::Repo(args) => {
            let repo_cfg = RepoConfig::from_runtime(
                &ctx,
                args.repos_root.as_deref(),
                args.eval_base.as_deref(),
                args.layout,
            );
            match args.action {
                RepoSubcommand::Eval { url, agent, rev } => {
                    let report = run_repo_eval(&repo_cfg, &RepoEvalOptions { url, agent, rev })?;
                    print_repo_eval_report(&report);
                }
                RepoSubcommand::Add {
                    topic_or_cat,
                    url,
                    scope,
                    project,
                    link_dir,
                    name,
                    rev,
                    full,
                    status,
                } => {
                    let report = run_repo_add(
                        &repo_cfg,
                        &RepoAddOptions {
                            topic_or_cat,
                            url,
                            scope,
                            project,
                            link_dir,
                            alias_name: name,
                            rev,
                            full,
                            status,
                        },
                    )?;
                    print_repo_add_report(&report);
                }
                RepoSubcommand::List {
                    topic,
                    scope,
                    status,
                } => {
                    let rows =
                        run_repo_list(&repo_cfg, &RepoListFilter { topic, scope, status })?;
                    print_repo_rows(&rows);
                }
                RepoSubcommand::Find { query } => {
                    let rows = run_repo_find(&repo_cfg, &query)?;
                    print_repo_rows(&rows);
                }
                RepoSubcommand::Unlink { target, link } => {
                    let report = run_repo_unlink(&repo_cfg, &target, &link)?;
                    print_repo_unlink_report(&report);
                }
                RepoSubcommand::Remove {
                    target,
                    force,
                    apply,
                } => {
                    let report = run_repo_remove(
                        &repo_cfg,
                        &RepoRemoveOptions {
                            target,
                            force,
                            apply,
                        },
                    )?;
                    print_repo_remove_report(&report);
                }
                RepoSubcommand::Prune {
                    eval_max_age_hours,
                    apply,
                } => {
                    let report = run_repo_prune(
                        &repo_cfg,
                        &RepoPruneOptions {
                            eval_max_age_hours,
                            apply,
                        },
                    )?;
                    print_repo_prune_report(&report);
                }
                RepoSubcommand::Shallowize { target, all, apply } => {
                    let report = run_repo_shallowize(
                        &repo_cfg,
                        &RepoShallowizeOptions { target, all, apply },
                    )?;
                    print_repo_shallowize_report(&report);
                }
                RepoSubcommand::MigrateTopics {
                    target_layout,
                    apply,
                } => {
                    let layout = target_layout.unwrap_or(repo_cfg.layout);
                    let report =
                        run_repo_migrate_topics(&repo_cfg, &RepoMigrateOptions { layout, apply })?;
                    print_repo_migrate_report(&report);
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Comp(args) => match args.action {
            CompSubcommand::New {
                domain,
                category,
                name,
                lang,
                hot,
                root,
                apply,
            } => {
                let report = run_comp_new(
                    Some(&ctx),
                    &CompNewOptions {
                        domain,
                        category,
                        name,
                        lang,
                        hot,
                        root_override: root,
                        apply,
                    },
                )?;
                print_comp_new_report(&report);
                Ok(ExitCode::SUCCESS)
            }
            CompSubcommand::Check { path } => {
                let report = run_comp_check(&path)?;
                print_comp_check_report(&report);
                if report.passed() {
                    Ok(ExitCode::SUCCESS)
                } else {
                    Ok(ExitCode::from(1))
                }
            }
            CompSubcommand::Verify {
                component_path,
                write_receipt,
                waiver_adr,
                skip_run,
            } => {
                let report = run_comp_verify(&CompVerifyOptions {
                    component_path,
                    write_receipt,
                    waiver_adr,
                    skip_run,
                })?;
                print_comp_verify_report(&report);
                Ok(ExitCode::SUCCESS)
            }
            CompSubcommand::TrustCheck {
                repo_path,
                components,
            } => {
                let report = run_comp_trust_check(&CompTrustCheckOptions {
                    repo_path,
                    components,
                })?;
                print_comp_trust_check_report(&report);
                if report.passed() {
                    Ok(ExitCode::SUCCESS)
                } else {
                    Ok(ExitCode::from(1))
                }
            }
        },
        Commands::Catalog(args) => match args.action {
            CatalogSubcommand::Build { apply, json } => {
                let report = run_catalog_build(&ctx, &CatalogBuildOptions { apply })?;
                print_catalog_build_report(&report, json)?;
                Ok(ExitCode::SUCCESS)
            }
            CatalogSubcommand::List {
                kind,
                domain,
                limit,
                json,
            } => {
                let res = run_catalog_list(&ctx, &CatalogFilter { kind, domain, limit })?;
                print_catalog_query_result(&res, json, None)?;
                Ok(ExitCode::SUCCESS)
            }
            CatalogSubcommand::Search {
                query,
                kind,
                domain,
                limit,
                json,
            } => {
                let joined = query.join(" ");
                let res = run_catalog_search(
                    &ctx,
                    &joined,
                    &CatalogFilter {
                        kind,
                        domain,
                        limit: Some(limit),
                    },
                )?;
                print_catalog_query_result(&res, json, Some(&joined))?;
                Ok(ExitCode::SUCCESS)
            }
        },
        Commands::Find(args) => {
            let joined = args.query.join(" ");
            let res = run_catalog_search(
                &ctx,
                &joined,
                &CatalogFilter {
                    kind: args.kind,
                    domain: args.domain,
                    limit: Some(limit_or(args.limit)),
                },
            )?;
            print_catalog_query_result(&res, args.json, Some(&joined))?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Setup(_) | Commands::Ssh(_) | Commands::Worker(_) => {
            unreachable!("handled before RuntimeContext::load")
        }
        Commands::Tree(args) => {
            let snap = run_tree(
                &ctx,
                &TreeOptions {
                    domain: args.domain,
                    kind: args.kind,
                    refresh: args.refresh,
                },
            )?;
            if let Some(html_path) = args.html {
                write_static_html(&snap, &html_path)?;
                println!("Wrote static visualization HTML: {}", html_path.display());
            } else {
                print_tree_snapshot(&snap, args.json, args.compact)?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Commands::Web(args) => {
            run_web_server_blocking(
                ctx,
                &WebServerOptions {
                    bind_host: args.bind,
                    port: args.port,
                    open_browser: args.open,
                    auto_probe_ssh: true,
                },
            )?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::Index(args) => match args.action {
            IndexSubcommand::Build {
                apply,
                embed_url,
                embed_model,
                vec_dim,
                json,
            } => {
                let report = run_index_build(
                    &ctx,
                    &IndexBuildOptions {
                        apply,
                        embed_url,
                        embed_model,
                        vec_dim,
                    },
                )?;
                print_index_build_report(&report, json)?;
                Ok(ExitCode::SUCCESS)
            }
            IndexSubcommand::Status { json } => {
                let report = run_index_status(&ctx)?;
                print_index_status_report(&report, json)?;
                Ok(ExitCode::SUCCESS)
            }
            IndexSubcommand::Path { json } => {
                let report = run_index_path(&ctx)?;
                print_index_path_report(&report, json)?;
                Ok(ExitCode::SUCCESS)
            }
        },
        Commands::Search(args) => {
            let joined = args.query.join(" ");
            let resp = run_search(
                &ctx,
                &SearchOptions {
                    query: joined,
                    mode: args.mode,
                    kind: args.kind,
                    domain: args.domain,
                    host: args.host,
                    tier: args.tier,
                    quantization: args.quantization,
                    category: args.category,
                    top_k: args.top_k.max(1),
                    embed_url: args.embed_url,
                    embed_model: args.embed_model,
                },
            )?;
            print_search_response(&resp, args.json)?;
            Ok(ExitCode::SUCCESS)
        }
        Commands::ThirdParty(args) => match args.action {
            ThirdPartySubcommand::Scan { apply, json } => {
                let report = run_third_party_scan(&ctx, &ThirdPartyScanOptions { apply })?;
                print_third_party_scan_report(&report, json)?;
                Ok(ExitCode::SUCCESS)
            }
            ThirdPartySubcommand::List {
                kind,
                status,
                domain,
                query,
                duplicates_only,
                limit,
                json,
            } => {
                let res = run_third_party_list(
                    &ctx,
                    &ThirdPartyListFilter {
                        kind,
                        status,
                        domain,
                        query,
                        duplicates_only,
                        limit,
                    },
                )?;
                print_third_party_list_result(&res, json)?;
                Ok(ExitCode::SUCCESS)
            }
            ThirdPartySubcommand::Audit { json } => {
                let report = run_third_party_audit(&ctx)?;
                print_third_party_audit_report(&report, json)?;
                if report.error_count > 0 {
                    Ok(ExitCode::from(1))
                } else {
                    Ok(ExitCode::SUCCESS)
                }
            }
            ThirdPartySubcommand::Promote {
                target,
                status,
                category,
                summary,
                tags,
                topic,
                scope,
                apply,
                json,
            } => {
                let report = run_third_party_promote(
                    &ctx,
                    &ThirdPartyPromoteOptions {
                        target,
                        status,
                        category,
                        summary,
                        tags,
                        topic,
                        scope,
                        apply,
                    },
                )?;
                print_third_party_promote_report(&report, json)?;
                Ok(ExitCode::SUCCESS)
            }
        },
        Commands::Broker(args) => match args.action {
            BrokerSubcommand::Serve {
                endpoint,
                max_requests,
                json,
            } => {
                let report = run_broker_serve(
                    &ctx,
                    &BrokerServeOptions {
                        endpoint,
                        search_backend: None,
                        max_requests,
                    },
                )?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "dcue broker stopped ({}): handled {} request(s), shutdown={}",
                        report.endpoint, report.requests_handled, report.shutdown_requested
                    );
                }
                Ok(ExitCode::SUCCESS)
            }
            BrokerSubcommand::Query {
                request,
                endpoint,
                no_fallback,
                json,
            } => {
                let req = parse_broker_request_arg(&request)?;
                let resp = run_broker_query(
                    &ctx,
                    &req,
                    &BrokerQueryOptions {
                        endpoint,
                        allow_direct_fallback: !no_fallback,
                        search_backend: None,
                        timeout_ms: 2_000,
                    },
                )?;
                print_broker_response(&resp, json);
                if resp.get("ok").and_then(|v| v.as_bool()) == Some(false) {
                    Ok(ExitCode::from(1))
                } else {
                    Ok(ExitCode::SUCCESS)
                }
            }
            BrokerSubcommand::Status { endpoint, json } => {
                let resp = run_broker_status(
                    &ctx,
                    &BrokerQueryOptions {
                        endpoint,
                        allow_direct_fallback: true,
                        search_backend: None,
                        timeout_ms: 2_000,
                    },
                )?;
                print_broker_response(&resp, json);
                Ok(ExitCode::SUCCESS)
            }
            BrokerSubcommand::Path { endpoint, json } => {
                let info = run_broker_path(
                    &ctx,
                    &BrokerQueryOptions {
                        endpoint,
                        allow_direct_fallback: true,
                        search_backend: None,
                        timeout_ms: 2_000,
                    },
                )?;
                print_broker_path(&info, json);
                Ok(ExitCode::SUCCESS)
            }
        },
    }
}

fn parse_broker_request_arg(raw: &str) -> Result<BrokerRequest> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        return Ok(serde_json::from_str::<BrokerRequest>(trimmed)?);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "status" => Ok(BrokerRequest::Status),
        "index_path" | "index-path" | "path" => Ok(BrokerRequest::IndexPath),
        "models" => Ok(BrokerRequest::Models {
            query: None,
            host: None,
            quantization: None,
            category: None,
            limit: None,
        }),
        "datasets" => Ok(BrokerRequest::Datasets {
            query: None,
            host: None,
            domain: None,
            limit: None,
        }),
        "third_party" | "third-party" => Ok(BrokerRequest::ThirdParty {
            query: None,
            kind: None,
            status: None,
            duplicates_only: false,
            limit: None,
        }),
        "list" => Ok(BrokerRequest::List {
            kind: None,
            domain: None,
            host: None,
            limit: None,
        }),
        "shutdown" => Ok(BrokerRequest::Shutdown),
        _ => anyhow::bail!(
            "invalid broker request '{}': pass JSON (e.g. '{{\"op\":\"status\"}}') or shorthand op (status, index_path, list, models, datasets, third_party, shutdown)",
            raw
        ),
    }
}

fn limit_or(limit: usize) -> usize {
    limit
}

use dcue::commands::repo::{
    read_index, run_repo_add, run_repo_eval, run_repo_find, run_repo_list, run_repo_prune,
    run_repo_remove, run_repo_shallowize, run_repo_unlink, CloneDepth, EvalAgent, PruneCategory,
    RepoAddOptions, RepoConfig, RepoEvalOptions, RepoLayout, RepoListFilter, RepoPruneOptions,
    RepoRemoveOptions, RepoScope, RepoShallowizeOptions, RepoStatus,
};
#[cfg(unix)]
use dcue::commands::repo::{run_repo_migrate_topics, RepoMigrateOptions};
use dcue::schema::IoPolicy;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

struct TestWorkspace {
    _tmp: TempDir,
    root: PathBuf,
    repos_root: PathBuf,
    eval_base: PathBuf,
    projects_root: PathBuf,
    upstreams_root: PathBuf,
}

impl TestWorkspace {
    fn new(tag: &str) -> Self {
        let tmp = tempfile::Builder::new()
            .prefix(&format!("dcue-repo-{}-", tag))
            .tempdir()
            .expect("create isolated test workspace");
        let root = tmp.path().to_path_buf();
        let repos_root = root.join("repos");
        let eval_base = root.join("eval_tmp");
        let projects_root = root.join("projects");
        let upstreams_root = root.join("upstreams");
        fs::create_dir_all(&repos_root).unwrap();
        fs::create_dir_all(&eval_base).unwrap();
        fs::create_dir_all(&projects_root).unwrap();
        fs::create_dir_all(&upstreams_root).unwrap();
        Self {
            _tmp: tmp,
            root,
            repos_root,
            eval_base,
            projects_root,
            upstreams_root,
        }
    }

    fn config(&self, layout: RepoLayout) -> RepoConfig {
        RepoConfig {
            repos_root: self.repos_root.clone(),
            eval_base: self.eval_base.clone(),
            layout,
            io: IoPolicy::default(),
            project_parent_roots: Vec::new(),
            link_scan_roots: vec![self.projects_root.clone()],
            known_scopes: vec![
                "work".to_string(),
                "personal".to_string(),
                "shared".to_string(),
            ],
        }
    }

    fn create_upstream(&self, owner: &str, repo: &str, commits: usize) -> (String, String) {
        let dir = self.upstreams_root.join(owner).join(repo);
        fs::create_dir_all(&dir).unwrap();
        git_ok(&dir, &["init", "--quiet", "-b", "main"]);
        git_ok(&dir, &["config", "user.name", "Test User"]);
        git_ok(&dir, &["config", "user.email", "test@example.com"]);
        for i in 1..=commits {
            fs::write(dir.join("README.md"), format!("# {} commit {}\n", repo, i)).unwrap();
            fs::write(dir.join(format!("file_{}.txt", i)), format!("payload-{}\n", i)).unwrap();
            git_ok(&dir, &["add", "."]);
            git_ok(&dir, &["commit", "--quiet", "-m", &format!("commit {}", i)]);
        }
        let head = git_stdout(&dir, &["rev-parse", "HEAD"]);
        (format!("file://{}", dir.display()), head)
    }
}

fn git_ok(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_stdout(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn scope(s: &str) -> RepoScope {
    RepoScope::parse(s).unwrap()
}

#[test]
fn test_eval_then_promote_add_unlink_remove_lifecycle() {
    let ws = TestWorkspace::new("lifecycle");
    let cfg = ws.config(RepoLayout::TopicFlat);
    let (url, expected_head) = ws.create_upstream("acme", "cool-engine", 3);

    // 1. Stage 1: eval clones shallow into eval_base/agy/repo-eval/ without touching repos_root/INDEX.tsv
    let eval_rep = run_repo_eval(
        &cfg,
        &RepoEvalOptions {
            url: url.clone(),
            agent: EvalAgent::Agy,
            rev: None,
        },
    )
    .unwrap();
    assert!(!eval_rep.reused);
    assert!(eval_rep.eval_path.join(".git/shallow").is_file());
    assert!(!cfg.index_path().exists(), "eval must never create INDEX.tsv");

    // 2. Stage 2: add promotes from eval_path into topic-flat repos_root & links into project
    let proj = ws.projects_root.join("personal_proj");
    fs::create_dir_all(&proj).unwrap();
    let add_rep = run_repo_add(
        &cfg,
        &RepoAddOptions {
            topic_or_cat: "game-engine".to_string(),
            url: url.clone(),
            scope: Some(scope("personal")),
            project: Some(proj.clone()),
            link_dir: None,
            alias_name: None,
            rev: None,
            full: false,
            status: RepoStatus::Adopted,
        },
    )
    .unwrap();
    assert!(!add_rep.reused);
    assert_eq!(
        add_rep.promoted_from.as_deref(),
        Some(eval_rep.eval_path.as_path())
    );
    assert!(!eval_rep.eval_path.exists(), "promoted eval dir should be moved");
    assert_eq!(add_rep.row.depth, CloneDepth::Shallow);
    assert_eq!(
        git_stdout(&add_rep.row.path, &["rev-parse", "HEAD"]),
        expected_head
    );
    let link = proj.join("src/third_party/cool-engine");
    assert!(link.is_symlink());
    assert_eq!(fs::read_link(&link).unwrap(), add_rep.row.path);
    assert!(fs::read_to_string(proj.join(".gitignore"))
        .unwrap()
        .contains("/src/third_party/"));

    // 3. Duplicate add reuses existing clone and links into a second central hub dir
    let hub = ws.projects_root.join("hub_codes");
    fs::create_dir_all(&hub).unwrap();
    let add2 = run_repo_add(
        &cfg,
        &RepoAddOptions {
            topic_or_cat: "game-engine".to_string(),
            url: url.clone(),
            scope: Some(scope("shared")),
            project: None,
            link_dir: Some(hub.clone()),
            alias_name: Some("cool-alias".to_string()),
            rev: None,
            full: false,
            status: RepoStatus::Adopted,
        },
    )
    .unwrap();
    assert!(add2.reused);
    let hub_link = hub.join("cool-alias");
    assert!(hub_link.is_symlink());

    // 4. list & find
    let listed = run_repo_list(
        &cfg,
        &RepoListFilter {
            topic: Some("game-engine".to_string()),
            scope: Some(scope("personal")),
            status: Some(RepoStatus::Adopted),
        },
    )
    .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].refs.len(), 2);
    assert_eq!(run_repo_find(&cfg, "cool-engine").unwrap().len(), 1);

    // 5. remove MUST refuse while refs > 0 without --force
    assert!(run_repo_remove(
        &cfg,
        &RepoRemoveOptions {
            target: "acme__cool-engine".to_string(),
            force: false,
            apply: true,
        }
    )
    .is_err());

    // 6. unlink both symlinks -> refs becomes 0
    let u1 = run_repo_unlink(&cfg, "acme__cool-engine", &link).unwrap();
    assert_eq!(u1.remaining_refs, 1);
    assert!(!link.exists());
    let u2 = run_repo_unlink(&cfg, "acme__cool-engine", &hub_link).unwrap();
    assert_eq!(u2.remaining_refs, 0);
    assert!(!hub_link.exists());

    // 7. remove dry-run keeps dir, --apply deletes dir + INDEX.tsv row
    let dry = run_repo_remove(
        &cfg,
        &RepoRemoveOptions {
            target: "acme__cool-engine".to_string(),
            force: false,
            apply: false,
        },
    )
    .unwrap();
    assert!(!dry.applied);
    assert!(add_rep.row.path.exists());

    let applied = run_repo_remove(
        &cfg,
        &RepoRemoveOptions {
            target: "acme__cool-engine".to_string(),
            force: false,
            apply: true,
        },
    )
    .unwrap();
    assert!(applied.applied);
    assert!(!add_rep.row.path.exists());
    assert!(read_index(&cfg.index_path()).unwrap().is_empty());
}

#[test]
fn test_shallowize_offline_preserves_exact_head_and_rejects_dirty() {
    let ws = TestWorkspace::new("shallowize");
    let cfg = ws.config(RepoLayout::TopicFlat);
    let (url, expected_head) = ws.create_upstream("org", "heavy-repo", 5);

    let add_rep = run_repo_add(
        &cfg,
        &RepoAddOptions {
            topic_or_cat: "llm-slm".to_string(),
            url,
            scope: Some(scope("work")),
            project: None,
            link_dir: None,
            alias_name: None,
            rev: None,
            full: true,
            status: RepoStatus::Adopted,
        },
    )
    .unwrap();
    assert_eq!(add_rep.row.depth, CloneDepth::Full);
    assert_eq!(
        git_stdout(&add_rep.row.path, &["rev-list", "--count", "HEAD"]),
        "5"
    );

    // Dirty working tree must be rejected
    fs::write(add_rep.row.path.join("untracked.tmp"), "dirty").unwrap();
    assert!(run_repo_shallowize(
        &cfg,
        &RepoShallowizeOptions {
            target: Some("org__heavy-repo".to_string()),
            all: false,
            apply: true,
        }
    )
    .is_err());
    fs::remove_file(add_rep.row.path.join("untracked.tmp")).unwrap();

    // Dry-run leaves repo full
    let dry = run_repo_shallowize(
        &cfg,
        &RepoShallowizeOptions {
            target: Some("org__heavy-repo".to_string()),
            all: false,
            apply: false,
        },
    )
    .unwrap();
    assert!(!dry.applied);
    assert_eq!(CloneDepth::detect(&add_rep.row.path), CloneDepth::Full);

    // Apply shallowizes offline and preserves exact HEAD + tree + all files
    let tree_before = git_stdout(&add_rep.row.path, &["rev-parse", "HEAD^{tree}"]);
    let applied = run_repo_shallowize(
        &cfg,
        &RepoShallowizeOptions {
            target: None,
            all: true,
            apply: true,
        },
    )
    .unwrap();
    assert!(applied.applied);
    assert_eq!(applied.entries.len(), 1);
    assert_eq!(
        applied.entries[0].head_after.as_deref(),
        Some(expected_head.as_str())
    );
    assert_eq!(CloneDepth::detect(&add_rep.row.path), CloneDepth::Shallow);
    assert_eq!(
        git_stdout(&add_rep.row.path, &["rev-list", "--count", "HEAD"]),
        "1"
    );
    assert_eq!(
        git_stdout(&add_rep.row.path, &["rev-parse", "HEAD^{tree}"]),
        tree_before
    );
    assert!(add_rep.row.path.join("file_5.txt").is_file());

    let rows = read_index(&cfg.index_path()).unwrap();
    assert_eq!(rows[0].depth, CloneDepth::Shallow);
}

#[test]
fn test_prune_detects_skip_zeroref_orphan_and_stale_eval() {
    let ws = TestWorkspace::new("prune");
    let cfg = ws.config(RepoLayout::TopicFlat);
    let (url_skip, _) = ws.create_upstream("u", "skip-repo", 1);
    let (url_zero, _) = ws.create_upstream("u", "zero-ref", 1);
    let (url_orphan, _) = ws.create_upstream("u", "orphan-repo", 1);
    let (url_eval, _) = ws.create_upstream("u", "stale-eval", 1);

    run_repo_add(
        &cfg,
        &RepoAddOptions {
            topic_or_cat: "blender".to_string(),
            url: url_skip,
            scope: Some(scope("personal")),
            project: None,
            link_dir: None,
            alias_name: None,
            rev: None,
            full: false,
            status: RepoStatus::Skip,
        },
    )
    .unwrap();

    run_repo_add(
        &cfg,
        &RepoAddOptions {
            topic_or_cat: "tools".to_string(),
            url: url_zero,
            scope: Some(scope("shared")),
            project: None,
            link_dir: None,
            alias_name: None,
            rev: None,
            full: false,
            status: RepoStatus::Adopted,
        },
    )
    .unwrap();

    let orphan_dir = cfg.repos_root.join("personal/u__orphan-repo");
    fs::create_dir_all(orphan_dir.parent().unwrap()).unwrap();
    git_ok(
        &ws.root,
        &[
            "clone",
            "--depth",
            "1",
            "--quiet",
            &url_orphan,
            &orphan_dir.to_string_lossy(),
        ],
    );

    let eval_rep = run_repo_eval(
        &cfg,
        &RepoEvalOptions {
            url: url_eval,
            agent: EvalAgent::Claude,
            rev: None,
        },
    )
    .unwrap();

    let dry = run_repo_prune(
        &cfg,
        &RepoPruneOptions {
            eval_max_age_hours: 0,
            apply: false,
        },
    )
    .unwrap();
    assert_eq!(dry.candidates.len(), 4);
    assert!(dry
        .candidates
        .iter()
        .any(|c| c.category == PruneCategory::SkipStatusIndexed));
    assert!(dry
        .candidates
        .iter()
        .any(|c| c.category == PruneCategory::ZeroRefIndexed));
    assert!(dry
        .candidates
        .iter()
        .any(|c| c.category == PruneCategory::UnindexedOrphanDir));
    assert!(dry
        .candidates
        .iter()
        .any(|c| c.category == PruneCategory::StaleEvalClone));

    let applied = run_repo_prune(
        &cfg,
        &RepoPruneOptions {
            eval_max_age_hours: 0,
            apply: true,
        },
    )
    .unwrap();
    assert!(applied.applied);
    assert!(!orphan_dir.exists());
    assert!(!eval_rep.eval_path.exists());
    assert!(read_index(&cfg.index_path()).unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn test_legacy_7col_index_and_migrate_topics_all_layouts() {
    let ws = TestWorkspace::new("migrate");
    let (url, _) = ws.create_upstream("ggml-org", "llama.cpp", 2);

    // Set up legacy layout: /repos/work/ggml-org__llama.cpp + 7-col INDEX.tsv + project symlink
    let legacy_path = ws.repos_root.join("work/ggml-org__llama.cpp");
    fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
    git_ok(
        &ws.root,
        &[
            "clone",
            "--depth",
            "1",
            "--quiet",
            &url,
            &legacy_path.to_string_lossy(),
        ],
    );
    let head_short = git_stdout(&legacy_path, &["rev-parse", "--short", "HEAD"]);
    let legacy_tsv = format!(
        "key\tcategory\tname\turl\tpath\thead\tadded\nlocal/ggml-org/llama.cpp\twork\tggml-org__llama.cpp\t{}\t{}\t{}\t2026-12-22\n",
        url,
        legacy_path.display(),
        head_short
    );
    fs::write(ws.repos_root.join("INDEX.tsv"), legacy_tsv).unwrap();

    let proj_link = ws.projects_root.join("SLM/src/third_party/llama.cpp");
    fs::create_dir_all(proj_link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&legacy_path, &proj_link).unwrap();

    let cfg = ws.config(RepoLayout::TopicFlat);
    let rows_before = read_index(&cfg.index_path()).unwrap();
    assert_eq!(rows_before.len(), 1);
    assert_eq!(rows_before[0].topic, "llm-slm");
    assert_eq!(rows_before[0].scope, scope("work"));
    assert_eq!(rows_before[0].depth, CloneDepth::Shallow);

    // Migrate to TopicFlat
    let m1 = run_repo_migrate_topics(
        &cfg,
        &RepoMigrateOptions {
            layout: RepoLayout::TopicFlat,
            apply: true,
        },
    )
    .unwrap();
    assert_eq!(m1.moves.len(), 1);
    let expected_flat = ws.repos_root.join("llm-slm/ggml-org__llama.cpp");
    assert!(expected_flat.is_dir());
    assert!(!legacy_path.exists());
    assert_eq!(fs::read_link(&proj_link).unwrap(), expected_flat);
    assert!(proj_link.join("README.md").is_file());

    // Migrate to DomainTopic
    let _m2 = run_repo_migrate_topics(
        &cfg,
        &RepoMigrateOptions {
            layout: RepoLayout::DomainTopic,
            apply: true,
        },
    )
    .unwrap();
    let expected_dt = ws.repos_root.join("work/llm-slm/ggml-org__llama.cpp");
    assert!(expected_dt.is_dir());
    assert_eq!(fs::read_link(&proj_link).unwrap(), expected_dt);

    // Migrate to DomainByTopic
    let _m3 = run_repo_migrate_topics(
        &cfg,
        &RepoMigrateOptions {
            layout: RepoLayout::DomainByTopic,
            apply: true,
        },
    )
    .unwrap();
    let expected_dbt = ws.repos_root.join("work/ggml-org__llama.cpp");
    let expected_bt_link = ws.repos_root.join("by-topic/llm-slm/ggml-org__llama.cpp");
    assert!(expected_dbt.is_dir());
    assert!(expected_bt_link.is_symlink());
    assert_eq!(fs::read_link(&expected_bt_link).unwrap(), expected_dbt);
    assert_eq!(fs::read_link(&proj_link).unwrap(), expected_dbt);

    let upgraded = read_index(&cfg.index_path()).unwrap();
    assert_eq!(upgraded[0].refs.len(), 1);
    assert!(upgraded[0]
        .refs
        .contains(&proj_link.to_string_lossy().to_string()));
}

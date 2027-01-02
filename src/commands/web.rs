use crate::commands::index::{run_index_status, run_search, SearchMode, SearchOptions};
use crate::commands::ssh::{
    discover_ssh_hosts, probe_local_mounts, sort_probes, RawMountInfo, SshHostEntry, SshHostProbe,
    SshPool,
};
use crate::commands::third_party::{
    run_third_party_audit, run_third_party_list, ThirdPartyKind, ThirdPartyLifecycle,
    ThirdPartyListFilter,
};
use crate::commands::tree::{list_dir_lazy, run_tree, LazyDirListing, TreeOptions, TreeSnapshot};
use crate::commands::worker::{dispatch_dcue_worker, WorkerStartOptions};
use crate::registry::RuntimeContext;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const COMMON_SEC_HEADERS: &str = concat!(
    "X-Content-Type-Options: nosniff\r\n",
    "Referrer-Policy: no-referrer\r\n",
    "Cache-Control: no-store\r\n",
);

const HTML_CSP_HEADER: &str = concat!(
    "Content-Security-Policy: default-src 'self'; ",
    "style-src 'unsafe-inline'; ",
    "script-src 'unsafe-inline'; ",
    "img-src 'self' data:; ",
    "frame-ancestors 'self' http://127.0.0.1:* http://localhost:*\r\n",
);

#[derive(Debug, Clone)]
pub struct WebServerOptions {
    pub bind_host: String,
    pub port: u16,
    pub open_browser: bool,
    pub auto_probe_ssh: bool,
}

impl Default for WebServerOptions {
    fn default() -> Self {
        Self {
            bind_host: "127.0.0.1".to_string(),
            port: 3847,
            open_browser: false,
            auto_probe_ssh: true,
        }
    }
}

pub struct RunningWebServer {
    pub url: String,
    pub port: u16,
    shutdown: Arc<AtomicBool>,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl RunningWebServer {
    pub fn stop(mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

struct SharedWebState {
    ctx: RuntimeContext,
    cached_snapshot: Mutex<TreeSnapshot>,
    ssh_entries: Mutex<Vec<SshHostEntry>>,
    ssh_probes: Mutex<HashMap<String, SshHostProbe>>,
    ssh_pool: Arc<SshPool>,
    ssh_scanning: Arc<AtomicBool>,
    local_mounts: Vec<RawMountInfo>,
}

fn spawn_web_ssh_scan(state: Arc<SharedWebState>) {
    if state
        .ssh_scanning
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let _ = thread::Builder::new()
        .name("dcue-web-ssh".into())
        .stack_size(512 * 1024)
        .spawn(move || {
            let entries = state
                .ssh_entries
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            state.ssh_pool.probe_hosts_staged(&entries, |probe| {
                if let Ok(mut g) = state.ssh_probes.lock() {
                    g.insert(probe.alias.clone(), probe.clone());
                }
            });
            state.ssh_scanning.store(false, Ordering::Release);
        });
}

/// Starts the embedded dcue visualization HTTP server in a background thread and returns its handle.
/// Primarily used by integration tests and interactive `--web` mode.
pub fn spawn_web_server(
    ctx: RuntimeContext,
    opts: &WebServerOptions,
) -> Result<RunningWebServer> {
    let initial = run_tree(&ctx, &TreeOptions::default())?;
    let ssh_entries = discover_ssh_hosts(Some(&ctx));
    let mut initial_probes = HashMap::new();
    for entry in &ssh_entries {
        initial_probes.insert(entry.alias.clone(), SshHostProbe::unprobed(entry));
    }
    let local_mounts = probe_local_mounts();
    let addr = format!("{}:{}", opts.bind_host, opts.port);
    let listener = TcpListener::bind(&addr)
        .with_context(|| format!("failed to bind dcue web server on {}", addr))?;
    listener
        .set_nonblocking(true)
        .context("failed to configure nonblocking listener")?;
    let bound_port = listener.local_addr()?.port();
    let display_host = if opts.bind_host == "0.0.0.0" {
        "127.0.0.1"
    } else {
        opts.bind_host.as_str()
    };
    let url = format!("http://{}:{}", display_host, bound_port);

    let state = Arc::new(SharedWebState {
        ctx,
        cached_snapshot: Mutex::new(initial),
        ssh_entries: Mutex::new(ssh_entries),
        ssh_probes: Mutex::new(initial_probes),
        ssh_pool: Arc::new(SshPool::new()),
        ssh_scanning: Arc::new(AtomicBool::new(false)),
        local_mounts,
    });
    if opts.auto_probe_ssh && std::env::var_os("DCUE_SKIP_AUTO_SSH_PROBE").is_none() {
        spawn_web_ssh_scan(Arc::clone(&state));
    }
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_bg = Arc::clone(&shutdown);

    let join_handle = thread::spawn(move || {
        while !shutdown_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _peer)) => {
                    let st = Arc::clone(&state);
                    thread::spawn(move || {
                        let _ = handle_connection(stream, &st);
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(25));
                }
                Err(_) => {
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    });

    Ok(RunningWebServer {
        url,
        port: bound_port,
        shutdown,
        join_handle: Some(join_handle),
    })
}

/// Runs the blocking foreground HTTP visualization server (`dcue --web` / `dcue web`).
pub fn run_web_server_blocking(ctx: RuntimeContext, opts: &WebServerOptions) -> Result<()> {
    let srv = spawn_web_server(ctx, opts)?;
    println!("dcue web visualization listening at {}", srv.url);
    println!("  UI:     {}/", srv.url);
    println!("  API:    {}/api/v0/dcue/tree", srv.url);
    println!("  Health: {}/api/v0/dcue/health", srv.url);
    println!("Press Ctrl+C to stop.");

    if opts.open_browser {
        let _ = try_open_browser(&srv.url);
    }

    if let Some(h) = srv.join_handle {
        let _ = h.join();
    }
    Ok(())
}

/// Exports a standalone, self-contained HTML visualization file containing the snapshot inline.
pub fn write_static_html(snap: &TreeSnapshot, output_path: &Path) -> Result<()> {
    let json = serde_json::to_string(snap)?;
    let html = render_visualization_html(Some(&json));
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    std::fs::write(output_path, html.as_bytes())
        .with_context(|| format!("failed to write static HTML to {}", output_path.display()))?;
    Ok(())
}

fn try_open_browser(url: &str) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        for bin in ["xdg-open", "google-chrome", "firefox"] {
            if std::process::Command::new(bin)
                .arg(url)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
        anyhow::bail!("no desktop browser opener available")
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(url).spawn();
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .spawn();
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = url;
        anyhow::bail!("no desktop browser opener available")
    }
}

fn handle_connection(mut stream: TcpStream, state: &SharedWebState) -> Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }

    // Drain headers up to empty line (capped at 64 header lines for safety) and capture Content-Length
    let mut header_line = String::new();
    let mut content_length: usize = 0;
    for _ in 0..64 {
        header_line.clear();
        let n = reader.read_line(&mut header_line)?;
        if n == 0 || header_line == "\r\n" || header_line == "\n" {
            break;
        }
        if let Some((k, v)) = header_line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(len) = v.trim().parse::<usize>() {
                    content_length = len.min(64 * 1024);
                }
            }
        }
    }

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        write_response(
            &mut stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "",
            b"bad request\n",
        )?;
        return Ok(());
    }
    let method = parts[0];
    let target = parts[1];

    if method != "GET" && method != "HEAD" && method != "POST" {
        write_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            "Allow: GET, HEAD, POST\r\n",
            b"method not allowed\n",
        )?;
        return Ok(());
    }

    let mut req_body = Vec::new();
    if method == "POST" && content_length > 0 {
        req_body.resize(content_length, 0);
        let _ = reader.read_exact(&mut req_body);
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if method == "POST" && path != "/api/v0/dcue/worker/start" {
        write_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            "Allow: GET, HEAD\r\n",
            b"method not allowed\n",
        )?;
        return Ok(());
    }
    let wants_refresh = query
        .split('&')
        .any(|kv| kv == "refresh=1" || kv == "refresh=true");

    match path {
        "/" | "/index.html" => {
            let html = render_visualization_html(None);
            let body = if method == "HEAD" {
                Vec::new()
            } else {
                html.into_bytes()
            };
            write_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                HTML_CSP_HEADER,
                &body,
            )?;
        }
        "/api/v0/dcue/health" => {
            let payload = serde_json::json!({
                "status": "ok",
                "service": "dcue",
                "version": env!("CARGO_PKG_VERSION"),
                "registry_dir": state.ctx.registry_dir.display().to_string(),
            });
            let bytes = if method == "HEAD" {
                Vec::new()
            } else {
                serde_json::to_vec(&payload)?
            };
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                "",
                &bytes,
            )?;
        }
        "/api/v0/dcue/tree" => {
            let snap = if wants_refresh {
                let fresh = run_tree(
                    &state.ctx,
                    &TreeOptions {
                        refresh: true,
                        ..TreeOptions::default()
                    },
                )?;
                if let Ok(mut guard) = state.cached_snapshot.lock() {
                    *guard = fresh.clone();
                }
                fresh
            } else {
                state
                    .cached_snapshot
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_else(|e| e.into_inner().clone())
            };
            let bytes = if method == "HEAD" {
                Vec::new()
            } else {
                serde_json::to_vec(&snap)?
            };
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                "",
                &bytes,
            )?;
        }
        "/api/v0/dcue/doctor" => {
            let snap = state
                .cached_snapshot
                .lock()
                .map(|g| g.clone())
                .unwrap_or_else(|e| e.into_inner().clone());
            let bytes = if method == "HEAD" {
                Vec::new()
            } else {
                serde_json::to_vec(&snap.doctor)?
            };
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                "",
                &bytes,
            )?;
        }
        "/api/v0/dcue/index/status" => {
            let report = run_index_status(&state.ctx)?;
            let bytes = if method == "HEAD" {
                Vec::new()
            } else {
                serde_json::to_vec(&report)?
            };
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                "",
                &bytes,
            )?;
        }
        "/api/v0/dcue/search" => {
            let q = query_param(query, "q")
                .or_else(|| query_param(query, "query"))
                .map(percent_decode)
                .unwrap_or_default();
            if q.trim().is_empty() {
                let body = b"{\"error\":\"missing q query parameter\"}";
                write_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json; charset=utf-8",
                    "",
                    if method == "HEAD" { &[] } else { body },
                )?;
                return Ok(());
            }
            let mode = match query_param(query, "mode")
                .map(percent_decode)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "fulltext" => SearchMode::Fulltext,
                "vector" => SearchMode::Vector,
                _ => SearchMode::Hybrid,
            };
            let top_k = query_param(query, "top_k")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(15)
                .clamp(1, 200);
            let resp = run_search(
                &state.ctx,
                &SearchOptions {
                    query: q,
                    mode,
                    kind: query_param(query, "kind")
                        .map(percent_decode)
                        .filter(|s| !s.trim().is_empty()),
                    domain: query_param(query, "domain")
                        .map(percent_decode)
                        .filter(|s| !s.trim().is_empty()),
                    host: query_param(query, "host")
                        .map(percent_decode)
                        .filter(|s| !s.trim().is_empty()),
                    tier: query_param(query, "tier")
                        .map(percent_decode)
                        .filter(|s| !s.trim().is_empty()),
                    quantization: query_param(query, "quantization")
                        .map(percent_decode)
                        .filter(|s| !s.trim().is_empty()),
                    category: query_param(query, "category")
                        .map(percent_decode)
                        .filter(|s| !s.trim().is_empty()),
                    top_k,
                    embed_url: None,
                    embed_model: None,
                },
            )?;
            let bytes = if method == "HEAD" {
                Vec::new()
            } else {
                serde_json::to_vec(&resp)?
            };
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                "",
                &bytes,
            )?;
        }
        "/api/v0/dcue/third-party" => {
            let kind = query_param(query, "kind")
                .map(percent_decode)
                .and_then(|s| {
                    serde_json::from_str::<ThirdPartyKind>(&format!(
                        "\"{}\"",
                        s.trim().to_ascii_lowercase()
                    ))
                    .ok()
                });
            let status = query_param(query, "status")
                .map(percent_decode)
                .and_then(|s| {
                    serde_json::from_str::<ThirdPartyLifecycle>(&format!(
                        "\"{}\"",
                        s.trim().to_ascii_lowercase()
                    ))
                    .ok()
                });
            let duplicates_only = query_param(query, "duplicates_only")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            let limit = query_param(query, "limit").and_then(|v| v.parse::<usize>().ok());
            let res = run_third_party_list(
                &state.ctx,
                &ThirdPartyListFilter {
                    kind,
                    status,
                    domain: query_param(query, "domain")
                        .map(percent_decode)
                        .filter(|s| !s.trim().is_empty()),
                    query: query_param(query, "q")
                        .map(percent_decode)
                        .filter(|s| !s.trim().is_empty()),
                    duplicates_only,
                    limit,
                },
            )?;
            let bytes = if method == "HEAD" {
                Vec::new()
            } else {
                serde_json::to_vec(&res)?
            };
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                "",
                &bytes,
            )?;
        }
        "/api/v0/dcue/third-party/audit" => {
            let report = run_third_party_audit(&state.ctx)?;
            let bytes = if method == "HEAD" {
                Vec::new()
            } else {
                serde_json::to_vec(&report)?
            };
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                "",
                &bytes,
            )?;
        }
        "/api/v0/dcue/hosts" => {
            let include_all = query
                .split('&')
                .any(|kv| kv == "all=1" || kv == "all=true");
            let entries = state
                .ssh_entries
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let probes_map = state
                .ssh_probes
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let mut all_hosts: Vec<SshHostProbe> = entries
                .iter()
                .map(|e| {
                    probes_map
                        .get(&e.alias)
                        .cloned()
                        .unwrap_or_else(|| SshHostProbe::unprobed(e))
                })
                .collect();
            sort_probes(&mut all_hosts);
            let total_discovered = all_hosts.len();
            let reachable_count = all_hosts.iter().filter(|p| p.is_reachable()).count();
            let hosts: Vec<SshHostProbe> = if include_all {
                all_hosts
            } else {
                all_hosts.into_iter().filter(|p| p.is_reachable()).collect()
            };
            let scanning = state.ssh_scanning.load(Ordering::Acquire);
            let local_ready = state.ctx.registry_dir.join("policy.toml").is_file();
            let payload = serde_json::json!({
                "local": {
                    "dcue_ready": local_ready,
                    "mounts": state.local_mounts,
                },
                "scanning": scanning,
                "reachable_count": reachable_count,
                "total_discovered": total_discovered,
                "hosts": hosts,
            });
            let bytes = if method == "HEAD" {
                Vec::new()
            } else {
                serde_json::to_vec(&payload)?
            };
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                "",
                &bytes,
            )?;
        }
        "/api/v0/dcue/hosts/probe" => {
            let host_param = query_param(query, "host")
                .map(percent_decode)
                .unwrap_or_default();
            let include_all = query
                .split('&')
                .any(|kv| kv == "all=1" || kv == "all=true");
            if host_param.is_empty() || host_param == "all" {
                let fresh_entries = discover_ssh_hosts(Some(&state.ctx));
                if let Ok(mut g) = state.ssh_entries.lock() {
                    *g = fresh_entries.clone();
                }
                let probes = state.ssh_pool.probe_hosts_staged(&fresh_entries, |p| {
                    if let Ok(mut guard) = state.ssh_probes.lock() {
                        guard.insert(p.alias.clone(), p.clone());
                    }
                });
                let total_discovered = probes.len();
                let reachable_count = probes.iter().filter(|p| p.is_reachable()).count();
                let visible: Vec<SshHostProbe> = if include_all {
                    probes
                } else {
                    probes.into_iter().filter(|p| p.is_reachable()).collect()
                };
                let bytes = if method == "HEAD" {
                    Vec::new()
                } else {
                    serde_json::to_vec(&serde_json::json!({
                        "scanning": false,
                        "reachable_count": reachable_count,
                        "total_discovered": total_discovered,
                        "hosts": visible,
                    }))?
                };
                write_response(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    "",
                    &bytes,
                )?;
            } else {
                let entries = state
                    .ssh_entries
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let entry = entries
                    .into_iter()
                    .find(|e| e.alias == host_param)
                    .unwrap_or_else(|| SshHostEntry::simple(&host_param, "explicit"));
                let probe = state.ssh_pool.probe_host(&entry);
                if let Ok(mut guard) = state.ssh_probes.lock() {
                    guard.insert(probe.alias.clone(), probe.clone());
                }
                let bytes = if method == "HEAD" {
                    Vec::new()
                } else {
                    serde_json::to_vec(&probe)?
                };
                write_response(
                    &mut stream,
                    "200 OK",
                    "application/json; charset=utf-8",
                    "",
                    &bytes,
                )?;
            }
        }
        "/api/v0/dcue/worker/start" => {
            if method != "POST" {
                write_response(
                    &mut stream,
                    "405 Method Not Allowed",
                    "application/json; charset=utf-8",
                    "Allow: POST\r\n",
                    b"{\"error\":\"use POST\"}\n",
                )?;
                return Ok(());
            }
            let body_val: serde_json::Value =
                serde_json::from_slice(&req_body).unwrap_or(serde_json::Value::Null);
            let host = body_val
                .get("host")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let root = body_val
                .get("root")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let provider = body_val
                .get("provider")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let via_local = body_val
                .get("via_local")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let dry_run = body_val
                .get("dry_run")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let cached_probe = host.as_deref().and_then(|h| {
                state
                    .ssh_probes
                    .lock()
                    .ok()
                    .and_then(|g| g.get(h).cloned())
            });
            match dispatch_dcue_worker(
                Some(&state.ctx),
                &WorkerStartOptions {
                    host,
                    root,
                    provider,
                    via_local,
                    dry_run,
                },
                cached_probe.as_ref(),
            ) {
                Ok(report) => {
                    let bytes = serde_json::to_vec(&report)?;
                    write_response(
                        &mut stream,
                        "200 OK",
                        "application/json; charset=utf-8",
                        "",
                        &bytes,
                    )?;
                }
                Err(e) => {
                    let bytes = serde_json::to_vec(&serde_json::json!({ "error": e.to_string() }))?;
                    write_response(
                        &mut stream,
                        "400 Bad Request",
                        "application/json; charset=utf-8",
                        "",
                        &bytes,
                    )?;
                }
            }
        }
        "/api/v0/dcue/ls" => {
            let raw_path = query_param(query, "path").unwrap_or_default();
            let decoded = percent_decode(raw_path);
            let host_param = query_param(query, "host")
                .map(percent_decode)
                .unwrap_or_default();
            if decoded.trim().is_empty() {
                let body = b"{\"error\":\"missing path query parameter\"}";
                write_response(
                    &mut stream,
                    "400 Bad Request",
                    "application/json; charset=utf-8",
                    "",
                    if method == "HEAD" { &[] } else { body },
                )?;
                return Ok(());
            }
            let listing_res = if !host_param.is_empty() && host_param != "local" {
                let remote_snap = state
                    .ssh_probes
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&host_param).and_then(|p| p.snapshot.clone()));
                let entry = state
                    .ssh_entries
                    .lock()
                    .ok()
                    .and_then(|g| g.iter().find(|e| e.alias == host_param).cloned())
                    .unwrap_or_else(|| SshHostEntry::simple(&host_param, "explicit"));
                match remote_snap {
                    Some(snap) => state
                        .ssh_pool
                        .list_remote_dir_lazy(&entry, &snap, &decoded)
                        .map(|entries| {
                            let total = entries.len();
                            LazyDirListing {
                                path: decoded.clone(),
                                total,
                                entries,
                            }
                        }),
                    None => Err(anyhow::anyhow!(
                        "forbidden_path: remote host not probed or unconfigured"
                    )),
                }
            } else {
                list_dir_lazy(&state.ctx, Path::new(&decoded))
            };
            match listing_res {
                Ok(listing) => {
                    let bytes = if method == "HEAD" {
                        Vec::new()
                    } else {
                        serde_json::to_vec(&listing)?
                    };
                    write_response(
                        &mut stream,
                        "200 OK",
                        "application/json; charset=utf-8",
                        "",
                        &bytes,
                    )?;
                }
                Err(e) => {
                    let msg = e.to_string();
                    let status = if msg.starts_with("restricted_path")
                        || msg.starts_with("forbidden_path")
                    {
                        "403 Forbidden"
                    } else {
                        "400 Bad Request"
                    };
                    let err_json = serde_json::json!({ "error": msg });
                    let bytes = if method == "HEAD" {
                        Vec::new()
                    } else {
                        serde_json::to_vec(&err_json)?
                    };
                    write_response(
                        &mut stream,
                        status,
                        "application/json; charset=utf-8",
                        "",
                        &bytes,
                    )?;
                }
            }
        }
        _ => {
            let body = if method == "HEAD" {
                Vec::new()
            } else {
                b"not found\n".to_vec()
            };
            write_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                "",
                &body,
            )?;
        }
    }

    Ok(())
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    for kv in query.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if k == key {
                return Some(v);
            }
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n{}{}\r\n",
        status,
        content_type,
        body.len(),
        COMMON_SEC_HEADERS,
        extra_headers
    );
    stream.write_all(header.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;
    Ok(())
}

/// Renders the self-contained 3-pane interactive visualization HTML (Tree + Tiers/Filters + SVG Topology).
/// When `inline_snapshot_json` is `Some`, embeds the snapshot directly for offline static HTML export;
/// otherwise fetches live JSON from `/api/v0/dcue/tree`.
pub fn render_visualization_html(inline_snapshot_json: Option<&str>) -> String {
    let bootstrap_block = match inline_snapshot_json {
        Some(raw) => {
            // Prevent premature </script> termination inside embedded JSON
            let safe = raw.replace("</", "<\\/");
            format!(
                "<script id=\"dcue-bootstrap\" type=\"application/json\">{}</script>",
                safe
            )
        }
        None => String::new(),
    };

    HTML_TEMPLATE.replace("__DCUE_BOOTSTRAP__", &bootstrap_block)
}

const HTML_TEMPLATE: &str = r##"<!doctype html>
<html lang="en" data-theme="dark">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>dcue / Project Tree &amp; Storage Map</title>
<style>
:root {
  --bg: #0c1118;
  --panel: #131a23;
  --panel-2: #19222f;
  --panel-hover: #1e2a3a;
  --border: #263244;
  --ink: #e6edf5;
  --muted: #8c9db4;
  --dim: #5e6f86;
  --accent: #58a6ff;
  --ok: #3fb950;
  --warn: #e3b341;
  --err: #f85149;
  --hot: #ff9f43;
  --warm: #54a0ff;
  --lock: #d28eff;
  --repo: #a371f7;
  --comp: #2dd4bf;
  --mono: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  --sans: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
}
html[data-theme="light"] {
  --bg: #f4f6f9;
  --panel: #ffffff;
  --panel-2: #f0f3f8;
  --panel-hover: #e6ecf5;
  --border: #d0d8e4;
  --ink: #161f2c;
  --muted: #52627a;
  --dim: #7b8ba3;
  --accent: #1f6feb;
  --ok: #1a7f37;
  --warn: #9a6700;
  --err: #cf222e;
  --hot: #bc4c00;
  --warm: #0969da;
  --lock: #8250df;
  --repo: #8250df;
  --comp: #0d9488;
}
* { box-sizing: border-box; }
html, body {
  margin: 0;
  height: 100%;
  background: var(--bg);
  color: var(--ink);
  font-family: var(--sans);
  font-size: 13px;
  line-height: 1.45;
  overflow: hidden;
}
.app {
  display: flex;
  flex-direction: column;
  height: 100vh;
}
header.topbar {
  background: var(--panel);
  border-bottom: 1px solid var(--border);
  padding: 10px 14px;
  display: flex;
  flex-direction: column;
  gap: 8px;
  flex-shrink: 0;
}
.top-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 10px;
  flex-wrap: wrap;
}
.brand {
  display: flex;
  align-items: center;
  gap: 8px;
  font-weight: 700;
  font-size: 15px;
  letter-spacing: 0.3px;
}
.brand-mark {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 24px;
  height: 24px;
  border-radius: 6px;
  background: linear-gradient(135deg, #2563eb, #0ea5e9);
  color: #fff;
  font-family: var(--mono);
  font-size: 12px;
  font-weight: 800;
}
.pill {
  display: inline-flex;
  align-items: center;
  gap: 4px;
  padding: 2px 8px;
  border-radius: 999px;
  border: 1px solid var(--border);
  background: var(--panel-2);
  color: var(--muted);
  font-size: 11px;
  font-family: var(--mono);
}
.pill.ok { color: var(--ok); border-color: color-mix(in srgb, var(--ok) 45%, var(--border)); }
.pill.warn { color: var(--warn); border-color: color-mix(in srgb, var(--warn) 45%, var(--border)); }
.pill.err { color: var(--err); border-color: color-mix(in srgb, var(--err) 45%, var(--border)); }
.pill.lock { color: var(--lock); border-color: color-mix(in srgb, var(--lock) 45%, var(--border)); }
.pill.hot { color: var(--hot); border-color: color-mix(in srgb, var(--hot) 45%, var(--border)); }
.pill.warm { color: var(--warm); border-color: color-mix(in srgb, var(--warm) 45%, var(--border)); }
.actions {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-wrap: wrap;
}
button.btn {
  background: var(--panel-2);
  color: var(--ink);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 4px 10px;
  font-size: 12px;
  cursor: pointer;
}
button.btn:hover { background: var(--panel-hover); border-color: var(--accent); }
button.btn.active { background: color-mix(in srgb, var(--accent) 18%, var(--panel-2)); border-color: var(--accent); color: var(--accent); }
.tiers-strip {
  display: grid;
  grid-template-columns: repeat(auto-fit, minmax(240px, 1fr));
  gap: 8px;
}
.tier-card {
  background: var(--panel-2);
  border: 1px solid var(--border);
  border-radius: 7px;
  padding: 6px 10px;
}
.tier-head {
  display: flex;
  justify-content: space-between;
  font-size: 11px;
  color: var(--muted);
  margin-bottom: 4px;
  font-family: var(--mono);
}
.tier-bar-wrap {
  position: relative;
  height: 7px;
  background: var(--bg);
  border-radius: 999px;
  overflow: visible;
}
.tier-bar-fill {
  height: 100%;
  border-radius: 999px;
  transition: width 0.25s ease;
}
.tier-budget-mark {
  position: absolute;
  top: -2px;
  bottom: -2px;
  width: 2px;
  background: var(--ink);
  opacity: 0.7;
}
.filter-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
.search-box {
  flex: 1 1 200px;
  max-width: 340px;
  background: var(--bg);
  color: var(--ink);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 5px 9px;
  font-size: 12px;
  font-family: var(--mono);
}
.search-box:focus { outline: none; border-color: var(--accent); }
.chips {
  display: flex;
  align-items: center;
  gap: 4px;
  flex-wrap: wrap;
}
.chip {
  background: var(--panel-2);
  color: var(--muted);
  border: 1px solid var(--border);
  border-radius: 999px;
  padding: 2px 8px;
  font-size: 11px;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  gap: 4px;
}
.chip:hover { border-color: var(--accent); color: var(--ink); }
.chip.active { background: color-mix(in srgb, var(--accent) 20%, var(--panel-2)); border-color: var(--accent); color: var(--ink); font-weight: 600; }
.dot { width: 7px; height: 7px; border-radius: 50%; display: inline-block; flex-shrink: 0; }

main.workspace {
  display: grid;
  grid-template-columns: minmax(290px, 38%) 1fr;
  flex: 1;
  min-height: 0;
}
aside.tree-pane {
  border-right: 1px solid var(--border);
  display: flex;
  flex-direction: column;
  min-height: 0;
  background: var(--panel);
}
.pane-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 7px 10px;
  border-bottom: 1px solid var(--border);
  font-size: 11px;
  color: var(--muted);
  background: var(--panel-2);
  flex-shrink: 0;
}
.tree-scroll {
  overflow-y: auto;
  padding: 6px;
  flex: 1;
}
.dom-group { margin-bottom: 6px; }
.dom-head, .cat-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 5px 7px;
  border-radius: 6px;
  cursor: pointer;
  user-select: none;
}
.dom-head {
  background: var(--panel-2);
  border: 1px solid var(--border);
  font-weight: 700;
}
.dom-head:hover, .cat-head:hover { background: var(--panel-hover); }
.cat-group { margin-left: 10px; border-left: 1px dashed var(--border); padding-left: 6px; margin-top: 3px; }
.cat-head { font-size: 12px; color: var(--muted); font-weight: 600; }
.item-list { margin-left: 10px; border-left: 1px solid var(--border); padding-left: 5px; }
.item-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 6px;
  padding: 4px 7px;
  border-radius: 5px;
  cursor: pointer;
  border: 1px solid transparent;
}
.item-row:hover { background: var(--panel-hover); }
.item-row.selected {
  background: color-mix(in srgb, var(--accent) 16%, var(--panel-2));
  border-color: var(--accent);
}
.item-left {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
}
.exp-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 16px;
  height: 16px;
  border-radius: 4px;
  color: var(--muted);
  font-family: var(--mono);
  font-size: 11px;
  flex-shrink: 0;
  cursor: pointer;
}
.exp-btn:hover { background: var(--panel-2); color: var(--accent); }
.lazy-list {
  margin-left: 16px;
  border-left: 1px dotted var(--border);
  padding-left: 5px;
}
.fs-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 6px;
  padding: 2px 6px;
  border-radius: 4px;
  cursor: pointer;
  border: 1px solid transparent;
  font-family: var(--mono);
  font-size: 11.5px;
}
.fs-row:hover { background: var(--panel-hover); }
.fs-row.selected {
  background: color-mix(in srgb, var(--accent) 16%, var(--panel-2));
  border-color: var(--accent);
}
.item-name {
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
  font-family: var(--mono);
  font-size: 12px;
}
.badges {
  display: flex;
  align-items: center;
  gap: 3px;
  flex-shrink: 0;
}
.badge {
  font-family: var(--mono);
  font-size: 10px;
  padding: 0 5px;
  border-radius: 4px;
  border: 1px solid var(--border);
  color: var(--muted);
}
.badge.git { color: var(--ok); border-color: color-mix(in srgb, var(--ok) 45%, var(--border)); }
.badge.hot { color: var(--hot); border-color: color-mix(in srgb, var(--hot) 45%, var(--border)); }
.badge.warm { color: var(--warm); border-color: color-mix(in srgb, var(--warm) 45%, var(--border)); }
.badge.lock { color: var(--lock); border-color: color-mix(in srgb, var(--lock) 45%, var(--border)); }
.badge.repo { color: var(--repo); border-color: color-mix(in srgb, var(--repo) 45%, var(--border)); }
.badge.warn { color: var(--warn); border-color: color-mix(in srgb, var(--warn) 45%, var(--border)); }
.badge.err { color: var(--err); border-color: color-mix(in srgb, var(--err) 45%, var(--border)); }

section.detail-pane {
  overflow-y: auto;
  padding: 14px;
  display: flex;
  flex-direction: column;
  gap: 12px;
  min-height: 0;
}
.card {
  background: var(--panel);
  border: 1px solid var(--border);
  border-radius: 8px;
  padding: 12px 14px;
}
.card h2 {
  margin: 0 0 8px 0;
  font-size: 14px;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
}
.card h3 {
  margin: 0 0 6px 0;
  font-size: 12px;
  text-transform: uppercase;
  letter-spacing: 0.5px;
  color: var(--muted);
}
.path-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 5px 8px;
  border-radius: 6px;
  background: var(--panel-2);
  border: 1px solid var(--border);
  margin-bottom: 5px;
  font-family: var(--mono);
  font-size: 11.5px;
}
.path-val {
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  flex: 1;
}
.svg-wrap {
  width: 100%;
  overflow-x: auto;
  background: var(--bg);
  border: 1px solid var(--border);
  border-radius: 7px;
  padding: 8px;
}
svg { display: block; width: 100%; height: auto; }
.svg-node { cursor: pointer; }
.svg-node:hover rect { stroke: var(--accent); stroke-width: 2; }
.link-list {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}
.link-btn {
  background: var(--panel-2);
  color: var(--accent);
  border: 1px solid var(--border);
  border-radius: 6px;
  padding: 3px 8px;
  font-family: var(--mono);
  font-size: 11px;
  cursor: pointer;
}
.link-btn:hover { border-color: var(--accent); background: var(--panel-hover); }
.banner-lock {
  background: color-mix(in srgb, var(--lock) 12%, var(--panel-2));
  border: 1px solid color-mix(in srgb, var(--lock) 45%, var(--border));
  border-radius: 6px;
  padding: 8px 10px;
  color: var(--ink);
  font-size: 12px;
}
.finding {
  padding: 6px 8px;
  border-radius: 6px;
  margin-bottom: 5px;
  font-family: var(--mono);
  font-size: 11.5px;
  border: 1px solid var(--border);
  background: var(--panel-2);
}
.finding.warn { border-left: 3px solid var(--warn); }
.finding.err { border-left: 3px solid var(--err); }
.muted { color: var(--muted); }
.toast {
  position: fixed;
  right: 16px;
  bottom: 16px;
  background: var(--panel-2);
  color: var(--ink);
  border: 1px solid var(--accent);
  border-radius: 6px;
  padding: 6px 12px;
  font-size: 12px;
  opacity: 0;
  pointer-events: none;
  transition: opacity 0.2s;
}
.toast.show { opacity: 1; }

@media (max-width: 860px) {
  main.workspace {
    grid-template-columns: 1fr;
    grid-template-rows: 46% 54%;
  }
  aside.tree-pane {
    border-right: none;
    border-bottom: 1px solid var(--border);
  }
}
</style>
</head>
<body>
__DCUE_BOOTSTRAP__
<div class="app">
  <header class="topbar">
    <div class="top-row">
      <div class="brand">
        <span class="brand-mark">d</span>
        <span>dcue</span>
        <span class="pill" id="meta-version">v0.0.0</span>
        <span class="pill" id="meta-registry">registry</span>
        <span class="pill ok" id="meta-doctor" style="cursor:pointer">doctor: ok</span>
      </div>
      <div class="actions">
        <button class="btn" id="btn-reorganize" style="border-color:var(--warn);color:var(--warn)">Reorganize</button>
        <button class="btn" id="btn-scan-ssh">Scan SSH</button>
        <button class="btn" id="btn-overview">Overview</button>
        <button class="btn" id="btn-refresh">Refresh</button>
        <button class="btn" id="btn-theme">Light / Dark</button>
      </div>
    </div>
    <div class="chips" id="host-strip"></div>
    <div class="tiers-strip" id="tiers-strip"></div>
    <div class="filter-row">
      <input class="search-box" id="search-input" type="search" placeholder="Search projects, paths, tags... (press /)" autocomplete="off">
      <div class="chips" id="kind-chips"></div>
      <div class="chips" id="flag-chips">
        <button class="chip" data-flag="git">git</button>
        <button class="chip" data-flag="linked">linked</button>
        <button class="chip" data-flag="restricted">restricted</button>
        <button class="chip" data-flag="issues">issues</button>
      </div>
    </div>
  </header>

  <main class="workspace">
    <aside class="tree-pane">
      <div class="pane-bar">
        <span id="tree-counter">Loading...</span>
        <div class="actions">
          <button class="btn" id="btn-expand-all" style="padding:2px 7px;font-size:11px">Expand</button>
          <button class="btn" id="btn-collapse-all" style="padding:2px 7px;font-size:11px">Collapse</button>
        </div>
      </div>
      <div class="tree-scroll" id="tree-scroll"></div>
    </aside>

    <section class="detail-pane" id="detail-pane"></section>
  </main>
</div>
<div class="toast" id="toast">Copied</div>

<script>
(function() {
  const KIND_COLORS = {
    code: "#58a6ff",
    workspace: "#ff9f43",
    dataset: "#3fb950",
    model: "#f778ba",
    archive: "#8b949e",
    asset: "#e3b341",
    component: "#2dd4bf",
    repo: "#a371f7",
    runtime: "#79c0ff",
    installer: "#ffa657"
  };
  const KINDS = ["code","workspace","dataset","model","archive","asset","component","repo","runtime","installer"];

  const state = {
    snap: null,
    localSnap: null,
    activeHost: "local",
    sshHosts: [],
    localInfo: { dcue_ready: true, mounts: [] },
    workerMessage: "",
    itemById: new Map(),
    kind: "all",
    domainFilter: null,
    query: "",
    flags: new Set(),
    selectedId: null,
    selectedFs: null,
    collapsedDomains: new Set(),
    collapsedCats: new Set(),
    catsInitialized: false,
    expandedPaths: new Set(),
    lazyCache: new Map(),
    lazyLoading: new Set(),
    visibleIds: []
  };

  const $ = (id) => document.getElementById(id);
  const esc = (s) => String(s == null ? "" : s)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");

  function toast(msg) {
    const t = $("toast");
    t.textContent = msg;
    t.classList.add("show");
    clearTimeout(toast._t);
    toast._t = setTimeout(() => t.classList.remove("show"), 1600);
  }

  function copyText(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(() => toast("Copied: " + text));
    } else {
      const ta = document.createElement("textarea");
      ta.value = text;
      document.body.appendChild(ta);
      ta.select();
      document.execCommand("copy");
      document.body.removeChild(ta);
      toast("Copied: " + text);
    }
  }

  function initTheme() {
    try {
      const saved = localStorage.getItem("dcue-theme");
      if (saved === "light" || saved === "dark") {
        document.documentElement.setAttribute("data-theme", saved);
      }
    } catch (_) {}
  }

  async function loadHosts() {
    if ($("dcue-bootstrap")) return;
    try {
      const res = await fetch("/api/v0/dcue/hosts", { cache: "no-store" });
      if (!res.ok) return;
      const data = await res.json();
      state.localInfo = data.local || { dcue_ready: true, mounts: [] };
      state.sshHosts = (data.hosts || []).filter(h => h.state === "dcue_ready" || h.state === "unorganized");
      const scanBtn = $("btn-scan-ssh");
      if (scanBtn) scanBtn.textContent = data.scanning ? "Scanning..." : "Scan SSH";
      renderHostStrip();
      if (data.scanning) {
        clearTimeout(loadHosts._t);
        loadHosts._t = setTimeout(() => loadHosts(), 700);
      }
    } catch (_) {}
  }

  function renderHostStrip() {
    const strip = $("host-strip");
    if (!strip) return;
    const chips = [];
    const localCls = state.activeHost === "local" ? "chip active" : "chip";
    chips.push('<button class="' + localCls + '" data-host="local"><span class="dot" style="background:var(--ok)"></span>local</button>');
    for (const h of state.sshHosts) {
      if (h.state !== "dcue_ready" && h.state !== "unorganized") continue;
      const cls = state.activeHost === h.alias ? "chip active" : "chip";
      const col = h.state === "dcue_ready" ? "var(--ok)" : "var(--warn)";
      const licoTag = h.lico_running ? " [Lico]" : "";
      const tip = (h.proxy_jump ? ("via " + h.proxy_jump + " | ") : "") + (h.latency_ms != null ? (h.latency_ms + "ms") : h.state);
      chips.push('<button class="' + cls + '" data-host="' + esc(h.alias) + '" title="' + esc(tip) + '"><span class="dot" style="background:' + col + '"></span>' + esc(h.alias) + licoTag + '</button>');
    }
    strip.innerHTML = chips.join("");
  }

  async function selectHost(alias) {
    state.activeHost = alias;
    state.selectedId = null;
    state.selectedFs = null;
    state.expandedPaths.clear();
    state.lazyCache.clear();
    state.catsInitialized = false;
    state.collapsedDomains.clear();
    state.collapsedCats.clear();
    renderHostStrip();
    if (alias === "local") {
      if (state.localSnap) applySnapshot(state.localSnap);
      else await loadSnapshot(false);
      return;
    }
    toast("Probing ssh:" + alias + "...");
    try {
      const res = await fetch("/api/v0/dcue/hosts/probe?host=" + encodeURIComponent(alias), { cache: "no-store" });
      const probe = await res.json();
      const idx = state.sshHosts.findIndex(x => x.alias === alias);
      if (idx >= 0) state.sshHosts[idx] = probe; else state.sshHosts.push(probe);
      renderHostStrip();
      if (probe.snapshot) {
        applySnapshot(probe.snapshot);
      } else {
        applySnapshot({
          schema_version: 1,
          version: state.localSnap ? state.localSnap.version : "0.0.0",
          generated_at: probe.checked_at || "",
          registry_dir: "ssh:" + alias + " (" + probe.state + ")",
          catalog_source: probe.state,
          warm_root: "",
          hot_root: "",
          tiers: [],
          doctor: { ok: false, errors: probe.error ? 1 : 0, warnings: probe.state === "unorganized" ? 1 : 0, checked_roots: 0, checked_projects: 0, findings: [] },
          counts: { total: 0, code: 0, workspace: 0, dataset: 0, model: 0, archive: 0, asset: 0, component: 0, repo: 0, runtime: 0, installer: 0 },
          filtered_total: 0,
          domains: [],
          relations: []
        });
        renderRemoteUnorganized(probe);
      }
    } catch (err) {
      toast("SSH probe failed: " + err.message);
    }
  }

  function renderRemoteUnorganized(probe) {
    const dp = $("detail-pane");
    const routeText = probe.lico_running ? ("remote Lico host on " + probe.alias) : ("local Lico over SSH (" + probe.alias + ")");
    const mountsHtml = (probe.mounts || []).map(m =>
      '<div class="finding"><b>' + esc(m.mount_point) + '</b>  ' + esc(m.used_human) + ' / ' + esc(m.total_human) + ' (' + m.used_pct.toFixed(1) + '%, avail ' + esc(m.avail_human) + ')</div>'
    ).join("") || '<div class="muted">No mounts reported.</div>';
    dp.innerHTML =
      '<div class="card">' +
      '<h2>ssh:' + esc(probe.alias) + ' (' + esc(probe.state) + ')</h2>' +
      '<p class="muted">dcue: ' + esc(probe.dcue_version || "not configured") + ' / Lico routing: <b>' + esc(routeText) + '</b></p>' +
      (probe.error ? '<div class="finding err">' + esc(probe.error) + '</div>' : '') +
      '<div style="margin:10px 0"><button class="btn" id="btn-reorganize-inline" style="border-color:var(--warn);color:var(--warn)">Reorganize with dcue-worker (dry-run .md plan -> approve)</button></div>' +
      '<h3>Detected Disk Mounts</h3>' + mountsHtml +
      (state.workerMessage ? '<div class="finding" style="margin-top:10px;border-left:3px solid var(--accent)">' + esc(state.workerMessage) + '</div>' : '') +
      '</div>';
  }

  async function triggerReorganize() {
    if ($("dcue-bootstrap")) {
      toast("Run `dcue worker start` or `dcue --web` to launch dcue-worker.");
      return;
    }
    const target = state.activeHost || "local";
    toast("Launching dcue-worker for " + target + "...");
    try {
      const res = await fetch("/api/v0/dcue/worker/start", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ host: target })
      });
      const data = await res.json();
      state.workerMessage = data.message || data.error || "Done";
      toast(state.workerMessage);
      if (state.activeHost !== "local") {
        const p = state.sshHosts.find(x => x.alias === state.activeHost);
        if (p && !p.snapshot) renderRemoteUnorganized(p);
      }
    } catch (err) {
      toast("Reorganize failed: " + err.message);
    }
  }

  async function loadSnapshot(refresh) {
    const boot = $("dcue-bootstrap");
    if (boot && !refresh) {
      const data = JSON.parse(boot.textContent);
      state.localSnap = data;
      applySnapshot(data);
      return;
    }
    if (state.activeHost !== "local") {
      await selectHost(state.activeHost);
      return;
    }
    const url = refresh ? "/api/v0/dcue/tree?refresh=1" : "/api/v0/dcue/tree";
    const res = await fetch(url, { cache: "no-store" });
    if (!res.ok) throw new Error("HTTP " + res.status);
    const data = await res.json();
    state.localSnap = data;
    applySnapshot(data);
    if (refresh) toast("Refreshed live catalog");
  }

  function applySnapshot(snap) {
    state.snap = snap;
    state.itemById.clear();
    for (const d of snap.domains) {
      if (!state.catsInitialized) {
        state.collapsedDomains.add(d.name);
      }
      for (const c of d.categories) {
        if (!state.catsInitialized) {
          state.collapsedCats.add(d.name + "/" + c.name);
        }
        for (const it of c.items) {
          it.tags = it.tags || [];
          it.linked_workspaces = it.linked_workspaces || [];
          it.linked_repos = it.linked_repos || [];
          it.linked_components = it.linked_components || [];
          it.health_notes = it.health_notes || [];
          state.itemById.set(it.id, it);
        }
      }
    }
    state.catsInitialized = true;
    const params = new URLSearchParams(window.location.search || "");
    const initialSelect = params.get("select");
    if (!state.selectedId && initialSelect && state.itemById.has(initialSelect)) {
      state.selectedId = initialSelect;
      const target = state.itemById.get(initialSelect);
      if (target) {
        state.collapsedDomains.delete(target.domain);
        state.collapsedCats.delete(target.domain + "/" + target.category);
      }
    }
    if (state.selectedId && !state.itemById.has(state.selectedId)) {
      state.selectedId = null;
    }
    renderHeader();
    renderKindChips();
    renderTree();
    renderDetail();
    const initialExpand = params.get("expand");
    if (initialExpand && !state.expandedPaths.has(initialExpand)) {
      toggleLazyDir(initialExpand);
    }
  }

  async function toggleLazyDir(dirPath) {
    if (state.expandedPaths.has(dirPath)) {
      state.expandedPaths.delete(dirPath);
      renderTree();
      return;
    }
    state.expandedPaths.add(dirPath);
    if (!state.lazyCache.has(dirPath) && !state.lazyLoading.has(dirPath)) {
      const boot = $("dcue-bootstrap");
      if (boot) {
        state.lazyCache.set(dirPath, { error: "Live directory expansion requires `dcue --web` server mode." });
        renderTree();
        return;
      }
      state.lazyLoading.add(dirPath);
      renderTree();
      try {
        const hostQ = state.activeHost && state.activeHost !== "local" ? ("&host=" + encodeURIComponent(state.activeHost)) : "";
        const res = await fetch("/api/v0/dcue/ls?path=" + encodeURIComponent(dirPath) + hostQ, { cache: "no-store" });
        const data = await res.json();
        if (!res.ok) {
          state.lazyCache.set(dirPath, { error: data.error || ("HTTP " + res.status) });
        } else {
          state.lazyCache.set(dirPath, data);
        }
      } catch (err) {
        state.lazyCache.set(dirPath, { error: err.message });
      } finally {
        state.lazyLoading.delete(dirPath);
        renderTree();
      }
      return;
    }
    renderTree();
  }

  function renderLazyChildren(dirPath) {
    if (!state.expandedPaths.has(dirPath)) return "";
    if (state.lazyLoading.has(dirPath)) {
      return '<div class="lazy-list"><div class="muted" style="padding:2px 6px;font-size:11px">Loading...</div></div>';
    }
    const cached = state.lazyCache.get(dirPath);
    if (!cached) return "";
    if (cached.error) {
      return `<div class="lazy-list"><div class="muted" style="padding:2px 6px;font-size:11px">${esc(cached.error)}</div></div>`;
    }
    if (!cached.entries || !cached.entries.length) {
      return '<div class="lazy-list"><div class="muted" style="padding:2px 6px;font-size:11px">(empty)</div></div>';
    }
    return `<div class="lazy-list">${cached.entries.map(ent => {
      const isExp = ent.is_dir && !ent.restricted && state.expandedPaths.has(ent.path);
      const exp = ent.is_dir && !ent.restricted
        ? `<span class="exp-btn" data-lazy-dir="${esc(ent.path)}">${isExp ? "v" : ">"}</span>`
        : '<span class="exp-btn" style="opacity:0.35"> </span>';
      const sel = state.selectedFs && state.selectedFs.path === ent.path ? " selected" : "";
      const tag = ent.restricted
        ? '<span class="badge lock">LOCK</span>'
        : ent.is_dir
          ? '<span class="badge">dir</span>'
          : (ent.size_human ? `<span class="badge">${esc(ent.size_human)}</span>` : "");
      return `<div>
        <div class="fs-row${sel}" data-fs-path="${esc(ent.path)}" data-fs-dir="${ent.is_dir ? "1" : "0"}" data-fs-size="${esc(ent.size_human || "")}" data-fs-lock="${ent.restricted ? "1" : "0"}" data-fs-name="${esc(ent.name)}">
          <div class="item-left">
            ${exp}
            <span class="item-name" title="${esc(ent.path)}">${esc(ent.name)}${ent.is_dir ? "/" : ""}</span>
          </div>
          <div class="badges">${tag}</div>
        </div>
        ${isExp ? renderLazyChildren(ent.path) : ""}
      </div>`;
    }).join("")}</div>`;
  }

  function renderHeader() {
    const s = state.snap;
    $("meta-version").textContent = "v" + s.version;
    $("meta-registry").textContent = s.registry_dir;
    const docEl = $("meta-doctor");
    docEl.className = "pill " + (s.doctor.errors > 0 ? "err" : s.doctor.warnings > 0 ? "warn" : "ok");
    docEl.textContent = s.doctor.ok
      ? "doctor: OK (" + s.doctor.checked_projects + " projects)"
      : "doctor: " + s.doctor.errors + " err / " + s.doctor.warnings + " warn";

    const strip = $("tiers-strip");
    strip.innerHTML = s.tiers.map(t => {
      const pct = Math.max(0, Math.min(100, t.used_pct || 0));
      const fillCol = t.over_budget ? "var(--err)" : (t.budget_pct && pct >= t.budget_pct - 5) ? "var(--warn)" : (t.id === "hot" ? "var(--hot)" : "var(--warm)");
      const mark = t.budget_pct ? `<div class="tier-budget-mark" style="left:${t.budget_pct}%" title="Budget ${t.budget_pct}%"></div>` : "";
      const rightTxt = t.error ? ("ERR: " + esc(t.error)) : (esc(t.used_human) + " / " + esc(t.total_human) + " (" + pct.toFixed(1) + "% / avail " + esc(t.avail_human) + ")");
      return `<div class="tier-card">
        <div class="tier-head"><strong>${esc(t.label)}</strong><span>${rightTxt}</span></div>
        <div class="tier-bar-wrap"><div class="tier-bar-fill" style="width:${pct}%;background:${fillCol}"></div>${mark}</div>
      </div>`;
    }).join("");
  }

  function renderKindChips() {
    const c = state.snap.counts;
    const items = [["all", c.total]].concat(KINDS.map(k => [k, c[k] || 0]));
    $("kind-chips").innerHTML = items.map(([k, n]) => {
      const active = state.kind === k ? " active" : "";
      const dot = k === "all" ? "" : `<span class="dot" style="background:${KIND_COLORS[k]}"></span>`;
      return `<button class="chip${active}" data-kind="${k}">${dot}${k} (${n})</button>`;
    }).join("");
  }

  function matchesFilters(it) {
    if (state.kind !== "all" && it.kind !== state.kind) return false;
    if (state.domainFilter && it.domain !== state.domainFilter) return false;
    if (state.flags.has("git") && !it.is_git) return false;
    if (state.flags.has("linked") && !(it.linked_workspaces.length || it.linked_repos.length || it.hot_path || it.warm_path)) return false;
    if (state.flags.has("restricted") && !it.restricted) return false;
    if (state.flags.has("issues") && it.health === "ok") return false;
    if (state.query) {
      const toks = state.query.toLowerCase().split(/\s+/).filter(Boolean);
      const hay = (it.name + " " + it.id + " " + it.domain + " " + it.category + " " + it.kind + " " + it.primary_path + " " + (it.summary || "") + " " + (it.tags || []).join(" ")).toLowerCase();
      for (const tok of toks) {
        if (!hay.includes(tok)) return false;
      }
    }
    return true;
  }

  function renderTree() {
    const s = state.snap;
    const out = [];
    const visIds = [];
    let matchedCount = 0;

    for (const dom of s.domains) {
      const catHtml = [];
      let domShown = 0;

      for (const cat of dom.categories) {
        const items = cat.items.filter(matchesFilters);
        if (!items.length) continue;
        domShown += items.length;
        matchedCount += items.length;

        const catKey = dom.name + "/" + cat.name;
        const catClosed = !state.query && state.collapsedCats.has(catKey);
        const rows = catClosed ? "" : items.map(it => {
          visIds.push(it.id);
          const sel = state.selectedId === it.id && !state.selectedFs ? " selected" : "";
          const b = [];
          if (it.is_git) b.push('<span class="badge git">git</span>');
          if (it.hot_path) b.push('<span class="badge hot">H</span>');
          if (it.warm_path) b.push('<span class="badge warm">W</span>');
          if (it.restricted) b.push('<span class="badge lock">LOCK</span>');
          if (it.linked_repos.length) b.push('<span class="badge repo">R:' + it.linked_repos.length + '</span>');
          if (it.health === "warn") b.push('<span class="badge warn">!</span>');
          if (it.health === "error") b.push('<span class="badge err">ERR</span>');
          const canExpand = !it.restricted && !!it.primary_path;
          const isExp = canExpand && state.expandedPaths.has(it.primary_path);
          const expHtml = canExpand
            ? `<span class="exp-btn" data-lazy-dir="${esc(it.primary_path)}" title="Lazy expand directory">${isExp ? "v" : ">"}</span>`
            : '<span class="exp-btn" style="opacity:0.35"> </span>';
          return `<div>
            <div class="item-row${sel}" data-id="${esc(it.id)}">
              <div class="item-left">
                ${expHtml}
                <span class="dot" style="background:${KIND_COLORS[it.kind] || '#888'}"></span>
                <span class="item-name" title="${esc(it.primary_path)}">${esc(it.name)}</span>
              </div>
              <div class="badges">${b.join("")}</div>
            </div>
            ${isExp ? renderLazyChildren(it.primary_path) : ""}
          </div>`;
        }).join("");

        catHtml.push(`<div class="cat-group">
          <div class="cat-head" data-cat="${esc(catKey)}">
            <span>${catClosed ? "+" : "-"} ${esc(cat.name)}</span>
            <span class="pill">${items.length}</span>
          </div>
          ${catClosed ? "" : `<div class="item-list">${rows}</div>`}
        </div>`);
      }

      if (!catHtml.length) continue;
      const domClosed = !state.query && state.collapsedDomains.has(dom.name);
      out.push(`<div class="dom-group">
        <div class="dom-head" data-dom="${esc(dom.name)}">
          <span>${domClosed ? "+" : "-"} ${esc(dom.name)}</span>
          <span class="badges">
            ${dom.warning_count ? `<span class="badge warn">! ${dom.warning_count}</span>` : ""}
            <span class="pill">${domShown}</span>
          </span>
        </div>
        ${domClosed ? "" : catHtml.join("")}
      </div>`);
    }

    state.visibleIds = visIds;
    const domNote = state.domainFilter ? (" / domain=" + state.domainFilter) : "";
    $("tree-counter").textContent = "Showing " + matchedCount + " / " + s.counts.total + domNote;
    $("tree-scroll").innerHTML = out.length ? out.join("") : '<div class="muted" style="padding:16px">No matching items. Clear filters to reset.</div>';
  }

  function renderOverviewSvg() {
    const s = state.snap;
    const doms = s.domains.slice().sort((a, b) => b.total_items - a.total_items);
    const total = Math.max(1, s.counts.total);
    const W = 720;
    const barW = 540;
    const rowH = 34;
    const H = Math.max(120, doms.length * rowH + 46);

    let y = 26;
    const rows = doms.map(d => {
      const w = Math.max(8, Math.round((d.total_items / total) * barW));
      const kindMap = {};
      for (const c of d.categories) {
        for (const it of c.items) {
          kindMap[it.kind] = (kindMap[it.kind] || 0) + 1;
        }
      }
      let sx = 120;
      const segs = KINDS.map(k => {
        const cnt = kindMap[k] || 0;
        if (!cnt) return "";
        const sw = Math.max(2, Math.round((cnt / d.total_items) * w));
        const rect = `<rect x="${sx}" y="${y}" width="${sw}" height="18" rx="3" fill="${KIND_COLORS[k]}"><title>${esc(d.name)} / ${k}: ${cnt}</title></rect>`;
        sx += sw;
        return rect;
      }).join("");
      const activeBorder = state.domainFilter === d.name ? 'stroke="var(--accent)" stroke-width="2"' : 'stroke="transparent"';
      const g = `<g class="svg-node" data-filter-domain="${esc(d.name)}">
        <rect x="4" y="${y - 4}" width="${W - 8}" height="26" rx="6" fill="transparent" ${activeBorder}/>
        <text x="12" y="${y + 13}" fill="var(--ink)" font-size="12" font-family="var(--mono)" font-weight="600">${esc(d.name)}</text>
        ${segs}
        <text x="${Math.min(W - 44, sx + 8)}" y="${y + 13}" fill="var(--muted)" font-size="11" font-family="var(--mono)">${d.total_items}</text>
      </g>`;
      y += rowH;
      return g;
    }).join("");

    return `<svg viewBox="0 0 ${W} ${H}" role="img" aria-label="Domain and kind distribution">
      <text x="12" y="14" fill="var(--muted)" font-size="11" font-family="var(--mono)">DOMAIN DISTRIBUTION (click a row to filter tree)</text>
      ${rows}
    </svg>`;
  }

  function renderItemTopologySvg(it) {
    const W = 720;
    const rightNodes = [];
    if (it.hot_path) rightNodes.push({ label: "Hot Workspace", sub: it.hot_path, color: "var(--hot)", id: it.linked_workspaces[0] || null });
    if (it.warm_path) rightNodes.push({ label: "Warm Workspace", sub: it.warm_path, color: "var(--warm)", id: it.linked_workspaces[0] || null });
    for (const rid of it.linked_repos.slice(0, 6)) {
      const target = state.itemById.get(rid);
      rightNodes.push({ label: target ? target.name : rid, sub: "ref repo", color: "var(--repo)", id: rid });
    }
    const leftNodes = [];
    if (it.code_path && it.kind !== "code") {
      leftNodes.push({ label: "Code Repo", sub: it.code_path, color: "var(--accent)", id: null });
    }
    for (const cid of it.linked_components.slice(0, 4)) {
      const comp = state.itemById.get(cid);
      leftNodes.push({ label: comp ? comp.name : cid, sub: "component", color: "var(--comp)", id: cid });
    }

    const maxSide = Math.max(1, rightNodes.length, leftNodes.length);
    const H = Math.max(150, maxSide * 48 + 34);
    const cx = 270;
    const cy = Math.round(H / 2 - 22);
    const cw = 180;
    const ch = 44;

    const parts = [];
    const drawSide = (nodes, isRight) => {
      const step = H / (nodes.length + 1);
      nodes.forEach((n, idx) => {
        const nx = isRight ? 500 : 20;
        const ny = Math.round(step * (idx + 1) - 18);
        const x1 = isRight ? (cx + cw) : cx;
        const y1 = cy + ch / 2;
        const x2 = isRight ? nx : (nx + 190);
        const y2 = ny + 18;
        const mx = Math.round((x1 + x2) / 2);
        parts.push(`<path d="M ${x1} ${y1} C ${mx} ${y1}, ${mx} ${y2}, ${x2} ${y2}" fill="none" stroke="${n.color}" stroke-opacity="0.65" stroke-width="1.8"/>`);
        const attr = n.id ? `class="svg-node" data-jump-id="${esc(n.id)}"` : "";
        parts.push(`<g ${attr}>
          <rect x="${nx}" y="${ny}" width="196" height="36" rx="6" fill="var(--panel-2)" stroke="${n.color}" stroke-width="1.2"/>
          <text x="${nx + 8}" y="${ny + 15}" fill="var(--ink)" font-size="11.5" font-family="var(--mono)" font-weight="600">${esc(n.label.slice(0, 24))}</text>
          <text x="${nx + 8}" y="${ny + 29}" fill="var(--muted)" font-size="10" font-family="var(--mono)">${esc(n.sub.slice(-28))}</text>
        </g>`);
      });
    };

    drawSide(leftNodes, false);
    drawSide(rightNodes, true);

    const centerCol = KIND_COLORS[it.kind] || "var(--accent)";
    parts.push(`<g>
      <rect x="${cx}" y="${cy}" width="${cw}" height="${ch}" rx="8" fill="var(--panel)" stroke="${centerCol}" stroke-width="2"/>
      <text x="${cx + 10}" y="${cy + 18}" fill="var(--ink)" font-size="12" font-family="var(--mono)" font-weight="700">${esc(it.name.slice(0, 22))}</text>
      <text x="${cx + 10}" y="${cy + 34}" fill="${centerCol}" font-size="10.5" font-family="var(--mono)">${esc(it.kind)} / ${esc(it.domain)}</text>
    </g>`);

    return `<svg viewBox="0 0 ${W} ${H}" role="img" aria-label="Selected item topology">${parts.join("")}</svg>`;
  }

  function renderDetail() {
    const pane = $("detail-pane");
    const s = state.snap;

    if (state.selectedFs) {
      const f = state.selectedFs;
      pane.innerHTML = `<div class="card">
        <h2><span>${esc(f.name)}${f.isDir ? "/" : ""}</span><span class="badges"><span class="pill">${f.isDir ? "directory" : "file"}</span>${f.size ? `<span class="pill">${esc(f.size)}</span>` : ""}${f.locked ? '<span class="pill lock">LOCK</span>' : ""}</span></h2>
        ${f.locked ? '<div class="banner-lock"><strong>Restricted Metadata-Only Directory</strong>: Inner files cannot be expanded or inspected.</div>' : ""}
        <div style="margin-top:8px" class="path-row">
          <span class="pill">PATH</span>
          <span class="path-val" title="${esc(f.path)}">${esc(f.path)}</span>
          <button class="btn" data-copy="${esc(f.path)}" style="padding:2px 7px;font-size:11px">Copy</button>
        </div>
      </div>`;
      return;
    }

    const it = state.selectedId ? state.itemById.get(state.selectedId) : null;

    if (!it) {
      const doctorHtml = s.doctor.findings.length
        ? s.doctor.findings.map(f => `<div class="finding ${esc(f.severity)}">[${esc(f.severity)} / ${esc(f.category)}] ${esc(f.message)}</div>`).join("")
        : '<div class="pill ok">All ' + s.doctor.checked_roots + ' managed roots and ' + s.doctor.checked_projects + ' registered projects are healthy (0 issues).</div>';

      const domCards = s.domains.map(d => `<button class="link-btn" data-filter-domain="${esc(d.name)}">${esc(d.name)} (${d.total_items} / code:${d.code_count} / work:${d.workspace_count})</button>`).join("");
      const clearDomBtn = state.domainFilter ? `<button class="btn" id="btn-clear-domain" style="font-size:11px;padding:2px 8px">Clear domain: ${esc(state.domainFilter)}</button>` : "";

      pane.innerHTML = `
        <div class="card">
          <h2><span>Workspace Overview</span>${clearDomBtn}</h2>
          <div class="svg-wrap">${renderOverviewSvg()}</div>
          <div style="margin-top:10px" class="link-list">${domCards}</div>
        </div>
        <div class="card">
          <h3>Cross-Links Summary</h3>
          <div class="muted">Indexed <strong>${s.counts.total}</strong> entries across <strong>${s.domains.length}</strong> domains with <strong>${s.relations.length}</strong> verified code/workspace/repo relationship edges. Select any item in the left project tree to inspect its live paths and SVG topology.</div>
        </div>
        <div class="card">
          <h3>Doctor Health (${s.doctor.errors} errors / ${s.doctor.warnings} warnings)</h3>
          ${doctorHtml}
        </div>`;
      return;
    }

    const pills = [
      `<span class="pill" style="color:${KIND_COLORS[it.kind] || 'var(--accent)'}">${esc(it.kind)}</span>`,
      `<span class="pill">${esc(it.domain)} / ${esc(it.category)}</span>`
    ];
    if (it.status) pills.push(`<span class="pill ok">${esc(it.status)}</span>`);
    if (it.tier) pills.push(`<span class="pill">${esc(it.tier)}</span>`);
    if (it.is_git) pills.push('<span class="pill ok">git</span>');
    if (it.restricted) pills.push('<span class="pill lock">LOCK / metadata-only</span>');

    const pathRows = [];
    if (it.code_path) pathRows.push(["CODE", it.code_path]);
    if (it.hot_path) pathRows.push(["HOT", it.hot_path]);
    if (it.warm_path) pathRows.push(["WARM", it.warm_path]);
    if (!pathRows.length && it.primary_path) pathRows.push(["PATH", it.primary_path]);

    const pathsHtml = pathRows.map(([lbl, p]) => `<div class="path-row">
      <span class="pill">${lbl}</span>
      <span class="path-val" title="${esc(p)}">${esc(p)}</span>
      <button class="btn" data-copy="${esc(p)}" style="padding:2px 7px;font-size:11px">Copy</button>
    </div>`).join("");

    const restrictedBanner = it.restricted
      ? '<div class="banner-lock"><strong>Restricted Metadata-Only Directory</strong>: Inner files and contents are strictly never inspected or exposed by dcue.</div>'
      : "";

    const healthHtml = it.health_notes.length
      ? `<div class="card"><h3>Health Notes</h3>${it.health_notes.map(n => `<div class="finding ${it.health === 'error' ? 'err' : 'warn'}">${esc(n)}</div>`).join("")}</div>`
      : "";

    const links = []
      .concat(it.linked_workspaces.map(id => [id, "workspace"]))
      .concat(it.linked_repos.map(id => [id, "repo"]))
      .concat(it.linked_components.map(id => [id, "component"]));
    const linksHtml = links.length
      ? `<div class="card"><h3>Connected Nodes (${links.length})</h3><div class="link-list">${links.map(([id, kind]) => {
          const t = state.itemById.get(id);
          return `<button class="link-btn" data-jump-id="${esc(id)}">[${kind}] ${esc(t ? t.name : id)}</button>`;
        }).join("")}</div></div>`
      : "";

    pane.innerHTML = `
      <div class="card">
        <h2><span>${esc(it.name)}</span><span class="badges">${pills.join("")}</span></h2>
        ${it.summary ? `<div class="muted" style="margin-bottom:8px">${esc(it.summary)}</div>` : ""}
        ${restrictedBanner}
        <div style="margin-top:8px">${pathsHtml}</div>
        ${it.tags.length ? `<div class="link-list" style="margin-top:6px">${it.tags.map(t => `<span class="pill">#${esc(t)}</span>`).join("")}</div>` : ""}
      </div>
      <div class="card">
        <h3>Relationship Topology</h3>
        <div class="svg-wrap">${renderItemTopologySvg(it)}</div>
      </div>
      ${healthHtml}
      ${linksHtml}`;
  }

  // Event wiring
  $("search-input").addEventListener("input", (e) => {
    state.query = e.target.value.trim();
    renderTree();
  });

  $("kind-chips").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-kind]");
    if (!btn) return;
    state.kind = btn.dataset.kind;
    renderKindChips();
    renderTree();
  });

  $("flag-chips").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-flag]");
    if (!btn) return;
    const f = btn.dataset.flag;
    if (state.flags.has(f)) state.flags.delete(f); else state.flags.add(f);
    btn.classList.toggle("active", state.flags.has(f));
    renderTree();
  });

  $("tree-scroll").addEventListener("click", (e) => {
    const lazyBtn = e.target.closest("[data-lazy-dir]");
    if (lazyBtn) {
      e.stopPropagation();
      toggleLazyDir(lazyBtn.dataset.lazyDir);
      return;
    }
    const fsRow = e.target.closest("[data-fs-path]");
    if (fsRow) {
      state.selectedFs = {
        path: fsRow.dataset.fsPath,
        name: fsRow.dataset.fsName,
        isDir: fsRow.dataset.fsDir === "1",
        size: fsRow.dataset.fsSize || "",
        locked: fsRow.dataset.fsLock === "1"
      };
      renderTree();
      renderDetail();
      return;
    }
    const row = e.target.closest("[data-id]");
    if (row) {
      state.selectedFs = null;
      state.selectedId = row.dataset.id;
      renderTree();
      renderDetail();
      return;
    }
    const cat = e.target.closest("[data-cat]");
    if (cat) {
      const k = cat.dataset.cat;
      if (state.collapsedCats.has(k)) state.collapsedCats.delete(k); else state.collapsedCats.add(k);
      renderTree();
      return;
    }
    const dom = e.target.closest("[data-dom]");
    if (dom) {
      const d = dom.dataset.dom;
      if (state.collapsedDomains.has(d)) state.collapsedDomains.delete(d); else state.collapsedDomains.add(d);
      renderTree();
    }
  });

  $("detail-pane").addEventListener("click", (e) => {
    const copyBtn = e.target.closest("[data-copy]");
    if (copyBtn) { copyText(copyBtn.dataset.copy); return; }
    const jump = e.target.closest("[data-jump-id]");
    if (jump && state.itemById.has(jump.dataset.jumpId)) {
      state.selectedId = jump.dataset.jumpId;
      renderTree();
      renderDetail();
      return;
    }
    const domBtn = e.target.closest("[data-filter-domain]");
    if (domBtn) {
      const d = domBtn.dataset.filterDomain;
      state.domainFilter = state.domainFilter === d ? null : d;
      renderTree();
      renderDetail();
      return;
    }
    if (e.target.id === "btn-clear-domain") {
      state.domainFilter = null;
      renderTree();
      renderDetail();
    }
    if (e.target.id === "btn-reorganize-inline") {
      triggerReorganize();
    }
  });

  $("host-strip").addEventListener("click", (e) => {
    const btn = e.target.closest("[data-host]");
    if (!btn) return;
    selectHost(btn.dataset.host);
  });
  $("btn-reorganize").addEventListener("click", () => triggerReorganize());
  $("btn-scan-ssh").addEventListener("click", async () => {
    const scanBtn = $("btn-scan-ssh");
    if (scanBtn) scanBtn.textContent = "Scanning...";
    toast("Scanning SSH hosts (direct -> ProxyJump)...");
    try {
      const res = await fetch("/api/v0/dcue/hosts/probe?host=all", { cache: "no-store" });
      const data = await res.json();
      state.sshHosts = (data.hosts || []).filter(h => h.state === "dcue_ready" || h.state === "unorganized");
      renderHostStrip();
      toast("Found " + state.sshHosts.length + " reachable SSH host(s)");
    } catch (err) {
      toast("SSH scan failed: " + err.message);
    } finally {
      if (scanBtn) scanBtn.textContent = "Scan SSH";
    }
  });
  $("btn-overview").addEventListener("click", () => { state.selectedFs = null; state.selectedId = null; renderTree(); renderDetail(); });
  $("meta-doctor").addEventListener("click", () => { state.selectedFs = null; state.selectedId = null; renderTree(); renderDetail(); });
  $("btn-refresh").addEventListener("click", () => loadSnapshot(true).catch(err => toast("Refresh failed: " + err.message)));
  $("btn-theme").addEventListener("click", () => {
    const cur = document.documentElement.getAttribute("data-theme") === "light" ? "dark" : "light";
    document.documentElement.setAttribute("data-theme", cur);
    try { localStorage.setItem("dcue-theme", cur); } catch (_) {}
  });
  $("btn-expand-all").addEventListener("click", () => {
    state.collapsedDomains.clear();
    state.collapsedCats.clear();
    renderTree();
  });
  $("btn-collapse-all").addEventListener("click", () => {
    for (const d of state.snap.domains) {
      state.collapsedDomains.add(d.name);
      for (const c of d.categories) {
        state.collapsedCats.add(d.name + "/" + c.name);
      }
    }
    renderTree();
  });

  document.addEventListener("keydown", (e) => {
    if (e.key === "/" && document.activeElement !== $("search-input")) {
      e.preventDefault();
      $("search-input").focus();
      return;
    }
    if (e.key === "Escape" && document.activeElement === $("search-input")) {
      $("search-input").value = "";
      state.query = "";
      $("search-input").blur();
      renderTree();
      return;
    }
    if (document.activeElement === $("search-input")) return;
    if ((e.key === "ArrowDown" || e.key === "ArrowUp") && state.visibleIds.length) {
      e.preventDefault();
      const idx = state.visibleIds.indexOf(state.selectedId);
      const next = e.key === "ArrowDown"
        ? (idx < 0 ? 0 : Math.min(state.visibleIds.length - 1, idx + 1))
        : (idx <= 0 ? 0 : idx - 1);
      state.selectedId = state.visibleIds[next];
      renderTree();
      renderDetail();
      const el = document.querySelector('.item-row.selected');
      if (el) el.scrollIntoView({ block: "nearest" });
    }
  });

  initTheme();
  loadHosts();
  loadSnapshot(false).catch(err => {
    $("tree-scroll").innerHTML = '<div class="finding err">Failed to load dcue tree snapshot: ' + esc(err.message) + '</div>';
  });
})();
</script>
</body>
</html>
"##;

use dcue::commands::gui::embed::{
    decode_rle_payload, encode_rle_payload, render_software_frame, write_frame_auto,
    write_json_event, KIND_JSON_EVENT, KIND_RAW_FRAME, KIND_RLE_FRAME, LCEM_MAGIC, LCEM_VERSION,
};
use dcue::commands::gui::{FlatRow, GuiState, ThemePalette};
use dcue::registry::RuntimeContext;
use std::fs;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

fn make_test_ctx(tmp: &TempDir) -> RuntimeContext {
    let reg = tmp.path().join("registry");
    let hot = tmp.path().join("hot");
    let warm = tmp.path().join("warm");
    fs::create_dir_all(&reg).unwrap();
    fs::create_dir_all(&hot).unwrap();
    fs::create_dir_all(&warm).unwrap();
    let policy = format!(
        r#"schema_version = 1

[roots]
hot = "{}"
warm = "{}"

[budget]
hot_max_pct = 80
"#,
        hot.display().to_string().replace('\\', "\\\\"),
        warm.display().to_string().replace('\\', "\\\\")
    );
    fs::write(reg.join("policy.toml"), policy).unwrap();
    RuntimeContext::load(Some(&reg), Some(&hot), Some(&warm), Some(2)).unwrap()
}

#[derive(Debug)]
struct Packet {
    kind: u8,
    payload: Vec<u8>,
}

fn read_packet<R: Read>(r: &mut R) -> std::io::Result<Packet> {
    let mut hdr = [0u8; 12];
    r.read_exact(&mut hdr)?;
    assert_eq!(&hdr[0..4], &LCEM_MAGIC, "invalid LCEM magic");
    assert_eq!(hdr[4], LCEM_VERSION, "invalid LCEM version");
    let kind = hdr[5];
    let reserved = u16::from_le_bytes([hdr[6], hdr[7]]);
    assert_eq!(reserved, 0, "reserved header bytes must be 0");
    let len = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Packet { kind, payload })
}

fn decode_frame_packet(pkt: &Packet) -> (u32, u32, Vec<u32>) {
    match pkt.kind {
        KIND_RAW_FRAME => {
            assert!(pkt.payload.len() >= 8);
            let w = u32::from_le_bytes(pkt.payload[0..4].try_into().unwrap());
            let h = u32::from_le_bytes(pkt.payload[4..8].try_into().unwrap());
            let raw = &pkt.payload[8..];
            assert_eq!(raw.len(), (w as usize) * (h as usize) * 4);
            let pixels = raw
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
                .collect();
            (w, h, pixels)
        }
        KIND_RLE_FRAME => decode_rle_payload(&pkt.payload).expect("valid RLE payload"),
        other => panic!("expected frame packet (kind 1 or 2), got kind {}", other),
    }
}

#[test]
fn theme_palette_dark_light_and_hints_behave_deterministically() {
    let dark = ThemePalette::dark();
    let light = ThemePalette::light();
    assert!(!dark.is_light);
    assert!(light.is_light);
    assert_ne!(dark.bg, light.bg);
    assert_ne!(dark.ink, light.ink);

    let hinted = ThemePalette::from_mode_and_hints(
        "light",
        Some(0xff_f0_f2_f5),
        Some(0xff_11_22_33),
        Some(0xff_22_66_ee),
    );
    assert!(hinted.is_light);
    assert_eq!(hinted.bg, 0x00_f0_f2_f5);
    assert_eq!(hinted.ink, 0x00_11_22_33);
    assert_eq!(hinted.accent, 0x00_22_66_ee);
}

#[test]
fn rle_and_packet_encoders_roundtrip_xrgb32_and_json() {
    let mut pixels = vec![0x00_12_34_56u32; 120];
    pixels.extend(vec![0x00_ab_cd_efu32; 80]);
    let mut scratch = Vec::new();
    encode_rle_payload(20, 10, &pixels, &mut scratch);
    let (w, h, decoded) = decode_rle_payload(&scratch).unwrap();
    assert_eq!((w, h), (20, 10));
    assert_eq!(decoded.len(), 200);
    assert!(decoded.iter().all(|&p| (p >> 24) == 0xff));
    assert_eq!(decoded[0], 0xff_12_34_56);
    assert_eq!(decoded[199], 0xff_ab_cd_ef);

    let mut wire = Vec::new();
    let kind = write_frame_auto(&mut wire, 20, 10, &pixels, &mut scratch).unwrap();
    assert_eq!(kind, KIND_RLE_FRAME);
    let mut cur = std::io::Cursor::new(wire);
    let pkt = read_packet(&mut cur).unwrap();
    let (dw, dh, dp) = decode_frame_packet(&pkt);
    assert_eq!((dw, dh), (20, 10));
    assert_eq!(dp, decoded);

    let mut ev_wire = Vec::new();
    write_json_event(
        &mut ev_wire,
        &serde_json::json!({"ev": "ready", "name": "dcue", "version": "0.0.11"}),
    )
    .unwrap();
    let mut ev_cur = std::io::Cursor::new(ev_wire);
    let ev_pkt = read_packet(&mut ev_cur).unwrap();
    assert_eq!(ev_pkt.kind, KIND_JSON_EVENT);
    let val: serde_json::Value = serde_json::from_slice(&ev_pkt.payload).unwrap();
    assert_eq!(val["ev"], "ready");
    assert_eq!(val["name"], "dcue");
}

#[test]
fn software_surface_renders_dark_and_light_frames_with_valid_alpha() {
    let tmp = TempDir::new().unwrap();
    let ctx = make_test_ctx(&tmp);
    let mut st = GuiState::new(ctx).unwrap();
    let mut dark_px = Vec::new();
    let hits_dark = render_software_frame(&st, 640, 400, 1.0, &mut dark_px);
    assert_eq!(dark_px.len(), 640 * 400);
    assert!(hits_dark > 0);
    assert!(dark_px.iter().all(|&p| (p >> 24) == 0xff));

    st.theme = ThemePalette::light();
    let mut light_px = Vec::new();
    let hits_light = render_software_frame(&st, 640, 400, 1.5, &mut light_px);
    assert_eq!(light_px.len(), 640 * 400);
    assert!(hits_light > 0);
    assert_ne!(dark_px, light_px);
}

#[test]
fn embed_binary_protocol_e2e_lifecycle_theme_resize_focus_and_close() {
    let tmp = TempDir::new().unwrap();
    let reg = tmp.path().join("registry");
    let hot = tmp.path().join("hot");
    let warm = tmp.path().join("warm");
    let _ctx = make_test_ctx(&tmp);

    let bin = env!("CARGO_BIN_EXE_dcue");
    let mut child = Command::new(bin)
        .args([
            "--registry",
            &reg.to_string_lossy(),
            "--hot-root",
            &hot.to_string_lossy(),
            "--warm-root",
            &warm.to_string_lossy(),
            "--embed",
            "--width",
            "640",
            "--height",
            "400",
            "--scale",
            "1.0",
            "--theme",
            "dark",
        ])
        .env("DISPLAY", "")
        .env("DCUE_SKIP_AUTO_SSH_PROBE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dcue --embed");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();

    // Background packet reader so we can assert timeouts cleanly (e.g. unfocused silence)
    let (tx, rx) = mpsc::channel::<Packet>();
    let reader_handle = thread::spawn(move || {
        while let Ok(pkt) = read_packet(&mut stdout) {
            if tx.send(pkt).is_err() {
                break;
            }
        }
    });

    // 1. Mandatory ready event
    let p_ready = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("ready packet");
    assert_eq!(p_ready.kind, KIND_JSON_EVENT);
    let ready_json: serde_json::Value = serde_json::from_slice(&p_ready.payload).unwrap();
    assert_eq!(ready_json["ev"], "ready");
    assert_eq!(ready_json["name"], "dcue");
    assert_eq!(ready_json["version"], env!("CARGO_PKG_VERSION"));

    // 2. Initial dark frame (640x400)
    let p_dark = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("initial frame packet");
    let (w0, h0, px_dark) = decode_frame_packet(&p_dark);
    assert_eq!((w0, h0), (640, 400));
    assert!(px_dark.iter().all(|&p| (p >> 24) == 0xff));

    // 3. Theme switch to light -> immediate frame with changed pixels
    writeln!(stdin, r#"{{"op":"theme","mode":"light"}}"#).unwrap();
    stdin.flush().unwrap();
    let p_light = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("light theme frame");
    let (w1, h1, px_light) = decode_frame_packet(&p_light);
    assert_eq!((w1, h1), (640, 400));
    assert_ne!(px_dark, px_light);

    // 4. Resize to 800x500 @ scale 1.5
    writeln!(stdin, r#"{{"op":"resize","w":800,"h":500,"scale":1.5}}"#).unwrap();
    stdin.flush().unwrap();
    let p_res = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("resized frame");
    let (w2, h2, px_res) = decode_frame_packet(&p_res);
    assert_eq!((w2, h2), (800, 500));
    assert_eq!(px_res.len(), 800 * 500);

    // 5. Top-level Escape emits {"ev":"close"} without forcibly killing child
    writeln!(
        stdin,
        r#"{{"op":"key","key":"Escape","text":"","ctrl":false,"shift":false,"alt":false}}"#
    )
    .unwrap();
    stdin.flush().unwrap();
    let p_esc = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("close request event on Esc");
    assert_eq!(p_esc.kind, KIND_JSON_EVENT);
    let esc_json: serde_json::Value = serde_json::from_slice(&p_esc.payload).unwrap();
    assert_eq!(esc_json["ev"], "close");

    // 6. Focus false parks child: theme change emits NO frame while unfocused
    writeln!(stdin, r#"{{"op":"focus","focused":false}}"#).unwrap();
    writeln!(stdin, r#"{{"op":"theme","mode":"dark"}}"#).unwrap();
    stdin.flush().unwrap();
    assert!(
        rx.recv_timeout(Duration::from_millis(200)).is_err(),
        "must not emit frames while focused=false"
    );

    // 7. Focus true resumes and immediately paints the updated dark frame
    writeln!(stdin, r#"{{"op":"focus","focused":true}}"#).unwrap();
    stdin.flush().unwrap();
    let p_resume = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("resumed frame after focus=true");
    let (w3, h3, _) = decode_frame_packet(&p_resume);
    assert_eq!((w3, h3), (800, 500));

    // 8. Close op exits cleanly with status 0
    writeln!(stdin, r#"{{"op":"close"}}"#).unwrap();
    stdin.flush().unwrap();
    let status = child.wait().expect("wait child");
    assert!(status.success(), "dcue --embed should exit 0 on op=close");
    let _ = reader_handle.join();
}

#[test]
fn embed_binary_exits_cleanly_on_stdin_eof() {
    let tmp = TempDir::new().unwrap();
    let reg = tmp.path().join("registry");
    let hot = tmp.path().join("hot");
    let warm = tmp.path().join("warm");
    let _ctx = make_test_ctx(&tmp);

    let bin = env!("CARGO_BIN_EXE_dcue");
    let mut child = Command::new(bin)
        .args([
            "--registry",
            &reg.to_string_lossy(),
            "--hot-root",
            &hot.to_string_lossy(),
            "--warm-root",
            &warm.to_string_lossy(),
            "--embed",
            "--width",
            "320",
            "--height",
            "200",
        ])
        .env("DISPLAY", "")
        .env("DCUE_SKIP_AUTO_SSH_PROBE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dcue --embed");

    let stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let _ready = read_packet(&mut stdout).expect("ready");
    let _frame = read_packet(&mut stdout).expect("initial frame");
    drop(stdin); // EOF

    let status = child.wait().expect("wait on EOF");
    assert!(status.success(), "dcue --embed should exit 0 on stdin EOF");
}

#[test]
fn gui_state_starts_with_all_domains_and_categories_collapsed() {
    let tmp = TempDir::new().unwrap();
    let ctx = make_test_ctx(&tmp);
    let proj_dir = tmp.path().join("code_repo");
    fs::create_dir_all(&proj_dir).unwrap();
    // Write a minimal catalog.json with 2 domains and 2 categories
    let catalog = dcue::commands::catalog::CatalogDocument {
        schema_version: 1,
        generated_at: "2027-01-01T00:00:00Z".to_string(),
        warm_root: tmp.path().join("warm").to_string_lossy().to_string(),
        hot_root: tmp.path().join("hot").to_string_lossy().to_string(),
        registry_dir: ctx.registry_dir.to_string_lossy().to_string(),
        counts: dcue::commands::catalog::CatalogCounts {
            total: 2,
            code: 2,
            ..Default::default()
        },
        storage_slots: Vec::new(),
        entries: vec![
            dcue::commands::catalog::CatalogEntry {
                id: "code:alpha/apps/demo-a".to_string(),
                kind: dcue::commands::catalog::CatalogKind::Code,
                domain: "alpha".to_string(),
                category: "apps".to_string(),
                name: "demo-a".to_string(),
                primary_path: proj_dir.to_string_lossy().to_string(),
                hot_path: None,
                warm_path: None,
                code_path: None,
                is_git: false,
                summary: "Demo A".to_string(),
                tags: Vec::new(),
            },
            dcue::commands::catalog::CatalogEntry {
                id: "code:beta/tools/demo-b".to_string(),
                kind: dcue::commands::catalog::CatalogKind::Code,
                domain: "beta".to_string(),
                category: "tools".to_string(),
                name: "demo-b".to_string(),
                primary_path: proj_dir.to_string_lossy().to_string(),
                hot_path: None,
                warm_path: None,
                code_path: None,
                is_git: false,
                summary: "Demo B".to_string(),
                tags: Vec::new(),
            },
        ],
    };
    fs::write(
        ctx.registry_dir.join("catalog.json"),
        serde_json::to_string_pretty(&catalog).unwrap(),
    )
    .unwrap();

    let st = GuiState::new(ctx).unwrap();
    assert!(st.expanded_domains.is_empty());
    assert!(st.expanded_cats.is_empty());
    assert!(st.expanded_paths.is_empty());
    assert_eq!(st.rows.len(), 2, "only top-level collapsed domains should appear initially");
    for row in &st.rows {
        assert!(
            matches!(row, FlatRow::Domain { expanded: false, .. }),
            "expected collapsed Domain row on startup, got {:?}",
            row
        );
    }
}

#[test]
fn gui_state_new_fast_defers_cold_catalog_and_doctor_until_async_load() {
    let tmp = TempDir::new().unwrap();
    let ctx = make_test_ctx(&tmp);
    assert!(!ctx.registry_dir.join("catalog.json").exists());

    let mut st = GuiState::new_fast(ctx).unwrap();
    assert_eq!(st.snap.catalog_source, "loading");
    assert!(st.snap.tiers.is_empty());
    assert!(st.ssh_entries.is_empty());
    assert_eq!(
        st.status_toast.as_deref(),
        Some("Loading workspace status...")
    );
    assert!(!st.background_loading());

    st.start_local_load_async();
    assert!(st.local_loading);
    assert!(st.background_loading());

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut updated = false;
    while std::time::Instant::now() < deadline && st.local_loading {
        if st.poll_local_load() {
            updated = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(updated, "async local load should complete and signal redraw");
    assert!(!st.local_loading);
    assert_ne!(st.snap.catalog_source, "loading");
    assert!(st.status_toast.is_none());
}

#[test]
fn gui_state_new_fast_loads_cached_catalog_without_doctor_or_df() {
    let tmp = TempDir::new().unwrap();
    let ctx = make_test_ctx(&tmp);
    let proj_dir = tmp.path().join("code_repo");
    fs::create_dir_all(&proj_dir).unwrap();
    let catalog = dcue::commands::catalog::CatalogDocument {
        schema_version: 1,
        generated_at: "2027-01-01T00:00:00Z".to_string(),
        warm_root: tmp.path().join("warm").to_string_lossy().to_string(),
        hot_root: tmp.path().join("hot").to_string_lossy().to_string(),
        registry_dir: ctx.registry_dir.to_string_lossy().to_string(),
        counts: dcue::commands::catalog::CatalogCounts {
            total: 1,
            code: 1,
            ..Default::default()
        },
        storage_slots: Vec::new(),
        entries: vec![dcue::commands::catalog::CatalogEntry {
            id: "code:alpha/apps/demo-a".to_string(),
            kind: dcue::commands::catalog::CatalogKind::Code,
            domain: "alpha".to_string(),
            category: "apps".to_string(),
            name: "demo-a".to_string(),
            primary_path: proj_dir.to_string_lossy().to_string(),
            hot_path: None,
            warm_path: None,
            code_path: None,
            is_git: false,
            summary: "Demo A".to_string(),
            tags: Vec::new(),
        }],
    };
    fs::write(
        ctx.registry_dir.join("catalog.json"),
        serde_json::to_string_pretty(&catalog).unwrap(),
    )
    .unwrap();

    let st = GuiState::new_fast(ctx).unwrap();
    assert_eq!(st.snap.catalog_source, "catalog.json (loading)");
    assert!(st.snap.tiers.is_empty(), "new_fast must skip df status scan");
    assert!(st.ssh_entries.is_empty(), "new_fast must defer SSH discovery");
    assert_eq!(st.rows.len(), 1);
    assert!(matches!(st.rows[0], FlatRow::Domain { expanded: false, .. }));
}

#[test]
fn embed_warm_unpark_emits_frame_without_resize_or_state_change() {
    let tmp = TempDir::new().unwrap();
    let reg = tmp.path().join("registry");
    let hot = tmp.path().join("hot");
    let warm = tmp.path().join("warm");
    let _ctx = make_test_ctx(&tmp);

    let bin = env!("CARGO_BIN_EXE_dcue");
    let mut child = Command::new(bin)
        .args([
            "--registry",
            &reg.to_string_lossy(),
            "--hot-root",
            &hot.to_string_lossy(),
            "--warm-root",
            &warm.to_string_lossy(),
            "--embed",
            "--width",
            "400",
            "--height",
            "260",
        ])
        .env("DISPLAY", "")
        .env("DCUE_SKIP_AUTO_SSH_PROBE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dcue --embed");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    let reader_handle = thread::spawn(move || {
        while let Ok(pkt) = read_packet(&mut stdout) {
            if tx.send(pkt).is_err() {
                break;
            }
        }
    });

    let p_ready = rx.recv_timeout(Duration::from_secs(5)).expect("ready");
    assert_eq!(p_ready.kind, KIND_JSON_EVENT);
    let _p_frame1 = rx.recv_timeout(Duration::from_secs(5)).expect("frame 1");

    // Drain any async local-load completion frame so the child is fully idle
    while rx.recv_timeout(Duration::from_millis(250)).is_ok() {}

    // 1. Park via focus=false: must emit no frame
    writeln!(stdin, r#"{{"op":"focus","focused":false}}"#).unwrap();
    stdin.flush().unwrap();
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "focus=false must not emit a frame"
    );

    // 2. Unpark via focus=true with NO resize/theme/state change: must emit a fresh frame
    writeln!(stdin, r#"{{"op":"focus","focused":true}}"#).unwrap();
    stdin.flush().unwrap();
    let p_unpark = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("warm unpark focus=true must emit a fresh frame");
    let (w, h, _) = decode_frame_packet(&p_unpark);
    assert_eq!((w, h), (400, 260));

    // 3. Redundant focus=true while already focused: must not emit an extra frame
    writeln!(stdin, r#"{{"op":"focus","focused":true}}"#).unwrap();
    stdin.flush().unwrap();
    assert!(
        rx.recv_timeout(Duration::from_millis(150)).is_err(),
        "redundant focus=true while already focused must not repaint"
    );

    writeln!(stdin, r#"{{"op":"close"}}"#).unwrap();
    stdin.flush().unwrap();
    let status = child.wait().expect("wait child");
    assert!(status.success(), "dcue --embed should exit 0 on op=close");
    let _ = reader_handle.join();
}
